//! 模型健康报告（T9）：样本外 AUC/ECE + 特征 PSI 漂移 + 族/门控权重分布。
//!
//! PSI 用训练权重的 `norm`（均值/标准差）作为参考分布的正态近似，
//! 当前窗口的实际值按同样边界分桶。阈值默认 0.25（行业惯例：>0.25 视为显著漂移）。
//! 对离散/有界/零膨胀特征再加一道矩门禁：必须同时出现均值或方差变化才告警，
//! 避免正态近似把特征天然形状放大成假漂移。
//! 同时输出 flat 二分类诊断：`p_flat` 对真实 flat 的 AUC，以及 ATR% 基线的增量。

use nq_qxqy::seq::{CHANNEL_NAMES, CONTEXT_NAMES};
use nq_qxqy::tcn::{
    encoder_forward, head_forward, mlp_forward, normalize_context, normalize_seq,
    softmax_with_temperature,
};
use nq_qxqy::weights::Weights;
use serde::Serialize;

use crate::signal_model::seq_dataset::{SampleIndex, SeqDataset};

/// 显著漂移阈值：PSI 超过它即产生告警。
pub const PSI_ALERT_THRESHOLD: f64 = 0.25;

/// 正态分布分桶边界（标准差倍数），共 11 个边界、10 个桶。
const BIN_EDGES: [f64; 11] = [-2.5, -2.0, -1.5, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5, 2.0, 2.5];

/// PSI 只用训练期 mean/std 做正态参考；对离散、有界、零膨胀特征（如 universe_size、
/// wick、range），形状天然非正态，PSI 会被放大成假告警。因此要求同时出现矩变化：
/// 均值漂移 ≥ 0.5σ，或标准差比超出 [0.67, 1.5]。
const MEAN_SHIFT_SIGMA: f64 = 0.5;
const STD_RATIO_MIN: f64 = 0.67;
const STD_RATIO_MAX: f64 = 1.5;

#[derive(Debug, Clone, Serialize)]
pub struct FeatureDrift {
    pub feature: String,
    pub kind: &'static str,
    pub psi: f64,
    /// 均值漂移（标准化，单位 σ）。
    pub z_mean: f64,
    /// 实际标准差 / 训练标准差。
    pub std_ratio: f64,
    /// 是否达到告警条件（PSI 阈值 + 矩门禁；regime 为 3σ 距离）。
    pub significant: bool,
    pub actual_mean: f64,
    pub reference_mean: f64,
    pub actual_std: f64,
    pub reference_std: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub kind: &'static str,
    pub feature: String,
    pub value: f64,
    pub threshold: f64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    pub samples: usize,
    pub symbols: usize,
    pub interval_ms: i64,
    pub start_ts: i64,
    pub end_ts: i64,
    pub auc: f64,
    pub accuracy: f64,
    pub ece: f64,
    pub predictions: usize,
    /// flat 二分类诊断：p_flat 对「真实 flat」的区分度。
    pub flat_samples: usize,
    pub flat_positive: usize,
    pub flat_auc: f64,
    /// 同一批样本上 ATR% 的 flat AUC（取负，分数越高越 flat，与 p_flat 同向）。
    pub flat_auc_atr: f64,
    /// `flat_auc - flat_auc_atr`，模型相对波动率基线的增量。
    pub flat_increment: f64,
    pub drift: Vec<FeatureDrift>,
    pub gate_weights: Vec<(String, f64)>,
    pub alerts: Vec<Alert>,
}

fn erf(x: f64) -> f64 {
    // Abramowitz-Stegun 7.1.26，绝对误差 < 1.5e-7。
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t
        - 0.284_496_736) * t
        + 0.254_829_592)
        * t;
    sign * (1.0 - poly * (-x * x).exp())
}

fn normal_cdf(z: f64) -> f64 {
    0.5 * (1.0 + erf(z / std::f64::consts::SQRT_2))
}

