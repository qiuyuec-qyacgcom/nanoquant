//! 因果 TCN 与上下文 MLP 的前向实现。
//!
//! 只依赖标准库；训练器复用同一套权重结构，但反向实现放在主服务 crate。

use crate::seq::SEQ_CHANNELS;
use crate::weights::{Conv1dWeights, EncoderWeights, HeadWeights, MlpWeights, NormWeights};

/// 通道主序的因果卷积：输入 `in_ch × time`，输出 `out_ch × time`。
///
/// 逐 `(输出通道, 输入通道, kernel)` 在时间轴上做乘加；每个输出元素的累加顺序与逐点实现一致
/// （偏置 → 输入通道 → kernel），结果逐位相同。AVX2 路径只在时间维度上并行，
/// 每个输出元素仍按相同顺序执行单精度乘、加，不做 FMA 融合。
fn conv_causal_flat(input: &[f32], time: usize, weights: &Conv1dWeights) -> Vec<f32> {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: 上面已确认 CPU 支持 AVX2。
            return unsafe { conv_causal_flat_avx2(input, time, weights) };
        }
    }
    conv_causal_flat_scalar(input, time, weights)
}

fn conv_causal_flat_scalar(input: &[f32], time: usize, weights: &Conv1dWeights) -> Vec<f32> {
    let in_ch = weights.in_channels;
    let out_ch = weights.out_channels;
    let kernel = weights.kernel;
    let dilation = weights.dilation;
    let mut output = vec![0.0f32; out_ch * time];
    if time == 0 || input.len() < in_ch * time {
        return output;
    }
    for out_index in 0..out_ch {
        let row = &mut output[out_index * time..(out_index + 1) * time];
        let bias = weights.bias[out_index];
        for value in row.iter_mut() {
            *value = bias;
        }
        for in_index in 0..in_ch {
            let source = &input[in_index * time..(in_index + 1) * time];
            for kernel_index in 0..kernel {
                let lag = (kernel - 1 - kernel_index) * dilation;
                if lag >= time {
                    continue;
                }
                let weight = weights.weight[(out_index * in_ch + in_index) * kernel + kernel_index];
                let tail = &mut row[lag..];
                for (out, inp) in tail.iter_mut().zip(source.iter()) {
                    *out += *inp * weight;
                }
            }
        }
    }
    output
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn conv_causal_flat_avx2(
    input: &[f32],
    time: usize,
    weights: &Conv1dWeights,
) -> Vec<f32> {
    use std::arch::x86_64::*;
    let in_ch = weights.in_channels;
    let out_ch = weights.out_channels;
    let kernel = weights.kernel;
    let dilation = weights.dilation;
    let mut output = vec![0.0f32; out_ch * time];
    if time == 0 || input.len() < in_ch * time {
        return output;
    }
    // 每个通道前置 max_lag 个 0，使因果偏移在时间 0 附近也能按连续向量读取；
    // 仅影响 t < lag 的输出（对应项原本不加），之后用精确路径可复现。
    let max_lag = (kernel.saturating_sub(1)) * dilation;
    let stride = time + max_lag;
    let mut padded = vec![0.0f32; in_ch * stride];
    for in_index in 0..in_ch {
        std::ptr::copy_nonoverlapping(
            input.as_ptr().add(in_index * time),
            padded.as_mut_ptr().add(in_index * stride + max_lag),
            time,
        );
    }
    let padded_ptr = padded.as_ptr();
    let output_ptr = output.as_mut_ptr();
    for out_index in 0..out_ch {
        let bias = weights.bias[out_index];
        let bias_vec = _mm256_set1_ps(bias);
        let row_ptr = output_ptr.add(out_index * time);
        let weight_base = out_index * in_ch * kernel;
        let mut base = 0usize;
        // 每块 8 个向量（64 个时间点）常驻寄存器累加，避免写回再读的依赖。
        while base + 64 <= time {
            let mut a0 = bias_vec;
            let mut a1 = bias_vec;
            let mut a2 = bias_vec;
            let mut a3 = bias_vec;
            let mut a4 = bias_vec;
            let mut a5 = bias_vec;
            let mut a6 = bias_vec;
            let mut a7 = bias_vec;
            for in_index in 0..in_ch {
                let channel = padded_ptr.add(in_index * stride);
                let weight_offset = weight_base + in_index * kernel;
                for kernel_index in 0..kernel {
                    let lag = (kernel - 1 - kernel_index) * dilation;
                    let weight = *weights.weight.get_unchecked(weight_offset + kernel_index);
                    let w = _mm256_set1_ps(weight);
                    let src = channel.add(base + max_lag - lag);
                    a0 = _mm256_add_ps(a0, _mm256_mul_ps(_mm256_loadu_ps(src), w));
                    a1 = _mm256_add_ps(
                        a1,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(8)), w),
                    );
                    a2 = _mm256_add_ps(
                        a2,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(16)), w),
                    );
                    a3 = _mm256_add_ps(
                        a3,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(24)), w),
                    );
                    a4 = _mm256_add_ps(
                        a4,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(32)), w),
                    );
                    a5 = _mm256_add_ps(
                        a5,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(40)), w),
                    );
                    a6 = _mm256_add_ps(
                        a6,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(48)), w),
                    );
                    a7 = _mm256_add_ps(
                        a7,
                        _mm256_mul_ps(_mm256_loadu_ps(src.add(56)), w),
                    );
                }
            }
            _mm256_storeu_ps(row_ptr.add(base), a0);
            _mm256_storeu_ps(row_ptr.add(base + 8), a1);
            _mm256_storeu_ps(row_ptr.add(base + 16), a2);
            _mm256_storeu_ps(row_ptr.add(base + 24), a3);
            _mm256_storeu_ps(row_ptr.add(base + 32), a4);
            _mm256_storeu_ps(row_ptr.add(base + 40), a5);
            _mm256_storeu_ps(row_ptr.add(base + 48), a6);
            _mm256_storeu_ps(row_ptr.add(base + 56), a7);
            base += 64;
        }
        // 尾部不足 64 个时间点：逐点按相同累加顺序计算。
        for t in base..time {
            let mut value = bias;
            for in_index in 0..in_ch {
                let weight_offset = weight_base + in_index * kernel;
                for kernel_index in 0..kernel {
                    let lag = (kernel - 1 - kernel_index) * dilation;
                    if lag >= time || t < lag {
                        continue;
                    }
                    let weight = *weights.weight.get_unchecked(weight_offset + kernel_index);
                    value += *input.as_ptr().add(in_index * time + t - lag) * weight;
                }
            }
            *row_ptr.add(t) = value;
        }
    }
    output
}

