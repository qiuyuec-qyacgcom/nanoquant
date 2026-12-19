//! N-HiTS multi-rate hierarchical exit model (Python parity forward).

use crate::nn::{linear, relu_in_place};
use crate::p2_heads::{forward_p2_heads, P2HeadOutput};
use crate::tcn::{CHANNELS, SEQ_LEN};
use crate::unified::CONTEXT_DIM;
use crate::weights::Weights;

const HIDDEN: usize = 128;
const EMB: usize = 96;
const L: usize = SEQ_LEN * CHANNELS;
const RATES: [usize; 3] = [1, 2, 4];

pub struct NHitsExit {
    pub weights: Weights,
}

impl NHitsExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<P2HeadOutput, String> {
        let w = &self.weights;
        if x.len() != L || c.len() != CONTEXT_DIM {
            return Err("nhits: bad input shape".into());
        }
        let mut r = x.to_vec();
        let mut f = vec![0.0f32; EMB];
        for (i, rate) in RATES.into_iter().enumerate() {
            // Input x is [T, C]. Replicate-pad time to a multiple of rate, average pool,
            // per-step linear C -> HIDDEN, then temporal mean.
            let pad = SEQ_LEN % rate;
            let padded_len = SEQ_LEN + pad;
            let pooled_len = padded_len / rate;
            let mut mean_in = vec![0.0f32; CHANNELS];
            for p in 0..pooled_len {
                let mut acc = [0.0f32; CHANNELS];
                for k in 0..rate {
                    let src = (p * rate + k).min(SEQ_LEN - 1);
                    for ch in 0..CHANNELS {
                        acc[ch] += x[src * CHANNELS + ch];
                    }
                }
                for ch in 0..CHANNELS {
                    mean_in[ch] += acc[ch] / rate as f32;
                }
            }
            for value in &mut mean_in {
                *value /= pooled_len as f32;
            }
            let mut h = linear(w, &format!("in_proj.{i}"), &mean_in, HIDDEN)?;
            let mut h1 = linear(w, &format!("fcs.{i}.0"), &h, HIDDEN)?;
            relu_in_place(&mut h1);
            let mut h2 = linear(w, &format!("fcs.{i}.2"), &h1, HIDDEN)?;
            relu_in_place(&mut h2);
            h = h2;
            let back = linear(w, &format!("back.{i}"), &h, L)?;
            for (ri, bi) in r.iter_mut().zip(back.iter()) {
                *ri -= *bi;
            }
            let fore = linear(w, &format!("fore.{i}"), &h, EMB)?;
            for (fi, vi) in f.iter_mut().zip(fore.iter()) {
                *fi += *vi;
            }
        }
        forward_p2_heads(w, &f, c)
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
    fn nhits_python_rust_parity() {
        let Ok(weights) = std::fs::read_to_string(format!(
            "{}/parity/nhits_weights.json",
            env!("CARGO_MANIFEST_DIR")
        )) else {
            return;
        };
        let model = NHitsExit::from_json_str(&weights).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/nhits_fixture.json")).unwrap();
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
