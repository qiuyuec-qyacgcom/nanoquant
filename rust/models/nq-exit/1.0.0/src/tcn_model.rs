//! TCNUni: TCN trunk + context + shared output heads (Python parity forward).

use crate::heads::forward_heads;
use crate::nn::softmax;
use crate::tcn::tcn_trunk;
use crate::unified::{ExitOutput, CONTEXT_DIM};
use crate::weights::Weights;

pub struct TcnExit {
    pub weights: Weights,
}

impl TcnExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<ExitOutput, String> {
        if c.len() != CONTEXT_DIM {
            return Err(format!("context dim expect {CONTEXT_DIM}, got {}", c.len()));
        }
        let emb = tcn_trunk(&self.weights, x)?;
        let mut input = emb;
        input.extend_from_slice(c);
        let o = forward_heads(&self.weights, "heads", &input)?;
        let probs = softmax(&o.logits);
        Ok(ExitOutput {
            p_hold: probs[2],
            p_reduce: probs[1],
            p_close: probs[0],
            logits: o.logits,
            quant: o.quant,
            mae: o.mae,
            hazard: o.hazard,
            consensus: 0.0,
            dispersion: 0.0,
            gate: [0.0; 8],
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
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn tcn_python_rust_parity() {
        let model = TcnExit::from_json_str(include_str!("../parity/tcn_weights.json")).unwrap();
        let fx: FixtureFile = serde_json::from_str(include_str!("../parity/tcn_fixture.json")).unwrap();
        let tol = 1e-5f32;
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (name, got, want) in [
                ("logits", out.logits.as_slice(), f.logits.as_slice()),
                ("quant", out.quant.as_slice(), f.quant.as_slice()),
                ("mae", out.mae.as_slice(), f.mae.as_slice()),
                ("hazard", out.hazard.as_slice(), f.hazard.as_slice()),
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
