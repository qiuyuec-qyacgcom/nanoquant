//! 截面专家：全市场相对强弱、低波动偏好与残差动量。
//!
//! 依赖主进程传入的全市场截面；样本太少或流动性不足时不参与。

use std::collections::BTreeMap;

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;
use crate::indicators::{atr_pct, closes, returns};

#[derive(Debug, Clone, Default)]
pub struct Context {
    pub universe: usize,
    pub btc_return_24h: Option<f64>,
    pub returns_24h: BTreeMap<String, f64>,
    pub atr_pct: BTreeMap<String, f64>,
    /// 全市场 ATR% 分位（0=最低波动，1=最高）。
    pub vol_rank: BTreeMap<String, f64>,
}

impl Context {
    pub fn build(symbols: &[SymbolFeatures], btc_return_24h: Option<f64>) -> Self {
        let mut returns_24h = BTreeMap::new();
        let mut atr = BTreeMap::new();
        for symbol in symbols {
            let closes = closes(&symbol.candles_1h);
            if let Some(value) = returns(&closes, 24) {
                returns_24h.insert(symbol.symbol.clone(), value);
            }
            if let Some(value) = atr_pct(&symbol.candles_1h, 14) {
                atr.insert(symbol.symbol.clone(), value);
            }
        }
        let mut sorted: Vec<(String, f64)> = atr.iter().map(|(key, value)| (key.clone(), *value)).collect();
        sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
        let count = sorted.len();
        let mut vol_rank = BTreeMap::new();
        for (index, (symbol, _)) in sorted.iter().enumerate() {
            let rank = if count <= 1 {
                0.5
            } else {
                index as f64 / (count - 1) as f64
            };
            vol_rank.insert(symbol.clone(), rank);
        }
        Self {
            universe: symbols.len(),
            btc_return_24h,
            returns_24h,
            atr_pct: atr,
            vol_rank,
        }
    }
}

pub fn evaluate(symbol: &SymbolFeatures, context: &Context) -> Option<Vote> {
    let rank = symbol.cross_section_rank?;
    if context.universe < 10 {
        return None;
    }
    let quote_volume = symbol.quote_volume_24h?;
    if quote_volume < 10_000_000.0 {
        return None;
    }
    let result_24h = context.returns_24h.get(&symbol.symbol).copied()?;
    let atr = context.atr_pct.get(&symbol.symbol).copied()?;
    let rank_score = (rank - 0.5) * 2.0;
    let low_vol = 0.5 - context.vol_rank.get(&symbol.symbol).copied().unwrap_or(0.5);
    let residual_score = match context.btc_return_24h {
        Some(btc) if btc.is_finite() => {
            ((result_24h - btc) / atr.max(0.5) * 0.4).clamp(-1.0, 1.0)
        }
        _ => 0.0,
    };
    let score = match symbol.cross_section_zscore.filter(|value| value.is_finite()) {
        Some(zscore) => {
            let zscore_score = (zscore / 2.0).clamp(-1.0, 1.0);
            0.35 * rank_score + 0.15 * zscore_score + 0.20 * low_vol + 0.30 * residual_score
        }
        None => 0.50 * rank_score + 0.20 * low_vol + 0.30 * residual_score,
    };
    let confidence = (0.40 + 0.40 * (context.universe as f64 / 200.0).min(1.0)).min(0.9);
    if score.abs() < 0.08 {
        return None;
    }
    Some(Vote::new(score, confidence))
}