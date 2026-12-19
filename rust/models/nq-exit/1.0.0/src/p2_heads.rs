//! Phase 2 shared output heads: net Linear -> LayerNorm -> GELU -> policy/quant/hazard.

use crate::nn::{gelu, layer_norm, linear};
use crate::unified::HAZARD_BARS;
use crate::weights::Weights;

pub struct P2HeadOutput {
    pub logits: [f32; 3],
    pub quant: [f32; 3],
    pub hazard: Vec<f32>,
}

pub fn forward_p2_heads(
    w: &Weights,
    emb: &[f32],
    c: &[f32],
) -> Result<P2HeadOutput, String> {
    let mut input = emb.to_vec();
    input.extend_from_slice(c);
    let mut h = linear(w, "heads.net.0", &input, 96)?;
    h = layer_norm(w, "heads.net.1", &h, 1e-5)?;
    for v in &mut h {
        *v = gelu(*v);
    }
    let lv = linear(w, "heads.policy", &h, 3)?;
    let qv = linear(w, "heads.quant", &h, 3)?;
    let hazard = linear(w, "heads.hazard", &h, HAZARD_BARS * 2)?;
    let mut logits = [0.0f32; 3];
    logits.copy_from_slice(&lv);
    let mut quant = [0.0f32; 3];
    quant.copy_from_slice(&qv);
    Ok(P2HeadOutput { logits, quant, hazard })
}
