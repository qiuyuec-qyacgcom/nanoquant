//! 均值回归专家：z-score、RSI、布林 %B、VWAP 偏离。
//!
//! 趋势突破风险高（ADX 高且价格贴通道边缘）时不给出方向，避免在单边行情里逆势。

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;
use crate::indicators::{
    adx, atr_pct, bollinger, closes, donchian_position, rsi_last, vwap, zscore,
};

pub fn evaluate(symbol: &SymbolFeatures) -> Option<Vote> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let closes = closes(bars);
    let z = zscore(&closes, 48)?;
    let rsi = rsi_last(&closes, 14)?;
    let (pct_b, _) = bollinger(&closes, 20)?;
    let atr = atr_pct(bars, 14)?;
    let adx = adx(bars, 14).unwrap_or(0.0);
    let donchian = donchian_position(bars, 20)?;
    let vwap = vwap(bars, 48)?;
    if vwap <= 0.0 || atr <= 0.0 {
        return None;
    }
    let z_score = (-(z / 2.0)).clamp(-1.0, 1.0);
    let rsi_score = ((50.0 - rsi) / 25.0).clamp(-1.0, 1.0);
    let bb_score = ((0.5 - pct_b) * 2.0).clamp(-1.0, 1.0);
    let vwap_score =
        (-(closes.last()? / vwap - 1.0) * 100.0 / atr.max(0.2)).clamp(-1.0, 1.0);
    let mut score = 0.40 * z_score + 0.30 * rsi_score + 0.20 * bb_score + 0.10 * vwap_score;

    // 贴边突破：ADX 强且通道位置极端时，均值回归不参与。
    if adx > 30.0 && donchian.abs() > 0.85 {
        return None;
    }
    if donchian.abs() > 0.9 {
        score *= 0.25;
    }
    let confidence = (0.65 - 0.5 * (adx / 40.0).min(0.5)).clamp(0.2, 0.9);
    if score.abs() < 0.05 {
        return None;
    }
    Some(Vote::new(score, confidence))
}