/// 参考为正态（`mean`/`std`），实际为 `actual` 的样本值。
///
/// `reference_std` 小于 1e-3 视为「训练期近似常数」（标准化时被 clamp 到 1e-6 的保护值），
/// 这类特征 PSI 不可计算，直接返回 0，避免把数值噪声放大成假告警。
pub fn psi(reference_mean: f64, reference_std: f64, actual: &[f64]) -> f64 {
    if actual.is_empty() || !reference_std.is_finite() || reference_std <= 1e-3 {
        return 0.0;
    }
    let std = reference_std.max(1e-9);
    let mut expected = Vec::with_capacity(BIN_EDGES.len() - 1);
    for window in BIN_EDGES.windows(2) {
        expected.push(normal_cdf(window[1]) - normal_cdf(window[0]));
    }
    // 两端桶吸收尾部概率。
    let head = normal_cdf(BIN_EDGES[0]);
    let tail = 1.0 - normal_cdf(BIN_EDGES[BIN_EDGES.len() - 1]);
    if let Some(first) = expected.first_mut() {
        *first += head;
    }
    if let Some(last) = expected.last_mut() {
        *last += tail;
    }

    let mut counts = vec![0usize; expected.len()];
    for value in actual {
        let z = (value - reference_mean) / std;
        let mut placed = false;
        for (index, window) in BIN_EDGES.windows(2).enumerate() {
            if z >= window[0] && z < window[1] {
                counts[index] += 1;
                placed = true;
                break;
            }
        }
        if !placed {
            let last = counts.len() - 1;
            if z < BIN_EDGES[0] {
                counts[0] += 1;
            } else {
                counts[last] += 1;
            }
        }
    }
    let total = actual.len() as f64;
    let mut value = 0.0;
    for (index, expected_share) in expected.iter().enumerate() {
        let actual_share = counts[index] as f64 / total;
        if *expected_share <= 1e-9 {
            continue;
        }
        let actual_share = actual_share.max(1e-6);
        value += (actual_share - *expected_share) * (actual_share / *expected_share).ln();
    }
    value.max(0.0)
}

fn mean_std(values: &[f64]) -> (f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / values.len() as f64;
    (mean, variance.sqrt())
}

/// PSI 告警的矩门禁：形状差异不足以告警，必须有均值或方差变化。
///
/// 参考分布只有 mean/std，无法区分「特征天然非正态」和「分布真的变了」；
/// 因此对离散/有界/零膨胀特征，只信矩变化，避免每次运行都刷同样的假告警。
fn moment_shift_significant(
    actual_mean: f64,
    actual_std: f64,
    reference_mean: f64,
    reference_std: f64,
) -> bool {
    if !reference_std.is_finite() || reference_std <= 1e-3 {
        return false;
    }
    let z = ((actual_mean - reference_mean) / reference_std).abs();
    let ratio = if actual_std.is_finite() {
        actual_std / reference_std
    } else {
        1.0
    };
    z >= MEAN_SHIFT_SIGMA || ratio >= STD_RATIO_MAX || ratio <= STD_RATIO_MIN
}

/// 用导出权重做单头前向，返回三分类概率。
fn predict(
    weights: &Weights,
    window: &[[f32; nq_qxqy::seq::SEQ_CHANNELS]],
    context: &[f32],
) -> Vec<f32> {
    let seq = normalize_seq(window, &weights.norm);
    let ctx = normalize_context(context, &weights.norm);
    let encoded = encoder_forward(&seq, &weights.encoder);
    let context_out = mlp_forward(&ctx, &weights.context_mlp);
    let mut head_input = encoded;
    head_input.extend(context_out);
    let logits = head_forward(&head_input, &weights.head);
    let probs = softmax_with_temperature(&logits, weights.temperature);
    // 与模型 crate 的前向保持一致：存在逐类校准参数时同样应用（缺省时逐位不变）。
    match weights.class_calibration() {
        Some((scale, bias)) => nq_qxqy::tcn::calibrate_probabilities(&probs, &scale, &bias),
        None => probs,
    }
}

