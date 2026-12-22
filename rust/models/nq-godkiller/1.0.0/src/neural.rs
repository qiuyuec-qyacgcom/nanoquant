//! GPU-trained NQ-Godkiller reasoning layer: 59-feature builder + MLP forward.
//!
//! Feature computation mirrors `D:\nanoquant-training\build_dataset.py::tf_features`
//! (pandas rolling semantics: sample std with ddof=1, rolling windows include the
//! current bar). Any input that pandas would have turned into NaN and dropped is
//! rejected here so the model fails closed instead of predicting on approximate data.

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use nanoquant_model_sdk::{Bar, SymbolFeatures};

pub const FEATURE_COUNT: usize = 59;

#[derive(Clone, Debug, Deserialize)]
struct Layer {
    weight: Vec<Vec<f64>>,
    bias: Vec<f64>,
    #[serde(default)]
    norm_weight: Vec<f64>,
    #[serde(default)]
    norm_bias: Vec<f64>,
    #[serde(default)]
    norm_eps: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct NeuralFilter {
    #[serde(rename = "1h_rsi_min")]
    rsi_min: Option<f64>,
    #[serde(rename = "1h_ret8_min")]
    ret8_min: Option<f64>,
    #[serde(rename = "1h_ema_gap_min")]
    ema_gap_min: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NeuralModel {
    pub name: String,
    pub version: String,
    pub features: Vec<String>,
    pub mean: Vec<f64>,
    pub std: Vec<f64>,
    pub labels: Vec<String>,
    #[serde(default)]
    hidden_activation: Option<String>,
    #[serde(default)]
    output_activation: Option<String>,
    #[serde(default)]
    filter: Option<NeuralFilter>,
    /// Temperature scaling fitted on the validation split (1.0 = uncalibrated).
    #[serde(default = "default_temperature")]
    temperature: f64,
    /// Optional second 59-feature model. The two probability vectors are
    /// blended with `secondary_weight` (0 = primary only, 1 = secondary only).
    #[serde(default)]
    secondary: Option<Box<NeuralModel>>,
    #[serde(default)]
    secondary_weight: Option<f64>,
    /// Optional short-probability floors for the primary and secondary models.
    /// They implement a cross-expert trust gate before the blended confidence is
    /// passed to the engine threshold.
    #[serde(default)]
    primary_min_short: Option<f64>,
    #[serde(default)]
    secondary_min_short: Option<f64>,
    layers: Vec<Layer>,
}

fn default_temperature() -> f64 {
    1.0
}

impl NeuralModel {
    pub fn from_json(text: &str) -> Result<Self> {
        let model: Self = serde_json::from_str(text)?;
        model.validate()?;
        Ok(model)
    }

    pub fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::from_json(&std::fs::read_to_string(path)?)
    }

    /// Stable digest of model identity and weights; used to reset stale online
    /// neural feedback state after a retrained artifact is installed.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.name.as_bytes());
        hasher.update(self.version.as_bytes());
        hasher.update(self.temperature.to_le_bytes());
        for feature in &self.features {
            hasher.update(feature.as_bytes());
        }
        for label in &self.labels {
            hasher.update(label.as_bytes());
        }
        for value in self.mean.iter().chain(self.std.iter()) {
            hasher.update(value.to_le_bytes());
        }
        for layer in &self.layers {
            for row in &layer.weight {
                for value in row {
                    hasher.update(value.to_le_bytes());
                }
            }
            for value in &layer.bias {
                hasher.update(value.to_le_bytes());
            }
            for value in layer.norm_weight.iter().chain(layer.norm_bias.iter()) {
                hasher.update(value.to_le_bytes());
            }
        }
        if let Some(secondary) = &self.secondary {
            hasher.update(secondary.fingerprint().as_bytes());
        }
        if let Some(weight) = self.secondary_weight {
            hasher.update(weight.to_le_bytes());
        }
        if let Some(floor) = self.primary_min_short {
            hasher.update(floor.to_le_bytes());
        }
        if let Some(floor) = self.secondary_min_short {
            hasher.update(floor.to_le_bytes());
        }
        hasher
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn validate(&self) -> Result<()> {
        if self.version != crate::MODEL_VERSION {
            return Err(Error::Validation(format!(
                "neural model version {} != {}",
                self.version,
                crate::MODEL_VERSION
            )));
        }
        if self.features.len() != FEATURE_COUNT {
            return Err(Error::Validation(format!(
                "neural feature count {} != {FEATURE_COUNT}",
                self.features.len()
            )));
        }
        if self.mean.len() != FEATURE_COUNT || self.std.len() != FEATURE_COUNT {
            return Err(Error::Validation(
                "neural normalization length mismatch".into(),
            ));
        }
        if self
            .mean
            .iter()
            .chain(self.std.iter())
            .any(|value| !value.is_finite())
        {
            return Err(Error::Validation(
                "neural normalization contains non-finite values".into(),
            ));
        }
        if let Some(activation) = &self.hidden_activation {
            if activation != "gelu" {
                return Err(Error::Validation(format!(
                    "unsupported hidden activation: {activation}"
                )));
            }
        }
        if let Some(activation) = &self.output_activation {
            if activation != "softmax" {
                return Err(Error::Validation(format!(
                    "unsupported output activation: {activation}"
                )));
            }
        }
        if self.labels.is_empty() || self.layers.is_empty() {
            return Err(Error::Validation(
                "neural model has no layers or labels".into(),
            ));
        }
        if !self.temperature.is_finite() || self.temperature <= 0.0 {
            return Err(Error::Validation(
                "neural temperature must be positive".into(),
            ));
        }
        if let Some(secondary) = &self.secondary {
            if secondary.secondary.is_some() {
                return Err(Error::Validation(
                    "neural ensemble only supports one secondary model".into(),
                ));
            }
            if secondary.features != self.features
                || secondary.mean != self.mean
                || secondary.std != self.std
                || secondary.labels != self.labels
            {
                return Err(Error::Validation(
                    "neural ensemble input/output schema mismatch".into(),
                ));
            }
            secondary.validate()?;
        }
        if let Some(weight) = self.secondary_weight {
            if !weight.is_finite() || !(0.0..=1.0).contains(&weight) {
                return Err(Error::Validation(
                    "neural secondary weight must be in [0, 1]".into(),
                ));
            }
        }
        for (name, floor) in [
            ("primary_min_short", self.primary_min_short),
            ("secondary_min_short", self.secondary_min_short),
        ] {
            if let Some(floor) = floor {
                if !floor.is_finite() || !(0.0..=1.0).contains(&floor) {
                    return Err(Error::Validation(format!(
                        "neural {name} must be in [0, 1]"
                    )));
                }
            }
        }
        if let Some(filter) = &self.filter {
            let thresholds = [filter.rsi_min, filter.ret8_min, filter.ema_gap_min];
            if thresholds.iter().flatten().any(|value| !value.is_finite()) {
                return Err(Error::Validation("neural filter thresholds invalid".into()));
            }
            for (enabled, name) in [
                (filter.rsi_min.is_some(), "1h_rsi"),
                (filter.ret8_min.is_some(), "1h_ret8"),
                (filter.ema_gap_min.is_some(), "1h_ema_gap"),
            ] {
                if enabled && !self.features.iter().any(|feature| feature == name) {
                    return Err(Error::Validation(format!(
                        "neural filter references missing feature: {name}"
                    )));
                }
            }
        }
        let mut width = FEATURE_COUNT;
        for (idx, layer) in self.layers.iter().enumerate() {
            if layer.weight.len() != layer.bias.len() || layer.weight.is_empty() {
                return Err(Error::Validation(
                    "neural layer output shape mismatch".into(),
                ));
            }
            if layer.weight.iter().any(|row| row.len() != width) {
                return Err(Error::Validation(
                    "neural layer input shape mismatch".into(),
                ));
            }
            if layer
                .weight
                .iter()
                .flatten()
                .chain(layer.bias.iter())
                .any(|value| !value.is_finite())
            {
                return Err(Error::Validation(
                    "neural layer contains non-finite values".into(),
                ));
            }
            if !layer.norm_weight.is_empty() || !layer.norm_bias.is_empty() {
                let hidden = idx + 1 < self.layers.len();
                if !hidden
                    || layer.norm_weight.len() != layer.weight.len()
                    || layer.norm_bias.len() != layer.weight.len()
                {
                    return Err(Error::Validation("neural layer norm shape mismatch".into()));
                }
            }
            width = layer.weight.len();
        }
        if width != self.labels.len() {
            return Err(Error::Validation(format!(
                "neural output width {width} != labels {}",
                self.labels.len()
            )));
        }
        Ok(())
    }

    /// Entry filter recorded at training time (`build_dataset` SOR mask).
    /// Applying the model outside this distribution produced no reliable edge,
    /// so missing filter inputs or a non-matching setup fails closed.
    pub fn filter_passes(&self, raw: &[f64]) -> bool {
        let Some(filter) = &self.filter else {
            return true;
        };
        if raw.len() != FEATURE_COUNT {
            return false;
        }
        let value = |name: &str| {
            self.features
                .iter()
                .position(|feature| feature == name)
                .map(|index| raw[index])
        };
        if let Some(min) = filter.rsi_min {
            match value("1h_rsi") {
                Some(v) if v * 50.0 + 50.0 > min => {}
                _ => return false,
            }
        }
        if let Some(min) = filter.ret8_min {
            match value("1h_ret8") {
                Some(v) if v > min => {}
                _ => return false,
            }
        }
        if let Some(min) = filter.ema_gap_min {
            match value("1h_ema_gap") {
                Some(v) if v > min => {}
                _ => return false,
            }
        }
        true
    }

    /// 制品内建温度（主模型, 可选 secondary），供运行时温度重校准恢复 logit 差。
    pub fn artifact_temperatures(&self) -> (f64, Option<f64>) {
        (
            self.temperature,
            self.secondary.as_ref().map(|s| s.temperature),
        )
    }

    pub fn forward_raw(&self, raw: &[f64]) -> Result<Vec<f64>> {
        Ok(self.forward_raw_detailed(raw, None)?.probs)
    }

    /// 完整前向：返回混合概率与两个专家的 short 概率（信任门前），
    /// 温度覆盖用于运行时重校准（None = 制品温度）。
    pub fn forward_raw_detailed(
        &self,
        raw: &[f64],
        temp_override: Option<(f64, f64)>,
    ) -> Result<NeuralDetailed> {
        let primary = self.forward_primary_with_temp(raw, temp_override.map(|t| t.0))?;
        let Some(secondary) = &self.secondary else {
            let primary_short = primary
                .get(self.labels.iter().position(|l| l == "short").unwrap_or(0))
                .copied()
                .unwrap_or(0.0);
            return Ok(NeuralDetailed {
                probs: primary,
                primary_short,
                secondary_short: 0.0,
            });
        };
        let sec_temp = temp_override.map(|t| t.1).unwrap_or(secondary.temperature);
        let other = secondary.forward_primary_with_temp(raw, Some(sec_temp))?;
        let short_index = self
            .labels
            .iter()
            .position(|label| label == "short")
            .unwrap_or(0);
        let primary_short = primary.get(short_index).copied().unwrap_or(0.0);
        let secondary_short = other.get(short_index).copied().unwrap_or(0.0);
        let blocked = |label_count: usize| {
            // 屏蔽时返回均匀分布：置信度 1/n 低于任何合理覆盖阈值，
            // 且不会以高置信度+非白名单方向意外覆盖策略方向。
            vec![1.0 / label_count as f64; label_count]
        };
        if self
            .primary_min_short
            .is_some_and(|floor| primary[short_index] < floor)
            || self
                .secondary_min_short
                .is_some_and(|floor| other[short_index] < floor)
        {
            return Ok(NeuralDetailed {
                probs: blocked(primary.len()),
                primary_short,
                secondary_short,
            });
        }
        let weight = self.secondary_weight.unwrap_or(0.8);
        let mut blended = vec![0.0; primary.len()];
        let mut sum = 0.0;
        for (i, (a, b)) in primary.iter().zip(&other).enumerate() {
            blended[i] = (1.0 - weight) * a + weight * b;
            sum += blended[i];
        }
        if sum > 0.0 {
            for value in &mut blended {
                *value /= sum;
            }
        }
        Ok(NeuralDetailed {
            probs: blended,
            primary_short,
            secondary_short,
        })
    }

    fn forward_primary_with_temp(&self, raw: &[f64], temperature: Option<f64>) -> Result<Vec<f64>> {
        let temperature = temperature.unwrap_or(self.temperature);
        if raw.len() != FEATURE_COUNT {
            return Err(Error::Validation(format!(
                "neural input length {} != {FEATURE_COUNT}",
                raw.len()
            )));
        }
        if raw.iter().any(|value| !value.is_finite()) {
            return Err(Error::Validation(
                "neural input contains non-finite values".into(),
            ));
        }
        let mut x: Vec<f64> = raw
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let std = if self.std[i].abs() < 1e-12 {
                    1.0
                } else {
                    self.std[i]
                };
                (v - self.mean[i]) / std
            })
            .collect();
        let last_index = self.layers.len() - 1;
        for (idx, layer) in self.layers.iter().enumerate() {
            let mut next = vec![0.0; layer.bias.len()];
            for (out, row) in layer.weight.iter().enumerate() {
                if row.len() != x.len() {
                    return Err(Error::Validation("neural layer shape mismatch".into()));
                }
                let mut sum = layer.bias[out];
                for (w, v) in row.iter().zip(&x) {
                    sum += w * v;
                }
                next[out] = sum;
            }
            if !layer.norm_weight.is_empty() {
                let mean = next.iter().sum::<f64>() / next.len() as f64;
                let var =
                    next.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / next.len() as f64;
                let eps = layer.norm_eps.filter(|eps| *eps > 0.0).unwrap_or(1e-5);
                let inv = 1.0 / (var + eps).sqrt();
                for (i, v) in next.iter_mut().enumerate() {
                    *v = (*v - mean) * inv * layer.norm_weight[i] + layer.norm_bias[i];
                }
            }
            if idx < last_index {
                for v in &mut next {
                    *v = gelu(*v);
                }
            } else {
                let max = next.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                let sum: f64 = next.iter().map(|v| ((v - max) / temperature).exp()).sum();
                for v in &mut next {
                    *v = ((*v - max) / temperature).exp() / sum;
                }
            }
            x = next;
        }
        Ok(x)
    }
}

