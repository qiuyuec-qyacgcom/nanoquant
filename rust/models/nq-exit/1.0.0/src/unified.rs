//! Unified evidence-gated multi-head exit model (Python parity forward).

use crate::nn::{gelu, layer_norm, linear, softmax};
use crate::tcn::{tcn_trunk, TCN_EMB_DIM, SEQ_LEN, CHANNELS};
use crate::weights::Weights;

pub const EVIDENCE_COUNT: usize = 8;
pub const HAZARD_BARS: usize = 60;
pub const CONTEXT_DIM: usize = 36;

#[derive(Debug, Clone)]
pub struct ExitOutput {
    pub p_hold: f32,
    pub p_reduce: f32,
    pub p_close: f32,
    pub logits: [f32; 3],
    pub quant: [f32; 12],
    pub mae: [f32; 3],
    pub hazard: Vec<f32>,
    pub consensus: f32,
    pub dispersion: f32,
    pub gate: [f32; EVIDENCE_COUNT],
}

pub struct UnifiedExit {
    pub weights: Weights,
}

impl UnifiedExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<ExitOutput, String> {
        let w = &self.weights;
        if c.len() != CONTEXT_DIM {
            return Err(format!("context dim expect {CONTEXT_DIM}, got {}", c.len()));
        }
        let emb = tcn_trunk(w, x)?;
        if emb.len() != TCN_EMB_DIM {
            return Err("unexpected tcn embedding dim".into());
        }
        let ev = build_evidence(x, c)?; // [E][3]
        let mut ev_h = vec![0.0f32; EVIDENCE_COUNT * 8];
        for e in 0..EVIDENCE_COUNT {
            let mut h = linear(w, "ev_proj.0", &ev[e], 8)?;
            for v in &mut h {
                *v = gelu(*v);
            }
            let h = linear(w, "ev_enc.0", &h, 16)?;
            let h: Vec<f32> = h.into_iter().map(gelu).collect();
            let h = linear(w, "ev_enc.2", &h, 8)?;
            let h: Vec<f32> = h.into_iter().map(gelu).collect();
            ev_h[e * 8..(e + 1) * 8].copy_from_slice(&h);
        }
        let mut gate_in = Vec::with_capacity(TCN_EMB_DIM + CONTEXT_DIM);
        gate_in.extend_from_slice(&emb);
        gate_in.extend_from_slice(c);
        let mut g = linear(w, "gate.0", &gate_in, 32)?;
        for v in &mut g {
            *v = gelu(*v);
        }
        let g_logits = linear(w, "gate.2", &g, EVIDENCE_COUNT)?;
        let att = softmax(&g_logits);
        let mut wts = [0.0f32; EVIDENCE_COUNT];
        let mut wsum = 0.0f32;
        for e in 0..EVIDENCE_COUNT {
            // ev[e] = [score, confidence, availability]
            wts[e] = att[e] * ev[e][1] * ev[e][2];
            wsum += wts[e];
        }
        if wsum > 0.0 {
            for v in &mut wts {
                *v /= wsum;
            }
        }
        let mut consensus = 0.0f32;
        for e in 0..EVIDENCE_COUNT {
            consensus += wts[e] * ev[e][0];
        }
        let mut var = 0.0f32;
        for e in 0..EVIDENCE_COUNT {
            let d = ev[e][0] - consensus;
            var += wts[e] * d * d;
        }
        let dispersion = var.max(0.0).sqrt();
        let mut ev_vec = [0.0f32; 8];
        for e in 0..EVIDENCE_COUNT {
            for j in 0..8 {
                ev_vec[j] += wts[e] * ev_h[e * 8 + j];
            }
        }
        let mut fuse_in = Vec::with_capacity(TCN_EMB_DIM + CONTEXT_DIM + 8 + 2);
        fuse_in.extend_from_slice(&emb);
        fuse_in.extend_from_slice(c);
        fuse_in.extend_from_slice(&ev_vec);
        fuse_in.push(consensus);
        fuse_in.push(dispersion);
        let mut h = linear(w, "fuse.0", &fuse_in, 96)?;
        h = layer_norm(w, "fuse.1", &h, 1e-5)?;
        for v in &mut h {
            *v = gelu(*v);
        }
        let mut logits_v = linear(w, "policy", &h, 3)?;
        let protect_gain = w.scalar("protect_gain")?;
        let protect = protect_gain * dispersion.clamp(0.0, 1.0);
        logits_v[0] -= protect;
        logits_v[1] += 0.5 * protect;
        logits_v[2] += 0.5 * protect;
        let logits = [logits_v[0], logits_v[1], logits_v[2]];
        let probs = softmax(&logits);
        let quant_v = linear(w, "quant", &h, 12)?;
        let mae_v = linear(w, "mae", &h, 3)?;
        let hazard = linear(w, "hazard", &h, HAZARD_BARS * 2)?;
        let mut quant = [0.0f32; 12];
        quant.copy_from_slice(&quant_v);
        let mut mae = [0.0f32; 3];
        mae.copy_from_slice(&mae_v);
        let mut gate = [0.0f32; EVIDENCE_COUNT];
        gate.copy_from_slice(&att);
        Ok(ExitOutput {
            p_hold: probs[2],
            p_reduce: probs[1],
            p_close: probs[0],
            logits,
            quant,
            mae,
            hazard,
            consensus,
            dispersion,
            gate,
        })
    }
}

