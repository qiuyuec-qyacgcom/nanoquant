//! 突破专家：Donchian 位置 + 波动收缩 + 量能确认。

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;
use crate::indicators::{bollinger, closes, donchian_position, volume_ratio};

pub fn evaluate(symbol: &SymbolFeatures) -> Option<Vote> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let closes = closes(bars);
    let donchian = donchian_position(bars, 20)?;
    let (_, bandwidth) = bollinger(&closes, 20)?;
    let mut sum = 0.0;
    let mut count = 0;
    for end in (bars.len() - 48..bars.len()).step_by(4) {
        if end >= 20 {
            if let Some((_, width)) = bollinger(&closes[..end], 20) {
                sum += width;
                count += 1;
            }
        }
    }
    let squeeze = if count > 0 && sum > 0.0 {
        bandwidth / (sum / count as f64)
    } else {
        1.0
    };
    let volume = volume_ratio(bars, 3, 20).unwrap_or(1.0);
    let mut score = donchian * 0.9;
    let breakout = donchian.abs() > 0.9;
    if breakout && squeeze < 0.8 {
        score = score.signum();
    }
    if breakout && volume <= 1.1 {
        score *= 0.7;
    }
    let confidence =
        (0.35 + 0.30 * (volume.min(2.0) / 2.0) + if squeeze < 0.8 { 0.25 } else { 0.0 }).min(1.0);
    if score.abs() < 0.08 {
        return None;
    }
    Some(Vote::new(score, confidence))
}