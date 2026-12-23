//! 标的 TP 速度回放：按当前止盈/止损几何，估计标的能在多短时间内打到止盈。
//!
//! 这里只做纯计算，不访问网络与数据库，便于用单测钉住边界。
//! 回放口径与实际出场保持一致：TP = take_profit_atr_mult × ATR，
//! SL = stop_distance_atr_mult × ATR，最长持仓按 `max_hold_hours` 折算成 bar 数；
//! 到 `stale_exit_hours` 后把止损移到保本，与 runtime 的时间止损一致。
//! 同一根 bar 同时触发 TP 与 SL 时按 SL 计（保守）。

use crate::providers::CandleSnapshot;

/// 信号模型入场过滤（SOR）：与生产制品 `filter` 字段同口径。
/// 回放只在过滤状态成立的 bar 入场，使速度统计反映模型真实的触发分布。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SorFilter {
    /// RSI(14) 下限（0-100）。
    pub(crate) rsi_min: f64,
    /// 8 根收益下限（比例，0.025 = 2.5%）。
    pub(crate) ret8_min: f64,
    /// EMA9/EMA21 - 1 下限（比例）。
    pub(crate) ema_gap_min: f64,
}

/// 回放参数。倍数与 ATR 周期来自现有 strategy/risk 配置，避免另建一套口径。
#[derive(Debug, Clone)]
pub(crate) struct SpeedParams {
    pub(crate) atr_period: usize,
    pub(crate) take_profit_mult: f64,
    pub(crate) stop_mult: f64,
    /// 最长持仓 bar 数；0 或非法值时按 1 处理。
    pub(crate) max_hold_bars: usize,
    /// 到该 bar 数后把止损移到保本；0 表示关闭。
    pub(crate) stale_bars: usize,
    /// 信号模型入场过滤；None 时退化为逐 bar 双向回放（旧口径，仅测试用）。
    pub(crate) sor_filter: Option<SorFilter>,
    /// 信号模型只做短向（信任门屏蔽长向）：true 时回放只计空头腿。
    pub(crate) short_only: bool,
}

/// 单只标的的回放统计。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TpSpeed {
    pub(crate) tp_hits: usize,
    pub(crate) sl_hits: usize,
    pub(crate) breakeven_hits: usize,
    pub(crate) timeouts: usize,
    pub(crate) resolved: usize,
    pub(crate) tp_rate: f64,
    pub(crate) timeout_rate: f64,
    /// 命中 TP 的中位持仓 bar 数；没有 TP 样本时为 0。
    pub(crate) median_bars_to_tp: f64,
    /// 速度分：tp_rate / (median_bars_to_tp + 1)，越高越快。
    pub(crate) speed_score: f64,
    /// SOR 状态成立的 bar 数：信号模型在本窗口的触发机会数。
    pub(crate) sor_entries: usize,
    /// Kaufman 效率比（最近 20 根），仅作诊断。
    pub(crate) efficiency_ratio: f64,
    /// 平均影线占振幅比例（最近 20 根），仅作诊断。
    pub(crate) wick_ratio: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Tp(usize),
    Sl,
    Breakeven,
    Timeout,
}

/// 回放一只标的最近全部 bar 的多空入场。
pub(crate) fn metrics(candles: &[CandleSnapshot], params: &SpeedParams) -> Option<TpSpeed> {
    if params.atr_period == 0
        || !params.take_profit_mult.is_finite()
        || params.take_profit_mult <= 0.0
        || !params.stop_mult.is_finite()
        || params.stop_mult <= 0.0
        || candles.len() <= params.atr_period + 1
    {
        return None;
    }
    let max_hold = params.max_hold_bars.max(1);
    let stale = params.stale_bars.min(max_hold);
    let mut tp_bars: Vec<usize> = Vec::new();
    let mut tp_hits = 0usize;
    let mut sl_hits = 0usize;
    let mut breakeven_hits = 0usize;
    let mut timeouts = 0usize;
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    let mut sor_entries = 0usize;

    for index in params.atr_period..candles.len() - 1 {
        let Some(atr) = atr_at(candles, index, params.atr_period) else {
            continue;
        };
        // 信号模型入场过滤：只在 SOR 状态成立的 bar 入场，并统计触发机会数。
        // 过滤口径与模型特征一致（RSI(14)、8 根收益、EMA9/EMA21 差），在回放周期上近似。
        if let Some(filter) = params.sor_filter {
            let sor_ok = sor_state(&closes, index, filter);
            if sor_ok {
                sor_entries += 1;
            } else {
                continue;
            }
        }
        let directions: &[bool] = if params.short_only {
            &[false]
        } else {
            &[true, false]
        };
        for long in directions {
            match simulate_entry(candles, index, atr, *long, params, max_hold, stale) {
                Outcome::Tp(bars) => {
                    tp_hits += 1;
                    tp_bars.push(bars);
                }
                Outcome::Sl => sl_hits += 1,
                Outcome::Breakeven => breakeven_hits += 1,
                Outcome::Timeout => timeouts += 1,
            }
        }
    }

    let resolved = tp_hits + sl_hits + breakeven_hits + timeouts;
    if resolved == 0 {
        return None;
    }
    let median_bars_to_tp = median(&mut tp_bars);
    let tp_rate = tp_hits as f64 / resolved as f64;
    let timeout_rate = timeouts as f64 / resolved as f64;
    let speed_score = if tp_hits > 0 && median_bars_to_tp > 0.0 {
        tp_rate / (median_bars_to_tp + 1.0)
    } else {
        0.0
    };
    Some(TpSpeed {
        tp_hits,
        sl_hits,
        breakeven_hits,
        timeouts,
        resolved,
        tp_rate,
        timeout_rate,
        median_bars_to_tp,
        speed_score,
        sor_entries,
        efficiency_ratio: efficiency_ratio(candles, 20),
        wick_ratio: wick_ratio(candles, 20),
    })
}

