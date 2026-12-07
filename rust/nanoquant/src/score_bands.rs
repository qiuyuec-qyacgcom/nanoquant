//! 量化分数区间方向规则。
//!
//! 线上样本显示：强负分空单、0.45~0.55 多单是主要亏损来源；本模块把
//! 分数区间直接映射为期望方向。只处理“分数符号与当前信号方向一致”的
//! 常规量化信号，AI 候选或符号错配的信号保持原方向，避免误反转。

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScoreBandCfg {
    pub enabled: bool,
    pub shadow: bool,
    pub strong_short_below: f64,
    pub long_reverse_low: f64,
    pub long_reverse_high: f64,
    pub dead_zone_low: f64,
    pub dead_zone_high: f64,
}

impl Default for ScoreBandCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            shadow: false,
            strong_short_below: -0.30,
            long_reverse_low: 0.45,
            long_reverse_high: 0.55,
            dead_zone_low: -0.20,
            dead_zone_high: 0.20,
        }
    }
}

impl ScoreBandCfg {
    pub(crate) fn from_strategy(strategy: &Value) -> Self {
        let raw = strategy.get("score_band_reverse").unwrap_or(&Value::Null);
        let number = |key: &str, default: f64| {
            raw.get(key)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(default)
        };
        let low = number("long_reverse_low", 0.45).clamp(0.0, 1.0);
        let high = number("long_reverse_high", 0.55).clamp(0.0, 1.0);
        let (long_reverse_low, long_reverse_high) = if low <= high {
            (low, high)
        } else {
            (high, low)
        };
        let dead_low = number("dead_zone_low", -0.20).clamp(-1.0, 1.0);
        let dead_high = number("dead_zone_high", 0.20).clamp(-1.0, 1.0);
        let (dead_zone_low, dead_zone_high) = if dead_low <= dead_high {
            (dead_low, dead_high)
        } else {
            (dead_high, dead_low)
        };
        Self {
            enabled: raw
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            shadow: raw.get("shadow").and_then(Value::as_bool).unwrap_or(false),
            // 强负分阈值必须在负半轴，否则会把整个负分区间都反手。
            strong_short_below: number("strong_short_below", -0.30).min(-0.01),
            long_reverse_low,
            long_reverse_high,
            dead_zone_low,
            dead_zone_high,
        }
    }
}

/// 低分禁区：分数绝对值过小时量化没有明确方向，直接跳过开仓。
pub(crate) fn in_dead_zone(score: f64, cfg: &ScoreBandCfg) -> bool {
    cfg.enabled
        && score.is_finite()
        && score >= cfg.dead_zone_low
        && score <= cfg.dead_zone_high
}

/// 返回分数区间要求的方向；`None` 表示该分数不参与本规则。
///
/// - 空单：`score < strong_short_below` 反手做多，否则维持做空；
/// - 多单：`long_reverse_low <= score <= long_reverse_high` 反手做空，
///   `< long_reverse_low` 或 `> long_reverse_high` 维持做多。
pub(crate) fn target_side(score: f64, side: &str, cfg: &ScoreBandCfg) -> Option<&'static str> {
    if !cfg.enabled || !score.is_finite() || score == 0.0 {
        return None;
    }
    if score < 0.0 {
        if side != "short" {
            return None;
        }
        return Some(if score < cfg.strong_short_below {
            "long"
        } else {
            "short"
        });
    }
    if side != "long" {
        return None;
    }
    Some(if score < cfg.long_reverse_low {
        "long"
    } else if score <= cfg.long_reverse_high {
        "short"
    } else {
        "long"
    })
}

