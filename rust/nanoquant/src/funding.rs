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
    #[allow(dead_code)]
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
}
