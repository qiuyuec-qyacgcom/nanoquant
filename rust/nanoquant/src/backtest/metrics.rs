//! 回测指标：收益、风险、交易分布、分账与 Deflated Sharpe（近似）。

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::backtest::{Side, Trade};
use crate::quant::normal_cdf;

/// 计算完整指标。`equity` 按时间升序；`trials` 用于多重检验折扣。
pub fn compute(
    equity: &[(i64, f64)],
    trades: &[Trade],
    start_ts: i64,
    end_ts: i64,
    initial_equity: f64,
    trials: usize,
) -> Value {
    let final_equity = equity
        .last()
        .map(|(_, value)| *value)
        .unwrap_or(initial_equity);
    let total_return_pct = if initial_equity > 0.0 {
        (final_equity / initial_equity - 1.0) * 100.0
    } else {
        0.0
    };
    let returns = equity_returns(equity);
    let periods_per_year = periods_per_year(equity);
    let sharpe = ratio(&returns, periods_per_year, false);
    let sortino = ratio(&returns, periods_per_year, true);
    let (max_drawdown_pct, drawdown_duration_bars) = drawdown(equity);
    let calmar = if max_drawdown_pct > 0.0 {
        annualized_return_pct(equity, start_ts, end_ts) / max_drawdown_pct
    } else {
        0.0
    };
    let trade_returns: Vec<f64> = trades.iter().map(|trade| trade.pnl_pct).collect();
    let wins = trades.iter().filter(|trade| trade.pnl > 0.0).count();
    let losses = trades.iter().filter(|trade| trade.pnl <= 0.0).count();
    let gross_win: f64 = trades
        .iter()
        .filter(|trade| trade.pnl > 0.0)
        .map(|trade| trade.pnl)
        .sum();
    let gross_loss: f64 = trades
        .iter()
        .filter(|trade| trade.pnl <= 0.0)
        .map(|trade| trade.pnl.abs())
        .sum();
    let profit_factor = if gross_loss > 0.0 {
        gross_win / gross_loss
    } else if gross_win > 0.0 {
        gross_win
    } else {
        0.0
    };
    let expectancy = if trades.is_empty() {
        0.0
    } else {
        trades.iter().map(|trade| trade.pnl).sum::<f64>() / trades.len() as f64
    };
    let sqn = if trade_returns.len() >= 2 {
        let mean = trade_returns.iter().sum::<f64>() / trade_returns.len() as f64;
        let sd = standard_deviation(&trade_returns);
        if sd > 0.0 {
            mean / sd * (trade_returns.len() as f64).sqrt()
        } else {
            0.0
        }
    } else {
        0.0
    };
    let win_rate = if trades.is_empty() {
        0.0
    } else {
        wins as f64 / trades.len() as f64
    };
    let avg_bars = if trades.is_empty() {
        0.0
    } else {
        trades.iter().map(|trade| trade.bars).sum::<usize>() as f64 / trades.len() as f64
    };
    let (max_win_streak, max_loss_streak) = streaks(trades);
    let skew = skewness(&trade_returns);
    let kurt = kurtosis(&trade_returns);
    let dsr = deflated_sharpe(sharpe, trade_returns.len(), skew, kurt, trials);
    let total_fees = trades.iter().map(|trade| trade.fees).sum::<f64>();
    let total_funding = trades.iter().map(|trade| trade.funding).sum::<f64>();
    let net_pnl = trades.iter().map(|trade| trade.pnl).sum::<f64>();
    let gross_pnl = net_pnl + total_fees + total_funding;
    let total_notional = trades.iter().map(|trade| trade.notional).sum::<f64>();
    let total_cost = total_fees + total_funding;
    let cost_drag_pct = if gross_pnl.abs() > 1e-9 {
        total_cost / gross_pnl.abs() * 100.0
    } else {
        0.0
    };
    let avg_cost_bps = if total_notional > 0.0 {
        total_cost / total_notional * 10_000.0
    } else {
        0.0
    };

    json!({
        "final_equity": round(final_equity),
        "total_return_pct": round(total_return_pct),
        "annualized_return_pct": round(annualized_return_pct(equity, start_ts, end_ts)),
        "sharpe": round(sharpe),
        "sortino": round(sortino),
        "calmar": round(calmar),
        "max_drawdown_pct": round(max_drawdown_pct),
        "drawdown_duration_bars": drawdown_duration_bars,
        "trades": trades.len(),
        "wins": wins,
        "losses": losses,
        "win_rate": round(win_rate),
        "profit_factor": round(profit_factor),
        "expectancy": round(expectancy),
        "sqn": round(sqn),
        "avg_bars": round(avg_bars),
        "max_win_streak": max_win_streak,
        "max_loss_streak": max_loss_streak,
        "skew": round(skew),
        "kurtosis": round(kurt),
        "deflated_sharpe": round(dsr),
        "trials": trials.max(1),
        "long_trades": trades.iter().filter(|trade| trade.side == Side::Long).count(),
        "short_trades": trades.iter().filter(|trade| trade.side == Side::Short).count(),
        "fees": round(total_fees),
        "funding": round(total_funding),
        // 成本归因：gross/net/total_cost 与 cost_drag，便于直接看出手续费与资金费吃掉了多少毛利。
        "gross_pnl": round(gross_pnl),
        "net_pnl": round(net_pnl),
        "total_cost": round(total_cost),
        "cost_drag_pct": round(cost_drag_pct),
        "avg_cost_bps": round(avg_cost_bps),
        "by_exit_reason": group(trades, |trade| trade.exit_reason.clone()),
        "by_symbol": group(trades, |trade| trade.symbol.clone()),
        "by_model_version": group(trades, |trade| trade.model_version.clone()),
        // 组合层归因：按胜出策略与所属六族聚合 PnL/胜率，供 stacking 前先做贡献分解。
        "by_strategy": group(trades, trade_strategy),
        "by_family": group(trades, trade_family),
    })
}