/// 因果一维卷积：输出 `t` 只依赖输入 `t - (kernel - 1 - k) * dilation`。
pub fn conv1d_causal(input: &[Vec<f32>], weights: &Conv1dWeights) -> Vec<Vec<f32>> {
    let time = input.len();
    let in_ch = weights.in_channels;
    let mut flat = vec![0.0f32; in_ch * time];
    for (t, row) in input.iter().enumerate() {
        for (channel, value) in row.iter().enumerate().take(in_ch) {
            flat[channel * time + t] = *value;
        }
    }
    let output = conv_causal_flat(&flat, time, weights);
    (0..time)
        .map(|t| {
            (0..weights.out_channels)
                .map(|channel| output[channel * time + t])
                .collect()
        })
        .collect()
}

pub fn relu(values: &mut [Vec<f32>]) {
    for row in values {
        for value in row {
            if *value < 0.0 {
                *value = 0.0;
            }
        }
    }
}

/// 编码器前向：Conv1x1 -> 残差块 -> mean + last 池化。
pub fn encoder_forward(seq: &[[f32; SEQ_CHANNELS]], weights: &EncoderWeights) -> Vec<f32> {
    let dynamic: Vec<Vec<f32>> = seq.iter().map(|row| row.to_vec()).collect();
    encoder_forward_dynamic(&dynamic, weights)
}