/// 逐样本导出模型预测（当前温度下的三分类概率、标签与前向收益），供离线校准与评估。
pub fn dump_predictions(
    dataset: &SeqDataset,
    weights: &Weights,
    indices: &[SampleIndex],
    path: &std::path::Path,
) -> Result<usize, String> {
    use std::io::Write;
    let atr_index = CONTEXT_NAMES.iter().position(|name| *name == "atr_pct");
    let file = std::fs::File::create(path).map_err(|error| format!("创建预测文件失败: {error}"))?;
    let mut writer = std::io::BufWriter::new(file);
    let mut rows = 0usize;
    for sample in indices {
        let (window, context, label) = dataset.sample(*sample);
        let probs = predict(weights, window, context);
        let atr = atr_index
            .and_then(|index| context.get(index))
            .copied()
            .unwrap_or(f32::NAN);
        let symbol = dataset
            .symbols
            .get(sample.symbol)
            .cloned()
            .unwrap_or_default();
        let record = serde_json::json!({
            "ts": sample.ts,
            "symbol": symbol,
            "p_up": probs.first().copied().unwrap_or(f32::NAN),
            "p_down": probs.get(1).copied().unwrap_or(f32::NAN),
            "p_flat": probs.get(2).copied().unwrap_or(f32::NAN),
            "label": label,
            "return_atr": dataset.return_at(*sample),
            "atr_pct": atr,
        });
        writeln!(writer, "{record}").map_err(|error| format!("写预测失败: {error}"))?;
        rows += 1;
    }
    writer
        .flush()
        .map_err(|error| format!("写预测失败: {error}"))?;
    Ok(rows)
}

fn auc_three_class(rows: &[(Vec<f32>, usize)]) -> f64 {
    let mut sum = 0.0;
    let mut count = 0;
    for class in 0..3usize {
        let mut pairs: Vec<(f32, bool)> = rows
            .iter()
            .map(|(probs, label)| (probs[class], *label == class))
            .collect();
        pairs.sort_by(|left, right| left.0.total_cmp(&right.0));
        let positives = pairs.iter().filter(|(_, hit)| *hit).count();
        let negatives = pairs.len() - positives;
        if positives == 0 || negatives == 0 {
            continue;
        }
        let mut rank_sum = 0.0;
        let mut index = 0;
        while index < pairs.len() {
            let mut end = index;
            while end + 1 < pairs.len() && pairs[end + 1].0 == pairs[index].0 {
                end += 1;
            }
            let average_rank = (index + end) as f64 / 2.0 + 1.0;
            for (_, hit) in &pairs[index..=end] {
                if *hit {
                    rank_sum += average_rank;
                }
            }
            index = end + 1;
        }
        sum += (rank_sum - positives as f64 * (positives + 1) as f64 / 2.0)
            / (positives as f64 * negatives as f64);
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        sum / count as f64
    }
}

/// 二分类 AUC（Mann-Whitney 秩和）；样本退化时返回 0。
fn binary_auc(scores: &[f64], positives: &[bool]) -> f64 {
    let mut pairs: Vec<(f64, bool)> = scores
        .iter()
        .copied()
        .zip(positives.iter().copied())
        .filter(|(score, _)| score.is_finite())
        .collect();
    if pairs.is_empty() {
        return 0.0;
    }
    pairs.sort_by(|left, right| left.0.total_cmp(&right.0));
    let positive_count = pairs.iter().filter(|(_, hit)| *hit).count() as f64;
    let negative_count = pairs.len() as f64 - positive_count;
    if positive_count == 0.0 || negative_count == 0.0 {
        return 0.0;
    }
    let mut rank_sum = 0.0;
    let mut index = 0;
    while index < pairs.len() {
        let mut end = index;
        while end + 1 < pairs.len() && pairs[end + 1].0 == pairs[index].0 {
            end += 1;
        }
        let average_rank = (index + end) as f64 / 2.0 + 1.0;
        for (_, hit) in &pairs[index..=end] {
            if *hit {
                rank_sum += average_rank;
            }
        }
        index = end + 1;
    }
    (rank_sum - positive_count * (positive_count + 1.0) / 2.0) / (positive_count * negative_count)
}

