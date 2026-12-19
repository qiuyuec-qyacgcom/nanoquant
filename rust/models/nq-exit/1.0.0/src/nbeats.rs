//! N-BEATS residual basis-block exit model (Python parity forward).

use crate::nn::{linear, relu_in_place};
use crate::p2_heads::{forward_p2_heads, P2HeadOutput};
use crate::tcn::{CHANNELS, SEQ_LEN};
use crate::unified::CONTEXT_DIM;
use crate::weights::Weights;

const HIDDEN: usize = 128;
const EMB: usize = 96;
const BLOCKS: usize = 3;
const L: usize = SEQ_LEN * CHANNELS;

pub struct NBeatsExit {
    pub weights: Weights,
}

impl NBeatsExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<P2HeadOutput, String> {
        let w = &self.weights;
        if x.len() != L || c.len() != CONTEXT_DIM {
            return Err("nbeats: bad input shape".into());
        }
        let mut r = x.to_vec();
        let mut f = vec![0.0f32; EMB];
        for i in 0..BLOCKS {
            let mut h = linear(w, &format!("fc1.{i}"), &r, HIDDEN)?;
            relu_in_place(&mut h);
            let mut h2 = linear(w, &format!("fc2.{i}"), &h, HIDDEN)?;
            relu_in_place(&mut h2);
            let mut h3 = linear(w, &format!("fc3.{i}"), &h2, HIDDEN)?;
            relu_in_place(&mut h3);
            let back = linear(w, &format!("back.{i}"), &h3, L)?;
            for (ri, bi) in r.iter_mut().zip(back.iter()) {
                *ri -= *bi;
            }
            let fore = linear(w, &format!("fore.{i}"), &h3, EMB)?;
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
    fn nbeats_python_rust_parity() {
        let Ok(weights) = std::fs::read_to_string(format!(
            "{}/parity/nbeats_weights.json",
            env!("CARGO_MANIFEST_DIR")
        )) else {
            return;
        };
        let model = NBeatsExit::from_json_str(&weights).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/nbeats_fixture.json")).unwrap();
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
