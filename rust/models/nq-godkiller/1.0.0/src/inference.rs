//! Deterministic signal-model inference over every strategy analysis.
//!
//! The model's own scoring layer reads all analyses for one symbol: voted,
//! no-signal, regime-blocked, filter-failed, direction-blocked and news-vetoed.
//! Non-votes count against coverage and confidence, so the decision reflects
//! the whole strategy set instead of only the strategies that fired.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{Direction, StrategyAnalysis};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferenceResult {
    pub direction: Direction,
    pub confidence: f64,
    pub long_share: f64,
    pub short_share: f64,
    pub coverage: f64,
    pub voted_strategies: usize,
    pub total_strategies: usize,
    #[serde(default)]
    pub status_counts: BTreeMap<String, usize>,
    /// 共识线性缩放值（confidence×50）：只是把共识占比放大到便于阅读的刻度，
    /// **不是期望边际**（不含手续费/滑点/波动），仅作诊断输出。
    pub consensus_confidence_x50: f64,
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub summary: String,
}

/// Non-vote statuses carry different evidence quality.
pub fn status_weight(status: &str) -> f64 {
    match status {
        "voted" => 1.0,
        "no_signal" => 1.0,
        "news_veto" => 1.2,
        "direction_blocked" => 1.1,
        "filter_failed" => 1.1,
        "regime_blocked" => 1.25,
        _ => 1.0,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn infer(
    analyses: &[StrategyAnalysis],
    min_confidence: f64,
    min_analysis_coverage: f64,
    confidence_scale: f64,
    news_veto_penalty: f64,
    family_scales: &BTreeMap<String, f64>,
) -> InferenceResult {
    let mut total_weight = 0.0;
    let mut voted_weight = 0.0;
    let mut long_score = 0.0;
    let mut short_score = 0.0;
    let mut voted_strategies = 0usize;
    let mut status_counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in analyses {
        *status_counts.entry(item.status.clone()).or_default() += 1;
        let family_scale = family_scales
            .get(&item.family)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.5, 1.5);
        let weight = item.weight.max(0.0) * family_scale;
        total_weight += weight * status_weight(&item.status);
        if item.status == "news_veto" {
            let penalty = item.score.clamp(0.0, 1.0) * weight * news_veto_penalty.max(0.0);
            match item.direction {
                Direction::Long => long_score -= penalty,
                Direction::Short => short_score -= penalty,
                Direction::Flat => {}
            }
            continue;
        }
        if item.status != "voted" {
            continue;
        }
        voted_strategies += 1;
        voted_weight += weight;
        let weighted = item.score.clamp(0.0, 1.0) * weight;
        match item.direction {
            Direction::Long => long_score += weighted,
            Direction::Short => short_score += weighted,
            Direction::Flat => {}
        }
    }
    let net = long_score - short_score;
    let confidence = if total_weight > 0.0 {
        ((net.abs() / total_weight) * confidence_scale.clamp(0.5, 1.5)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let coverage = if total_weight > 0.0 {
        (voted_weight / total_weight).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut direction = if net > 0.0 {
        Direction::Long
    } else if net < 0.0 {
        Direction::Short
    } else {
        Direction::Flat
    };
    let mut blocked_reason = None;
    if coverage < min_analysis_coverage {
        direction = Direction::Flat;
        blocked_reason = Some(format!(
            "coverage {:.3} < {:.3}",
            coverage, min_analysis_coverage
        ));
    }
    if direction.is_directional() && confidence < min_confidence {
        direction = Direction::Flat;
        blocked_reason = Some(format!(
            "confidence {:.3} < {:.3}",
            confidence, min_confidence
        ));
    }
    // 共识线性缩放值：只用于诊断展示，不是期望边际，也不参与任何门槛判定。
    let consensus_confidence_x50 = confidence * 50.0;
    let long_share = if total_weight > 0.0 {
        long_score / total_weight
    } else {
        0.0
    };
    let short_share = if total_weight > 0.0 {
        short_score / total_weight
    } else {
        0.0
    };
    let summary = format!(
        "{} conf={:.3} cov={:.3} voted={}/{} consensus_x50={:.1}{}",
        direction.as_str(),
        confidence,
        coverage,
        voted_strategies,
        analyses.len(),
        consensus_confidence_x50,
        blocked_reason
            .as_ref()
            .map(|reason| format!(" blocked={reason}"))
            .unwrap_or_default()
    );
    InferenceResult {
        direction,
        confidence,
        long_share,
        short_share,
        coverage,
        voted_strategies,
        total_strategies: analyses.len(),
        status_counts,
        consensus_confidence_x50,
        blocked_reason,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(status: &str, direction: Direction, score: f64, weight: f64) -> StrategyAnalysis {
        StrategyAnalysis {
            strategy_id: "s".into(),
            code: "S".into(),
            family: "trend".into(),
            status: status.into(),
            direction,
            score,
            weight,
            reason: String::new(),
        }
    }

    fn empty_scales() -> BTreeMap<String, f64> {
        BTreeMap::new()
    }

    #[test]
    fn non_votes_lower_confidence_and_coverage() {
        let all_voted = vec![
            item("voted", Direction::Long, 0.9, 1.0),
            item("voted", Direction::Long, 0.9, 1.0),
        ];
        let one_voted = vec![
            item("voted", Direction::Long, 0.9, 1.0),
            item("no_signal", Direction::Flat, 0.0, 1.0),
        ];
        let scales = empty_scales();
        let a = infer(&all_voted, 0.18, 0.0, 1.0, 0.5, &scales);
        let b = infer(&one_voted, 0.18, 0.0, 1.0, 0.5, &scales);
        assert!(a.confidence > b.confidence);
        assert!(a.coverage > b.coverage);
        assert_eq!(b.voted_strategies, 1);
        assert_eq!(b.total_strategies, 2);
    }

    #[test]
    fn low_coverage_blocks_direction() {
        let items = vec![
            item("voted", Direction::Long, 0.9, 1.0),
            item("no_signal", Direction::Flat, 0.0, 19.0),
        ];
        let scales = empty_scales();
        let result = infer(&items, 0.1, 0.1, 1.0, 0.5, &scales);
        assert_eq!(result.direction, Direction::Flat);
        assert!(result.blocked_reason.unwrap().contains("coverage"));
        assert!(result.summary.contains("blocked=coverage"));
    }

    #[test]
    fn news_veto_reduces_its_direction_score() {
        let clean = vec![item("voted", Direction::Long, 0.8, 1.0)];
        let vetoed = vec![
            item("voted", Direction::Long, 0.8, 1.0),
            item("news_veto", Direction::Long, 0.8, 1.0),
        ];
        let scales = empty_scales();
        let a = infer(&clean, 0.0, 0.0, 1.0, 0.5, &scales);
        let b = infer(&vetoed, 0.0, 0.0, 1.0, 0.5, &scales);
        assert!(b.long_share < a.long_share);
    }

    #[test]
    fn confidence_scale_is_applied() {
        let items = vec![item("voted", Direction::Long, 0.6, 1.0)];
        let scales = empty_scales();
        let base = infer(&items, 0.1, 0.0, 1.0, 0.5, &scales);
        let scaled = infer(&items, 0.1, 0.0, 1.25, 0.5, &scales);
        assert!(scaled.confidence > base.confidence);
        assert!(scaled.confidence <= 1.0);
    }

    #[test]
    fn family_scale_changes_weight() {
        let mut short = item("voted", Direction::Short, 0.6, 1.0);
        short.family = "momentum".into();
        let items = vec![item("voted", Direction::Long, 0.6, 1.0), short];
        let mut scales = BTreeMap::new();
        scales.insert("trend".to_string(), 1.25);
        let base = infer(&items, 0.0, 0.0, 1.0, 0.5, &empty_scales());
        let scaled = infer(&items, 0.0, 0.0, 1.0, 0.5, &scales);
        assert_eq!(base.direction, Direction::Flat);
        assert_eq!(scaled.direction, Direction::Long);
    }

    #[test]
    fn status_weights_penalize_blocked_strategies() {
        assert!(status_weight("regime_blocked") > status_weight("no_signal"));
        assert!(status_weight("filter_failed") > status_weight("no_signal"));
    }

    #[test]
    fn consensus_scaling_is_diagnostic_only() {
        // 共识线性缩放值只是 confidence×50 的读数刻度：不参与门槛，也不能反过来把
        // 已过 confidence/覆盖率闸门的方向打回 flat（旧的 min_edge_pct 门槛已删除）。
        let items = vec![
            item("voted", Direction::Long, 0.9, 1.0),
            item("voted", Direction::Long, 0.9, 1.0),
        ];
        let scales = empty_scales();
        let result = infer(&items, 0.12, 0.0, 1.0, 0.5, &scales);
        assert_eq!(result.direction, Direction::Long);
        assert!((result.consensus_confidence_x50 - result.confidence * 50.0).abs() < 1e-9);
        assert!(result.summary.contains("consensus_x50="));
        assert!(!result.summary.contains("edge="));
    }
}
