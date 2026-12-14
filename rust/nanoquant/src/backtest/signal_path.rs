//! 单信号路径模拟器：一个信号 → 一笔独立交易。
//!
//! 与事件驱动引擎的区别：不受组合仓位上限、同向限制、保证金占用影响，
//! 因此衡量的是**信号本身**的期望，而不是信号 + 组合约束的混合结果。
//!
//! 决策只用 1h 数据（模型按 1h 校准），5m 只用于路径模拟。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::backtest::data::{Bar, Dataset};

/// 几何定义：止损按 ATR 倍数，止盈按 R 倍数。
#[derive(Debug, Clone, Serialize)]
pub struct GeometrySpec {
    pub name: String,
    /// 止损 = sl_atr_mult × ATR14(1h)，即 1R。
    pub sl_atr_mult: f64,
    /// 止盈 = tp_r_mult × R。
    pub tp_r_mult: f64,
}

impl GeometrySpec {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "g1" => Some(Self { name: "g1".into(), sl_atr_mult: 1.2, tp_r_mult: 1.0 }),
            "g2" => Some(Self { name: "g2".into(), sl_atr_mult: 1.2, tp_r_mult: 2.0 }),
            "g3" => Some(Self { name: "g3".into(), sl_atr_mult: 2.0, tp_r_mult: 1.25 }),
            _ => None,
        }
    }
}

/// 成本档案。
#[derive(Debug, Clone, Serialize)]
pub struct CostPreset {
    pub name: String,
    pub fee_bps: f64,
    pub slippage_bps: f64,
    pub spread_bps: f64,
    pub fill_rate: f64,
}

impl CostPreset {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "taker" => Some(Self {
                name: "taker".into(),
                fee_bps: 5.0,
                slippage_bps: 1.0,
                spread_bps: 2.0,
                fill_rate: 1.0,
            }),
            "maker" => Some(Self {
                name: "maker".into(),
                fee_bps: 2.0,
                slippage_bps: 0.0,
                spread_bps: 0.0,
                fill_rate: 1.0,
            }),
            "maker_stress" => Some(Self {
                name: "maker_stress".into(),
                fee_bps: 2.0,
                slippage_bps: 2.0,
                spread_bps: 0.0,
                fill_rate: 0.7,
            }),
            _ => None,
        }
    }

    /// 往返总成本（bps）：双边手续费 + 双边滑点 + 一次点差。
    pub fn round_trip_bps(&self) -> f64 {
        2.0 * (self.fee_bps + self.slippage_bps) + self.spread_bps
    }
}

#[derive(Debug, Clone)]
pub struct SignalPathConfig {
    pub start_ts: i64,
    pub end_ts: i64,
    pub thresholds: Vec<f64>,
    pub geometries: Vec<GeometrySpec>,
    pub costs: Vec<CostPreset>,
    pub atr_period: usize,
    pub time_stop_bars: usize,
    pub decision_interval_ms: i64,
    pub window_label: String,
    pub bootstrap_iters: usize,
    pub seed: u64,
    pub funding: bool,
    pub flat_baseline: bool,
    pub low_threshold: f64,
}

