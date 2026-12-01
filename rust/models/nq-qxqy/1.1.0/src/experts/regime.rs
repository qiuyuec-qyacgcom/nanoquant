//! 行情状态闸门：输出趋势/震荡/混乱状态与置信度，不单独给方向。
//!
//! 数据不足时回退到主进程提供的 `MarketContext`，两者都不可用则视为 unknown。

use nanoquant_model_sdk::{MarketContext, SymbolFeatures};

use crate::indicators::{adx, atr_pct, closes, ema_last, hurst};

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub regime: String,
    pub confidence: f64,
}

pub fn classify(symbol: &SymbolFeatures) -> Option<State> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let closes = closes(bars);
    let atr = atr_pct(bars, 14)?;
    let adx = adx(bars, 14)?;
    let fast = ema_last(&closes, 20)?;
    let slow = ema_last(&closes, 60)?;
    if slow <= 0.0 || !atr.is_finite() {
        return None;
    }
    let slope = (fast / slow - 1.0) * 100.0;
    let hurst = hurst(&closes).unwrap_or(0.5);
    let regime = if atr > 5.0 || (hurst < 0.35 && adx < 15.0) {
        "chaos"
    } else if adx >= 20.0 && slope.abs() > 0.15 {
        if slope > 0.0 {
            "trend_up"
        } else {
            "trend_down"
        }
    } else {
        "range"
    };
    let confidence = if regime == "chaos" {
        0.50
    } else {
        (0.40 + 0.40 * (adx / 40.0).min(1.0)).min(0.90)
    };
    Some(State {
        regime: regime.to_string(),
        confidence,
    })
}

pub fn from_market(market: &MarketContext) -> State {
    State {
        regime: market.regime.clone(),
        confidence: market.regime_confidence,
    }
}