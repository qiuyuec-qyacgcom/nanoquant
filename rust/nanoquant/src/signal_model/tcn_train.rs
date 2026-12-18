//! 纯 Rust TCN 训练器：前向、反向、Adam 与权重导出。
//!
//! 训练用 f64，导出用 f32；前向结构与 `nq_qxqy::tcn` 保持一致。

use std::collections::BTreeMap;

use nq_qxqy::seq::{
    channel_names, CONTEXT_FEATURES, CONTEXT_NAMES, CONTEXT_VERSION, SEQ_LEN,
};
use nq_qxqy::weights::{
    Conv1dWeights, EncoderWeights, EnsembleMember, GateWeights, HeadWeights, LabelSpec, MlpWeights,
    NormWeights, ResidualBlockWeights, Weights, CONTEXT_HIDDEN, WEIGHTS_FORMAT,
};
use serde::Serialize;

use crate::signal_model::seq_dataset::{
    NormStats, SampleIndex, SeqDataset, LABEL_HORIZON_BARS, LABEL_STOP_ATR,
};

const ADAM_BETA1: f64 = 0.9;
const ADAM_BETA2: f64 = 0.999;
const ADAM_EPS: f64 = 1e-8;
const NUM_CLASSES: usize = 3;

#[derive(Debug, Clone)]
pub struct TrainConfig {
    pub hidden: usize,
    pub dilations: Vec<usize>,
    pub context_hidden: usize,
    pub epochs: usize,
    pub batch_size: usize,
    pub learning_rate: f64,
    pub l2: f64,
    pub seed: u64,
    pub patience: usize,
    pub val_ratio: f64,
    /// 族头数量：0 = 单头（默认），6 = 第二期族头（T7b）。
    pub family_count: usize,
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            hidden: 24,
            dilations: vec![1, 2, 4],
            context_hidden: 16,
            epochs: 40,
            batch_size: 128,
            learning_rate: 1e-3,
            l2: 1e-4,
            seed: 42,
            patience: 6,
            val_ratio: 0.15,
            family_count: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TrainReport {
    pub samples: usize,
    pub train_samples: usize,
    pub val_samples: usize,
    pub class_counts: [usize; 3],
    pub epochs_run: usize,
    pub best_epoch: usize,
    pub train_loss: f64,
    pub val_loss: f64,
    pub val_accuracy: f64,
    pub val_auc: f64,
    pub val_ece: f64,
    pub interval_ms: i64,
    pub hidden: usize,
    pub dilations: Vec<usize>,
    /// 集成成员数；单模型为 1。
    #[serde(default)]
    pub ensemble: usize,
    /// 各成员的独立指标（第 0 个通常是主导成员）。
    #[serde(default)]
    pub members_reports: Vec<TrainReport>,
}

pub struct Trained {
    pub(crate) model: TrainableModel,
    pub norm: NormStats,
    pub report: TrainReport,
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    fn uniform(&mut self, scale: f64) -> f64 {
        (self.next_f64() * 2.0 - 1.0) * scale
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }
}

#[derive(Clone)]
struct AdamState {
    m: Vec<f64>,
    v: Vec<f64>,
}

impl AdamState {
    fn new(len: usize) -> Self {
        Self {
            m: vec![0.0; len],
            v: vec![0.0; len],
        }
    }

    fn step(&mut self, values: &mut [f64], grads: &[f64], lr: f64, t: usize, l2: f64) {
        let bias1 = 1.0 - ADAM_BETA1.powi(t as i32);
        let bias2 = 1.0 - ADAM_BETA2.powi(t as i32);
        for index in 0..values.len() {
            let grad = grads[index] + l2 * values[index];
            self.m[index] = ADAM_BETA1 * self.m[index] + (1.0 - ADAM_BETA1) * grad;
            self.v[index] = ADAM_BETA2 * self.v[index] + (1.0 - ADAM_BETA2) * grad * grad;
            let m_hat = self.m[index] / bias1;
            let v_hat = self.v[index] / bias2;
            values[index] -= lr * m_hat / (v_hat.sqrt() + ADAM_EPS);
        }
    }
}

#[derive(Clone)]
struct ConvLayer {
    in_ch: usize,
    out_ch: usize,
    kernel: usize,
    dilation: usize,
    w: Vec<f64>,
    b: Vec<f64>,
    dw: Vec<f64>,
    db: Vec<f64>,
    adam_w: AdamState,
    adam_b: AdamState,
}

impl ConvLayer {
    fn new(in_ch: usize, out_ch: usize, kernel: usize, dilation: usize, rng: &mut Rng) -> Self {
        let fan_in = (in_ch * kernel).max(1) as f64;
        let scale = (2.0 / fan_in).sqrt();
        let weight: Vec<f64> = (0..out_ch * in_ch * kernel)
            .map(|_| rng.uniform(scale))
            .collect();
        let bias = vec![0.0; out_ch];
        Self {
            in_ch,
            out_ch,
            kernel,
            dilation,
            adam_w: AdamState::new(weight.len()),
            adam_b: AdamState::new(bias.len()),
            dw: vec![0.0; weight.len()],
            db: vec![0.0; bias.len()],
            w: weight,
            b: bias,
        }
    }

    fn forward(&self, input: &[Vec<f64>]) -> Vec<Vec<f64>> {
        let time = input.len();
        let mut output = vec![vec![0.0; self.out_ch]; time];
        for t in 0..time {
            for out in 0..self.out_ch {
                let mut sum = self.b[out];
                for k in 0..self.kernel {
                    let lag = (self.kernel - 1 - k) * self.dilation;
                    if t < lag {
                        continue;
                    }
                    for (ic, value) in input[t - lag].iter().enumerate().take(self.in_ch) {
                        let index = (out * self.in_ch + ic) * self.kernel + k;
                        sum += *value * self.w[index];
                    }
                }
                output[t][out] = sum;
            }
        }
        output
    }

    fn backward(&mut self, input: &[Vec<f64>], dy: &[Vec<f64>]) -> Vec<Vec<f64>> {
        let time = input.len();
        let mut dx = vec![vec![0.0; self.in_ch]; time];
        for t in 0..time {
            for out in 0..self.out_ch {
                let grad = dy[t][out];
                self.db[out] += grad;
                for ic in 0..self.in_ch {
                    for k in 0..self.kernel {
                        let lag = (self.kernel - 1 - k) * self.dilation;
                        if t >= lag {
                            let index = (out * self.in_ch + ic) * self.kernel + k;
                            self.dw[index] += grad * input[t - lag][ic];
                            dx[t - lag][ic] += grad * self.w[index];
                        }
                    }
                }
            }
        }
        dx
    }

    fn zero_grad(&mut self) {
        self.dw.iter_mut().for_each(|value| *value = 0.0);
        self.db.iter_mut().for_each(|value| *value = 0.0);
    }

    fn scale_grads(&mut self, scale: f64) {
        self.dw.iter_mut().for_each(|value| *value *= scale);
        self.db.iter_mut().for_each(|value| *value *= scale);
    }

