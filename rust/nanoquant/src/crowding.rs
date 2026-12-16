//! N4 拥挤度仪表：四源分位合成，仅用于减仓/降杠杆触发与审计，不做开仓信号。
//!
//! 四源：资金费率分位、OI 变动分位、散户多空比分位、清算量分位。
//! 各源缺失时只平均可用源；少于 2 个源返回 None，避免单源误判。

pub fn composite_crowding_percentile(sources: [Option<f64>; 4]) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0usize;
    for value in sources.into_iter().flatten() {
        if value.is_finite() {
            sum += value.clamp(0.0, 1.0);
            count += 1;
        }
    }
    (count >= 2).then_some(sum / count as f64)
}

pub fn crowding_level(percentile: f64) -> &'static str {
    if percentile >= 0.90 {
        "extreme_high"
    } else if percentile >= 0.75 {
        "high"
    } else if percentile <= 0.10 {
        "extreme_low"
    } else if percentile <= 0.25 {
        "low"
    } else {
        "neutral"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_requires_two_sources_and_averages_available() {
        assert!(composite_crowding_percentile([Some(0.9), None, None, None]).is_none());
        let value = composite_crowding_percentile([Some(0.9), Some(0.7), None, Some(0.8)])
            .expect("三源应可合成");
        assert!((value - 0.8).abs() < 1e-9);
        assert_eq!(crowding_level(value), "high");
        assert_eq!(crowding_level(0.95), "extreme_high");
        assert_eq!(crowding_level(0.05), "extreme_low");
    }
}
