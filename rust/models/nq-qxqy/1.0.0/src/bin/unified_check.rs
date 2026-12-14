//! 统一路径前向核对：读取 Python 侧导出的输入，用 Rust 权重与前向实现计算并输出。
//!
//! 用法：`unified-check <weights.json> <input.json> <output.json>`
//!
//! `input.json`：`{"horizon_bars": 8, "cases": [{"seq": [[f32;7];128], "ctx": [f32;14],
//! "evidence": [[score, confidence]; n]}]}`（seq/ctx 为未归一化的原始值）。
//! 输出包含编码器池化、上下文嵌入、方向概率、收益、计划与思考量，供与 Python 逐值比对。

use std::path::Path;

use nanoquant_signals::plugin::PluginOutput;
use nq_qxqy::{tcn, unified, weights::Weights};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Case {
    /// 未归一化的原始通道；缺失值在 JSON 里是 `null`（与特征帧一致），按非有限值处理。
    seq: Vec<[Option<f32>; 7]>,
    ctx: Vec<Option<f32>>,
    evidence: Vec<[f32; 2]>,
}

#[derive(Deserialize)]
struct Input {
    horizon_bars: f32,
    cases: Vec<Case>,
}

#[derive(Serialize)]
struct CaseOutput {
    pooled: Vec<f32>,
    ctx_emb: Vec<f32>,
    probabilities: Vec<f32>,
    return_atr: Option<f32>,
    target_atr: f32,
    eta_bars: f32,
    entry_offset_atr: f32,
    timing: f32,
    consensus: f32,
    dispersion: f32,
    mass: f32,
    attention: Vec<f32>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("用法: unified-check <weights.json> <input.json> <output.json>");
        std::process::exit(2);
    }
    let weights = match Weights::load(Path::new(&args[1])) {
        Ok(weights) => weights,
        Err(error) => {
            eprintln!("权重非法: {error}");
            std::process::exit(1);
        }
    };
    let Some(evidence_weights) = weights.evidence.as_ref() else {
        eprintln!("权重缺少 evidence 分支");
        std::process::exit(1);
    };
    let input: Input = match serde_json::from_str(&std::fs::read_to_string(&args[2]).unwrap()) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("输入非法: {error}");
            std::process::exit(1);
        }
    };
    let mut out = Vec::with_capacity(input.cases.len());
    for case in &input.cases {
        let seq: Vec<[f32; 7]> = case
            .seq
            .iter()
            .map(|row| row.map(|value| value.unwrap_or(f32::NAN)))
            .collect();
        let ctx: Vec<f32> = case
            .ctx
            .iter()
            .map(|value| value.unwrap_or(f32::NAN))
            .collect();
        let seq_norm = tcn::normalize_seq(&seq, &weights.norm);
        let ctx_norm = tcn::normalize_context(&ctx, &weights.norm);
        let pooled = tcn::encoder_forward(&seq_norm, &weights.encoder);
        let ctx_emb = tcn::mlp_forward(&ctx_norm, &weights.context_mlp);
        let evidence: Vec<PluginOutput> = case
            .evidence
            .iter()
            .map(|pair| PluginOutput::new(pair[0] as f64, pair[1] as f64, "check"))
            .collect();
        let result = unified::forward(
            &pooled,
            &ctx_emb,
            &evidence,
            evidence_weights,
            input.horizon_bars,
        );
        out.push(CaseOutput {
            pooled,
            ctx_emb,
            probabilities: result.probabilities,
            return_atr: result.return_atr,
            target_atr: result.plan.target_atr,
            eta_bars: result.plan.eta_bars,
            entry_offset_atr: result.plan.entry_offset_atr,
            timing: result.plan.timing,
            consensus: result.consensus,
            dispersion: result.dispersion,
            mass: result.mass,
            attention: result.attention,
        });
    }
    std::fs::write(&args[3], serde_json::to_string(&out).unwrap()).unwrap();
}