    fn adam_step(&mut self, lr: f64, t: usize, l2: f64) {
        self.adam_w.step(&mut self.w, &self.dw, lr, t, l2);
        self.adam_b.step(&mut self.b, &self.db, lr, t, 0.0);
    }
}

#[derive(Clone)]
struct DenseLayer {
    in_dim: usize,
    out_dim: usize,
    w: Vec<f64>,
    b: Vec<f64>,
    dw: Vec<f64>,
    db: Vec<f64>,
    adam_w: AdamState,
    adam_b: AdamState,
}

impl DenseLayer {
    fn new(in_dim: usize, out_dim: usize, rng: &mut Rng) -> Self {
        let scale = (2.0 / in_dim.max(1) as f64).sqrt();
        let weight: Vec<f64> = (0..out_dim * in_dim).map(|_| rng.uniform(scale)).collect();
        let bias = vec![0.0; out_dim];
        Self {
            in_dim,
            out_dim,
            adam_w: AdamState::new(weight.len()),
            adam_b: AdamState::new(bias.len()),
            dw: vec![0.0; weight.len()],
            db: vec![0.0; bias.len()],
            w: weight,
            b: bias,
        }
    }

    fn forward(&self, input: &[f64]) -> Vec<f64> {
        let mut output = vec![0.0; self.out_dim];
        for out in 0..self.out_dim {
            let mut sum = self.b[out];
            for index in 0..self.in_dim {
                sum += input[index] * self.w[out * self.in_dim + index];
            }
            output[out] = sum;
        }
        output
    }

    fn backward(&mut self, input: &[f64], dy: &[f64]) -> Vec<f64> {
        let mut dx = vec![0.0; self.in_dim];
        for out in 0..self.out_dim {
            let grad = dy[out];
            self.db[out] += grad;
            for index in 0..self.in_dim {
                let position = out * self.in_dim + index;
                self.dw[position] += grad * input[index];
                dx[index] += grad * self.w[position];
            }
        }
        dx
    }

    fn zero_grad(&mut self) {
        self.dw.iter_mut().for_each(|value| *value = 0.0);
        self.db.iter_mut().for_each(|value| *value = 0.0);
    }

    fn scale_grads(&mut self, scale: f64) {
        self.dw.iter_mut().for_each(|value| *value *= scale);
        self.db.iter_mut().for_each(|value| *value *= scale);
    }

    fn adam_step(&mut self, lr: f64, t: usize, l2: f64) {
        self.adam_w.step(&mut self.w, &self.dw, lr, t, l2);
        self.adam_b.step(&mut self.b, &self.db, lr, t, 0.0);
    }
}

struct Cache {
    input: Vec<Vec<f64>>,
    conv_in_act: Vec<Vec<f64>>,
    block_inputs: Vec<Vec<Vec<f64>>>,
    block_acts: Vec<Vec<Vec<f64>>>,
    context_input: Vec<f64>,
    context_hidden: Vec<f64>,
    head_input: Vec<f64>,
    probs: Vec<f64>,
    /// 族头概率（family_count 个，每个 3 类）；单头模式为空。
    family_probs: Vec<Vec<f64>>,
}

#[derive(Clone)]
pub(crate) struct TrainableModel {
    conv_in: ConvLayer,
    blocks: Vec<ConvLayer>,
    context1: DenseLayer,
    context2: DenseLayer,
    head: DenseLayer,
    /// 第二期族头（T7b）；与 `head` 共享同一个编码器与 head_input。
    heads: Vec<DenseLayer>,
    hidden: usize,
    channel_version: u32,
}

impl TrainableModel {
    fn new(config: &TrainConfig, channel_version: u32, channel_dim: usize, rng: &mut Rng) -> Self {
        let conv_in = ConvLayer::new(channel_dim, config.hidden, 1, 1, rng);
        let blocks = config
            .dilations
            .iter()
            .map(|dilation| ConvLayer::new(config.hidden, config.hidden, 3, *dilation, rng))
            .collect();
        let context1 = DenseLayer::new(CONTEXT_FEATURES, config.context_hidden, rng);
        let context2 = DenseLayer::new(config.context_hidden, CONTEXT_HIDDEN, rng);
        let head = DenseLayer::new(config.hidden * 2 + CONTEXT_HIDDEN, NUM_CLASSES, rng);
        let heads = (0..config.family_count)
            .map(|_| DenseLayer::new(config.hidden * 2 + CONTEXT_HIDDEN, NUM_CLASSES, rng))
            .collect();
        Self {
            conv_in,
            blocks,
            context1,
            context2,
            head,
            heads,
            hidden: config.hidden,
            channel_version,
        }
    }

    fn forward(&self, input: &[Vec<f64>], context: &[f64]) -> Cache {
        let mut activated = self.conv_in.forward(input);
        relu_in_place(&mut activated);
        let conv_in_act = activated.clone();
        let mut hidden = activated;
        let mut block_inputs = Vec::with_capacity(self.blocks.len());
        let mut block_acts = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            block_inputs.push(hidden.clone());
            let mut branch = block.forward(&hidden);
            relu_in_place(&mut branch);
            block_acts.push(branch.clone());
            for (row, extra) in hidden.iter_mut().zip(branch.iter()) {
                for (value, delta) in row.iter_mut().zip(extra.iter()) {
                    *value += *delta;
                }
            }
        }
        let channels = hidden[0].len();
        let mut pooled = vec![0.0; channels * 2];
        for row in &hidden {
            for (index, value) in row.iter().enumerate() {
                pooled[index] += *value;
            }
        }
        let scale = 1.0 / hidden.len().max(1) as f64;
        for value in pooled.iter_mut().take(channels) {
            *value *= scale;
        }
        if let Some(last) = hidden.last() {
            pooled[channels..].copy_from_slice(last);
        }
        let mut context_hidden = self.context1.forward(context);
        relu_in_place_vec(&mut context_hidden);
        let context_out = self.context2.forward(&context_hidden);
        let mut head_input = Vec::with_capacity(pooled.len() + context_out.len());
        head_input.extend_from_slice(&pooled);
        head_input.extend_from_slice(&context_out);
        let logits = self.head.forward(&head_input);
        let probs = softmax(&logits);
        let family_probs: Vec<Vec<f64>> = self
            .heads
            .iter()
            .map(|head| softmax(&head.forward(&head_input)))
            .collect();
        Cache {
            input: input.to_vec(),
            conv_in_act,
            block_inputs,
            block_acts,
            context_input: context.to_vec(),
            context_hidden,
            head_input,
            probs,
            family_probs,
        }
    }

    fn backward(&mut self, cache: &Cache, label: usize, weight: f64) {
        let mut dlogits = cache.probs.clone();
        dlogits[label] -= 1.0;
        for value in dlogits.iter_mut() {
            *value *= weight;
        }
        let dhead = self.head.backward(&cache.head_input, &dlogits);
        self.backward_from_head_gradient(cache, &dhead);
    }

    /// 族头反传：每个头用自己的样本权重，梯度在 head_input 与共享编码器上累加。
    fn backward_families(&mut self, cache: &Cache, label: usize, family_weights: &[f64]) {
        let mut dhead = vec![0.0; self.head.in_dim];
        for (index, head) in self.heads.iter_mut().enumerate() {
            let weight = family_weights.get(index).copied().unwrap_or(0.0);
            if weight <= 0.0 || index >= cache.family_probs.len() {
                continue;
            }
            let mut dlogits = cache.family_probs[index].clone();
            dlogits[label] -= 1.0;
            for value in dlogits.iter_mut() {
                *value *= weight;
            }
            let gradient = head.backward(&cache.head_input, &dlogits);
            for (slot, value) in dhead.iter_mut().zip(gradient) {
                *slot += value;
            }
        }
        self.backward_from_head_gradient(cache, &dhead);
    }