/// 逆势检查是否适用于当前信号（多空对称）。
///
/// 只对“方向没有被分数规则反手”的信号生效：
/// - 原始空单 / 最终空单：模型趋势明显向上且 24h 上涨 → 跳过；
/// - 原始多单 / 最终多单：模型趋势明显向下且 24h 下跌 → 跳过；
/// - 0.45~0.55 多单被反手成空单、强负分空单被反手成多单时，不再被逆势闸门二次否决。
pub(crate) fn counter_trend_applies(
    original_side: &str,
    final_side: &str,
    model_trend: f64,
    prior_trend_pct: f64,
    trend_buffer_pct: f64,
) -> bool {
    if original_side != final_side
        || !model_trend.is_finite()
        || !prior_trend_pct.is_finite()
        || !trend_buffer_pct.is_finite()
    {
        return false;
    }
    match final_side {
        "short" => model_trend >= 0.10 && prior_trend_pct >= trend_buffer_pct,
        "long" => model_trend <= -0.10 && prior_trend_pct <= -trend_buffer_pct,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> ScoreBandCfg {
        ScoreBandCfg::from_strategy(&json!({}))
    }

    #[test]
    fn strong_negative_short_reverses_to_long() {
        assert_eq!(target_side(-0.31, "short", &cfg()), Some("long"));
        assert_eq!(target_side(-0.60, "short", &cfg()), Some("long"));
    }

    #[test]
    fn weak_negative_short_stays_short() {
        for score in [-0.30, -0.25, -0.20, -0.01] {
            assert_eq!(
                target_side(score, "short", &cfg()),
                Some("short"),
                "{score}"
            );
        }
    }

    #[test]
    fn mid_long_reverses_to_short_and_strong_long_stays_long() {
        assert_eq!(target_side(0.30, "long", &cfg()), Some("long"));
        assert_eq!(target_side(0.44, "long", &cfg()), Some("long"));
        assert_eq!(target_side(0.45, "long", &cfg()), Some("short"));
        assert_eq!(target_side(0.55, "long", &cfg()), Some("short"));
        assert_eq!(target_side(0.56, "long", &cfg()), Some("long"));
        assert_eq!(target_side(0.80, "long", &cfg()), Some("long"));
    }

    #[test]
    fn mismatched_sign_or_zero_is_left_untouched() {
        assert_eq!(target_side(0.63, "short", &cfg()), None);
        assert_eq!(target_side(-0.63, "long", &cfg()), None);
        assert_eq!(target_side(0.0, "long", &cfg()), None);
        assert_eq!(target_side(0.0, "short", &cfg()), None);
    }

    #[test]
    fn disabled_rule_returns_none() {
        let mut cfg = cfg();
        cfg.enabled = false;
        assert_eq!(target_side(-0.60, "short", &cfg), None);
        assert_eq!(target_side(0.50, "long", &cfg), None);
        assert!(!in_dead_zone(0.0, &cfg));
    }

    #[test]
    fn dead_zone_covers_near_zero_scores() {
        for score in [-0.20, -0.10, 0.0, 0.10, 0.20] {
            assert!(in_dead_zone(score, &cfg()), "{score}");
        }
        assert!(!in_dead_zone(-0.21, &cfg()));
        assert!(!in_dead_zone(0.21, &cfg()));
    }

    #[test]
    fn custom_dead_zone_is_sanitized() {
        let cfg = ScoreBandCfg::from_strategy(&json!({
            "score_band_reverse": {
                "dead_zone_low": 0.30,
                "dead_zone_high": 0.10
            }
        }));
        assert_eq!(cfg.dead_zone_low, 0.10);
        assert_eq!(cfg.dead_zone_high, 0.30);
        assert!(in_dead_zone(0.20, &cfg));
        assert!(!in_dead_zone(0.05, &cfg));
    }

    #[test]
    fn counter_trend_is_symmetric_for_original_directions() {
        // 空单逆势：模型强多头 + 24h 上涨。
        assert!(counter_trend_applies("short", "short", 0.99, 23.8, 0.8));
        // 多单逆势：模型强空头 + 24h 下跌。
        assert!(counter_trend_applies("long", "long", -0.99, -23.8, 0.8));
        // 分数规则反手后的方向不再被逆势闸门二次否决。
        assert!(!counter_trend_applies("long", "short", 0.99, 23.8, 0.8));
        assert!(!counter_trend_applies("short", "long", -0.99, -23.8, 0.8));
        // 趋势强度或 24h 幅度不够时不触发。
        assert!(!counter_trend_applies("short", "short", 0.05, 23.8, 0.8));
        assert!(!counter_trend_applies("long", "long", -0.05, -23.8, 0.8));
        assert!(!counter_trend_applies("short", "short", 0.99, 0.2, 0.8));
        assert!(!counter_trend_applies("long", "long", -0.99, -0.2, 0.8));
    }

    #[test]
    fn custom_thresholds_are_sanitized() {
        let cfg = ScoreBandCfg::from_strategy(&json!({
            "score_band_reverse": {
                "strong_short_below": 0.5,
                "long_reverse_low": 0.8,
                "long_reverse_high": 0.6
            }
        }));
        assert_eq!(cfg.strong_short_below, -0.01);
        assert_eq!(cfg.long_reverse_low, 0.6);
        assert_eq!(cfg.long_reverse_high, 0.8);
    }
}