/// 动态通道数的前向入口（v2 JSON packet 使用）；结构与 v1 完全一致。
pub fn encoder_forward_dynamic(seq: &[Vec<f32>], weights: &EncoderWeights) -> Vec<f32> {
    let time = seq.len();
    if time == 0 {
        return Vec::new();
    }
    let in_ch = weights.conv_in.in_channels;
    let mut input = vec![0.0f32; in_ch * time];
    for (t, row) in seq.iter().enumerate() {
        for channel in 0..in_ch.min(row.len()) {
            input[channel * time + t] = row[channel];
        }
    }
    let mut hidden = conv_causal_flat(&input, time, &weights.conv_in);
    for value in hidden.iter_mut() {
        if *value < 0.0 {
            *value = 0.0;
        }
    }
    let channels = weights.conv_in.out_channels;
    for block in &weights.blocks {
        let branch = conv_causal_flat(&hidden, time, &block.conv);
        for (value, extra) in hidden.iter_mut().zip(branch.iter()) {
            *value += if *extra < 0.0 { 0.0 } else { *extra };
        }
    }
    let mut pooled = vec![0.0f32; channels * 2];
    let scale = 1.0 / time as f32;
    for channel in 0..channels {
        let row = &hidden[channel * time..(channel + 1) * time];
        let mut sum = 0.0f32;
        for value in row {
            sum += *value;
        }
        pooled[channel] = sum * scale;
        pooled[channels + channel] = row[time - 1];
    }
    pooled
}

pub fn mlp_forward(input: &[f32], weights: &MlpWeights) -> Vec<f32> {
    if input.len() != weights.in_dim {
        return vec![0.0; weights.out_dim];
    }
    let mut hidden = vec![0.0f32; weights.hidden_dim];
    for (out, slot) in hidden.iter_mut().enumerate() {
        let mut sum = weights.b1[out];
        for (index, value) in input.iter().enumerate() {
            sum += value * weights.w1[out * weights.in_dim + index];
        }
        *slot = sum.max(0.0);
    }
    let mut output = vec![0.0f32; weights.out_dim];
    for (out, slot) in output.iter_mut().enumerate() {
        let mut sum = weights.b2[out];
        for (index, value) in hidden.iter().enumerate() {
            sum += value * weights.w2[out * weights.hidden_dim + index];
        }
        *slot = sum;
    }
    output
}

pub fn head_forward(input: &[f32], weights: &HeadWeights) -> Vec<f32> {
    if input.len() != weights.in_dim {
        return vec![0.0; weights.out_dim];
    }
    let mut output = vec![0.0f32; weights.out_dim];
    for (out, slot) in output.iter_mut().enumerate() {
        let mut sum = weights.b[out];
        for (index, value) in input.iter().enumerate() {
            sum += value * weights.w[out * weights.in_dim + index];
        }
        *slot = sum;
    }
    output
}

/// 数值稳定的 sigmoid；用于把分类 margin 校准成方向命中概率。
pub fn sigmoid(value: f32) -> f32 {
    if value >= 0.0 {
        1.0 / (1.0 + (-value).exp())
    } else {
        let exp = value.exp();
        exp / (1.0 + exp)
    }
}

/// 门控前向：`Linear(in→hidden) → ReLU → Linear(hidden→out)`，输出未归一化 logits。
pub fn gate_forward(input: &[f32], gate: &crate::weights::GateWeights) -> Vec<f32> {
    if input.len() != gate.in_dim {
        return vec![0.0; gate.out_dim];
    }
    let mut hidden = vec![0.0f32; gate.hidden_dim];
    for (out, slot) in hidden.iter_mut().enumerate() {
        let mut sum = gate.b1[out];
        for (index, value) in input.iter().enumerate() {
            sum += value * gate.w1[out * gate.in_dim + index];
        }
        *slot = sum.max(0.0);
    }
    let mut output = vec![0.0f32; gate.out_dim];
    for (out, slot) in output.iter_mut().enumerate() {
        let mut sum = gate.b2[out];
        for (index, value) in hidden.iter().enumerate() {
            sum += value * gate.w2[out * gate.hidden_dim + index];
        }
        *slot = sum;
    }
    output
}

pub fn softmax(logits: &[f32]) -> Vec<f32> {
    softmax_with_temperature(logits, 1.0)
}

/// 逐类校准：`z_c = scale_c * ln(p_c) + bias_c`，再 softmax。输入须为已归一化的概率。
/// 恒等参数（scale=1、bias=0）下输出与输入在浮点误差内一致。
pub fn calibrate_probabilities(probs: &[f32], scale: &[f32; 3], bias: &[f32; 3]) -> Vec<f32> {
    if probs.len() != 3 {
        return probs.to_vec();
    }
    let mut z = [0.0f32; 3];
    for index in 0..3 {
        z[index] = scale[index] * probs[index].max(1e-12).ln() + bias[index];
    }
    softmax(&z)
}