fn equity_returns(equity: &[(i64, f64)]) -> Vec<f64> {
    equity
        .windows(2)
        .filter_map(|pair| {
            let previous = pair[0].1;
            let next = pair[1].1;
            if previous > 0.0 && next.is_finite() {
                Some(next / previous - 1.0)
            } else {
                None
            }
        })
        .collect()
}

fn periods_per_year(equity: &[(i64, f64)]) -> f64 {
    if equity.len() < 2 {
        return 0.0;
    }
    let span = equity.last().unwrap().0 - equity.first().unwrap().0;
    let steps = (equity.len() - 1).max(1) as f64;
    if span <= 0 {
        return 0.0;
    }
    let interval = span as f64 / steps;
    if interval <= 0.0 {
        0.0
    } else {
        365.0 * 24.0 * 3_600.0 * 1_000.0 / interval
    }
}

fn annualized_return_pct(equity: &[(i64, f64)], start_ts: i64, end_ts: i64) -> f64 {
    let Some(first) = equity.first().map(|(_, value)| *value) else {
        return 0.0;
    };
    let Some(last) = equity.last().map(|(_, value)| *value) else {
        return 0.0;
    };
    let years = ((end_ts - start_ts).max(0) as f64) / (365.0 * 24.0 * 3_600.0 * 1_000.0);
    if first <= 0.0 || last <= 0.0 || years <= 0.0 {
        return 0.0;
    }
    (last / first).powf(1.0 / years) * 100.0 - 100.0
}

fn ratio(returns: &[f64], periods_per_year: f64, downside: bool) -> f64 {
    if returns.is_empty() || periods_per_year <= 0.0 {
        return 0.0;
    }
    let mean = returns.iter().sum::<f64>() / returns.len() as f64;
    let denominator = if downside {
        let squares: f64 = returns
            .iter()
            .filter(|value| **value < 0.0)
            .map(|value| value * value)
            .sum();
        let count = returns.iter().filter(|value| **value < 0.0).count();
        if count == 0 {
            0.0
        } else {
            (squares / count as f64).sqrt()
        }
    } else {
        standard_deviation(returns)
    };
    if denominator <= 0.0 {
        0.0
    } else {
        mean / denominator * periods_per_year.sqrt()
    }
}

fn standard_deviation(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / (values.len() - 1) as f64;
    variance.sqrt()
}

