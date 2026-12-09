//! 事件驱动回测引擎：下一根开盘成交、止损/止盈/强平/超时、逐仓组合风控。
//!
//! 强平、止损、止盈顺序按保守原则：强平 -> 止损 -> 止盈 -> 超时。
//! 同一根 bar 同时触发止损和止盈时，按止损成交。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use nanoquant_model_sdk::{Action, Signal};

use crate::backtest::costs;
use crate::backtest::data::Dataset;
use crate::backtest::metrics;
use crate::backtest::{ExecutionMode, RunConfig, RunResult, Side, Trade};

#[derive(Debug, Clone)]
struct Position {
    symbol: String,
    side: Side,
    entry: f64,
    qty: f64,
    notional: f64,
    margin: f64,
    entry_ts: i64,
    entry_index: usize,
    stop_price: f64,
    tp_price: f64,
    stop_pct: f64,
    tp_pct: f64,
    entry_fee: f64,
    funding: f64,

    model_version: String,
    factor_scores: Vec<(String, f64)>,
    peak: f64,
    trough: f64,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    execute_index: usize,
    signal: Signal,
}

fn side_of(action: Action) -> Option<Side> {
    match action {
        Action::Long => Some(Side::Long),
        Action::Short => Some(Side::Short),
        Action::Flat => None,
    }
}

/// 执行一次回测。任何契约/数据错误直接失败，不做静默回退。
pub fn run(dataset: &Dataset, config: &RunConfig) -> Result<RunResult, String> {
    run_with_cancel(dataset, config, &AtomicBool::new(false))
}