pub fn softmax_with_temperature(logits: &[f32], temperature: f32) -> Vec<f32> {
    if logits.is_empty() {
        return Vec::new();
    }
    let temperature = temperature.max(1e-3);
    let max = logits
        .iter()
        .map(|value| *value / temperature)
        .fold(f32::NEG_INFINITY, f32::max);
    let mut exp = Vec::with_capacity(logits.len());
    let mut sum = 0.0f32;
    for value in logits {
        let item = ((*value / temperature) - max).exp();
        sum += item;
        exp.push(item);
    }
    if !sum.is_finite() || sum <= 0.0 {
        let uniform = 1.0 / logits.len() as f32;
        return vec![uniform; logits.len()];
    }
    exp.into_iter().map(|value| value / sum).collect()
}

fn normalized(value: f32, mean: f32, std: f32, clip: f32) -> f32 {
    let std = if std.is_finite() && std.abs() > 1e-6 {
        std
    } else {
        1.0
    };
    ((value - mean) / std).clamp(-clip, clip)
}

pub fn normalize_seq(seq: &[[f32; SEQ_CHANNELS]], norm: &NormWeights) -> Vec<[f32; SEQ_CHANNELS]> {
    seq.iter()
        .map(|row| {
            let mut out = [0.0f32; SEQ_CHANNELS];
            for index in 0..SEQ_CHANNELS {
                let value = if row[index].is_finite() {
                    row[index]
                } else {
                    norm.seq_mean[index]
                };
                out[index] =
                    normalized(value, norm.seq_mean[index], norm.seq_std[index], norm.clip);
            }
            out
        })
        .collect()
}

/// 动态通道数标准化（v2 JSON packet 使用）。
pub fn normalize_seq_dynamic(seq: &[Vec<f32>], norm: &NormWeights) -> Vec<Vec<f32>> {
    let dim = seq.first().map(|row| row.len()).unwrap_or(0);
    seq.iter()
        .map(|row| {
            (0..dim)
                .map(|index| {
                    let value = row.get(index).copied().unwrap_or(f32::NAN);
                    let value = if value.is_finite() {
                        value
                    } else {
                        norm.seq_mean.get(index).copied().unwrap_or(0.0)
                    };
                    normalized(
                        value,
                        norm.seq_mean.get(index).copied().unwrap_or(0.0),
                        norm.seq_std.get(index).copied().unwrap_or(1.0),
                        norm.clip,
                    )
                })
                .collect()
        })
        .collect()
}