    fn backward_from_head_gradient(&mut self, cache: &Cache, dhead: &[f64]) {
        let pooled_len = self.hidden * 2;
        let d_pooled = &dhead[..pooled_len];
        let d_context_out = &dhead[pooled_len..];
        let mut d_context_hidden = self.context2.backward(&cache.context_hidden, d_context_out);
        for (index, value) in d_context_hidden.iter_mut().enumerate() {
            if cache.context_hidden[index] <= 0.0 {
                *value = 0.0;
            }
        }
        let _ = self
            .context1
            .backward(&cache.context_input, &d_context_hidden);

        let time = cache.input.len();
        let mut dx = vec![vec![0.0; self.hidden]; time];
        for row in dx.iter_mut().take(time) {
            for (channel, value) in row.iter_mut().enumerate() {
                *value += d_pooled[channel] / time.max(1) as f64;
            }
        }
        if let Some(last) = dx.get_mut(time.saturating_sub(1)) {
            for channel in 0..self.hidden {
                last[channel] += d_pooled[self.hidden + channel];
            }
        }
        for index in (0..self.blocks.len()).rev() {
            let mut d_branch = dx.clone();
            for (t, row) in d_branch.iter_mut().enumerate() {
                for (channel, value) in row.iter_mut().enumerate() {
                    if cache.block_acts[index][t][channel] <= 0.0 {
                        *value = 0.0;
                    }
                }
            }
            let d_conv = self.blocks[index].backward(&cache.block_inputs[index], &d_branch);
            for (row, extra) in dx.iter_mut().zip(d_conv.iter()) {
                for (value, delta) in row.iter_mut().zip(extra.iter()) {
                    *value += *delta;
                }
            }
        }
        let mut d_act = dx;
        for (t, row) in d_act.iter_mut().enumerate() {
            for (channel, value) in row.iter_mut().enumerate() {
                if cache.conv_in_act[t][channel] <= 0.0 {
                    *value = 0.0;
                }
            }
        }
        let _ = self.conv_in.backward(&cache.input, &d_act);
    }

    fn zero_grad(&mut self) {
        self.conv_in.zero_grad();
        for block in &mut self.blocks {
            block.zero_grad();
        }
        self.context1.zero_grad();
        self.context2.zero_grad();
        self.head.zero_grad();
        for head in &mut self.heads {
            head.zero_grad();
        }
    }

    fn scale_grads(&mut self, scale: f64) {
        self.conv_in.scale_grads(scale);
        for block in &mut self.blocks {
            block.scale_grads(scale);
        }
        self.context1.scale_grads(scale);
        self.context2.scale_grads(scale);
        self.head.scale_grads(scale);
        for head in &mut self.heads {
            head.scale_grads(scale);
        }
    }

    fn adam_step(&mut self, lr: f64, t: usize, l2: f64) {
        self.conv_in.adam_step(lr, t, l2);
        for block in &mut self.blocks {
            block.adam_step(lr, t, l2);
        }
        self.context1.adam_step(lr, t, l2);
        self.context2.adam_step(lr, t, l2);
        self.head.adam_step(lr, t, l2);
    }

    pub(crate) fn to_weights(
        &self,
        norm: &NormStats,
        interval_ms: i64,
        threshold: f32,
    ) -> Result<Weights, String> {
        let conv_in = to_conv(&self.conv_in);
        let blocks = self
            .blocks
            .iter()
            .map(|block| ResidualBlockWeights {
                conv: to_conv(block),
            })
            .collect();
        let context_mlp = MlpWeights {
            in_dim: CONTEXT_FEATURES,
            hidden_dim: self.context1.out_dim,
            out_dim: CONTEXT_HIDDEN,
            w1: to_f32(&self.context1.w),
            b1: to_f32(&self.context1.b),
            w2: to_f32(&self.context2.w),
            b2: to_f32(&self.context2.b),
        };
        let head = HeadWeights {
            in_dim: self.head.in_dim,
            out_dim: NUM_CLASSES,
            w: to_f32(&self.head.w),
            b: to_f32(&self.head.b),
        };
        let weights = Weights {
            format: WEIGHTS_FORMAT.into(),
            channel_version: self.channel_version,
            context_version: CONTEXT_VERSION,
            // Rust 训练器只产出旧路径权重；统一路径的证据分支由 GPU 训练器导出。
            evidence: None,
            interval_ms,
            seq_len: SEQ_LEN,
            seq_channels: channel_names(self.channel_version)
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            context_features: CONTEXT_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            label: LabelSpec {
                stop_atr: LABEL_STOP_ATR as f32,
                horizon_bars: LABEL_HORIZON_BARS,
                interval_ms,
                version: 1,
            },
            norm: NormWeights {
                seq_mean: norm.seq_mean.clone(),
                seq_std: norm.seq_std.clone(),
                context_mean: norm.context_mean.clone(),
                context_std: norm.context_std.clone(),
                context_median: norm.context_median.clone(),
                clip: norm.clip,
            },
            encoder: EncoderWeights {
                conv_in,
                blocks,
                pooled_dim: self.hidden * 2,
            },
            context_mlp,
            head,
            return_head: None,
            calibration: None,
            heads: BTreeMap::new(),
            gate: None,
            members: Vec::new(),
            class_scale: None,
            class_bias: None,
            temperature: 1.0,
            threshold,
        };
        weights
            .validate()
            .map_err(|error| format!("导出的权重非法: {error}"))?;
        Ok(weights)
    }

    /// 导出为集成成员（同一套编码器/上下文/头，附带种子与 dilation 供审计）。
    pub(crate) fn to_member(&self, seed: u64, dilations: Vec<usize>) -> EnsembleMember {
        let context_mlp = MlpWeights {
            in_dim: CONTEXT_FEATURES,
            hidden_dim: self.context1.out_dim,
            out_dim: CONTEXT_HIDDEN,
            w1: to_f32(&self.context1.w),
            b1: to_f32(&self.context1.b),
            w2: to_f32(&self.context2.w),
            b2: to_f32(&self.context2.b),
        };
        EnsembleMember {
            seed,
            dilations,
            encoder: EncoderWeights {
                conv_in: to_conv(&self.conv_in),
                blocks: self
                    .blocks
                    .iter()
                    .map(|block| ResidualBlockWeights {
                        conv: to_conv(block),
                    })
                    .collect(),
                pooled_dim: self.hidden * 2,
            },
            context_mlp,
            head: HeadWeights {
                in_dim: self.head.in_dim,
                out_dim: NUM_CLASSES,
                w: to_f32(&self.head.w),
                b: to_f32(&self.head.b),
            },
            return_head: None,
            temperature: 1.0,
        }
    }
}

fn to_conv(layer: &ConvLayer) -> Conv1dWeights {
    Conv1dWeights {
        in_channels: layer.in_ch,
        out_channels: layer.out_ch,
        kernel: layer.kernel,
        dilation: layer.dilation,
        weight: to_f32(&layer.w),
        bias: to_f32(&layer.b),
    }
}

fn to_f32(values: &[f64]) -> Vec<f32> {
    values.iter().map(|value| *value as f32).collect()
}

fn relu_in_place(values: &mut [Vec<f64>]) {
    for row in values {
        for value in row {
            if *value < 0.0 {
                *value = 0.0;
            }
        }
    }
}

fn relu_in_place_vec(values: &mut [f64]) {
    for value in values {
        if *value < 0.0 {
            *value = 0.0;
        }
    }
}

fn softmax(logits: &[f64]) -> Vec<f64> {
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exp: Vec<f64> = logits.iter().map(|value| (value - max).exp()).collect();
    let sum: f64 = exp.iter().sum();
    if !sum.is_finite() || sum <= 0.0 {
        return vec![1.0 / logits.len().max(1) as f64; logits.len()];
    }
    for value in exp.iter_mut() {
        *value /= sum;
    }
    exp
}

