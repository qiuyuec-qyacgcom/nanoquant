//! 运行时 -> 模型的特征帧适配：多周期 K 线、资金费/OI/盘口/截面排名组装。
//!
//! 这里只做数据组装，不做交易决策；模型进程的请求与失败处理在 runtime 上层。

use std::collections::{BTreeMap, HashMap};

use nanoquant_model_sdk::MarketContext;

use crate::providers::{CandleSnapshot, MarketSnapshot};
use crate::signal_model::feature_store::{self, FrameBuild, SymbolInput};
use crate::signal_model::features::{cross_section_rank, cross_section_zscore};

/// 需要从数据库或扫描快照单独取的特征。
#[derive(Debug, Clone, Default)]
pub struct SymbolExtras {
    /// 截至 `as_of` 的上市天数。
    pub listing_age_days: HashMap<String, i64>,
    /// 盘口 ±1% 名义深度（USD）。
    pub depth_usd: HashMap<String, f64>,
    /// 资金费历史分位 `[0,1]`。
    pub funding_percentile: HashMap<String, f64>,
}

fn candles_for<'a>(
    market: &'a MarketSnapshot,
    timeframe: &str,
    target: &str,
    map: &'a HashMap<String, Vec<CandleSnapshot>>,
) -> &'a [CandleSnapshot] {
    if let Some(bars) = map.get(&market.symbol) {
        return bars;
    }
    if timeframe == target {
        return &market.candles;
    }
    &[]
}

/// 模型的主周期输入统一放在 `candles_1h` 槽位；15m/30m 也走这里，
/// 避免策略周期切换后模型仍拿旧的 1h 数据做判断。
fn primary_candles<'a>(
    market: &'a MarketSnapshot,
    timeframe: &str,
    map: &'a HashMap<String, Vec<CandleSnapshot>>,
) -> &'a [CandleSnapshot] {
    if let Some(bars) = map.get(&market.symbol) {
        return bars;
    }
    if crate::history::interval_ms(timeframe).is_some() {
        return &market.candles;
    }
    &[]
}

