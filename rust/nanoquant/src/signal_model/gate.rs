//! 回测门禁：候选参数必须与基线同区间对比，不能只看样本内收益。

use crate::backtest::RunResult;

#[derive(Debug, Clone, PartialEq)]
pub struct GateMetrics {
    pub trades: usize,
    pub total_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub sharpe: f64,
}

impl GateMetrics {
    pub fn from_result(result: &RunResult) -> Self {
        let metrics = &result.metrics;
        Self {
            trades: metrics["trades"].as_u64().unwrap_or(0) as usize,
            total_return_pct: metrics["total_return_pct"].as_f64().unwrap_or(0.0),
            max_drawdown_pct: metrics["max_drawdown_pct"].as_f64().unwrap_or(0.0),
            sharpe: metrics["sharpe"].as_f64().unwrap_or(0.0),
        }
    }
}

/// 门槛：候选必须保留足够交易数，收益不显著变差，回撤与 Sharpe 不恶化。
/// 交易数下限取 10：线上本地 K 线默认只保留 30 天，20 笔门槛会导致长期无法进化。
pub fn gate(baseline: &GateMetrics, candidate: &GateMetrics) -> Result<(), String> {
    if baseline.trades < 10 {
        return Err(format!(
            "基线交易数 {} 不足 10 笔，跳过进化",
            baseline.trades
        ));
    }
    if candidate.trades < 10 {
        return Err(format!("候选交易数 {} 不足 10 笔", candidate.trades));
    }
    if (candidate.trades as f64) < baseline.trades as f64 * 0.5 {
        return Err(format!(
            "候选交易数 {} 低于基线 {} 的 50%",
            candidate.trades, baseline.trades
        ));
    }
    if candidate.total_return_pct < baseline.total_return_pct - 1.0 {
        return Err(format!(
            "候选收益 {:.2}% 低于基线 {:.2}% 超过 1 个百分点",
            candidate.total_return_pct, baseline.total_return_pct
        ));
    }
    if candidate.max_drawdown_pct > baseline.max_drawdown_pct * 1.2 + 0.5 {
        return Err(format!(
            "候选回撤 {:.2}% 超过基线 {:.2}% 的 1.2 倍",
            candidate.max_drawdown_pct, baseline.max_drawdown_pct
        ));
    }
    if candidate.sharpe < baseline.sharpe - 0.05 {
        return Err(format!(
            "候选 Sharpe {:.2} 低于基线 {:.2} 超过 0.05",
            candidate.sharpe, baseline.sharpe
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(trades: usize, ret: f64, dd: f64, sharpe: f64) -> GateMetrics {
        GateMetrics {
            trades,
            total_return_pct: ret,
            max_drawdown_pct: dd,
            sharpe,
        }
    }

    #[test]
    fn better_or_equal_candidate_passes() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let candidate = metrics(35, 10.5, 5.5, 1.25);
        assert!(gate(&baseline, &candidate).is_ok());
    }

    #[test]
    fn worse_return_is_rejected() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let candidate = metrics(35, 8.0, 5.5, 1.2);
        assert!(gate(&baseline, &candidate).is_err());
    }

    #[test]
    fn higher_drawdown_is_rejected() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let candidate = metrics(35, 10.0, 7.0, 1.2);
        assert!(gate(&baseline, &candidate).is_err());
    }

    #[test]
    fn insufficient_trades_are_rejected() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let candidate = metrics(9, 10.0, 5.0, 1.2);
        assert!(gate(&baseline, &candidate).is_err());
        let empty = metrics(0, 0.0, 0.0, 0.0);
        assert!(gate(&empty, &empty).is_err());
    }

    #[test]
    fn sharpe_decay_is_rejected() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let candidate = metrics(35, 10.0, 5.0, 1.0);
        assert!(gate(&baseline, &candidate).is_err());
    }
}