fn drawdown(equity: &[(i64, f64)]) -> (f64, usize) {
    let mut peak = f64::NEG_INFINITY;
    let mut max_drawdown: f64 = 0.0;
    let mut current_duration = 0;
    let mut max_duration = 0;
    for (_, value) in equity {
        if *value > peak {
            peak = *value;
            current_duration = 0;
        } else if peak > 0.0 {
            current_duration += 1;
            max_duration = max_duration.max(current_duration);
            max_drawdown = max_drawdown.max((peak - value) / peak * 100.0);
        }
    }
    (max_drawdown, max_duration)
}

fn streaks(trades: &[Trade]) -> (usize, usize) {
    let mut max_win = 0;
    let mut max_loss = 0;
    let mut win = 0;
    let mut loss = 0;
    for trade in trades {
        if trade.pnl > 0.0 {
            win += 1;
            loss = 0;
            max_win = max_win.max(win);
        } else {
            loss += 1;
            win = 0;
            max_loss = max_loss.max(loss);
        }
    }
    (max_win, max_loss)
}

fn skewness(values: &[f64]) -> f64 {
    if values.len() < 3 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let sd = standard_deviation(values);
    if sd <= 0.0 {
        return 0.0;
    }
    let n = values.len() as f64;
    values
        .iter()
        .map(|value| ((value - mean) / sd).powi(3))
        .sum::<f64>()
        * n
        / ((n - 1.0) * (n - 2.0))
}

fn kurtosis(values: &[f64]) -> f64 {
    if values.len() < 4 {
        return 3.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let sd = standard_deviation(values);
    if sd <= 0.0 {
        return 3.0;
    }
    let n = values.len() as f64;
    values
        .iter()
        .map(|value| ((value - mean) / sd).powi(4))
        .sum::<f64>()
        / n
}

/// Bailey & López de Prado 的 Deflated Sharpe 近似。
/// `trials` 通过缩减有效 Sharpe 表达多重检验惩罚，结果标注为近似值。
pub fn deflated_sharpe(sharpe: f64, samples: usize, skew: f64, kurt: f64, trials: usize) -> f64 {
    if samples < 3 || !sharpe.is_finite() {
        return 0.0;
    }
    let trials = trials.max(1) as f64;
    let effective = sharpe / trials.sqrt();
    let n = samples as f64;
    let denominator = 1.0 - skew * effective + (kurt - 1.0) * effective * effective / 4.0;
    if denominator <= 0.0 {
        return 0.0;
    }
    let z = effective * (n - 1.0).sqrt() / denominator.sqrt();
    normal_cdf(z)
}

fn trade_strategy(trade: &Trade) -> String {
    trade
        .factor_scores
        .first()
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| "unknown".to_string())
}