pub fn run_with_cancel(
    dataset: &Dataset,
    config: &RunConfig,
    cancel: &AtomicBool,
) -> Result<RunResult, String> {
    let warnings = dataset
        .validate(config)?
        .into_iter()
        .map(|issue| format!("{} {}: {}", issue.symbol, issue.kind, issue.detail))
        .collect::<Vec<_>>();
    let timeline = dataset.timeline(config.start_ts, config.end_ts);
    if timeline.is_empty() {
        return Err("回测时间范围内没有 K 线".into());
    }
    let data_hash = dataset.hash();
    let mut wallet = config.initial_equity;
    let mut positions: BTreeMap<String, Position> = BTreeMap::new();
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut trades: Vec<Trade> = Vec::new();
    let mut equity_curve: Vec<(i64, f64)> =
        vec![(config.start_ts.max(timeline[0]), config.initial_equity)];
    let mut previous_ts = timeline[0];

    for (index, ts) in timeline.iter().copied().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("回测已取消".into());
        }
        // 1. 上一根信号在下一根开盘成交。
        let due: Vec<PendingEntry> = pending
            .iter()
            .filter(|entry| entry.execute_index == index)
            .cloned()
            .collect();
        pending.retain(|entry| entry.execute_index != index);
        for entry in due {
            let Some(side) = side_of(entry.signal.action) else {
                continue;
            };
            if positions.contains_key(&entry.signal.symbol) {
                continue;
            }
            let Some(bar) = dataset.bar_at(&entry.signal.symbol, ts) else {
                continue;
            };
            let opening_price = match config.execution.mode {
                ExecutionMode::NextOpen | ExecutionMode::CheatOnOpen => {
                    costs::fill_price(bar.open, side, true, &config.costs)
                }
            };
            if opening_price <= 0.0 {
                continue;
            }
            if positions.len() >= config.max_positions {
                continue;
            }
            let same_direction = positions
                .values()
                .filter(|position| position.side == side)
                .count();
            if same_direction >= config.max_same_direction {
                continue;
            }
            let margin = wallet * config.margin_pct / 100.0;
            if margin <= 0.0 || wallet <= 0.0 {
                continue;
            }
            let used_margin: f64 = positions.values().map(|position| position.margin).sum();
            if used_margin + margin > wallet * 0.95 {
                continue;
            }
            let leverage = config.leverage.max(1.0);
            let notional = margin * leverage;
            let qty = notional / opening_price;
            if !qty.is_finite() || qty <= 0.0 {
                continue;
            }
            let stop_pct = if config.global_stop_pct > 0.0 {
                config.global_stop_pct
            } else {
                entry.signal.stop_distance_pct.clamp(0.5, 8.0)
            };
            let stop_price = match side {
                Side::Long => opening_price * (1.0 - stop_pct / 100.0),
                Side::Short => opening_price * (1.0 + stop_pct / 100.0),
            };
            let tp_pct = config.take_profit_pct.max(0.0);
            let tp_price = if tp_pct > 0.0 {
                match side {
                    Side::Long => opening_price * (1.0 + tp_pct / 100.0),
                    Side::Short => opening_price * (1.0 - tp_pct / 100.0),
                }
            } else {
                0.0
            };
            let entry_fee = costs::fee(notional, config.costs.taker_bps);
            wallet -= entry_fee;
            positions.insert(
                entry.signal.symbol.clone(),
                Position {
                    symbol: entry.signal.symbol.clone(),
                    side,
                    entry: opening_price,
                    qty,
                    notional,
                    margin,
                    entry_ts: ts,
                    entry_index: index,
                    stop_price,
                    tp_price,
                    stop_pct,
                    tp_pct,
                    entry_fee,
                    funding: 0.0,

                    model_version: config.model_version.clone(),
                    factor_scores: entry.signal.factor_scores.clone(),
                    peak: opening_price,
                    trough: opening_price,
                },
            );
        }

        // 2. 资金费（跨结算点）与持仓管理。先结算资金费，再判断退出。
        let funding_rates = funding_between(dataset, &positions, previous_ts, ts, config);
        for position in positions.values_mut() {
            let rate = funding_rates.get(&position.symbol).copied().unwrap_or(0.0);
            if rate != 0.0 {
                let cash = costs::funding_cash(position.notional, position.side, rate);
                position.funding += cash;
                wallet += cash;
            }
        }

        let symbols: Vec<String> = positions.keys().cloned().collect();
        for symbol in symbols {
            let Some(bar) = dataset.bar_at(&symbol, ts) else {
                continue;
            };
            let Some(position) = positions.get(&symbol) else {
                continue;
            };
            let mut peak = position.peak;
            let mut trough = position.trough;
            peak = peak.max(bar.high);
            trough = trough.min(bar.low);
            let mut exit: Option<(f64, &'static str)> = None;

            let liquidation = costs::liquidation_price(
                position.entry,
                position.side,
                config.leverage.max(1.0),
                config.costs.maintenance_margin_rate,
            );
            if let Some(liq) = liquidation {
                let hit = match position.side {
                    Side::Long => bar.low <= liq,
                    Side::Short => bar.high >= liq,
                };
                if hit {
                    let price = gap_price(bar.open, liq, position.side, true);
                    exit = Some((price, "liquidation"));
                }
            }
            if exit.is_none() {
                let hit_stop = match position.side {
                    Side::Long => bar.low <= position.stop_price,
                    Side::Short => bar.high >= position.stop_price,
                };
                if hit_stop {
                    let price = gap_price(bar.open, position.stop_price, position.side, true);
                    exit = Some((price, "stop_loss"));
                }
            }
            if exit.is_none() && position.tp_price > 0.0 {
                let hit_tp = match position.side {
                    Side::Long => bar.high >= position.tp_price,
                    Side::Short => bar.low <= position.tp_price,
                };
                if hit_tp {
                    let price = gap_price(bar.open, position.tp_price, position.side, false);
                    exit = Some((price, "take_profit"));
                }
            }
            if exit.is_none()
                && config.max_hold_bars > 0
                && index.saturating_sub(position.entry_index) >= config.max_hold_bars
            {
                exit = Some((bar.close, "timeout"));
            }

            if let Some((price, reason)) = exit {
                let Some(position) = positions.remove(&symbol) else {
                    continue;
                };
                let exit_price = costs::fill_price(price, position.side, false, &config.costs);
                let exit_fee = costs::fee(position.qty * exit_price, config.costs.taker_bps);
                let gross = (exit_price - position.entry) * position.qty * position.side.sign();
                let pnl = gross - position.entry_fee - exit_fee - position.funding;
                wallet += gross - exit_fee - position.funding;
                let mfe_pct =
                    ((peak - position.entry) / position.entry * position.side.sign() * 100.0)
                        .max(0.0);
                let mae_pct =
                    ((trough - position.entry) / position.entry * position.side.sign() * 100.0)
                        .min(0.0);
                trades.push(Trade {
                    symbol: position.symbol.clone(),
                    side: position.side,
                    entry_ts: position.entry_ts,
                    exit_ts: ts,
                    entry: position.entry,
                    exit: exit_price,
                    qty: position.qty,
                    notional: position.notional,
                    leverage: config.leverage.max(1.0),
                    margin: position.margin,
                    pnl,
                    pnl_pct: if position.margin > 0.0 {
                        pnl / position.margin * 100.0
                    } else {
                        0.0
                    },
                    roi_pct: if position.notional > 0.0 {
                        pnl / position.notional * 100.0
                    } else {
                        0.0
                    },
                    fees: position.entry_fee + exit_fee,
                    funding: position.funding,
                    bars: index.saturating_sub(position.entry_index),
                    exit_reason: reason.into(),
                    stop_pct: position.stop_pct,
                    tp_pct: position.tp_pct,
                    model_version: position.model_version.clone(),

                    factor_scores: position.factor_scores.clone(),
                    mfe_pct,
                    mae_pct,
                });
            } else if let Some(position) = positions.get_mut(&symbol) {
                position.peak = peak;
                position.trough = trough;
            }
        }

        // 3. 收盘后用模型生成信号，下一根开盘执行。
        if index + 1 + config.execution.latency_bars < timeline.len()
            && (config.decision_interval <= 1 || index % config.decision_interval == 0)
        {
            let signal_index = index.saturating_sub(config.signal_shift_bars);
            let signal_as_of = timeline[signal_index];
            match crate::backtest::strategy::signals_at(dataset, config, signal_as_of) {
                Ok(signals) => {
                    for signal in signals.values() {
                        if positions.contains_key(&signal.symbol)
                            || pending
                                .iter()
                                .any(|entry| entry.signal.symbol == signal.symbol)
                        {
                            continue;
                        }
                        pending.push(PendingEntry {
                            execute_index: index + 1 + config.execution.latency_bars,
                            signal: signal.clone(),
                        });
                    }
                }
                Err(error) => return Err(format!("回测在 {signal_as_of} 生成信号失败: {error}")),
            }
        }

        // 4. 按收盘价记录权益。
        let unrealized: f64 = positions
            .values()
            .filter_map(|position| {
                dataset
                    .bar_at(&position.symbol, ts)
                    .map(|bar| (bar.close - position.entry) * position.qty * position.side.sign())
            })
            .sum();
        equity_curve.push((ts, wallet + unrealized));
        previous_ts = ts;
    }

    // 强制平掉未平仓，避免“回测结束仍有浮盈”的虚假收益。
    if let Some(last_ts) = timeline.last().copied() {
        let symbols: Vec<String> = positions.keys().cloned().collect();
        for symbol in symbols {
            let Some(bar) = dataset.bar_at(&symbol, last_ts) else {
                continue;
            };
            let Some(position) = positions.remove(&symbol) else {
                continue;
            };
            let exit_price = costs::fill_price(bar.close, position.side, false, &config.costs);
            let exit_fee = costs::fee(position.qty * exit_price, config.costs.taker_bps);
            let gross = (exit_price - position.entry) * position.qty * position.side.sign();
            let pnl = gross - position.entry_fee - exit_fee - position.funding;
            wallet += gross - exit_fee - position.funding;
            trades.push(Trade {
                symbol: position.symbol.clone(),
                side: position.side,
                entry_ts: position.entry_ts,
                exit_ts: last_ts,
                entry: position.entry,
                exit: exit_price,
                qty: position.qty,
                notional: position.notional,
                leverage: config.leverage.max(1.0),
                margin: position.margin,
                pnl,
                pnl_pct: if position.margin > 0.0 {
                    pnl / position.margin * 100.0
                } else {
                    0.0
                },
                roi_pct: if position.notional > 0.0 {
                    pnl / position.notional * 100.0
                } else {
                    0.0
                },
                fees: position.entry_fee + exit_fee,
                funding: position.funding,
                bars: 0,
                exit_reason: "end_of_backtest".into(),
                stop_pct: position.stop_pct,
                tp_pct: position.tp_pct,
                model_version: position.model_version.clone(),

                factor_scores: position.factor_scores.clone(),
                mfe_pct: 0.0,
                mae_pct: 0.0,
            });
        }
    }

    let metrics = metrics::compute(
        &equity_curve,
        &trades,
        timeline[0],
        *timeline.last().unwrap(),
        config.initial_equity,
        config.trials,
    );
    Ok(RunResult {
        data_hash,
        model_version: config.model_version.clone(),
        start_ts: timeline[0],
        end_ts: *timeline.last().unwrap(),
        initial_equity: config.initial_equity,
        final_equity: wallet,
        metrics,
        equity_curve,
        trades,
        warnings,
    })
}