/// 一次前向的完整输出：混合概率（信任门后）与两个专家的 short 概率（门前）。
#[derive(Clone, Debug)]
pub struct NeuralDetailed {
    pub probs: Vec<f64>,
    pub primary_short: f64,
    pub secondary_short: f64,
}

/// Exact GELU (PyTorch `nn.GELU()` default `approximate="none"`).
fn gelu(x: f64) -> f64 {
    0.5 * x * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

/// Abramowitz & Stegun 7.1.26 erf approximation (max error < 1.5e-7).
fn erf(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736)
        * t
        + 0.254_829_592)
        * t;
    sign * (1.0 - poly * (-x * x).exp())
}

fn pct_change(values: &[f64], lag: usize) -> Vec<f64> {
    (0..values.len())
        .map(|i| {
            if i < lag || values[i - lag] == 0.0 {
                0.0
            } else {
                (values[i] / values[i - lag] - 1.0).clamp(-0.2, 0.2)
            }
        })
        .collect()
}

fn ema(values: &[f64], span: usize) -> Vec<f64> {
    let alpha = 2.0 / (span as f64 + 1.0);
    let mut out = Vec::with_capacity(values.len());
    let mut cur = 0.0;
    for (i, v) in values.iter().enumerate() {
        cur = if i == 0 {
            *v
        } else {
            alpha * v + (1.0 - alpha) * cur
        };
        out.push(cur);
    }
    out
}

