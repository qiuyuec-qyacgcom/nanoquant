//! 标的 TP 速度回放：按当前止盈/止损几何，估计标的能在多短时间内打到止盈。
//!
//! 这里只做纯计算，不访问网络与数据库，便于用单测钉住边界。
//! 回放口径与实际出场保持一致：TP = take_profit_atr_mult × ATR，
//! SL = stop_distance_atr_mult × ATR，最长持仓按 `max_hold_hours` 折算成 bar 数；
//! 到 `stale_exit_hours` 后把止损移到保本，与 runtime 的时间止损一致。
//! 同一根 bar 同时触发 TP 与 SL 时按 SL 计（保守）。

use crate::providers::CandleSnapshot;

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

    for index in params.atr_period..candles.len() - 1 {
        let Some(atr) = atr_at(candles, index, params.atr_period) else {
            continue;
        };
        for long in [true, false] {
            match simulate_entry(candles, index, atr, long, params, max_hold, stale) {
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
        }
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
