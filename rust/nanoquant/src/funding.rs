//! 资金费率口径：跨标的比较统一折算到 8h。
//!
//! 币安 U 本位永续的结算周期按标的而异（1h / 4h / 8h，触及费率上限还会静默缩到
//! 1h），同样的数值 4h 费率等于 2 倍 8h 费率。这里只放纯函数，行情快照统一使用同一套归一口径。

use serde::{Deserialize, Serialize};

pub const HOUR_MS: i64 = 3_600_000;
pub const EIGHT_HOUR_MS: i64 = 8 * HOUR_MS;
/// 币安 U 本位永续当前的三种结算周期（1h / 4h / 8h）。
pub const FUNDING_INTERVALS_MS: [i64; 3] = [HOUR_MS, 4 * HOUR_MS, EIGHT_HOUR_MS];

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