/// Rolling sample standard deviation (ddof=1), matching `pandas.Series.rolling(n).std()`.
fn rolling_std(values: &[f64], period: usize) -> Vec<f64> {
    let mut out = vec![0.0; values.len()];
    if period < 2 {
        return out;
    }
    for i in (period - 1)..values.len() {
        let window = &values[i + 1 - period..=i];
        let mean = window.iter().sum::<f64>() / period as f64;
        let var =
            window.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / (period as f64 - 1.0);
        out[i] = var.max(0.0).sqrt();
    }
    out
}

/// Last RSI value over the most recent `period` close deltas; errors when average
/// down move is zero (pandas would produce NaN and drop the row).
fn rsi_last(close: &[f64], period: usize) -> Result<f64> {
    if close.len() <= period {
        return Err(Error::Validation("rsi warmup insufficient".into()));
    }
    let start = close.len() - period;
    let mut up = 0.0;
    let mut down = 0.0;
    for i in start..close.len() {
        let delta = close[i] - close[i - 1];
        if delta > 0.0 {
            up += delta;
        } else {
            down -= delta;
        }
    }
    if down <= 0.0 {
        return Err(Error::Validation("rsi window has zero decline".into()));
    }
    Ok(100.0 - 100.0 / (1.0 + up / down))
}

