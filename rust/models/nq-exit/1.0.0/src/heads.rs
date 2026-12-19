//! Shared multi-head output block: Linear -> LayerNorm -> GELU -> {policy, quant, mae, hazard}.

use crate::nn::{gelu, layer_norm, linear};
use crate::weights::Weights;
use crate::unified::HAZARD_BARS;

pub const HEAD_HIDDEN: usize = 96;

#[derive(Debug, Clone)]
pub struct HeadOutput {
    pub logits: [f32; 3],
    pub quant: [f32; 12],
    pub mae: [f32; 3],
    pub hazard: Vec<f32>,
}

/// `prefix` is the PyTorch module prefix, e.g. `"heads"` or `"experts.0"`.
pub fn forward_heads(w: &Weights, prefix: &str, input: &[f32]) -> Result<HeadOutput, String> {
    let mut h = linear(w, &format!("{prefix}.trunk.0"), input, HEAD_HIDDEN)?;
    h = layer_norm(w, &format!("{prefix}.trunk.1"), &h, 1e-5)?;
    for v in &mut h {
        *v = gelu(*v);
    }
    let logits_v = linear(w, &format!("{prefix}.policy"), &h, 3)?;
    let quant_v = linear(w, &format!("{prefix}.quant"), &h, 12)?;
    let mae_v = linear(w, &format!("{prefix}.mae"), &h, 3)?;
    let hazard = linear(w, &format!("{prefix}.hazard"), &h, HAZARD_BARS * 2)?;
    let mut logits = [0.0f32; 3];
    logits.copy_from_slice(&logits_v);
    let mut quant = [0.0f32; 12];
    quant.copy_from_slice(&quant_v);
    let mut mae = [0.0f32; 3];
    mae.copy_from_slice(&mae_v);
    Ok(HeadOutput { logits, quant, mae, hazard })
}
