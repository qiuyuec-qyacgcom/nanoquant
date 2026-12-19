//! Direct expected-utility regression exit model (Python parity forward).
//! Outputs 3 utility values in scaled bps (`U * 1e4`) for CLOSE / REDUCE / HOLD.

use crate::nn::{gelu, layer_norm, linear};
use crate::tcn::tcn_trunk;
use crate::unified::CONTEXT_DIM;
use crate::weights::Weights;

const CTX_HIDDEN: usize = 32;
const HIDDEN: usize = 64;

pub struct UtilityExit {
    pub weights: Weights,
}

impl UtilityExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<[f32; 3], String> {
        let w = &self.weights;
        if c.len() != CONTEXT_DIM {
            return Err(format!("context dim expect {CONTEXT_DIM}, got {}", c.len()));
        }
        let emb = tcn_trunk(w, x)?;
        let mut ch = linear(w, "ctx.0", c, CTX_HIDDEN)?;
        ch = layer_norm(w, "ctx.1", &ch, 1e-5)?;
        for v in &mut ch {
            *v = gelu(*v);
        }
        let mut input = emb;
        input.extend_from_slice(&ch);
        let mut h = linear(w, "net.0", &input, HIDDEN)?;
        h = layer_norm(w, "net.1", &h, 1e-5)?;
        for v in &mut h {
            *v = gelu(*v);
        }
        let mut h2 = linear(w, "net.3", &h, HIDDEN)?;
        for v in &mut h2 {
            *v = gelu(*v);
        }
        let out = linear(w, "head", &h2, 3)?;
        let mut utilities = [0.0f32; 3];
        utilities.copy_from_slice(&out);
        Ok(utilities)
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
        utilities: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn utility_python_rust_parity() {
        let model =
            UtilityExit::from_json_str(include_str!("../parity/utility_weights.json")).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/utility_fixture.json")).unwrap();
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (a, b) in out.iter().zip(&f.utilities) {
                assert!((a - b).abs() <= 1e-3, "fixture {i}: got {a} want {b}");
            }
        }
    }
}
