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

/// 止损区间折算成价格百分比时用的 ATR 口径（K 线根数）。
///
/// 必须与信号来源一致：模型统一路径用 14 根（`nq-qxqy` 的 `unified.rs`），
/// ensemble 回放同样用 14（`runtime_replay.rs` 的 `candle_metrics(slice, 14)`）。
/// 口径不一致会让回测止损距离被系统性放大或缩小。
const MODEL_ATR_PERIOD: usize = 14;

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
    /// 反向对冲腿标记与父仓 key；主仓为 None。
    parent_key: Option<String>,

    model_version: String,
    factor_scores: Vec<(String, f64)>,
    peak: f64,
    trough: f64,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    execute_index: usize,
    /// 信号生成时刻，用于查外部 p_flat 做仓位缩放。
    signal_ts: i64,
    signal: Signal,
}

/// p_flat → 仓位倍数：≤0.25 → 1；≥0.50 → 1-alpha；中间线性。
pub(crate) fn flat_size_multiplier(p_flat: f64, alpha: f64) -> f64 {
    if alpha <= 0.0 || !p_flat.is_finite() {
        return 1.0;
    }
    const P_LOW: f64 = 0.25;
    const P_HIGH: f64 = 0.50;
    let alpha = alpha.clamp(0.0, 1.0);
    let ratio = ((p_flat - P_LOW) / (P_HIGH - P_LOW)).clamp(0.0, 1.0);
    (1.0 - alpha * ratio).clamp(1.0 - alpha, 1.0)
}

fn side_of(action: Action) -> Option<Side> {
    match action {
        Action::Long => Some(Side::Long),
        Action::Short => Some(Side::Short),
        Action::Flat => None,
    }
}

