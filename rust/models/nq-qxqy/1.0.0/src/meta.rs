//! 元组合器：按 regime 动态加权、冲突处理、成本感知与置信度校准。

use nanoquant_model_sdk::{Action, Signal};

use crate::experts::Vote;

/// 方向阈值：低于该值不入场。
pub const ENTRY_THRESHOLD: f64 = 0.45;
/// 最低置信度。
pub const MIN_CONFIDENCE: f64 = 0.40;
/// 最低专家覆盖率：可用专家权重占比不足时不交易。
pub const MIN_COVERAGE: f64 = 0.25;
pub const HORIZON_BARS: i64 = 8;
pub const MAX_HOLD_MINUTES: i64 = 480;

#[derive(Debug, Clone)]
pub struct Decision {
    pub action: Action,
    pub confidence: f64,
    pub edge_bps: f64,
    pub stop_pct: f64,
    pub invalidation: f64,
    pub votes: Vec<(String, f64)>,
}

fn weights(regime: &str) -> [(&'static str, f64); 6] {
    match regime {
        "trend_up" | "trend_down" => [
            ("trend", 0.35),
            ("mean_reversion", 0.05),
            ("cross_section", 0.12),
            ("breakout", 0.18),
            ("carry_funding", 0.12),
            ("flow", 0.18),
        ],
        "range" => [
            ("trend", 0.08),
            ("mean_reversion", 0.35),
            ("cross_section", 0.12),
            ("breakout", 0.08),
            ("carry_funding", 0.17),
            ("flow", 0.20),
        ],
        _ => [
            ("trend", 0.15),
            ("mean_reversion", 0.15),
            ("cross_section", 0.15),
            ("breakout", 0.15),
            ("carry_funding", 0.15),
            ("flow", 0.25),
        ],
    }
}

pub fn combine(
    regime: &str,
    votes: &[(&'static str, Option<Vote>)],
    atr_pct: f64,
    close: f64,
) -> Option<Decision> {
    if close <= 0.0 || !atr_pct.is_finite() || atr_pct < 0.0 {
        return None;
    }
    let weights = weights(regime);
    let total_weight: f64 = weights.iter().map(|(_, weight)| weight).sum();
    let mut composite = 0.0;
    let mut used = 0.0;
    let mut confidence_sum = 0.0;
    let mut positive = 0.0;
    let mut negative = 0.0;
    let mut output = Vec::new();
    for (name, weight) in weights {
        let Some(vote) = votes
            .iter()
            .find(|(expert, _)| *expert == name)
            .and_then(|(_, vote)| *vote)
        else {
            continue;
        };
        let effective = weight * vote.confidence;
        if effective <= 0.0 {
            continue;
        }
        composite += vote.score * effective;
        used += effective;
        confidence_sum += effective;
        if vote.score > 0.0 {
            positive += effective;
        } else {
            negative += effective;
        }
        output.push((name.to_string(), (vote.score * 100.0).round() / 100.0));
    }
    if used <= 0.0 || total_weight <= 0.0 {
        return None;
    }
    let coverage = used / total_weight;
    if coverage < MIN_COVERAGE {
        return None;
    }
    let composite = composite / used;
    let conflict = if positive + negative > 0.0 {
        2.0 * positive.min(negative) / (positive + negative)
    } else {
        0.0
    };
    let average_confidence = confidence_sum / used;
    let confidence = (coverage * average_confidence * (1.0 - conflict)).clamp(0.0, 1.0);
    if composite.abs() < ENTRY_THRESHOLD || confidence < MIN_CONFIDENCE {
        return None;
    }
    let action = if composite > 0.0 {
        Action::Long
    } else {
        Action::Short
    };
    let stop_pct = (atr_pct * 1.2).clamp(0.5, 6.0);
    let invalidation = match action {
        Action::Long => close * (1.0 - stop_pct / 100.0),
        Action::Short => close * (1.0 + stop_pct / 100.0),
        Action::Flat => close,
    };
    // 预期边际按 1 个 ATR 的保守比例折算成 bp；真实成本比较由主进程完成。
    let edge_bps = (composite.abs() * atr_pct * 100.0 * 0.6).max(1.0);
    Some(Decision {
        action,
        confidence,
        edge_bps,
        stop_pct,
        invalidation,
        votes: output,
    })
}

/// 组装最终信号；测试与主流程共用，避免字段遗漏。
pub fn signal(symbol: &str, decision: &Decision) -> Signal {
    Signal {
        symbol: symbol.to_string(),
        action: decision.action,
        confidence: decision.confidence,
        expected_edge_bps: decision.edge_bps,
        horizon_bars: HORIZON_BARS,
        stop_distance_pct: decision.stop_pct,
        invalidation_price: decision.invalidation,
        max_hold_minutes: MAX_HOLD_MINUTES,
        expert_votes: decision.votes.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_experts_produce_flat() {
        let votes = [
            ("trend", Some(Vote::new(0.8, 1.0))),
            ("mean_reversion", Some(Vote::new(-0.8, 1.0))),
        ];
        assert!(combine("range", &votes, 0.5, 100.0).is_none());
    }

    #[test]
    fn aligned_trend_experts_produce_long_signal() {
        let votes = [
            ("trend", Some(Vote::new(0.8, 0.9))),
            ("breakout", Some(Vote::new(0.7, 0.8))),
        ];
        let decision = combine("trend_up", &votes, 0.5, 100.0).unwrap();
        assert_eq!(decision.action, Action::Long);
        assert!(decision.confidence >= MIN_CONFIDENCE);
        assert!(decision.invalidation < 100.0);
        let signal = signal("BTCUSDT", &decision);
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn misaligned_short_has_invalidation_above_price() {
        let votes = [
            ("trend", Some(Vote::new(-0.8, 0.9))),
            ("breakout", Some(Vote::new(-0.7, 0.8))),
        ];
        let decision = combine("trend_down", &votes, 1.0, 100.0).unwrap();
        assert_eq!(decision.action, Action::Short);
        assert!(decision.invalidation > 100.0);
    }

    #[test]
    fn zero_coverage_is_rejected() {
        assert!(combine("range", &[], 0.5, 100.0).is_none());
    }
}