fn build_evidence(x: &[f32], c: &[f32]) -> Result<[[f32; 3]; EVIDENCE_COUNT], String> {
    if x.len() != SEQ_LEN * CHANNELS {
        return Err(format!("sequence expect {}, got {}", SEQ_LEN * CHANNELS, x.len()));
    }
    let base = (SEQ_LEN - 1) * CHANNELS;
    let last = &x[base..base + CHANNELS];
    let s = [
        (last[4] * 2.0 + 0.5 * (last[15] - last[16])).tanh(),
        -(last[17] + 0.5 * last[19]).tanh(),
        (last[13] + last[14]).tanh(),
        (last[11] + (last[10] - 0.5)).tanh(),
        (last[25] + last[28] + last[29]).tanh(),
        -(last[30]).tanh(),
        (-0.5 * c[9] + 0.2 * c[6]).tanh(),
        (last[31] + last[32] + last[34] + last[35]).tanh(),
    ];
    let avail = [
        1.0f32,
        1.0,
        1.0,
        if (last[10].abs() + last[11].abs()) > 1e-4 { 1.0 } else { 0.0 },
        if (last[25].abs() + last[28].abs() + last[29].abs()) > 1e-4 { 1.0 } else { 0.0 },
        if last[30].abs() > 1e-4 { 1.0 } else { 0.0 },
        1.0,
        if (last[31].abs() + last[32].abs()) > 1e-4 { 1.0 } else { 0.0 },
    ];
    let mut out = [[0.0f32; 3]; EVIDENCE_COUNT];
    for e in 0..EVIDENCE_COUNT {
        let conf = avail[e] * (0.3 + 0.7 * s[e].abs().clamp(0.0, 1.0));
        out[e] = [s[e], conf, avail[e]];
    }
    Ok(out)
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
        consensus: f32,
        dispersion: f32,
        gate: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn unified_python_rust_parity() {
        let weights = include_str!("../parity/unified_weights.json");
        let files = include_str!("../parity/unified_fixture.json");
        let model = UnifiedExit::from_json_str(weights).unwrap();
        let fx: FixtureFile = serde_json::from_str(files).unwrap();
        let tol = 1e-5f32;
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            let check = |name: &str, got: &[f32], want: &[f32]| {
                for (a, b) in got.iter().zip(want) {
                    let d = (a - b).abs();
                    assert!(d <= tol, "fixture {i} {name}: got {a} want {b} diff {d}");
                }
                assert_eq!(got.len(), want.len(), "fixture {i} {name} len");
            };
            check("logits", &out.logits, &f.logits);
            check("quant", &out.quant, &f.quant);
            check("mae", &out.mae, &f.mae);
            check("hazard", &out.hazard, &f.hazard);
            check("gate", &out.gate, &f.gate);
            assert!((out.consensus - f.consensus).abs() <= tol);
            assert!((out.dispersion - f.dispersion).abs() <= tol);
        }
    }
}