/// 按止损距离把目标名义额压到单笔/组合权益风险预算内；0 表示该维度不限制。
fn cap_notional_by_risk(
    equity: f64,
    target_notional: f64,
    stop_pct: f64,
    max_trade_risk_pct: f64,
    existing_risk: f64,
    max_portfolio_risk_pct: f64,
) -> f64 {
    if !equity.is_finite()
        || equity <= 0.0
        || !target_notional.is_finite()
        || target_notional <= 0.0
        || !stop_pct.is_finite()
        || stop_pct <= 0.0
    {
        return 0.0;
    }
    let mut notional = target_notional;
    if max_trade_risk_pct > 0.0 {
        notional = notional.min(equity * max_trade_risk_pct / stop_pct);
    }
    if max_portfolio_risk_pct > 0.0 {
        let allowed_risk = equity * max_portfolio_risk_pct / 100.0 - existing_risk.max(0.0);
        if allowed_risk <= 0.0 {
            return 0.0;
        }
        notional = notional.min(allowed_risk * 100.0 / stop_pct);
    }
    notional.max(0.0)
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
    // ensemble 模式每次运行都重置分数校准与切片缓存，避免复用上一次运行的状态。
    crate::backtest::runtime_replay::begin_run(dataset, config);
    let flat_probs =
        crate::backtest::runtime_replay::load_flat_probs(config.flat_prob_path.as_deref());
    let mut wallet = config.initial_equity;
    let mut positions: BTreeMap<String, Position> = BTreeMap::new();
    // 标的最近一次主仓离场的 bar 下标，用于冷却期内禁止重入。
    let mut last_exit: BTreeMap<String, usize> = BTreeMap::new();
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut trades: Vec<Trade> = Vec::new();
    let mut equity_curve: Vec<(i64, f64)> =
        vec![(config.start_ts.max(timeline[0]), config.initial_equity)];
    let mut previous_ts = timeline[0];
    // 信号生成只依赖数据集与配置，与持仓状态无关：按决策点成批预取（批内并行），
    // 引擎仍按原顺序消费，结果与逐根生成完全一致。
    const SIGNAL_BATCH: usize = 256;
    let is_decision = |index: usize| {
        index + 1 + config.execution.latency_bars < timeline.len()
            && (config.decision_interval <= 1
                || index.is_multiple_of(config.decision_interval))
    };
    let mut prefetched: BTreeMap<usize, BTreeMap<String, Signal>> = BTreeMap::new();
    let mut prefetched_until = 0usize;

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
            if positions.values().any(|position| {
                position.symbol == entry.signal.symbol && position.parent_key.is_none()
            }) {
                continue;
            }
            if config.symbol_cooldown_bars > 0 {
                if let Some(exit_index) = last_exit.get(&entry.signal.symbol) {
                    if index.saturating_sub(*exit_index) <= config.symbol_cooldown_bars {
                        continue;
                    }
                }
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
            if positions
                .values()
                .filter(|position| position.parent_key.is_none())
                .count()
                >= config.max_positions
            {
                continue;
            }
            let same_direction = positions
                .values()
                .filter(|position| position.parent_key.is_none() && position.side == side)
                .count();
            if same_direction >= config.max_same_direction {
                continue;
            }
            let stop_pct = if config.global_stop_pct > 0.0 {
                config.global_stop_pct
            } else {
                // 模型只给 ATR 区间的止损距离：取区间中点（等于原单点估计）× 信号时 ATR%，
                // 折算成价格百分比；ATR 不可得时退回 2%。
                let band_mid =
                    (entry.signal.stop_atr_band[0] + entry.signal.stop_atr_band[1]) / 2.0;
                let atr = dataset
                    .window(&entry.signal.symbol, entry.signal_ts, MODEL_ATR_PERIOD + 1)
                    .and_then(|bars| {
                        super::signal_path::atr_pct(
                            bars,
                            bars.len().saturating_sub(1),
                            MODEL_ATR_PERIOD,
                        )
                    });
                match atr {
                    Some(atr) => (band_mid * atr).clamp(0.5, 8.0),
                    None => 2.0,
                }
            };
            // 止损距离 × 杠杆超过保证金损失上限时跳过，避免高波动标的在止损前被强平。
            if stop_pct * config.leverage.max(1.0) > config.max_stop_margin_loss_pct {
                continue;
            }
            if wallet <= 0.0 {
                continue;
            }
            let leverage = config.leverage.max(1.0);
            let mut target_notional = wallet * config.margin_pct / 100.0 * leverage;
            // Flat 仓位缩放：只读外部 p_flat；缺失时保持原仓位。
            if config.flat_size_alpha > 0.0 {
                if let Some(p_flat) = flat_probs
                    .get(&(entry.signal.symbol.clone(), entry.signal_ts))
                    .copied()
                {
                    target_notional *= flat_size_multiplier(p_flat, config.flat_size_alpha);
                }
            }
            let existing_risk: f64 = positions
                .values()
                .map(|position| position.notional * position.stop_pct / 100.0)
                .sum();
            let notional = cap_notional_by_risk(
                wallet,
                target_notional,
                stop_pct,
                config.max_trade_risk_pct,
                existing_risk,
                config.max_portfolio_risk_pct,
            );
            if notional <= 0.0 {
                continue;
            }
            let margin = notional / leverage;
            let used_margin: f64 = positions.values().map(|position| position.margin).sum();
            if used_margin + margin > wallet * 0.95 {
                continue;
            }
            let qty = notional / opening_price;
            if !qty.is_finite() || qty <= 0.0 {
                continue;
            }
            let stop_price = match side {
                Side::Long => opening_price * (1.0 - stop_pct / 100.0),
                Side::Short => opening_price * (1.0 + stop_pct / 100.0),
            };
            let mut tp_pct = config.take_profit_pct.max(0.0);
            if tp_pct <= 0.0 && config.take_profit_rr > 0.0 {
                tp_pct = stop_pct * config.take_profit_rr;
            }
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
                    parent_key: None,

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

        let keys: Vec<String> = positions.keys().cloned().collect();
        for key in keys {
            let Some(position) = positions.get(&key) else {
                continue;
            };
            let symbol = position.symbol.clone();
            let Some(bar) = dataset.bar_at(&symbol, ts) else {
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
                let Some(position) = positions.remove(&key) else {
                    continue;
                };
                let is_main = position.parent_key.is_none();
                if is_main {
                    last_exit.insert(position.symbol.clone(), index);
                }
                let bars = index.saturating_sub(position.entry_index);
                let (trade, cash) = settle(position, price, ts, bars, reason, peak, trough, config);
                wallet += cash;
                trades.push(trade);
                // 主仓离场后，反向对冲腿立即按同一价格离场，避免裸反向仓。
                if is_main {
                    let hedge_keys: Vec<String> = positions
                        .iter()
                        .filter(|(_, other)| other.parent_key.as_deref() == Some(key.as_str()))
                        .map(|(hedge_key, _)| hedge_key.clone())
                        .collect();
                    for hedge_key in hedge_keys {
                        let Some(hedge) = positions.remove(&hedge_key) else {
                            continue;
                        };
                        let bars = index.saturating_sub(hedge.entry_index);
                        let (trade, cash) =
                            settle(hedge, price, ts, bars, "hedge_orphan", peak, trough, config);
                        wallet += cash;
                        trades.push(trade);
                    }
                }
            } else {
                let other_margin: f64 = positions
                    .iter()
                    .filter(|(other, _)| other.as_str() != key.as_str())
                    .map(|(_, position)| position.margin)
                    .sum();
                let has_hedge = positions
                    .values()
                    .any(|other| other.parent_key.as_deref() == Some(key.as_str()));
                let mut hedge: Option<Position> = None;
                if let Some(position) = positions.get_mut(&key) {
                    if position.parent_key.is_none() && !has_hedge {
                        // 亏损方向对冲优先于盈利对冲：接近止损时开反向腿。
                        hedge = maybe_open_loss_hedge(
                            position,
                            bar,
                            config,
                            wallet,
                            other_margin,
                            index,
                        )
                        .or_else(|| {
                            maybe_open_hedge(position, bar, config, wallet, other_margin, index)
                        });
                    }
                    position.peak = peak;
                    position.trough = trough;
                }
                if let Some(position) = hedge {
                    wallet -= position.entry_fee;
                    positions.insert(format!("{key}#hedge"), position);
                }
            }
        }

        // 3. 收盘后用模型生成信号，下一根开盘执行。
        if is_decision(index) {
            if index >= prefetched_until {
                let end = (index + SIGNAL_BATCH).min(timeline.len());
                let indices: Vec<usize> = (index..end)
                    .filter(|&candidate| is_decision(candidate))
                    .collect();
                let as_ofs: Vec<i64> = indices
                    .iter()
                    .map(|&candidate| timeline[candidate.saturating_sub(config.signal_shift_bars)])
                    .collect();
                let batch = crate::backtest::strategy::signals_batch(dataset, config, &as_ofs)?;
                for (candidate, signals) in indices.into_iter().zip(batch) {
                    prefetched.insert(candidate, signals);
                }
                prefetched_until = end;
            }
            let signal_index = index.saturating_sub(config.signal_shift_bars);
            let signal_as_of = timeline[signal_index];
            let signals = match prefetched.remove(&index) {
                Some(signals) => signals,
                None => crate::backtest::strategy::signals_at(dataset, config, signal_as_of)
                    .map_err(|error| format!("回测在 {signal_as_of} 生成信号失败: {error}"))?,
            };
            // 所有标的参与竞争：按模型评分从高到低排队，分数相同按标的名稳定排序。
            let mut ranked: Vec<&Signal> = signals.values().collect();
            ranked.sort_by(|left, right| {
                right
                    .score
                    .total_cmp(&left.score)
                    .then_with(|| left.symbol.cmp(&right.symbol))
            });
            for signal in ranked {
                let has_main = positions.values().any(|position| {
                    position.parent_key.is_none() && position.symbol == signal.symbol
                });
                if has_main
                    || pending
                        .iter()
                        .any(|entry| entry.signal.symbol == signal.symbol)
                {
                    continue;
                }
                pending.push(PendingEntry {
                    execute_index: index + 1 + config.execution.latency_bars,
                    signal_ts: signal_as_of,
                    signal: signal.clone(),
                });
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
        let keys: Vec<String> = positions.keys().cloned().collect();
        let last_index = timeline.len().saturating_sub(1);
        for key in keys {
            let Some(position) = positions.get(&key) else {
                continue;
            };
            let Some(bar) = dataset.bar_at(&position.symbol, last_ts) else {
                continue;
            };
            let Some(position) = positions.remove(&key) else {
                continue;
            };
            let bars = last_index.saturating_sub(position.entry_index);
            let (trade, cash) = settle(
                position,
                bar.close,
                last_ts,
                bars,
                "end_of_backtest",
                bar.high,
                bar.low,
                config,
            );
            wallet += cash;
            trades.push(trade);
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

/// 按给定价格结算仓位，返回成交记录与应回补到钱包的现金。
fn settle(
    position: Position,
    price: f64,
    ts: i64,
    bars: usize,
    reason: &str,
    peak: f64,
    trough: f64,
    config: &RunConfig,
) -> (Trade, f64) {
    let exit_price = costs::fill_price(price, position.side, false, &config.costs);
    let exit_fee = costs::fee(position.qty * exit_price, config.costs.taker_bps);
    let gross = (exit_price - position.entry) * position.qty * position.side.sign();
    let pnl = gross - position.entry_fee - exit_fee - position.funding;
    let mfe_pct =
        ((peak - position.entry) / position.entry * position.side.sign() * 100.0).max(0.0);
    let mae_pct =
        ((trough - position.entry) / position.entry * position.side.sign() * 100.0).min(0.0);
    let hedge_leg = position.parent_key.is_some();
    let trade = Trade {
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
        bars,
        exit_reason: reason.into(),
        stop_pct: position.stop_pct,
        tp_pct: position.tp_pct,
        model_version: position.model_version.clone(),
        hedge_leg,

        factor_scores: position.factor_scores.clone(),
        mfe_pct,
        mae_pct,
    };
    (trade, gross - exit_fee - position.funding)
}

/// 盈利接近止盈时开反向对冲腿；返回新仓位（手续费由调用方扣减）。
fn maybe_open_hedge(
    position: &Position,
    bar: &crate::backtest::data::Bar,
    config: &RunConfig,
    wallet: f64,
    other_margin: f64,
    index: usize,
) -> Option<Position> {
    if !config.profit_hedge_enabled || config.profit_hedge_ratio <= 0.0 || position.tp_price <= 0.0
    {
        return None;
    }
    let reward = (position.tp_price - position.entry).abs();
    if !reward.is_finite() || reward <= 0.0 {
        return None;
    }
    // 用 bar 的有利极端价判断是否进入“剩余距离 ≤ ratio”的触发区。
    let mark = match position.side {
        Side::Long => bar.high,
        Side::Short => bar.low,
    };
    if !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let remaining = (position.tp_price - mark).abs() / reward;
    let on_profit_side = match position.side {
        Side::Long => mark > position.entry && mark < position.tp_price,
        Side::Short => mark < position.entry && mark > position.tp_price,
    };
    if !on_profit_side || remaining > config.profit_hedge_trigger_ratio {
        return None;
    }
    let side = match position.side {
        Side::Long => Side::Short,
        Side::Short => Side::Long,
    };
    let entry_price = costs::fill_price(bar.close, side, true, &config.costs);
    if entry_price <= 0.0 {
        return None;
    }
    let qty = position.qty * config.profit_hedge_ratio;
    if !qty.is_finite() || qty <= 0.0 {
        return None;
    }
    let notional = qty * entry_price;
    let margin = notional / config.leverage.max(1.0);
    if other_margin + position.margin + margin > wallet * 0.95 {
        return None;
    }
    // 对冲腿继承主仓的止损/止盈百分比，不再使用固定的 1%/2%。
    if !position.entry.is_finite() || position.entry <= 0.0 {
        return None;
    }
    let stop_pct = (position.entry - position.stop_price).abs() / position.entry * 100.0;
    let tp_pct = if position.tp_price > 0.0 {
        (position.tp_price - position.entry).abs() / position.entry * 100.0
    } else {
        0.0
    };
    let (stop_price, tp_price) = match side {
        Side::Long => (
            entry_price * (1.0 - stop_pct / 100.0),
            if tp_pct > 0.0 {
                entry_price * (1.0 + tp_pct / 100.0)
            } else {
                0.0
            },
        ),
        Side::Short => (
            entry_price * (1.0 + stop_pct / 100.0),
            if tp_pct > 0.0 {
                entry_price * (1.0 - tp_pct / 100.0)
            } else {
                0.0
            },
        ),
    };
    Some(Position {
        symbol: position.symbol.clone(),
        side,
        entry: entry_price,
        qty,
        notional,
        margin,
        entry_ts: bar.close_time,
        entry_index: index,
        stop_price,
        tp_price,
        stop_pct,
        tp_pct,
        entry_fee: costs::fee(notional, config.costs.taker_bps),
        funding: 0.0,
        parent_key: Some(position.symbol.clone()),
        model_version: config.model_version.clone(),
        factor_scores: Vec::new(),
        peak: entry_price,
        trough: entry_price,
    })
}
/// 接近止损时开反向对冲腿；返回新仓位（手续费由调用方扣减）。
///
/// 对冲腿止盈放在主仓止损价，自身止损为主仓 R 的 `loss_hedge_stop_r` 倍，
/// 与实盘 `rescue::loss_hedge_levels` 口径一致。
fn maybe_open_loss_hedge(
    position: &Position,
    bar: &crate::backtest::data::Bar,
    config: &RunConfig,
    wallet: f64,
    other_margin: f64,
    index: usize,
) -> Option<Position> {
    if !config.loss_hedge_enabled || config.loss_hedge_ratio <= 0.0 || position.stop_price <= 0.0 {
        return None;
    }
    let risk = (position.entry - position.stop_price).abs();
    if !risk.is_finite() || risk <= 0.0 {
        return None;
    }
    // 用 bar 的不利极端价判断是否进入“剩余风险距离 ≤ ratio”的触发区。
    let mark = match position.side {
        Side::Long => bar.low,
        Side::Short => bar.high,
    };
    if !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let (on_loss_side, remaining) = match position.side {
        Side::Long => (
            mark < position.entry && mark > position.stop_price,
            (mark - position.stop_price) / risk,
        ),
        Side::Short => (
            mark > position.entry && mark < position.stop_price,
            (position.stop_price - mark) / risk,
        ),
    };
    if !on_loss_side || remaining > config.loss_hedge_trigger_ratio {
        return None;
    }
    let side = match position.side {
        Side::Long => Side::Short,
        Side::Short => Side::Long,
    };
    // 成交价取触发区边界；若 bar 开盘已在区内，则按开盘价成交。
    let trigger = match position.side {
        Side::Long => position.stop_price + risk * config.loss_hedge_trigger_ratio,
        Side::Short => position.stop_price - risk * config.loss_hedge_trigger_ratio,
    };
    let base = match position.side {
        Side::Long => bar.open.min(trigger),
        Side::Short => bar.open.max(trigger),
    };
    let entry_price = costs::fill_price(base, side, true, &config.costs);
    if entry_price <= 0.0 {
        return None;
    }
    let qty = position.qty * config.loss_hedge_ratio;
    if !qty.is_finite() || qty <= 0.0 {
        return None;
    }
    let notional = qty * entry_price;
    let margin = notional / config.leverage.max(1.0);
    if other_margin + position.margin + margin > wallet * 0.95 {
        return None;
    }
    let stop_r = config.loss_hedge_stop_r.clamp(0.1, 3.0);
    let stop_price = match side {
        Side::Long => entry_price - risk * stop_r,
        Side::Short => entry_price + risk * stop_r,
    };
    if !stop_price.is_finite() || stop_price <= 0.0 {
        return None;
    }
    // 止盈在主仓止损价；若已越过则不再挂止盈。
    let tp_price = match side {
        Side::Long if position.stop_price > entry_price => position.stop_price,
        Side::Short if position.stop_price < entry_price => position.stop_price,
        _ => 0.0,
    };
    let stop_pct = (stop_price - entry_price).abs() / entry_price * 100.0;
    let tp_pct = if tp_price > 0.0 {
        (tp_price - entry_price).abs() / entry_price * 100.0
    } else {
        0.0
    };
    Some(Position {
        symbol: position.symbol.clone(),
        side,
        entry: entry_price,
        qty,
        notional,
        margin,
        entry_ts: bar.close_time,
        entry_index: index,
        stop_price,
        tp_price,
        stop_pct,
        tp_pct,
        entry_fee: costs::fee(notional, config.costs.taker_bps),
        funding: 0.0,
        parent_key: Some(position.symbol.clone()),
        model_version: config.model_version.clone(),
        factor_scores: Vec::new(),
        peak: entry_price,
        trough: entry_price,
    })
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
    for position in positions.values() {
        let symbol = position.symbol.as_str();
        let from_points = dataset
            .funding
            .get(symbol)
            .map(|points| {
                // 按 ts 升序（`validate` 已校验）：区间用两次二分夹出来，
                // 不再每根 bar 从头扫整段资金费率历史。
                let start = points.partition_point(|point| point.ts <= previous_ts);
                let end = points.partition_point(|point| point.ts <= ts);
                points[start..end].iter().map(|point| point.rate).sum::<f64>()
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
            rates.insert(position.symbol.clone(), rate);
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

    #[test]
    fn risk_budget_caps_notional() {
        assert!(
            (cap_notional_by_risk(100.0, 1_000.0, 2.0, 5.0, 0.0, 0.0) - 250.0).abs() < 1e-9
        );
        assert!(
            (cap_notional_by_risk(100.0, 1_000.0, 2.0, 0.0, 4.0, 5.0) - 50.0).abs() < 1e-9
        );
        assert!(
            (cap_notional_by_risk(100.0, 1_000.0, 2.0, 0.0, 0.0, 0.0) - 1_000.0).abs() < 1e-9
        );
    }

    #[test]
    fn flat_size_multiplier_clamps_at_bounds() {
        assert!((flat_size_multiplier(0.20, 0.5) - 1.0).abs() < 1e-9);
        assert!((flat_size_multiplier(0.25, 0.5) - 1.0).abs() < 1e-9);
        assert!((flat_size_multiplier(0.375, 0.5) - 0.75).abs() < 1e-9);
        assert!((flat_size_multiplier(0.50, 0.5) - 0.5).abs() < 1e-9);
        assert!((flat_size_multiplier(0.90, 0.5) - 0.5).abs() < 1e-9);
        assert!((flat_size_multiplier(0.375, 0.0) - 1.0).abs() < 1e-9);
        assert!((flat_size_multiplier(f64::NAN, 0.5) - 1.0).abs() < 1e-9);
    }

    fn sample_position() -> Position {
        Position {
            symbol: "BTCUSDT".into(),
            side: Side::Long,
            entry: 100.0,
            qty: 1.0,
            notional: 100.0,
            margin: 33.333,
            entry_ts: 0,
            entry_index: 0,
            stop_price: 90.0,
            tp_price: 120.0,
            stop_pct: 10.0,
            tp_pct: 20.0,
            entry_fee: 0.05,
            funding: 0.0,
            parent_key: None,
            model_version: "test".into(),
            factor_scores: Vec::new(),
            peak: 100.0,
            trough: 100.0,
        }
    }

    fn sample_bar(open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar {
            open_time: 0,
            close_time: 3_600_000,
            open,
            high,
            low,
            close,
            volume: 1.0,
        }
    }

    #[test]
    fn loss_hedge_opens_opposite_leg_near_stop() {
        // 多头主仓 100 -> 90；价格跌到 91（剩余 1/10 风险）时开空头对冲。
        let position = sample_position();
        let bar = sample_bar(93.0, 93.5, 91.0, 92.0);
        let config = RunConfig {
            loss_hedge_enabled: true,
            ..RunConfig::default()
        };
        let hedge = maybe_open_loss_hedge(&position, &bar, &config, 1_000.0, 0.0, 5).unwrap();
        assert_eq!(hedge.side, Side::Short);
        assert!((hedge.qty - 0.5).abs() < 1e-9);
        assert_eq!(hedge.parent_key.as_deref(), Some("BTCUSDT"));
        // 止盈放在主仓止损价，自身止损 = 0.5 × 主仓 R。
        assert!((hedge.tp_price - 90.0).abs() < 1e-9);
        assert!((hedge.stop_price - (hedge.entry + 5.0)).abs() < 1e-9);
        assert!(hedge.tp_price < hedge.entry);
        assert!(hedge.stop_price > hedge.entry);
    }

    #[test]
    fn loss_hedge_requires_trigger_and_enabled_flag() {
        let position = sample_position();
        // 价格还没进入止损区时不开亏损对冲。
        let far = sample_bar(95.0, 96.0, 94.0, 95.0);
        let mut config = RunConfig {
            loss_hedge_enabled: true,
            ..RunConfig::default()
        };
        assert!(maybe_open_loss_hedge(&position, &far, &config, 1_000.0, 0.0, 1).is_none());
        let near = sample_bar(93.0, 93.5, 91.0, 92.0);
        config.loss_hedge_enabled = false;
        assert!(maybe_open_loss_hedge(&position, &near, &config, 1_000.0, 0.0, 1).is_none());
    }

    #[test]
    fn profit_hedge_opens_opposite_leg_near_take_profit() {
        let position = sample_position();
        let bar = sample_bar(116.0, 118.0, 115.0, 117.0);
        let config = RunConfig {
            profit_hedge_enabled: true,
            ..RunConfig::default()
        };
        let hedge = maybe_open_hedge(&position, &bar, &config, 1_000.0, 0.0, 5).unwrap();
        assert_eq!(hedge.side, Side::Short);
        assert!((hedge.qty - 0.5).abs() < 1e-9);
        assert_eq!(hedge.parent_key.as_deref(), Some("BTCUSDT"));
        // 主仓止损 10%、止盈 20%，子腿按自身成交价反向继承。
        assert!((hedge.stop_pct - 10.0).abs() < 1e-9);
        assert!((hedge.tp_pct - 20.0).abs() < 1e-9);
        assert!((hedge.stop_price - hedge.entry * 1.1).abs() < 1e-9);
        assert!((hedge.tp_price - hedge.entry * 0.8).abs() < 1e-9);
        assert!(hedge.tp_price < hedge.entry);
        assert!(hedge.stop_price > hedge.entry);
    }

    #[test]
    fn profit_hedge_requires_trigger_and_enabled_flag() {
        let position = sample_position();
        let far = sample_bar(110.0, 111.0, 109.0, 110.0);
        let mut config = RunConfig {
            profit_hedge_enabled: true,
            ..RunConfig::default()
        };
        assert!(maybe_open_hedge(&position, &far, &config, 1_000.0, 0.0, 1).is_none());
        let near = sample_bar(116.0, 118.0, 115.0, 117.0);
        config.profit_hedge_enabled = false;
        assert!(maybe_open_hedge(&position, &near, &config, 1_000.0, 0.0, 1).is_none());
    }
}
