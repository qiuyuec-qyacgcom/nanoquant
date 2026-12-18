//! 横截面 rank 信号模型（nq-xs-rank-v1）本地接入。

use nanoquant_model_sdk::{Action, FeatureFrame, ModelError, Signal, SignalBatch};
use serde::Deserialize;

use crate::{meta, seq, MODEL_VERSION};

const JSON_CHANNEL_VERSION: u32 = 2;
const CONTEXT_VERSION: u32 = 2;

#[derive(Debug, Clone, Deserialize)]
pub struct MlPSeed {
    pub w0: Vec<f32>,
    pub b0: Vec<f32>,
    pub w1: Vec<f32>,
    pub b1: Vec<f32>,
    pub w2: Vec<f32>,
    pub b2: Vec<f32>,
    pub scale: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct XsRankArtifact {
    pub format: String,
    pub feature_dim: usize,
    pub x_mean: Vec<f32>,
    pub x_std: Vec<f32>,
    pub ridge_beta: Vec<f32>,
    pub ridge_scale: f32,
    pub mlp_hidden: usize,
    pub mlp_seeds: Vec<MlPSeed>,
    pub horizon_hours: i64,
    pub rank_frac: f64,
}

pub fn is_xs_rank_file(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.contains("nq-xs-rank-v1"))
        .unwrap_or(false)
}

impl XsRankArtifact {
    pub fn load(path: &std::path::Path) -> Result<Self, ModelError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| ModelError::internal(format!("读取权重文件失败: {error}")))?;
        let artifact: Self = serde_json::from_str(&text)
            .map_err(|error| ModelError::invalid_output(format!("xs-rank 权重 JSON 非法: {error}")))?;
        artifact.validate()?;
        Ok(artifact)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        if self.format != "nq-xs-rank-v1" {
            return Err(ModelError::invalid_output(format!(
                "xs-rank 格式不支持: {}",
                self.format
            )));
        }
        if self.feature_dim != 77 {
            return Err(ModelError::invalid_output("xs-rank feature_dim 必须为 77".to_string()));
        }
        if self.x_mean.len() != 77 || self.x_std.len() != 77 {
            return Err(ModelError::invalid_output("xs-rank 归一化长度非法".to_string()));
        }
        if self.ridge_beta.len() != 78 || self.mlp_seeds.is_empty() {
            return Err(ModelError::invalid_output("xs-rank 线性/MLP 权重长度非法".to_string()));
        }
        if self.rank_frac <= 0.0 || self.rank_frac >= 0.5 {
            return Err(ModelError::invalid_output("xs-rank rank_frac 非法".to_string()));
        }
        Ok(())
    }

    fn mlp_forward(&self, seed: &MlPSeed, x: &[f32]) -> f32 {
        let hidden = self.mlp_hidden;
        let d = x.len();
        let mut h1 = vec![0.0f32; hidden];
        for i in 0..hidden {
            let mut sum = seed.b0[i];
            for j in 0..d {
                sum += seed.w0[i * d + j] * x[j];
            }
            h1[i] = sum.max(0.0);
        }
        let mut h2 = vec![0.0f32; hidden / 2];
        for i in 0..hidden / 2 {
            let mut sum = seed.b1[i];
            for j in 0..hidden {
                sum += seed.w1[i * hidden + j] * h1[j];
            }
            h2[i] = sum.max(0.0);
        }
        let mut out = seed.b2[0];
        for j in 0..hidden / 2 {
            out += seed.w2[j] * h2[j];
        }
        out
    }

    fn predict_one(&self, x: &[f32]) -> f32 {
        let mut mlp_sum = 0.0f32;
        for seed in &self.mlp_seeds {
            let raw = self.mlp_forward(seed, x);
            mlp_sum += raw / seed.scale.max(1e-6);
        }
        let mlp = mlp_sum / self.mlp_seeds.len() as f32;
        let mut lin = self.ridge_beta[77];
        for j in 0..77 {
            lin += self.ridge_beta[j] * x[j];
        }
        let lin = lin / self.ridge_scale.max(1e-6);
        0.5 * mlp + 0.5 * lin
    }
}

