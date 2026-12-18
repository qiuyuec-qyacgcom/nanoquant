//! 统一推理路径：证据层 → 思考层 → 方向/收益/计划头 → 自检与弃权。
//!
//! 与旧路径共用同一个 TCN 编码器与上下文 MLP；区别在于决策不再只来自序列，
//! 而是先把 8 因子、10 策略与声明式插件的证据汇总，再由思考层决定「此刻该信谁」：
//!
//! 1. 证据编码：每个证据的 `(得分, 置信度)` 经 MLP 编码；无观点的证据按 0 进入；
//! 2. 注意力门控：由序列与上下文嵌入给出每个证据的权重（市场状态决定该信谁）；
//! 3. 共识与分歧：按 `注意力 × 置信度` 加权得到有符号共识与分歧度；
//! 4. 融合主干：序列、上下文、证据编码与思考标量一起进入主干；
//! 5. 三个头：方向概率、ATR 单位收益、交易计划（目标距离、到达时间、入场偏移、时机）；
//! 6. 自检：证据与方向冲突、时机不足、盈亏比不足时弃权。
//!
//! 训练侧（Python/GPU）必须逐式复刻本文件的 `forward`。

use nanoquant_model_sdk::{Action, FeatureFrame, ModelError, PlanBand, Signal, SignalBatch};
use nanoquant_signals::plugin::PluginOutput;

use crate::evidence::EvidenceEngine;
use crate::weights::{EvidenceWeights, Weights, EVIDENCE_VERSION, PLAN_HEAD_DIM};
use crate::{indicators, meta, seq, tcn, timeframe};

/// 计划头的输出（已激活与截断）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanOutput {
    /// 目标距离，ATR 倍数。
    pub target_atr: f32,
    /// 预期到达目标的 bar 数。
    pub eta_bars: f32,
    /// 入场价相对现价的有利偏移，ATR 倍数，恒 ≤ 0（多头更低、空头更高）。
    pub entry_offset_atr: f32,
    /// 时机分 `[0,1]`。
    pub timing: f32,
}

/// 思考层的完整输出。
#[derive(Debug, Clone, PartialEq)]
pub struct ThinkingOutput {
    /// `[up, down, flat]`，已做温度缩放。
    pub probabilities: Vec<f32>,
    /// ATR 单位的带符号收益；没有收益头时为 `None`。
    pub return_atr: Option<f32>,
    pub plan: PlanOutput,
    /// 证据共识，`[-1,1]`。
    pub consensus: f32,
    /// 证据分歧，`[0,1]`；0 = 一致，1 = 完全分裂或没有观点。
    pub dispersion: f32,
    /// 证据质量：注意力 × 置信度之和，`[0,1]`。
    pub mass: f32,
    /// 每个证据的注意力权重，和为 1。
    pub attention: Vec<f32>,
}

/// 数值稳定的 softplus。
pub fn softplus(value: f32) -> f32 {
    if value > 20.0 {
        value
    } else {
        (1.0 + value.exp()).ln()
    }
}

/// 思考层前向。`evidence` 必须与 `weights.names` 同序。
pub fn forward(
    seq_embedding: &[f32],
    ctx_embedding: &[f32],
    evidence: &[PluginOutput],
    weights: &EvidenceWeights,
    horizon_bars: f32,
) -> ThinkingOutput {
    forward_from(
        seq_embedding,
        ctx_embedding,
        |index| evidence.get(index),
        weights,
        horizon_bars,
    )
}

