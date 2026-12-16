//! 元组合器：按 regime 动态加权、冲突处理与成本感知。

use std::collections::BTreeMap;

use nanoquant_model_sdk::{Action, Signal};

use crate::model::FactorScore;

/// factor顺序与权重矩阵列一一对应。
///
/// `reversal` 与 `volume_vol` 是新增因子，默认权重为 0，因此旧 manifest
/// 与线上行为保持不变；只有训练器显式给权重后才会参与组合。
pub const FACTOR_ORDER: [&str; 8] = [
    "trend",
    "mean_reversion",
    "cross_section",
    "breakout",
    "carry_funding",
    "flow",
    "reversal",
    "volume_vol",
];

/// 权重矩阵行：趋势市、震荡市、其他（混沌/未知）。
pub const REGIME_ROWS: [&str; 3] = ["trend", "range", "default"];

/// 默认阈值与参数；manifest 未提供时使用，保证与历史行为一致。
pub const ENTRY_THRESHOLD: f64 = 0.45;

pub const MIN_COVERAGE: f64 = 0.25;
/// 以 1h 为基准的默认持有周期数；其他周期由 `timeframe` 模块按时间等价换算。
pub const HORIZON_BARS: i64 = 8;
pub const MAX_HOLD_MINUTES: i64 = 480;

/// 因子内部参数的默认值；训练器与 manifest 共用同一份口径。
pub const REVERSAL_SCALE: f64 = 3.0;
pub const REVERSAL_MIN_SCORE: f64 = 0.02;
pub const REVERSAL_WEIGHT: f64 = 0.6;
pub const VOLUME_VOL_ATR_RATIO_SCALE: f64 = 3.0;
pub const VOLUME_VOL_VOLUME_SCALE: f64 = 0.5;
pub const VOLUME_VOL_MIN_SCORE: f64 = 0.02;
pub const VOLUME_VOL_WEIGHT: f64 = 0.6;

/// 一个可训练参数的键、默认值与安全范围。
#[derive(Debug, Clone, Copy)]
pub struct ParamSpec {
    pub key: &'static str,
    pub default: f64,
    pub min: f64,
    pub max: f64,
}

macro_rules! spec {
    ($key:expr, $default:expr, $min:expr, $max:expr) => {
        ParamSpec {
            key: $key,
            default: $default,
            min: $min,
            max: $max,
        }
    };
}