/// 以 `index` 的下一根开盘入场，回放一条腿的结局。
fn simulate_entry(
    candles: &[CandleSnapshot],
    index: usize,
    atr: f64,
    long: bool,
    params: &SpeedParams,
    max_hold: usize,
    stale: usize,
) -> Outcome {
    let entry = candles[index + 1].open;
    if !entry.is_finite() || entry <= 0.0 {
        return Outcome::Timeout;
    }
    let (tp_price, sl_price) = if long {
        (
            entry + atr * params.take_profit_mult,
            entry - atr * params.stop_mult,
        )
    } else {
        (
            entry - atr * params.take_profit_mult,
            entry + atr * params.stop_mult,
        )
    };
    let last = (index + max_hold).min(candles.len() - 1);
    for (bar, candle) in candles.iter().enumerate().take(last + 1).skip(index + 1) {
        let age = bar - index;
        // 最后一根是持仓上限 bar，按超时处理，不再把止损移保本。
        let stale_active = stale > 0 && age >= stale && age < max_hold;
        let stop_price = if stale_active { entry } else { sl_price };
        let stop_hit = if long {
            candle.low <= stop_price
        } else {
            candle.high >= stop_price
        };
        // 同一根 bar 同时触发时按止损/保本优先，避免高估 TP。
        if stop_hit {
            return if stale_active {
                Outcome::Breakeven
            } else {
                Outcome::Sl
            };
        }
        let tp_hit = if long {
            candle.high >= tp_price
        } else {
            candle.low <= tp_price
        };
        if tp_hit {
            return Outcome::Tp(age);
        }
    }
    Outcome::Timeout
}

fn atr_at(candles: &[CandleSnapshot], index: usize, period: usize) -> Option<f64> {
    if period == 0 || index < period || index >= candles.len() {
        return None;
    }
    let mut sum = 0.0;
    for bar in index + 1 - period..=index {
        let previous_close = candles[bar - 1].close;
        let range = candles[bar].high.max(previous_close) - candles[bar].low.min(previous_close);
        if !range.is_finite() || range < 0.0 {
            return None;
        }
        sum += range;
    }
    let atr = sum / period as f64;
    (atr.is_finite() && atr > 0.0).then_some(atr)
}

fn median(values: &mut [usize]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) as f64 / 2.0
    } else {
        values[middle] as f64
    }
}

/// SOR 状态判定：与信号模型入场过滤同口径（RSI(14)、8 根收益、EMA9/EMA21 差）。
/// 在回放周期上近似模型的 1h 特征；bar 数不足时返回 false。
fn sor_state(closes: &[f64], index: usize, filter: SorFilter) -> bool {
    if index < 21 || closes.len() <= index {
        return false;
    }
    let ret8 = closes[index] / closes[index - 8] - 1.0;
    if !(ret8.is_finite() && ret8 > filter.ret8_min) {
        return false;
    }
    let ema = |span: usize| -> f64 {
        let alpha = 2.0 / (span as f64 + 1.0);
        let mut value = closes[0];
        for &close in &closes[1..=index] {
            value = alpha * close + (1.0 - alpha) * value;
        }
        value
    };
    let ema9 = ema(9);
    let ema21 = ema(21);
    if !(ema9.is_finite() && ema21.is_finite() && ema21 > 0.0) {
        return false;
    }
    if ema9 / ema21 - 1.0 <= filter.ema_gap_min {
        return false;
    }
    // RSI(14)：涨跌幅均值口径，与 pandas rolling RSI 近似。
    let period = 14usize;
    let mut up = 0.0;
    let mut down = 0.0;
    for bar in index + 1 - period..=index {
        let delta = closes[bar] - closes[bar - 1];
        if delta > 0.0 {
            up += delta;
        } else {
            down -= delta;
        }
    }
    if down <= 0.0 {
        return up > 0.0; // 全涨：RSI=100，必然过阈值
    }
    let rsi = 100.0 - 100.0 / (1.0 + up / down);
    rsi > filter.rsi_min
}

