//! TCN trunk shared by exit models: 3 dilated conv blocks (dilation 1/2/4, kernel 3, hidden 32),
//! embedding = concat(last timestep, temporal mean) per channel (64 dims).

use crate::nn::{conv1d_1x1, conv1d_k3_dilated, relu_in_place};
use crate::weights::Weights;

pub const SEQ_LEN: usize = 120;
pub const CHANNELS: usize = 36;
pub const TCN_HIDDEN: usize = 32;
pub const TCN_EMB_DIM: usize = TCN_HIDDEN * 2;

pub fn tcn_trunk(w: &Weights, x: &[f32]) -> Result<Vec<f32>, String> {
    if x.len() != SEQ_LEN * CHANNELS {
        return Err(format!("tcn trunk: expect {} inputs, got {}", SEQ_LEN * CHANNELS, x.len()));
    }
    // Convert time-major [t, ch] input into channel-major [ch, len].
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
            &format!("trunk.convs.{i}"),
            &h,
            in_ch,
            TCN_HIDDEN,
            SEQ_LEN,
            d,
        )?;
        relu_in_place(&mut out);
        let res = if i == 0 {
            conv1d_1x1(w, "trunk.res.0", &h, in_ch, TCN_HIDDEN, SEQ_LEN)?
        } else {
            h.clone()
        };
        for (o, r) in out.iter_mut().zip(res.iter()) {
            *o += *r;
        }
        h = out;
        in_ch = TCN_HIDDEN;
    }
    let mut emb = Vec::with_capacity(TCN_EMB_DIM);
    for ch in 0..TCN_HIDDEN {
        emb.push(h[ch * SEQ_LEN + SEQ_LEN - 1]);
    }
    for ch in 0..TCN_HIDDEN {
        let sum: f32 = h[ch * SEQ_LEN..(ch + 1) * SEQ_LEN].iter().sum();
        emb.push(sum / SEQ_LEN as f32);
    }
    Ok(emb)
}
