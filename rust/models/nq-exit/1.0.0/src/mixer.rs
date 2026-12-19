//! MLP-Mixer exit model: patch token mixing + channel mixing (Python parity forward).

use crate::heads::forward_heads;
use crate::nn::{gelu, layer_norm, linear, softmax};
use crate::tcn::{CHANNELS, SEQ_LEN};
use crate::unified::{ExitOutput, CONTEXT_DIM};
use crate::weights::Weights;

const PATCH: usize = 10;
const NUM_PATCH: usize = SEQ_LEN / PATCH; // 12
const HID: usize = 64;
const LAYERS: usize = 3;
const PROJ_DIM: usize = 64;

pub struct MixerExit {
    pub weights: Weights,
}

impl MixerExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<ExitOutput, String> {
        let w = &self.weights;
        if c.len() != CONTEXT_DIM {
            return Err(format!("context dim expect {CONTEXT_DIM}, got {}", c.len()));
        }
        if x.len() != SEQ_LEN * CHANNELS {
            return Err("mixer: bad sequence length".into());
        }
        // Patch tokens: flatten each 10-step x 36-channel patch in time-major order.
        let mut tok = vec![0.0f32; NUM_PATCH * HID];
        for p in 0..NUM_PATCH {
            let patch = &x[p * PATCH * CHANNELS..(p + 1) * PATCH * CHANNELS];
            let e = linear(w, "patch_embed", patch, HID)?;
            tok[p * HID..(p + 1) * HID].copy_from_slice(&e);
        }
        for _ in 0..LAYERS {
            // token mixing: LayerNorm over hidden per patch, then MLP across patches.
            let mut normed = vec![0.0f32; NUM_PATCH * HID];
            for p in 0..NUM_PATCH {
                let n = layer_norm(w, "token_norm", &tok[p * HID..(p + 1) * HID], 1e-5)?;
                normed[p * HID..(p + 1) * HID].copy_from_slice(&n);
            }
            let w0 = w.tensor("token_mlp.0.weight")?;
            let b0 = w.tensor("token_mlp.0.bias")?;
            let w2 = w.tensor("token_mlp.2.weight")?;
            let b2 = w.tensor("token_mlp.2.bias")?;
            if w0.len() != NUM_PATCH * NUM_PATCH || w2.len() != NUM_PATCH * NUM_PATCH {
                return Err("mixer: token_mlp shape mismatch".into());
            }
            let mut new_tok = tok.clone();
            for j in 0..HID {
                let col: [f32; NUM_PATCH] = std::array::from_fn(|p| normed[p * HID + j]);
                let mut mid = [0.0f32; NUM_PATCH];
                for o in 0..NUM_PATCH {
                    let mut acc = b0[o];
                    for (i, v) in col.iter().enumerate() {
                        acc += w0[o * NUM_PATCH + i] * v;
                    }
                    mid[o] = gelu(acc);
                }
                for o in 0..NUM_PATCH {
                    let mut acc = b2[o];
                    for (i, v) in mid.iter().enumerate() {
                        acc += w2[o * NUM_PATCH + i] * v;
                    }
                    new_tok[o * HID + j] += acc;
                }
            }
            tok = new_tok;
            // channel mixing: LayerNorm over hidden per patch, MLP hidden->2*hidden->hidden.
            let mut next = tok.clone();
            for p in 0..NUM_PATCH {
                let n = layer_norm(w, "chan_norm", &tok[p * HID..(p + 1) * HID], 1e-5)?;
                let mut h = linear(w, "chan_mlp.0", &n, HID * 2)?;
                for v in &mut h {
                    *v = gelu(*v);
                }
                let h = linear(w, "chan_mlp.2", &h, HID)?;
                for j in 0..HID {
                    next[p * HID + j] += h[j];
                }
            }
            tok = next;
        }
        let emb = linear(w, "proj", &tok, PROJ_DIM)?;
        let mut inp = emb;
        inp.extend_from_slice(c);
        let o = forward_heads(w, "heads", &inp)?;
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
    fn mixer_python_rust_parity() {
        let model =
            MixerExit::from_json_str(include_str!("../parity/mlp_mixer_weights.json")).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/mlp_mixer_fixture.json")).unwrap();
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
