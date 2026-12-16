//! NanoQuant 共享信号库：入场策略、证据插件接口与声明式插件。
//!
//! 本 crate 不依赖主服务，也不依赖任何模型 crate，只依赖 `serde`/`serde_json`。
//! 主服务与信号模型共用同一份策略实现：主服务沿用「12 策略 + 综合因子」竞争链路，
//! 信号模型在内部把策略与因子作为证据统一消费（见 `plugin`）。
//!
//! 新增策略/因子有两条路：
//! 1. 实现 [`plugin::EvidencePlugin`] 并注册到 [`plugin::PluginRegistry`]；
//! 2. 写一条 JSON 声明（见 [`declarative`]），无需重新编译。

pub mod declarative;
pub mod entry_strategies;
pub mod plugin;
pub mod strategy_plugins;

/// 已收盘 K 线快照。字段与主服务历史定义逐字一致，搬迁后由主服务 `providers` 直接复用。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CandleSnapshot {
    pub close_time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// 一个价格档位上的主动买卖成交额。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FootprintLevel {
    pub price: f64,
    pub buy_usd: f64,
    pub sell_usd: f64,
}

/// 与主服务 `providers::candle_metrics` 口径一致的 ATR% 与量比。
///
/// `atr_pct` = 最近 `atr_period` 根真实波幅均值 / 最新收盘价 × 100；
/// `vol_ratio` = 最新成交量 / 最近 20 根平均成交量；两者四舍五入到 4 位小数。
pub fn candle_metrics(candles: &[CandleSnapshot], atr_period: usize) -> Option<(f64, f64)> {
    if atr_period == 0 || candles.len() <= atr_period || candles.len() < 20 {
        return None;
    }
    let start = candles.len() - atr_period - 1;
    let range_sum: f64 = candles[start..]
        .windows(2)
        .map(|pair| {
            let current = &pair[1];
            (current.high - current.low)
                .max((current.high - pair[0].close).abs())
                .max((current.low - pair[0].close).abs())
        })
        .sum();
    let atr = range_sum / atr_period as f64;
    let last = candles.last()?;
    let recent = &candles[candles.len() - 20..];
    let average_volume = recent.iter().map(|candle| candle.volume / 20.0).sum::<f64>();
    let atr_pct = atr / last.close * 100.0;
    let vol_ratio = if average_volume > 0.0 {
        last.volume / average_volume
    } else {
        0.0
    };
    if !atr_pct.is_finite() || !vol_ratio.is_finite() {
        return None;
    }
    let round4 = |value: f64| (value * 10_000.0).round_ties_even() / 10_000.0;
    Some((round4(atr_pct), round4(vol_ratio)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candles(count: usize) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 10.0 + index as f64,
            })
            .collect()
    }

    #[test]
    fn candle_metrics_matches_host_definition() {
        let (atr_pct, vol_ratio) = candle_metrics(&candles(30), 14).unwrap();
        // 恒定 2% 区间、收盘 100 → ATR% = 2.0；最新量 39 / 最近 20 根均量 29.5。
        assert!((atr_pct - 2.0).abs() < 1e-9);
        assert!((vol_ratio - 39.0 / 29.5).abs() < 1e-4);
    }

    #[test]
    fn candle_metrics_needs_enough_history() {
        assert!(candle_metrics(&candles(14), 14).is_none());
        assert!(candle_metrics(&candles(19), 14).is_none());
        assert!(candle_metrics(&candles(30), 0).is_none());
    }
}
