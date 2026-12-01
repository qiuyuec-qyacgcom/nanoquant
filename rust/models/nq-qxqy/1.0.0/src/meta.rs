//! 元组合器：按 regime 动态加权、冲突处理、成本感知与置信度校准。

use std::collections::BTreeMap;

use nanoquant_model_sdk::{Action, Signal};

use crate::experts::Vote;

/// 专家顺序与权重矩阵列一一对应。
pub const EXPERT_ORDER: [&str; 6] = [
    "trend",
    "mean_reversion",
    "cross_section",
    "breakout",
    "carry_funding",
    "flow",
];

/// 权重矩阵行：趋势市、震荡市、其他（混沌/未知）。
pub const REGIME_ROWS: [&str; 3] = ["trend", "range", "default"];

/// 默认阈值与参数；manifest 未提供时使用，保证与历史行为一致。
pub const ENTRY_THRESHOLD: f64 = 0.45;
pub const MIN_CONFIDENCE: f64 = 0.40;
pub const MIN_COVERAGE: f64 = 0.25;
pub const HORIZON_BARS: i64 = 8;
pub const MAX_HOLD_MINUTES: i64 = 480;

/// 可进化参数：阈值、止损倍数、持仓周期与 3 组专家权重。
#[derive(Debug, Clone, PartialEq)]
pub struct MetaParams {
    pub entry_threshold: f64,
    pub min_confidence: f64,
    pub min_coverage: f64,
    pub stop_atr_multiple: f64,
    pub horizon_bars: i64,
    pub max_hold_minutes: i64,
    /// 行顺序见 `REGIME_ROWS`，列顺序见 `EXPERT_ORDER`。
    pub weights: [[f64; 6]; 3],
}

impl Default for MetaParams {
    fn default() -> Self {
        Self {
            entry_threshold: ENTRY_THRESHOLD,
            min_confidence: MIN_CONFIDENCE,
            min_coverage: MIN_COVERAGE,
            stop_atr_multiple: 1.2,
            horizon_bars: HORIZON_BARS,
            max_hold_minutes: MAX_HOLD_MINUTES,
            weights: [
                [0.35, 0.05, 0.12, 0.18, 0.12, 0.18],
                [0.08, 0.35, 0.12, 0.08, 0.17, 0.20],
                [0.15, 0.15, 0.15, 0.15, 0.15, 0.25],
            ],
        }
    }
}

impl MetaParams {
    /// 从 manifest parameters 构造；缺失键用默认，越界值按安全范围收敛。
    pub fn from_map(map: &BTreeMap<String, f64>) -> Self {
        let mut params = Self::default();
        if let Some(value) = map.get("entry_threshold") {
            params.entry_threshold = value.clamp(0.20, 0.80);
        }
        if let Some(value) = map.get("min_confidence") {
            params.min_confidence = value.clamp(0.20, 0.80);
        }
        if let Some(value) = map.get("min_coverage") {
            params.min_coverage = value.clamp(0.05, 0.80);
        }
        if let Some(value) = map.get("stop_atr_multiple") {
            params.stop_atr_multiple = value.clamp(0.5, 3.0);
        }
        if let Some(value) = map.get("base_horizon_bars") {
            params.horizon_bars = (*value).round().clamp(1.0, 48.0) as i64;
        }
        if let Some(value) = map.get("max_hold_minutes") {
            params.max_hold_minutes = (*value).round().clamp(60.0, 2880.0) as i64;
        }
        for (row, regime) in REGIME_ROWS.iter().enumerate() {
            for (col, expert) in EXPERT_ORDER.iter().enumerate() {
                if let Some(value) = map.get(&format!("weight.{regime}.{expert}")) {
                    params.weights[row][col] = value.clamp(0.0, 1.0);
                }
            }
            let sum: f64 = params.weights[row].iter().sum();
            if sum > 0.0 {
                for weight in params.weights[row].iter_mut() {
                    *weight /= sum;
                }
            } else {
                params.weights[row] = Self::default().weights[row];
            }
        }
        params
    }

    /// 导出为 manifest parameters；用于生成新版本时记录候选参数。
    pub fn to_map(&self) -> BTreeMap<String, f64> {
        let mut map = BTreeMap::new();
        map.insert("entry_threshold".into(), self.entry_threshold);
        map.insert("min_confidence".into(), self.min_confidence);
        map.insert("min_coverage".into(), self.min_coverage);
        map.insert("stop_atr_multiple".into(), self.stop_atr_multiple);
        map.insert("base_horizon_bars".into(), self.horizon_bars as f64);
        map.insert("max_hold_minutes".into(), self.max_hold_minutes as f64);
        for (row, regime) in REGIME_ROWS.iter().enumerate() {
            for (col, expert) in EXPERT_ORDER.iter().enumerate() {
                map.insert(
                    format!("weight.{regime}.{expert}"),
                    self.weights[row][col],
                );
            }
        }
        map
    }