fn trade_family(trade: &Trade) -> String {
    let name = trade_strategy(trade);
    crate::entry_strategies::StrategyKind::ALL
        .iter()
        .find(|kind| kind.name() == name.as_str())
        .map(|kind| kind.family().name().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn group(trades: &[Trade], key: impl Fn(&Trade) -> String) -> Value {    let mut map: BTreeMap<String, (usize, f64, usize)> = BTreeMap::new();
    for trade in trades {
        let entry = map.entry(key(trade)).or_insert((0, 0.0, 0));
        entry.0 += 1;
        entry.1 += trade.pnl;
        if trade.pnl > 0.0 {
            entry.2 += 1;
        }
    }
    Value::Object(
        map.into_iter()
            .map(|(key, (count, pnl, wins))| {
                (
                    key,
                    json!({
                        "trades": count,
                        "pnl": round(pnl),
                        "win_rate": if count > 0 { round(wins as f64 / count as f64) } else { 0.0 },
                    }),
                )
            })
            .collect(),
    )
}

fn round(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * 1e6).round() / 1e6
}

/// 执行质量：按主仓成交统计单位名义额的执行成本（bps，含开平两边滑点/点差）。
pub fn execution_quality(trades: &[Trade]) -> Value {
    let mut values: Vec<f64> = trades
        .iter()
        .filter(|trade| !trade.hedge_leg)
        .map(|trade| trade.execution_cost_roi_pct * 100.0)
        .filter(|value| value.is_finite())
        .collect();
    let count = values.len();
    if count == 0 {
        return json!({
            "trades": 0,
            "avg_slippage_bps": 0.0,
            "median_slippage_bps": 0.0,
            "p95_slippage_bps": 0.0,
        });
    }
    values.sort_by(|left, right| left.total_cmp(right));
    let mean = values.iter().sum::<f64>() / count as f64;
    let median = values[count / 2];
    let p95_index = ((count as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(count - 1);
    json!({
        "trades": count,
        "avg_slippage_bps": round(mean),
        "median_slippage_bps": round(median),
        "p95_slippage_bps": round(values[p95_index]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::Side;

    fn trade(pnl: f64) -> Trade {
        Trade {
            symbol: "BTCUSDT".into(),
            side: Side::Long,
            entry_ts: 0,
            exit_ts: 1,
            entry: 100.0,
            exit: 100.0 + pnl,
            qty: 1.0,
            notional: 100.0,
            leverage: 1.0,
            margin: 100.0,
            pnl,
            pnl_pct: pnl,
            roi_pct: pnl,
            fees: 0.0,
            funding: 0.0,
            expected_edge_bps: 0.0,
            estimated_funding_cost_bps: 0.0,
            estimated_funding_slots: 0,
            estimated_net_edge_bps: 0.0,
            gross_roi_pct: 0.0,
            execution_cost_roi_pct: 0.0,
            bars: 1,
            exit_reason: "test".into(),
            stop_pct: 1.0,
            tp_pct: 0.0,
            model_version: "nq-qxqy-1.0.0".into(),
            hedge_leg: false,

            factor_scores: vec![],
            mfe_pct: pnl.max(0.0),
            mae_pct: pnl.min(0.0),
        }
    }

    #[test]
    fn execution_quality_reports_slippage_bps() {
        let mut low = trade(1.0);
        low.execution_cost_roi_pct = 0.03;
        let mut high = trade(-1.0);
        high.execution_cost_roi_pct = 0.05;
        let quality = execution_quality(&[low, high]);
        assert_eq!(quality["trades"], 2);
        assert!((quality["avg_slippage_bps"].as_f64().unwrap() - 4.0).abs() < 1e-9);
        assert!(quality["p95_slippage_bps"].as_f64().unwrap() >= 5.0);
        assert_eq!(execution_quality(&[])["trades"], 0);
    }

    #[test]
    fn drawdown_and_returns_are_finite() {
        let equity = vec![(0, 100.0), (1, 110.0), (2, 99.0), (3, 120.0)];
        let metrics = compute(&equity, &[trade(1.0), trade(-2.0)], 0, 3, 100.0, 1);
        assert_eq!(metrics["final_equity"], json!(120.0));
        assert!(metrics["max_drawdown_pct"].as_f64().unwrap() > 0.0);
        assert!(metrics["sharpe"].as_f64().unwrap().is_finite());
    }

    #[test]
    fn dsr_penalizes_more_trials() {
        let low = deflated_sharpe(1.5, 100, 0.0, 3.0, 1);
        let high = deflated_sharpe(1.5, 100, 0.0, 3.0, 100);
        assert!(low > high);
    }

    #[test]
    fn strategy_and_family_attribution_groups_trades() {
        let mut breakout = trade(1.0);
        breakout.factor_scores = vec![("breakout".into(), 0.8)];
        let mut trend = trade(-2.0);
        trend.factor_scores = vec![("trend".into(), 0.7)];
        let equity = vec![(0, 100.0), (1, 101.0), (2, 99.0)];
        let metrics = compute(&equity, &[breakout, trend], 0, 2, 100.0, 1);
        assert_eq!(metrics["by_strategy"]["breakout"]["trades"], json!(1));
        assert_eq!(metrics["by_family"]["breakout"]["trades"], json!(1));
        assert_eq!(metrics["by_family"]["momentum"]["trades"], json!(1));
    }

    #[test]
    fn cost_attribution_is_reported() {
        let mut sample = trade(10.0);
        sample.fees = 1.0;
        sample.funding = 0.5;
        sample.notional = 1_000.0;
        let equity = vec![(0, 100.0), (1, 110.0)];
        let metrics = compute(&equity, &[sample], 0, 1, 100.0, 1);
        assert_eq!(metrics["gross_pnl"], json!(11.5));
        assert_eq!(metrics["net_pnl"], json!(10.0));
        assert_eq!(metrics["total_cost"], json!(1.5));
        assert_eq!(metrics["avg_cost_bps"], json!(15.0));
    }
}