fn tf_features(bars: &[Bar], prefix: &str, out: &mut Vec<f64>) -> Result<()> {
    if bars.len() < 40 {
        return Err(Error::Validation(format!("{prefix} bars < 40")));
    }
    for bar in bars {
        let finite = [
            bar.open,
            bar.high,
            bar.low,
            bar.close,
            bar.volume,
            bar.quote_volume,
            bar.taker_buy_quote_volume,
        ]
        .iter()
        .all(|value| value.is_finite());
        if !finite || bar.close <= 0.0 || bar.high < bar.low {
            return Err(Error::Validation(format!("{prefix} bar data invalid")));
        }
    }
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let volume: Vec<f64> = bars.iter().map(|b| b.volume).collect();
    let n = close.len();
    let last = n - 1;
    let ret = pct_change(&close, 1);
    for lag in [1usize, 2, 4, 8, 16, 32] {
        out.push(pct_change(&close, lag)[last]);
    }
    let std8 = rolling_std(&ret, 8)[last];
    let std32 = rolling_std(&ret, 32)[last];
    out.push(std8.clamp(0.0, 0.2));
    out.push(std32.clamp(0.0, 0.2));
    let e9 = ema(&close, 9)[last];
    let e21 = ema(&close, 21)[last];
    out.push((e9 / e21 - 1.0).clamp(-0.1, 0.1));
    let rsi = rsi_last(&close, 14)?;
    out.push(((rsi - 50.0) / 50.0).clamp(-1.0, 1.0));
    let vmean = volume[n - 20..].iter().sum::<f64>() / 20.0;
    if vmean <= 0.0 {
        return Err(Error::Validation(format!("{prefix} volume mean is zero")));
    }
    out.push((volume[last] / vmean).clamp(0.0, 10.0));
    let lo = low[n - 20..].iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = high[n - 20..]
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    if hi <= lo {
        return Err(Error::Validation(format!("{prefix} price range is zero")));
    }
    out.push(((close[last] - lo) / (hi - lo)).clamp(0.0, 1.0));
    let mut tr_sum = 0.0;
    let start = n - 14;
    for i in start..n {
        let true_range = (high[i] - low[i])
            .max((high[i] - close[i - 1]).abs())
            .max((low[i] - close[i - 1]).abs());
        tr_sum += true_range;
    }
    let atr = tr_sum / 14.0;
    out.push((atr / close[last]).clamp(0.0, 0.2));
    // Mirrors pandas `taker_buy_quote_volume / quote_volume` (0 volume -> NaN)
    // followed by `.rolling(4).mean().clip(0, 1)`. Missing taker data fails closed.
    let mut taker_sum = 0.0;
    for bar in &bars[n - 4..] {
        if bar.quote_volume <= 0.0 {
            return Err(Error::Validation(format!(
                "{prefix} quote_volume missing for taker_buy"
            )));
        }
        taker_sum += bar.taker_buy_quote_volume / bar.quote_volume;
    }
    out.push((taker_sum / 4.0).clamp(0.0, 1.0));
    Ok(())
}

