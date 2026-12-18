//! 序列模型权重：JSON 结构、维度校验与加载。
//!
//! 权重本体放在模型版本目录的 `weights.json`，manifest 只保存文件名与 SHA256。

use std::collections::BTreeMap;
use std::path::Path;

use nanoquant_model_sdk::ModelError;
use serde::{Deserialize, Serialize};

use crate::seq::{
    channel_count, channel_names, context_feature_count, context_feature_names, CONTEXT_FEATURES,
    CONTEXT_VERSION, LABEL_VERSION, SEQ_LEN,
};

pub const WEIGHTS_FORMAT: &str = "nq-seq-tcn-v1";
pub const HEAD_COUNT: usize = 3;
pub const CONTEXT_HIDDEN: usize = 16;
/// 证据分支版本；证据向量定义或前向结构变化时递增。
pub const EVIDENCE_VERSION: u32 = 1;
/// 计划头输出维度：`[目标 ATR 倍数, 到达时间 log(bar), 入场偏移, 时机 logit]`。
pub const PLAN_HEAD_DIM: usize = 4;
/// 思考层拼接到融合主干的标量数：共识、分歧、证据质量。
pub const THINKING_FEATURES: usize = 3;
/// 文档 §8.4 的六个策略族顺序；gate 的第 i 个输出对应第 i 个族。
pub const FAMILY_ORDER: [&str; 6] = [
    "momentum",
    "breakout",
    "mean_reversion",
    "relative_value",
    "carry",
    "flow",
];

fn default_label_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabelSpec {
    pub stop_atr: f32,
    pub horizon_bars: i64,
    pub interval_ms: i64,
    /// 标签版本；1 = 仅 triple-barrier，2 = 追加前向收益回归目标。
    #[serde(default = "default_label_version")]
    pub version: u32,
}

/// 单个标的的方向命中率统计；`n` 为参与统计的样本数，用于收缩权重。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolCalibration {
    pub n: u32,
    pub hit_rate: f32,
    pub return_bps: f32,
}

/// 输出校准：把分类 margin 与收益头幅度映射为方向命中概率，并按标的收缩历史命中率。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationWeights {
    pub margin_slope: f32,
    pub margin_intercept: f32,
    /// `|ret_hat_atr|` 的斜率；v1.3 起启用，v1.2 权重缺省 0。
    #[serde(default)]
    pub abs_return_slope: f32,
    pub global_hit_rate: f32,
    pub global_return_bps: f32,
    pub shrink_k: f32,
    pub min_p_dir: f32,
    pub min_expected_return_bps: f32,
    pub min_hit_rate: f32,
    #[serde(default)]
    pub per_symbol: BTreeMap<String, SymbolCalibration>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormWeights {
    pub seq_mean: Vec<f32>,
    pub seq_std: Vec<f32>,
    pub context_mean: Vec<f32>,
    pub context_std: Vec<f32>,
    pub context_median: Vec<f32>,
    pub clip: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conv1dWeights {
    pub in_channels: usize,
    pub out_channels: usize,
    pub kernel: usize,
    pub dilation: usize,
    /// 布局：`out × in × kernel`。
    pub weight: Vec<f32>,
    pub bias: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResidualBlockWeights {
    pub conv: Conv1dWeights,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncoderWeights {
    pub conv_in: Conv1dWeights,
    pub blocks: Vec<ResidualBlockWeights>,
    /// mean + last 池化后的维度。
    pub pooled_dim: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MlpWeights {
    pub in_dim: usize,
    pub hidden_dim: usize,
    pub out_dim: usize,
    /// 布局：`hidden × in`。
    pub w1: Vec<f32>,
    pub b1: Vec<f32>,
    /// 布局：`out × hidden`。
    pub w2: Vec<f32>,
    pub b2: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadWeights {
    pub in_dim: usize,
    pub out_dim: usize,
    /// 布局：`out × in`。
    pub w: Vec<f32>,
    pub b: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateWeights {
    pub in_dim: usize,
    pub hidden_dim: usize,
    pub out_dim: usize,
    pub w1: Vec<f32>,
    pub b1: Vec<f32>,
    pub w2: Vec<f32>,
    pub b2: Vec<f32>,
}

/// 集成中的一个 TCN 成员；推理时对各成员概率取平均。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnsembleMember {
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub dilations: Vec<usize>,
    pub encoder: EncoderWeights,
    pub context_mlp: MlpWeights,
    pub head: HeadWeights,
    /// 收益回归头；`out_dim = 1`，输出 ATR 单位的带符号前向收益。
    #[serde(default)]
    pub return_head: Option<HeadWeights>,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
}

fn default_temperature() -> f32 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Weights {
    pub format: String,
    pub channel_version: u32,
    pub context_version: u32,
    pub interval_ms: i64,
    pub seq_len: usize,
    pub seq_channels: Vec<String>,
    pub context_features: Vec<String>,
    pub label: LabelSpec,
    pub norm: NormWeights,
    pub encoder: EncoderWeights,
    pub context_mlp: MlpWeights,
    pub head: HeadWeights,
    /// 单模型收益回归头；与 `members` 互斥使用。
    #[serde(default)]
    pub return_head: Option<HeadWeights>,
    /// 输出校准与弃权门槛；存在时必须同时存在 `return_head`。
    #[serde(default)]
    pub calibration: Option<CalibrationWeights>,
    #[serde(default)]
    pub heads: BTreeMap<String, HeadWeights>,
    #[serde(default)]
    pub gate: Option<GateWeights>,
    /// 多 TCN 集成成员；为空时走单模型 `encoder/context_mlp/head`。
    #[serde(default)]
    pub members: Vec<EnsembleMember>,
    /// 逐类校准（可选）：`p' = softmax(class_scale ⊙ ln p + class_bias)`，作用于温度缩放后的概率。
    /// 两个字段都缺省时输出与旧权重逐位一致；存在时 `threshold` 作用于方向条件概率
    /// `p_up/(p_up+p_down)` 与 `p_down/(p_up+p_down)`，避免 p_flat 偏置把绝对方向概率压到阈值以下。
    #[serde(default)]
    pub class_scale: Option<[f32; 3]>,
    #[serde(default)]
    pub class_bias: Option<[f32; 3]>,
    /// 统一路径的证据分支；缺省时走旧路径，输出逐位不变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceWeights>,
    pub temperature: f32,
    pub threshold: f32,
}

fn check_len(name: &str, actual: usize, expected: usize) -> Result<(), ModelError> {
    if actual != expected {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 长度 {actual} 与期望 {expected} 不一致"
        )));
    }
    Ok(())
}

fn check_finite(name: &str, values: &[f32]) -> Result<(), ModelError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 含非有限值"
        )));
    }
    Ok(())
}

