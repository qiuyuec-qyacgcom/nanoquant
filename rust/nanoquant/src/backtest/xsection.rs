//! 截面组合回测：把「整个市场」当成交易对象。
//!
//! 每个调仓周期按分数对全池排名，做多头部、做空尾部，等权持有到下一个调仓点。
//! 分数默认是「回看收益 ÷ 波动率」（截面动量），`reversal = true` 时取反。
//!
//! 与事件驱动引擎的区别：这里没有单标的方向判断、止盈止损和逐笔成交，
//! 只有组合权重与换手成本，因此结果衡量的是截面结构本身是否有 edge。
//!
//! 2026-12-13 起增加 `Residual`（残差动量）打分与 Qlib 式截面评估：
//! 每期 Spearman RankIC、ICIR 与十分组前瞻收益，用于判断相对价值信号是否存在。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::backtest::data::{Bar, Dataset};

/// 打分方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XsScore {
    /// 直接使用回看收益排名：做多涨幅榜。
    Return,
    /// 回看收益 ÷ 波动率：压低高波动标的的权重。
    VolAdjusted,
    /// 残差动量：对基准收益回归取残差，再除以波动率；用于相对价值。
    Residual,
}

/// 截面回测参数。
#[derive(Debug, Clone)]
pub struct XsConfig {
    pub symbols: Vec<String>,
    pub start_ts: i64,
    pub end_ts: i64,
    pub initial_equity: f64,
    /// 打分回看的 bar 数。
    pub lookback_bars: usize,
    /// 波动率窗口（bar 数）。
    pub vol_window: usize,
    /// 调仓间隔（bar 数）。
    pub rebalance_bars: usize,
    /// 多空各取的头部比例。
    pub decile: f64,
    /// 总名义额 / 权益；2.0 表示多空各 1 倍。
    pub gross: f64,
    /// 单边手续费（bps）。
    pub fee_bps: f64,
    /// 单边滑点（bps）。
    pub slippage_bps: f64,
    /// 参与排名的标的最少数量。
    pub min_symbols: usize,
    /// true = 做多涨幅榜（截面动量）；false = 做多跌幅榜（截面反转）。
    pub momentum: bool,
    /// 打分方式。
    pub score: XsScore,
    /// 年化目标波动率（百分数）；0 = 不做波动率目标。
    pub target_vol_annual: f64,
    /// 市场择时标的（如 BTCUSDT）；None = 不做择时。
    pub market_symbol: Option<String>,
    /// 择时均线窗口（bar 数）；价格在均线下方时清空组合。
    pub market_ma_bars: usize,
    /// 残差回归的基准标的；None = BTCUSDT。
    pub benchmark_symbol: Option<String>,
}

