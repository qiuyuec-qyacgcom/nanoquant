//! 声明式插件：用一条 JSON 声明新增因子或规则策略，无需重新编译。
//!
//! 声明文件由模型进程在启动时加载（环境变量 `NQ_MODEL_PLUGINS`），训练导出时必须
//! 加载同一份文件，保证训练与推理的证据向量逐位一致。
//!
//! ```json
//! {
//!   "api_version": 1,
//!   "plugins": [
//!     {"name": "custom.rsi_reversion", "kind": "factor", "family": "mean_reversion",
//!      "mode": "linear", "min_abs": 0.1,
//!      "terms": [{"prim": "rsi_14", "weight": -1.0, "offset": 50.0, "scale": 25.0}]},
//!     {"name": "custom.squeeze_breakout", "kind": "strategy", "family": "breakout",
//!      "mode": "rule",
//!      "long":  [{"prim": "donchian_20", "op": "gt", "value": 0.9},
//!                {"prim": "vol_ratio_3_20", "op": "gte", "value": 1.2}],
//!      "short": [{"prim": "donchian_20", "op": "lt", "value": -0.9}],
//!      "terms": [{"prim": "adx_14", "weight": 0.1, "scale": 40.0}], "bias": 0.55}
//!   ]
//! }
//! ```
//!
//! `linear`：得分 = `bias + Σ weight × (prim − offset) / scale`，截断到 `clip`；
//! `rule`：`long`/`short` 条件全部成立时分别给出正/负观点，强度同 `linear` 公式。
//! 证据名必须以 `custom.` 开头；原语见 [`PRIMITIVE_NAMES`]，也可用 `extra.<键>` / `market.<键>`
//! 读取帧扩展输入。

use serde::Deserialize;

use crate::entry_strategies as es;
use crate::plugin::{EvidencePlugin, PluginInput, PluginKind, PluginOutput, PluginParams};
use crate::CandleSnapshot;

/// 声明格式版本。
pub const DECLARATIVE_API_VERSION: u32 = 1;
/// 声明式证据名的强制前缀。
pub const CUSTOM_PREFIX: &str = "custom.";