pub fn normalize_context(context: &[f32], norm: &NormWeights) -> Vec<f32> {
    let dim = context.len().min(norm.context_mean.len());
    (0..dim)
        .map(|index| {
            let value = if context[index].is_finite() {
                context[index]
            } else {
                norm.context_median[index]
            };
            normalized(
                value,
                norm.context_mean[index],
                norm.context_std[index],
                norm.clip,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seq::CONTEXT_FEATURES;

    fn conv(
        in_channels: usize,
        out_channels: usize,
        kernel: usize,
        dilation: usize,
    ) -> Conv1dWeights {
        Conv1dWeights {
            in_channels,
            out_channels,
            kernel,
            dilation,
            weight: vec![0.1; out_channels * in_channels * kernel],
            bias: vec![0.0; out_channels],
        }
    }

    fn encoder() -> EncoderWeights {
        EncoderWeights {
            conv_in: conv(SEQ_CHANNELS, 4, 1, 1),
            blocks: vec![crate::weights::ResidualBlockWeights {
                conv: conv(4, 4, 3, 2),
            }],
            pooled_dim: 8,
        }
    }

    fn norm() -> NormWeights {
        NormWeights {
            seq_mean: vec![0.0; SEQ_CHANNELS],
            seq_std: vec![1.0; SEQ_CHANNELS],
            context_mean: vec![1.0; CONTEXT_FEATURES],
            context_std: vec![2.0; CONTEXT_FEATURES],
            context_median: vec![2.0; CONTEXT_FEATURES],
            clip: 5.0,
        }
    }

    #[test]
    fn causal_conv_does_not_read_future_bars() {
        let weights = conv(2, 2, 3, 2);
        let input: Vec<Vec<f32>> = (0..8).map(|time| vec![time as f32, 1.0]).collect();
        let before = conv1d_causal(&input, &weights);
        let mut changed = input.clone();
        changed[7][0] += 100.0;
        let after = conv1d_causal(&changed, &weights);
        for time in 0..7 {
            assert_eq!(before[time], after[time], "time {time} 不应受未来影响");
        }
    }

    #[test]
    fn optimized_conv_matches_scalar_bitwise() {
        for &(kernel, dilation) in &[(1usize, 1usize), (3, 1), (3, 2), (3, 8)] {
            for &time in &[1usize, 7, 8, 16, 32, 63, 64, 65, 127, 128, 130, 200] {
                let mut weights = conv(5, 4, kernel, dilation);
                for (index, value) in weights.weight.iter_mut().enumerate() {
                    *value = ((index % 17) as f32 - 8.0) * 0.03;
                }
                for (index, value) in weights.bias.iter_mut().enumerate() {
                    *value = (index as f32 - 1.5) * 0.2;
                }
                let input: Vec<f32> = (0..5 * time)
                    .map(|index| ((index % 29) as f32 - 14.0) * 0.05)
                    .collect();
                let expected = conv_causal_flat_scalar(&input, time, &weights);
                let actual = conv_causal_flat(&input, time, &weights);
                assert_eq!(expected.len(), actual.len());
                assert!(
                    expected
                        .iter()
                        .zip(actual.iter())
                        .all(|(left, right)| left.to_bits() == right.to_bits()),
                    "kernel={kernel} dilation={dilation} time={time} 结果须逐位一致"
                );
            }
        }
    }

    #[test]
    fn encoder_outputs_pooled_dimension() {
        let seq = vec![[0.1f32; SEQ_CHANNELS]; crate::seq::SEQ_LEN];
        let output = encoder_forward(&seq, &encoder());
        assert_eq!(output.len(), 8);
        assert!(output.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn softmax_sums_to_one() {
        let probabilities = softmax_with_temperature(&[1.0, 2.0, 3.0], 1.0);
        let sum: f32 = probabilities.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn sigmoid_is_stable_at_extremes() {
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-6);
        assert!((sigmoid(2.0) - 0.880_797).abs() < 1e-5);
        assert_eq!(sigmoid(200.0), 1.0);
        assert!(sigmoid(-200.0) >= 0.0);
        assert!(sigmoid(-200.0).is_finite());
    }

    #[test]
    fn missing_context_uses_training_median() {
        let mut context = [f32::NAN; CONTEXT_FEATURES];
        context[5] = 5.0;
        let normalized = normalize_context(&context, &norm());
        assert!((normalized[0] - 0.5).abs() < 1e-6, "{normalized:?}");
        assert!((normalized[5] - 2.0).abs() < 1e-6);
    }

    #[test]
    fn mlp_and_head_shapes_are_stable() {
        let mlp = MlpWeights {
            in_dim: CONTEXT_FEATURES,
            hidden_dim: 4,
            out_dim: 3,
            w1: vec![0.1; 4 * CONTEXT_FEATURES],
            b1: vec![0.0; 4],
            w2: vec![0.1; 3 * 4],
            b2: vec![0.0; 3],
        };
        assert_eq!(mlp_forward(&[0.5; CONTEXT_FEATURES], &mlp).len(), 3);
        let head = HeadWeights {
            in_dim: 5,
            out_dim: 3,
            w: vec![0.1; 15],
            b: vec![0.0; 3],
        };
        assert_eq!(head_forward(&[0.5; 5], &head).len(), 3);
    }

    #[test]
    fn calibrate_probabilities_identity_is_stable() {
        let probs = vec![0.5f32, 0.3, 0.2];
        let out = calibrate_probabilities(&probs, &[1.0; 3], &[0.0; 3]);
        for (left, right) in out.iter().zip(probs.iter()) {
            assert!((left - right).abs() < 1e-5, "{left} vs {right}");
        }
    }

    #[test]
    fn calibrate_probabilities_shifts_mass() {
        let probs = vec![0.5f32, 0.3, 0.2];
        let out = calibrate_probabilities(&probs, &[1.0; 3], &[0.0, 0.0, 1.0]);
        assert!(out[2] > probs[2]);
        assert!((out.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }
}
