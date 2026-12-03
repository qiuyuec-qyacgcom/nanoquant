//! 订单流专家：盘口不平衡与主动买卖差；点差/深度不足时降权。
//!
//! 缺失项不参与加权（不是当 0），全部缺失则本专家不投票。

use nanoquant_model_sdk::SymbolFeatures;

use super::Vote;

pub fn evaluate(symbol: &SymbolFeatures) -> Option<Vote> {
    let mut weighted = 0.0;
    let mut weight = 0.0;
    if let Some(imbalance) = symbol.book_imbalance {
        weighted += imbalance * 0.6;
        weight += 0.6;
    }
    if let Some(delta) = symbol.taker_buy_sell_delta {
        weighted += delta * 0.4;
        weight += 0.4;
    }
    if let Some(cvd) = symbol.cvd_usd.filter(|value| value.is_finite()) {
        if let Some(volume) = symbol.quote_volume_24h.filter(|value| *value > 0.0) {
            // CVD 是进程内累计 USD，按 24h 成交额归一化后放大到可比较量级。
            let normalized = (cvd / volume * 20.0).clamp(-1.0, 1.0);
            weighted += normalized * 0.3;
            weight += 0.3;
        }
    }
    if weight <= 0.0 {
        return None;
    }
    let mut score = weighted / weight;
    let mut vote_weight = 0.45 + 0.25 * weight;
    if let Some(spread) = symbol.spread_bps {
        if spread > 8.0 {
            score *= 0.3;
            vote_weight *= 0.5;
        }
    }
    if let Some(depth) = symbol.depth_usd {
        if depth < 50_000.0 {
            score *= 0.3;
            vote_weight *= 0.5;
        }
    }
    if score.abs() < 0.05 {
        return None;
    }
    Some(Vote::new(score, vote_weight))
}