/// 全部可训练参数：元组合器 + regime 闸门 + 8 个因子内部系数。
pub const TRAINABLE_PARAMS: &[ParamSpec] = &[
    // 元组合器
    spec!("entry_threshold", ENTRY_THRESHOLD, 0.20, 0.80),
    spec!("min_coverage", MIN_COVERAGE, 0.05, 0.80),
    spec!("stop_atr_multiple", 1.2, 0.5, 3.0),
    spec!("base_horizon_bars", HORIZON_BARS as f64, 1.0, 48.0),
    spec!("max_hold_minutes", MAX_HOLD_MINUTES as f64, 60.0, 2880.0),
    // trend 行
    spec!("weight.trend.trend", 0.35, 0.0, 1.0),
    spec!("weight.trend.mean_reversion", 0.05, 0.0, 1.0),
    spec!("weight.trend.cross_section", 0.12, 0.0, 1.0),
    spec!("weight.trend.breakout", 0.18, 0.0, 1.0),
    spec!("weight.trend.carry_funding", 0.12, 0.0, 1.0),
    spec!("weight.trend.flow", 0.18, 0.0, 1.0),
    spec!("weight.trend.reversal", 0.0, 0.0, 1.0),
    spec!("weight.trend.volume_vol", 0.0, 0.0, 1.0),
    // range 行
    spec!("weight.range.trend", 0.08, 0.0, 1.0),
    spec!("weight.range.mean_reversion", 0.35, 0.0, 1.0),
    spec!("weight.range.cross_section", 0.12, 0.0, 1.0),
    spec!("weight.range.breakout", 0.08, 0.0, 1.0),
    spec!("weight.range.carry_funding", 0.17, 0.0, 1.0),
    spec!("weight.range.flow", 0.20, 0.0, 1.0),
    spec!("weight.range.reversal", 0.0, 0.0, 1.0),
    spec!("weight.range.volume_vol", 0.0, 0.0, 1.0),
    // default 行
    spec!("weight.default.trend", 0.15, 0.0, 1.0),
    spec!("weight.default.mean_reversion", 0.15, 0.0, 1.0),
    spec!("weight.default.cross_section", 0.15, 0.0, 1.0),
    spec!("weight.default.breakout", 0.15, 0.0, 1.0),
    spec!("weight.default.carry_funding", 0.15, 0.0, 1.0),
    spec!("weight.default.flow", 0.25, 0.0, 1.0),
    spec!("weight.default.reversal", 0.0, 0.0, 1.0),
    spec!("weight.default.volume_vol", 0.0, 0.0, 1.0),
    // reversal 因子内部系数
    spec!("reversal.scale", REVERSAL_SCALE, 0.1, 10.0),
    spec!("reversal.min_score", REVERSAL_MIN_SCORE, 0.0, 1.0),
    spec!("reversal.weight", REVERSAL_WEIGHT, 0.0, 1.0),
    // volume_vol 因子内部系数
    spec!(
        "volume_vol.atr_ratio_scale",
        VOLUME_VOL_ATR_RATIO_SCALE,
        0.1,
        10.0
    ),
    spec!("volume_vol.volume_scale", VOLUME_VOL_VOLUME_SCALE, 0.0, 5.0),
    spec!("volume_vol.min_score", VOLUME_VOL_MIN_SCORE, 0.0, 1.0),
    spec!("volume_vol.weight", VOLUME_VOL_WEIGHT, 0.0, 1.0),
];

/// 是否为新增因子的内部参数键。
pub fn is_factor_key(key: &str) -> bool {
    key.starts_with("reversal.") || key.starts_with("volume_vol.")
}

fn default_factor_param(key: &str) -> f64 {
    static DEFAULTS: std::sync::OnceLock<std::collections::HashMap<&'static str, f64>> =
        std::sync::OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            TRAINABLE_PARAMS
                .iter()
                .map(|spec| (spec.key, spec.default))
                .collect()
        })
        .get(key)
        .copied()
        .unwrap_or(0.0)
}

/// 可进化参数：阈值、止损倍数、持仓周期与 3 组factor权重。
#[derive(Debug, Clone, PartialEq)]
pub struct MetaParams {
    pub entry_threshold: f64,

    pub min_coverage: f64,
    pub stop_atr_multiple: f64,
    pub horizon_bars: i64,
    pub max_hold_minutes: i64,
    /// 行顺序见 `REGIME_ROWS`，列顺序见 `FACTOR_ORDER`。
    pub weights: [[f64; 8]; 3],
    /// 因子内部系数；缺失时用 `TRAINABLE_PARAMS` 的默认值。
    pub factors: BTreeMap<String, f64>,
}

impl Default for MetaParams {
    fn default() -> Self {
        Self {
            entry_threshold: ENTRY_THRESHOLD,

            min_coverage: MIN_COVERAGE,
            stop_atr_multiple: 1.2,
            horizon_bars: HORIZON_BARS,
            max_hold_minutes: MAX_HOLD_MINUTES,
            weights: [
                [0.35, 0.05, 0.12, 0.18, 0.12, 0.18, 0.0, 0.0],
                [0.08, 0.35, 0.12, 0.08, 0.17, 0.20, 0.0, 0.0],
                [0.15, 0.15, 0.15, 0.15, 0.15, 0.25, 0.0, 0.0],
            ],
            factors: BTreeMap::new(),
        }
    }
}

impl MetaParams {
    /// 读取因子内部参数；未显式设置时使用默认值。
    pub fn factor(&self, key: &str) -> f64 {
        self.factors
            .get(key)
            .copied()
            .unwrap_or_else(|| default_factor_param(key))
    }

