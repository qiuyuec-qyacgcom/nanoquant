//! Independent discrete-time competing-risk Hazard model (TCN conv backbone + MLP head).

use crate::nn::{conv1d_k3_dilated, gelu, layer_norm, linear, relu_in_place};
use crate::tcn::{CHANNELS, SEQ_LEN, TCN_HIDDEN};
use crate::unified::{CONTEXT_DIM, HAZARD_BARS};
use crate::weights::Weights;

pub struct HazardNet {
    pub weights: Weights,
}

#[derive(Debug, Clone)]
pub struct HazardOutput {
    pub logits: [f32; 3],
    pub quant: [f32; 3],
    pub hazard: Vec<f32>,
}

impl HazardNet {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<HazardOutput, String> {
        let w = &self.weights;
        if x.len() != SEQ_LEN * CHANNELS || c.len() != CONTEXT_DIM {
            return Err("hazard_net: bad input shape".into());
        }
        let mut h = vec![0.0f32; CHANNELS * SEQ_LEN];
        for t in 0..SEQ_LEN {
            for ch in 0..CHANNELS {
                h[ch * SEQ_LEN + t] = x[t * CHANNELS + ch];
            }
        }
        let mut in_ch = CHANNELS;
        for (i, d) in [1usize, 2, 4].into_iter().enumerate() {
            let mut out = conv1d_k3_dilated(
                w,
                &format!("convs.{i}"),
                &h,
                in_ch,
                TCN_HIDDEN,
                SEQ_LEN,
                d,
            )?;
            relu_in_place(&mut out);
            h = out;
            in_ch = TCN_HIDDEN;
        }
        let mut emb = Vec::with_capacity(TCN_HIDDEN * 2);
        for ch in 0..TCN_HIDDEN {
            emb.push(h[ch * SEQ_LEN + SEQ_LEN - 1]);
        }
        for ch in 0..TCN_HIDDEN {
            let sum: f32 = h[ch * SEQ_LEN..(ch + 1) * SEQ_LEN].iter().sum();
            emb.push(sum / SEQ_LEN as f32);
        }
        emb.extend_from_slice(c);
        let mut z = linear(w, "heads.net.0", &emb, 96)?;
        z = layer_norm(w, "heads.net.1", &z, 1e-5)?;
        for v in &mut z {
            *v = gelu(*v);
        }
        let logits_v = linear(w, "heads.policy", &z, 3)?;
        let quant_v = linear(w, "heads.quant", &z, 3)?;
        let hazard = linear(w, "heads.hazard", &z, HAZARD_BARS * 2)?;
        let mut logits = [0.0f32; 3];
        logits.copy_from_slice(&logits_v);
        let mut quant = [0.0f32; 3];
        quant.copy_from_slice(&quant_v);
        Ok(HazardOutput { logits, quant, hazard })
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
        hazard: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn hazard_net_python_rust_parity() {
        let model =
            HazardNet::from_json_str(include_str!("../parity/hazard_net_weights.json")).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/hazard_net_fixture.json")).unwrap();
        let tol = 1e-5f32;
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (name, got, want) in [
                ("logits", out.logits.as_slice(), f.logits.as_slice()),
                ("quant", out.quant.as_slice(), f.quant.as_slice()),
                ("hazard", out.hazard.as_slice(), f.hazard.as_slice()),
            ] {
                for (a, b) in got.iter().zip(want) {
                    let d = (a - b).abs();
                    assert!(d <= tol, "fixture {i} {name}: got {a} want {b} diff {d}");
                }
            }
        }
    }
}