impl Default for SignalPathConfig {
    fn default() -> Self {
        Self {
            start_ts: 0,
            end_ts: i64::MAX,
            thresholds: vec![0.48, 0.52, 0.56, 0.60],
            geometries: vec![GeometrySpec::from_name("g3").expect("g3")],
            costs: vec![CostPreset::from_name("taker").expect("taker")],
            atr_period: 14,
            time_stop_bars: 8,
            decision_interval_ms: 3_600_000,
            window_label: "down".into(),
            bootstrap_iters: 2000,
            seed: 42,
            funding: false,
            flat_baseline: false,
            low_threshold: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeRow {
    pub window: String,
    pub symbol: String,
    pub side: String,
    pub score: f64,
    pub geometry: String,
    pub cost: String,
    pub entry_ts: i64,
    pub exit_ts: i64,
    pub entry: f64,
    pub exit: f64,
    pub atr_pct: f64,
    pub risk_pct: f64,
    pub gross_r: f64,
    pub cost_r: f64,
    pub net_r: f64,
    pub mfe_r: f64,
    pub mae_r: f64,
    pub bars: usize,
    pub exit_reason: String,
    pub filled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolStat {
    pub symbol: String,
    pub trades: usize,
    pub mean_net_r: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CellStats {
    pub side: String,
    pub threshold: f64,
    pub geometry: String,
    pub cost: String,
    pub signals: usize,
    pub fills: usize,
    pub no_fill: usize,
    pub fill_rate: f64,
    pub win_rate: f64,
    pub payoff: f64,
    pub mean_net_r: f64,
    pub std_net_r: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub t_value: f64,
    pub p_value: f64,
    pub timeout_ratio: f64,
    pub exits: BTreeMap<String, usize>,
    pub symbols: Vec<SymbolStat>,
    pub positive_symbol_ratio: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalPathOutcome {
    pub trades: Vec<TradeRow>,
    pub cells: Vec<CellStats>,
    pub flat_baseline: Option<serde_json::Value>,
}

/// ATR 百分比（简单平均 TR），只使用 `index` 及之前的 bar。
pub fn atr_pct(bars: &[Bar], index: usize, period: usize) -> Option<f64> {
    if period == 0 || index < period {
        return None;
    }
    let mut sum = 0.0;
    for position in index + 1 - period..=index {
        let current = &bars[position];
        let previous_close = if position == 0 {
            current.close
        } else {
            bars[position - 1].close
        };
        let true_range = (current.high - current.low)
            .max((current.high - previous_close).abs())
            .max((current.low - previous_close).abs());
        sum += true_range;
    }
    let close = bars[index].close;
    if close <= 0.0 {
        return None;
    }
    let value = sum / period as f64 / close * 100.0;
    value.is_finite().then_some(value)
}

fn bar_index(bars: &[Bar], ts: i64) -> Option<usize> {
    bars.binary_search_by_key(&ts, |bar| bar.close_time).ok()
}

/// 单个信号的路径结果。
pub struct PathOutcome {
    pub exit_ts: i64,
    pub exit: f64,
    pub gross_r: f64,
    pub mfe_r: f64,
    pub mae_r: f64,
    pub bars: usize,
    pub exit_reason: &'static str,
}

/// 从入场时刻起逐根 5m 模拟；跳空按开盘价，同根双触按止损。
#[allow(clippy::too_many_arguments)]
pub fn simulate_path(
    path_bars: &[Bar],
    entry_ts: i64,
    deadline: i64,
    entry: f64,
    stop: f64,
    tp: f64,
    direction: f64,
    risk: f64,
) -> Option<PathOutcome> {
    if path_bars.is_empty() || risk <= 0.0 || entry <= 0.0 {
        return None;
    }
    let start = path_bars.partition_point(|bar| bar.close_time <= entry_ts);
    let mut mfe = 0.0f64;
    let mut mae = 0.0f64;
    let mut count = 0usize;
    let mut last_close = entry;
    let mut last_ts = entry_ts;
    for bar in &path_bars[start.min(path_bars.len())..] {
        if bar.close_time > deadline {
            break;
        }
        count += 1;
        last_close = bar.close;
        last_ts = bar.close_time;
        // 跳空：开盘即穿越按开盘价成交。
        let gap = if direction > 0.0 {
            if bar.open <= stop {
                Some((bar.open, "stop"))
            } else if bar.open >= tp {
                Some((bar.open, "tp"))
            } else {
                None
            }
        } else if bar.open >= stop {
            Some((bar.open, "stop"))
        } else if bar.open <= tp {
            Some((bar.open, "tp"))
        } else {
            None
        };
        if let Some((price, reason)) = gap {
            let move_r = direction * (price - entry) / risk;
            mfe = mfe.max(move_r);
            mae = mae.min(move_r);
            return Some(PathOutcome {
                exit_ts: bar.close_time,
                exit: price,
                gross_r: move_r,
                mfe_r: mfe,
                mae_r: mae,
                bars: count,
                exit_reason: reason,
            });
        }
        // 先止损后止盈，与引擎保守口径一致。
        let hit_stop = if direction > 0.0 { bar.low <= stop } else { bar.high >= stop };
        if hit_stop {
            let move_r = direction * (stop - entry) / risk;
            mfe = mfe.max(move_r);
            mae = mae.min(move_r);
            return Some(PathOutcome {
                exit_ts: bar.close_time,
                exit: stop,
                gross_r: move_r,
                mfe_r: mfe,
                mae_r: mae,
                bars: count,
                exit_reason: "stop",
            });
        }
        let hit_tp = if direction > 0.0 { bar.high >= tp } else { bar.low <= tp };
        if hit_tp {
            let move_r = direction * (tp - entry) / risk;
            mfe = mfe.max(move_r);
            mae = mae.min(move_r);
            return Some(PathOutcome {
                exit_ts: bar.close_time,
                exit: tp,
                gross_r: move_r,
                mfe_r: mfe,
                mae_r: mae,
                bars: count,
                exit_reason: "tp",
            });
        }
        let favorable = if direction > 0.0 {
            (bar.high - entry) / risk
        } else {
            (entry - bar.low) / risk
        };
        let adverse = if direction > 0.0 {
            (bar.low - entry) / risk
        } else {
            (entry - bar.high) / risk
        };
        mfe = mfe.max(favorable);
        mae = mae.min(adverse);
    }
    if count == 0 {
        return None;
    }
    let move_r = direction * (last_close - entry) / risk;
    Some(PathOutcome {
        exit_ts: last_ts,
        exit: last_close,
        gross_r: move_r,
        mfe_r: mfe.max(move_r),
        mae_r: mae.min(move_r),
        bars: count,
        exit_reason: "timeout",
    })
}

/// 确定性成交判定（maker 压测用）：同一 seed+symbol+ts 结果固定。
pub fn filled(seed: u64, symbol: &str, ts: i64, rate: f64) -> bool {
    if rate >= 1.0 {
        return true;
    }
    let mut hash = seed ^ 0x9E37_79B9_7F4A_7C15;
    for byte in symbol.as_bytes() {
        hash = hash.wrapping_mul(1099511628211).wrapping_add(*byte as u64);
    }
    hash = hash.wrapping_mul(1099511628211).wrapping_add(ts as u64);
    let value = (hash >> 11) as f64 / (1u64 << 53) as f64;
    value < rate
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

fn normal_cdf(value: f64) -> f64 {
    // Abramowitz-Stegun 7.1.26 近似，误差 < 1.5e-7。
    let x = value.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let poly = t * (0.254829592
        + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let erf = 1.0 - poly * (-x * x).exp();
    let cdf = 0.5 * (1.0 + erf);
    if value >= 0.0 {
        cdf
    } else {
        1.0 - cdf
    }
}

/// 按入场日分块 bootstrap 的均值置信区间与标准误。
fn block_bootstrap(rows: &[(i64, f64)], iters: usize, seed: u64) -> (f64, f64, f64) {
    if rows.len() < 8 || iters == 0 {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let mut blocks: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for (day, value) in rows {
        blocks.entry(*day).or_default().push(*value);
    }
    let days: Vec<Vec<f64>> = blocks.into_values().collect();
    if days.len() < 4 {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let mut rng = Rng(seed | 1);
    let mut means = Vec::with_capacity(iters);
    for _ in 0..iters {
        let mut sum = 0.0;
        let mut count = 0usize;
        for _ in 0..days.len() {
            let picked = &days[rng.below(days.len())];
            sum += picked.iter().sum::<f64>();
            count += picked.len();
        }
        means.push(sum / count.max(1) as f64);
    }
    means.sort_by(|left, right| left.total_cmp(right));
    let low = means[(iters as f64 * 0.025) as usize];
    let high = means[((iters as f64 * 0.975) as usize).min(iters - 1)];
    let mean = means.iter().sum::<f64>() / iters as f64;
    let variance = means.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / iters as f64;
    (low, high, variance.sqrt())
}

/// 主流程：逐决策时刻生成信号，再按几何 × 成本模拟路径并汇总。
#[allow(clippy::too_many_arguments)]
pub fn run(
    decision: &Dataset,
    path: &Dataset,
    config: &SignalPathConfig,
    run_config: &crate::backtest::RunConfig,
    weights: Option<&nq_qxqy::weights::Weights>,
    plugins_path: Option<&std::path::Path>,
) -> Result<SignalPathOutcome, String> {
    let _ = config.funding; // funding 数据缺失时统一记 0，并在 inventory 标注
    let timeline: Vec<i64> = decision
        .timeline(config.start_ts, config.end_ts)
        .into_iter()
        .filter(|ts| ts % config.decision_interval_ms == config.decision_interval_ms - 1)
        .collect();
    if timeline.is_empty() {
        return Err("决策窗口内没有 1h bar".into());
    }
    let mut weights = weights.cloned();
    if let Some(item) = weights.as_mut() {
        item.threshold = config.low_threshold as f32;
    }
    let mut trades: Vec<TradeRow> = Vec::new();
    let mut flat_pairs: Vec<(f64, f64, u8)> = Vec::new();
    let mut evaluated = 0usize;

    for ts in &timeline {
        let frame = match crate::backtest::strategy::build_frame(decision, run_config, *ts) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(_) => continue,
        };
        // 与回测主入口同一套路由：含证据分支的权重走统一路径。
        let batch = crate::backtest::strategy::evaluate_frame_routed(
            &frame,
            &BTreeMap::new(),
            weights.as_ref(),
            plugins_path,
        )
        .map_err(|error| format!("模型评估失败: {error}"))?;
        evaluated += 1;
        let atrs: Vec<f64> = frame
            .symbols
            .iter()
            .map(|symbol| {
                decision
                    .bars
                    .get(&symbol.symbol)
                    .and_then(|bars| bar_index(bars, *ts))
                    .and_then(|index| atr_pct(
                        decision.bars.get(&symbol.symbol).map(Vec::as_slice).unwrap_or(&[]),
                        index,
                        config.atr_period,
                    ))
                    .unwrap_or(f64::NAN)
            })
            .collect();
        let atr_median = {
            let mut values: Vec<f64> = atrs.iter().copied().filter(|value| value.is_finite()).collect();
            values.sort_by(|left, right| left.total_cmp(right));
            if values.is_empty() { f64::NAN } else { values[values.len() / 2] }
        };
        for signal in &batch.signals {
            let (direction, score) = match signal.action {
                nanoquant_model_sdk::Action::Long => (1.0, signal.score),
                nanoquant_model_sdk::Action::Short => (-1.0, signal.score),
                nanoquant_model_sdk::Action::Flat => continue,
            };
            if score < config.low_threshold {
                continue;
            }
            let Some(bars) = decision.bars.get(&signal.symbol) else {
                continue;
            };
            let Some(index) = bar_index(bars, *ts) else {
                continue;
            };
            let Some(atr) = atr_pct(bars, index, config.atr_period) else {
                continue;
            };
            if !atr.is_finite() || atr <= 0.0 {
                continue;
            }
            let Some(entry_bar) = bars.get(index + 1) else {
                continue;
            };
            let entry = entry_bar.open;
            if entry <= 0.0 {
                continue;
            }
            if config.flat_baseline {
                let p_flat = signal
                    .factor_scores
                    .iter()
                    .find(|(name, _)| name == "seq.p_flat")
                    .map(|(_, value)| *value)
                    .unwrap_or(f64::NAN);
                if p_flat.is_finite() {
                    let sdk: Vec<nanoquant_model_sdk::Bar> = bars
                        .iter()
                        .map(|bar| nanoquant_model_sdk::Bar {
                            open_time: bar.open_time,
                            close_time: bar.close_time,
                            open: bar.open,
                            high: bar.high,
                            low: bar.low,
                            close: bar.close,
                            volume: bar.volume,
                        })
                        .collect();
                    if let Some(label) = crate::signal_model::seq_dataset::label_at(
                        &sdk,
                        index,
                        crate::signal_model::seq_dataset::LABEL_STOP_ATR,
                        config.time_stop_bars,
                    ) {
                        flat_pairs.push((p_flat, atr, label));
                    }
                }
            }
            let Some(path_bars) = path.bars.get(&signal.symbol) else {
                continue;
            };
            let deadline = ts + config.time_stop_bars as i64 * config.decision_interval_ms;
            let risk_pct = atr * config.geometries[0].sl_atr_mult / 100.0;
            if risk_pct <= 0.0 {
                continue;
            }
            for geometry in &config.geometries {
                let distance = entry * atr / 100.0 * geometry.sl_atr_mult;
                let stop = entry - direction * distance;
                let tp = entry + direction * distance * geometry.tp_r_mult;
                let Some(outcome) =
                    simulate_path(path_bars, *ts, deadline, entry, stop, tp, direction, distance)
                else {
                    continue;
                };
                for cost in &config.costs {
                    let filled_flag = filled(config.seed, &signal.symbol, *ts, cost.fill_rate);
                    let cost_r = cost.round_trip_bps() / 10_000.0 / (distance / entry);
                    trades.push(TradeRow {
                        window: config.window_label.clone(),
                        symbol: signal.symbol.clone(),
                        side: if direction > 0.0 { "long".into() } else { "short".into() },
                        score,
                        geometry: geometry.name.clone(),
                        cost: cost.name.clone(),
                        entry_ts: *ts,
                        exit_ts: outcome.exit_ts,
                        entry,
                        exit: outcome.exit,
                        atr_pct: atr,
                        risk_pct: distance / entry * 100.0,
                        gross_r: outcome.gross_r,
                        cost_r,
                        net_r: outcome.gross_r - cost_r,
                        mfe_r: outcome.mfe_r,
                        mae_r: outcome.mae_r,
                        bars: outcome.bars,
                        exit_reason: outcome.exit_reason.to_string(),
                        filled: filled_flag,
                    });
                }
            }
            let _ = (atr_median, risk_pct);
        }
    }
    if trades.is_empty() {
        return Err(format!("没有产生任何交易（评估 {evaluated} 个时刻）"));
    }
    let cells = aggregate(&trades, config);
    let flat_baseline = if config.flat_baseline && !flat_pairs.is_empty() {
        Some(flat_baseline_json(&flat_pairs))
    } else {
        None
    };
    Ok(SignalPathOutcome { trades, cells, flat_baseline })
}

fn aggregate(trades: &[TradeRow], config: &SignalPathConfig) -> Vec<CellStats> {
    let mut cells = Vec::new();
    let sides = ["long", "short"];
    for side in sides {
        for threshold in &config.thresholds {
            for geometry in &config.geometries {
                for cost in &config.costs {
                    let picked: Vec<&TradeRow> = trades
                        .iter()
                        .filter(|row| {
                            row.side == side
                                && row.geometry == geometry.name
                                && row.cost == cost.name
                                && row.score >= *threshold
                        })
                        .collect();
                    if picked.is_empty() {
                        continue;
                    }
                    let fills: Vec<&TradeRow> = picked.iter().copied().filter(|row| row.filled).collect();
                    let no_fill = picked.len() - fills.len();
                    let values: Vec<f64> = fills.iter().map(|row| row.net_r).collect();
                    if values.len() < 5 {
                        continue;
                    }
                    let mean = values.iter().sum::<f64>() / values.len() as f64;
                    let variance = values.iter().map(|value| (value - mean).powi(2)).sum::<f64>()
                        / values.len() as f64;
                    let std = variance.sqrt();
                    let wins: Vec<f64> = values.iter().copied().filter(|value| *value > 0.0).collect();
                    let losses: Vec<f64> = values.iter().copied().filter(|value| *value <= 0.0).collect();
                    let payoff = if wins.is_empty() || losses.is_empty() {
                        0.0
                    } else {
                        (wins.iter().sum::<f64>() / wins.len() as f64)
                            / (losses.iter().sum::<f64>() / losses.len() as f64).abs()
                    };
                    let rows: Vec<(i64, f64)> = fills
                        .iter()
                        .map(|row| (row.entry_ts.div_euclid(86_400_000), row.net_r))
                        .collect();
                    let (ci_low, ci_high, se) =
                        block_bootstrap(&rows, config.bootstrap_iters, config.seed);
                    let t_value = if se.is_finite() && se > 0.0 { mean / se } else { f64::NAN };
                    let p_value = if t_value.is_finite() {
                        2.0 * (1.0 - normal_cdf(t_value.abs()))
                    } else {
                        f64::NAN
                    };
                    let mut exits: BTreeMap<String, usize> = BTreeMap::new();
                    for row in &fills {
                        *exits.entry(row.exit_reason.clone()).or_insert(0) += 1;
                    }
                    let timeout = exits.get("timeout").copied().unwrap_or(0) as f64
                        / fills.len().max(1) as f64;
                    let mut by_symbol: BTreeMap<String, Vec<f64>> = BTreeMap::new();
                    for row in &fills {
                        by_symbol.entry(row.symbol.clone()).or_default().push(row.net_r);
                    }
                    let symbols: Vec<SymbolStat> = by_symbol
                        .into_iter()
                        .map(|(symbol, items)| SymbolStat {
                            symbol,
                            trades: items.len(),
                            mean_net_r: items.iter().sum::<f64>() / items.len() as f64,
                        })
                        .collect();
                    let eligible: Vec<&SymbolStat> =
                        symbols.iter().filter(|item| item.trades >= 20).collect();
                    let positive = eligible.iter().filter(|item| item.mean_net_r > 0.0).count();
                    let positive_ratio = if eligible.is_empty() {
                        0.0
                    } else {
                        positive as f64 / eligible.len() as f64
                    };
                    cells.push(CellStats {
                        threshold: *threshold,
                        geometry: geometry.name.clone(),
                        cost: cost.name.clone(),
                        signals: picked.len(),
                        fills: fills.len(),
                        no_fill,
                        fill_rate: fills.len() as f64 / picked.len().max(1) as f64,
                        win_rate: wins.len() as f64 / values.len() as f64,
                        payoff,
                        mean_net_r: mean,
                        std_net_r: std,
                        ci_low,
                        ci_high,
                        t_value,
                        p_value,
                        timeout_ratio: timeout,
                        exits,
                        symbols,
                        positive_symbol_ratio: positive_ratio,
                        side: side.to_string(),
                    });
                }
            }
        }
    }
    cells
}

fn flat_baseline_json(pairs: &[(f64, f64, u8)]) -> serde_json::Value {
    let positives = pairs.iter().filter(|(_, _, label)| *label == 2).count();
    if positives == 0 || positives == pairs.len() {
        return serde_json::json!({"available": false, "reason": "flat 标签退化"});
    }
    let p_flat_auc = auc(&pairs.iter().map(|item| item.0).collect::<Vec<_>>(), pairs);
    let mut atr_values: Vec<f64> = pairs.iter().map(|item| item.1).collect();
    atr_values.sort_by(|left, right| left.total_cmp(right));
    let mut ranks = BTreeMap::new();
    for (position, value) in atr_values.iter().enumerate() {
        ranks.entry(value.to_bits()).or_insert(position as f64);
    }
    let atr_scores: Vec<f64> = pairs
        .iter()
        .map(|item| ranks.get(&item.1.to_bits()).copied().unwrap_or(0.0))
        .collect();
    let atr_auc = auc(&atr_scores, pairs);
    serde_json::json!({
        "available": true,
        "samples": pairs.len(),
        "flat_positive": positives,
        "flat_auc_p_model": p_flat_auc,
        "flat_auc_atr_quantile": atr_auc,
        "increment": p_flat_auc - atr_auc,
    })
}

fn auc(scores: &[f64], pairs: &[(f64, f64, u8)]) -> f64 {
    let mut indexed: Vec<(f64, bool)> = scores
        .iter()
        .zip(pairs.iter())
        .filter(|(score, _)| score.is_finite())
        .map(|(score, (_, _, label))| (*score, *label == 2))
        .collect();
    if indexed.is_empty() {
        return 0.0;
    }
    indexed.sort_by(|left, right| left.0.total_cmp(&right.0));
    let positives = indexed.iter().filter(|item| item.1).count() as f64;
    let negatives = indexed.len() as f64 - positives;
    if positives == 0.0 || negatives == 0.0 {
        return 0.0;
    }
    let mut rank_sum = 0.0;
    let mut cursor = 0usize;
    while cursor < indexed.len() {
        let mut end = cursor + 1;
        while end < indexed.len() && indexed[end].0 == indexed[cursor].0 {
            end += 1;
        }
        let midpoint = (cursor as f64 + (end - 1) as f64) / 2.0 + 1.0;
        for item in &indexed[cursor..end] {
            if item.1 {
                rank_sum += midpoint;
            }
        }
        cursor = end;
    }
    (rank_sum - positives * (positives + 1.0) / 2.0) / (positives * negatives)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn bar(close_time: i64, open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar {
            open_time: close_time - 300_000,
            close_time,
            open,
            high,
            low,
            close,
            volume: 1.0,
        }
    }

    #[test]
    fn same_bar_touches_stop_first() {
        let bars = vec![bar(300_000, 100.0, 120.0, 80.0, 110.0)];
        let outcome = simulate_path(&bars, 0, 1_000_000, 100.0, 95.0, 105.0, 1.0, 5.0).unwrap();
        assert_eq!(outcome.exit_reason, "stop");
        assert!((outcome.gross_r + 1.0).abs() < 1e-9);
    }

    #[test]
    fn gap_through_stop_fills_at_open() {
        let bars = vec![bar(300_000, 90.0, 92.0, 88.0, 91.0)];
        let outcome = simulate_path(&bars, 0, 1_000_000, 100.0, 95.0, 105.0, 1.0, 5.0).unwrap();
        assert_eq!(outcome.exit_reason, "stop");
        assert!((outcome.exit - 90.0).abs() < 1e-9);
        assert!((outcome.gross_r + 2.0).abs() < 1e-9);
    }

    #[test]
    fn time_stop_exits_on_deadline_close() {
        let bars = vec![
            bar(300_000, 100.0, 101.0, 99.0, 100.5),
            bar(600_000, 100.5, 101.0, 100.0, 100.8),
            bar(900_000, 100.8, 101.0, 100.4, 100.6),
        ];
        // deadline = 600_000，只能走前两根
        let outcome = simulate_path(&bars, 0, 600_000, 100.0, 95.0, 105.0, 1.0, 5.0).unwrap();
        assert_eq!(outcome.exit_reason, "timeout");
        assert_eq!(outcome.bars, 2);
        assert!((outcome.exit - 100.8).abs() < 1e-9);
    }

    #[test]
    fn atr_is_causal() {
        let bars = vec![
            bar(300_000, 100.0, 110.0, 90.0, 100.0),
            bar(600_000, 100.0, 102.0, 98.0, 101.0),
        ];
        let value = atr_pct(&bars, 1, 1).unwrap();
        // 只用第 2 根：TR=4，close=101 → 3.9604%
        assert!((value - 4.0 / 101.0 * 100.0).abs() < 1e-9, "{value}");
    }

    #[test]
    fn fill_is_deterministic() {
        let a = filled(7, "BTCUSDT", 1_700_000_000_000, 0.7);
        let b = filled(7, "BTCUSDT", 1_700_000_000_000, 0.7);
        assert_eq!(a, b);
        assert!(filled(7, "BTCUSDT", 1_700_000_000_000, 1.0));
    }

    #[test]
    fn cost_presets_round_trip() {
        let taker = CostPreset::from_name("taker").unwrap();
        assert!((taker.round_trip_bps() - 14.0).abs() < 1e-9);
        let maker = CostPreset::from_name("maker").unwrap();
        assert!((maker.round_trip_bps() - 4.0).abs() < 1e-9);
        let stress = CostPreset::from_name("maker_stress").unwrap();
        assert!((stress.round_trip_bps() - 8.0).abs() < 1e-9);
    }
}