/// 与 `forward` 逐位一致，但按需取证据，避免调用方为每个标的克隆整份证据链。
fn forward_from<'a, F>(
    seq_embedding: &[f32],
    ctx_embedding: &[f32],
    evidence: F,
    weights: &EvidenceWeights,
    horizon_bars: f32,
) -> ThinkingOutput
where
    F: Fn(usize) -> Option<&'a PluginOutput>,
{
    let count = weights.names.len();
    let mut flat = Vec::with_capacity(count * 2);
    for index in 0..count {
        let output = evidence(index);
        let opinion = output.is_some_and(PluginOutput::has_opinion);
        let (score, confidence) = match output {
            Some(output) if opinion => (output.score as f32, output.confidence as f32),
            _ => (0.0, 0.0),
        };
        flat.push(score);
        flat.push(confidence);
    }
    let evidence_hidden = tcn::mlp_forward(&flat, &weights.encoder);

    let mut state = Vec::with_capacity(seq_embedding.len() + ctx_embedding.len());
    state.extend_from_slice(seq_embedding);
    state.extend_from_slice(ctx_embedding);
    let attention = tcn::softmax(&tcn::gate_forward(&state, &weights.attention));

    let mut mass = 0.0f32;
    let mut weighted = 0.0f32;
    let mut signed = 0.0f32;
    for (index, weight) in attention.iter().enumerate().take(count) {
        let Some(output) = evidence(index) else {
            continue;
        };
        if !output.has_opinion() {
            continue;
        }
        let item = *weight * output.confidence as f32;
        mass += item;
        weighted += item * output.score as f32;
        signed += item * (output.score as f32).signum();
    }
    let (consensus, dispersion) = if mass > 1e-6 {
        (weighted / mass, 1.0 - (signed / mass).abs())
    } else {
        (0.0, 1.0)
    };

    let mut trunk_input = Vec::with_capacity(state.len() + evidence_hidden.len() + 3);
    trunk_input.extend_from_slice(&state);
    trunk_input.extend_from_slice(&evidence_hidden);
    trunk_input.push(consensus);
    trunk_input.push(dispersion);
    trunk_input.push(mass);
    let hidden = tcn::mlp_forward(&trunk_input, &weights.trunk);

    let probabilities =
        tcn::softmax_with_temperature(&tcn::head_forward(&hidden, &weights.head), weights.temperature);
    let return_atr = weights
        .return_head
        .as_ref()
        .map(|head| tcn::head_forward(&hidden, head)[0]);
    let raw = tcn::head_forward(&hidden, &weights.plan_head);
    debug_assert_eq!(raw.len(), PLAN_HEAD_DIM);
    let thinking = &weights.thinking;
    let plan = PlanOutput {
        target_atr: softplus(raw[0]).clamp(0.2, thinking.max_target_atr),
        eta_bars: raw[1].exp().clamp(1.0, horizon_bars.max(1.0)),
        entry_offset_atr: -tcn::sigmoid(raw[2]) * thinking.max_entry_offset_atr,
        timing: tcn::sigmoid(raw[3]),
    };
    ThinkingOutput {
        probabilities,
        return_atr,
        plan,
        consensus,
        dispersion,
        mass,
        attention,
    }
}

/// 序列与上下文嵌入；有集成成员时对成员嵌入取平均。
fn embeddings(
    weights: &Weights,
    sequence_input: &[Vec<f32>],
    context_input: &[f32],
) -> (Vec<f32>, Vec<f32>) {
    if weights.members.is_empty() {
        return (
            tcn::encoder_forward_dynamic(sequence_input, &weights.encoder),
            tcn::mlp_forward(context_input, &weights.context_mlp),
        );
    }
    let mut seq_sum = vec![0.0f32; weights.encoder.pooled_dim];
    let mut ctx_sum = vec![0.0f32; weights.context_mlp.out_dim];
    for member in &weights.members {
        for (slot, value) in seq_sum
            .iter_mut()
            .zip(tcn::encoder_forward_dynamic(sequence_input, &member.encoder))
        {
            *slot += value;
        }
        for (slot, value) in ctx_sum
            .iter_mut()
            .zip(tcn::mlp_forward(context_input, &member.context_mlp))
        {
            *slot += value;
        }
    }
    let scale = 1.0 / weights.members.len() as f32;
    (
        seq_sum.into_iter().map(|value| value * scale).collect(),
        ctx_sum.into_iter().map(|value| value * scale).collect(),
    )
}

/// 统一路径的整帧评估。权重必须带 `evidence` 分支。
pub fn evaluate_frame_unified(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &Weights,
    engine: &EvidenceEngine,
) -> Result<SignalBatch, ModelError> {
    let threads = crate::evidence::thread_count(frame.symbols.len());
    evaluate_frame_unified_with_threads(frame, params, weights, engine, threads)
}

pub(crate) fn evaluate_frame_unified_with_threads(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &Weights,
    engine: &EvidenceEngine,
    threads: usize,
) -> Result<SignalBatch, ModelError> {
    evaluate_frame_unified_inner(frame, params, weights, engine, threads, true)
}

pub(crate) fn evaluate_frame_unified_with_threads_prevalidated(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &Weights,
    engine: &EvidenceEngine,
    threads: usize,
) -> Result<SignalBatch, ModelError> {
    evaluate_frame_unified_inner(frame, params, weights, engine, threads, false)
}