fn validate_conv(name: &str, conv: &Conv1dWeights) -> Result<(), ModelError> {
    if conv.in_channels == 0 || conv.out_channels == 0 || conv.kernel == 0 || conv.dilation == 0 {
        return Err(ModelError::invalid_output(format!("权重 {name} 维度非法")));
    }
    check_len(
        &format!("{name}.weight"),
        conv.weight.len(),
        conv.out_channels * conv.in_channels * conv.kernel,
    )?;
    check_len(&format!("{name}.bias"), conv.bias.len(), conv.out_channels)?;
    check_finite(&format!("{name}.weight"), &conv.weight)?;
    check_finite(&format!("{name}.bias"), &conv.bias)?;
    Ok(())
}

/// 思考层门槛与计划几何上限。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThinkingParams {
    /// 证据共识强度达到该值且与模型方向相反时弃权。
    pub min_consensus_conflict: f32,
    /// 时机分低于该值时弃权（现在不入场）。
    pub min_timing: f32,
    /// 计划盈亏比低于该值时弃权。
    pub min_reward_risk: f32,
    /// 入场价相对现价的最大有利偏移（ATR 倍数）。
    pub max_entry_offset_atr: f32,
    /// 目标距离上限（ATR 倍数）。
    pub max_target_atr: f32,
}

/// 统一路径的证据分支权重：证据编码、注意力门控、融合主干与方向/收益/计划头。
///
/// `names` 固定证据顺序（`factor.*`、`strategy.*`、`custom.*`）；训练与推理必须使用同一顺序。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceWeights {
    pub version: u32,
    pub names: Vec<String>,
    /// 证据编码器：输入 `2 × names.len()`（得分、置信度），输出 `out_dim`。
    pub encoder: MlpWeights,
    /// 注意力门控：输入 `[序列嵌入; 上下文嵌入]`，输出每个证据的权重。
    pub attention: GateWeights,
    /// 融合主干：输入 `[序列嵌入; 上下文嵌入; 证据编码; 共识; 分歧; 证据质量]`。
    pub trunk: MlpWeights,
    /// 方向头：`[up, down, flat]`。
    pub head: HeadWeights,
    /// 收益头：ATR 单位的带符号前向收益。
    #[serde(default)]
    pub return_head: Option<HeadWeights>,
    /// 计划头：见 [`PLAN_HEAD_DIM`]。
    pub plan_head: HeadWeights,
    pub thinking: ThinkingParams,
    pub temperature: f32,
}

