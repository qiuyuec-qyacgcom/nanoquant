//! 资金费率口径：跨标的比较统一折算到 8h，分位使用固定 30 天时间窗。
//!
//! 币安 U 本位永续的结算周期按标的而异（1h / 4h / 8h，触及费率上限还会静默缩到
//! 1h），同样的数值 4h 费率等于 2 倍 8h 费率；分位若按固定点数取，对 8h 合约是
//! 10 天、对 4h 合约是 5 天、对 1h 合约只有 1.25 天。这里只放纯函数，回测与实盘
//! （行情快照、历史分位、模型特征）共用同一套归一与时间窗口径。

use serde::{Deserialize, Serialize};

pub const HOUR_MS: i64 = 3_600_000;
pub const EIGHT_HOUR_MS: i64 = 8 * HOUR_MS;
/// 币安 U 本位永续当前的三种结算周期（1h / 4h / 8h）。
pub const FUNDING_INTERVALS_MS: [i64; 3] = [HOUR_MS, 4 * HOUR_MS, EIGHT_HOUR_MS];
pub const FUNDING_WINDOW_MS: i64 = 30 * 24 * HOUR_MS;
pub const FUNDING_MIN_SAMPLES: usize = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FundingPoint {
    pub ts: i64,
    pub rate: f64,
}

/// 相邻两次结算的时间差吸附到 1h / 4h / 8h 三档；没有前一点或间隔非正时按 8h 兜底。
pub fn interval_ms(prev_ts: Option<i64>, ts: i64) -> i64 {
    match prev_ts {
        Some(prev) if ts > prev => {
            let delta = ts - prev;
            FUNDING_INTERVALS_MS
                .iter()
                .copied()
                .min_by_key(|candidate| (candidate - delta).abs())
                .unwrap_or(EIGHT_HOUR_MS)
        }
        _ => EIGHT_HOUR_MS,
    }
}

/// 折算到 8h 的资金费率：rate × (8h / 本次结算周期)。
pub fn rate_8h(rate: f64, interval_ms: i64) -> f64 {
    rate * (EIGHT_HOUR_MS as f64 / interval_ms.max(1) as f64)
}

pub fn interval_ms_at(points: &[FundingPoint], index: usize) -> i64 {
    let point = &points[index];
    if let Some(previous) = index.checked_sub(1) {
        interval_ms(Some(points[previous].ts), point.ts)
    } else if let Some(next) = points.get(index + 1) {
        // 首点没有前一点时用下一点的间隔推断，避免整段数据首期被当 8h。
        interval_ms(Some(point.ts), next.ts)
    } else {
        EIGHT_HOUR_MS
    }
}

/// 第 `index` 期按自身结算周期折算到 8h 的费率。
pub fn rate_8h_at(points: &[FundingPoint], index: usize) -> f64 {
    rate_8h(points[index].rate, interval_ms_at(points, index))
}

fn percentile_in_window<F>(
    points: &[FundingPoint],
    as_of_ms: i64,
    current_override: Option<f64>,
    rate_at: F,
) -> Option<f64>
where
    F: Fn(usize) -> f64,
{
    let end = points.partition_point(|point| point.ts <= as_of_ms);
    if end == 0 {
        return None;
    }
    let window_start_ms = as_of_ms.saturating_sub(FUNDING_WINDOW_MS);
    let start = points[..end].partition_point(|point| point.ts < window_start_ms);
    if end - start < FUNDING_MIN_SAMPLES {
        return None;
    }
    let current = current_override.unwrap_or_else(|| rate_at(end - 1));
    if !current.is_finite() {
        return None;
    }
    let mut valid = 0usize;
    let mut below = 0usize;
    for index in start..end {
        let rate = rate_at(index);
        if rate.is_finite() {
            valid += 1;
            if rate <= current {
                below += 1;
            }
        }
    }
    (valid >= FUNDING_MIN_SAMPLES).then(|| below as f64 / valid as f64)
}

