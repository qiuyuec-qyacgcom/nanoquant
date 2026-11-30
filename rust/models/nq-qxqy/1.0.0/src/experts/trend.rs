//! 趋势与动量专家：EMA 差、24h 动量、Donchian 位置、残差动量。
//!
//! 震荡市由元组合器降权；数据不足返回 None，不按 0 参与加权。

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;
use crate::indicators::{
    adx, atr_pct, closes, donchian_position, ema_last, returns,
};

pub fn evaluate(symbol: &SymbolFeatures, btc_return_24h: Option<f64>) -> Option<Vote> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let closes = closes(bars);
    let fast = ema_last(&closes, 12)?;
    let slow = ema_last(&closes, 48)?;
    let atr = atr_pct(bars, 14)?;
    let adx = adx(bars, 14).unwrap_or(15.0);
    let donchian = donchian_position(bars, 20)?;
    let momentum = returns(&closes, 24)?;
    if slow <= 0.0 || !atr.is_finite() || atr <= 0.0 {
        return None;
    }
    let ema_score = (((fast / slow - 1.0) * 100.0) / 1.5).clamp(-1.0, 1.0);
    let momentum_score = (momentum / atr.max(0.2) * 0.5).clamp(-1.0, 1.0);
    let residual_score = match btc_return_24h {
        Some(btc) if btc.is_finite() => ((momentum - btc) / atr.max(0.2) * 0.5).clamp(-1.0, 1.0),
        _ => momentum_score,
    };
    let score = 0.35 * ema_score + 0.25 * momentum_score + 0.20 * donchian + 0.20 * residual_score;
    let confidence = (0.35 + 0.65 * (adx / 30.0).min(1.0)).clamp(0.0, 1.0);
    if score.abs() < 0.05 {
        return None;
    }
    Some(Vote::new(score, confidence))
}