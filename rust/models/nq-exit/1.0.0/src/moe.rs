//! Regime MoE: shared TCN trunk + 3 regime experts with softmax gate (Python parity forward).

use crate::heads::{forward_heads, HeadOutput};
use crate::nn::{gelu, linear, softmax};
use crate::tcn::tcn_trunk;
use crate::unified::{ExitOutput, CONTEXT_DIM};
use crate::weights::Weights;

pub struct RegimeMoe {
    pub weights: Weights,
}

impl RegimeMoe {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<ExitOutput, String> {
        let w = &self.weights;
        if c.len() != CONTEXT_DIM {
            return Err(format!("context dim expect {CONTEXT_DIM}, got {}", c.len()));
        }
        let emb = tcn_trunk(w, x)?;
        let last = &x[x.len() - CONTEXT_DIM..];
        let regime_in = [
            c[27],
            c[28],
            c[29],
            c[30],
            c[31],
            last[34],
            last[35],
            last[31] + last[32],
        ];
        let mut g = linear(w, "gate.0", &regime_in, 32)?;
        for v in &mut g {
            *v = gelu(*v);
        }
        let g_logits = linear(w, "gate.2", &g, 3)?;
        let gate = softmax(&g_logits);
        let mut base = emb;
        base.extend_from_slice(c);
        let mut outs: Vec<HeadOutput> = Vec::with_capacity(3);
        for i in 0..3 {
            outs.push(forward_heads(w, &format!("experts.{i}"), &base)?);
        }
        let mut logits = [0.0f32; 3];
        let mut quant = [0.0f32; 12];
        let mut mae = [0.0f32; 3];
        let mut hazard = vec![0.0f32; outs[0].hazard.len()];
        for i in 0..3 {
            let g = gate[i];
            for j in 0..3 {
                logits[j] += g * outs[i].logits[j];
            }
            for j in 0..12 {
                quant[j] += g * outs[i].quant[j];
            }
            for j in 0..3 {
                mae[j] += g * outs[i].mae[j];
            }
            for (dst, src) in hazard.iter_mut().zip(outs[i].hazard.iter()) {
                *dst += g * src;
            }
        }
        let probs = softmax(&logits);
        let mut gate_arr = [0.0f32; 8];
        gate_arr[..3].copy_from_slice(&gate);
        Ok(ExitOutput {
            p_hold: probs[2],
            p_reduce: probs[1],
            p_close: probs[0],
            logits,
            quant,
            mae,
            hazard,
            consensus: 0.0,
            dispersion: 0.0,
            gate: gate_arr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Fixture {
        x: Vec<f32>,
        c: Vec<f32>,
        logits: Vec<f32>,
        quant: Vec<f32>,
        mae: Vec<f32>,
        hazard: Vec<f32>,
        gate: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn moe_python_rust_parity() {
        let model = RegimeMoe::from_json_str(include_str!("../parity/moe_weights.json")).unwrap();
        let fx: FixtureFile = serde_json::from_str(include_str!("../parity/moe_fixture.json")).unwrap();
        let tol = 1e-5f32;
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (name, got, want) in [
                ("logits", out.logits.as_slice(), f.logits.as_slice()),
                ("quant", out.quant.as_slice(), f.quant.as_slice()),
                ("mae", out.mae.as_slice(), f.mae.as_slice()),
                ("hazard", out.hazard.as_slice(), f.hazard.as_slice()),
                ("gate", out.gate[..3].as_ref(), f.gate.as_slice()),
            ] {
                assert_eq!(got.len(), want.len(), "fixture {i} {name} len");
                for (a, b) in got.iter().zip(want) {
                    let d = (a - b).abs();
                    assert!(d <= tol, "fixture {i} {name}: got {a} want {b} diff {d}");
                }
            }
        }
    }
}