pub fn evaluate_frame(
    frame: &FeatureFrame,
    artifact: &XsRankArtifact,
    params: &meta::MetaParams,
) -> Result<SignalBatch, ModelError> {
    let mut rows: Vec<(String, Vec<f32>, f64)> = Vec::new();
    for symbol in &frame.symbols {
        let Some(sequence) =
            seq::sequence_for_channel_version(&symbol.candles_1h, JSON_CHANNEL_VERSION)
        else {
            continue;
        };
        let Some(last) = sequence.last() else { continue };
        if last.len() < 63 {
            continue;
        }
        let ctx = seq::context_from_features(symbol, &frame.market, CONTEXT_VERSION);
        if ctx.len() < 14 {
            continue;
        }
        let mut feats = Vec::with_capacity(77);
        for value in last.iter().take(63) {
            feats.push(if value.is_finite() { *value } else { 0.0 });
        }
        for value in ctx.iter().take(14) {
            feats.push(if value.is_finite() { *value } else { 0.0 });
        }
        let atr = crate::indicators::atr_pct(&symbol.candles_1h, 14).unwrap_or(0.0);
        rows.push((symbol.symbol.clone(), feats, atr));
    }
    let n = rows.len();
    if n < 5 {
        return Ok(SignalBatch {
            as_of: frame.as_of,
            model_version: MODEL_VERSION.to_string(),
            signals: Vec::new(),
        });
    }
    // 逐时点横截面 zscore（对齐 Python cs_zscore）
    let mut means = vec![0.0f64; 77];
    let mut stds = vec![0.0f64; 77];
    for j in 0..77 {
        let mean = rows.iter().map(|(_, f, _)| f[j] as f64).sum::<f64>() / n as f64;
        let var = rows
            .iter()
            .map(|(_, f, _)| {
                let d = f[j] as f64 - mean;
                d * d
            })
            .sum::<f64>()
            / (n as f64).max(1.0);
        means[j] = mean;
        stds[j] = var.sqrt().max(1e-12);
    }
    let mut scored: Vec<(usize, Vec<f32>, f32)> = Vec::with_capacity(n);
    for (i, (_, raw, _)) in rows.iter().enumerate() {
        let mut z = vec![0.0f32; 77];
        for j in 0..77 {
            let cs = (raw[j] as f64 - means[j]) / stds[j];
            let scaled =
                (cs - artifact.x_mean[j] as f64) / (artifact.x_std[j] as f64).max(1e-6);
            z[j] = scaled.clamp(-5.0, 5.0) as f32;
        }
        let pred = artifact.predict_one(&z);
        scored.push((i, z, pred));
    }
    scored.sort_by(|a, b| a.2.total_cmp(&b.2));
    let k = ((n as f64 * artifact.rank_frac).ceil() as usize).clamp(1, n / 2);
    let mut signals = Vec::new();
    for (rank, (idx, _, pred)) in scored.iter().enumerate() {
        let action = if rank < k {
            Action::Short
        } else if rank + k >= n {
            Action::Long
        } else {
            continue;
        };
        let rp = if n > 1 { rank as f64 / (n - 1) as f64 } else { 0.5 };
        let conviction = ((rp - 0.5).abs() * 2.0).clamp(0.0, 1.0);
        let score = (0.5 + 0.5 * conviction).clamp(0.0, 1.0);
        let p_up = if action == Action::Long { rp } else { 1.0 - rp };
        let p_down = 1.0 - p_up;
        let symbol = &rows[*idx].0;
        let atr = rows[*idx].2;
        if atr <= 0.0 || !atr.is_finite() {
            continue;
        }
        signals.push(Signal {
            symbol: symbol.clone(),
            action,
            score,
            expected_edge_bps: (conviction * 50.0).max(1.0),
            horizon_bars: artifact.horizon_hours,
            max_hold_minutes: params.max_hold_minutes,
            direction_probs: [p_up, p_down, 0.0],
            direction_strength: meta::direction_strength(p_up, p_down),
            stop_atr_band: [params.stop_atr_multiple, params.stop_atr_multiple],
            factor_scores: vec![
                ("xs.raw".into(), (*pred).clamp(-1.0, 1.0) as f64),
                ("xs.rank_pct".into(), rp),
            ],
            plan_band: None,
        });
    }
    Ok(SignalBatch {
        as_of: frame.as_of,
        model_version: MODEL_VERSION.to_string(),
        signals,
    })
}


#[cfg(test)]
mod tests {
    #[test]
    fn loads_trained_xs_rank_artifact() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("weights.json");
        let artifact = crate::xs_rank::XsRankArtifact::load(&path).unwrap();
        assert_eq!(artifact.feature_dim, 77);
        assert!(!artifact.mlp_seeds.is_empty());
        assert_eq!(artifact.x_mean.len(), 77);
    }
}