/// Kaufman 效率比：净位移 / 路径长度，1 表示一路单边，0 表示完全来回。
fn efficiency_ratio(candles: &[CandleSnapshot], window: usize) -> f64 {
    if window < 2 || candles.len() < window + 1 {
        return 0.0;
    }
    let start = candles.len() - 1 - window;
    let net = (candles[candles.len() - 1].close - candles[start].close).abs();
    let path: f64 = (start + 1..candles.len())
        .map(|index| (candles[index].close - candles[index - 1].close).abs())
        .sum();
    if path > 0.0 {
        net / path
    } else {
        0.0
    }
}

fn wick_ratio(candles: &[CandleSnapshot], window: usize) -> f64 {
    let start = candles.len().saturating_sub(window);
    let mut sum = 0.0;
    let mut count = 0usize;
    for candle in &candles[start..] {
        let range = candle.high - candle.low;
        if !range.is_finite() || range <= 0.0 {
            continue;
        }
        let body = (candle.close - candle.open).abs();
        sum += ((range - body) / range).clamp(0.0, 1.0);
        count += 1;
    }
    if count > 0 {
        sum / count as f64
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_candles(count: usize) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open: 100.0,
                high: 102.0,
                low: 98.0,
                close: 100.0,
                volume: 10.0,
                quote_volume: 0.0,
                taker_buy_quote_volume: 0.0,
            })
            .collect()
    }

    fn params() -> SpeedParams {
        SpeedParams {
            atr_period: 3,
            take_profit_mult: 2.5,
            stop_mult: 2.0,
            max_hold_bars: 3,
            stale_bars: 0,
            // 旧口径回放（逐 bar 双向）：几何测试保持原语义。
            sor_filter: None,
            short_only: false,
        }
    }

    fn sor_params(sor_filter: Option<SorFilter>, short_only: bool) -> SpeedParams {
        SpeedParams {
            atr_period: 3,
            take_profit_mult: 2.5,
            stop_mult: 2.0,
            max_hold_bars: 3,
            stale_bars: 0,
            sor_filter,
            short_only,
        }
    }

    fn rising_candles(n: usize) -> Vec<CandleSnapshot> {
        // 单边上行：每根收盘 +5%，便于构造 SOR 过热状态。
        (0..n)
            .map(|i| {
                let close = 100.0 * 1.05f64.powi(i as i32);
                CandleSnapshot {
                    close_time: i as i64 * 3_600_000,
                    open: close * 0.995,
                    high: close * 1.005,
                    low: close * 0.99,
                    close,
                    volume: 100.0,
                    quote_volume: 10_000.0,
                    taker_buy_quote_volume: 5_000.0,
                }
            })
            .collect()
    }

    #[test]
    fn short_only_replay_counts_half_the_legs() {
        let candles = flat_candles(20);
        let mut both = params();
        both.short_only = false;
        let mut short_only = params();
        short_only.short_only = true;
        let a = metrics(&candles, &both).unwrap();
        let b = metrics(&candles, &short_only).unwrap();
        assert_eq!(a.resolved, 2 * b.resolved, "双向样本数应为短向的两倍");
        assert_eq!(
            b.tp_hits + b.sl_hits + b.breakeven_hits + b.timeouts,
            b.resolved
        );
    }

    #[test]
    fn sor_gating_enters_only_on_pumped_bars_and_counts_opportunities() {
        let candles = rising_candles(40);
        let filter = SorFilter {
            rsi_min: 55.0,
            ret8_min: 0.025,
            ema_gap_min: 0.01,
        };
        let mut params = sor_params(Some(filter), true);
        params.atr_period = 3;
        params.max_hold_bars = 5;
        let speed = metrics(&candles, &params).unwrap();
        assert!(speed.sor_entries > 0, "单边上行应持续处于 SOR 状态");
        assert!(
            speed.resolved <= speed.sor_entries,
            "入场数不得超过触发机会数"
        );
        // 无过滤时逐 bar 入场：样本数应远大于门控后。
        let mut ungated = sor_params(None, true);
        ungated.atr_period = 3;
        ungated.max_hold_bars = 5;
        let raw = metrics(&candles, &ungated).unwrap();
        assert!(raw.resolved > speed.resolved, "门控必须减少入场样本");
    }

    #[test]
    fn sor_state_rejects_flat_series() {
        let closes: Vec<f64> = (0..40).map(|_| 100.0).collect();
        let filter = SorFilter {
            rsi_min: 55.0,
            ret8_min: 0.025,
            ema_gap_min: 0.01,
        };
        assert!(
            !sor_state(&closes, 30, filter),
            "横盘序列不满足任何 SOR 条件"
        );
        let rising: Vec<f64> = (0..40).map(|i| 100.0 * 1.05f64.powi(i)).collect();
        assert!(sor_state(&rising, 39, filter), "单边上行满足全部 SOR 条件");
    }

    #[test]
    fn atr_uses_true_range_of_flat_candles() {
        let candles = flat_candles(10);
        let atr = atr_at(&candles, 5, 3).unwrap();
        assert!((atr - 4.0).abs() < 1e-9);
        assert!(atr_at(&candles, 1, 3).is_none());
    }

    #[test]
    fn tp_is_hit_when_high_reaches_target() {
        let mut candles = flat_candles(10);
        candles[6].high = 111.0;
        let outcome = simulate_entry(&candles, 5, 4.0, true, &params(), 3, 0);
        assert_eq!(outcome, Outcome::Tp(1));
        // 空头镜像：低点打到 target。
        let mut candles = flat_candles(10);
        candles[6].low = 89.0;
        let outcome = simulate_entry(&candles, 5, 4.0, false, &params(), 3, 0);
        assert_eq!(outcome, Outcome::Tp(1));
    }

    #[test]
    fn same_bar_tp_and_sl_is_counted_as_sl() {
        let mut candles = flat_candles(10);
        candles[6].high = 111.0;
        candles[6].low = 91.0;
        let outcome = simulate_entry(&candles, 5, 4.0, true, &params(), 3, 0);
        assert_eq!(outcome, Outcome::Sl);
    }

    #[test]
    fn no_touch_within_hold_is_timeout() {
        let candles = flat_candles(10);
        let outcome = simulate_entry(&candles, 5, 4.0, true, &params(), 3, 0);
        assert_eq!(outcome, Outcome::Timeout);
    }

    #[test]
    fn stale_stop_moves_to_breakeven_after_the_configured_bars() {
        let mut candles = flat_candles(10);
        // 第 1 根不触发保本；第 2 根回到开仓价即按保本离场。
        candles[6].low = 99.0;
        let outcome = simulate_entry(&candles, 5, 4.0, true, &params(), 3, 2);
        assert_eq!(outcome, Outcome::Breakeven);
        // stale=0 时同一段行情不会保本离场。
        let outcome = simulate_entry(&candles, 5, 4.0, true, &params(), 3, 0);
        assert_eq!(outcome, Outcome::Timeout);
    }

    #[test]
    fn metrics_aggregates_both_directions_and_reports_speed() {
        let mut candles = flat_candles(30);
        // 用少量尖峰 bar 分别制造多头/空头 TP；其余 bar 保持平盘，
        // 保证入场时 ATR 仍是 4，不会被尖峰本身抬高。
        candles[20].high = 111.0;
        candles[24].low = 89.0;
        let speed = metrics(&candles, &params()).unwrap();
        assert!(speed.resolved > 0);
        assert!(speed.tp_hits > 0);
        assert!(speed.tp_rate > 0.0);
        assert!(speed.median_bars_to_tp >= 1.0);
        assert!(speed.speed_score > 0.0);
    }

    #[test]
    fn metrics_rejects_short_history() {
        let candles = flat_candles(4);
        assert!(metrics(&candles, &params()).is_none());
    }

    #[test]
    fn efficiency_and_wick_ratios_are_bounded() {
        let mut candles = flat_candles(30);
        for (index, candle) in candles.iter_mut().enumerate() {
            candle.close = 100.0 + index as f64;
        }
        let er = efficiency_ratio(&candles, 20);
        assert!((er - 1.0).abs() < 1e-9, "单边路径效率应为 1: {er}");
        let mut candle = flat_candles(1)[0].clone();
        candle.open = 99.0;
        candle.close = 101.0;
        candle.high = 102.0;
        candle.low = 98.0;
        let ratio = wick_ratio(&[candle], 1);
        assert!((ratio - 0.5).abs() < 1e-9);
    }
}
