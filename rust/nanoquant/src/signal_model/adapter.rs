//! 运行时 -> 模型的特征帧适配：多周期 K 线、资金费/OI/盘口/截面排名组装。
//!
//! 这里只做数据组装，不做交易决策；模型进程的请求与失败处理在 runtime 上层。

use std::collections::{BTreeMap, HashMap};

use nanoquant_model_sdk::{FeatureFrame, MarketContext};

use crate::providers::{CandleSnapshot, MarketSnapshot};
use crate::signal_model::feature_store::{self, FrameBuild, SymbolInput};
use crate::signal_model::features::cross_section_rank;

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

fn return_24h(bars: &[CandleSnapshot]) -> Option<f64> {
    if bars.len() < 25 {
        return None;
    }
    let current = bars.last()?.close;
    let base = bars[bars.len() - 25].close;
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
    if values.len() % 2 == 0 {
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
    regime_confidence: f64,
    extras: &SymbolExtras,
) -> Result<FrameBuild, String> {
    let mut returns: BTreeMap<String, f64> = BTreeMap::new();
    for market in markets {
        if let Some(value) = return_24h(candles_for(market, timeframe, "1h", candles_1h)) {
            returns.insert(market.symbol.clone(), value);
        }
    }
    let ranks = cross_section_rank(&returns);
    let spreads: Vec<f64> = markets.iter().map(|market| market.spread_bps).collect();
    let btc_return = returns.get("BTCUSDT").copied();

    let mut inputs = Vec::with_capacity(markets.len());
    for market in markets {
        let mut input = SymbolInput::new(&market.symbol);
        input.candles_1h = candles_for(market, timeframe, "1h", candles_1h).to_vec();
        input.candles_4h = candles_for(market, timeframe, "4h", candles_4h).to_vec();
        input.candles_1d = candles_for(market, timeframe, "1d", candles_1d).to_vec();
        if market.funding_rate.is_finite() {
            input.funding_rate = Some(market.funding_rate);
        }
        if market.open_interest.is_finite() && market.open_interest > 0.0 {
            input.open_interest = Some(market.open_interest);
        }
        if market.open_interest_change_pct.is_finite() {
            input.oi_change_pct = Some(market.open_interest_change_pct);
        }
        if market.spread_bps.is_finite() && market.spread_bps >= 0.0 {
            input.spread_bps = Some(market.spread_bps);
        }
        if market.quote_volume.is_finite() && market.quote_volume >= 0.0 {
            input.quote_volume_24h = Some(market.quote_volume);
        }
        input.book_imbalance = crate::book_stream::imbalance(&market.symbol);
        input.taker_buy_sell_delta = crate::book_stream::taker_delta(&market.symbol);
        input.depth_usd = extras.depth_usd.get(&market.symbol).copied();
        input.listing_age_days = extras.listing_age_days.get(&market.symbol).copied();
        input.funding_percentile = extras.funding_percentile.get(&market.symbol).copied();
        input.cross_section_rank = ranks.get(&market.symbol).copied();
        inputs.push(input);
    }

    let context = MarketContext {
        regime: regime.to_string(),
        regime_confidence: regime_confidence.clamp(0.0, 1.0),
        btc_return_24h: btc_return,
        universe_size: markets.len() as i64,
        median_spread_bps: median(spreads),
    };
    feature_store::build_frame(as_of_ms, mode, inputs, context)
}

/// 只暴露给 runtime 的签名：返回 `FrameBuild`，调用方负责请求模型。
pub fn frame_for_runtime(
    as_of_ms: i64,
    mode: &str,
    markets: &[MarketSnapshot],
    timeframe: &str,
    candles_1h: &HashMap<String, Vec<CandleSnapshot>>,
    candles_4h: &HashMap<String, Vec<CandleSnapshot>>,
    candles_1d: &HashMap<String, Vec<CandleSnapshot>>,
    regime: &str,
    regime_confidence: f64,
    extras: &SymbolExtras,
) -> Result<FeatureFrame, String> {
    build_frame(
        as_of_ms,
        mode,
        markets,
        timeframe,
        candles_1h,
        candles_4h,
        candles_1d,
        regime,
        regime_confidence,
        extras,
    )
    .map(|build| build.frame)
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
            0.6,
            &extras,
        )
        .unwrap();
        assert_eq!(build.frame.symbols.len(), 2);
        let aaa: &SymbolFeatures = build.frame.symbols.iter().find(|s| s.symbol == "AAAUSDT").unwrap();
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
            0.0,
            &SymbolExtras::default(),
        )
        .unwrap();
        assert_eq!(build.dropped_future_bars, 1);
        assert_eq!(build.frame.symbols[0].candles_1h.len(), 10);
    }
}