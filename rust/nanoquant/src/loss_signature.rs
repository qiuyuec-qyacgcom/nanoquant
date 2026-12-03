//! 败率共同点硬门禁：只做入场前可计算的算术判定，不依赖 AI。
//!
//! 7 条特征来自被拒样本取证，命中任意一条即拒绝开仓并写审计，
//! 不消耗 AI 调用。阈值全部来自 `strategy.loss_signature` 配置。

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LossSignatureConfig {
    pub(crate) enabled: bool,
    pub(crate) atr_pct_min: f64,
    pub(crate) expected_edge_bps_max: f64,
    pub(crate) chase_distance_pct_max: f64,
    pub(crate) trend_consistency_max: f64,
    pub(crate) spread_bps_min: f64,
    pub(crate) volume_impact_max: f64,
    pub(crate) vol_ratio_max: f64,
    pub(crate) check_atr_pct: bool,
    pub(crate) check_expected_edge: bool,
    pub(crate) check_chase_distance: bool,
    pub(crate) check_trend_consistency: bool,
    pub(crate) check_spread: bool,
    pub(crate) check_volume_impact: bool,
    pub(crate) check_vol_ratio: bool,
}

impl Default for LossSignatureConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            atr_pct_min: 1.47,
            expected_edge_bps_max: 56.0,
            chase_distance_pct_max: 0.73,
            trend_consistency_max: 0.42,
            spread_bps_min: 6.36,
            volume_impact_max: 0.72,
            vol_ratio_max: 1.02,
            check_atr_pct: true,
            check_expected_edge: true,
            check_chase_distance: true,
            check_trend_consistency: true,
            check_spread: true,
            check_volume_impact: true,
            check_vol_ratio: true,
        }
    }
}

fn number(raw: &Value, key: &str, fallback: f64) -> f64 {
    raw.get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn toggle(raw: &Value, key: &str) -> bool {
    match raw.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().map(|value| value != 0.0).unwrap_or(true),
        _ => true,
    }
}