pub fn build_features(symbol: &SymbolFeatures) -> Result<Vec<f64>> {
    let mut out = Vec::with_capacity(FEATURE_COUNT);
    tf_features(&symbol.candles_1h, "1h", &mut out)?;
    tf_features(&symbol.candles_15m, "15m", &mut out)?;
    tf_features(&symbol.candles_30m, "30m", &mut out)?;
    tf_features(&symbol.candles_4h, "4h", &mut out)?;
    out.push(symbol.basis_pct.unwrap_or(0.0).clamp(-5.0, 5.0));
    out.push(symbol.premium_pct.unwrap_or(0.0).clamp(-5.0, 5.0));
    out.push(symbol.funding_rate.unwrap_or(0.0).clamp(-0.01, 0.01));
    if out.len() != FEATURE_COUNT || out.iter().any(|value| !value.is_finite()) {
        return Err(Error::Validation(
            "neural features malformed or non-finite".into(),
        ));
    }
    Ok(out)
}

pub fn predict(symbol: &SymbolFeatures, model: &NeuralModel) -> Result<Vec<f64>> {
    Ok(predict_detailed(symbol, model, None)?.probs)
}

/// 带运行时温度覆盖的推理（重校准路径）；返回混合概率与专家 short 概率。
pub fn predict_detailed(
    symbol: &SymbolFeatures,
    model: &NeuralModel,
    temp_override: Option<(f64, f64)>,
) -> Result<NeuralDetailed> {
    let raw = build_features(symbol)?;
    if !model.filter_passes(&raw) {
        return Err(Error::Validation(
            "neural entry filter not satisfied".into(),
        ));
    }
    model.forward_raw_detailed(&raw, temp_override)
}