    fn weights_for(&self, regime: &str) -> [(&'static str, f64); 6] {
        let row = match regime {
            "trend_up" | "trend_down" => 0,
            "range" => 1,
            _ => 2,
        };
        [
            ("trend", self.weights[row][0]),
            ("mean_reversion", self.weights[row][1]),
            ("cross_section", self.weights[row][2]),
            ("breakout", self.weights[row][3]),
            ("carry_funding", self.weights[row][4]),
            ("flow", self.weights[row][5]),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub action: Action,
    pub confidence: f64,
    pub edge_bps: f64,
    pub stop_pct: f64,
    pub invalidation: f64,
    pub votes: Vec<(String, f64)>,
}

/// 用默认参数组合；保留旧入口，测试与旧调用方行为不变。
pub fn combine(
    regime: &str,
    votes: &[(&'static str, Option<Vote>)],
    atr_pct: f64,
    close: f64,
) -> Option<Decision> {
    combine_with(&MetaParams::default(), regime, votes, atr_pct, close)
}

pub fn combine_with(
    params: &MetaParams,
    regime: &str,
    votes: &[(&'static str, Option<Vote>)],
    atr_pct: f64,
    close: f64,
) -> Option<Decision> {
    if close <= 0.0 || !atr_pct.is_finite() || atr_pct < 0.0 {
        return None;
    }
    let weights = params.weights_for(regime);
    let total_weight: f64 = weights.iter().map(|(_, weight)| weight).sum();
    if total_weight <= 0.0 {
        return None;
    }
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
    if used <= 0.0 {
        return None;
    }
    let coverage = used / total_weight;
    if coverage < params.min_coverage {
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
    if composite.abs() < params.entry_threshold || confidence < params.min_confidence {
        return None;
    }
    let action = if composite > 0.0 {
        Action::Long
    } else {
        Action::Short
    };
    let stop_pct = (atr_pct * params.stop_atr_multiple).clamp(0.5, 6.0);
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
    signal_with(&MetaParams::default(), symbol, decision)
}

pub fn signal_with(params: &MetaParams, symbol: &str, decision: &Decision) -> Signal {
    Signal {
        symbol: symbol.to_string(),
        action: decision.action,
        confidence: decision.confidence,
        expected_edge_bps: decision.edge_bps,
        horizon_bars: params.horizon_bars,
        stop_distance_pct: decision.stop_pct,
        invalidation_price: decision.invalidation,
        max_hold_minutes: params.max_hold_minutes,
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

    #[test]
    fn manifest_parameters_override_thresholds_and_weights() {
        let votes = [
            ("trend", Some(Vote::new(0.8, 0.9))),
            ("breakout", Some(Vote::new(0.7, 0.8))),
        ];
        let mut map = BTreeMap::new();
        map.insert("entry_threshold".into(), 0.95);
        let strict = MetaParams::from_map(&map);
        assert!(combine_with(&strict, "trend_up", &votes, 0.5, 100.0).is_none());

        let mut map = BTreeMap::new();
        map.insert("weight.trend.trend".into(), 0.0);
        map.insert("weight.trend.breakout".into(), 0.0);
        map.insert("weight.trend.cross_section".into(), 0.0);
        map.insert("weight.trend.carry_funding".into(), 0.0);
        map.insert("weight.trend.flow".into(), 0.0);
        map.insert("weight.trend.mean_reversion".into(), 1.0);
        let rerouted = MetaParams::from_map(&map);
        assert!(
            combine_with(&rerouted, "trend_up", &votes, 0.5, 100.0).is_none(),
            "权重被清空的专家不应再驱动信号"
        );
    }

    #[test]
    fn parameter_round_trip_preserves_values() {
        let mut params = MetaParams::default();
        params.entry_threshold = 0.52;
        params.stop_atr_multiple = 1.4;
        params.weights[1][4] = 0.30;
        let decoded = MetaParams::from_map(&params.to_map());
        assert!((decoded.entry_threshold - 0.52).abs() < 1e-9);
        assert!((decoded.stop_atr_multiple - 1.4).abs() < 1e-9);
        // from_map 会按行归一化，震荡市 carry 权重按比例保留。
        let row_sum: f64 = decoded.weights[1].iter().sum();
        assert!((row_sum - 1.0).abs() < 1e-9);
        assert!(decoded.weights[1][4] > 0.0);
    }
}