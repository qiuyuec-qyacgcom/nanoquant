//! 事件驱动回测引擎：下一根开盘成交、止损/止盈/强平/超时、逐仓组合风控。
//!
//! 强平、止损、止盈顺序按保守原则：强平 -> 止损 -> 止盈 -> 超时。
//! 同一根 bar 同时触发止损和止盈时，按止损成交。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use nanoquant_model_sdk::{Action, Signal};

use crate::backtest::costs;
use crate::backtest::data::{Bar, Dataset};
use crate::backtest::metrics;
use crate::backtest::{ExecutionMode, RunConfig, RunResult, Side, Trade};
use crate::liquidation_risk::LiquidationRiskCfg;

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
    expected_edge_bps: f64,
    estimated_funding_cost_bps: f64,
    estimated_funding_slots: usize,
    estimated_net_edge_bps: f64,
    peak: f64,
    trough: f64,
    /// 初始风险（1R）：入场价到初始止损价的距离。止损上移后仍按它算 R。
    initial_risk: f64,
    /// 分批止盈已平掉的现金（毛利 - 手续费），已落袋，不在最终成交里重复计算。
    realized_pnl: f64,
    /// 分批止盈那一腿的手续费。
    partial_fee: f64,
    /// 是否已经执行过分批止盈（只做一次）。
    partial_taken: bool,
    /// 上次清算级联主动降仓的时间（ms）；用于冷却。
    cascade_reduced_at: i64,
    /// 初始下单数量：分批止盈后仓位会变小，成交记录仍按初始量报。
    initial_qty: f64,
    /// 参考入场价（未含滑点与点差）：用于把执行成本从策略边际里拆出来。
    entry_ref: f64,
    /// 分批止盈那一腿的参考价毛利（USDT）：按参考价计算的价格变动。
    partial_gross_ref: f64,
    /// 分批止盈那一腿的成交价毛利（USDT）：与参考价口径之差即该腿的执行成本。
    partial_gross_fill: f64,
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
/// 结算时刻表：每个标的的资金费结算时刻（ms）。
///
/// 资金费历史的时间戳就是结算时刻，结算间隔按标的而异（4h / 8h / 1h，
/// 触及费率上限还会静默缩到 1h），所以必须逐标的取自己的时刻表，不能按
/// 固定的 UTC 整点硬编码。
fn settlement_schedule(dataset: &Dataset) -> BTreeMap<String, Vec<i64>> {
    dataset
        .funding
        .iter()
        .map(|(symbol, points)| (symbol.clone(), points.iter().map(|point| point.ts).collect()))
        .collect()
}

/// 该时刻是否落在某标的的结算窗口内（前后 `window_ms`）。
fn near_settlement(
    schedule: &BTreeMap<String, Vec<i64>>,
    symbol: &str,
    ts: i64,
    window_ms: i64,
) -> bool {
    if window_ms <= 0 {
        return false;
    }
    let Some(points) = schedule.get(symbol) else {
        return false;
    };
    let index = points.partition_point(|point| *point <= ts + window_ms);
    index > 0 && points[index - 1] >= ts - window_ms
}