pub fn label_scores_json(model: &NeuralModel, probs: &[f64]) -> Value {
    let mut map = serde_json::Map::new();
    for (label, p) in model.labels.iter().zip(probs) {
        map.insert(label.clone(), serde_json::json!(p));
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanoquant_model_sdk::Bar;

    fn bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let base = 100.0 * (1.004f64).powi(i as i32);
                let wobble = if i % 3 == 0 { 1.002 } else { 0.997 };
                let c = base * wobble;
                Bar {
                    open_time: i as i64,
                    close_time: i as i64,
                    open: c * 0.999,
                    high: c * 1.002,
                    low: c * 0.998,
                    close: c,
                    volume: 10.0 + i as f64,
                    quote_volume: 100.0,
                    taker_buy_quote_volume: 50.0,
                }
            })
            .collect()
    }

    fn slow_bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let base = 100.0 * (1.0005f64).powi(i as i32);
                let wobble = if i % 3 == 0 { 1.003 } else { 0.999 };
                let c = base * wobble;
                Bar {
                    open_time: i as i64,
                    close_time: i as i64,
                    open: c * 0.999,
                    high: c * 1.002,
                    low: c * 0.998,
                    close: c,
                    volume: 10.0 + i as f64,
                    quote_volume: 100.0,
                    taker_buy_quote_volume: 50.0,
                }
            })
            .collect()
    }

    fn symbol() -> SymbolFeatures {
        let b = bars(100);
        SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: b.clone(),
            candles_4h: b.clone(),
            candles_1d: vec![],
            candles_15m: b.clone(),
            candles_30m: b,
            funding_rate: Some(0.0001),
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_pct: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
            cross_section_zscore: None,
            basis_pct: Some(0.01),
            premium_pct: Some(0.005),
        }
    }

    #[test]
    fn features_have_59_dimensions() {
        assert_eq!(build_features(&symbol()).unwrap().len(), FEATURE_COUNT);
    }

    #[test]
    fn features_are_finite_and_deterministic() {
        let a = build_features(&symbol()).unwrap();
        let b = build_features(&symbol()).unwrap();
        assert_eq!(a, b);
        assert!(a.iter().all(|v| v.is_finite()));
        assert!((a[13] - 0.5).abs() < 1e-9);
    }

    #[test]
    fn missing_quote_volume_fails_closed_instead_of_using_half() {
        let mut s = symbol();
        s.candles_1h.last_mut().unwrap().quote_volume = 0.0;
        assert!(matches!(build_features(&s), Err(Error::Validation(_))));
    }

    #[test]
    fn taker_buy_uses_rolling_mean_then_clips() {
        let mut s = symbol();
        for bar in s.candles_1h.iter_mut().skip(96) {
            bar.quote_volume = 100.0;
            bar.taker_buy_quote_volume = 120.0;
        }
        let features = build_features(&s).unwrap();
        assert!((features[13] - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rolling_std_uses_sample_ddof_matching_pandas() {
        let values = [1.0, 2.0, 3.0, 4.0, 5.0];
        let sample = rolling_std(&values, 4);
        // pandas rolling(4).std().iloc[-1] for [2,3,4,5] == 1.2909944487358056
        assert!((sample[4] - 1.290_994_448_735_805_6).abs() < 1e-12);
    }

    #[test]
    fn model_forward_outputs_label_dimensions() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let model = NeuralModel::from_file(path).unwrap();
        let probs = predict(&symbol(), &model).unwrap();
        assert_eq!(probs.len(), model.labels.len());
        assert!((probs.iter().sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn features_match_python_pandas_reference() {
        // Reference generated by D:\nanoquant-training\build_dataset.py::tf_features
        // on the deterministic bars produced by `bars(100)`.
        let expected_tf: [f64; 14] = [
            0.009035105315948089,
            0.013071245737211523,
            0.021192024843041057,
            0.037629393361498176,
            0.07130212943497782,
            0.14196126524383446,
            0.004192238595493734,
            0.0041309252323962825,
            0.02375403806993437,
            0.882805477467748,
            1.0954773869346734,
            0.9754641797421281,
            0.006996493844170292,
            0.5,
        ];
        let features = build_features(&symbol()).unwrap();
        for tf in 0..4 {
            for (i, expected) in expected_tf.iter().enumerate() {
                let actual = features[tf * 14 + i];
                assert!(
                    (actual - expected).abs() < 1e-9,
                    "feature {} mismatch: actual={actual} expected={expected}",
                    tf * 14 + i
                );
            }
        }
        assert!((features[56] - 0.01).abs() < 1e-9);
        assert!((features[57] - 0.005).abs() < 1e-9);
        assert!((features[58] - 0.0001).abs() < 1e-9);
    }

    #[test]
    fn forward_matches_pytorch_reference_with_layernorm() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let model = NeuralModel::from_file(path).unwrap();
        let detailed = predict_detailed(&symbol(), &model, None).unwrap();
        // 两个专家的前向数值与 PyTorch 参考一致（2026-12 走步微调主模型 + 旧生产 secondary）。
        assert!(
            (detailed.primary_short - 0.459_942_314_803_812_8).abs() < 1e-9,
            "primary_short mismatch: {}",
            detailed.primary_short
        );
        assert!(
            (detailed.secondary_short - 0.490_122_155_983_411_3).abs() < 1e-9,
            "secondary_short mismatch: {}",
            detailed.secondary_short
        );
        // 信任门（primary>=0.58 且 secondary>=0.50）未过：混合概率屏蔽为均匀分布。
        assert!((detailed.probs[0] - 0.5).abs() < 1e-9);
        assert!((detailed.probs[1] - 0.5).abs() < 1e-9);
    }

    #[test]
    fn model_rejects_setup_outside_training_filter() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let model = NeuralModel::from_file(path).unwrap();
        let mut outside = symbol();
        let slow = slow_bars(100);
        outside.candles_1h = slow.clone();
        outside.candles_15m = slow.clone();
        outside.candles_30m = slow.clone();
        outside.candles_4h = slow;
        assert!(build_features(&outside).is_ok());
        assert!(matches!(
            predict(&outside, &model),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn model_rejects_wrong_version() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let mut value: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        value["version"] = serde_json::json!("2.0.0");
        assert!(NeuralModel::from_json(&value.to_string()).is_err());
        let mut value: Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("model/nq_godkiller_sor.json"),
            )
            .unwrap(),
        )
        .unwrap();
        value["temperature"] = serde_json::json!(0.0);
        assert!(NeuralModel::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn missing_or_invalid_model_and_insufficient_features_fail_closed() {
        let missing =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/does-not-exist.json");
        assert!(NeuralModel::from_file(&missing).is_err());
        assert!(NeuralModel::from_json("not-json").is_err());
        assert!(NeuralModel::from_json("{}").is_err());

        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let model = NeuralModel::from_file(path).unwrap();
        let mut short = symbol();
        short.candles_1h.truncate(39);
        assert!(build_features(&short).is_err());
        assert!(model.forward_raw(&[0.0; FEATURE_COUNT - 1]).is_err());
        let mut bad = vec![0.0; FEATURE_COUNT];
        bad[0] = f64::NAN;
        assert!(model.forward_raw(&bad).is_err());
        let mut nan_bar = symbol();
        nan_bar.candles_15m.last_mut().unwrap().close = f64::NAN;
        assert!(build_features(&nan_bar).is_err());
    }

    #[test]
    fn model_rejects_malformed_architecture() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
        let mut value: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        value["layers"][0]["norm_weight"] = serde_json::json!([1.0, 2.0]);
        assert!(NeuralModel::from_json(&value.to_string()).is_err());
    }
}