impl Default for XsConfig {
    fn default() -> Self {
        Self {
            symbols: Vec::new(),
            start_ts: 0,
            end_ts: i64::MAX,
            initial_equity: 1000.0,
            lookback_bars: 24,
            vol_window: 24,
            rebalance_bars: 24,
            decile: 0.1,
            gross: 2.0,
            fee_bps: 5.0,
            slippage_bps: 1.0,
            min_symbols: 40,
            momentum: true,
            score: XsScore::Return,
            target_vol_annual: 0.0,
            market_symbol: None,
            market_ma_bars: 0,
            benchmark_symbol: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct XsPeriod {
    pub ts: i64,
    pub members: usize,
    pub gross_return_pct: f64,
    pub turnover: f64,
    pub cost_pct: f64,
    pub net_return_pct: f64,
    pub equity: f64,
    /// 本期敞口倍数（波动率目标）。
    pub scale: f64,
    /// 市场择时开关（false 表示本期清空）。
    pub market_on: bool,
}

/// 单个调仓点的截面评估结果。
#[derive(Debug, Clone, Serialize)]
pub struct XsIcPoint {
    pub ts: i64,
    pub members: usize,
    /// 本期信号分数与前瞻收益的 Spearman RankIC。
    pub rank_ic: f64,
    /// 按分数从低到高的十分组平均前瞻收益（百分数）；标的不足 10 个时为空。
    pub decile_returns_pct: Vec<f64>,
    /// 第 10 组（最高分）减第 1 组（最低分）的平均前瞻收益（百分数）。
    pub decile_spread_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct XsReport {
    pub start_ts: i64,
    pub end_ts: i64,
    pub initial_equity: f64,
    pub final_equity: f64,
    pub periods: Vec<XsPeriod>,
    pub monthly: Vec<(String, f64)>,
    /// 每个调仓点的截面评估序列。
    pub ic: Vec<XsIcPoint>,
    pub metrics: serde_json::Value,
}

fn bar_index(bars: &[Bar], ts: i64) -> Option<usize> {
    bars.binary_search_by_key(&ts, |bar| bar.close_time).ok()
}

fn lookback_return(bars: &[Bar], index: usize, lookback: usize) -> Option<f64> {
    if index < lookback {
        return None;
    }
    let close = bars[index].close;
    let base = bars[index - lookback].close;
    if close <= 0.0 || base <= 0.0 {
        return None;
    }
    let value = close / base - 1.0;
    value.is_finite().then_some(value)
}

/// 单标的分：回看收益与波动率；数据不足返回 None。
fn score_at(bars: &[Bar], index: usize, lookback: usize, vol_window: usize) -> Option<(f64, f64)> {
    if index < lookback.max(vol_window) {
        return None;
    }
    let close = bars[index].close;
    let base = bars[index - lookback].close;
    if close <= 0.0 || base <= 0.0 {
        return None;
    }
    let ret = close / base - 1.0;
    let start = index + 1 - vol_window;
    let mut sum = 0.0;
    let mut sum_sq = 0.0;
    let mut count = 0.0;
    for pair in bars[start..=index].windows(2) {
        let previous = pair[0].close;
        let current = pair[1].close;
        if previous <= 0.0 || current <= 0.0 {
            continue;
        }
        let value = (current / previous).ln();
        sum += value;
        sum_sq += value * value;
        count += 1.0;
    }
    if count < 2.0 {
        return None;
    }
    let mean = sum / count;
    let variance = (sum_sq / count - mean * mean).max(0.0);
    let sigma = variance.sqrt() * (vol_window as f64).sqrt();
    if !sigma.is_finite() || sigma <= 1e-9 {
        return None;
    }
    if !ret.is_finite() {
        return None;
    }
    Some((ret, sigma))
}

/// 窗口内逐 bar 对数收益，按 close_time 对齐；用于 beta 估计。
fn window_log_returns(bars: &[Bar], index: usize, window: usize) -> BTreeMap<i64, f64> {
    let start = index.saturating_sub(window);
    let mut out = BTreeMap::new();
    for cursor in (start + 1)..=index {
        let previous = bars[cursor - 1].close;
        let current = bars[cursor].close;
        if previous > 0.0 && current > 0.0 {
            out.insert(bars[cursor].close_time, (current / previous).ln());
        }
    }
    out
}

/// 以基准标的逐 bar 收益做 OLS，返回 beta；样本不足或基准方差近零时 None。
fn beta_vs_market(
    symbol_bars: &[Bar],
    symbol_index: usize,
    market_bars: &[Bar],
    market_index: usize,
    window: usize,
) -> Option<f64> {
    if symbol_index == 0 || market_index == 0 {
        return None;
    }
    let symbol_returns = window_log_returns(symbol_bars, symbol_index, window);
    let market_returns = window_log_returns(market_bars, market_index, window);
    let mut xs: Vec<f64> = Vec::new();
    let mut ys: Vec<f64> = Vec::new();
    for (ts, market_ret) in &market_returns {
        if let Some(symbol_ret) = symbol_returns.get(ts) {
            xs.push(*market_ret);
            ys.push(*symbol_ret);
        }
    }
    if xs.len() < 10 {
        return None;
    }
    let count = xs.len() as f64;
    let mean_x = xs.iter().sum::<f64>() / count;
    let mean_y = ys.iter().sum::<f64>() / count;
    let mut covariance = 0.0;
    let mut variance = 0.0;
    for index in 0..xs.len() {
        let dx = xs[index] - mean_x;
        covariance += dx * (ys[index] - mean_y);
        variance += dx * dx;
    }
    if variance <= 1e-12 {
        return None;
    }
    let beta = covariance / variance;
    beta.is_finite().then_some(beta)
}

/// 残差动量：`(lookback 收益 - beta × 基准 lookback 收益) / 已实现波动`。
fn residual_score_at(
    bars: &[Bar],
    index: usize,
    lookback: usize,
    vol_window: usize,
    market_bars: &[Bar],
    market_index: usize,
) -> Option<f64> {
    let (ret, sigma) = score_at(bars, index, lookback, vol_window)?;
    let market_ret = lookback_return(market_bars, market_index, lookback)?;
    let beta = beta_vs_market(bars, index, market_bars, market_index, lookback).unwrap_or(1.0);
    let residual = ret - beta * market_ret;
    if !residual.is_finite() {
        return None;
    }
    Some(residual / sigma)
}

/// 平均秩（并列取中点），用于 Spearman 相关。
fn average_ranks(values: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|left, right| values[*left].total_cmp(&values[*right]));
    let mut ranks = vec![0.0; values.len()];
    let mut cursor = 0usize;
    while cursor < order.len() {
        let mut end = cursor + 1;
        while end < order.len() && values[order[end]] == values[order[cursor]] {
            end += 1;
        }
        let rank = (cursor as f64 + (end - 1) as f64) / 2.0;
        for position in cursor..end {
            ranks[order[position]] = rank;
        }
        cursor = end;
    }
    ranks
}

/// Spearman RankIC；样本少于 3 或任一侧无方差时 None。
fn spearman_ic(pairs: &[(f64, f64)]) -> Option<f64> {
    if pairs.len() < 3 {
        return None;
    }
    let xs: Vec<f64> = pairs.iter().map(|pair| pair.0).collect();
    let ys: Vec<f64> = pairs.iter().map(|pair| pair.1).collect();
    let ranks_x = average_ranks(&xs);
    let ranks_y = average_ranks(&ys);
    let count = pairs.len() as f64;
    let mean_x = ranks_x.iter().sum::<f64>() / count;
    let mean_y = ranks_y.iter().sum::<f64>() / count;
    let mut covariance = 0.0;
    let mut variance_x = 0.0;
    let mut variance_y = 0.0;
    for index in 0..pairs.len() {
        let dx = ranks_x[index] - mean_x;
        let dy = ranks_y[index] - mean_y;
        covariance += dx * dy;
        variance_x += dx * dx;
        variance_y += dy * dy;
    }
    if variance_x <= 1e-12 || variance_y <= 1e-12 {
        return None;
    }
    Some(covariance / (variance_x.sqrt() * variance_y.sqrt()))
}

/// 按分数升序（从低到高）切成 `groups` 组，返回各组平均前瞻收益（百分数）。
fn decile_group_means(sorted: &[(f64, f64)], groups: usize) -> Vec<f64> {
    let count = sorted.len();
    if count == 0 || groups == 0 {
        return Vec::new();
    }
    let groups = groups.min(count);
    let mut means = Vec::with_capacity(groups);
    for group in 0..groups {
        let start = group * count / groups;
        let end = (group + 1) * count / groups;
        if start >= end {
            means.push(0.0);
            continue;
        }
        let average = sorted[start..end].iter().map(|pair| pair.1).sum::<f64>();
        means.push(average / (end - start) as f64 * 100.0);
    }
    means
}

fn month_key(ts: i64) -> String {
    // 只用于报表分组：按 30 天近似月份，与训练/研究脚本口径一致。
    let days = ts.div_euclid(86_400_000);
    format!("{}", days.div_euclid(30))
}

/// 当期候选：在评分前先收集，便于计算候选池均值作为基准缺失时的回退。
struct Candidate {
    symbol: String,
    ret: f64,
    sigma: f64,
    forward_return: f64,
    residual: Option<f64>,
}

pub fn run(dataset: &Dataset, config: &XsConfig) -> Result<XsReport, String> {
    if config.decile <= 0.0 || config.decile >= 0.5 {
        return Err("decile 必须在 (0, 0.5) 之间".into());
    }
    if config.gross <= 0.0 || config.gross > 4.0 {
        return Err("gross 必须在 (0, 4] 之间".into());
    }
    if config.rebalance_bars == 0 || config.lookback_bars == 0 || config.vol_window < 3 {
        return Err("rebalance/lookback 必须 >= 1，vol_window 必须 >= 3".into());
    }
    let timeline = dataset.timeline(config.start_ts, config.end_ts);
    if timeline.len() <= config.rebalance_bars + 2 {
        return Err("回测窗口太短".into());
    }
    let warmup = config.lookback_bars.max(config.vol_window);
    let benchmark_symbol = config
        .benchmark_symbol
        .as_deref()
        .unwrap_or("BTCUSDT")
        .to_string();
    let benchmark_bars = dataset.bars.get(&benchmark_symbol);
    let mut equity = config.initial_equity;
    let mut previous: BTreeMap<String, f64> = BTreeMap::new();
    let mut periods: Vec<XsPeriod> = Vec::new();
    let mut monthly: BTreeMap<String, f64> = BTreeMap::new();
    let mut ic_points: Vec<XsIcPoint> = Vec::new();
    // 未加杠杆的组合收益序列，用于波动率目标。
    let mut unscaled: Vec<f64> = Vec::new();
    let mut index = warmup;
    while index + 1 + config.rebalance_bars < timeline.len() {
        let signal_ts = timeline[index];
        let entry_ts = timeline[index + 1];
        let exit_ts = timeline[index + 1 + config.rebalance_bars];
        let benchmark_position = benchmark_bars.and_then(|bars| bar_index(bars, signal_ts));
        let benchmark_return = match (benchmark_bars, benchmark_position) {
            (Some(bars), Some(position)) => lookback_return(bars, position, config.lookback_bars),
            _ => None,
        };
        let mut candidates: Vec<Candidate> = Vec::new();
        for symbol in &config.symbols {
            let Some(bars) = dataset.bars.get(symbol) else {
                continue;
            };
            let Some(position) = bar_index(bars, signal_ts) else {
                continue;
            };
            let Some(entry) = bar_index(bars, entry_ts) else {
                continue;
            };
            let Some(exit) = bar_index(bars, exit_ts) else {
                continue;
            };
            let Some((ret, sigma)) =
                score_at(bars, position, config.lookback_bars, config.vol_window)
            else {
                continue;
            };
            let open = bars[entry].open;
            let close = bars[exit].open;
            if open <= 0.0 || close <= 0.0 {
                continue;
            }
            let residual = if config.score == XsScore::Residual {
                benchmark_bars
                    .zip(benchmark_position)
                    .and_then(|(market, market_index)| {
                        residual_score_at(
                            bars,
                            position,
                            config.lookback_bars,
                            config.vol_window,
                            market,
                            market_index,
                        )
                    })
            } else {
                None
            };
            candidates.push(Candidate {
                symbol: symbol.clone(),
                ret,
                sigma,
                forward_return: close / open - 1.0,
                residual,
            });
        }
        let fallback_market_return = if candidates.is_empty() {
            0.0
        } else {
            candidates.iter().map(|item| item.ret).sum::<f64>() / candidates.len() as f64
        };
        let market_return = benchmark_return.unwrap_or(fallback_market_return);
        let mut scored: Vec<(String, f64, f64)> = Vec::new();
        for item in candidates {
            let raw = match config.score {
                XsScore::Return => item.ret,
                XsScore::VolAdjusted => item.ret / item.sigma,
                XsScore::Residual => match item.residual {
                    Some(value) => value,
                    None => (item.ret - market_return) / item.sigma,
                },
            };
            if !raw.is_finite() {
                continue;
            }
            let score = if config.momentum { raw } else { -raw };
            scored.push((item.symbol, score, item.forward_return));
        }
        if scored.len() >= 3 {
            let mut pairs: Vec<(f64, f64)> = scored.iter().map(|item| (item.1, item.2)).collect();
            if let Some(rank_ic) = spearman_ic(&pairs) {
                pairs.sort_by(|left, right| left.0.total_cmp(&right.0));
                let decile_returns = if pairs.len() >= 10 {
                    decile_group_means(&pairs, 10)
                } else {
                    Vec::new()
                };
                let decile_spread = if decile_returns.len() == 10 {
                    decile_returns[9] - decile_returns[0]
                } else {
                    0.0
                };
                ic_points.push(XsIcPoint {
                    ts: exit_ts,
                    members: pairs.len(),
                    rank_ic,
                    decile_returns_pct: decile_returns,
                    decile_spread_pct: decile_spread,
                });
            }
        }
        let mut target: BTreeMap<String, f64> = BTreeMap::new();
        if scored.len() >= config.min_symbols {
            scored.sort_by(|left, right| right.1.total_cmp(&left.1));
            let count = ((scored.len() as f64 * config.decile).floor() as usize).max(1);
            if count * 2 > scored.len() {
                return Err("decile 过大：多空两侧重叠".into());
            }
            let leg_weight = config.gross / 2.0 / count as f64;
            for (symbol, _, _) in scored.iter().take(count) {
                target.insert(symbol.clone(), leg_weight);
            }
            for (symbol, _, _) in scored.iter().rev().take(count) {
                target.insert(symbol.clone(), -leg_weight);
            }
        }
        // 市场择时：标的价格在均线下方时清空组合，避免在下跌 regime 里做多强势股。
        let mut market_on = true;
        if let Some(market) = config.market_symbol.as_deref() {
            if config.market_ma_bars > 1 {
                market_on = dataset
                    .bars
                    .get(market)
                    .and_then(|bars| {
                        let position = bar_index(bars, signal_ts)?;
                        if position + 1 < config.market_ma_bars {
                            return None;
                        }
                        let start = position + 1 - config.market_ma_bars;
                        let sum: f64 = bars[start..=position].iter().map(|bar| bar.close).sum();
                        let sma = sum / config.market_ma_bars as f64;
                        Some(bars[position].close >= sma)
                    })
                    .unwrap_or(true);
            }
        }
        // 波动率目标：用已实现（未加杠杆）的组合波动决定本期敞口，不使用未来数据。
        let periods_per_year = 365.0 * 24.0 / config.rebalance_bars as f64;
        let mut scale = 1.0;
        if config.target_vol_annual > 0.0 && unscaled.len() >= 10 {
            let window = unscaled.len().min(30);
            let recent = &unscaled[unscaled.len() - window..];
            let mean = recent.iter().sum::<f64>() / window as f64;
            let variance = recent
                .iter()
                .map(|value| (value - mean).powi(2))
                .sum::<f64>()
                / window as f64;
            let vol = (variance.sqrt() * periods_per_year.sqrt() * 100.0).max(1e-6);
            scale = (config.target_vol_annual / vol).clamp(0.25, 2.0);
        }
        if !market_on {
            scale = 0.0;
            target.clear();
        }
        for weight in target.values_mut() {
            *weight *= scale;
        }
        // 组合收益：等权，按下一根开盘建仓、持有到调仓点开盘。
        let mut gross_return = 0.0;
        let mut used = 0usize;
        for (symbol, weight) in &target {
            let Some(bars) = dataset.bars.get(symbol) else {
                continue;
            };
            let Some(entry) = bar_index(bars, entry_ts) else {
                continue;
            };
            let Some(exit) = bar_index(bars, exit_ts) else {
                continue;
            };
            let open = bars[entry].open;
            let close = bars[exit].open;
            if open <= 0.0 || close <= 0.0 {
                continue;
            }
            gross_return += weight * (close / open - 1.0);
            used += 1;
        }
        if !target.is_empty() && used == 0 {
            index += config.rebalance_bars;
            continue;
        }
        // 换手成本：新旧权重差的绝对值之和 × 单边成本。
        let mut turnover = 0.0;
        let mut keys: Vec<&String> = target.keys().collect();
        for symbol in previous.keys() {
            if !target.contains_key(symbol) {
                keys.push(symbol);
            }
        }
        for symbol in keys {
            let before = previous.get(symbol).copied().unwrap_or(0.0);
            let after = target.get(symbol).copied().unwrap_or(0.0);
            turnover += (after - before).abs();
        }
        let cost_rate = (config.fee_bps + config.slippage_bps) / 10_000.0;
        let cost = turnover * cost_rate;
        let net_return = gross_return - cost;
        equity *= 1.0 + net_return;
        if scale > 0.0 {
            unscaled.push(gross_return / scale);
        }
        previous = target;
        *monthly.entry(month_key(exit_ts)).or_insert(0.0) += net_return * 100.0;
        periods.push(XsPeriod {
            ts: exit_ts,
            members: used,
            gross_return_pct: gross_return * 100.0,
            turnover,
            cost_pct: cost * 100.0,
            net_return_pct: net_return * 100.0,
            equity,
            scale,
            market_on,
        });
        index += config.rebalance_bars;
    }
    if periods.is_empty() {
        return Err("没有任何可用调仓点：检查标的、窗口与 min_symbols".into());
    }
    let returns: Vec<f64> = periods.iter().map(|item| item.net_return_pct).collect();
    let count = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / count;
    let variance = returns
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / count;
    let std = variance.sqrt();
    let periods_per_year = 365.0 * 24.0 / config.rebalance_bars as f64;
    let total_pct = (equity / config.initial_equity - 1.0) * 100.0;
    let years = count / periods_per_year;
    let annualized = if years > 0.0 {
        ((equity / config.initial_equity).powf(1.0 / years) - 1.0) * 100.0
    } else {
        0.0
    };
    let mut peak = config.initial_equity;
    let mut max_dd: f64 = 0.0;
    for period in &periods {
        peak = peak.max(period.equity);
        if peak > 0.0 {
            max_dd = max_dd.min(period.equity / peak - 1.0);
        }
    }
    let wins = returns.iter().filter(|value| **value > 0.0).count() as f64 / count;
    let turnover = periods.iter().map(|item| item.turnover).sum::<f64>() / count;
    let cost = periods.iter().map(|item| item.cost_pct).sum::<f64>() / count;
    let ic_values: Vec<f64> = ic_points.iter().map(|point| point.rank_ic).collect();
    let ic_count = ic_values.len() as f64;
    let ic_mean = if ic_count > 0.0 {
        ic_values.iter().sum::<f64>() / ic_count
    } else {
        0.0
    };
    let ic_variance = if ic_count > 0.0 {
        ic_values
            .iter()
            .map(|value| (value - ic_mean).powi(2))
            .sum::<f64>()
            / ic_count
    } else {
        0.0
    };
    let ic_std = ic_variance.sqrt();
    let rank_icir = if ic_std > 0.0 { ic_mean / ic_std } else { 0.0 };
    let rank_ic_t = if ic_std > 0.0 {
        ic_mean / ic_std * ic_count.sqrt()
    } else {
        0.0
    };
    let positive_ic_ratio = if ic_count > 0.0 {
        ic_values.iter().filter(|value| **value > 0.0).count() as f64 / ic_count * 100.0
    } else {
        0.0
    };
    let spread_values: Vec<f64> = ic_points
        .iter()
        .filter(|point| point.decile_returns_pct.len() == 10)
        .map(|point| point.decile_spread_pct)
        .collect();
    let spread_count = spread_values.len() as f64;
    let spread_mean = if spread_count > 0.0 {
        spread_values.iter().sum::<f64>() / spread_count
    } else {
        0.0
    };
    let spread_win_rate = if spread_count > 0.0 {
        spread_values.iter().filter(|value| **value > 0.0).count() as f64 / spread_count * 100.0
    } else {
        0.0
    };
    let mut decile_sums = [0.0f64; 10];
    let mut decile_count = 0usize;
    for point in &ic_points {
        if point.decile_returns_pct.len() != 10 {
            continue;
        }
        for (slot, value) in decile_sums.iter_mut().zip(&point.decile_returns_pct) {
            *slot += *value;
        }
        decile_count += 1;
    }
    let decile_avg_returns: Vec<f64> = if decile_count > 0 {
        decile_sums
            .iter()
            .map(|value| value / decile_count as f64)
            .collect()
    } else {
        Vec::new()
    };
    let metrics = serde_json::json!({
        "periods": periods.len(),
        "total_return_pct": round2(total_pct),
        "annualized_return_pct": round2(annualized),
        "sharpe": round2(if std > 0.0 { mean / std * periods_per_year.sqrt() } else { 0.0 }),
        "max_drawdown_pct": round2(max_dd * 100.0),
        "period_win_rate": round2(wins * 100.0),
        "mean_period_pct": round2(mean),
        "std_period_pct": round2(std),
        "avg_turnover": round2(turnover),
        "avg_cost_pct": round2(cost),
        "gross": config.gross,
        "decile": config.decile,
        "lookback_bars": config.lookback_bars,
        "rebalance_bars": config.rebalance_bars,
        "momentum": config.momentum,
        "score": match config.score {
            XsScore::Return => "return",
            XsScore::VolAdjusted => "vol_adjusted",
            XsScore::Residual => "residual",
        },
        "benchmark_symbol": benchmark_symbol,
        "target_vol_annual": config.target_vol_annual,
        "market_symbol": config.market_symbol.clone(),
        "market_ma_bars": config.market_ma_bars,
        "active_periods": periods.iter().filter(|item| item.market_on).count(),
        "members_per_leg": ((config.symbols.len() as f64 * config.decile).floor() as usize).max(1),
        "ic_periods": ic_values.len(),
        "rank_ic_mean": round4(ic_mean),
        "rank_ic_std": round4(ic_std),
        "rank_icir": round4(rank_icir),
        "rank_ic_t": round2(rank_ic_t),
        "positive_ic_ratio_pct": round2(positive_ic_ratio),
        "decile_avg_returns_pct": decile_avg_returns
            .iter()
            .map(|value| round2(*value))
            .collect::<Vec<_>>(),
        "decile_spread_mean_pct": round2(spread_mean),
        "decile_spread_win_rate_pct": round2(spread_win_rate),
    });
    Ok(XsReport {
        start_ts: config.start_ts,
        end_ts: config.end_ts,
        initial_equity: config.initial_equity,
        final_equity: equity,
        periods,
        monthly: monthly.into_iter().collect(),
        ic: ic_points,
        metrics,
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::data::{Bar, Dataset, DatasetMeta};

    fn bars(count: usize, step: f64) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = 100.0 * (1.0 + step * index as f64);
                Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: close,
                    high: close * 1.001,
                    low: close * 0.999,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    fn growth_bars(count: usize, log_return: f64, noise: f64, noise_period: usize) -> Vec<Bar> {
        let mut price = 100.0;
        (0..count)
            .map(|index| {
                let half = (noise_period / 2).max(1);
                let sign = if (index / half).is_multiple_of(2) {
                    1.0
                } else {
                    -1.0
                };
                price *= (log_return + sign * noise).exp();
                Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: price,
                    high: price * 1.001,
                    low: price * 0.999,
                    close: price,
                    volume: 10.0,
                }
            })
            .collect()
    }

    fn dataset(symbols: usize, count: usize) -> Dataset {
        let mut map = BTreeMap::new();
        for index in 0..symbols {
            // 每个标的斜率不同，排名稳定，便于验证多空方向。
            map.insert(
                format!("S{index}"),
                bars(count, 0.001 * (index as f64 + 1.0)),
            );
        }
        Dataset::new(
            DatasetMeta {
                exchange: "test".into(),
                timeframe: "1h".into(),
                start_ts: 0,
                end_ts: i64::MAX,
                source: "test".into(),
            },
            map,
        )
    }

    #[test]
    fn momentum_long_short_picks_top_and_bottom() {
        let data = dataset(20, 200);
        let config = XsConfig {
            symbols: (0..20).map(|index| format!("S{index}")).collect(),
            start_ts: 0,
            end_ts: i64::MAX,
            decile: 0.2,
            rebalance_bars: 24,
            lookback_bars: 12,
            min_symbols: 10,
            ..XsConfig::default()
        };
        let report = run(&data, &config).expect("截面回测应成功");
        assert!(!report.periods.is_empty());
        // 斜率最高的标的持续上涨：动量组合应当盈利。
        assert!(report.final_equity > report.initial_equity);
    }

    #[test]
    fn reversal_flips_the_result() {
        let data = dataset(20, 200);
        let mut config = XsConfig {
            symbols: (0..20).map(|index| format!("S{index}")).collect(),
            start_ts: 0,
            end_ts: i64::MAX,
            decile: 0.2,
            rebalance_bars: 24,
            lookback_bars: 12,
            min_symbols: 10,
            ..XsConfig::default()
        };
        config.momentum = false;
        let report = run(&data, &config).expect("截面回测应成功");
        assert!(report.final_equity < report.initial_equity);
    }

    #[test]
    fn rejects_bad_decile() {
        let data = dataset(20, 200);
        let config = XsConfig {
            symbols: (0..20).map(|index| format!("S{index}")).collect(),
            decile: 0.6,
            ..XsConfig::default()
        };
        assert!(run(&data, &config).is_err());
    }

    #[test]
    fn residual_score_removes_market_beta() {
        let market_return = 0.01;
        let noise = 0.001;
        let market = growth_bars(200, market_return, noise, 2);
        // A 的 beta=2、无 alpha；B 的 beta=0、每天 0.5% alpha。
        let high_beta = growth_bars(200, 2.0 * market_return, 2.0 * noise, 2);
        let alpha_only = growth_bars(200, 0.005, noise, 4);
        let index = 150;
        let beta = beta_vs_market(&high_beta, index, &market, index, 48).expect("beta 应可估计");
        assert!(
            (beta - 2.0).abs() < 0.05,
            "高 beta 标的的 beta 应接近 2，实际 {beta}"
        );
        let score_a = residual_score_at(&high_beta, index, 48, 24, &market, index)
            .expect("高 beta 标的分应可计算");
        let score_b = residual_score_at(&alpha_only, index, 48, 24, &market, index)
            .expect("alpha 标的分应可计算");
        assert!(
            score_b > score_a,
            "残差打分应让无 beta 的 alpha 标的排在纯 beta 标的之前：{score_b} vs {score_a}"
        );
    }

    #[test]
    fn spearman_ic_detects_perfect_ordering() {
        let positive = [(1.0, 10.0), (2.0, 20.0), (3.0, 30.0), (4.0, 40.0)];
        let negative = [(1.0, 40.0), (2.0, 30.0), (3.0, 20.0), (4.0, 10.0)];
        assert!((spearman_ic(&positive).unwrap() - 1.0).abs() < 1e-9);
        assert!((spearman_ic(&negative).unwrap() + 1.0).abs() < 1e-9);
    }

    #[test]
    fn rank_ic_is_reported_for_linear_universe() {
        let data = dataset(20, 200);
        let config = XsConfig {
            symbols: (0..20).map(|index| format!("S{index}")).collect(),
            start_ts: 0,
            end_ts: i64::MAX,
            decile: 0.2,
            rebalance_bars: 24,
            lookback_bars: 12,
            min_symbols: 10,
            ..XsConfig::default()
        };
        let report = run(&data, &config).expect("截面回测应成功");
        assert!(!report.ic.is_empty(), "应输出每期 RankIC");
        let mean_ic = report.metrics["rank_ic_mean"]
            .as_f64()
            .expect("metrics 应包含 rank_ic_mean");
        assert!(
            mean_ic > 0.9,
            "线性 universe 的 RankIC 应接近 1，实际 {mean_ic}"
        );
        assert_eq!(
            report.metrics["decile_avg_returns_pct"]
                .as_array()
                .expect("应输出十分组平均收益")
                .len(),
            10
        );
    }
}