/// 构建健康报告。`threshold` 是 PSI 告警阈值。
pub fn build(
    dataset: &SeqDataset,
    weights: &Weights,
    indices: &[SampleIndex],
    threshold: f64,
) -> HealthReport {
    let norm = dataset.norm_stats();
    let atr_index = CONTEXT_NAMES.iter().position(|name| *name == "atr_pct");
    let mut rows: Vec<(Vec<f32>, usize)> = Vec::with_capacity(indices.len());
    let mut flat_scores: Vec<f64> = Vec::with_capacity(indices.len());
    let mut flat_atr: Vec<f64> = Vec::with_capacity(indices.len());
    let mut flat_labels: Vec<bool> = Vec::with_capacity(indices.len());
    // 一次采样同时收集漂移所需的通道/上下文值，避免逐特征重复 sample（O(特征数×样本数)）。
    let mut channel_values: Vec<Vec<f64>> =
        vec![Vec::with_capacity(indices.len()); CHANNEL_NAMES.len()];
    let mut context_values: Vec<Vec<f64>> =
        vec![Vec::with_capacity(indices.len()); CONTEXT_NAMES.len()];
    for sample in indices {
        let (window, context, label) = dataset.sample(*sample);
        let fallback = [0.0f32; 7];
        let last = window.last().unwrap_or(&fallback);
        for (channel, values) in channel_values.iter_mut().enumerate() {
            values.push(f64::from(*last.get(channel).unwrap_or(&0.0f32)));
        }
        for (feature, values) in context_values.iter_mut().enumerate() {
            values.push(
                context
                    .get(feature)
                    .map(|value| f64::from(*value))
                    .unwrap_or(f64::NAN),
            );
        }
        let probs = predict(weights, &window, context);
        flat_scores.push(probs.get(2).copied().unwrap_or(0.0) as f64);
        flat_atr.push(
            atr_index
                .and_then(|index| context.get(index))
                .copied()
                .unwrap_or(f32::NAN) as f64,
        );
        flat_labels.push(label == 2);
        rows.push((probs, label as usize));
    }

    let mut correct = 0usize;
    let mut bins = vec![(0usize, 0usize, 0.0f64); 10];
    for (probs, label) in &rows {
        let mut best = 0usize;
        let mut best_value = f32::NEG_INFINITY;
        for (class, value) in probs.iter().enumerate() {
            if *value > best_value {
                best_value = *value;
                best = class;
            }
        }
        if best == *label {
            correct += 1;
        }
        let bin = ((best_value * 10.0) as usize).min(9);
        bins[bin].0 += 1;
        if best == *label {
            bins[bin].1 += 1;
        }
        bins[bin].2 += best_value as f64;
    }
    let mut ece = 0.0;
    let total = rows.len().max(1) as f64;
    for (bin_count, bin_correct, bin_confidence) in bins {
        if bin_count > 0 {
            let accuracy = bin_correct as f64 / bin_count as f64;
            let confidence = bin_confidence / bin_count as f64;
            ece += (bin_count as f64 / total) * (accuracy - confidence).abs();
        }
    }

    // flat 二分类诊断：p_flat 对真实 flat 的区分度，以及 ATR 基线。
    let flat_positive = flat_labels.iter().filter(|hit| **hit).count();
    let flat_auc = binary_auc(&flat_scores, &flat_labels);
    // ATR 越低越可能 flat；取负号让「分数越高越 flat」与 p_flat 同向。
    let flat_atr_scores: Vec<f64> = flat_atr.iter().map(|value| -*value).collect();
    let flat_auc_atr = binary_auc(&flat_atr_scores, &flat_labels);
    let flat_increment = flat_auc - flat_auc_atr;

    // 特征漂移：7 个序列通道 + CONTEXT_FEATURES 个上下文。
    let mut drift = Vec::with_capacity(CHANNEL_NAMES.len() + CONTEXT_NAMES.len());
    for (channel, name) in CHANNEL_NAMES.iter().enumerate() {
        let actual = &channel_values[channel];
        let (actual_mean, actual_std) = mean_std(actual);
        let reference_mean = norm.seq_mean[channel] as f64;
        let reference_std = norm.seq_std[channel] as f64;
        let value = psi(reference_mean, reference_std, actual);
        drift.push(FeatureDrift {
            feature: (*name).to_string(),
            kind: "channel",
            psi: value,
            z_mean: if reference_std > 1e-3 {
                ((actual_mean - reference_mean) / reference_std).abs()
            } else {
                0.0
            },
            std_ratio: if reference_std > 1e-3 && actual_std.is_finite() {
                actual_std / reference_std
            } else {
                1.0
            },
            significant: false,
            actual_mean,
            reference_mean,
            actual_std,
            reference_std,
        });
    }
    for (feature, name) in CONTEXT_NAMES.iter().enumerate() {
        let actual: Vec<f64> = context_values[feature]
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .collect();
        let (actual_mean, actual_std) = mean_std(&actual);
        let reference_mean = norm.context_mean[feature] as f64;
        let reference_std = norm.context_std[feature] as f64;
        let z_mean = if reference_std > 1e-3 {
            ((actual_mean - reference_mean) / reference_std).abs()
        } else {
            0.0
        };
        let std_ratio = if reference_std > 1e-3 && actual_std.is_finite() {
            actual_std / reference_std
        } else {
            1.0
        };
        // regime_* 是 one-hot（离散），正态分桶会把形状差异放大成假 PSI，
        // 改用标准化均值距离 |Δmean|/std，阈值 3σ。
        let (value, kind) = if name.starts_with("regime_") {
            (z_mean, "context_z")
        } else {
            (psi(reference_mean, reference_std, &actual), "context")
        };
        drift.push(FeatureDrift {
            feature: (*name).to_string(),
            kind,
            psi: value,
            z_mean,
            std_ratio,
            significant: false,
            actual_mean,
            reference_mean,
            actual_std,
            reference_std,
        });
    }
    drift.sort_by(|left, right| right.psi.total_cmp(&left.psi));

    let mut alerts = Vec::new();
    for item in &mut drift {
        let (kind, significant, limit) = if item.kind == "context_z" {
            ("feature_z", item.psi > 3.0, 3.0)
        } else {
            (
                "feature_psi",
                item.psi > threshold
                    && moment_shift_significant(
                        item.actual_mean,
                        item.actual_std,
                        item.reference_mean,
                        item.reference_std,
                    ),
                threshold,
            )
        };
        item.significant = significant;
        if significant {
            alerts.push(Alert {
                kind,
                feature: item.feature.clone(),
                value: item.psi,
                threshold: limit,
                message: format!(
                    "{} {} {:.3} 超过阈值 {:.2}",
                    item.feature, item.kind, item.psi, limit
                ),
            });
        }
    }

    // 族/门控权重分布：读 heads 与 gate（若有）。
    let mut gate_weights: Vec<(String, f64)> = Vec::new();
    if let Some(gate) = weights.gate.as_ref() {
        let hidden_dim = gate.hidden_dim.max(1);
        let mut hidden = vec![0.0f64; hidden_dim];
        let mut input = vec![0.0f64; gate.in_dim];
        if let Some(first) = input.first_mut() {
            *first = 1.0;
        }
        for out in 0..hidden_dim {
            let mut sum = gate.b1[out] as f64;
            for index in 0..gate.in_dim {
                sum += input[index] * gate.w1[out * gate.in_dim + index] as f64;
            }
            hidden[out] = sum.max(0.0);
        }
        let mut logits = vec![0.0f64; gate.out_dim];
        for out in 0..gate.out_dim {
            let mut sum = gate.b2[out] as f64;
            for index in 0..hidden_dim {
                sum += hidden[index] * gate.w2[out * hidden_dim + index] as f64;
            }
            logits[out] = sum;
        }
        let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let exp_sum: f64 = logits.iter().map(|value| (value - max).exp()).sum();
        for (index, name) in nq_qxqy::weights::FAMILY_ORDER.iter().enumerate() {
            let value = (logits[index] - max).exp() / exp_sum;
            gate_weights.push(((*name).to_string(), value));
        }
    }
    if gate_weights.is_empty() {
        let uniform = 1.0 / weights.heads.len().max(1) as f64;
        for name in weights.heads.keys() {
            gate_weights.push((name.clone(), uniform));
        }
    }

    let start_ts = indices.iter().map(|sample| sample.ts).min().unwrap_or(0);
    let end_ts = indices.iter().map(|sample| sample.ts).max().unwrap_or(0);
    let mut symbols: Vec<usize> = indices.iter().map(|sample| sample.symbol).collect();
    symbols.sort_unstable();
    symbols.dedup();

    HealthReport {
        samples: dataset.indices.len(),
        symbols: symbols.len(),
        interval_ms: dataset.interval_ms,
        start_ts,
        end_ts,
        auc: auc_three_class(&rows),
        accuracy: correct as f64 / total,
        ece,
        predictions: rows.len(),
        flat_samples: rows.len(),
        flat_positive,
        flat_auc,
        flat_auc_atr,
        flat_increment,
        drift,
        gate_weights,
        alerts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal_samples(count: usize, shift: f64) -> Vec<f64> {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        (0..count)
            .map(|_| {
                let u1 = next();
                let u2 = next();
                let z = (-2.0 * u1.ln()).sqrt()
                    * (2.0 * std::f64::consts::PI * u2).cos();
                z + shift
            })
            .collect()
    }

    #[test]
    fn psi_is_zero_for_identical_distribution() {
        let actual = normal_samples(4000, 0.0);
        let value = psi(0.0, 1.0, &actual);
        assert!(value < 0.05, "PSI 应接近 0，实际 {value}");
    }

    #[test]
    fn psi_grows_with_shifted_mean() {
        let actual = normal_samples(4000, 2.0);
        let value = psi(0.0, 1.0, &actual);
        assert!(value > 0.25, "均值平移 2σ 应触发告警，实际 {value}");
    }

    #[test]
    fn psi_handles_empty_and_zero_std() {
        assert_eq!(psi(0.0, 1.0, &[]), 0.0);
        assert_eq!(psi(0.0, 0.0, &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn moment_gate_requires_mean_or_variance_shift() {
        // 离散/有界特征：均值、标准差与训练期几乎一致，形状差异不告警。
        assert!(!moment_shift_significant(98.96, 1.26, 98.96, 1.26));
        // 均值平移 1σ 告警。
        assert!(moment_shift_significant(1.0, 1.0, 0.0, 1.0));
        // 波动翻倍告警。
        assert!(moment_shift_significant(0.0, 2.0, 0.0, 1.0));
        // 训练期常数特征不参与 PSI。
        assert!(!moment_shift_significant(1.0, 1.0, 0.0, 0.0));
    }

    #[test]
    fn binary_auc_handles_separation_ties_and_degenerate_samples() {
        // 完全分离 → 1.0。
        assert!((binary_auc(&[0.1, 0.2, 0.8, 0.9], &[false, false, true, true]) - 1.0).abs() < 1e-9);
        // 同分 → 0.5。
        assert!((binary_auc(&[0.5, 0.5], &[false, true]) - 0.5).abs() < 1e-9);
        // 单一类别 / 空样本 → 0。
        assert_eq!(binary_auc(&[0.1], &[true]), 0.0);
        assert_eq!(binary_auc(&[], &[]), 0.0);
    }
}
