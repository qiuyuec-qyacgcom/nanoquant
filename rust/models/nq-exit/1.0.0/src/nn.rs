//! Minimal f32 neural-network primitives shared by NQ-Exit inference models.
//! Layout: matrices are row-major, linear weights are `[out, in]`.

use crate::weights::Weights;

#[inline]
pub fn gelu(x: f32) -> f32 {
    // Exact GELU via erf; Abramowitz-Stegun 7.1.26, max error ~1.5e-7.
    0.5 * x * (1.0 + erf(x * std::f32::consts::FRAC_1_SQRT_2))
}

#[inline]
fn erf(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let a = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let poly = (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_8) * t - 0.284_496_74)
        * t
        + 0.254_829_6)
        * t;
    let y = 1.0 - poly * (-a * a).exp();
    sign * y
}

pub fn linear(w: &Weights, name: &str, x: &[f32], out_dim: usize) -> Result<Vec<f32>, String> {
    let weight = w.tensor(&format!("{name}.weight"))?;
    let bias = w.tensor(&format!("{name}.bias"))?;
    let in_dim = x.len();
    if weight.len() != out_dim * in_dim || bias.len() != out_dim {
        return Err(format!(
            "linear {name}: weight {} bias {} expect out {out_dim} in {in_dim}",
            weight.len(),
            bias.len()
        ));
    }
    let mut y = vec![0.0f32; out_dim];
    for (o, yo) in y.iter_mut().enumerate() {
        let row = &weight[o * in_dim..(o + 1) * in_dim];
        let mut acc = bias[o];
        for (wi, xi) in row.iter().zip(x) {
            acc += wi * xi;
        }
        *yo = acc;
    }
    Ok(y)
}

pub fn layer_norm(w: &Weights, name: &str, x: &[f32], eps: f32) -> Result<Vec<f32>, String> {
    let weight = w.tensor(&format!("{name}.weight"))?;
    let bias = w.tensor(&format!("{name}.bias"))?;
    if weight.len() != x.len() || bias.len() != x.len() {
        return Err(format!("layernorm {name}: shape mismatch"));
    }
    let n = x.len() as f32;
    let mean = x.iter().sum::<f32>() / n;
    let var = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n;
    let inv = 1.0 / (var + eps).sqrt();
    Ok(x.iter()
        .enumerate()
        .map(|(i, v)| (v - mean) * inv * weight[i] + bias[i])
        .collect())
}

pub fn relu_in_place(x: &mut [f32]) {
    for v in x {
        if *v < 0.0 {
            *v = 0.0;
        }
    }
}

pub fn softmax(x: &[f32]) -> Vec<f32> {
    let m = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = x.iter().map(|v| (v - m).exp()).collect();
    let sum: f32 = exps.iter().sum();
    exps.into_iter().map(|v| v / sum).collect()
}

/// 1D convolution with kernel 3, left replicate padding `2 * dilation`, stride 1.
/// Input/output layout is channel-major `[ch * len + t]`.
pub fn conv1d_k3_dilated(
    w: &Weights,
    name: &str,
    input: &[f32],
    in_ch: usize,
    out_ch: usize,
    len: usize,
    dilation: usize,
) -> Result<Vec<f32>, String> {
    let weight = w.tensor(&format!("{name}.weight"))?;
    let bias = w.tensor(&format!("{name}.bias"))?;
    if weight.len() != out_ch * in_ch * 3 || bias.len() != out_ch {
        return Err(format!("conv {name}: weight shape mismatch"));
    }
    let pad = 2 * dilation;
    let mut out = vec![0.0f32; out_ch * len];
    for oc in 0..out_ch {
        for t in 0..len {
            let mut acc = bias[oc];
            for ic in 0..in_ch {
                for k in 0..3 {
                    let j = t + k * dilation;
                    let src = j.saturating_sub(pad).min(len - 1);
                    let wv = weight[(oc * in_ch + ic) * 3 + k];
                    acc += wv * input[ic * len + src];
                }
            }
            out[oc * len + t] = acc;
        }
    }
    Ok(out)
}

/// 1x1 convolution (channel projection) with bias.
pub fn conv1d_1x1(
    w: &Weights,
    name: &str,
    input: &[f32],
    in_ch: usize,
    out_ch: usize,
    len: usize,
) -> Result<Vec<f32>, String> {
    let weight = w.tensor(&format!("{name}.weight"))?;
    let bias = w.tensor(&format!("{name}.bias"))?;
    if weight.len() != out_ch * in_ch || bias.len() != out_ch {
        return Err(format!("conv1x1 {name}: weight shape mismatch"));
    }
    let mut out = vec![0.0f32; out_ch * len];
    for oc in 0..out_ch {
        let b = bias[oc];
        for t in 0..len {
            let mut acc = b;
            for ic in 0..in_ch {
                acc += weight[oc * in_ch + ic] * input[ic * len + t];
            }
            out[oc * len + t] = acc;
        }
    }
    Ok(out)
}
