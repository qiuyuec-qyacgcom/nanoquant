//! GBDT tree evaluator for NQ-Exit. Feature vector = last bar channels + context (72 dims).

use crate::nn::softmax;
use crate::tcn::CHANNELS;
use crate::unified::CONTEXT_DIM;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Tree {
    Leaf { leaf: f32 },
    Split {
        f: usize,
        #[serde(rename = "thr")]
        thr: f32,
        left: Box<Tree>,
        right: Box<Tree>,
    },
}

impl Tree {
    pub fn eval(&self, x: &[f32]) -> Result<f32, String> {
        match self {
            Tree::Leaf { leaf } => Ok(*leaf),
            Tree::Split { f, thr, left, right } => {
                let v = x.get(*f).ok_or_else(|| format!("gbdt feature {f} out of range"))?;
                if *v <= *thr {
                    left.eval(x)
                } else {
                    right.eval(x)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GbdtModel {
    pub model: String,
    pub trees: Vec<Vec<Tree>>,
    pub lr: f32,
}

impl GbdtModel {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    pub fn predict_features(&self, feat: &[f32]) -> Result<[f32; 3], String> {
        if self.trees.len() != 3 {
            return Err(format!("gbdt expect 3 class trees, got {}", self.trees.len()));
        }
        let mut raw = [0.0f32; 3];
        for (c, class_trees) in self.trees.iter().enumerate() {
            let mut acc = 0.0f32;
            for t in class_trees {
                acc += t.eval(feat)?;
            }
            raw[c] = self.lr * acc;
        }
        Ok(raw)
    }

    pub fn predict_last_bar_ctx(
        &self,
        x: &[f32],
        c: &[f32],
    ) -> Result<[f32; 3], String> {
        if x.len() < CHANNELS || c.len() != CONTEXT_DIM {
            return Err("gbdt: bad input shape".into());
        }
        let mut feat = Vec::with_capacity(CHANNELS + CONTEXT_DIM);
        feat.extend_from_slice(&x[x.len() - CHANNELS..]);
        feat.extend_from_slice(c);
        self.predict_features(&feat)
    }

    pub fn predict_probabilities(&self, feat: &[f32]) -> Result<[f32; 3], String> {
        let logits = self.predict_features(feat)?;
        let p = softmax(&logits);
        Ok([p[0], p[1], p[2]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Fixture {
        last: Vec<f32>,
        logits: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn gbdt_python_rust_parity() {
        let model =
            GbdtModel::from_json_str(include_str!("../parity/gbdt_weights.json")).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/gbdt_fixture.json")).unwrap();
        for (i, f) in fx.fixtures.iter().enumerate() {
            let got = model.predict_features(&f.last).unwrap();
            for (a, b) in got.iter().zip(&f.logits) {
                assert!((a - b).abs() <= 1e-5, "fixture {i}: got {a} want {b}");
            }
        }
    }
}
