//! 跨策略分数校准。
//!
//! 多条策略各自打分，原始分数的分布并不一致：同一条 0.62 在趋势策略里可能只是
//! 中位，在均值回归策略里可能已经是高分。直接取 max 会让“习惯给高分”的策略
//! 长期霸占开仓名额。这里按策略维护滚动均值/标准差，把原始分转换成
//! “原始分 + 该策略近期相对分位”的混合分，仅用于同标的多策略竞争；
//! 胜出后仍把原始分还原给风控与 AI，避免改变仓位和复核口径。
//!
//! 不使用历史盈亏标签，因此不依赖成交样本，也不会把几十笔噪声拟合成胜率。

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::entry_strategies::{StrategyKind, StrategySignal};

/// 校准参数，读取 `strategy.ensemble` 根节点，缺省即可用。
#[derive(Debug, Clone, Copy)]
pub struct CalibrationCfg {
    pub enabled: bool,
    pub min_samples: u64,
    pub blend: f64,
}

impl CalibrationCfg {
    pub fn from_strategy(strategy: &Value) -> Self {
        let root = &strategy["ensemble"];
        Self {
            enabled: root["calibration_enabled"].as_bool().unwrap_or(true),
            min_samples: root["calibration_min_samples"]
                .as_u64()
                .unwrap_or(20)
                .clamp(5, 500),
            blend: root["calibration_blend"]
                .as_f64()
                .unwrap_or(0.5)
                .clamp(0.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RunningStats {
    count: u64,
    mean: f64,
    m2: f64,
}

impl RunningStats {
    fn push(&mut self, value: f64) {
        self.count += 1;
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (value - self.mean);
    }

    fn stddev(&self) -> f64 {
        if self.count > 1 {
            (self.m2 / (self.count - 1) as f64).sqrt()
        } else {
            0.0
        }
    }
}

/// 进程内校准状态；跟着 EngineControl 生命周期复用，重启后重新热身。
#[derive(Debug, Default)]
pub struct ScoreCalibrator {
    stats: HashMap<StrategyKind, RunningStats>,
}

impl ScoreCalibrator {
    /// 校准同一轮的所有候选信号。原始分写入 features，胜出后由调用方还原。
    pub fn calibrate(&mut self, signals: &mut [StrategySignal], cfg: &CalibrationCfg) {
        for signal in signals {
            let raw = signal.score.clamp(0.0, 1.0);
            let stats = self.stats.entry(signal.strategy).or_default();
            // 即使校准关闭也持续积累分布，重新打开时不用重新热身。
            stats.push(raw);
            let stddev = stats.stddev();
            let warmed = cfg.enabled && stats.count >= cfg.min_samples && stddev > 1e-9;
            let z = if warmed {
                ((raw - stats.mean) / stddev).clamp(-3.0, 3.0)
            } else {
                0.0
            };
            // 相对分位近似：z=0 -> 0.5，z=+3 -> 0.99，z=-3 -> 0.01。
            let percentile = (0.5 + 0.4 * z).clamp(0.01, 0.99);
            let calibrated = if warmed {
                (raw * (1.0 - cfg.blend) + percentile * cfg.blend).clamp(0.0, 1.0)
            } else {
                raw
            };
            signal.score = calibrated;
            if let Some(features) = signal.features.as_object_mut() {
                features.insert(
                    "score_calibration".into(),
                    json!({
                        "enabled": cfg.enabled,
                        "strategy": signal.strategy.name(),
                        "raw": raw,
                        "calibrated": calibrated,
                        "z": z,
                        "mean": stats.mean,
                        "std": stddev,
                        "samples": stats.count,
                        "min_samples": cfg.min_samples,
                        "blend": cfg.blend,
                    }),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(strategy: StrategyKind, score: f64) -> StrategySignal {
        StrategySignal {
            strategy,
            side: "long",
            score,
            reason: String::new(),
            features: json!({}),
        }
    }

    #[test]
    fn warmup_keeps_raw_score() {
        let cfg = CalibrationCfg {
            enabled: true,
            min_samples: 5,
            blend: 0.5,
        };
        let mut calibrator = ScoreCalibrator::default();
        let mut signals = vec![signal(StrategyKind::Trend, 0.62)];
        calibrator.calibrate(&mut signals, &cfg);
        assert!((signals[0].score - 0.62).abs() < 1e-9);
    }

    #[test]
    fn relative_strength_is_boosted_after_warmup() {
        let cfg = CalibrationCfg {
            enabled: true,
            min_samples: 5,
            blend: 1.0,
        };
        let mut calibrator = ScoreCalibrator::default();
        // 趋势策略历史分布在 0.60 附近；先热身 6 条。
        for score in [0.58, 0.59, 0.60, 0.61, 0.62, 0.60] {
            let mut warm = vec![signal(StrategyKind::Trend, score)];
            calibrator.calibrate(&mut warm, &cfg);
        }
        let mut signals = vec![
            signal(StrategyKind::Trend, 0.66),
            signal(StrategyKind::MeanReversion, 0.66),
        ];
        calibrator.calibrate(&mut signals, &cfg);
        // 均值回归尚未热身，z=0 -> 0.5；趋势 0.66 高于自身均值，分位应更高。
        assert!(
            signals[0].score > signals[1].score,
            "trend={} mean_reversion={}",
            signals[0].score,
            signals[1].score
        );
    }

    #[test]
    fn blend_zero_keeps_raw_score() {
        let cfg = CalibrationCfg {
            enabled: true,
            min_samples: 1,
            blend: 0.0,
        };
        let mut calibrator = ScoreCalibrator::default();
        let mut signals = vec![signal(StrategyKind::Breakout, 0.73)];
        calibrator.calibrate(&mut signals, &cfg);
        assert!((signals[0].score - 0.73).abs() < 1e-9);
        assert_eq!(
            signals[0].features["score_calibration"]["raw"]
                .as_f64()
                .unwrap(),
            0.73
        );
    }

    #[test]
    fn disabled_keeps_raw_score_but_tracks_samples() {
        let cfg = CalibrationCfg {
            enabled: false,
            min_samples: 1,
            blend: 1.0,
        };
        let mut calibrator = ScoreCalibrator::default();
        let mut signals = vec![signal(StrategyKind::NqQxqy, 0.8)];
        calibrator.calibrate(&mut signals, &cfg);
        assert!((signals[0].score - 0.8).abs() < 1e-9);
        assert_eq!(
            signals[0].features["score_calibration"]["samples"]
                .as_u64()
                .unwrap(),
            1
        );
    }
}