/// 可用原语名（不含 `extra.` / `market.` 前缀的扩展输入）。
pub const PRIMITIVE_NAMES: [&str; 40] = [
    "ret_1",
    "ret_4",
    "ret_24",
    "ret_72",
    "rsi_7",
    "rsi_14",
    "adx_14",
    "ema_12_48_pct",
    "zscore_20",
    "zscore_48",
    "donchian_20",
    "bb_width_20",
    "stoch_k_14",
    "choppiness_14",
    "vol_ratio_3_20",
    "vol_ratio_24_168",
    "last_bullish",
    "last_bearish",
    "atr_pct",
    "vol_ratio",
    "range_pos_24h",
    "prior_24h_trend_pct",
    "atr_percentile",
    "bb_width_percentile",
    "return_24h_pct",
    "btc_return_24h",
    "breadth_pct",
    "vol_rank",
    "universe_size",
    "cross_section_rank",
    "cross_section_zscore",
    "funding_rate",
    "funding_percentile",
    "oi_change_pct",
    "book_imbalance",
    "taker_delta",
    "cvd_usd",
    "spread_bps",
    "depth_usd",
    "quote_volume_log",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Linear,
    Rule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Gt,
    Gte,
    Lt,
    Lte,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Term {
    pub prim: String,
    pub weight: f64,
    #[serde(default = "one")]
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Condition {
    pub prim: String,
    pub op: Op,
    pub value: f64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ConfidenceSpec {
    #[serde(default = "half")]
    pub base: f64,
    #[serde(default = "half")]
    pub scale_by_abs: f64,
}

impl Default for ConfidenceSpec {
    fn default() -> Self {
        Self {
            base: 0.5,
            scale_by_abs: 0.5,
        }
    }
}

fn one() -> f64 {
    1.0
}

fn half() -> f64 {
    0.5
}

fn default_mode() -> Mode {
    Mode::Linear
}

fn default_clip() -> [f64; 2] {
    [-1.0, 1.0]
}

#[derive(Debug, Clone, Deserialize)]
pub struct PluginSpec {
    pub name: String,
    pub kind: PluginKind,
    #[serde(default)]
    pub family: String,
    #[serde(default = "default_mode")]
    pub mode: Mode,
    #[serde(default)]
    pub terms: Vec<Term>,
    #[serde(default)]
    pub bias: f64,
    #[serde(default = "default_clip")]
    pub clip: [f64; 2],
    #[serde(default)]
    pub min_abs: f64,
    #[serde(default)]
    pub confidence: ConfidenceSpec,
    #[serde(default)]
    pub long: Vec<Condition>,
    #[serde(default)]
    pub short: Vec<Condition>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeclarativeSpec {
    pub api_version: u32,
    pub plugins: Vec<PluginSpec>,
}

impl DeclarativeSpec {
    pub fn from_json(text: &str) -> Result<Self, String> {
        let spec: Self =
            serde_json::from_str(text).map_err(|error| format!("声明 JSON 非法: {error}"))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.api_version != DECLARATIVE_API_VERSION {
            return Err(format!(
                "声明 api_version {} 不受支持（期望 {DECLARATIVE_API_VERSION}）",
                self.api_version
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for plugin in &self.plugins {
            plugin.validate()?;
            if !seen.insert(plugin.name.clone()) {
                return Err(format!("声明证据名重复: {}", plugin.name));
            }
        }
        Ok(())
    }

    pub fn into_plugins(self) -> Vec<Box<dyn EvidencePlugin>> {
        self.plugins
            .into_iter()
            .map(|spec| Box::new(DeclarativePlugin { spec }) as Box<dyn EvidencePlugin>)
            .collect()
    }
}

impl PluginSpec {
    fn validate(&self) -> Result<(), String> {
        let name = self.name.as_str();
        if !name.starts_with(CUSTOM_PREFIX) {
            return Err(format!("声明证据名必须以 {CUSTOM_PREFIX} 开头: {name}"));
        }
        if name.len() > 64
            || !name
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || "._-".contains(ch))
        {
            return Err(format!("声明证据名含非法字符: {name}"));
        }
        if !self.bias.is_finite()
            || !self.min_abs.is_finite()
            || self.min_abs < 0.0
            || !self.confidence.base.is_finite()
            || !self.confidence.scale_by_abs.is_finite()
        {
            return Err(format!("{name} 含非有限参数"));
        }
        if !(self.clip[0].is_finite()
            && self.clip[1].is_finite()
            && self.clip[0] < self.clip[1]
            && self.clip[0] >= -1.0
            && self.clip[1] <= 1.0)
        {
            return Err(format!("{name} clip 非法"));
        }
        for term in &self.terms {
            if !term.weight.is_finite() || !term.offset.is_finite() {
                return Err(format!("{name} term 含非有限值"));
            }
            if !term.scale.is_finite() || term.scale.abs() < 1e-9 {
                return Err(format!("{name} term scale 必须非零"));
            }
            check_prim(name, &term.prim)?;
        }
        for condition in self.long.iter().chain(self.short.iter()) {
            if !condition.value.is_finite() {
                return Err(format!("{name} 条件阈值非有限值"));
            }
            check_prim(name, &condition.prim)?;
        }
        match self.mode {
            Mode::Linear => {
                if self.terms.is_empty() && self.bias == 0.0 {
                    return Err(format!("{name} linear 模式至少需要一个 term 或非零 bias"));
                }
            }
            Mode::Rule => {
                if self.long.is_empty() && self.short.is_empty() {
                    return Err(format!("{name} rule 模式至少需要一个 long 或 short 条件"));
                }
            }
        }
        Ok(())
    }
}

fn check_prim(name: &str, prim: &str) -> Result<(), String> {
    if prim.starts_with("extra.") || prim.starts_with("market.") {
        return Ok(());
    }
    if PRIMITIVE_NAMES.contains(&prim) {
        return Ok(());
    }
    Err(format!("{name} 引用了未知原语: {prim}"))
}

/// 声明式插件。
pub struct DeclarativePlugin {
    spec: PluginSpec,
}

impl EvidencePlugin for DeclarativePlugin {
    fn name(&self) -> String {
        self.spec.name.clone()
    }

    fn kind(&self) -> PluginKind {
        self.spec.kind
    }

    fn family(&self) -> String {
        if self.spec.family.is_empty() {
            "custom".to_string()
        } else {
            self.spec.family.clone()
        }
    }

    fn outputs(&self) -> Vec<String> {
        vec![self.spec.name.clone()]
    }

    fn evaluate_many(
        &self,
        input: &PluginInput<'_>,
        _params: &PluginParams,
    ) -> Vec<(String, PluginOutput)> {
        vec![(self.spec.name.clone(), evaluate_spec(&self.spec, input))]
    }
}

fn evaluate_spec(spec: &PluginSpec, input: &PluginInput<'_>) -> PluginOutput {
    let magnitude = |sign: f64| -> PluginOutput {
        let Some(raw) = score_from_terms(spec, input) else {
            return PluginOutput::unavailable("无可用输入");
        };
        let clipped = raw.clamp(spec.clip[0], spec.clip[1]);
        let score = match spec.mode {
            Mode::Linear => clipped,
            Mode::Rule => sign * clipped.abs(),
        };
        if !score.is_finite() || score.abs() <= 1e-12 {
            return PluginOutput::neutral("强度为零");
        }
        if score.abs() < spec.min_abs {
            return PluginOutput::neutral("强度不足");
        }
        let confidence = (spec.confidence.base + spec.confidence.scale_by_abs * score.abs())
            .clamp(0.0, 1.0);
        if confidence <= 0.0 {
            return PluginOutput::neutral("置信度为零");
        }
        PluginOutput::new(score, confidence, format!("声明式证据 {score:+.3}"))
    };
    match spec.mode {
        Mode::Linear => magnitude(1.0),
        Mode::Rule => {
            let (long_ok, long_seen) = all_of(&spec.long, input);
            let (short_ok, short_seen) = all_of(&spec.short, input);
            if long_seen + short_seen == 0 {
                return PluginOutput::unavailable("无可用输入");
            }
            match (long_ok, short_ok) {
                (true, true) => PluginOutput::neutral("多空条件同时成立"),
                (true, false) => magnitude(1.0),
                (false, true) => magnitude(-1.0),
                (false, false) => PluginOutput::neutral("条件未满足"),
            }
        }
    }
}

fn score_from_terms(spec: &PluginSpec, input: &PluginInput<'_>) -> Option<f64> {
    let mut sum = spec.bias;
    let mut used = 0usize;
    for term in &spec.terms {
        if let Some(value) = primitive(&term.prim, input) {
            sum += term.weight * (value - term.offset) / term.scale;
            used += 1;
        }
    }
    if used == 0 && !spec.terms.is_empty() {
        return None;
    }
    sum.is_finite().then_some(sum)
}

/// 条件列表是否全部成立；第二个返回值是可求值的条件数。
fn all_of(conditions: &[Condition], input: &PluginInput<'_>) -> (bool, usize) {
    let mut seen = 0usize;
    let mut all = !conditions.is_empty();
    for condition in conditions {
        match primitive(&condition.prim, input) {
            Some(value) => {
                seen += 1;
                let ok = match condition.op {
                    Op::Gt => value > condition.value,
                    Op::Gte => value >= condition.value,
                    Op::Lt => value < condition.value,
                    Op::Lte => value <= condition.value,
                };
                all &= ok;
            }
            None => all = false,
        }
    }
    (all, seen)
}

/// 短周期均量 / 长周期均量。
pub fn volume_ratio(candles: &[CandleSnapshot], short: usize, long: usize) -> Option<f64> {
    if short == 0 || long == 0 || candles.len() < long {
        return None;
    }
    let mean = |window: usize| {
        candles[candles.len() - window..]
            .iter()
            .map(|candle| candle.volume)
            .sum::<f64>()
            / window as f64
    };
    let long_mean = mean(long);
    if !long_mean.is_finite() || long_mean <= 0.0 {
        return None;
    }
    let ratio = mean(short) / long_mean;
    ratio.is_finite().then_some(ratio)
}

/// 原语求值；未知原语与缺失输入都返回 `None`。
pub fn primitive(name: &str, input: &PluginInput<'_>) -> Option<f64> {
    let candles = input.candles;
    let finite = |value: f64| value.is_finite().then_some(value);
    match name {
        "ret_1" => es::change_pct(candles, 1),
        "ret_4" => es::change_pct(candles, 4),
        "ret_24" => es::change_pct(candles, 24),
        "ret_72" => es::change_pct(candles, 72),
        "rsi_7" => es::rsi(&es::closes(candles), 7),
        "rsi_14" => es::rsi(&es::closes(candles), 14),
        "adx_14" => es::adx(candles, 14),
        "ema_12_48_pct" => {
            let closes = es::closes(candles);
            let fast = es::ema(&closes, 12)?;
            let slow = es::ema(&closes, 48)?;
            (slow > 0.0).then(|| (fast / slow - 1.0) * 100.0)
        }
        "zscore_20" => es::bollinger_z(&es::closes(candles), 20),
        "zscore_48" => es::bollinger_z(&es::closes(candles), 48),
        "donchian_20" => es::donchian_position(candles, 20),
        "bb_width_20" => {
            let closes = es::closes(candles);
            let (mean, stddev) = es::bollinger_bands(&closes, 20)?;
            (mean > 0.0).then(|| 2.0 * stddev / mean * 100.0)
        }
        "stoch_k_14" => es::stochastic_k(candles, 14),
        "choppiness_14" => es::choppiness(candles, 14),
        "vol_ratio_3_20" => volume_ratio(candles, 3, 20),
        "vol_ratio_24_168" => volume_ratio(candles, 24, 168),
        "last_bullish" => Some(es::last_bullish(candles) as i64 as f64),
        "last_bearish" => Some(es::last_bearish(candles) as i64 as f64),
        "atr_pct" => finite(input.atr_pct),
        "vol_ratio" => finite(input.vol_ratio),
        "range_pos_24h" => finite(input.range_pos_24h),
        "prior_24h_trend_pct" => finite(input.prior_24h_trend_pct),
        "atr_percentile" => input.atr_percentile,
        "bb_width_percentile" => input.bb_width_percentile,
        "return_24h_pct" => input.return_24h_pct,
        "btc_return_24h" => input.btc_return_24h,
        "breadth_pct" => input.breadth_pct,
        "vol_rank" => input.vol_rank,
        "universe_size" => Some(input.universe_size as f64),
        "cross_section_rank" => input.cross_section_rank,
        "cross_section_zscore" => input.cross_section_zscore,
        "funding_rate" => input.funding_rate,
        "funding_percentile" => input.funding_percentile,
        "oi_change_pct" => input.oi_change_pct,
        "book_imbalance" => input.book_imbalance,
        "taker_delta" => input.taker_delta,
        "cvd_usd" => input.cvd_usd,
        "spread_bps" => input.spread_bps,
        "depth_usd" => input.depth_usd,
        "quote_volume_log" => input
            .quote_volume_24h
            .filter(|value| *value >= 0.0)
            .map(|value| (1.0 + value).ln()),
        "listing_age_days" => input.listing_age_days,
        "interval_hours" => finite(input.interval_hours),
        _ => {
            if let Some(key) = name.strip_prefix("extra.") {
                input.extras.get(key).copied().filter(|value| value.is_finite())
            } else if let Some(key) = name.strip_prefix("market.") {
                input
                    .market_extras
                    .get(key)
                    .copied()
                    .filter(|value| value.is_finite())
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn candles(prices: &[f64]) -> Vec<CandleSnapshot> {
        prices
            .iter()
            .enumerate()
            .map(|(index, price)| CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open: if index == 0 { *price } else { prices[index - 1] },
                high: price * 1.003,
                low: price * 0.997,
                close: *price,
                volume: 100.0,
            })
            .collect()
    }

    fn rising() -> Vec<f64> {
        (0..120).map(|index| 100.0 * 1.004f64.powi(index)).collect()
    }

    #[test]
    fn linear_factor_uses_rsi_and_sign() {
        let bars = candles(&rising());
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.rsi_reversion","kind":"factor",
                "mode":"linear","min_abs":0.1,
                "terms":[{"prim":"rsi_14","weight":-1.0,"offset":50.0,"scale":25.0}]}]}"#,
        )
        .unwrap();
        let plugins = spec.into_plugins();
        let (name, output) = plugins[0].evaluate_many(&input, &PluginParams::new())[0].clone();
        assert_eq!(name, "custom.rsi_reversion");
        // 持续上涨 RSI 接近 100 → (100−50)/25 = 2 → 乘 −1 → 截断到 −1（看空）。
        assert!(output.score < -0.9, "{output:?}");
        assert!(output.confidence > 0.9);
    }

    #[test]
    fn rule_strategy_fires_only_when_conditions_hold() {
        let bars = candles(&rising());
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.breakout","kind":"strategy","mode":"rule",
                "long":[{"prim":"ret_24","op":"gt","value":1.0}],
                "short":[{"prim":"ret_24","op":"lt","value":-50.0}],
                "bias":0.6}]}"#,
        )
        .unwrap();
        let plugins = spec.into_plugins();
        let (_, output) = plugins[0].evaluate_many(&input, &PluginParams::new())[0].clone();
        assert!(output.has_opinion());
        assert!((output.score - 0.6).abs() < 1e-9);
    }

    #[test]
    fn missing_inputs_make_evidence_unavailable() {
        let bars = candles(&[100.0, 101.0]);
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.x","kind":"factor","mode":"linear",
                "terms":[{"prim":"rsi_14","weight":1.0}]}]}"#,
        )
        .unwrap();
        let plugins = spec.into_plugins();
        let (_, output) = plugins[0].evaluate_many(&input, &PluginParams::new())[0].clone();
        assert!(!output.available);
    }

    #[test]
    fn extras_are_readable_as_primitives() {
        let bars = candles(&rising());
        let mut input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let mut extras = BTreeMap::new();
        extras.insert("vpin".to_string(), 0.9);
        input.extras = &extras;
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.toxic","kind":"factor","mode":"linear",
                "terms":[{"prim":"extra.vpin","weight":1.0}]}]}"#,
        )
        .unwrap();
        let plugins = spec.into_plugins();
        let (_, output) = plugins[0].evaluate_many(&input, &PluginParams::new())[0].clone();
        assert!((output.score - 0.9).abs() < 1e-9);
    }

    #[test]
    fn invalid_specs_are_rejected() {
        for (text, needle) in [
            (r#"{"api_version":2,"plugins":[]}"#, "api_version"),
            (
                r#"{"api_version":1,"plugins":[{"name":"strategy.x","kind":"factor","mode":"linear","bias":1.0}]}"#,
                "custom.",
            ),
            (
                r#"{"api_version":1,"plugins":[{"name":"custom.x","kind":"factor","mode":"linear","terms":[{"prim":"nope","weight":1.0}]}]}"#,
                "未知原语",
            ),
            (
                r#"{"api_version":1,"plugins":[{"name":"custom.x","kind":"strategy","mode":"rule"}]}"#,
                "rule",
            ),
            (
                r#"{"api_version":1,"plugins":[{"name":"custom.x","kind":"factor","mode":"linear","terms":[{"prim":"rsi_14","weight":1.0,"scale":0.0}]}]}"#,
                "scale",
            ),
        ] {
            let error = DeclarativeSpec::from_json(text).unwrap_err();
            assert!(error.contains(needle), "{error}");
        }
    }

    #[test]
    fn volume_ratio_needs_history() {
        let bars = candles(&rising());
        assert!(volume_ratio(&bars, 3, 20).is_some());
        assert!(volume_ratio(&bars[..10], 3, 20).is_none());
    }
}