impl Weights {
    /// 逐类校准参数；任一字段存在即启用，缺省的一侧取恒等（scale=1、bias=0）。
    pub fn class_calibration(&self) -> Option<([f32; 3], [f32; 3])> {
        if self.class_scale.is_none() && self.class_bias.is_none() {
            return None;
        }
        Some((
            self.class_scale.unwrap_or([1.0; 3]),
            self.class_bias.unwrap_or([0.0; 3]),
        ))
    }

    pub fn from_json(text: &str) -> Result<Self, ModelError> {
        let weights: Self = serde_json::from_str(text)
            .map_err(|error| ModelError::invalid_output(format!("权重 JSON 非法: {error}")))?;
        weights.validate()?;
        Ok(weights)
    }

    pub fn load(path: &Path) -> Result<Self, ModelError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| ModelError::internal(format!("读取权重文件失败: {error}")))?;
        Self::from_json(&text)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        if self.format != WEIGHTS_FORMAT {
            return Err(ModelError::invalid_output(format!(
                "权重格式不支持: {}",
                self.format
            )));
        }
        if !(1..=crate::json::JSON_CHANNEL_VERSION).contains(&self.channel_version)
            || !(1..=CONTEXT_VERSION).contains(&self.context_version)
        {
            return Err(ModelError::invalid_output(format!(
                "权重版本不匹配: channel={} context={}",
                self.channel_version, self.context_version
            )));
        }
        let context_dim = context_feature_count(self.context_version);
        if self.seq_len != SEQ_LEN {
            return Err(ModelError::invalid_output(format!(
                "权重 seq_len {} 与期望 {SEQ_LEN} 不一致",
                self.seq_len
            )));
        }
        if self.interval_ms <= 0 || self.label.interval_ms != self.interval_ms {
            return Err(ModelError::invalid_output("权重 interval_ms 非法"));
        }
        for (name, values) in [("class_scale", self.class_scale), ("class_bias", self.class_bias)] {
            if let Some(values) = values {
                if values.iter().any(|value| !value.is_finite()) {
                    return Err(ModelError::invalid_output(format!("权重 {name} 含非有限值")));
                }
            }
        }
        if !self.label.stop_atr.is_finite()
            || self.label.stop_atr <= 0.0
            || self.label.horizon_bars <= 0
        {
            return Err(ModelError::invalid_output("权重 label 参数非法"));
        }
        if self.label.version == 0 || self.label.version > LABEL_VERSION {
            return Err(ModelError::invalid_output(format!(
                "权重 label.version {} 超出 [1, {}]",
                self.label.version, LABEL_VERSION
            )));
        }
        let channel_dim = channel_count(self.channel_version);
        let expected_channels: Vec<String> = channel_names(self.channel_version)
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let expected_context: Vec<String> = context_feature_names(self.context_version)
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        if self.seq_channels != expected_channels || self.context_features != expected_context {
            return Err(ModelError::invalid_output(
                "权重通道/上下文清单与代码版本不一致",
            ));
        }

        check_len("norm.seq_mean", self.norm.seq_mean.len(), channel_dim)?;
        check_len("norm.seq_std", self.norm.seq_std.len(), channel_dim)?;
        check_len(
            "norm.context_mean",
            self.norm.context_mean.len(),
            context_dim,
        )?;
        check_len("norm.context_std", self.norm.context_std.len(), context_dim)?;
        check_len(
            "norm.context_median",
            self.norm.context_median.len(),
            context_dim,
        )?;
        check_finite("norm.seq_mean", &self.norm.seq_mean)?;
        check_finite("norm.seq_std", &self.norm.seq_std)?;
        check_finite("norm.context_mean", &self.norm.context_mean)?;
        check_finite("norm.context_std", &self.norm.context_std)?;
        check_finite("norm.context_median", &self.norm.context_median)?;
        if !self.norm.clip.is_finite() || self.norm.clip <= 0.0 {
            return Err(ModelError::invalid_output("权重 norm.clip 非法"));
        }

        validate_conv("encoder.conv_in", &self.encoder.conv_in)?;
        if self.encoder.conv_in.in_channels != channel_dim {
            return Err(ModelError::invalid_output(
                "encoder.conv_in.in_channels 与序列通道数不一致",
            ));
        }
        let channels = self.encoder.conv_in.out_channels;
        if self.encoder.blocks.is_empty() {
            return Err(ModelError::invalid_output("encoder.blocks 为空"));
        }
        for (index, block) in self.encoder.blocks.iter().enumerate() {
            validate_conv(&format!("encoder.blocks[{index}]"), &block.conv)?;
            if block.conv.in_channels != channels || block.conv.out_channels != channels {
                return Err(ModelError::invalid_output(
                    "残差块通道数与 conv_in 输出不一致",
                ));
            }
        }
        check_len("encoder.pooled_dim", self.encoder.pooled_dim, channels * 2)?;

        if self.context_mlp.in_dim != context_dim
            || self.context_mlp.out_dim != CONTEXT_HIDDEN
            || self.context_mlp.hidden_dim == 0
        {
            return Err(ModelError::invalid_output("context_mlp 维度非法"));
        }
        validate_mlp("context_mlp", &self.context_mlp, context_dim, CONTEXT_HIDDEN)?;

        let head_in = self.encoder.pooled_dim + self.context_mlp.out_dim;
        validate_head("head", &self.head, head_in)?;
        if let Some(return_head) = &self.return_head {
            validate_return_head("return_head", return_head, head_in)?;
        }
        for (index, member) in self.members.iter().enumerate() {
            validate_member(
                &format!("members[{index}]"),
                member,
                context_dim,
                head_in,
                channel_dim,
            )?;
        }
        // return_head 在集成成员之间必须齐全，否则集成前向无法得到收益预测。
        if !self.members.is_empty() {
            let with_return = self.members.iter().filter(|m| m.return_head.is_some()).count();
            if with_return != 0 && with_return != self.members.len() {
                return Err(ModelError::invalid_output(
                    "集成成员 return_head 必须全有或全无",
                ));
            }
        }
        if let Some(calibration) = &self.calibration {
            let has_return = self.return_head.is_some()
                || (!self.members.is_empty() && self.members[0].return_head.is_some())
                || self
                    .evidence
                    .as_ref()
                    .is_some_and(|evidence| evidence.return_head.is_some());
            if !has_return {
                return Err(ModelError::invalid_output("有 calibration 但没有 return_head"));
            }
            validate_calibration(calibration)?;
        }
        for (name, head) in &self.heads {
            validate_head(&format!("heads.{name}"), head, head_in)?;
        }

        if let Some(gate) = &self.gate {
            if self.heads.is_empty() {
                return Err(ModelError::invalid_output("有 gate 但没有 heads"));
            }
            if self.heads.len() != FAMILY_ORDER.len()
                || FAMILY_ORDER.iter().any(|name| !self.heads.contains_key(*name))
            {
                return Err(ModelError::invalid_output(
                    "gate 要求 heads 恰好包含六个族头（momentum/breakout/mean_reversion/relative_value/carry/flow）",
                ));
            }
            if gate.in_dim != CONTEXT_FEATURES + self.heads.len()
                || gate.out_dim != self.heads.len()
                || gate.hidden_dim == 0
            {
                return Err(ModelError::invalid_output("gate 维度非法"));
            }
            check_len("gate.w1", gate.w1.len(), gate.hidden_dim * gate.in_dim)?;
            check_len("gate.b1", gate.b1.len(), gate.hidden_dim)?;
            check_len("gate.w2", gate.w2.len(), gate.out_dim * gate.hidden_dim)?;
            check_len("gate.b2", gate.b2.len(), gate.out_dim)?;
            check_finite("gate.w1", &gate.w1)?;
            check_finite("gate.b1", &gate.b1)?;
            check_finite("gate.w2", &gate.w2)?;
            check_finite("gate.b2", &gate.b2)?;
        }

        if !self.temperature.is_finite() || self.temperature <= 0.0 {
            return Err(ModelError::invalid_output("权重 temperature 非法"));
        }
        if !self.threshold.is_finite() || !(0.0..1.0).contains(&self.threshold) {
            return Err(ModelError::invalid_output("权重 threshold 非法"));
        }
        self.validate_evidence()?;
        Ok(())
    }

    /// 证据分支校验：证据名唯一、维度自洽、门槛在安全范围内。
    fn validate_evidence(&self) -> Result<(), ModelError> {
        let Some(evidence) = &self.evidence else {
            return Ok(());
        };
        if evidence.version != EVIDENCE_VERSION {
            return Err(ModelError::invalid_output(format!(
                "权重 evidence.version {} 不受支持（期望 {EVIDENCE_VERSION}）",
                evidence.version
            )));
        }
        let count = evidence.names.len();
        if count == 0 {
            return Err(ModelError::invalid_output("权重 evidence.names 为空"));
        }
        let mut seen = std::collections::HashSet::with_capacity(count);
        for name in &evidence.names {
            if name.trim().is_empty() || name.len() > 64 || !seen.insert(name.as_str()) {
                return Err(ModelError::invalid_output(format!(
                    "权重 evidence.names 非法或重复: {name}"
                )));
            }
        }
        let head_in = self.encoder.pooled_dim + self.context_mlp.out_dim;
        if evidence.encoder.out_dim == 0 {
            return Err(ModelError::invalid_output("权重 evidence.encoder 输出为 0"));
        }
        validate_mlp(
            "evidence.encoder",
            &evidence.encoder,
            count * 2,
            evidence.encoder.out_dim,
        )?;
        let attention = &evidence.attention;
        if attention.in_dim != head_in || attention.out_dim != count || attention.hidden_dim == 0 {
            return Err(ModelError::invalid_output("权重 evidence.attention 维度非法"));
        }
        check_len(
            "evidence.attention.w1",
            attention.w1.len(),
            attention.hidden_dim * attention.in_dim,
        )?;
        check_len("evidence.attention.b1", attention.b1.len(), attention.hidden_dim)?;
        check_len(
            "evidence.attention.w2",
            attention.w2.len(),
            attention.out_dim * attention.hidden_dim,
        )?;
        check_len("evidence.attention.b2", attention.b2.len(), attention.out_dim)?;
        check_finite("evidence.attention.w1", &attention.w1)?;
        check_finite("evidence.attention.b1", &attention.b1)?;
        check_finite("evidence.attention.w2", &attention.w2)?;
        check_finite("evidence.attention.b2", &attention.b2)?;

        let trunk_in = head_in + evidence.encoder.out_dim + THINKING_FEATURES;
        if evidence.trunk.out_dim == 0 {
            return Err(ModelError::invalid_output("权重 evidence.trunk 输出为 0"));
        }
        validate_mlp(
            "evidence.trunk",
            &evidence.trunk,
            trunk_in,
            evidence.trunk.out_dim,
        )?;
        let trunk_dim = evidence.trunk.out_dim;
        validate_head("evidence.head", &evidence.head, trunk_dim)?;
        if let Some(return_head) = &evidence.return_head {
            validate_return_head("evidence.return_head", return_head, trunk_dim)?;
        }
        let plan_head = &evidence.plan_head;
        if plan_head.in_dim != trunk_dim || plan_head.out_dim != PLAN_HEAD_DIM {
            return Err(ModelError::invalid_output(format!(
                "权重 evidence.plan_head 维度非法: in={} out={}",
                plan_head.in_dim, plan_head.out_dim
            )));
        }
        check_len(
            "evidence.plan_head.w",
            plan_head.w.len(),
            plan_head.out_dim * plan_head.in_dim,
        )?;
        check_len("evidence.plan_head.b", plan_head.b.len(), plan_head.out_dim)?;
        check_finite("evidence.plan_head.w", &plan_head.w)?;
        check_finite("evidence.plan_head.b", &plan_head.b)?;

        let thinking = &evidence.thinking;
        let numeric = [
            thinking.min_consensus_conflict,
            thinking.min_timing,
            thinking.min_reward_risk,
            thinking.max_entry_offset_atr,
            thinking.max_target_atr,
            evidence.temperature,
        ];
        if numeric.iter().any(|value| !value.is_finite()) {
            return Err(ModelError::invalid_output("权重 evidence 含非有限值"));
        }
        if !(0.0..=1.0).contains(&thinking.min_consensus_conflict)
            || !(0.0..=1.0).contains(&thinking.min_timing)
            || thinking.min_reward_risk < 0.0
            || !(0.0..=3.0).contains(&thinking.max_entry_offset_atr)
            || !(0.2..=10.0).contains(&thinking.max_target_atr)
            || evidence.temperature <= 0.0
        {
            return Err(ModelError::invalid_output("权重 evidence 门槛越界"));
        }
        if self.calibration.is_some() && evidence.return_head.is_none() {
            return Err(ModelError::invalid_output(
                "有 calibration 但 evidence.return_head 缺失",
            ));
        }
        Ok(())
    }
}

