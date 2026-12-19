//! Weight manifest loader for NQ-Exit model crates.

use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
struct RawTensor {
    shape: Vec<usize>,
    data: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct RawWeights {
    model: String,
    params: HashMap<String, RawTensor>,
}

#[derive(Debug, Clone)]
pub struct Weights {
    pub model: String,
    params: HashMap<String, RawTensor>,
}

impl Weights {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let raw: RawWeights = serde_json::from_str(text).map_err(|e| e.to_string())?;
        Ok(Self { model: raw.model, params: raw.params })
    }

    pub fn tensor(&self, name: &str) -> Result<&[f32], String> {
        self.params
            .get(name)
            .map(|t| t.data.as_slice())
            .ok_or_else(|| format!("missing tensor {name}"))
    }

    pub fn shape(&self, name: &str) -> Result<&[usize], String> {
        self.params
            .get(name)
            .map(|t| t.shape.as_slice())
            .ok_or_else(|| format!("missing tensor {name}"))
    }

    pub fn scalar(&self, name: &str) -> Result<f32, String> {
        self.tensor(name)?
            .first()
            .copied()
            .ok_or_else(|| format!("empty tensor {name}"))
    }
}
