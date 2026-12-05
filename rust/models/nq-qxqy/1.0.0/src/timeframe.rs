//! 时段自适配：从 K 线时间戳推断 bar 周期，并把时间窗口换算成 bar 数。
//!
//! 模型的主周期输入统一放在 `candles_1h` 槽位，但该槽位实际承载的是策略主周期
//! （15m/30m/1h/4h 等）。这里不依赖外部传入周期，直接从 K 线时间戳推断，
//! 让同一套模型参数在任意周期下保持时间语义一致；1h 周期下所有换算均为恒等，
//! 历史行为与版本号不变。

use nanoquant_model_sdk::Bar;

/// 推断失败时的回退周期：1 小时，与模型历史默认行为一致。
pub const DEFAULT_INTERVAL_MS: i64 = 3_600_000;
const MIN_INTERVAL_MS: i64 = 60_000; // 1m
const MAX_INTERVAL_MS: i64 = 86_400_000; // 1d
/// 8 小时在 1m 周期下的最大 bar 数，避免异常输入产生荒谬的 horizon。
const MAX_HORIZON_BARS: i64 = 480;

/// 从最近 K 线的开盘时间差推断周期，取中位数以抵抗缺口/异常 bar。
pub fn infer_interval_ms(bars: &[Bar]) -> i64 {
    let mut deltas = Vec::new();
    for pair in bars.windows(2).rev().take(200) {
        let delta = pair[1].open_time - pair[0].open_time;
        if (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&delta) {
            deltas.push(delta);
        }
    }
    if deltas.is_empty() {
        // 兼容 open_time 缺失但 close_time 完整的输入。
        for pair in bars.windows(2).rev().take(200) {
            let delta = pair[1].close_time - pair[0].close_time;
            if (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&delta) {
                deltas.push(delta);
            }
        }
    }
    if deltas.is_empty() {
        return DEFAULT_INTERVAL_MS;
    }
    deltas.sort_unstable();
    deltas[deltas.len() / 2]
}

/// 时间窗口（小时）换算成 bar 数，至少 1 根。
pub fn bars_for_hours(interval_ms: i64, hours: f64) -> usize {
    if !hours.is_finite() || hours <= 0.0 {
        return 1;
    }
    let interval = interval_ms.max(MIN_INTERVAL_MS);
    ((hours * 3_600_000.0) / interval as f64)
        .round()
        .max(1.0) as usize
}

/// 24 小时窗口对应的 bar 数。
pub fn bars_for_24h(interval_ms: i64) -> usize {
    bars_for_hours(interval_ms, 24.0)
}

/// 把当前周期的 ATR% 折算到 1h 等价波动，用于跨周期可比的 regime 阈值。
pub fn atr_to_1h_scale(interval_ms: i64) -> f64 {
    let interval = interval_ms.max(MIN_INTERVAL_MS);
    (DEFAULT_INTERVAL_MS as f64 / interval as f64).sqrt()
}

/// 24h 窗口波动相对单 bar ATR 的缩放；1h 周期恒为 1，保证历史行为不变。
pub fn atr_to_24h_scale(interval_ms: i64) -> f64 {
    (bars_for_24h(interval_ms) as f64 / 24.0).sqrt()
}

/// 把按 1h 校准的 horizon_bars 换算到当前周期；1h 周期不变。
pub fn scale_horizon_bars(base_bars: i64, interval_ms: i64) -> i64 {
    let interval = interval_ms.max(MIN_INTERVAL_MS);
    let scaled = base_bars as f64 * DEFAULT_INTERVAL_MS as f64 / interval as f64;
    scaled.round().clamp(1.0, MAX_HORIZON_BARS as f64) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(interval_ms: i64, count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| Bar {
                open_time: index as i64 * interval_ms,
                close_time: (index as i64 + 1) * interval_ms,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn infers_common_intervals() {
        assert_eq!(infer_interval_ms(&bars(900_000, 20)), 900_000);
        assert_eq!(infer_interval_ms(&bars(1_800_000, 20)), 1_800_000);
        assert_eq!(infer_interval_ms(&bars(3_600_000, 20)), 3_600_000);
        assert_eq!(infer_interval_ms(&bars(14_400_000, 20)), 14_400_000);
    }

    #[test]
    fn falls_back_to_1h_without_history() {
        assert_eq!(infer_interval_ms(&[]), DEFAULT_INTERVAL_MS);
        assert_eq!(infer_interval_ms(&bars(3_600_000, 1)), DEFAULT_INTERVAL_MS);
    }

    #[test]
    fn converts_time_windows_to_bars() {
        assert_eq!(bars_for_24h(3_600_000), 24);
        assert_eq!(bars_for_24h(900_000), 96);
        assert_eq!(bars_for_24h(1_800_000), 48);
        assert_eq!(bars_for_24h(14_400_000), 6);
    }

    #[test]
    fn horizon_scales_from_1h_base() {
        assert_eq!(scale_horizon_bars(8, 3_600_000), 8);
        assert_eq!(scale_horizon_bars(8, 900_000), 32);
        assert_eq!(scale_horizon_bars(8, 1_800_000), 16);
        assert_eq!(scale_horizon_bars(8, 14_400_000), 2);
        assert_eq!(scale_horizon_bars(8, 60_000), 480);
    }

    #[test]
    fn atr_scales_are_identity_at_1h() {
        assert!((atr_to_1h_scale(3_600_000) - 1.0).abs() < 1e-9);
        assert!((atr_to_24h_scale(3_600_000) - 1.0).abs() < 1e-9);
    }
}