fn evaluate_frame_unified_inner(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &Weights,
    engine: &EvidenceEngine,
    threads: usize,
    validate: bool,
) -> Result<SignalBatch, ModelError> {
    if validate {
        frame.validate()?;
    }
    let evidence_weights = weights
        .evidence
        .as_ref()
        .ok_or_else(|| ModelError::invalid_output("权重缺少 evidence 分支"))?;
    // 缺证据名时宁可报错也不按「无证据」继续：否则插件声明缺失会静默改变信号。
    let missing = engine.missing_evidence(weights);
    if !missing.is_empty() {
        return Err(ModelError::invalid_output(format!(
            "权重需要证据 [{}]，当前插件未产出；请随权重提供 plugins.json",
            missing.join(", ")
        )));
    }
    let evidence_map = engine.evaluate_frame_with_threads(frame, threads);
    let threads = threads.max(1).min(frame.symbols.len().max(1));
    if threads <= 1 {
        let mut signals = Vec::new();
        for symbol in &frame.symbols {
            if let Some(signal) = process_symbol(
                symbol,
                frame,
                params,
                weights,
                evidence_weights,
                &evidence_map,
            )? {
                signals.push(signal);
            }
        }
        return Ok(SignalBatch {
            as_of: frame.as_of,
            model_version: crate::MODEL_VERSION.to_string(),
            signals,
        });
    }
    // 标的之间互不依赖：按线程数并行，结果按标的顺序合并，逐位确定。
    let chunk_size = frame.symbols.len().div_ceil(threads).max(1);
    let evidence_map_ref = &evidence_map;
    let chunks: Vec<Result<Vec<Signal>, ModelError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = frame
            .symbols
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    let mut local = Vec::with_capacity(chunk.len());
                    for symbol in chunk {
                        if let Some(signal) = process_symbol(
                            symbol,
                            frame,
                            params,
                            weights,
                            evidence_weights,
                            evidence_map_ref,
                        )? {
                            local.push(signal);
                        }
                    }
                    Ok(local)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("统一前向线程异常"))
            .collect()
    });
    let mut signals = Vec::new();
    for chunk in chunks {
        signals.extend(chunk?);
    }
    Ok(SignalBatch {
        as_of: frame.as_of,
        model_version: crate::MODEL_VERSION.to_string(),
        signals,
    })
}