/// 截至 `as_of_ms`、最近 30 天固定时间窗内的费率分位（含窗口内最后一期）。
///
/// 窗口内每一期都先按各自结算周期折算到 8h 再排名；窗口内不足 30 期返回 None。
/// `current_override` 供实盘使用：当前费率来自 premiumIndex（可能比已结算历史新
/// 一期），调用方需传入已折算到 8h 的当前费率；回测传 None 使用窗口内最后一期。
pub fn percentile_30d(
    points: &[FundingPoint],
    as_of_ms: i64,
    current_override: Option<f64>,
) -> Option<f64> {
    percentile_in_window(points, as_of_ms, current_override, |index| {
        rate_8h_at(points, index)
    })
}

/// 与 [`percentile_30d`] 相同，但使用调用方预先算好的 8h 归一费率序列，
/// 避免逐 bar 重复计算（训练样本构建用）。
pub fn percentile_30d_precomputed(
    points: &[FundingPoint],
    normalized: &[f64],
    as_of_ms: i64,
    current_override: Option<f64>,
) -> Option<f64> {
    if points.len() != normalized.len() {
        return None;
    }
    percentile_in_window(points, as_of_ms, current_override, |index| {
        normalized[index]
    })
}

/// 资金费时段槽画像：按 UTC 日内的 0..23 小时，统计最近 30 天每期结算费率均值。
///
/// 同一天不同结算槽的费率并不相同（例如 00:00 / 08:00 / 16:00 UTC 三槽存在稳定差异），
/// 因此不能用单一均值替代。原始 `FundingPoint.rate` 是每期结算的费率（4h 合约即 4h 费率），
/// 这里直接按结算槽平均，估算时每个跨过的槽只乘一次该槽均值。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FundingSlotProfile {
    means: [Option<f64>; 24],
    samples: [usize; 24],
}

impl FundingSlotProfile {
    pub fn mean_for_hour_utc(&self, hour: u32) -> Option<f64> {
        self.means[(hour % 24) as usize]
    }

    pub fn is_empty(&self) -> bool {
        self.samples.iter().all(|count| *count == 0)
    }
}

/// 用截至 `as_of_ms` 的最近 30 天结算记录，按 UTC 小时聚合每期结算费率均值。
pub fn slot_profile(points: &[FundingPoint], as_of_ms: i64) -> FundingSlotProfile {
    let start_ms = as_of_ms.saturating_sub(FUNDING_WINDOW_MS);
    let mut sums = [0.0_f64; 24];
    let mut counts = [0_usize; 24];
    for point in points {
        if point.ts < start_ms || point.ts > as_of_ms || !point.rate.is_finite() {
            continue;
        }
        let hour = (point.ts.div_euclid(HOUR_MS)).rem_euclid(24) as usize;
        sums[hour] += point.rate;
        counts[hour] += 1;
    }
    let mut profile = FundingSlotProfile::default();
    for hour in 0..24 {
        if counts[hour] > 0 {
            profile.means[hour] = Some(sums[hour] / counts[hour] as f64);
            profile.samples[hour] = counts[hour];
        }
    }
    profile
}

/// 持仓跨结算槽的资金费预估。
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct HoldingCostEstimate {
    /// 持仓窗口内跨过的结算槽数。
    pub slots: usize,
    /// 按方向计的资金费成本（bps）：正数 = 净支出，负数 = 净收取。
    pub funding_cost_bps: f64,
    /// 各槽费率之和（小数，未乘方向）。
    pub slot_rate_sum: f64,
}

/// 预期持有窗口（ms）：优先用信号的最长持有分钟数，其次 horizon_bars × 周期。
pub fn signal_horizon_ms(max_hold_minutes: i64, horizon_bars: i64, timeframe_ms: i64) -> i64 {
    if max_hold_minutes > 0 {
        max_hold_minutes.saturating_mul(60_000)
    } else if horizon_bars > 0 {
        horizon_bars.saturating_mul(timeframe_ms.max(1))
    } else {
        timeframe_ms.max(HOUR_MS)
    }
}