fn gap_price(open: f64, trigger: f64, side: Side, adverse: bool) -> f64 {
    if open <= 0.0 || !open.is_finite() {
        return trigger;
    }
    let crossed = match (side, adverse) {
        (Side::Long, true) => open <= trigger,
        (Side::Long, false) => open >= trigger,
        (Side::Short, true) => open >= trigger,
        (Side::Short, false) => open <= trigger,
    };
    if crossed {
        open
    } else {
        trigger
    }
}

fn funding_between(
    dataset: &Dataset,
    positions: &BTreeMap<String, Position>,
    previous_ts: i64,
    ts: i64,
    config: &RunConfig,
) -> BTreeMap<String, f64> {
    let mut rates = BTreeMap::new();
    if ts <= previous_ts {
        return rates;
    }
    for symbol in positions.keys() {
        let from_points = dataset
            .funding
            .get(symbol)
            .map(|points| {
                points
                    .iter()
                    .filter(|point| point.ts > previous_ts && point.ts <= ts)
                    .map(|point| point.rate)
                    .sum::<f64>()
            })
            .unwrap_or(0.0);
        let rate = if from_points != 0.0 {
            from_points
        } else {
            let crossings = ts / (8 * 3_600_000) - previous_ts / (8 * 3_600_000);
            if crossings > 0 {
                crossings as f64 * config.costs.funding_default_bps_8h / 10_000.0
            } else {
                0.0
            }
        };
        if rate != 0.0 {
            rates.insert(symbol.clone(), rate);
        }
    }
    rates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::costs::Costs;
    use crate::backtest::data::{Bar, Dataset};

    fn bars(count: usize, start: f64) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = start * 1.003f64.powi(index as i32);
                Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: close,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    fn dataset() -> Dataset {
        let mut map = BTreeMap::new();
        map.insert("BTCUSDT".to_string(), bars(160, 100.0));
        Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 200 * 3_600_000, "test"),
            map,
        )
    }

    fn config() -> RunConfig {
        RunConfig {
            symbols: vec!["BTCUSDT".into()],
            start_ts: 30 * 3_600_000,
            end_ts: 160 * 3_600_000,
            costs: Costs::default(),
            ..RunConfig::default()
        }
    }

    #[test]
    fn result_is_deterministic_and_equity_is_finite() {
        let data = dataset();
        let cfg = config();
        let first = run(&data, &cfg).unwrap();
        let second = run(&data, &cfg).unwrap();
        assert_eq!(first.metrics, second.metrics);
        assert_eq!(first.trades, second.trades);
        assert!(first.equity_curve.last().unwrap().1.is_finite());
        assert_eq!(
            first.equity_curve.len(),
            data.timeline(cfg.start_ts, cfg.end_ts).len() + 1
        );
    }

    #[test]
    fn no_trades_without_model_signal() {
        let mut data = dataset();
        data.bars.get_mut("BTCUSDT").unwrap().truncate(20);
        let mut cfg = config();
        cfg.start_ts = 0;
        cfg.end_ts = 20 * 3_600_000;
        let result = run(&data, &cfg).unwrap();
        assert!(result.trades.is_empty());
    }

    #[test]
    fn funding_and_cost_defaults_are_finite() {
        let costs = Costs::default();
        assert!(costs.taker_bps > 0.0);
        assert!(costs.maintenance_margin_rate > 0.0);
    }
}