fn return_24h(bars: &[CandleSnapshot], interval_ms: i64) -> Option<f64> {
    let lookback = ((24 * 3_600_000) / interval_ms.max(1)).max(1) as usize;
    if bars.len() <= lookback {
        return None;
    }
    let current = bars.last()?.close;
    let base = bars[bars.len() - 1 - lookback].close;
    if !current.is_finite() || !base.is_finite() || base <= 0.0 {
        return None;
    }
    Some((current / base - 1.0) * 100.0)
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.retain(|value| value.is_finite());
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        Some((values[middle - 1] + values[middle]) / 2.0)
    } else {
        Some(values[middle])
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_frame(
    as_of_ms: i64,
    mode: &str,
    markets: &[MarketSnapshot],
    timeframe: &str,
    candles_1h: &HashMap<String, Vec<CandleSnapshot>>,
    candles_4h: &HashMap<String, Vec<CandleSnapshot>>,
    candles_1d: &HashMap<String, Vec<CandleSnapshot>>,
    regime: &str,

    extras: &SymbolExtras,
) -> Result<FrameBuild, String> {
    let mut returns: BTreeMap<String, f64> = BTreeMap::new();
    // 24h 收益按主周期 bar 数换算；1h 周期等价于原来的 24 根窗口。
    let interval_ms = crate::history::interval_ms(timeframe).unwrap_or(3_600_000);
    for market in markets {
        if let Some(value) = return_24h(primary_candles(market, timeframe, candles_1h), interval_ms)
        {
            returns.insert(market.symbol.clone(), value);
        }
    }
    let ranks = cross_section_rank(&returns);
    let zscores = cross_section_zscore(&returns);
    let spreads: Vec<f64> = markets.iter().map(|market| market.spread_bps).collect();
    let btc_return = returns.get("BTCUSDT").copied();

    let mut inputs = Vec::with_capacity(markets.len());
    for market in markets {
        let mut input = SymbolInput::new(&market.symbol);
        feature_store::apply_market_snapshot(&mut input, market, timeframe);
        input.candles_1h = primary_candles(market, timeframe, candles_1h).to_vec();
        input.candles_4h = candles_for(market, timeframe, "4h", candles_4h).to_vec();
        input.candles_1d = candles_for(market, timeframe, "1d", candles_1d).to_vec();
        input.depth_usd = extras.depth_usd.get(&market.symbol).copied();
        input.listing_age_days = extras.listing_age_days.get(&market.symbol).copied();
        input.funding_percentile = extras.funding_percentile.get(&market.symbol).copied();
        input.cross_section_rank = ranks.get(&market.symbol).copied();
        input.cross_section_zscore = zscores.get(&market.symbol).copied();
        inputs.push(input);
    }

    let context = MarketContext {
        regime: regime.to_string(),

        btc_return_24h: btc_return,
        universe_size: markets.len() as i64,
        median_spread_bps: median(spreads),
    };
    feature_store::build_frame(as_of_ms, mode, inputs, context)
}

#[cfg(test)]
mod tests {
    use nanoquant_model_sdk::SymbolFeatures;

    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn candles(count: usize, start_price: f64) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| CandleSnapshot {
                close_time: (index as i64 + 1) * HOUR_MS,
                open: start_price + index as f64,
                high: start_price + index as f64 + 0.5,
                low: start_price + index as f64 - 0.5,
                close: start_price + index as f64,
                volume: 10.0,
            })
            .collect()
    }

    fn market(symbol: &str) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.into(),
            mark_price: 200.0,
            timestamp: 200,
            quote_volume: 100_000_000.0,
            funding_rate: 0.0001,
            open_interest: 1_000_000.0,
            open_interest_change_pct: 1.5,
            open_interest_change_4h_pct: None,
            top_position_ratio: None,
            top_position_ratio_pct: None,
            bid: 199.9,
            ask: 200.1,
            spread_bps: 10.0,
            candles: candles(120, 100.0),
        }
    }

    #[test]
    fn frame_contains_all_symbols_and_cross_section_rank() {
        let markets = vec![market("AAAUSDT"), market("BBBUSDT")];
        let mut candles_1h = HashMap::new();
        candles_1h.insert("AAAUSDT".to_string(), candles(120, 100.0));
        candles_1h.insert("BBBUSDT".to_string(), candles(120, 200.0));
        let extras = SymbolExtras {
            listing_age_days: HashMap::from([("AAAUSDT".to_string(), 400)]),
            depth_usd: HashMap::from([("AAAUSDT".to_string(), 500_000.0)]),
            funding_percentile: HashMap::from([("AAAUSDT".to_string(), 0.9)]),
        };
        let build = build_frame(
            200 * HOUR_MS,
            "live",
            &markets,
            "4h",
            &candles_1h,
            &HashMap::new(),
            &HashMap::new(),
            "range",
            &extras,
        )
        .unwrap();
        assert_eq!(build.frame.symbols.len(), 2);
        let aaa: &SymbolFeatures = build
            .frame
            .symbols
            .iter()
            .find(|s| s.symbol == "AAAUSDT")
            .unwrap();
        assert_eq!(aaa.candles_1h.len(), 120);
        assert!(aaa.cross_section_rank.is_some(), "全市场截面排名必须写入");
        assert_eq!(aaa.listing_age_days, Some(400));
        assert_eq!(aaa.depth_usd, Some(500_000.0));
        assert_eq!(aaa.funding_percentile, Some(0.9));
        assert_eq!(
            aaa.candles_4h.len(),
            120,
            "策略周期为 4h 时直接复用快照 K 线"
        );
        assert!(aaa.candles_1d.is_empty(), "没有 1d 数据时保持为空，不伪造");
    }

    #[test]
    fn selected_intraday_timeframe_stays_in_primary_slot() {
        let markets = vec![market("AAAUSDT")];
        let extras = SymbolExtras::default();
        for timeframe in ["15m", "30m"] {
            let build = build_frame(
                200 * HOUR_MS,
                "live",
                &markets,
                timeframe,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                "range",
                &extras,
            )
            .unwrap();
            assert_eq!(
                build.frame.symbols[0].candles_1h.len(),
                120,
                "{timeframe} 主周期必须使用快照 K 线，不能留空"
            );
            assert!(
                build.frame.symbols[0].candles_4h.is_empty(),
                "{timeframe} 不再额外拉固定 4h"
            );
        }
    }

    #[test]
    fn return_24h_uses_interval_aware_lookback() {
        let bars = candles(97, 100.0);
        let expected_15m = (bars.last().unwrap().close / bars[0].close - 1.0) * 100.0;
        let value_15m = return_24h(&bars, 15 * 60_000).unwrap();
        assert!((value_15m - expected_15m).abs() < 1e-9);

        let base = bars.len() - 1 - 24;
        let expected_1h = (bars.last().unwrap().close / bars[base].close - 1.0) * 100.0;
        let value_1h = return_24h(&bars, HOUR_MS).unwrap();
        assert!((value_1h - expected_1h).abs() < 1e-9);
    }

    #[test]
    fn future_bars_are_dropped_by_feature_store() {
        let markets = vec![market("AAAUSDT")];
        let mut candles_1h = HashMap::new();
        let mut bars = candles(10, 100.0);
        bars.push(CandleSnapshot {
            close_time: 11 * HOUR_MS,
            open: 110.0,
            high: 111.0,
            low: 109.0,
            close: 110.0,
            volume: 1.0,
        });
        candles_1h.insert("AAAUSDT".to_string(), bars);
        let build = build_frame(
            10 * HOUR_MS,
            "replay",
            &markets,
            "1h",
            &candles_1h,
            &HashMap::new(),
            &HashMap::new(),
            "unknown",
            &SymbolExtras::default(),
        )
        .unwrap();
        assert_eq!(build.dropped_future_bars, 1);
        assert_eq!(build.frame.symbols[0].candles_1h.len(), 10);
    }
}
