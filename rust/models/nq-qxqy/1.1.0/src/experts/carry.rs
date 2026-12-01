//! 资金费/持仓量专家：极端资金费拥挤过滤与增仓方向确认。
//!
//! 基差数据当前不可得，留待后续版本；缺资金费时不参与，不按 0 处理。

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;
use crate::indicators::{closes, returns};

pub fn evaluate(symbol: &SymbolFeatures) -> Option<Vote> {
    let percentile = symbol.funding_percentile?;
    let rate = symbol.funding_rate?;
    if !rate.is_finite() {
        return None;
    }
    let closes = closes(&symbol.candles_1h);
    let result_24h = returns(&closes, 24)?;
    let crowd = (-(percentile - 0.5) * 1.4).clamp(-1.0, 1.0);
    let heat = (rate.abs() * 10_000.0 / 5.0).min(1.0);
    let mut score = crowd * (0.6 + 0.2 * heat);
    if let Some(oi_change) = symbol.oi_change_pct.filter(|value| value.is_finite()) {
        if oi_change.abs() > 5.0 && result_24h.abs() > 0.2 {
            score += (oi_change / 25.0).clamp(-0.6, 0.6) * result_24h.signum() * 0.3;
        }
    }
    let confidence = if percentile > 0.9 || percentile < 0.1 {
        0.80
    } else {
        0.50
    };
    if score.abs() < 0.05 {
        return None;
    }
    Some(Vote::new(score, confidence))
}