fn validate_mlp(
    name: &str,
    mlp: &MlpWeights,
    expected_in: usize,
    expected_out: usize,
) -> Result<(), ModelError> {
    if mlp.in_dim != expected_in || mlp.out_dim != expected_out || mlp.hidden_dim == 0 {
        return Err(ModelError::invalid_output(format!("权重 {name} 维度非法")));
    }
    check_len(
        &format!("{name}.w1"),
        mlp.w1.len(),
        mlp.hidden_dim * mlp.in_dim,
    )?;
    check_len(&format!("{name}.b1"), mlp.b1.len(), mlp.hidden_dim)?;
    check_len(
        &format!("{name}.w2"),
        mlp.w2.len(),
        mlp.out_dim * mlp.hidden_dim,
    )?;
    check_len(&format!("{name}.b2"), mlp.b2.len(), mlp.out_dim)?;
    check_finite(&format!("{name}.w1"), &mlp.w1)?;
    check_finite(&format!("{name}.b1"), &mlp.b1)?;
    check_finite(&format!("{name}.w2"), &mlp.w2)?;
    check_finite(&format!("{name}.b2"), &mlp.b2)?;
    Ok(())
}

fn validate_member(
    name: &str,
    member: &EnsembleMember,
    context_dim: usize,
    head_in: usize,
    channel_dim: usize,
) -> Result<(), ModelError> {
    validate_conv(&format!("{name}.encoder.conv_in"), &member.encoder.conv_in)?;
    if member.encoder.conv_in.in_channels != channel_dim {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 序列通道数不一致"
        )));
    }
    let channels = member.encoder.conv_in.out_channels;
    if member.encoder.blocks.is_empty() {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} encoder.blocks 为空"
        )));
    }
    for (index, block) in member.encoder.blocks.iter().enumerate() {
        validate_conv(&format!("{name}.encoder.blocks[{index}]"), &block.conv)?;
        if block.conv.in_channels != channels || block.conv.out_channels != channels {
            return Err(ModelError::invalid_output(format!(
                "权重 {name} 残差块通道数不一致"
            )));
        }
    }
    check_len(
        &format!("{name}.encoder.pooled_dim"),
        member.encoder.pooled_dim,
        channels * 2,
    )?;
    validate_mlp(
        &format!("{name}.context_mlp"),
        &member.context_mlp,
        context_dim,
        CONTEXT_HIDDEN,
    )?;
    let member_head_in = member.encoder.pooled_dim + member.context_mlp.out_dim;
    validate_head(&format!("{name}.head"), &member.head, member_head_in)?;
    if member_head_in != head_in {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 头输入维度与主模型不一致"
        )));
    }
    if let Some(return_head) = &member.return_head {
        validate_return_head(&format!("{name}.return_head"), return_head, member_head_in)?;
    }
    if !member.temperature.is_finite() || member.temperature <= 0.0 {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} temperature 非法"
        )));
    }
    Ok(())
}