    /// 从 manifest parameters 构造；缺失键用默认，越界值按安全范围收敛。
    pub fn from_map(map: &BTreeMap<String, f64>) -> Self {
        let mut params = Self::default();
        if let Some(value) = map.get("entry_threshold") {
            params.entry_threshold = value.clamp(0.20, 0.80);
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
            for (col, factor) in FACTOR_ORDER.iter().enumerate() {
                if let Some(value) = map.get(&format!("weight.{regime}.{factor}")) {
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
        for spec in TRAINABLE_PARAMS {
            if !is_factor_key(spec.key) {
                continue;
            }
            if let Some(value) = map.get(spec.key) {
                params
                    .factors
                    .insert(spec.key.to_string(), value.clamp(spec.min, spec.max));
            }
        }
        params
    }

    /// 导出为 manifest parameters；用于生成新版本时记录候选参数。
    pub fn to_map(&self) -> BTreeMap<String, f64> {
        let mut map = BTreeMap::new();
        map.insert("entry_threshold".into(), self.entry_threshold);

        map.insert("min_coverage".into(), self.min_coverage);
        map.insert("stop_atr_multiple".into(), self.stop_atr_multiple);
        map.insert("base_horizon_bars".into(), self.horizon_bars as f64);
        map.insert("max_hold_minutes".into(), self.max_hold_minutes as f64);
        for (row, regime) in REGIME_ROWS.iter().enumerate() {
            for (col, factor) in FACTOR_ORDER.iter().enumerate() {
                map.insert(format!("weight.{regime}.{factor}"), self.weights[row][col]);
            }
        }
        for spec in TRAINABLE_PARAMS {
            if !is_factor_key(spec.key) {
                continue;
            }
            map.insert(spec.key.to_string(), self.factor(spec.key));
        }
        map
    }

    fn weights_for(&self, regime: &str) -> [(&'static str, f64); 8] {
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
            ("reversal", self.weights[row][6]),
            ("volume_vol", self.weights[row][7]),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub action: Action,
    pub score: f64,
    pub edge_bps: f64,
    pub stop_pct: f64,
    pub invalidation: f64,
    pub factors: Vec<(String, f64)>,
}

/// 用默认参数组合；保留旧入口，测试与旧调用方行为不变。
pub fn combine(
    regime: &str,
    factors: &[FactorScore],
    atr_pct: f64,
    close: f64,
) -> Option<Decision> {
    combine_with(&MetaParams::default(), regime, factors, atr_pct, close)
}

pub fn combine_with(
    params: &MetaParams,
    regime: &str,
    factors: &[FactorScore],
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
    let mut positive = 0.0;
    let mut negative = 0.0;
    let mut selected: [Option<(&'static str, f64)>; 8] = [None; 8];
    let mut selected_len = 0usize;
    for (name, weight) in weights {
        let Some(factor) = factors.iter().find(|factor| factor.name == name) else {
            continue;
        };
        let effective = weight * factor.weight;
        if effective <= 0.0 {
            continue;
        }
        composite += factor.score * effective;
        used += effective;
        if factor.score > 0.0 {
            positive += effective;
        } else {
            negative += effective;
        }
        selected[selected_len] = Some((name, (factor.score * 100.0).round() / 100.0));
        selected_len += 1;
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
    let score = (coverage * (1.0 - conflict)).clamp(0.0, 1.0);
    if composite.abs() < params.entry_threshold {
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
        score,
        edge_bps,
        stop_pct,
        invalidation,
        factors: selected[..selected_len]
            .iter()
            .filter_map(|item| *item)
            .map(|(name, score)| (name.to_string(), score))
            .collect(),
    })
}

/// 方向强度分档：0 中性、1 弱、2 中、3 强（按 `|p_up − p_down|`）。
pub fn direction_strength(p_up: f64, p_down: f64) -> u8 {
    let edge = (p_up - p_down).abs();
    if edge >= 0.30 {
        3
    } else if edge >= 0.15 {
        2
    } else if edge >= 0.05 {
        1
    } else {
        0
    }
}

/// 组装最终信号；测试与主流程共用，避免字段遗漏。
pub fn signal(symbol: &str, decision: &Decision) -> Signal {
    signal_with(&MetaParams::default(), symbol, decision)
}

pub fn signal_with(params: &MetaParams, symbol: &str, decision: &Decision) -> Signal {
    signal_with_horizon(params, params.horizon_bars, symbol, decision.clone())
}

/// 组装最终信号并消费决策，避免克隆 `factor_scores`；`horizon_bars` 可由调用方按周期覆盖。
pub fn signal_with_horizon(
    params: &MetaParams,
    horizon_bars: i64,
    symbol: &str,
    decision: Decision,
) -> Signal {
    Signal {
        symbol: symbol.to_string(),
        action: decision.action,
        score: decision.score,
        expected_edge_bps: decision.edge_bps,
        horizon_bars,
        max_hold_minutes: params.max_hold_minutes,
        direction_probs: [0.0; 3],
        direction_strength: 0,
        stop_atr_band: [params.stop_atr_multiple, params.stop_atr_multiple],
        factor_scores: decision.factors,
        plan_band: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn factor(name: &'static str, score: f64, weight: f64) -> FactorScore {
        FactorScore::new(name, score, weight)
    }

    #[test]
    fn conflicting_factors_suppress_score() {
        let factors = [
            factor("trend", 0.8, 1.0),
            factor("mean_reversion", -0.8, 1.0),
        ];
        let decision = combine("range", &factors, 0.5, 100.0).unwrap();
        assert!(
            decision.score < 0.35,
            "冲突因子应显著压低评分，而不是给出强信号: {decision:?}"
        );
    }

    #[test]
    fn aligned_trend_factors_produce_long_signal() {
        let factors = [factor("trend", 0.8, 0.9), factor("breakout", 0.7, 0.8)];
        let decision = combine("trend_up", &factors, 0.5, 100.0).unwrap();
        assert_eq!(decision.action, Action::Long);
        assert!(decision.score > 0.0);
        assert!(decision.invalidation < 100.0);
        let signal = signal("BTCUSDT", &decision);
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn misaligned_short_has_invalidation_above_price() {
        let factors = [factor("trend", -0.8, 0.9), factor("breakout", -0.7, 0.8)];
        let decision = combine("trend_down", &factors, 1.0, 100.0).unwrap();
        assert_eq!(decision.action, Action::Short);
        assert!(decision.invalidation > 100.0);
    }

    #[test]
    fn zero_coverage_is_rejected() {
        assert!(combine("range", &[], 0.5, 100.0).is_none());
    }

    #[test]
    fn manifest_parameters_override_thresholds_and_weights() {
        let factors = [factor("trend", 0.8, 0.9), factor("breakout", 0.7, 0.8)];
        let mut map = BTreeMap::new();
        map.insert("entry_threshold".into(), 0.95);
        let strict = MetaParams::from_map(&map);
        assert!(combine_with(&strict, "trend_up", &factors, 0.5, 100.0).is_none());

        let mut map = BTreeMap::new();
        map.insert("weight.trend.trend".into(), 0.0);
        map.insert("weight.trend.breakout".into(), 0.0);
        map.insert("weight.trend.cross_section".into(), 0.0);
        map.insert("weight.trend.carry_funding".into(), 0.0);
        map.insert("weight.trend.flow".into(), 0.0);
        map.insert("weight.trend.mean_reversion".into(), 1.0);
        let rerouted = MetaParams::from_map(&map);
        assert!(
            combine_with(&rerouted, "trend_up", &factors, 0.5, 100.0).is_none(),
            "权重被清空的因子不应再驱动信号"
        );
    }

    #[test]
    fn parameter_round_trip_preserves_values() {
        let mut params = MetaParams {
            entry_threshold: 0.52,
            stop_atr_multiple: 1.4,
            ..MetaParams::default()
        };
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