/// 确定性伪随机（xorshift64*）：随机入场孪生体必须同种子同结果。
fn next_random(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// 随机入场信号：标的与方向都随机；止损区间用线上同一套 ATR 倍数，
/// 保证孪生体与主策略的出场几何一致（否则比的不是入场信号）。
fn random_entry_signal(symbols: &[String], state: &mut u64) -> Option<Signal> {
    if symbols.is_empty() {
        return None;
    }
    let index = (next_random(state) % symbols.len() as u64) as usize;
    let symbol = symbols[index].clone();
    let action = if next_random(state).is_multiple_of(2) {
        Action::Long
    } else {
        Action::Short
    };
    Some(Signal {
        symbol,
        action,
        score: 0.5,
        expected_edge_bps: 0.0,
        horizon_bars: 4,
        max_hold_minutes: 240,
        direction_probs: [0.0; 3],
        direction_strength: 0,
        stop_atr_band: [2.0, 2.0],
        factor_scores: Vec::new(),
        plan_band: None,
    })
}

/// 止盈距离（价格百分比）：线上口径 `max(take_profit_atr_mult × ATR%, 止损距离 × 盈亏比下限)`。
///
/// 缺了这一条，回测会退化成「只有止损、没有止盈」：胜率与实盘完全对不上，
/// 参数扫描也会得出反向结论。
fn take_profit_pct_by_model(
    stop_pct: f64,
    atr_pct: Option<f64>,
    exit: &crate::backtest::ExitModel,
) -> f64 {
    let by_mult = exit.take_profit_atr_mult * atr_pct.unwrap_or(0.0);
    let by_ratio = stop_pct * exit.min_reward_risk_ratio.max(0.0);
    by_mult.max(by_ratio)
}

/// 某根 bar 的出场决策：整仓离场 / 分批止盈 / 止损上移到成本线。
///
/// 顺序与线上 `manage::manage` 一致：强平 → 止损 → 分批止盈 → 止盈 → 超时 →
/// 移动止损 → 陈旧退出。分批止盈与保本上移共用线上同一个「首个目标 R」。
#[derive(Debug, Clone, PartialEq)]
struct ExitDecision {
    /// 整仓离场：成交价 + 原因。
    exit: Option<(f64, &'static str)>,
    /// 本根需要分批平掉的数量。
    partial_qty: f64,
    /// 是否把止损上移到成本线。
    breakeven: bool,
}

fn decide_exit(
    position: &Position,
    bar: &Bar,
    peak: f64,
    index: usize,
    ts: i64,
    config: &RunConfig,
    latest_scores: &BTreeMap<String, f64>,
) -> ExitDecision {
    let mut exit: Option<(f64, &'static str)> = None;
    let mut partial_qty = 0.0;
    let mut breakeven = false;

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
    // 分批止盈与保本：R 按当根最有利价判定（线上是标记价逐秒判定）。
    let favorable = match position.side {
        Side::Long => bar.high,
        Side::Short => bar.low,
    };
    let r_favorable =
        (favorable - position.entry) * position.side.sign() / position.initial_risk.max(1e-9);
    if exit.is_none()
        && config.exit.partial_tp_at_r > 0.0
        && !position.partial_taken
        && r_favorable >= config.exit.partial_tp_at_r
    {
        let ratio = config.exit.partial_tp_ratio.clamp(0.0, 1.0);
        partial_qty = position.qty * ratio;
        if partial_qty > 0.0 {
            breakeven = true;
        }
    }
    if exit.is_none()
        && config.exit.breakeven_at_r > 0.0
        && r_favorable >= config.exit.breakeven_at_r
    {
        breakeven = true;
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
    if exit.is_none() && config.exit.max_hold_hours > 0.0 {
        // 线上按小时计（max_hold_hours）；回测按 bar 计的 max_hold_bars 只在权重
        // 带固定持有根数时生效，两者取先到者。
        let age_hours = (ts - position.entry_ts) as f64 / 3_600_000.0;
        if age_hours >= config.exit.max_hold_hours {
            exit = Some((bar.close, "timeout"));
        }
    }
    if exit.is_none()
        && config.exit.trailing_pct > 0.0
        && config.exit.trailing_arm_r > 0.0
        && position.entry > 0.0
    {
        // 移动止损：峰值达到启动 R 后，回撤 trailing_pct 即按收盘价离场。
        let risk = position.initial_risk.max(1e-9);
        let favor = (peak - position.entry) * position.side.sign();
        if favor >= risk * config.exit.trailing_arm_r {
            let pullback = config.exit.trailing_pct / 100.0;
            let pulled_back = match position.side {
                Side::Long => bar.close <= peak * (1.0 - pullback),
                Side::Short => bar.close >= peak * (1.0 + pullback),
            };
            if pulled_back {
                let price = costs::fill_price(bar.close, position.side, false, &config.costs);
                let reason = if (bar.close - position.entry) * position.side.sign() > 0.0 {
                    "trailing_stop_lock_profit"
                } else {
                    "trailing_stop"
                };
                exit = Some((price, reason));
            }
        }
    }
    if exit.is_none()
        && partial_qty <= 0.0
        && config.exit.stale_exit_hours > 0.0
        && config.exit.stale_min_r > 0.0
    {
        // 陈旧退出：持仓够久且还没赚到 stale_min_r，把止损收到成本线。
        let age_hours = (ts - position.entry_ts) as f64 / 3_600_000.0;
        if age_hours >= config.exit.stale_exit_hours {
            let r_now =
                (bar.close - position.entry) * position.side.sign() / position.initial_risk.max(1e-9);
            if (0.0..config.exit.stale_min_r).contains(&r_now) {
                breakeven = true;
            }
        }
    }

    // 信号翻转平仓：持仓方向与最新信号方向相反且幅度足够时离场。
    // 线上用当轮重算的方向分（不是开仓分），这里用上一根决策 bar 算出的分数，
    // 同样是「已收盘数据」，不存在前视。
    if exit.is_none() && config.exit.signal_flip_threshold > 0.0 {
        if let Some(score) = latest_scores.get(&position.symbol) {
            let flipped = if position.side == Side::Long {
                *score <= -config.exit.signal_flip_threshold
            } else {
                *score >= config.exit.signal_flip_threshold
            };
            if flipped {
                exit = Some((bar.close, "signal_flip"));
            }
        }
    }

    ExitDecision {
        exit,
        partial_qty,
        breakeven,
    }
}

pub fn run(dataset: &Dataset, config: &RunConfig) -> Result<RunResult, String> {
    run_with_cancel(dataset, config, &AtomicBool::new(false))
}

pub fn run_with_cancel(
    dataset: &Dataset,
    config: &RunConfig,
    cancel: &AtomicBool,
) -> Result<RunResult, String> {
    let mut result = run_once(dataset, config, cancel, None)?;
    if config.random_entry_runs > 0 {
        let baseline = random_entry_baseline(dataset, config, cancel, &result)?;
        result.signal_baselines.random_entry = random_entry_summary(&baseline);
        result.random_entry_baseline = Some(baseline);
    }
    Ok(result)
}

/// 构造固定三列对照（策略 / 随机入场 / 买入持有）。任何回测 JSON 都必须带这个对象。
pub(crate) fn build_signal_baselines(
    dataset: &Dataset,
    config: &RunConfig,
    trades: &[Trade],
    final_equity: f64,
    start_ts: i64,
    end_ts: i64,
) -> crate::backtest::SignalBaselines {
    let count = trades.len();
    let expectancy_roi_pct = if count > 0 {
        trades.iter().map(|trade| trade.roi_pct).sum::<f64>() / count as f64
    } else {
        0.0
    };
    let total_return_pct = if config.initial_equity > 0.0 {
        (final_equity / config.initial_equity - 1.0) * 100.0
    } else {
        0.0
    };
    crate::backtest::SignalBaselines {
        strategy: crate::backtest::StrategyBaseline {
            trades: count,
            expectancy_roi_pct,
            final_equity,
            total_return_pct,
        },
        random_entry: crate::backtest::RandomEntryBaselineSummary {
            runs: 0,
            median_expectancy_roi_pct: None,
            best_expectancy_roi_pct: None,
            worst_expectancy_roi_pct: None,
            median_final_equity: None,
            beat_probability: None,
        },
        buy_and_hold: buy_and_hold_baseline(dataset, config, start_ts, end_ts),
    }
}

fn buy_and_hold_baseline(
    dataset: &Dataset,
    config: &RunConfig,
    start_ts: i64,
    end_ts: i64,
) -> crate::backtest::BuyAndHoldBaseline {
    let symbol_return = |symbol: &str| -> Option<f64> {
        let bars = dataset.bars.get(symbol)?;
        let start = bars.partition_point(|bar| bar.close_time < start_ts);
        let end = bars.partition_point(|bar| bar.close_time <= end_ts);
        if end <= start {
            return None;
        }
        let (Some(first_bar), Some(last_bar)) = (
            bars[start..end]
                .iter()
                .find(|bar| dataset.bar_available(symbol, bar.close_time, end_ts)),
            bars[start..end]
                .iter()
                .rev()
                .find(|bar| dataset.bar_available(symbol, bar.close_time, end_ts)),
        ) else {
            return None;
        };
        let first = first_bar.close;
        let last = last_bar.close;
        (first.is_finite() && first > 0.0 && last.is_finite())
            .then_some((last / first - 1.0) * 100.0)
    };
    let returns: Vec<f64> = config
        .symbols
        .iter()
        .filter_map(|symbol| symbol_return(symbol))
        .collect();
    let (symbols, return_pct) = if returns.is_empty() {
        (0, 0.0)
    } else {
        (
            returns.len(),
            returns.iter().sum::<f64>() / returns.len() as f64,
        )
    };
    crate::backtest::BuyAndHoldBaseline {
        symbols,
        return_pct,
        final_equity: config.initial_equity * (1.0 + return_pct / 100.0),
        btc_return_pct: symbol_return("BTCUSDT"),
    }
}

fn random_entry_summary(
    baseline: &crate::backtest::RandomEntryBaseline,
) -> crate::backtest::RandomEntryBaselineSummary {
    fn median(values: &[f64]) -> Option<f64> {
        let mut finite: Vec<f64> = values
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .collect();
        if finite.is_empty() {
            return None;
        }
        finite.sort_by(f64::total_cmp);
        let middle = finite.len() / 2;
        Some(if finite.len().is_multiple_of(2) {
            (finite[middle - 1] + finite[middle]) / 2.0
        } else {
            finite[middle]
        })
    }
    let valid: Vec<f64> = baseline
        .random_expectancy_roi
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .collect();
    crate::backtest::RandomEntryBaselineSummary {
        runs: baseline.runs,
        median_expectancy_roi_pct: median(&baseline.random_expectancy_roi),
        best_expectancy_roi_pct: valid.iter().copied().reduce(f64::max),
        worst_expectancy_roi_pct: valid.iter().copied().reduce(f64::min),
        median_final_equity: median(&baseline.random_final_equity),
        beat_probability: Some(baseline.beat_probability),
    }
}

/// 随机入场孪生体：同窗口、同出场机制、同成本、同仓位规则，只有入场是随机的。///
/// 主策略与孪生体的单笔期望（ROI）可直接横向比：ROI 与交易笔数无关，
/// 不会用"少做几笔所以看起来更稳"来掩盖单笔质量。
fn random_entry_baseline(
    dataset: &Dataset,
    config: &RunConfig,
    cancel: &AtomicBool,
    strategy: &RunResult,
) -> Result<crate::backtest::RandomEntryBaseline, String> {
    let mut expectancy = Vec::with_capacity(config.random_entry_runs);
    let mut equity = Vec::with_capacity(config.random_entry_runs);
    let mut trades = Vec::with_capacity(config.random_entry_runs);
    for index in 0..config.random_entry_runs {
        if cancel.load(Ordering::Relaxed) {
            return Err("回测已取消".into());
        }
        let seed = config
            .random_entry_seed
            .wrapping_add(index as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(0x1234_5678_9ABC_DEF1);
        let twin = run_once(dataset, config, cancel, Some(seed))?;
        let count = twin.trades.len();
        let roi_sum: f64 = twin.trades.iter().map(|trade| trade.roi_pct).sum();
        expectancy.push(if count > 0 { roi_sum / count as f64 } else { 0.0 });
        equity.push(twin.final_equity);
        trades.push(count);
    }
    let strategy_count = strategy.trades.len();
    let strategy_roi_sum: f64 = strategy.trades.iter().map(|trade| trade.roi_pct).sum();
    let strategy_expectancy = if strategy_count > 0 {
        strategy_roi_sum / strategy_count as f64
    } else {
        0.0
    };
    let beat = if expectancy.is_empty() {
        0.0
    } else {
        expectancy
            .iter()
            .filter(|value| **value < strategy_expectancy)
            .count() as f64
            / expectancy.len() as f64
    };
    Ok(crate::backtest::RandomEntryBaseline {
        runs: expectancy.len(),
        strategy_expectancy_roi: strategy_expectancy,
        random_expectancy_roi: expectancy,
        beat_probability: beat,
        strategy_final_equity: strategy.final_equity,
        random_final_equity: equity,
        strategy_trades: strategy_count,
        random_trades: trades,
    })
}

/// X2：入场时按「实际会跨过的结算槽 × 该 UTC 小时历史槽均值」预估持仓资金费成本。
/// 与实盘共用 `funding::estimate_future_holding_cost`，只用于 ROI 预估/审计，不改成交价与收益。
fn funding_cost_estimate_at_entry(
    dataset: &Dataset,
    config: &RunConfig,
    signal: &Signal,
    entry_ts: i64,
    side: Side,
) -> crate::funding::HoldingCostEstimate {
    let timeframe_ms = crate::history::interval_ms(&config.timeframe).unwrap_or(3_600_000);
    let horizon_ms = crate::funding::signal_horizon_ms(
        signal.max_hold_minutes,
        signal.horizon_bars,
        timeframe_ms,
    );
    let funding_points = dataset.funding_points_at(&signal.symbol, entry_ts);
    if !funding_points.is_empty() {
        let points: &[crate::backtest::data::FundingPoint] = funding_points.as_ref();
        let profile = crate::funding::slot_profile(points, entry_ts);
        let end = points.partition_point(|point| point.ts <= entry_ts);
        let interval_ms = if points.is_empty() {
            crate::funding::EIGHT_HOUR_MS
        } else {
            crate::funding::interval_ms_at(points, end.min(points.len() - 1))
        };
        // 回测资金费历史只在回测区间内加载；若区间起点前没有历史，首个未来点
        // 可能是几天后的边界点，不能当成下一次结算（否则跨槽估计为 0）。
        // 未来点超出当前结算周期时退回按周期对齐推下一槽。
        let raw_next = points.get(end).map(|point| point.ts).unwrap_or(0);
        let next_funding_time_ms = if raw_next > entry_ts.saturating_add(interval_ms) {
            0
        } else {
            raw_next
        };
        let fallback_slot_rate = if end > 0 {
            points[end - 1].rate
        } else {
            config.costs.funding_default_bps_8h / 10_000.0
        };
        crate::funding::estimate_future_holding_cost(
            &profile,
            next_funding_time_ms,
            interval_ms,
            entry_ts,
            horizon_ms,
            side.sign(),
            fallback_slot_rate,
        )
    } else {
        crate::funding::estimate_future_holding_cost(
            &crate::funding::FundingSlotProfile::default(),
            0,
            crate::funding::EIGHT_HOUR_MS,
            entry_ts,
            horizon_ms,
            side.sign(),
            config.costs.funding_default_bps_8h / 10_000.0,
        )
    }
}

/// 记录一次级联风控状态：触发时开启冷却并返回级联方向；冷却期内仍返回该方向。
fn mark_liquidation_cascade(
    symbol: &str,
    as_of: i64,
    active_side: Option<&'static str>,
    cfg: &LiquidationRiskCfg,
    states: &mut BTreeMap<String, (i64, &'static str)>,
    days: &mut BTreeSet<i64>,
    events: &mut usize,
) -> Option<&'static str> {
    if !cfg.enabled {
        return None;
    }
    let cooldown_ms = (cfg.cooldown_minutes.max(0.0) * 60_000.0) as i64;
    if let Some(side) = active_side {
        let first = states.get(symbol).is_none_or(|(until, _)| as_of >= *until);
        if first {
            *events += 1;
        }
        days.insert(as_of.div_euclid(86_400_000));
        let until = as_of.saturating_add(cooldown_ms);
        states.insert(symbol.to_string(), (until, side));
        return Some(side);
    }
    states
        .get(symbol)
        .and_then(|(until, side)| (as_of < *until).then_some(*side))
}

/// 单次运行；`entry_seed` 为 Some 时是随机入场孪生体（入场标的与方向都随机）。
fn run_once(
    dataset: &Dataset,
    config: &RunConfig,
    cancel: &AtomicBool,
    entry_seed: Option<u64>,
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
    // 每个 UTC 日（按执行 bar 时间戳）已开主仓笔数，用于显式每日开仓上限。
    let mut daily_entries: BTreeMap<i64, usize> = BTreeMap::new();
    let flow_cfg = crate::entry_strategies::FlowGuardCfg::from_strategy(&config.strategy);
    let mut flow_checked = 0usize;
    let mut flow_blocked = 0usize;
    let mut net_edge_checked = 0usize;
    let mut net_edge_blocked = 0usize;
    let liquidation_cfg = config.liquidation_risk;
    let mut cascade_states: BTreeMap<String, (i64, &'static str)> = BTreeMap::new();
    let mut cascade_days: BTreeSet<i64> = BTreeSet::new();
    let mut cascade_events = 0usize;
    let mut cascade_blocked_entries = 0usize;
    let mut cascade_reductions = 0usize;
    let mut pending: Vec<PendingEntry> = Vec::new();
    // 上一根决策 bar 算出的方向分（带符号：多头为正、空头为负），用于信号翻转平仓。
    let mut latest_scores: BTreeMap<String, f64> = BTreeMap::new();
    // 随机入场孪生体的随机源；None = 正常信号入场。
    let mut random_state: Option<u64> = entry_seed;
    // 结算时刻表（结算窗口回避与深度收缩滑点都用它）。
    let settlements = settlement_schedule(dataset);
    // 回避窗口：只在配置里显式开启时才推迟开仓。
    let avoid_window_ms = (config.exit.settlement_avoid_minutes.max(0.0) * 60_000.0) as i64;
    // 滑点窗口独立于回避规则：深度收缩是交易所事实，关闭回避时也要计价，
    // 否则 A/B 会把"不回避"的代价算成 0。1h 粒度下无法只取 15 分钟，
    // 这里按整根结算 bar 计价（偏保守）。
    let slip_window_ms = (config.exit.settlement_avoid_minutes.max(15.0) * 60_000.0) as i64;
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
            // 每日开仓上限按 UTC 日显式计数，不依赖 max_positions 的持仓槽位。
            let entry_day = ts.div_euclid(86_400_000);
            if config.max_daily_entries > 0
                && daily_entries.get(&entry_day).copied().unwrap_or(0) >= config.max_daily_entries
            {
                continue;
            }
            if !config.trading_windows.is_empty() {
                let local_minutes = (ts.div_euclid(60_000)
                    + config.timezone_offset.saturating_mul(60))
                .rem_euclid(1_440);
                if !crate::risk::trading_window_open(&config.trading_windows, local_minutes) {
                    continue;
                }
            }
            // 清算级联风控：级联期间（含冷却）暂停该标的新开仓。
            let cascade_trigger = crate::liquidation_risk::backtest_cascade(
                dataset,
                &entry.signal.symbol,
                entry.signal_ts,
                &liquidation_cfg,
            );
            if mark_liquidation_cascade(
                &entry.signal.symbol,
                entry.signal_ts,
                cascade_trigger.map(|trigger| trigger.side),
                &liquidation_cfg,
                &mut cascade_states,
                &mut cascade_days,
                &mut cascade_events,
            )
            .is_some()
            {
                cascade_blocked_entries += 1;
                continue;
            }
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
            // 结算窗口：深度收缩，市价单要吃更宽的价差 → 推迟到下一根开盘再进，
            // 同时这一根的成交按额外滑点计价。
            let in_settlement =
                near_settlement(&settlements, &entry.signal.symbol, ts, slip_window_ms);
            if avoid_window_ms > 0
                && near_settlement(&settlements, &entry.signal.symbol, ts, avoid_window_ms)
            {
                let mut delayed = entry.clone();
                delayed.execute_index = index + 1;
                pending.push(delayed);
                continue;
            }
            let Some(bar) = dataset.bar_at(&entry.signal.symbol, ts) else {
                continue;
            };
            // Flow 族降级为执行/风控输入：按 signal_ts 时点的主动差/CVD 计算逆向选择分数。
            // 逆向流超阈值 → 等待下一轮（跳过本根）；残余逆向流按 bps 增量计入开仓滑点。
            let (flow, _) = crate::backtest::runtime_replay::flow_input(
                dataset,
                &entry.signal.symbol,
                entry.signal_ts,
                bar.open,
            );
            let quote_volume: f64 = dataset
                .window(&entry.signal.symbol, entry.signal_ts, 24)
                .map(|bars| bars.iter().map(|bar| bar.close * bar.volume).sum())
                .unwrap_or(0.0);
            let side_name = if side == Side::Long { "long" } else { "short" };
            let flow_has_data = crate::entry_strategies::flow_pressure(&flow, quote_volume).is_some();
            let flow_adverse = if flow_has_data {
                crate::entry_strategies::flow_adverse_score(side_name, &flow, quote_volume)
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            if flow_has_data {
                flow_checked += 1;
                if flow_cfg.enabled
                    && crate::entry_strategies::flow_entry_guard_reason(
                        side_name,
                        &flow,
                        quote_volume,
                        &flow_cfg,
                    )
                    .is_some()
                {
                    flow_blocked += 1;
                    continue;
                }
            }
            let flow_slippage_bps = flow_adverse * flow_cfg.adverse_slippage_bps;
            let settlement_slippage_bps = if in_settlement {
                config.exit.settlement_extra_slippage_bps.max(0.0)
            } else {
                0.0
            };
            let bar_costs = if settlement_slippage_bps > 0.0 || flow_slippage_bps > 0.0 {
                crate::backtest::costs::Costs {
                    slippage_bps: config.costs.slippage_bps
                        + settlement_slippage_bps
                        + flow_slippage_bps,
                    ..config.costs.clone()
                }
            } else {
                config.costs.clone()
            };
            // 参考价：未含滑点与点差的成交基准价（用于成本三段归因）。
            let opening_price_ref = bar.open;
            let opening_price = match config.execution.mode {
                ExecutionMode::NextOpen | ExecutionMode::CheatOnOpen => {
                    costs::fill_price(bar.open, side, true, &bar_costs)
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
            let estimated_funding =
                funding_cost_estimate_at_entry(dataset, config, &entry.signal, ts, side);
            let net_edge = crate::net_edge::estimate(
                entry.signal.expected_edge_bps,
                estimated_funding.funding_cost_bps,
                bar_costs.taker_bps,
                bar_costs.slippage_bps,
                bar_costs.spread_bps,
            );
            if config.min_expected_net_edge_bps > 0.0 {
                net_edge_checked += 1;
                if !crate::net_edge::passes(
                    config.min_expected_net_edge_bps,
                    net_edge.net_edge_bps,
                ) {
                    net_edge_blocked += 1;
                    continue;
                }
            }
            // 信号时 ATR%（止损与止盈同源，线上 quant::model_entry 同口径）。
            let atr_pct = dataset
                .window(&entry.signal.symbol, entry.signal_ts, MODEL_ATR_PERIOD + 1)
                .and_then(|bars| {
                    super::signal_path::atr_pct(
                        &bars,
                        bars.len().saturating_sub(1),
                        MODEL_ATR_PERIOD,
                    )
                });
            let stop_pct = if config.global_stop_pct > 0.0 {
                config.global_stop_pct
            } else {
                // 线上口径：止损距离 = stop_distance_atr_mult × ATR%。
                // 模型只给 ATR 区间的止损距离：取区间中点（等于原单点估计）× 信号时 ATR%，
                // 折算成价格百分比；ATR 不可得时退回 2%。
                let band_mid =
                    (entry.signal.stop_atr_band[0] + entry.signal.stop_atr_band[1]) / 2.0;
                let mult = if config.exit.stop_distance_atr_mult > 0.0 {
                    config.exit.stop_distance_atr_mult
                } else {
                    band_mid
                };
                match atr_pct {
                    Some(atr) => (mult * atr).clamp(0.5, 8.0),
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
            if tp_pct <= 0.0 && config.exit.take_profit_atr_mult > 0.0 {
                tp_pct = take_profit_pct_by_model(stop_pct, atr_pct, &config.exit);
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
                    expected_edge_bps: entry.signal.expected_edge_bps,
                    estimated_funding_cost_bps: estimated_funding.funding_cost_bps,
                    estimated_funding_slots: estimated_funding.slots,
                    estimated_net_edge_bps: entry.signal.expected_edge_bps
                        - estimated_funding.funding_cost_bps,
                    peak: opening_price,
                    trough: opening_price,
                    initial_risk: (opening_price - stop_price).abs().max(1e-9),
                    realized_pnl: 0.0,
                    partial_fee: 0.0,
                    partial_taken: false,
                    cascade_reduced_at: 0,
                    initial_qty: qty,
                    entry_ref: opening_price_ref,
                    partial_gross_ref: 0.0,
                    partial_gross_fill: 0.0,
                },
            );
            *daily_entries.entry(entry_day).or_default() += 1;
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
            let position_side = position.side;
            let Some(bar) = dataset.bar_at(&symbol, ts) else {
                continue;
            };
            // 清算级联风控：级联（含冷却）期间该标的退出/减仓按 ×N 滑点计价并主动降仓。
            let cascade_side = mark_liquidation_cascade(
                &symbol,
                previous_ts,
                crate::liquidation_risk::backtest_cascade(
                    dataset,
                    &symbol,
                    previous_ts,
                    &liquidation_cfg,
                )
                .map(|trigger| trigger.side),
                &liquidation_cfg,
                &mut cascade_states,
                &mut cascade_days,
                &mut cascade_events,
            );
            let mut cascade_config: Option<RunConfig> = None;
            if cascade_side.is_some() && liquidation_cfg.slippage_mult > 1.0 {
                let mut adjusted = config.clone();
                adjusted.costs.slippage_bps =
                    adjusted.costs.slippage_bps.max(0.0) * liquidation_cfg.slippage_mult;
                cascade_config = Some(adjusted);
            }
            let exit_config = cascade_config.as_ref().unwrap_or(config);
            let mut peak = position.peak;
            let mut trough = position.trough;
            peak = peak.max(bar.high);
            trough = trough.min(bar.low);
            let decision = decide_exit(position, bar, peak, index, ts, config, &latest_scores);
            let exit = decision.exit;
            let partial_qty = decision.partial_qty;
            let breakeven = decision.breakeven;

            // 落地分批止盈与保本上移：分批腿按当根收盘价成交，现金立即到账；
            // 成交记录仍按初始数量报，避免分批后把 ROI 的分母缩小。
            if partial_qty > 0.0 {
                if let Some(position) = positions.get_mut(&key) {
                    let price = costs::fill_price(bar.close, position.side, false, &exit_config.costs);
                    let gross = (price - position.entry) * partial_qty * position.side.sign();
                    let fee = costs::fee(partial_qty * price, exit_config.costs.taker_bps);
                    position.realized_pnl += gross - fee;
                    position.partial_fee += fee;
                    // 分批腿的参考价毛利（bar.close 即该腿的参考价）。
                    position.partial_gross_ref +=
                        (bar.close - position.entry_ref) * partial_qty * position.side.sign();
                    position.partial_gross_fill +=
                        (price - position.entry_ref) * partial_qty * position.side.sign();
                    position.qty = (position.qty - partial_qty).max(0.0);
                    position.partial_taken = true;
                    wallet += gross - fee;
                }
            }
            if breakeven {
                if let Some(position) = positions.get_mut(&key) {
                    let new_sl = position.entry * (1.0 + 0.0004 * position.side.sign());
                    let tighter = match position.side {
                        Side::Long => new_sl > position.stop_price,
                        Side::Short => new_sl < position.stop_price,
                    };
                    if tighter {
                        position.stop_price = new_sl;
                    }
                }
            }

            // 主动降仓：级联方向与持仓同向且未在冷却中时，按 reduce_ratio 减仓（成本按 ×N 滑点）。
            if exit.is_none()
                && cascade_side.is_some_and(|side| {
                    (position_side == Side::Long && side == "long")
                        || (position_side == Side::Short && side == "short")
                })
            {
                if let Some(position) = positions.get_mut(&key) {
                    let cooldown_ms = (liquidation_cfg.cooldown_minutes.max(0.0) * 60_000.0) as i64;
                    let cooled = cooldown_ms <= 0
                        || previous_ts.saturating_sub(position.cascade_reduced_at) >= cooldown_ms;
                    let ratio = liquidation_cfg.reduce_ratio.clamp(0.0, 0.95);
                    if cooled && ratio > 0.0 && position.qty > 0.0 {
                        let reduce_qty = position.qty * ratio;
                        if reduce_qty > 0.0 {
                            let price = costs::fill_price(
                                bar.close,
                                position.side,
                                false,
                                &exit_config.costs,
                            );
                            let gross =
                                (price - position.entry) * reduce_qty * position.side.sign();
                            let fee =
                                costs::fee(reduce_qty * price, exit_config.costs.taker_bps);
                            position.realized_pnl += gross - fee;
                            position.partial_fee += fee;
                            position.partial_gross_ref += (bar.close - position.entry_ref)
                                * reduce_qty
                                * position.side.sign();
                            position.partial_gross_fill += (price - position.entry_ref)
                                * reduce_qty
                                * position.side.sign();
                            position.qty = (position.qty - reduce_qty).max(0.0);
                            position.cascade_reduced_at = previous_ts;
                            wallet += gross - fee;
                            cascade_reductions += 1;
                        }
                    }
                }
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
                let (trade, cash) =
                    settle(position, price, ts, bars, reason, peak, trough, exit_config);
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
                        let (trade, cash) = settle(
                            hedge,
                            price,
                            ts,
                            bars,
                            "hedge_orphan",
                            peak,
                            trough,
                            exit_config,
                        );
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
                    if position.parent_key.is_none() && !has_hedge && cascade_side.is_none() {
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
            // 方向分快照：持仓用它判断方向翻转（线上用当轮重算的方向分）。
            latest_scores.clear();
            for signal in signals.values() {
                let signed = match signal.action {
                    Action::Long => signal.score,
                    Action::Short => -signal.score,
                    Action::Flat => 0.0,
                };
                latest_scores.insert(signal.symbol.clone(), signed);
            }
            // 所有标的参与竞争：按模型评分从高到低排队，分数相同按标的名稳定排序。
            let mut ranked: Vec<&Signal> = signals.values().collect();
            ranked.sort_by(|left, right| {
                right
                    .score
                    .total_cmp(&left.score)
                    .then_with(|| left.symbol.cmp(&right.symbol))
            });
            if let Some(state) = random_state.as_mut() {
                // 随机入场孪生体：入场标的与方向都随机，出场机制、仓位规则、成本不变。
                // 标的池同样取 as_of 当时的点时 universe，不能偷看未来的幸存者。
                let pool = dataset.symbols_at(signal_as_of, config);
                if let Some(signal) = random_entry_signal(&pool, state) {
                    pending.push(PendingEntry {
                        execute_index: index + 1 + config.execution.latency_bars,
                        signal_ts: signal_as_of,
                        signal,
                    });
                }
            } else {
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

    let mut metrics = metrics::compute(
        &equity_curve,
        &trades,
        timeline[0],
        *timeline.last().unwrap(),
        config.initial_equity,
        config.trials,
    );
    if let Some(object) = metrics.as_object_mut() {
        object.insert("execution_quality".to_string(), metrics::execution_quality(&trades));
        object.insert(
            "flow_guard".to_string(),
            serde_json::json!({
                "enabled": flow_cfg.enabled,
                "adverse_block": flow_cfg.adverse_block,
                "adverse_slippage_bps": flow_cfg.adverse_slippage_bps,
                "checked": flow_checked,
                "blocked": flow_blocked,
                "pass_rate_pct": if flow_checked > 0 {
                    (flow_checked - flow_blocked) as f64 / flow_checked as f64 * 100.0
                } else {
                    100.0
                },
            }),
        );
        if config.min_expected_net_edge_bps > 0.0 {
            object.insert(
                "net_edge_gate".to_string(),
                serde_json::json!({
                    "enabled": true,
                    "min_expected_net_edge_bps": config.min_expected_net_edge_bps,
                    "checked": net_edge_checked,
                    "blocked": net_edge_blocked,
                    "pass_rate_pct": if net_edge_checked > 0 {
                        (net_edge_checked - net_edge_blocked) as f64 / net_edge_checked as f64 * 100.0
                    } else {
                        100.0
                    },
                }),
            );
        }
        object.insert(
            "liquidation_risk".to_string(),
            serde_json::json!({
                "enabled": liquidation_cfg.enabled,
                "cascade_events": cascade_events,
                "cascade_days": cascade_days.len(),
                "blocked_entries": cascade_blocked_entries,
                "reduced_positions": cascade_reductions,
                "slippage_mult": liquidation_cfg.slippage_mult,
                "reduce_ratio": liquidation_cfg.reduce_ratio,
            }),
        );
    }
    // 成本三段归因：策略边际 / 执行成本（滑点+点差）/ 手续费 / 资金费。
    // 恒等式：净 ROI = 策略边际 - 执行成本 - 手续费 - 资金费。
    if let Some(object) = metrics.as_object_mut() {
        let notional: f64 = trades.iter().map(|trade| trade.notional).sum();
        // 统一按 USDT 聚合再折成 ROI%：各段分母一致，恒等式才精确成立。
        let gross: f64 = trades
            .iter()
            .map(|trade| trade.gross_roi_pct / 100.0 * trade.notional)
            .sum();
        let execution: f64 = trades
            .iter()
            .map(|trade| trade.execution_cost_roi_pct / 100.0 * trade.notional)
            .sum();
        let fees_usdt: f64 = trades.iter().map(|trade| trade.fees).sum();
        let funding_usdt: f64 = trades.iter().map(|trade| trade.funding).sum();
        let net: f64 = trades
            .iter()
            .map(|trade| trade.roi_pct / 100.0 * trade.notional)
            .sum();
        let to_roi = |value: f64| {
            if notional > 0.0 {
                value / notional * 100.0
            } else {
                0.0
            }
        };
        // 按策略分组的 edge/cost 准入表：毛边际 / 摩擦（执行成本 + 手续费）。
        // 比值 < 1 的策略连交易摩擦都覆盖不了 → 准入闸门判定不过。
        let mut groups: std::collections::BTreeMap<String, (f64, f64, f64, f64, usize)> =
            std::collections::BTreeMap::new();
        for trade in &trades {
            let name = trade
                .factor_scores
                .first()
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| "hedge".to_string());
            let entry = groups.entry(name).or_insert((0.0, 0.0, 0.0, 0.0, 0));
            entry.0 += trade.gross_roi_pct / 100.0 * trade.notional;
            entry.1 += trade.execution_cost_roi_pct / 100.0 * trade.notional;
            entry.2 += trade.fees;
            entry.3 += trade.notional;
            entry.4 += 1;
        }
        let mut table: Vec<serde_json::Value> = groups
            .into_iter()
            .map(|(name, (gross, execution, fees, notional, count))| {
                let to_roi = |value: f64| {
                    if notional > 0.0 {
                        value / notional * 100.0
                    } else {
                        0.0
                    }
                };
                let friction = execution + fees;
                let ratio = if friction > 0.0 { gross / friction } else { 0.0 };
                serde_json::json!({
                    "strategy": name,
                    "trades": count,
                    "gross_edge_roi_pct": to_roi(gross),
                    "execution_cost_roi_pct": to_roi(execution),
                    "fees_roi_pct": to_roi(fees),
                    "friction_roi_pct": to_roi(friction),
                    "edge_cost_ratio": ratio,
                    // 样本不足不判定：1~3 笔的比率没有意义（mean_reversion / tsmom / composite_factor）。
                    "verdict": if count < 20 {
                        "样本不足"
                    } else if ratio >= 1.0 {
                        "pass"
                    } else {
                        "fail"
                    },
                })
            })
            .collect();
        table.sort_by(|left, right| {
            right["edge_cost_ratio"]
                .as_f64()
                .unwrap_or(0.0)
                .total_cmp(&left["edge_cost_ratio"].as_f64().unwrap_or(0.0))
        });
        object.insert(
            "by_strategy".to_string(),
            serde_json::json!({
                "threshold": 1.0,
                "min_trades": 20,
                "rows": table,
            }),
        );
        object.insert(
            "cost_attribution".to_string(),
            serde_json::json!({
                "trades": trades.len(),
                "gross_edge_roi_pct": to_roi(gross),
                "execution_cost_roi_pct": to_roi(execution),
                "fees_roi_pct": to_roi(fees_usdt),
                "funding_roi_pct": to_roi(funding_usdt),
                "net_roi_pct": to_roi(net),
                "gross_edge_usdt": gross,
                "execution_cost_usdt": execution,
                "fees_usdt": fees_usdt,
                "funding_usdt": funding_usdt,
                "net_usdt": net,
                "notional_usdt": notional,
            }),
        );
        // X2：入场时的跨结算槽成本/ROI 预估汇总（与实际 funding_roi_pct 对照）。
        let count = trades.len().max(1) as f64;
        let estimated_funding_slots: usize = trades
            .iter()
            .map(|trade| trade.estimated_funding_slots)
            .sum();
        let estimated_funding_cost_usdt: f64 = trades
            .iter()
            .map(|trade| trade.estimated_funding_cost_bps / 10_000.0 * trade.notional)
            .sum();
        object.insert(
            "roi_estimate".to_string(),
            serde_json::json!({
                "basis": "expected_edge_bps - estimated_funding_cost_bps（跨结算槽）",
                "trades": trades.len(),
                "estimated_funding_slots": estimated_funding_slots,
                "avg_expected_edge_bps": trades.iter().map(|trade| trade.expected_edge_bps).sum::<f64>() / count,
                "avg_estimated_funding_cost_bps": trades.iter().map(|trade| trade.estimated_funding_cost_bps).sum::<f64>() / count,
                "avg_estimated_net_edge_bps": trades.iter().map(|trade| trade.estimated_net_edge_bps).sum::<f64>() / count,
                "estimated_funding_cost_roi_pct": to_roi(estimated_funding_cost_usdt),
            }),
        );
    }
    let signal_baselines = build_signal_baselines(
        dataset,
        config,
        &trades,
        wallet,
        timeline[0],
        *timeline.last().unwrap(),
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
        caliber_notes: caliber_notes(config),
        random_entry_baseline: None,
        signal_baselines,
    })
}

/// 回测与实盘的口径差异：回测没有建模的部分必须显式写进结果。
///
/// 否则看结果的人会把「回测比实盘差」当成「策略比实盘差」：
/// 实盘有两类回测没有的出场——人工手动平仓与信号翻转平仓——都在提前离场，
/// 缺了它们，回测的亏损单会拖到止损，回测结果天然比实盘悲观。
pub(crate) fn caliber_notes(config: &RunConfig) -> Vec<String> {
    let mut notes = Vec::new();
    notes.push(
        "未建模：人工手动平仓（实盘 2026-12-15 归因里占已平仓 36%，平均只拿到 +0.17% 价格）。这类离场是人的决策，回测不建模；缺了它，回测里同类仓位会一直拿到移动止损/超时离场，回测结果比实盘悲观。".to_string(),
    );
    notes.push(
        "未建模：AI 复核（含败率特征门禁与结构化否决权）。回测的入场只有策略分数与门禁，没有 AI 否决，回测比实盘少一道质量闸门。".to_string(),
    );
    if config.exit.trailing_pct <= 0.0
        && config.exit.partial_tp_at_r <= 0.0
        && config.exit.stale_exit_hours <= 0.0
    {
        notes.push(
            "本次未启用实盘出场机制：移动止损 / 分批止盈 / 保本上移 / 陈旧退出都不生效，出场只有裸止损与止盈，与实盘口径不一致。".to_string(),
        );
    }
    if config.exit.take_profit_atr_mult <= 0.0
        && config.take_profit_pct <= 0.0
        && config.take_profit_rr <= 0.0
    {
        notes.push(
            "本次未启用实盘止盈口径：没有按 take_profit_atr_mult × ATR% 计算止盈；若也没有其它止盈来源，回测会退化成「只有止损、没有止盈」，胜率与实盘完全对不上。".to_string(),
        );
    }
    notes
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
    // 参考价口径：成交参考价（未含滑点与点差）的价格变动 = 策略边际。
    let gross_ref = (price - position.entry_ref) * position.qty * position.side.sign()
        + position.partial_gross_ref;
    // 成交价口径要含分批腿，否则分批腿的毛利会被算成执行成本。
    let gross_fill_total = gross + position.partial_gross_fill;
    let execution_cost = gross_ref - gross_fill_total;
    // 分批止盈那一腿的现金已经落袋，不能在最终成交里重复算。
    let pnl = gross - position.entry_fee - exit_fee - position.funding + position.realized_pnl;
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
        qty: position.initial_qty,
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
        fees: position.entry_fee + exit_fee + position.partial_fee,
        funding: position.funding,
        expected_edge_bps: position.expected_edge_bps,
        estimated_funding_cost_bps: position.estimated_funding_cost_bps,
        estimated_funding_slots: position.estimated_funding_slots,
        estimated_net_edge_bps: position.estimated_net_edge_bps,
        gross_roi_pct: if position.notional > 0.0 {
            gross_ref / position.notional * 100.0
        } else {
            0.0
        },
        execution_cost_roi_pct: if position.notional > 0.0 {
            execution_cost / position.notional * 100.0
        } else {
            0.0
        },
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
    // 分批止盈那一腿的现金已经落袋（平仓当时就进了钱包），结算时只能进交易记录，
    // 不能再加回钱包，否则同一笔利润会被算两遍、复利会炸。
    (
        trade,
        gross - exit_fee - position.funding,
    )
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
        expected_edge_bps: 0.0,
        estimated_funding_cost_bps: 0.0,
        estimated_funding_slots: 0,
        estimated_net_edge_bps: 0.0,
        peak: entry_price,
        trough: entry_price,
        initial_risk: (entry_price - stop_price).abs().max(1e-9),
        realized_pnl: 0.0,
        partial_fee: 0.0,
        partial_taken: false,
                    cascade_reduced_at: 0,
        initial_qty: qty,
        entry_ref: entry_price,
        partial_gross_ref: 0.0,
        partial_gross_fill: 0.0,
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
        expected_edge_bps: 0.0,
        estimated_funding_cost_bps: 0.0,
        estimated_funding_slots: 0,
        estimated_net_edge_bps: 0.0,
        peak: entry_price,
        trough: entry_price,
        initial_risk: (entry_price - stop_price).abs().max(1e-9),
        realized_pnl: 0.0,
        partial_fee: 0.0,
        partial_taken: false,
                    cascade_reduced_at: 0,
        initial_qty: qty,
        entry_ref: entry_price,
        partial_gross_ref: 0.0,
        partial_gross_fill: 0.0,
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
        let points = dataset.funding_points_at(symbol, ts);
        let from_points = if points.is_empty() {
            0.0
        } else {
            // 按 ts 升序（`validate` 已校验）：区间用两次二分夹出来，
            // 不再每根 bar 从头扫整段资金费率历史。
            let start = points.partition_point(|point| point.ts <= previous_ts);
            let end = points.partition_point(|point| point.ts <= ts);
            points[start..end].iter().map(|point| point.rate).sum::<f64>()
        };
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
    fn cost_attribution_identity_holds() {
        // 恒等式：净 ROI = 策略边际 - 执行成本 - 手续费 - 资金费。
        let data = dataset();
        let result = run(&data, &config()).unwrap();
        let attribution = &result.metrics["cost_attribution"];
        let gross = attribution["gross_edge_roi_pct"].as_f64().unwrap();
        let execution = attribution["execution_cost_roi_pct"].as_f64().unwrap();
        let fees = attribution["fees_roi_pct"].as_f64().unwrap();
        let funding = attribution["funding_roi_pct"].as_f64().unwrap();
        let net = attribution["net_roi_pct"].as_f64().unwrap();
        assert!(
            (gross - execution - fees - funding - net).abs() < 1e-6,
            "成本归因不闭合: {} - {} - {} - {} != {}",
            gross,
            execution,
            fees,
            funding,
            net
        );
        assert!(execution >= 0.0, "执行成本不应为负: {}", execution);
        assert!(fees >= 0.0, "手续费不应为负: {}", fees);
    }

    #[test]
    fn net_edge_gate_blocks_entries_below_threshold() {
        let data = dataset();
        let mut base = config();
        base.max_hold_bars = 2;
        let baseline =
            run_once(&data, &base, &AtomicBool::new(false), Some(7)).unwrap();
        assert!(!baseline.trades.is_empty(), "随机入场基线应至少产生一笔交易");
        assert!(baseline.metrics.get("net_edge_gate").is_none(), "0=关闭时不输出门禁指标");

        let mut blocked = base;
        blocked.min_expected_net_edge_bps = 1_000.0;
        let result =
            run_once(&data, &blocked, &AtomicBool::new(false), Some(7)).unwrap();
        assert!(result.trades.is_empty(), "门槛过高时不应开仓");
        let gate = &result.metrics["net_edge_gate"];
        assert_eq!(gate["enabled"], serde_json::json!(true));
        assert_eq!(gate["min_expected_net_edge_bps"], serde_json::json!(1_000.0));
        assert!(gate["checked"].as_u64().unwrap() > 0);
        assert_eq!(gate["blocked"], gate["checked"]);
        assert_eq!(gate["pass_rate_pct"], serde_json::json!(0.0));
    }

    #[test]
    fn settlement_window_detection_is_per_symbol_and_time_bounded() {
        // 结算窗口按标的自己的时刻表判定（结算间隔 4h/8h/1h 各不相同）。
        let mut schedule = BTreeMap::new();
        schedule.insert("BTCUSDT".to_string(), vec![2 * 3_600_000]);
        let window = 15 * 60_000;
        assert!(near_settlement(&schedule, "BTCUSDT", 2 * 3_600_000, window));
        // 窗口外的时刻不触发；没结算的标的一律不触发；窗口为 0 = 关闭。
        assert!(!near_settlement(&schedule, "BTCUSDT", 3 * 3_600_000, window));
        assert!(!near_settlement(&schedule, "ETHUSDT", 2 * 3_600_000, window));
        assert!(!near_settlement(&schedule, "BTCUSDT", 2 * 3_600_000, 0));
    }

    #[test]
    fn signal_baselines_always_report_three_columns_with_buy_and_hold() {
        let data = dataset();
        let result = run(&data, &config()).unwrap();
        let baselines = &result.signal_baselines;
        assert_eq!(baselines.strategy.trades, result.trades.len());
        let expected_expectancy = if result.trades.is_empty() {
            0.0
        } else {
            result.trades.iter().map(|trade| trade.roi_pct).sum::<f64>()
                / result.trades.len() as f64
        };
        assert!(
            (baselines.strategy.expectancy_roi_pct - expected_expectancy).abs() < 1e-9,
            "策略列单笔期望必须与随机孪生体同口径（trade.roi_pct 均值）"
        );
        assert_eq!(baselines.random_entry.runs, 0);
        assert!(baselines.random_entry.median_expectancy_roi_pct.is_none());
        assert!(baselines.random_entry.beat_probability.is_none());

        // 同一个窗口、同一个标的池等权买入持有：bars(160) 收盘 1.003^i，
        // 区间 [30h, 160h] 对应 i=29..=159，收益 = 1.003^130 - 1。
        let expected_return = (1.003_f64.powi(130) - 1.0) * 100.0;
        assert_eq!(baselines.buy_and_hold.symbols, 1);
        assert!(
            (baselines.buy_and_hold.return_pct - expected_return).abs() < 1e-6,
            "买持收益 {} != {}",
            baselines.buy_and_hold.return_pct,
            expected_return
        );
        assert!(
            (baselines.buy_and_hold.final_equity
                - result.initial_equity * (1.0 + expected_return / 100.0))
                .abs()
                < 1e-6
        );

        let json = serde_json::to_value(&result).unwrap();
        for key in ["strategy", "random_entry", "buy_and_hold"] {
            assert!(
                json["signal_baselines"].get(key).is_some(),
                "固定三列必须始终输出 {key}"
            );
        }
    }

    #[test]
    fn buy_and_hold_is_equal_weight_across_configured_symbols() {
        let mk_bar = |close_time: i64, close: f64| Bar {
            open_time: close_time - 1,
            close_time,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        };
        let mut map = BTreeMap::new();
        // A: 100 → 120（+20%）；B: 200 → 260（+30%）；等权 = +25%。
        map.insert(
            "AAAUSDT".to_string(),
            vec![mk_bar(100, 100.0), mk_bar(200, 110.0), mk_bar(300, 120.0)],
        );
        map.insert(
            "BBBUSDT".to_string(),
            vec![mk_bar(100, 200.0), mk_bar(300, 260.0)],
        );
        let data = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 400, "test"),
            map,
        );
        let cfg = RunConfig {
            symbols: vec!["AAAUSDT".into(), "BBBUSDT".into()],
            initial_equity: 45.0,
            ..RunConfig::default()
        };
        let baseline = buy_and_hold_baseline(&data, &cfg, 100, 300);
        assert_eq!(baseline.symbols, 2);
        assert!((baseline.return_pct - 25.0).abs() < 1e-9);
        assert!((baseline.final_equity - 56.25).abs() < 1e-9);
        assert!(baseline.btc_return_pct.is_none());
    }

    #[test]
    fn random_entry_twins_are_deterministic_and_reported() {
        // 随机入场孪生体：同种子必须同结果，且不跑时不能污染输出。
        let data = dataset();
        let mut cfg = config();
        cfg.random_entry_runs = 3;
        cfg.random_entry_seed = 42;
        let first = run(&data, &cfg).unwrap();
        let second = run(&data, &cfg).unwrap();
        let baseline = first.random_entry_baseline.clone().expect("应带随机基准");
        assert_eq!(baseline.runs, 3);
        assert_eq!(baseline.random_trades.len(), 3);
        assert_eq!(baseline.random_final_equity.len(), 3);
        assert!((0.0..=1.0).contains(&baseline.beat_probability));
        assert_eq!(
            baseline.random_final_equity,
            second
                .random_entry_baseline
                .unwrap()
                .random_final_equity,
            "同种子的孪生体必须完全可复现"
        );
        let column = &first.signal_baselines.random_entry;
        assert_eq!(column.runs, 3);
        assert_eq!(column.beat_probability, Some(baseline.beat_probability));
        assert!(column.best_expectancy_roi_pct.unwrap() >= column.worst_expectancy_roi_pct.unwrap());
        // 不跑孪生体时结果里不带这个字段（默认输出与历史逐字节一致）。
        let plain = run(&data, &config()).unwrap();
        assert!(plain.random_entry_baseline.is_none());
        assert_eq!(plain.signal_baselines.random_entry.runs, 0);
        assert!(plain.signal_baselines.random_entry.median_expectancy_roi_pct.is_none());
    }

    #[test]
    fn funding_estimate_counts_crossed_slots_by_utc_hour() {
        let hour = 3_600_000_i64;
        let mut funding = BTreeMap::new();
        let mut points = Vec::new();
        for day in 0..12_i64 {
            let base = day * 24 * hour;
            points.push(crate::funding::FundingPoint {
                ts: base,
                rate: 0.0012,
            });
            points.push(crate::funding::FundingPoint {
                ts: base + 8 * hour,
                rate: 0.00084,
            });
            points.push(crate::funding::FundingPoint {
                ts: base + 16 * hour,
                rate: 0.00071,
            });
        }
        funding.insert("BTCUSDT".to_string(), points);
        let data = dataset().with_funding(funding);
        let mut signal = Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 0.5,
            expected_edge_bps: 20.0,
            horizon_bars: 4,
            max_hold_minutes: 720,
            direction_probs: [0.0; 3],
            direction_strength: 0,
            stop_atr_band: [2.0, 2.0],
            factor_scores: Vec::new(),
            plan_band: None,
        };
        // day10 06:00 UTC 入场持有 12h（到 18:00）：跨 08:00 与 16:00 两槽。
        let entry_ts = 10 * 24 * hour + 6 * hour;
        let long = funding_cost_estimate_at_entry(&data, &config(), &signal, entry_ts, Side::Long);
        assert_eq!(long.slots, 2);
        assert!((long.funding_cost_bps - 15.5).abs() < 1e-9);
        let short =
            funding_cost_estimate_at_entry(&data, &config(), &signal, entry_ts, Side::Short);
        assert!((short.funding_cost_bps + 15.5).abs() < 1e-9);

        // 持有 6h 只跨 08:00 一槽 → 8.4 bps。
        signal.max_hold_minutes = 360;
        let one = funding_cost_estimate_at_entry(&data, &config(), &signal, entry_ts, Side::Long);
        assert_eq!(one.slots, 1);
        assert!((one.funding_cost_bps - 8.4).abs() < 1e-9);
    }

    #[test]
    fn trade_carries_cross_slot_roi_estimate() {
        let hour = 3_600_000_i64;
        let mut data = dataset();
        let mut funding = BTreeMap::new();
        let mut points = Vec::new();
        for day in 0..12_i64 {
            let base = day * 24 * hour;
            points.push(crate::funding::FundingPoint {
                ts: base,
                rate: 0.0012,
            });
            points.push(crate::funding::FundingPoint {
                ts: base + 8 * hour,
                rate: 0.00084,
            });
            points.push(crate::funding::FundingPoint {
                ts: base + 16 * hour,
                rate: 0.00071,
            });
        }
        funding.insert("BTCUSDT".to_string(), points);
        data.funding = funding;
        let result = run_once(
            &data,
            &config(),
            &AtomicBool::new(false),
            Some(1),
        )
        .unwrap();
        assert!(!result.trades.is_empty(), "随机入场孪生体应产生成交");
        for trade in &result.trades {
            assert!(
                (trade.estimated_net_edge_bps
                    - (trade.expected_edge_bps - trade.estimated_funding_cost_bps))
                    .abs()
                    < 1e-9
            );
        }
        let summary = &result.metrics["roi_estimate"];
        assert_eq!(summary["trades"], result.trades.len());
        let slots: usize = result
            .trades
            .iter()
            .map(|trade| trade.estimated_funding_slots)
            .sum();
        assert_eq!(summary["estimated_funding_slots"], slots);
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
    fn daily_entry_limit_caps_entries_per_utc_day() {
        let data = dataset();
        let mut base = config();
        base.max_hold_bars = 2;
        let uncapped = run_once(&data, &base, &AtomicBool::new(false), Some(7)).unwrap();
        let mut capped = base;
        capped.max_daily_entries = 1;
        let limited = run_once(&data, &capped, &AtomicBool::new(false), Some(7)).unwrap();
        assert!(!limited.trades.is_empty(), "每日上限 1 仍应允许每日首笔");
        assert!(
            limited.trades.len() < uncapped.trades.len(),
            "每日上限必须减少开仓次数: capped={} uncapped={}",
            limited.trades.len(),
            uncapped.trades.len()
        );
        let mut per_day: BTreeMap<i64, usize> = BTreeMap::new();
        for trade in &limited.trades {
            *per_day
                .entry(trade.entry_ts.div_euclid(86_400_000))
                .or_default() += 1;
        }
        assert!(per_day.values().all(|count| *count <= 1), "{per_day:?}");
        assert!(per_day.len() >= 2, "上限应按 UTC 日重置: {per_day:?}");
    }

    #[test]
    fn liquidation_cascade_simulates_cascade_day_and_blocks_entries() {
        let hour = 3_600_000_i64;
        let mut data = dataset();
        data.open_interest.insert(
            "BTCUSDT".to_string(),
            vec![
                crate::backtest::data::OiPoint {
                    ts: 0,
                    value: 1_000.0,
                    change_pct: 0.0,
                },
                crate::backtest::data::OiPoint {
                    ts: 60 * hour,
                    value: 900.0,
                    change_pct: -10.0,
                },
            ],
        );
        {
            let bars = data.bars.get_mut("BTCUSDT").unwrap();
            bars[59].close = 100.0;
            bars[59].open = 104.0;
            bars[59].high = 104.0;
            bars[59].low = 99.0;
        }
        let mut cfg = config();
        cfg.max_hold_bars = 30;
        let result = run_once(&data, &cfg, &AtomicBool::new(false), Some(1)).unwrap();
        let info = &result.metrics["liquidation_risk"];
        assert!(info["enabled"].as_bool().unwrap());
        assert!(info["cascade_events"].as_u64().unwrap() >= 1, "{info}");
        assert!(info["cascade_days"].as_u64().unwrap() >= 1, "{info}");
        assert!(info["blocked_entries"].as_u64().unwrap() >= 1, "{info}");
        assert_eq!(info["slippage_mult"], 5.0);
        let mut disabled = cfg;
        disabled.liquidation_risk.enabled = false;
        let baseline = run_once(&data, &disabled, &AtomicBool::new(false), Some(1)).unwrap();
        assert_eq!(baseline.metrics["liquidation_risk"]["cascade_events"], 0);
        assert_eq!(baseline.metrics["liquidation_risk"]["blocked_entries"], 0);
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
            expected_edge_bps: 0.0,
            estimated_funding_cost_bps: 0.0,
            estimated_funding_slots: 0,
            estimated_net_edge_bps: 0.0,
            peak: 100.0,
            trough: 100.0,
            initial_risk: 10.0,
            realized_pnl: 0.0,
            partial_fee: 0.0,
            partial_taken: false,
                    cascade_reduced_at: 0,
            initial_qty: 1.0,
            entry_ref: 100.0,
            partial_gross_ref: 0.0,
            partial_gross_fill: 0.0,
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

    /// 出场决策用的仓位：多单，入场 100，初始风险 10（止损 90）。
    fn exit_position() -> Position {
        let mut position = sample_position();
        position.stop_price = 90.0;
        position.initial_risk = 10.0;
        position
    }

    #[test]
    fn trailing_stop_closes_after_pullback_once_armed() {
        // 线上：峰值达到 arm_r 后，回撤 trailing_pct 即按收盘价离场。
        let mut position = exit_position();
        position.peak = 112.0;
        let config = RunConfig {
            exit: crate::backtest::ExitModel {
                trailing_pct: 1.0,
                trailing_arm_r: 1.0,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        // 收盘 110 ≤ 112 × 0.99 = 110.88 → 回撤成立。
        let bar = sample_bar(111.0, 112.0, 105.0, 110.0);
        let decision = decide_exit(&position, &bar, 112.0, 1, 0, &config, &BTreeMap::new());
        assert_eq!(decision.exit.map(|(_, reason)| reason), Some("trailing_stop_lock_profit"));
        assert_eq!(decision.partial_qty, 0.0);

        // 未启动（峰值不足 1R）时同样的回撤不该离场。
        let mut unarmed = exit_position();
        unarmed.peak = 105.0;
        let decision = decide_exit(&unarmed, &bar, 105.0, 1, 0, &config, &BTreeMap::new());
        assert_eq!(decision.exit, None);
    }

    #[test]
    fn partial_take_profit_triggers_at_r_threshold_and_moves_stop_to_breakeven() {
        // 线上：达到 partial_tp_at_r 时平掉 ratio，并把止损上移到成本线。
        let position = exit_position();
        let config = RunConfig {
            exit: crate::backtest::ExitModel {
                partial_tp_at_r: 1.0,
                partial_tp_ratio: 0.5,
                breakeven_at_r: 1.0,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        // 最高价 110 = +1R（入场 100、初始风险 10），止盈价 120 未触及。
        let bar = sample_bar(105.0, 110.0, 104.0, 109.0);
        let decision = decide_exit(&position, &bar, 110.0, 1, 0, &config, &BTreeMap::new());
        assert_eq!(decision.exit, None);
        assert!((decision.partial_qty - 0.5).abs() < 1e-9);
        assert!(decision.breakeven);

        // 未到阈值：不分批也不动止损。
        let quiet = sample_bar(102.0, 103.0, 101.0, 102.5);
        let decision = decide_exit(&position, &quiet, 103.0, 1, 0, &config, &BTreeMap::new());
        assert_eq!(decision.partial_qty, 0.0);
        assert!(!decision.breakeven);
    }

    #[test]
    fn stop_loss_wins_over_partial_take_profit_in_the_same_bar() {
        // 同一根 bar 既打止损又够到分批阈值：止损优先，且不再分批。
        let position = exit_position();
        let config = RunConfig {
            exit: crate::backtest::ExitModel {
                partial_tp_at_r: 1.0,
                partial_tp_ratio: 0.5,
                breakeven_at_r: 1.0,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        let bar = sample_bar(100.0, 110.0, 89.0, 95.0);
        let decision = decide_exit(&position, &bar, 110.0, 1, 0, &config, &BTreeMap::new());
        assert_eq!(decision.exit.map(|(_, reason)| reason), Some("stop_loss"));
        assert_eq!(decision.partial_qty, 0.0);
        assert!(!decision.breakeven);
    }

    #[test]
    fn max_hold_hours_closes_position_by_clock() {
        // 线上按小时计：持仓超过 max_hold_hours 直接离场。
        let mut position = exit_position();
        position.entry_ts = 0;
        let config = RunConfig {
            exit: crate::backtest::ExitModel {
                max_hold_hours: 8.0,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        let bar = sample_bar(102.0, 103.0, 101.0, 102.0);
        let eight_hours = 8 * 3_600_000;
        let decision = decide_exit(&position, &bar, 103.0, 8, eight_hours, &config, &BTreeMap::new());
        assert_eq!(decision.exit.map(|(_, reason)| reason), Some("timeout"));
        let decision = decide_exit(&position, &bar, 103.0, 8, eight_hours - 1, &config, &BTreeMap::new());
        assert_eq!(decision.exit, None);
    }

    #[test]
    fn stale_exit_moves_stop_to_breakeven_without_closing() {
        // 线上：陈旧退出只把止损收到成本线，不直接平仓。
        let mut position = exit_position();
        position.entry_ts = 0;
        let config = RunConfig {
            exit: crate::backtest::ExitModel {
                stale_exit_hours: 8.0,
                stale_min_r: 1.0,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        let bar = sample_bar(101.0, 102.0, 100.0, 101.0);
        let decision = decide_exit(&position, &bar, 102.0, 8, 8 * 3_600_000, &config, &BTreeMap::new());
        assert_eq!(decision.exit, None);
        assert!(decision.breakeven);
    }

    #[test]
    fn partial_take_profit_cash_is_counted_once() {
        // 分批腿的现金在平仓当时进钱包，结算时不能再加一次：
        // 重复计入会让复利爆炸（早期回测里 90 天把 45 变成 567）。
        let mut position = exit_position();
        position.qty = 0.5;
        position.realized_pnl = 3.0;
        position.partial_fee = 0.1;
        let config = RunConfig::default();
        let (trade, cash) = settle(position, 110.0, 0, 1, "take_profit", 110.0, 100.0, &config);
        let fill = costs::fill_price(110.0, Side::Long, false, &config.costs);
        let exit_fee = costs::fee(0.5 * fill, config.costs.taker_bps);
        let gross = (fill - 100.0) * 0.5;
        // 现金只含最后这一腿：毛 - 手续费，不含已落袋的 3.0。
        assert!((cash - (gross - exit_fee)).abs() < 1e-9);
        // 交易记录里的 pnl 才是完整的一笔（含已落袋部分）。
        assert!((trade.pnl - (gross - exit_fee - position_entry_fee() + 3.0)).abs() < 1e-9);
    }

    fn position_entry_fee() -> f64 {
        // sample_position 的 entry_fee
        0.05
    }

    #[test]
    fn signal_flip_closes_when_direction_reverses_past_threshold() {
        // 线上：持仓方向与当轮方向分相反且幅度超过 exit_threshold 时离场。
        let position = exit_position();
        let mut config = RunConfig {
            exit: crate::backtest::ExitModel {
                signal_flip_threshold: 0.45,
                ..Default::default()
            },
            ..RunConfig::default()
        };
        let bar = sample_bar(101.0, 102.0, 100.0, 101.0);
        let mut scores = BTreeMap::new();
        // 多头持仓遇到足够强的空头分数 → 平仓。
        scores.insert("BTCUSDT".to_string(), -0.6);
        let decision = decide_exit(&position, &bar, 102.0, 1, 0, &config, &scores);
        assert_eq!(decision.exit.map(|(_, reason)| reason), Some("signal_flip"));
        // 同向分数或幅度不够 → 继续持仓。
        scores.insert("BTCUSDT".to_string(), -0.2);
        let decision = decide_exit(&position, &bar, 102.0, 1, 0, &config, &scores);
        assert_eq!(decision.exit, None);
        scores.insert("BTCUSDT".to_string(), 0.8);
        let decision = decide_exit(&position, &bar, 102.0, 1, 0, &config, &scores);
        assert_eq!(decision.exit, None);
        // 阈值关闭 → 永不因翻转平仓。
        config.exit.signal_flip_threshold = 0.0;
        scores.insert("BTCUSDT".to_string(), -0.9);
        let decision = decide_exit(&position, &bar, 102.0, 1, 0, &config, &scores);
        assert_eq!(decision.exit, None);
    }

    #[test]
    fn caliber_notes_state_the_unmodeled_exits() {
        // 回测没建模的两类出场必须写在结果里，否则看结果的人会把
        // 「回测比实盘差」当成「策略比实盘差」。
        let notes = caliber_notes(&RunConfig::default());
        assert!(notes.len() >= 2);
        let joined = notes.join(" ");
        assert!(joined.contains("人工手动平仓"), "{}", joined);
        assert!(joined.contains("AI 复核"), "{}", joined);
        // 信号翻转平仓已建模，不能再列为口径差异。
        assert!(!joined.contains("信号翻转平仓"), "{}", joined);
        // 默认配置没启用出场机制时必须提示。
        assert!(joined.contains("未启用实盘出场机制"), "{}", joined);
        assert!(joined.contains("未启用实盘止盈口径"), "{}", joined);

        // 启用了出场机制与止盈口径后，这两条提示应当消失。
        let mut aligned = RunConfig::default();
        aligned.exit.trailing_pct = 1.0;
        aligned.exit.partial_tp_at_r = 1.0;
        aligned.exit.take_profit_atr_mult = 2.5;
        let joined = caliber_notes(&aligned).join(" ");
        assert!(!joined.contains("未启用实盘出场机制"), "{}", joined);
        assert!(!joined.contains("未启用实盘止盈口径"), "{}", joined);
    }

    #[test]
    fn take_profit_distance_follows_exit_model_geometry() {
        // 线上口径：止盈距离 = max(take_profit_atr_mult × ATR%, 止损距离 × 盈亏比下限)。
        let exit = crate::backtest::ExitModel {
            take_profit_atr_mult: 2.5,
            min_reward_risk_ratio: 1.25,
            ..Default::default()
        };
        // ATR 1%：止盈 2.5%，盈亏比下限要求 2.0×1.25 = 2.5% → 取 2.5%。
        assert!((take_profit_pct_by_model(2.0, Some(1.0), &exit) - 2.5).abs() < 1e-9);
        // ATR 0.5%：止盈 1.25%，但盈亏比下限要求 2.5% → 取下限。
        assert!((take_profit_pct_by_model(2.0, Some(0.5), &exit) - 2.5).abs() < 1e-9);
        // 没有盈亏比下限时只用 ATR 倍数。
        let loose = crate::backtest::ExitModel {
            take_profit_atr_mult: 2.5,
            ..Default::default()
        };
        assert!((take_profit_pct_by_model(2.0, Some(0.5), &loose) - 1.25).abs() < 1e-9);
    }
}