fn validate_head(name: &str, head: &HeadWeights, expected_in: usize) -> Result<(), ModelError> {
    if head.in_dim != expected_in || head.out_dim != HEAD_COUNT {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 维度非法: in={} out={}",
            head.in_dim, head.out_dim
        )));
    }
    check_len(
        &format!("{name}.w"),
        head.w.len(),
        head.out_dim * head.in_dim,
    )?;
    check_len(&format!("{name}.b"), head.b.len(), head.out_dim)?;
    check_finite(&format!("{name}.w"), &head.w)?;
    check_finite(&format!("{name}.b"), &head.b)?;
    Ok(())
}

fn validate_return_head(
    name: &str,
    head: &HeadWeights,
    expected_in: usize,
) -> Result<(), ModelError> {
    if head.in_dim != expected_in || head.out_dim != 1 {
        return Err(ModelError::invalid_output(format!(
            "权重 {name} 维度非法: in={} out={}",
            head.in_dim, head.out_dim
        )));
    }
    check_len(
        &format!("{name}.w"),
        head.w.len(),
        head.out_dim * head.in_dim,
    )?;
    check_len(&format!("{name}.b"), head.b.len(), head.out_dim)?;
    check_finite(&format!("{name}.w"), &head.w)?;
    check_finite(&format!("{name}.b"), &head.b)?;
    Ok(())
}

