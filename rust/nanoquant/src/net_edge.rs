//! 预期净边际：把预期方向边际换算为扣除往返成本与资金费后的净边际。
//!
//! 口径与回测成本模型一致：
//! - 手续费：开仓与平仓各一次 `taker_bps`；
//! - 滑点：开仓与平仓各一次 `slippage_bps`；
//! - 点差：`fill_price` 开平各计半价差，往返合计一个 `spread_bps`。

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NetEdgeEstimate {
    /// 往返交易成本（bps，正数）。
    pub(crate) round_trip_cost_bps: f64,
    /// 预期方向边际 - 资金费成本 - 往返交易成本（bps）。
    pub(crate) net_edge_bps: f64,
}

fn non_negative(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

pub(crate) fn round_trip_cost_bps(
    taker_bps: f64,
    slippage_bps: f64,
    spread_bps: f64,
) -> f64 {
    2.0 * non_negative(taker_bps) + 2.0 * non_negative(slippage_bps) + non_negative(spread_bps)
}

pub(crate) fn estimate(
    expected_edge_bps: f64,
    funding_cost_bps: f64,
    taker_bps: f64,
    slippage_bps: f64,
    spread_bps: f64,
) -> NetEdgeEstimate {
    let expected = if expected_edge_bps.is_finite() {
        expected_edge_bps
    } else {
        0.0
    };
    let funding = if funding_cost_bps.is_finite() {
        funding_cost_bps
    } else {
        0.0
    };
    let round_trip_cost_bps = round_trip_cost_bps(taker_bps, slippage_bps, spread_bps);
    NetEdgeEstimate {
        round_trip_cost_bps,
        net_edge_bps: expected - funding - round_trip_cost_bps,
    }
}

/// 门槛 `<= 0` 表示关闭；开启后非有限净边际按不通过处理。
pub(crate) fn passes(min_bps: f64, net_edge_bps: f64) -> bool {
    let min_bps = if min_bps.is_finite() { min_bps } else { 0.0 };
    if min_bps <= 0.0 {
        return true;
    }
    net_edge_bps.is_finite() && net_edge_bps >= min_bps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_cost_matches_backtest_cost_model() {
        assert!((round_trip_cost_bps(5.0, 1.0, 2.0) - 14.0).abs() < 1e-12);
        // 负值/NaN 按 0 处理，不能把成本算成负数。
        assert!((round_trip_cost_bps(-1.0, f64::NAN, f64::INFINITY) - 0.0).abs() < 1e-12);
    }

    #[test]
    fn estimate_subtracts_funding_and_round_trip_cost() {
        let estimate = estimate(20.0, 15.5, 5.0, 1.0, 2.0);
        assert!((estimate.round_trip_cost_bps - 14.0).abs() < 1e-12);
        assert!((estimate.net_edge_bps - (-9.5)).abs() < 1e-12);
    }

    #[test]
    fn gate_is_disabled_at_zero_and_boundary_passes() {
        assert!(passes(0.0, f64::NAN));
        assert!(passes(0.0, -100.0));
        assert!(passes(3.0, 3.0));
        assert!(!passes(3.0, 2.999));
        assert!(!passes(3.0, f64::NAN));
    }
}