/// 预估从 `start_ms` 起持有 `horizon_ms` 跨过的结算槽成本。
///
/// 结算时刻从 `next_funding_time_ms` 起每 `interval_ms` 一个；`next` 缺失或已过期时
/// 按 UTC 整点周期对齐推下一个结算时刻。每个槽优先取画像里该 UTC 小时的历史均值，
/// 缺失时退回 `fallback_slot_rate`（单期费率，小数）。
pub fn estimate_future_holding_cost(
    profile: &FundingSlotProfile,
    next_funding_time_ms: i64,
    interval_ms: i64,
    start_ms: i64,
    horizon_ms: i64,
    side_sign: f64,
    fallback_slot_rate: f64,
) -> HoldingCostEstimate {
    if horizon_ms <= 0 {
        return HoldingCostEstimate::default();
    }
    let interval_ms = if interval_ms > 0 {
        interval_ms
    } else {
        EIGHT_HOUR_MS
    };
    let end_ms = start_ms.saturating_add(horizon_ms);
    let mut cursor = if next_funding_time_ms > start_ms {
        next_funding_time_ms
    } else {
        (start_ms.div_euclid(interval_ms) + 1).saturating_mul(interval_ms)
    };
    let mut slots = 0usize;
    let mut rate_sum = 0.0_f64;
    while cursor <= end_ms && slots < 10_000 {
        let hour = (cursor.div_euclid(HOUR_MS)).rem_euclid(24) as u32;
        let rate = profile
            .mean_for_hour_utc(hour)
            .unwrap_or(fallback_slot_rate);
        if rate.is_finite() {
            rate_sum += rate;
            slots += 1;
        }
        let next = cursor.saturating_add(interval_ms);
        if next <= cursor {
            break;
        }
        cursor = next;
    }
    HoldingCostEstimate {
        slots,
        funding_cost_bps: side_sign * rate_sum * 10_000.0,
        slot_rate_sum: rate_sum,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_snaps_to_one_four_or_eight_hours() {
        let hour = HOUR_MS;
        assert_eq!(interval_ms(None, 0), 8 * hour);
        assert_eq!(interval_ms(Some(0), hour), hour);
        assert_eq!(interval_ms(Some(0), 4 * hour), 4 * hour);
        assert_eq!(interval_ms(Some(0), 8 * hour), 8 * hour);
        assert_eq!(interval_ms(Some(0), 0), 8 * hour);
        assert_eq!(rate_8h(0.0001, hour), 0.0008);
        assert_eq!(rate_8h(0.0001, 4 * hour), 0.0002);
        assert_eq!(rate_8h(0.0001, 8 * hour), 0.0001);
    }

    #[test]
    fn slot_profile_averages_each_utc_hour_over_the_fixed_window() {
        let hour = HOUR_MS;
        let day = 24 * hour;
        let as_of = 10 * day;
        let mut points = Vec::new();
        // 三天 00/08/16 UTC 三槽：00 槽 0.0012、08 槽 0.00084、16 槽 0.00071。
        for day_index in 0..3_i64 {
            let base = (9 - day_index) * day;
            points.push(FundingPoint { ts: base, rate: 0.0012 });
            points.push(FundingPoint {
                ts: base + 8 * hour,
                rate: 0.00084,
            });
            points.push(FundingPoint {
                ts: base + 16 * hour,
                rate: 0.00071,
            });
        }
        // 40 天前的一期不得进入 30 天画像。
        points.push(FundingPoint {
            ts: as_of - 40 * day,
            rate: 0.5,
        });
        let profile = slot_profile(&points, as_of);
        assert_eq!(profile.samples[0], 3);
        assert_eq!(profile.samples[8], 3);
        assert_eq!(profile.samples[16], 3);
        assert_eq!(profile.samples[4], 0);
        assert!((profile.mean_for_hour_utc(0).unwrap() - 0.0012).abs() < 1e-12);
        assert!((profile.mean_for_hour_utc(8).unwrap() - 0.00084).abs() < 1e-12);
        assert!((profile.mean_for_hour_utc(16).unwrap() - 0.00071).abs() < 1e-12);
        assert!(profile.mean_for_hour_utc(4).is_none());
    }

    #[test]
    fn holding_cost_uses_crossed_slot_rates_and_side() {
        let hour = HOUR_MS;
        let day = 24 * hour;
        let as_of = 10 * day;
        let mut points = Vec::new();
        for day_index in 0..3_i64 {
            let base = (9 - day_index) * day;
            points.push(FundingPoint { ts: base, rate: 0.0012 });
            points.push(FundingPoint {
                ts: base + 8 * hour,
                rate: 0.00084,
            });
            points.push(FundingPoint {
                ts: base + 16 * hour,
                rate: 0.00071,
            });
        }
        let profile = slot_profile(&points, as_of);
        // 06:00 UTC 入场持 6h（到 12:00）：跨过 08:00 槽 → 8.4 bps；空头方向相反。
        let start = as_of + 6 * hour;
        let long = estimate_future_holding_cost(
            &profile,
            as_of + 8 * hour,
            8 * hour,
            start,
            6 * hour,
            1.0,
            0.0,
        );
        assert_eq!(long.slots, 1);
        assert!((long.funding_cost_bps - 8.4).abs() < 1e-9);
        let short = estimate_future_holding_cost(
            &profile,
            as_of + 8 * hour,
            8 * hour,
            start,
            6 * hour,
            -1.0,
            0.0,
        );
        assert!((short.funding_cost_bps + 8.4).abs() < 1e-9);

        // 07:00 入场持 12h（到 19:00）：跨 08:00 与 16:00 两槽 → (8.4+7.1) = 15.5 bps。
        let two = estimate_future_holding_cost(
            &profile,
            as_of + 8 * hour,
            8 * hour,
            as_of + 7 * hour,
            12 * hour,
            1.0,
            0.0,
        );
        assert_eq!(two.slots, 2);
        assert!((two.funding_cost_bps - 15.5).abs() < 1e-9);

        // next 缺失时按 UTC 整点对齐推下一槽（07:00 入场 → 08:00）。
        let inferred = estimate_future_holding_cost(
            &profile,
            0,
            8 * hour,
            as_of + 7 * hour,
            2 * hour,
            1.0,
            0.0,
        );
        assert_eq!(inferred.slots, 1);
        assert!((inferred.funding_cost_bps - 8.4).abs() < 1e-9);

        // 画像缺失的小时用单期 fallback 费率，而不是跳过该槽。
        let fallback = estimate_future_holding_cost(
            &FundingSlotProfile::default(),
            as_of + 8 * hour,
            8 * hour,
            as_of + 6 * hour,
            6 * hour,
            1.0,
            0.0005,
        );
        assert_eq!(fallback.slots, 1);
        assert!((fallback.funding_cost_bps - 5.0).abs() < 1e-9);

        // 4h 结算的 6 个槽按各自小时画像：03:00 入场持 2h 跨 04:00 槽。
        let mut four_h_points = Vec::new();
        for day_index in 0..2_i64 {
            let base = (9 - day_index) * day;
            four_h_points.push(FundingPoint {
                ts: base + 4 * hour,
                rate: 0.0002,
            });
        }
        let four_profile = slot_profile(&four_h_points, as_of);
        let one = estimate_future_holding_cost(
            &four_profile,
            as_of + 4 * hour,
            4 * hour,
            as_of + 3 * hour,
            2 * hour,
            1.0,
            0.0,
        );
        assert_eq!(one.slots, 1);
        assert!((one.funding_cost_bps - 2.0).abs() < 1e-9);

        assert_eq!(signal_horizon_ms(240, 4, 4 * hour), 4 * hour);
        assert_eq!(signal_horizon_ms(0, 4, 4 * hour), 16 * hour);
    }
}