fn validate_calibration(calibration: &CalibrationWeights) -> Result<(), ModelError> {
    let numeric = [
        calibration.margin_slope,
        calibration.margin_intercept,
        calibration.abs_return_slope,
        calibration.global_hit_rate,
        calibration.global_return_bps,
        calibration.shrink_k,
        calibration.min_p_dir,
        calibration.min_expected_return_bps,
        calibration.min_hit_rate,
    ];
    if numeric.iter().any(|value| !value.is_finite()) {
        return Err(ModelError::invalid_output("权重 calibration 含非有限值"));
    }
    if calibration.margin_slope <= 0.0 {
        return Err(ModelError::invalid_output("calibration.margin_slope 必须为正"));
    }
    if calibration.shrink_k <= 0.0 {
        return Err(ModelError::invalid_output("calibration.shrink_k 必须为正"));
    }
    if !(0.0..1.0).contains(&calibration.min_p_dir) {
        return Err(ModelError::invalid_output("calibration.min_p_dir 非法"));
    }
    if !(0.0..1.0).contains(&calibration.global_hit_rate)
        || !(0.0..1.0).contains(&calibration.min_hit_rate)
    {
        return Err(ModelError::invalid_output("calibration 命中率必须在 [0,1)"));
    }
    for (symbol, item) in &calibration.per_symbol {
        if !item.hit_rate.is_finite()
            || !item.return_bps.is_finite()
            || !(0.0..=1.0).contains(&item.hit_rate)
        {
            return Err(ModelError::invalid_output(format!(
                "calibration.per_symbol.{symbol} 非法"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) use tests::sample as sample_weights;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seq::{CHANNEL_NAMES, CHANNEL_VERSION, CONTEXT_NAMES, SEQ_CHANNELS};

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

    fn mlp(in_dim: usize, hidden_dim: usize, out_dim: usize) -> MlpWeights {
        MlpWeights {
            in_dim,
            hidden_dim,
            out_dim,
            w1: vec![0.1; hidden_dim * in_dim],
            b1: vec![0.0; hidden_dim],
            w2: vec![0.1; out_dim * hidden_dim],
            b2: vec![0.0; out_dim],
        }
    }

    fn head(in_dim: usize) -> HeadWeights {
        HeadWeights {
            in_dim,
            out_dim: HEAD_COUNT,
            w: vec![0.1; HEAD_COUNT * in_dim],
            b: vec![0.0; HEAD_COUNT],
        }
    }

    pub(crate) fn sample() -> Weights {
        let conv_in = conv(SEQ_CHANNELS, 4, 1, 1);
        let blocks = vec![ResidualBlockWeights {
            conv: conv(4, 4, 3, 2),
        }];
        let pooled_dim = 8;
        let context_mlp = mlp(CONTEXT_FEATURES, 4, CONTEXT_HIDDEN);
        let head_in = pooled_dim + CONTEXT_HIDDEN;
        Weights {
            format: WEIGHTS_FORMAT.into(),
            evidence: None,
            channel_version: CHANNEL_VERSION,
            context_version: CONTEXT_VERSION,
            interval_ms: 14_400_000,
            seq_len: SEQ_LEN,
            seq_channels: CHANNEL_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            context_features: CONTEXT_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            label: LabelSpec {
                stop_atr: 1.2,
                horizon_bars: 8,
                interval_ms: 14_400_000,
                version: 1,
            },
            norm: NormWeights {
                seq_mean: vec![0.0; SEQ_CHANNELS],
                seq_std: vec![1.0; SEQ_CHANNELS],
                context_mean: vec![0.0; CONTEXT_FEATURES],
                context_std: vec![1.0; CONTEXT_FEATURES],
                context_median: vec![0.0; CONTEXT_FEATURES],
                clip: 5.0,
            },
            encoder: EncoderWeights {
                conv_in,
                blocks,
                pooled_dim,
            },
            context_mlp,
            head: head(head_in),
            return_head: None,
            calibration: None,
            heads: BTreeMap::new(),
            gate: None,
            members: Vec::new(),
            class_scale: None,
            class_bias: None,
            temperature: 1.0,
            threshold: 0.55,
        }
    }

    #[test]
    fn valid_weights_roundtrip() {
        let weights = sample();
        weights.validate().unwrap();
        let text = serde_json::to_string(&weights).unwrap();
        let decoded = Weights::from_json(&text).unwrap();
        assert_eq!(decoded, weights);
    }

    #[test]
    fn class_calibration_defaults_to_identity() {
        let weights = sample();
        assert!(weights.class_calibration().is_none());
        let mut with_bias = weights.clone();
        with_bias.class_bias = Some([0.1, -0.2, 0.3]);
        let (scale, bias) = with_bias.class_calibration().unwrap();
        assert_eq!(scale, [1.0; 3]);
        assert_eq!(bias, [0.1, -0.2, 0.3]);
    }

    #[test]
    fn class_calibration_rejects_non_finite() {
        let mut weights = sample();
        weights.class_scale = Some([1.0, f32::NAN, 1.0]);
        assert!(weights.validate().is_err());
    }

    #[test]
    fn dimension_mismatch_is_rejected() {
        let mut weights = sample();
        weights.head.in_dim += 1;
        assert!(weights.validate().is_err());
    }

    #[test]
    fn non_finite_weight_is_rejected() {
        let mut weights = sample();
        weights.encoder.conv_in.weight[0] = f32::NAN;
        assert!(weights.validate().is_err());
    }

    #[test]
    fn wrong_channel_list_is_rejected() {
        let mut weights = sample();
        weights.seq_channels.pop();
        assert!(weights.validate().is_err());
    }

    fn return_head(in_dim: usize) -> HeadWeights {
        HeadWeights {
            in_dim,
            out_dim: 1,
            w: vec![0.05; in_dim],
            b: vec![0.0],
        }
    }

    fn calibration() -> CalibrationWeights {
        let mut per_symbol = BTreeMap::new();
        per_symbol.insert(
            "BTCUSDT".to_string(),
            SymbolCalibration {
                n: 120,
                hit_rate: 0.52,
                return_bps: 3.0,
            },
        );
        CalibrationWeights {
            margin_slope: 1.5,
            margin_intercept: -0.2,
            abs_return_slope: 0.0,
            global_hit_rate: 0.5,
            global_return_bps: 1.0,
            shrink_k: 200.0,
            min_p_dir: 0.5,
            min_expected_return_bps: 10.0,
            min_hit_rate: 0.5,
            per_symbol,
        }
    }

    #[test]
    fn legacy_weights_without_new_fields_still_load() {
        let weights = sample();
        let mut value = serde_json::to_value(&weights).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("return_head");
        object.remove("calibration");
        object["label"].as_object_mut().unwrap().remove("version");
        let decoded = Weights::from_json(&value.to_string()).unwrap();
        assert!(decoded.return_head.is_none());
        assert!(decoded.calibration.is_none());
        assert_eq!(decoded.label.version, 1);
    }

    #[test]
    fn return_head_dimension_is_enforced() {
        let mut weights = sample();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.return_head = Some(return_head(head_in + 1));
        assert!(weights.validate().is_err());
        weights.return_head = Some(return_head(head_in));
        weights.validate().unwrap();
    }

    #[test]
    fn calibration_requires_return_head() {
        let mut weights = sample();
        weights.calibration = Some(calibration());
        assert!(weights.validate().is_err());
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.return_head = Some(return_head(head_in));
        weights.validate().unwrap();
    }

    #[test]
    fn calibration_roundtrip_keeps_per_symbol() {
        let mut weights = sample();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.return_head = Some(return_head(head_in));
        weights.calibration = Some(calibration());
        weights.label.version = 2;
        weights.validate().unwrap();
        let decoded = Weights::from_json(&serde_json::to_string(&weights).unwrap()).unwrap();
        assert_eq!(decoded, weights);
        assert_eq!(decoded.calibration.unwrap().per_symbol.len(), 1);
    }

    #[test]
    fn calibration_without_abs_return_slope_defaults_to_zero() {
        let mut weights = sample();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.return_head = Some(return_head(head_in));
        weights.calibration = Some(calibration());
        let mut value = serde_json::to_value(&weights).unwrap();
        value["calibration"]
            .as_object_mut()
            .unwrap()
            .remove("abs_return_slope");
        let decoded = Weights::from_json(&value.to_string()).unwrap();
        assert_eq!(decoded.calibration.unwrap().abs_return_slope, 0.0);
    }

    #[test]
    fn json_channel_weights_are_validated_by_channel_version() {
        let mut weights = sample();
        weights.channel_version = crate::json::JSON_CHANNEL_VERSION;
        weights.seq_channels = crate::json::JSON_CHANNEL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        weights.norm.seq_mean = vec![0.0; crate::json::JSON_CHANNELS];
        weights.norm.seq_std = vec![1.0; crate::json::JSON_CHANNELS];
        weights.encoder.conv_in.in_channels = crate::json::JSON_CHANNELS;
        weights.encoder.conv_in.weight =
            vec![0.1; weights.encoder.conv_in.out_channels * crate::json::JSON_CHANNELS];
        weights.validate().expect("JSON 通道权重应通过动态维度校验");
    }
}
