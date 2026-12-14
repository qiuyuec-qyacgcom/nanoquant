//! 成本、滑点、点差、资金费与强平价。
//!
//! 所有函数是纯函数，单位约定：
//! - bps：万分之一（10 bps = 0.1%）；
//! - 百分比字段用百分数（1.0 = 1%）；
//! - 金额单位 USDT。

use serde::{Deserialize, Serialize};

use crate::backtest::Side;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Costs {
    pub taker_bps: f64,
    pub maker_bps: f64,
    pub slippage_bps: f64,
    /// 全市价单使用的点差；history 没有盘口时用该常数。
    pub spread_bps: f64,
    /// 资金费历史缺失时的 8 小时费率（bps）。
    pub funding_default_bps_8h: f64,
    /// 维持保证金率（0.005 = 0.5%）。
    pub maintenance_margin_rate: f64,
}

impl Default for Costs {
    fn default() -> Self {
        Self {
            taker_bps: 5.0,
            maker_bps: 2.0,
            slippage_bps: 1.0,
            spread_bps: 2.0,
            funding_default_bps_8h: 1.0,
            maintenance_margin_rate: 0.005,
        }
    }
}

/// 成交价：开仓买入加半价差与滑点，开仓卖出减；平仓反向。
/// `opening` 与 `side` 共同决定方向。
pub fn fill_price(mark: f64, side: Side, opening: bool, costs: &Costs) -> f64 {
    if !mark.is_finite() || mark <= 0.0 {
        return 0.0;
    }
    let half_spread = mark * costs.spread_bps.max(0.0) / 20_000.0;
    let slippage = mark * costs.slippage_bps.max(0.0) / 10_000.0;
    let direction = side.sign();
    let adverse = if opening { direction } else { -direction };
    let price = mark + adverse * (half_spread + slippage);
    price.max(f64::MIN_POSITIVE)
}

/// 手续费（单边）。
pub fn fee(notional: f64, bps: f64) -> f64 {
    if !notional.is_finite() || notional <= 0.0 || !bps.is_finite() || bps < 0.0 {
        return 0.0;
    }
    notional * bps / 10_000.0
}

/// 逐仓强平价（简化线性合约公式）。
/// 多头：entry * (1 - 1/leverage + mmr)；空头：entry * (1 + 1/leverage - mmr)。
pub fn liquidation_price(entry: f64, side: Side, leverage: f64, mmr: f64) -> Option<f64> {
    if !entry.is_finite() || entry <= 0.0 || !leverage.is_finite() || leverage <= 0.0 {
        return None;
    }
    let maintenance = mmr.max(0.0);
    let price = match side {
        Side::Long => entry * (1.0 - 1.0 / leverage + maintenance),
        Side::Short => entry * (1.0 + 1.0 / leverage - maintenance),
    };
    (price.is_finite() && price > 0.0).then_some(price)
}

/// 持仓跨越 `funding` 事件时的现金流：多付空收（rate 为小数）。
pub fn funding_cash(notional: f64, side: Side, rate: f64) -> f64 {
    if !notional.is_finite() || !rate.is_finite() {
        return 0.0;
    }
    -side.sign() * notional * rate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_are_adverse_in_both_directions() {
        let costs = Costs::default();
        assert!(fill_price(100.0, Side::Long, true, &costs) > 100.0);
        assert!(fill_price(100.0, Side::Short, true, &costs) < 100.0);
        assert!(fill_price(100.0, Side::Long, false, &costs) < 100.0);
        assert!(fill_price(100.0, Side::Short, false, &costs) > 100.0);
    }

    #[test]
    fn liquidation_is_before_entry_for_long_and_above_for_short() {
        let long = liquidation_price(100.0, Side::Long, 5.0, 0.005).unwrap();
        let short = liquidation_price(100.0, Side::Short, 5.0, 0.005).unwrap();
        assert!(long < 100.0);
        assert!(short > 100.0);
    }

    #[test]
    fn funding_is_paid_by_long_for_positive_rate() {
        assert!(funding_cash(1_000.0, Side::Long, 0.0001) < 0.0);
        assert!(funding_cash(1_000.0, Side::Short, 0.0001) > 0.0);
    }
}