/// 单标的统一前向：证据 → 思考层 → 自检 → 信号。`Ok(None)` 表示弃权或输入不可用。
fn process_symbol(
    symbol: &nanoquant_model_sdk::SymbolFeatures,
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &Weights,
    evidence_weights: &EvidenceWeights,
    evidence_map: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, PluginOutput>>,
) -> Result<Option<Signal>, ModelError> {
    if symbol.candles_1h.len() < seq::SEQ_LEN {
        return Ok(None);
    }
    let interval = timeframe::infer_interval_ms(&symbol.candles_1h);
    if interval != weights.interval_ms {
        return Err(ModelError::invalid_output(format!(
            "{} 输入周期 {}ms 与权重 {}ms 不一致",
            symbol.symbol, interval, weights.interval_ms
        )));
    }
    let Some(raw_sequence) = seq::sequence_for_channel_version(&symbol.candles_1h, weights.channel_version) else {
        return Ok(None);
    };
    let context = seq::context_from_features(symbol, &frame.market, weights.context_version);
    let sequence_input = tcn::normalize_seq_dynamic(&raw_sequence, &weights.norm);
    let context_input = tcn::normalize_context(&context, &weights.norm);
    let (seq_embedding, ctx_embedding) = embeddings(weights, &sequence_input, &context_input);

    let per_symbol = evidence_map.get(&symbol.symbol);
    let horizon = timeframe::scale_horizon_bars(params.horizon_bars, interval).max(1);
    let output = forward_from(
        &seq_embedding,
        &ctx_embedding,
        |index| {
            per_symbol.and_then(|map| {
                evidence_weights
                    .names
                    .get(index)
                    .and_then(|name| map.get(name))
            })
        },
        evidence_weights,
        horizon as f32,
    );
    if output.probabilities.len() < 3
        || output.probabilities.iter().any(|value| !value.is_finite())
    {
        return Ok(None);
    }
    let probabilities = match weights.class_calibration() {
        Some((scale, bias)) => tcn::calibrate_probabilities(&output.probabilities, &scale, &bias),
        None => output.probabilities.clone(),
    };
    if probabilities.iter().any(|value| !value.is_finite()) {
        return Ok(None);
    }
    let p_up = probabilities[0] as f64;
    let p_down = probabilities[1] as f64;
    let p_flat = probabilities[2] as f64;
    let threshold = weights.threshold as f64;
    let (action, probability) = if weights.class_calibration().is_some() {
        let directional = p_up + p_down;
        if directional <= 0.0 || !directional.is_finite() {
            return Ok(None);
        }
        let rel_up = p_up / directional;
        let rel_down = p_down / directional;
        if rel_up >= threshold && rel_up > rel_down {
            (Action::Long, rel_up)
        } else if rel_down >= threshold && rel_down > rel_up {
            (Action::Short, rel_down)
        } else {
            return Ok(None);
        }
    } else if p_up >= threshold && p_up > p_down {
        (Action::Long, p_up)
    } else if p_down >= threshold && p_down > p_up {
        (Action::Short, p_down)
    } else {
        return Ok(None);
    };
    let close = symbol.candles_1h.last().map(|bar| bar.close).unwrap_or(0.0);
    let atr = indicators::atr_pct(&symbol.candles_1h, 14).unwrap_or(0.0);
    if close <= 0.0 || !atr.is_finite() || atr <= 0.0 {
        return Ok(None);
    }
    let direction = if action == Action::Long { 1.0 } else { -1.0 };

    // 校准层：与旧路径同一公式；期望收益以 100bp 为单位写入轨迹，保证契约值域。
    let mut score = probability;
    let mut expected_edge_bps = ((2.0 * probability - 1.0).max(0.0) * atr * 100.0 * 0.6).max(1.0);
    let mut calibration_fields: Vec<(String, f64)> = Vec::new();
    if let (Some(calibration), Some(return_atr)) = (weights.calibration.as_ref(), output.return_atr)
    {
        if !return_atr.is_finite() {
            return Ok(None);
        }
        let margin = (p_up - p_down).abs() as f32;
        let p_dir = tcn::sigmoid(
            calibration.margin_slope * margin
                + calibration.abs_return_slope * return_atr.abs()
                + calibration.margin_intercept,
        )
        .clamp(1e-6, 1.0 - 1e-6);
        let (symbol_n, symbol_hit) = calibration
            .per_symbol
            .get(&symbol.symbol)
            .map(|item| (item.n as f32, item.hit_rate))
            .unwrap_or((0.0, calibration.global_hit_rate));
        let hit_rate_est = ((symbol_n * symbol_hit
            + calibration.shrink_k * calibration.global_hit_rate)
            / (symbol_n + calibration.shrink_k))
            .clamp(0.0, 1.0);
        let ret_bps = (return_atr.clamp(-10.0, 10.0) as f64) * atr * 100.0;
        let dir_ret_bps = direction * ret_bps;
        if (p_dir as f64) < calibration.min_p_dir as f64
            || dir_ret_bps <= calibration.min_expected_return_bps as f64
            || hit_rate_est < calibration.min_hit_rate
        {
            return Ok(None);
        }
        score = p_dir as f64;
        expected_edge_bps = dir_ret_bps.max(1.0);
        calibration_fields.push(("seq.p_dir".into(), p_dir as f64));
        calibration_fields.push((
            "seq.expected_return_bps_x100".into(),
            (dir_ret_bps / 100.0).clamp(-1.0, 1.0),
        ));
        calibration_fields.push(("seq.hit_rate_est".into(), hit_rate_est as f64));
        // 版本号不写入 factor_scores：标签版本可大于 1，超出契约值域；版本由 weights.json 承载。
    }

    // 思考层自检：证据冲突、时机不足、盈亏比不足都弃权。
    let thinking = &evidence_weights.thinking;
    let consensus = output.consensus as f64;
    if !consensus.is_finite() {
        return Ok(None);
    }
    if consensus.abs() >= thinking.min_consensus_conflict as f64
        && consensus.signum() != direction
    {
        return Ok(None);
    }
    let timing = output.plan.timing as f64;
    if !timing.is_finite() || timing < thinking.min_timing as f64 {
        return Ok(None);
    }
    let reward_risk = output.plan.target_atr as f64 / params.stop_atr_multiple;
    if !reward_risk.is_finite() || reward_risk < thinking.min_reward_risk as f64 {
        return Ok(None);
    }

    // 模糊化：计划头不再折算成具体价格，只给 ATR/bar 区间；
    // 区间宽度来自方向不确定度（方向概率熵与证据分歧各占一半）。
    let stop_atr = params.stop_atr_multiple.max(1e-6);
    let target_atr = (output.plan.target_atr as f64).max(1e-6);
    let offset_atr = (output.plan.entry_offset_atr as f64).min(0.0);
    let eta_bars = (output.plan.eta_bars as f64)
        .round()
        .clamp(1.0, horizon as f64);
    let entropy = {
        let term = |p: f64| if p > 1e-12 { -p * p.ln() } else { 0.0 };
        ((term(p_up) + term(p_down) + term(p_flat)) / 3f64.ln()).clamp(0.0, 1.0)
    };
    let uncertainty =
        (0.5 * (output.dispersion as f64).clamp(0.0, 1.0) + 0.5 * entropy).clamp(0.05, 0.9);
    let target_atr_band = [target_atr * (1.0 - uncertainty), target_atr * (1.0 + uncertainty)];
    let stop_atr_band = [stop_atr * (1.0 - uncertainty), stop_atr * (1.0 + uncertainty)];
    let reward_risk_band = [target_atr_band[0] / stop_atr, target_atr_band[1] / stop_atr];
    let entry_offset_atr_band = [
        offset_atr * (1.0 + uncertainty),
        (offset_atr * (1.0 - uncertainty)).min(0.0),
    ];
    let hold_low = (eta_bars * (1.0 - uncertainty)).round().max(1.0) as i64;
    let hold_high = (eta_bars * (1.0 + uncertainty))
        .round()
        .clamp(1.0, horizon as f64) as i64;
    let expected_hold_bars_band = [hold_low.min(hold_high), hold_low.max(hold_high)];
    let plan = PlanBand {
        target_atr_band,
        entry_offset_atr_band,
        stop_atr_band,
        expected_hold_bars_band,
        reward_risk_band,
        timing_score: timing,
    };

    // 推理轨迹：8 因子沿用旧名，其余全部带前缀；所有值都在 `[-1,1]` 内。
    let mut factor_scores: Vec<(String, f64)> = Vec::new();
    for name in meta::FACTOR_ORDER {
        if let Some(output) = per_symbol.and_then(|map| map.get(&crate::evidence::factor_evidence_name(name))) {
            factor_scores.push((name.to_string(), output.score.clamp(-1.0, 1.0)));
        }
    }
    for (index, name) in evidence_weights.names.iter().enumerate() {
        let masked = per_symbol
            .and_then(|map| map.get(name))
            .filter(|item| item.has_opinion())
            .map(|item| item.score)
            .unwrap_or(0.0);
        factor_scores.push((format!("ev.{name}"), masked.clamp(-1.0, 1.0)));
        let attention = output.attention.get(index).copied().unwrap_or(0.0) as f64;
        factor_scores.push((format!("att.{name}"), attention.clamp(0.0, 1.0)));
    }
    factor_scores.push(("think.consensus".into(), consensus.clamp(-1.0, 1.0)));
    factor_scores.push((
        "think.dispersion".into(),
        (output.dispersion as f64).clamp(0.0, 1.0),
    ));
    factor_scores.push(("think.mass".into(), (output.mass as f64).clamp(0.0, 1.0)));
    factor_scores.push(("think.timing".into(), timing.clamp(0.0, 1.0)));
    factor_scores.push((
        "think.target_atr_norm".into(),
        (output.plan.target_atr as f64 / thinking.max_target_atr as f64).clamp(0.0, 1.0),
    ));
    factor_scores.push((
        "think.eta_norm".into(),
        (output.plan.eta_bars as f64 / horizon as f64).clamp(0.0, 1.0),
    ));
    let offset_norm = if thinking.max_entry_offset_atr > 0.0 {
        output.plan.entry_offset_atr as f64 / thinking.max_entry_offset_atr as f64
    } else {
        0.0
    };
    factor_scores.push(("think.entry_offset_norm".into(), offset_norm.clamp(-1.0, 0.0)));
    factor_scores.push((
        "think.reward_risk_norm".into(),
        (reward_risk / 10.0).clamp(0.0, 1.0),
    ));
    factor_scores.push(("seq.p_up".into(), p_up));
    factor_scores.push(("seq.p_down".into(), p_down));
    factor_scores.push(("seq.p_flat".into(), p_flat));
    factor_scores.push(("seq.channel_version".into(), seq::CHANNEL_VERSION as f64));
    factor_scores.push(("seq.evidence_version".into(), EVIDENCE_VERSION as f64));
    factor_scores.extend(calibration_fields);

    let signal = Signal {
        symbol: symbol.symbol.clone(),
        action,
        score,
        expected_edge_bps,
        horizon_bars: horizon,
        max_hold_minutes: params.max_hold_minutes,
        direction_probs: [p_up, p_down, p_flat],
        direction_strength: meta::direction_strength(p_up, p_down),
        stop_atr_band,
        factor_scores,
        plan_band: Some(plan),
    };
    if signal.validate().is_err() {
        return Ok(None);
    }
    Ok(Some(signal))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weights::{
        sample_weights, CalibrationWeights, GateWeights, HeadWeights, MlpWeights, ThinkingParams,
        THINKING_FEATURES,
    };
    use nanoquant_model_sdk::{Bar, MarketContext, SymbolFeatures};
    use nanoquant_signals::declarative::DeclarativeSpec;
    use std::collections::BTreeMap;

    const HOUR_MS: i64 = 3_600_000;

    fn symbol(name: &str, prices: &[f64]) -> SymbolFeatures {
        SymbolFeatures {
            symbol: name.to_string(),
            candles_1h: prices
                .iter()
                .enumerate()
                .map(|(index, price)| Bar {
                    open_time: index as i64 * HOUR_MS,
                    close_time: (index as i64 + 1) * HOUR_MS,
                    open: *price,
                    high: price * 1.002,
                    low: price * 0.998,
                    close: *price,
                    volume: 100.0 + index as f64,
                })
                .collect(),
            spread_bps: Some(2.0),
            depth_usd: Some(500_000.0),
            quote_volume_24h: Some(1e8),
            listing_age_days: Some(365),
            cross_section_rank: Some(0.8),
            cross_section_zscore: Some(0.6),
            ..Default::default()
        }
    }

    fn frame(symbols: Vec<SymbolFeatures>) -> FeatureFrame {
        let as_of = symbols
            .first()
            .and_then(|symbol| symbol.candles_1h.last().map(|bar| bar.close_time))
            .unwrap_or(200 * HOUR_MS);
        FeatureFrame {
            as_of,
            mode: "replay".into(),
            symbols,
            market: MarketContext {
                regime: "range".into(),
                btc_return_24h: Some(2.0),
                universe_size: 1,
                median_spread_bps: Some(2.0),
            },
            ..Default::default()
        }
    }

    fn uptrend() -> Vec<f64> {
        (0..200).map(|index| 100.0 * 1.003f64.powi(index)).collect()
    }

    fn mlp(in_dim: usize, hidden: usize, out_dim: usize) -> MlpWeights {
        MlpWeights {
            in_dim,
            hidden_dim: hidden,
            out_dim,
            w1: vec![0.0; hidden * in_dim],
            b1: vec![0.0; hidden],
            w2: vec![0.0; out_dim * hidden],
            b2: vec![0.0; out_dim],
        }
    }

    fn evidence_weights(names: Vec<String>, head_in: usize) -> EvidenceWeights {
        let count = names.len();
        let encoder_out = 4;
        EvidenceWeights {
            version: EVIDENCE_VERSION,
            names,
            encoder: mlp(count * 2, 4, encoder_out),
            attention: GateWeights {
                in_dim: head_in,
                hidden_dim: 4,
                out_dim: count,
                w1: vec![0.0; 4 * head_in],
                b1: vec![0.0; 4],
                w2: vec![0.0; count * 4],
                b2: vec![0.0; count],
            },
            trunk: mlp(head_in + encoder_out + THINKING_FEATURES, 8, 8),
            head: HeadWeights {
                in_dim: 8,
                out_dim: 3,
                w: vec![0.0; 24],
                b: vec![1.0, 0.0, 0.0],
            },
            return_head: Some(HeadWeights {
                in_dim: 8,
                out_dim: 1,
                w: vec![0.0; 8],
                b: vec![1.5],
            }),
            plan_head: HeadWeights {
                in_dim: 8,
                out_dim: PLAN_HEAD_DIM,
                w: vec![0.0; 32],
                b: vec![1.0, 4.0f32.ln(), 0.0, 2.0],
            },
            thinking: ThinkingParams {
                min_consensus_conflict: 0.2,
                min_timing: 0.5,
                min_reward_risk: 1.0,
                max_entry_offset_atr: 1.0,
                max_target_atr: 4.0,
            },
            temperature: 1.0,
        }
    }

    fn base_weights() -> Weights {
        let mut weights = sample_weights();
        weights.interval_ms = HOUR_MS;
        weights.label.interval_ms = HOUR_MS;
        weights.threshold = 0.0;
        weights
    }

    fn field(signal: &Signal, name: &str) -> Option<f64> {
        signal
            .factor_scores
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| *value)
    }

    #[test]
    fn unified_path_emits_plan_and_reasoning_trace() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let mut weights = base_weights();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.evidence = Some(evidence_weights(engine.names(), head_in));
        weights.validate().unwrap();

        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let batch = evaluate_frame_unified(
            &input,
            &meta::MetaParams::default(),
            &weights,
            &engine,
        )
        .unwrap();
        let signal = batch.signals.first().expect("统一路径应产出信号");
        assert_eq!(signal.action, Action::Long);
        assert!(signal.validate().is_ok());
        let plan = signal.plan_band.expect("必须带模糊计划");
        assert!(plan.target_atr_band[0] > 0.0 && plan.target_atr_band[0] <= plan.target_atr_band[1]);
        assert!(plan.entry_offset_atr_band[1] <= 0.0);
        assert!(plan.timing_score >= 0.5);
        assert!(plan.expected_hold_bars_band[0] >= 1);
        assert!(plan.expected_hold_bars_band[0] <= plan.expected_hold_bars_band[1]);
        assert!(plan.expected_hold_bars_band[1] <= signal.horizon_bars);
        // min_reward_risk 门禁作用在点估计上，区间围绕点估计对称展开，中点即点估计；
        // 区间下沿随不确定度下探，不受门禁约束。
        let reward_risk_mid = (plan.reward_risk_band[0] + plan.reward_risk_band[1]) / 2.0;
        assert!(
            reward_risk_mid >= 1.0,
            "点估计必须满足 min_reward_risk 门禁: {reward_risk_mid}"
        );
        assert!(signal.direction_strength <= 3);

        assert!(field(signal, "ev.strategy.tsmom").unwrap() > 0.0);
        let attention_sum: f64 = signal
            .factor_scores
            .iter()
            .filter(|(name, _)| name.starts_with("att."))
            .map(|(_, value)| *value)
            .sum();
        assert!((attention_sum - 1.0).abs() < 1e-5, "{attention_sum}");
        assert!(field(signal, "think.consensus").unwrap() > 0.0);
        assert!(field(signal, "think.mass").unwrap() > 0.0);
        assert!(field(signal, "trend").is_some(), "8 因子沿用旧名");
        assert_eq!(field(signal, "seq.evidence_version"), Some(1.0));
    }

    #[test]
    fn conflicting_evidence_abstains() {
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.neg","kind":"factor","mode":"linear","bias":-0.8}]}"#,
        )
        .unwrap();
        let engine = EvidenceEngine::with_declarative(meta::MetaParams::default(), spec).unwrap();
        let mut weights = base_weights();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.evidence = Some(evidence_weights(vec!["custom.neg".to_string()], head_in));
        weights.validate().unwrap();
        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let params = meta::MetaParams::default();
        let batch = evaluate_frame_unified(&input, &params, &weights, &engine).unwrap();
        assert!(batch.signals.is_empty(), "证据看空而模型看多时必须弃权");

        // 把方向头改成看空后，证据与方向一致，应重新产出信号。
        let mut short = weights.clone();
        short.evidence.as_mut().unwrap().head.b = vec![0.0, 1.0, 0.0];
        let batch = evaluate_frame_unified(&input, &params, &short, &engine).unwrap();
        let signal = batch.signals.first().expect("方向一致时应产出信号");
        assert_eq!(signal.action, Action::Short);
        let plan = signal.plan_band.expect("方向一致时应带模糊计划");
        assert!(plan.target_atr_band[0] <= plan.target_atr_band[1]);
        assert!(plan.stop_atr_band[0] > 0.0);
    }

    #[test]
    fn missing_plugin_evidence_is_rejected() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let mut weights = base_weights();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        let mut names = engine.names();
        names.push("custom.absent".to_string());
        weights.evidence = Some(evidence_weights(names, head_in));
        weights.validate().unwrap();
        assert_eq!(
            engine.missing_evidence(&weights),
            vec!["custom.absent".to_string()]
        );
        assert!(engine.missing_evidence(&base_weights()).is_empty());

        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let error = evaluate_frame_unified(&input, &meta::MetaParams::default(), &weights, &engine)
            .unwrap_err();
        assert!(
            error.message.contains("custom.absent"),
            "错误信息应点名缺失的证据: {error:?}"
        );
    }

    #[test]
    fn timing_and_reward_risk_gates_abstain() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let params = meta::MetaParams::default();

        let mut low_timing = base_weights();
        let head_in = low_timing.encoder.pooled_dim + low_timing.context_mlp.out_dim;
        let mut evidence = evidence_weights(engine.names(), head_in);
        evidence.plan_head.b[3] = -5.0;
        low_timing.evidence = Some(evidence);
        let batch = evaluate_frame_unified(&input, &params, &low_timing, &engine).unwrap();
        assert!(batch.signals.is_empty(), "时机分不足时必须弃权");

        let mut low_rr = base_weights();
        let mut evidence = evidence_weights(engine.names(), head_in);
        evidence.plan_head.b[0] = -5.0;
        low_rr.evidence = Some(evidence);
        let batch = evaluate_frame_unified(&input, &params, &low_rr, &engine).unwrap();
        assert!(batch.signals.is_empty(), "盈亏比不足时必须弃权");
    }

    #[test]
    fn calibration_layer_keeps_contract_ranges() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let mut weights = base_weights();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.evidence = Some(evidence_weights(engine.names(), head_in));
        weights.calibration = Some(CalibrationWeights {
            margin_slope: 1.0,
            margin_intercept: 0.5,
            abs_return_slope: 0.0,
            global_hit_rate: 0.55,
            global_return_bps: 2.0,
            shrink_k: 200.0,
            min_p_dir: 0.5,
            min_expected_return_bps: 1.0,
            min_hit_rate: 0.5,
            per_symbol: BTreeMap::new(),
        });
        weights.label.version = seq::LABEL_VERSION;
        weights.validate().unwrap();
        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let batch = evaluate_frame_unified(
            &input,
            &meta::MetaParams::default(),
            &weights,
            &engine,
        )
        .unwrap();
        let signal = batch.signals.first().expect("校准层应放行");
        assert!(signal.validate().is_ok(), "校准字段必须满足契约值域");
        assert!(field(signal, "seq.p_dir").is_some());
        assert!(field(signal, "seq.expected_return_bps_x100").is_some());
        assert!(field(signal, "seq.expected_return_bps").is_none());
    }

    #[test]
    fn weights_without_evidence_keep_legacy_output() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let weights = base_weights();
        let input = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let params = meta::MetaParams::default();
        let legacy = crate::evaluate_frame_with_weights(&input, &params, Some(&weights)).unwrap();
        let routed = crate::evaluate_frame_with_plugins(&input, &params, Some(&weights), &engine).unwrap();
        assert_eq!(legacy, routed);
        assert!(legacy.signals.iter().all(|signal| signal.plan_band.is_none()));
    }

    #[test]
    fn weights_json_roundtrip_with_and_without_evidence() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let mut weights = base_weights();
        let head_in = weights.encoder.pooled_dim + weights.context_mlp.out_dim;
        weights.evidence = Some(evidence_weights(engine.names(), head_in));
        let text = serde_json::to_string(&weights).unwrap();
        let decoded = Weights::from_json(&text).unwrap();
        assert_eq!(decoded, weights);

        let legacy = base_weights();
        let text = serde_json::to_string(&legacy).unwrap();
        assert!(!text.contains("evidence"));
        let decoded = Weights::from_json(&text).unwrap();
        assert!(decoded.evidence.is_none());
    }

    #[test]
    fn evidence_dimension_errors_are_rejected() {
        let engine = EvidenceEngine::builtin(meta::MetaParams::default());
        let head_in = base_weights().encoder.pooled_dim + base_weights().context_mlp.out_dim;
        let mut weights = base_weights();

        let mut evidence = evidence_weights(engine.names(), head_in);
        evidence.encoder.in_dim += 2;
        weights.evidence = Some(evidence);
        assert!(weights.validate().is_err());

        let mut weights = base_weights();
        let mut evidence = evidence_weights(engine.names(), head_in);
        evidence.names.push("custom.dup".to_string());
        evidence.names.push("custom.dup".to_string());
        weights.evidence = Some(evidence);
        assert!(weights.validate().is_err());

        let mut weights = base_weights();
        let mut evidence = evidence_weights(engine.names(), head_in);
        evidence.thinking.min_timing = 1.5;
        weights.evidence = Some(evidence);
        assert!(weights.validate().is_err());

        let mut weights = base_weights();
        weights.evidence = Some(evidence_weights(engine.names(), head_in));
        weights.calibration = Some(CalibrationWeights {
            margin_slope: 1.0,
            margin_intercept: 0.5,
            abs_return_slope: 0.0,
            global_hit_rate: 0.55,
            global_return_bps: 2.0,
            shrink_k: 200.0,
            min_p_dir: 0.5,
            min_expected_return_bps: 1.0,
            min_hit_rate: 0.5,
            per_symbol: BTreeMap::new(),
        });
        weights.evidence.as_mut().unwrap().return_head = None;
        assert!(weights.validate().is_err(), "校准层必须有收益头");
    }

    #[test]
    fn forward_is_deterministic_and_attention_sums_to_one() {
        let evidence = vec![
            PluginOutput::new(0.6, 0.8, "a"),
            PluginOutput::neutral("b"),
            PluginOutput::unavailable("c"),
        ];
        let weights = evidence_weights(
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            24,
        );
        let seq_embedding = vec![0.1f32; 8];
        let ctx_embedding = vec![0.2f32; 16];
        let first = forward(&seq_embedding, &ctx_embedding, &evidence, &weights, 8.0);
        let second = forward(&seq_embedding, &ctx_embedding, &evidence, &weights, 8.0);
        assert_eq!(first, second);
        let sum: f32 = first.attention.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
        // 只有一条证据有观点：共识等于它的得分，分歧为 0。
        assert!((first.consensus - 0.6).abs() < 1e-5);
        assert!(first.dispersion.abs() < 1e-5);
        assert!(first.mass > 0.0);
    }
}