fn normalize_sample(
    window: &[Vec<f32>],
    context: &[f32; CONTEXT_FEATURES],
    norm: &NormStats,
) -> (Vec<Vec<f64>>, Vec<f64>) {
    let mut seq = Vec::with_capacity(window.len());
    for row in window {
        let mut out = vec![0.0; row.len()];
        for feature in 0..row.len() {
            let value = if row[feature].is_finite() {
                row[feature]
            } else {
                norm.seq_mean[feature]
            };
            let std = norm.seq_std[feature].max(1e-6);
            out[feature] =
                (((value - norm.seq_mean[feature]) / std).clamp(-norm.clip, norm.clip)) as f64;
        }
        seq.push(out);
    }
    let mut ctx = vec![0.0; CONTEXT_FEATURES];
    for feature in 0..CONTEXT_FEATURES {
        let value = if context[feature].is_finite() {
            context[feature]
        } else {
            norm.context_median[feature]
        };
        let std = norm.context_std[feature].max(1e-6);
        ctx[feature] =
            (((value - norm.context_mean[feature]) / std).clamp(-norm.clip, norm.clip)) as f64;
    }
    (seq, ctx)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Eval {
    pub(crate) loss: f64,
    pub(crate) accuracy: f64,
    pub(crate) auc: f64,
    pub(crate) ece: f64,
}

/// 与训练内部一致的时间序切分：前 85% 训练、后 15% 验证。
pub(crate) fn split_indices(
    dataset: &SeqDataset,
    val_ratio: f64,
) -> (Vec<SampleIndex>, Vec<SampleIndex>) {
    let mut indices = dataset.indices.clone();
    indices.sort_by_key(|index| index.ts);
    let split = ((indices.len() as f64) * (1.0 - val_ratio)).round() as usize;
    let split = split.clamp(1, indices.len() - 1);
    let validation = indices.split_off(split);
    (indices, validation)
}

pub(crate) fn class_weights_for(
    dataset: &SeqDataset,
    indices: &[SampleIndex],
) -> [f64; NUM_CLASSES] {
    class_weights(dataset, indices)
}

/// 集成评估：对各成员的概率取平均后再算 AUC/ECE/准确率。
pub(crate) fn evaluate_ensemble(
    members: &[&Trained],
    dataset: &SeqDataset,
    indices: &[SampleIndex],
    weights: &[f64; NUM_CLASSES],
) -> Eval {
    if members.is_empty() || indices.is_empty() {
        return Eval::default();
    }
    let norm = &members[0].norm;
    let scale = 1.0 / members.len() as f64;
    let mut loss = 0.0;
    let mut correct = 0usize;
    let mut scores: Vec<Vec<(f64, bool)>> = vec![Vec::new(); NUM_CLASSES];
    let mut bins = vec![(0usize, 0usize, 0.0f64); 10];
    for index in indices {
        let (window, context, label) = dataset.sample(*index);
        let (window, context) = normalize_sample(window, context, norm);
        let mut probs = [0.0f64; NUM_CLASSES];
        for member in members {
            let cache = member.model.forward(&window, &context);
            for (slot, value) in probs.iter_mut().zip(cache.probs.iter()) {
                *slot += *value * scale;
            }
        }
        let label = label as usize;
        loss += -weights[label] * probs[label].max(1e-9).ln();
        let (predicted, confidence) = probs.iter().enumerate().fold(
            (0usize, f64::NEG_INFINITY),
            |best, (class, value)| {
                if *value > best.1 {
                    (class, *value)
                } else {
                    best
                }
            },
        );
        if predicted == label {
            correct += 1;
        }
        for (class, value) in probs.iter().enumerate() {
            scores[class].push((*value, class == label));
        }
        let bin = ((confidence * 10.0) as usize).min(9);
        bins[bin].0 += 1;
        if predicted == label {
            bins[bin].1 += 1;
        }
        bins[bin].2 += confidence;
    }
    let count = indices.len() as f64;
    let (auc, ece) = auc_and_ece(&scores, &bins, count);
    Eval {
        loss: loss / count,
        accuracy: correct as f64 / count,
        auc,
        ece,
    }
}

fn class_weights(dataset: &SeqDataset, indices: &[SampleIndex]) -> [f64; NUM_CLASSES] {
    let mut counts = [0usize; NUM_CLASSES];
    for index in indices {
        let label = dataset.labels[index.symbol][index.end].unwrap_or(2) as usize;
        if label < NUM_CLASSES {
            counts[label] += 1;
        }
    }
    let total: usize = counts.iter().sum();
    let mut weights = [1.0; NUM_CLASSES];
    if total > 0 {
        for class in 0..NUM_CLASSES {
            weights[class] = total as f64 / (NUM_CLASSES as f64 * counts[class].max(1) as f64);
        }
    }
    weights
}

fn evaluate(
    model: &TrainableModel,
    dataset: &SeqDataset,
    indices: &[SampleIndex],
    norm: &NormStats,
    weights: &[f64; NUM_CLASSES],
) -> Eval {
    if indices.is_empty() {
        return Eval::default();
    }
    let mut loss = 0.0;
    let mut correct = 0usize;
    let mut scores: Vec<Vec<(f64, bool)>> = vec![Vec::new(); NUM_CLASSES];
    let mut bins = vec![(0usize, 0usize, 0.0f64); 10];
    for index in indices {
        let (window, context, label) = dataset.sample(*index);
        let (window, context) = normalize_sample(window, context, norm);
        let cache = model.forward(&window, &context);
        let label = label as usize;
        loss += -weights[label] * cache.probs[label].max(1e-9).ln();
        let (predicted, confidence) = cache.probs.iter().enumerate().fold(
            (0usize, f64::NEG_INFINITY),
            |best, (class, value)| {
                if *value > best.1 {
                    (class, *value)
                } else {
                    best
                }
            },
        );
        if predicted == label {
            correct += 1;
        }
        for (class, value) in cache.probs.iter().enumerate() {
            scores[class].push((*value, class == label));
        }
        let bin = ((confidence * 10.0) as usize).min(9);
        bins[bin].0 += 1;
        if predicted == label {
            bins[bin].1 += 1;
        }
        bins[bin].2 += confidence;
    }
    let count = indices.len() as f64;
    let (auc, ece) = auc_and_ece(&scores, &bins, count);
    Eval {
        loss: loss / count,
        accuracy: correct as f64 / count,
        auc,
        ece,
    }
}

/// AUC 与校准误差：单模型与集成模型共用同一口径。
fn auc_and_ece(scores: &[Vec<(f64, bool)>], bins: &[(usize, usize, f64)], count: f64) -> (f64, f64) {
    let mut auc_sum = 0.0;
    let mut auc_count = 0usize;
    for class_scores in scores.iter().take(NUM_CLASSES) {
        if let Some(value) = auc_binary(class_scores) {
            auc_sum += value;
            auc_count += 1;
        }
    }
    let mut ece = 0.0;
    for (bin_count, bin_correct, bin_confidence) in bins {
        if *bin_count > 0 {
            let accuracy = *bin_correct as f64 / *bin_count as f64;
            let confidence = *bin_confidence / *bin_count as f64;
            ece += (*bin_count as f64 / count) * (accuracy - confidence).abs();
        }
    }
    let auc = if auc_count > 0 {
        auc_sum / auc_count as f64
    } else {
        0.0
    };
    (auc, ece)
}
fn auc_binary(scores: &[(f64, bool)]) -> Option<f64> {
    let positives = scores.iter().filter(|(_, positive)| *positive).count();
    let negatives = scores.len() - positives;
    if positives == 0 || negatives == 0 {
        return None;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut rank_sum = 0.0;
    for (index, (_, positive)) in sorted.iter().enumerate() {
        if *positive {
            rank_sum += (index + 1) as f64;
        }
    }
    let auc =
        (rank_sum - (positives * (positives + 1)) as f64 / 2.0) / (positives * negatives) as f64;
    Some(auc.clamp(0.0, 1.0))
}

fn shuffle(values: &mut [usize], rng: &mut Rng) {
    for index in (1..values.len()).rev() {
        let swap = rng.below(index + 1);
        values.swap(index, swap);
    }
}

pub fn train(dataset: &SeqDataset, config: &TrainConfig) -> Result<Trained, String> {
    if dataset.indices.len() < 32 {
        return Err(format!(
            "样本不足：{} 条，至少需要 32 条",
            dataset.indices.len()
        ));
    }
    let norm = dataset.norm_stats();
    let mut rng = Rng::new(config.seed);
    let mut model = TrainableModel::new(
        config,
        dataset.channel_version,
        dataset.channel_dim,
        &mut rng,
    );
    let (train_indices, val_indices) = split_indices(dataset, config.val_ratio);
    let weights = class_weights(dataset, &train_indices);

    let mut best = model.clone();
    let mut best_loss = f64::INFINITY;
    let mut best_epoch = 0usize;
    let mut train_loss = 0.0;
    let mut stale = 0usize;
    let mut epochs_run = 0usize;

    for epoch in 0..config.epochs {
        epochs_run = epoch + 1;
        let mut order: Vec<usize> = (0..train_indices.len()).collect();
        shuffle(&mut order, &mut rng);
        let mut epoch_loss = 0.0;
        let mut batches = 0usize;
        for batch in order.chunks(config.batch_size.max(1)) {
            model.zero_grad();
            let mut loss = 0.0;
            for position in batch {
                let index = train_indices[*position];
                let (window, context, label) = dataset.sample(index);
                let (window, context) = normalize_sample(window, context, &norm);
                let cache = model.forward(&window, &context);
                let label = label as usize;
                let weight = weights[label];
                loss += -weight * cache.probs[label].max(1e-9).ln();
                model.backward(&cache, label, weight);
            }
            let count = batch.len() as f64;
            model.scale_grads(1.0 / count);
            model.adam_step(config.learning_rate, epoch + 1, config.l2);
            epoch_loss += loss / count;
            batches += 1;
        }
        train_loss = if batches > 0 {
            epoch_loss / batches as f64
        } else {
            0.0
        };
        let val = evaluate(&model, dataset, &val_indices, &norm, &weights);
        if val.loss < best_loss - 1e-6 {
            best_loss = val.loss;
            best_epoch = epoch + 1;
            best = model.clone();
            stale = 0;
        } else {
            stale += 1;
        }
        if stale >= config.patience {
            break;
        }
    }

    let val = evaluate(&best, dataset, &val_indices, &norm, &weights);
    let report = TrainReport {
        samples: dataset.indices.len(),
        train_samples: train_indices.len(),
        val_samples: val_indices.len(),
        class_counts: dataset.class_counts(),
        epochs_run,
        best_epoch,
        train_loss,
        val_loss: val.loss,
        val_accuracy: val.accuracy,
        val_auc: val.auc,
        val_ece: val.ece,
        interval_ms: dataset.interval_ms,
        hidden: config.hidden,
        dilations: config.dilations.clone(),
        ensemble: 1,
        members_reports: Vec::new(),
    };
    Ok(Trained {
        model: best,
        norm,
        report,
    })
}

// ---------------------------------------------------------------------------
// 第二期族头与门控（T7b）
// ---------------------------------------------------------------------------

/// 族头数量，与 `nq_qxqy::weights::FAMILY_ORDER` 一致。
const FAMILY_COUNT: usize = 6;

/// 族权重键：`(symbol_index, bar_close_ts)`，与 `families.bin` 落盘格式一致。
pub type FamilyWeightMap = std::collections::HashMap<(usize, i64), [f64; FAMILY_COUNT]>;

pub struct TrainedFamilies {
    pub model: TrainableModel,
    pub norm: NormStats,
    pub report: TrainReport,
    pub family_reports: Vec<FamilyHeadReport>,
    pub gate: GateFit,
}

pub struct GateFit {
    pub weights: GateWeights,
    pub validation_loss: f64,
    pub validation_accuracy: f64,
}

/// 门控网络：`Linear(in→hidden) → ReLU → Linear(hidden→out)`，与推理侧 `gate_forward` 对齐。
struct GateMlp {
    in_dim: usize,
    hidden: usize,
    out: usize,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
    dw1: Vec<f64>,
    db1: Vec<f64>,
    dw2: Vec<f64>,
    db2: Vec<f64>,
    adam_w1: AdamState,
    adam_b1: AdamState,
    adam_w2: AdamState,
    adam_b2: AdamState,
}

impl GateMlp {
    fn new(in_dim: usize, hidden: usize, out: usize, rng: &mut Rng) -> Self {
        let scale1 = (2.0 / in_dim.max(1) as f64).sqrt();
        let scale2 = (2.0 / hidden.max(1) as f64).sqrt();
        let w1: Vec<f64> = (0..hidden * in_dim).map(|_| rng.uniform(scale1)).collect();
        let w2: Vec<f64> = (0..out * hidden).map(|_| rng.uniform(scale2)).collect();
        Self {
            in_dim,
            hidden,
            out,
            adam_w1: AdamState::new(w1.len()),
            adam_b1: AdamState::new(hidden),
            adam_w2: AdamState::new(w2.len()),
            adam_b2: AdamState::new(out),
            dw1: vec![0.0; w1.len()],
            db1: vec![0.0; hidden],
            dw2: vec![0.0; w2.len()],
            db2: vec![0.0; out],
            w1,
            b1: vec![0.0; hidden],
            w2,
            b2: vec![0.0; out],
        }
    }

    fn forward(&self, input: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let mut hidden = vec![0.0f64; self.hidden];
        for out in 0..self.hidden {
            let mut sum = self.b1[out];
            for index in 0..self.in_dim {
                sum += input[index] * self.w1[out * self.in_dim + index];
            }
            hidden[out] = sum.max(0.0);
        }
        let mut logits = vec![0.0f64; self.out];
        for out in 0..self.out {
            let mut sum = self.b2[out];
            for index in 0..self.hidden {
                sum += hidden[index] * self.w2[out * self.hidden + index];
            }
            logits[out] = sum;
        }
        (logits, hidden)
    }

    fn backward(&mut self, input: &[f64], hidden: &[f64], dz: &[f64]) {
        let mut dh = vec![0.0f64; self.hidden];
        for out in 0..self.out {
            let grad = dz[out];
            self.db2[out] += grad;
            for index in 0..self.hidden {
                let position = out * self.hidden + index;
                self.dw2[position] += grad * hidden[index];
                dh[index] += grad * self.w2[position];
            }
        }
        for index in 0..self.hidden {
            if hidden[index] <= 0.0 {
                dh[index] = 0.0;
            }
        }
        for out in 0..self.hidden {
            let grad = dh[out];
            self.db1[out] += grad;
            for index in 0..self.in_dim {
                self.dw1[out * self.in_dim + index] += grad * input[index];
            }
        }
    }

    fn zero_grad(&mut self) {
        self.dw1.iter_mut().for_each(|value| *value = 0.0);
        self.db1.iter_mut().for_each(|value| *value = 0.0);
        self.dw2.iter_mut().for_each(|value| *value = 0.0);
        self.db2.iter_mut().for_each(|value| *value = 0.0);
    }

    fn scale_grads(&mut self, scale: f64) {
        self.dw1.iter_mut().for_each(|value| *value *= scale);
        self.db1.iter_mut().for_each(|value| *value *= scale);
        self.dw2.iter_mut().for_each(|value| *value *= scale);
        self.db2.iter_mut().for_each(|value| *value *= scale);
    }

    fn step(&mut self, lr: f64, t: usize, l2: f64) {
        self.adam_w1.step(&mut self.w1, &self.dw1, lr, t, l2);
        self.adam_b1.step(&mut self.b1, &self.db1, lr, t, 0.0);
        self.adam_w2.step(&mut self.w2, &self.dw2, lr, t, l2);
        self.adam_b2.step(&mut self.b2, &self.db2, lr, t, 0.0);
    }

    fn to_weights(&self) -> GateWeights {
        GateWeights {
            in_dim: self.in_dim,
            hidden_dim: self.hidden,
            out_dim: self.out,
            w1: to_f32(&self.w1),
            b1: to_f32(&self.b1),
            w2: to_f32(&self.w2),
            b2: to_f32(&self.b2),
        }
    }
}

/// 在验证折上拟合门控：输入 `[标准化上下文, 6 族最大概率]`，输出 6 族权重。
///
/// 目标是合成概率 `P = Σ w_f · P_f` 的交叉熵最小。门控参数很少（6×20 + 6 + 6×6 + 6），
/// 过拟合风险低，因此固定轮数、不做早停。
fn fit_gate(
    model: &TrainableModel,
    dataset: &SeqDataset,
    indices: &[SampleIndex],
    norm: &NormStats,
) -> Result<GateFit, String> {
    if indices.is_empty() {
        return Err("门控拟合需要非空验证集".into());
    }
    let input_dim = CONTEXT_FEATURES + FAMILY_COUNT;
    let mut rng = Rng::new(17);
    let mut gate = GateMlp::new(input_dim, FAMILY_COUNT, FAMILY_COUNT, &mut rng);

    let mut inputs: Vec<Vec<f64>> = Vec::with_capacity(indices.len());
    let mut family_probs: Vec<Vec<Vec<f64>>> = Vec::with_capacity(indices.len());
    let mut labels: Vec<usize> = Vec::with_capacity(indices.len());
    for sample in indices {
        let (window, context, label) = dataset.sample(*sample);
        let (window, context) = normalize_sample(window, context, norm);
        let cache = model.forward(&window, &context);
        let max_probs: Vec<f64> = cache
            .family_probs
            .iter()
            .map(|probs| probs.iter().copied().fold(f64::NEG_INFINITY, f64::max))
            .collect();
        let mut input = context.clone();
        input.extend(max_probs);
        inputs.push(input);
        family_probs.push(cache.family_probs.clone());
        labels.push(label as usize);
    }

    let epochs = 300usize;
    let learning_rate = 0.05;
    for epoch in 0..epochs {
        gate.zero_grad();
        for (row, input) in inputs.iter().enumerate() {
            let label = labels[row];
            let probs = &family_probs[row];
            let (logits, hidden) = gate.forward(input);
            let weights = softmax(&logits);
            let mut mixed = [0.0f64; NUM_CLASSES];
            for (family, weight) in weights.iter().enumerate() {
                for (class, value) in probs[family].iter().enumerate() {
                    mixed[class] += weight * value;
                }
            }
            let mixed_label = mixed[label].max(1e-9);
            let mut dweights = [0.0f64; FAMILY_COUNT];
            for family in 0..FAMILY_COUNT {
                dweights[family] = -probs[family][label] / mixed_label;
            }
            let dot: f64 = weights
                .iter()
                .zip(dweights.iter())
                .map(|(weight, grad)| weight * grad)
                .sum();
            let mut dz = vec![0.0f64; FAMILY_COUNT];
            for family in 0..FAMILY_COUNT {
                dz[family] = weights[family] * (dweights[family] - dot);
            }
            gate.backward(input, &hidden, &dz);
        }
        let count = inputs.len() as f64;
        gate.scale_grads(1.0 / count);
        gate.step(learning_rate, epoch + 1, 1e-3);
    }

    let mut loss = 0.0;
    let mut correct = 0usize;
    for (row, input) in inputs.iter().enumerate() {
        let label = labels[row];
        let (logits, _) = gate.forward(input);
        let weights = softmax(&logits);
        let mut mixed = [0.0f64; NUM_CLASSES];
        for (family, weight) in weights.iter().enumerate() {
            for (class, value) in family_probs[row][family].iter().enumerate() {
                mixed[class] += weight * value;
            }
        }
        loss += -mixed[label].max(1e-9).ln();
        if argmax(&mixed) == label {
            correct += 1;
        }
    }
    let count = inputs.len() as f64;
    Ok(GateFit {
        weights: gate.to_weights(),
        validation_loss: loss / count,
        validation_accuracy: correct as f64 / count,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct FamilyHeadReport {
    pub family: String,
    pub loss: f64,
    pub accuracy: f64,
    pub auc: f64,
    pub samples: usize,
}

struct FamilyEval {
    loss: f64,
    accuracy: f64,
    auc: f64,
    per_family: Vec<FamilyHeadReport>,
}

fn argmax(probs: &[f64]) -> usize {
    let mut best = 0usize;
    let mut best_value = f64::NEG_INFINITY;
    for (class, value) in probs.iter().enumerate() {
        if *value > best_value {
            best_value = *value;
            best = class;
        }
    }
    best
}

fn family_weight_for(sample: &SampleIndex, families: &FamilyWeightMap) -> [f64; FAMILY_COUNT] {
    families
        .get(&(sample.symbol, sample.ts))
        .copied()
        .unwrap_or([1.0 / FAMILY_COUNT as f64; FAMILY_COUNT])
}

fn evaluate_families(
    model: &TrainableModel,
    dataset: &SeqDataset,
    indices: &[SampleIndex],
    norm: &NormStats,
    families: &FamilyWeightMap,
    class_weights: &[f64; NUM_CLASSES],
) -> FamilyEval {
    if indices.is_empty() {
        return FamilyEval {
            loss: f64::INFINITY,
            accuracy: 0.0,
            auc: 0.0,
            per_family: Vec::new(),
        };
    }
    let mut loss = 0.0;
    let mut correct = 0usize;
    let mut scores: Vec<Vec<(f64, bool)>> = vec![Vec::new(); NUM_CLASSES];
    let mut family_loss = [0.0f64; FAMILY_COUNT];
    let mut family_correct = [0usize; FAMILY_COUNT];
    let mut family_scores: Vec<Vec<Vec<(f64, bool)>>> = (0..FAMILY_COUNT)
        .map(|_| vec![Vec::new(); NUM_CLASSES])
        .collect();
    for sample in indices {
        let (window, context, label) = dataset.sample(*sample);
        let (window, context) = normalize_sample(window, context, norm);
        let cache = model.forward(&window, &context);
        let label = label as usize;
        let mut mixed = [0.0f64; NUM_CLASSES];
        for probs in &cache.family_probs {
            for (slot, value) in mixed.iter_mut().zip(probs.iter()) {
                *slot += value / FAMILY_COUNT as f64;
            }
        }
        loss += -class_weights[label] * mixed[label].max(1e-9).ln();
        if argmax(&mixed) == label {
            correct += 1;
        }
        for (class, value) in mixed.iter().enumerate() {
            scores[class].push((*value, class == label));
        }
        let weights = family_weight_for(sample, families);
        for family in 0..FAMILY_COUNT {
            let probs = &cache.family_probs[family];
            let weight = weights[family].max(0.05) * class_weights[label];
            family_loss[family] += -weight * probs[label].max(1e-9).ln();
            if argmax(probs) == label {
                family_correct[family] += 1;
            }
            for (class, value) in probs.iter().enumerate() {
                family_scores[family][class].push((*value, class == label));
            }
        }
    }
    let count = indices.len() as f64;
    let mut auc_sum = 0.0;
    let mut auc_count = 0usize;
    for class_scores in &scores {
        if let Some(value) = auc_binary(class_scores) {
            auc_sum += value;
            auc_count += 1;
        }
    }
    let per_family = FAMILY_ORDER_NAMES
        .iter()
        .enumerate()
        .map(|(family, name)| {
            let family_auc = family_scores[family]
                .iter()
                .filter_map(|class_scores| auc_binary(class_scores))
                .sum::<f64>()
                / NUM_CLASSES as f64;
            FamilyHeadReport {
                family: (*name).to_string(),
                loss: family_loss[family] / count,
                accuracy: family_correct[family] as f64 / count,
                auc: family_auc,
                samples: indices.len(),
            }
        })
        .collect();
    FamilyEval {
        loss: loss / count,
        accuracy: correct as f64 / count,
        auc: if auc_count > 0 {
            auc_sum / auc_count as f64
        } else {
            0.0
        },
        per_family,
    }
}

/// 族名顺序，与 `nq_qxqy::weights::FAMILY_ORDER` 保持一致（避免额外依赖）。
const FAMILY_ORDER_NAMES: [&str; FAMILY_COUNT] = [
    "momentum",
    "breakout",
    "mean_reversion",
    "relative_value",
    "carry",
    "flow",
];

/// 训练 6 个族头：共享编码器，每个头用自己的样本权重（族权重，下限 0.05）。
pub fn train_families(
    dataset: &SeqDataset,
    config: &TrainConfig,
    families: &FamilyWeightMap,
) -> Result<TrainedFamilies, String> {
    if config.family_count != FAMILY_COUNT {
        return Err(format!(
            "族头训练要求 family_count={FAMILY_COUNT}，当前为 {}",
            config.family_count
        ));
    }
    if dataset.indices.len() < 32 {
        return Err(format!(
            "样本不足：{} 条，至少需要 32 条",
            dataset.indices.len()
        ));
    }
    let norm = dataset.norm_stats();
    let mut rng = Rng::new(config.seed);
    let mut model = TrainableModel::new(
        config,
        dataset.channel_version,
        dataset.channel_dim,
        &mut rng,
    );
    let (train_indices, val_indices) = split_indices(dataset, config.val_ratio);
    let class_weights = class_weights(dataset, &train_indices);

    let mut best = model.clone();
    let mut best_loss = f64::INFINITY;
    let mut best_epoch = 0usize;
    let mut train_loss = 0.0;
    let mut stale = 0usize;
    let mut epochs_run = 0usize;

    for epoch in 0..config.epochs {
        epochs_run = epoch + 1;
        let mut order: Vec<usize> = (0..train_indices.len()).collect();
        shuffle(&mut order, &mut rng);
        let mut epoch_loss = 0.0;
        let mut batches = 0usize;
        for batch in order.chunks(config.batch_size.max(1)) {
            model.zero_grad();
            let mut loss = 0.0;
            for position in batch {
                let sample = train_indices[*position];
                let (window, context, label) = dataset.sample(sample);
                let (window, context) = normalize_sample(window, context, &norm);
                let cache = model.forward(&window, &context);
                let label = label as usize;
                let family_weights = family_weight_for(&sample, families);
                let mut weights = vec![0.0f64; FAMILY_COUNT];
                for (family, weight) in weights.iter_mut().enumerate() {
                    *weight = family_weights[family].max(0.05) * class_weights[label];
                    let probability = cache.family_probs[family][label].max(1e-9);
                    loss += -*weight * probability.ln();
                }
                model.backward_families(&cache, label, &weights);
            }
            let count = batch.len() as f64;
            model.scale_grads(1.0 / count);
            model.adam_step(config.learning_rate, epoch + 1, config.l2);
            epoch_loss += loss / count;
            batches += 1;
        }
        train_loss = if batches > 0 {
            epoch_loss / batches as f64
        } else {
            0.0
        };
        let val = evaluate_families(&model, dataset, &val_indices, &norm, families, &class_weights);
        if val.loss < best_loss - 1e-6 {
            best_loss = val.loss;
            best_epoch = epoch + 1;
            best = model.clone();
            stale = 0;
        } else {
            stale += 1;
        }
        if stale >= config.patience {
            break;
        }
    }

    let val = evaluate_families(&best, dataset, &val_indices, &norm, families, &class_weights);
    let gate = fit_gate(&best, dataset, &val_indices, &norm)?;
    let report = TrainReport {
        samples: dataset.indices.len(),
        train_samples: train_indices.len(),
        val_samples: val_indices.len(),
        class_counts: dataset.class_counts(),
        epochs_run,
        best_epoch,
        train_loss,
        val_loss: val.loss,
        val_accuracy: val.accuracy,
        val_auc: val.auc,
        val_ece: 0.0,
        interval_ms: dataset.interval_ms,
        hidden: config.hidden,
        dilations: config.dilations.clone(),
        ensemble: 1,
        members_reports: Vec::new(),
    };
    Ok(TrainedFamilies {
        model: best,
        norm,
        report,
        family_reports: val.per_family,
        gate,
    })
}

impl TrainedFamilies {
    /// 导出带 6 个族头与门控的权重；`head` 仍保留为单头对照路径。
    pub fn to_weights(&self, threshold: f32) -> Result<Weights, String> {
        let mut weights =
            self.model
                .to_weights(&self.norm, self.report.interval_ms, threshold)?;
        let mut heads = BTreeMap::new();
        for (index, name) in FAMILY_ORDER_NAMES.iter().enumerate() {
            let head = &self.model.heads[index];
            heads.insert(
                (*name).to_string(),
                HeadWeights {
                    in_dim: head.in_dim,
                    out_dim: NUM_CLASSES,
                    w: to_f32(&head.w),
                    b: to_f32(&head.b),
                },
            );
        }
        weights.heads = heads;
        weights.gate = Some(self.gate.weights.clone());
        weights
            .validate()
            .map_err(|error| format!("族头权重非法: {error}"))?;
        Ok(weights)
    }
}

impl Trained {
    pub fn to_weights(&self, threshold: f32) -> Result<Weights, String> {
        self.model
            .to_weights(&self.norm, self.report.interval_ms, threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn tiny_config() -> TrainConfig {
        TrainConfig {
            hidden: 2,
            dilations: vec![2],
            context_hidden: 2,
            epochs: 2,
            batch_size: 4,
            learning_rate: 0.01,
            l2: 0.0,
            seed: 7,
            patience: 2,
            val_ratio: 0.25,
            family_count: 0,
        }
    }

    fn sample_window(time: usize) -> Vec<Vec<f64>> {
        (0..time)
            .map(|t| {
                let value = t as f64 / time as f64;
                vec![value; nq_qxqy::seq::SEQ_CHANNELS]
            })
            .collect()
    }

    fn loss_of(model: &TrainableModel, window: &[Vec<f64>], context: &[f64], label: usize) -> f64 {
        let cache = model.forward(window, context);
        -cache.probs[label].max(1e-9).ln()
    }

    #[test]
    fn gradients_match_finite_difference() {
        let mut rng = Rng::new(11);
        let model = TrainableModel::new(
            &tiny_config(),
            nq_qxqy::seq::CHANNEL_VERSION,
            nq_qxqy::seq::SEQ_CHANNELS,
            &mut rng,
        );
        let window = sample_window(6);
        let context = vec![0.2; CONTEXT_FEATURES];
        let cache = model.forward(&window, &context);
        let mut trained = model.clone();
        trained.zero_grad();
        trained.backward(&cache, 0, 1.0);

        let check = |trained: &mut TrainableModel,
                     get: &dyn Fn(&TrainableModel) -> f64,
                     set: &dyn Fn(&mut TrainableModel, f64),
                     gradient: f64| {
            let original = get(trained);
            let eps = 1e-5;
            set(trained, original + eps);
            let plus = loss_of(trained, &window, &context, 0);
            set(trained, original - eps);
            let minus = loss_of(trained, &window, &context, 0);
            set(trained, original);
            let numeric = (plus - minus) / (2.0 * eps);
            let scale = numeric.abs().max(gradient.abs()).max(1e-9);
            assert!(
                (numeric - gradient).abs() / scale < 1e-4,
                "numeric={numeric} analytic={gradient}"
            );
        };

        let conv_grad = trained.conv_in.dw[0];
        let block_grad = trained.blocks[0].dw[0];
        let context_grad = trained.context1.dw[0];
        let head_grad = trained.head.dw[0];
        check(
            &mut trained,
            &|model| model.conv_in.w[0],
            &|model, value| model.conv_in.w[0] = value,
            conv_grad,
        );
        check(
            &mut trained,
            &|model| model.blocks[0].w[0],
            &|model, value| model.blocks[0].w[0] = value,
            block_grad,
        );
        check(
            &mut trained,
            &|model| model.context1.w[0],
            &|model, value| model.context1.w[0] = value,
            context_grad,
        );
        check(
            &mut trained,
            &|model| model.head.w[0],
            &|model, value| model.head.w[0] = value,
            head_grad,
        );
    }

    fn synthetic_dataset(samples: usize) -> SeqDataset {
        let mut channels = vec![Vec::new()];
        let mut contexts = vec![Vec::new()];
        let mut labels = vec![Vec::new()];
        let mut indices = Vec::new();
        for index in 0..samples {
            let label = if index % 2 == 0 { 0 } else { 1 };
            for time in 0..SEQ_LEN {
                channels[0].push(vec![
                    (time as f32 / SEQ_LEN as f32) * 0.1,
                    0.1,
                    0.05,
                    0.02,
                    0.02,
                    0.0,
                    1.0,
                ]);
                contexts[0].push([0.1; CONTEXT_FEATURES]);
                labels[0].push(Some(label));
            }
            let end = channels[0].len() - 1;
            indices.push(SampleIndex {
                symbol: 0,
                end,
                ts: end as i64,
            });
        }
        SeqDataset {
            symbols: vec!["BTCUSDT".into()],
            channels,
            channel_version: nq_qxqy::seq::CHANNEL_VERSION,
            channel_dim: nq_qxqy::seq::SEQ_CHANNELS,
            contexts,
            labels,
            returns: Vec::new(),
            indices,
            interval_ms: 3_600_000,
            label_horizon: 8,
        }
    }

    #[test]
    fn training_produces_valid_weights() {
        let dataset = synthetic_dataset(64);
        let mut config = tiny_config();
        config.epochs = 3;
        config.batch_size = 8;
        let trained = train(&dataset, &config).unwrap();
        assert!(trained.report.samples == 64);
        assert!(trained.report.epochs_run > 0);
        let weights = trained.to_weights(0.55).unwrap();
        assert_eq!(weights.seq_len, SEQ_LEN);
        assert!(weights.encoder.blocks.len() == 1);
        let text = serde_json::to_string(&weights).unwrap();
        let decoded = Weights::from_json(&text).unwrap();
        assert_eq!(decoded, weights);
    }

    #[test]
    fn family_training_exports_heads_and_gate() {
        let dataset = synthetic_dataset(160);
        let mut families = FamilyWeightMap::new();
        for sample in &dataset.indices {
            let mut weights = [0.05f64; FAMILY_COUNT];
            weights[(sample.end / SEQ_LEN) % FAMILY_COUNT] = 1.0;
            families.insert((sample.symbol, sample.ts), weights);
        }
        let config = TrainConfig {
            hidden: 2,
            dilations: vec![2],
            context_hidden: 2,
            epochs: 2,
            batch_size: 8,
            learning_rate: 0.01,
            l2: 0.0,
            seed: 7,
            patience: 2,
            val_ratio: 0.25,
            family_count: FAMILY_COUNT,
        };
        let trained = train_families(&dataset, &config, &families).unwrap();
        assert_eq!(trained.family_reports.len(), FAMILY_COUNT);
        assert!(trained.gate.validation_accuracy >= 0.0);

        let weights = trained.to_weights(0.55).unwrap();
        assert_eq!(weights.heads.len(), FAMILY_COUNT);
        for name in FAMILY_ORDER_NAMES {
            assert!(weights.heads.contains_key(name), "缺少族头 {name}");
        }
        let gate = weights.gate.as_ref().expect("门控必须存在");
        assert_eq!(gate.in_dim, CONTEXT_FEATURES + FAMILY_COUNT);
        assert_eq!(gate.out_dim, FAMILY_COUNT);
        assert_eq!(gate.w1.len(), gate.hidden_dim * gate.in_dim);
        assert_eq!(gate.w2.len(), gate.out_dim * gate.hidden_dim);
        weights.validate().unwrap();

        let text = serde_json::to_string(&weights).unwrap();
        let decoded = Weights::from_json(&text).unwrap();
        assert_eq!(decoded.heads.len(), FAMILY_COUNT);
        assert!(decoded.gate.is_some());
    }

    #[test]
    fn family_training_rejects_wrong_count() {
        let dataset = synthetic_dataset(64);
        let families = FamilyWeightMap::new();
        let error = match train_families(&dataset, &tiny_config(), &families) {
            Ok(_) => panic!("缺少 family_count 时应当拒绝"),
            Err(error) => error,
        };
        assert!(error.contains("family_count"));
    }

    #[test]
    fn insufficient_samples_are_rejected() {
        let dataset = synthetic_dataset(10);
        assert!(train(&dataset, &tiny_config()).is_err());
    }

    #[test]
    fn auc_binary_handles_perfect_separation() {
        let scores = vec![(0.9, true), (0.8, true), (0.2, false), (0.1, false)];
        assert!((auc_binary(&scores).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn exported_weights_keep_metadata() {
        let dataset = synthetic_dataset(40);
        let trained = train(&dataset, &tiny_config()).unwrap();
        let weights = trained.to_weights(0.6).unwrap();
        assert_eq!(weights.channel_version, nq_qxqy::seq::CHANNEL_VERSION);
        assert_eq!(weights.context_version, CONTEXT_VERSION);
        assert_eq!(weights.label.interval_ms, 3_600_000);
    }

    #[test]
    fn channel_names_are_stable() {
        assert_eq!(nq_qxqy::seq::CHANNEL_NAMES.len(), nq_qxqy::seq::SEQ_CHANNELS);
        let _ = BTreeMap::<String, usize>::new();
    }
}