impl LossSignatureConfig {
    pub(crate) fn from_strategy(strategy: &Value) -> Self {
        let defaults = Self::default();
        let raw = &strategy["loss_signature"];
        Self {
            enabled: match raw.get("enabled") {
                Some(Value::Bool(value)) => *value,
                Some(Value::Number(number)) => {
                    number.as_f64().map(|value| value != 0.0).unwrap_or(true)
                }
                _ => defaults.enabled,
            },
            atr_pct_min: number(raw, "atr_pct_min", defaults.atr_pct_min),
            expected_edge_bps_max: number(
                raw,
                "expected_edge_bps_max",
                defaults.expected_edge_bps_max,
            ),
            chase_distance_pct_max: number(
                raw,
                "chase_distance_pct_max",
                defaults.chase_distance_pct_max,
            ),
            trend_consistency_max: number(
                raw,
                "trend_consistency_max",
                defaults.trend_consistency_max,
            ),
            spread_bps_min: number(raw, "spread_bps_min", defaults.spread_bps_min),
            volume_impact_max: number(raw, "volume_impact_max", defaults.volume_impact_max),
            vol_ratio_max: number(raw, "vol_ratio_max", defaults.vol_ratio_max),
            check_atr_pct: toggle(raw, "check_atr_pct"),
            check_expected_edge: toggle(raw, "check_expected_edge"),
            check_chase_distance: toggle(raw, "check_chase_distance"),
            check_trend_consistency: toggle(raw, "check_trend_consistency"),
            check_spread: toggle(raw, "check_spread"),
            check_volume_impact: toggle(raw, "check_volume_impact"),
            check_vol_ratio: toggle(raw, "check_vol_ratio"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LossSignatureHit {
    pub(crate) item: &'static str,
    pub(crate) label: &'static str,
    pub(crate) value: f64,
    pub(crate) threshold: f64,
    pub(crate) op: &'static str,
}

impl LossSignatureHit {
    pub(crate) fn to_json(&self) -> Value {
        serde_json::json!({
            "item": self.item,
            "label": self.label,
            "value": self.value,
            "threshold": self.threshold,
            "op": self.op,
        })
    }

    pub(crate) fn describe(&self) -> String {
        format!(
            "{} {} {:.4}（阈值{} {:.4}）",
            self.label, self.item, self.value, self.op, self.threshold
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LossSignatureInput {
    pub(crate) atr_pct: f64,
    pub(crate) expected_edge_bps: Option<f64>,
    pub(crate) chase_distance_pct: f64,
    pub(crate) trend_consistency: f64,
    pub(crate) spread_bps: f64,
    pub(crate) volume_impact: f64,
    pub(crate) vol_ratio: f64,
}

pub(crate) fn evaluate(
    config: &LossSignatureConfig,
    input: &LossSignatureInput,
) -> Vec<LossSignatureHit> {
    if !config.enabled {
        return Vec::new();
    }
    let mut hits = Vec::new();
    if config.check_atr_pct && input.atr_pct < config.atr_pct_min {
        hits.push(LossSignatureHit {
            item: "atr_pct",
            label: "波动不足",
            value: input.atr_pct,
            threshold: config.atr_pct_min,
            op: "<",
        });
    }
    if let Some(edge) = input.expected_edge_bps {
        if config.check_expected_edge && edge > config.expected_edge_bps_max {
            hits.push(LossSignatureHit {
                item: "expected_edge_bps",
                label: "边际过薄",
                value: edge,
                threshold: config.expected_edge_bps_max,
                op: ">",
            });
        }
    }
    if config.check_chase_distance && input.chase_distance_pct > config.chase_distance_pct_max {
        hits.push(LossSignatureHit {
            item: "chase_distance_pct",
            label: "追价距离过大",
            value: input.chase_distance_pct,
            threshold: config.chase_distance_pct_max,
            op: ">",
        });
    }
    if config.check_trend_consistency && input.trend_consistency > config.trend_consistency_max {
        hits.push(LossSignatureHit {
            item: "trend_consistency",
            label: "趋势一致率过高",
            value: input.trend_consistency,
            threshold: config.trend_consistency_max,
            op: ">",
        });
    }
    if config.check_spread && input.spread_bps < config.spread_bps_min {
        hits.push(LossSignatureHit {
            item: "spread_bps",
            label: "流动性差",
            value: input.spread_bps,
            threshold: config.spread_bps_min,
            op: "<",
        });
    }
    if config.check_volume_impact && input.volume_impact > config.volume_impact_max {
        hits.push(LossSignatureHit {
            item: "volume_impact",
            label: "缩量进场",
            value: input.volume_impact,
            threshold: config.volume_impact_max,
            op: ">",
        });
    }
    if config.check_vol_ratio && input.vol_ratio > config.vol_ratio_max {
        hits.push(LossSignatureHit {
            item: "vol_ratio",
            label: "量能不足",
            value: input.vol_ratio,
            threshold: config.vol_ratio_max,
            op: ">",
        });
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> LossSignatureInput {
        LossSignatureInput {
            atr_pct: 2.0,
            expected_edge_bps: Some(20.0),
            chase_distance_pct: 0.2,
            trend_consistency: 0.2,
            spread_bps: 10.0,
            volume_impact: 0.5,
            vol_ratio: 0.9,
        }
    }

    #[test]
    fn clean_candidate_passes_all_items() {
        assert!(evaluate(&LossSignatureConfig::default(), &input()).is_empty());
    }

    #[test]
    fn low_atr_is_rejected() {
        let config = LossSignatureConfig::default();
        let mut item = input();
        item.atr_pct = 1.0;
        let hits = evaluate(&config, &item);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item, "atr_pct");
        assert_eq!(hits[0].op, "<");
    }

    #[test]
    fn each_signature_can_be_switched_off_individually() {
        let mut config = LossSignatureConfig::default();
        config.check_atr_pct = false;
        let mut item = input();
        item.atr_pct = 0.1;
        assert!(evaluate(&config, &item).is_empty());
    }

    #[test]
    fn master_switch_disables_gate() {
        let mut config = LossSignatureConfig::default();
        config.enabled = false;
        let mut item = input();
        item.atr_pct = 0.0;
        item.spread_bps = 0.0;
        assert!(evaluate(&config, &item).is_empty());
    }

    #[test]
    fn seven_items_can_all_fire_together() {
        let config = LossSignatureConfig::default();
        let item = LossSignatureInput {
            atr_pct: 0.5,
            expected_edge_bps: Some(80.0),
            chase_distance_pct: 1.0,
            trend_consistency: 0.8,
            spread_bps: 2.0,
            volume_impact: 1.2,
            vol_ratio: 1.5,
        };
        let hits = evaluate(&config, &item);
        assert_eq!(hits.len(), 7);
    }

    #[test]
    fn config_reads_strategy_section_and_defaults() {
        let strategy = serde_json::json!({
            "loss_signature": {
                "enabled": true,
                "atr_pct_min": 2.0,
                "check_spread": false
            }
        });
        let config = LossSignatureConfig::from_strategy(&strategy);
        assert_eq!(config.atr_pct_min, 2.0);
        assert!(!config.check_spread);
        assert_eq!(config.expected_edge_bps_max, 56.0);
        assert!(LossSignatureConfig::from_strategy(&serde_json::json!({})).enabled);
    }
}