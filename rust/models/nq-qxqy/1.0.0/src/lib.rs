//! NQ-全新全异 v1 信号模型。
//!
//! 输入 `FeatureFrame`（全市场点时特征），输出 `SignalBatch`。
//! 六个因子（趋势/均值回归/突破/资金费/截面/订单流）与 regime 闸门全部内聚在本模型内，
//! 不再存在独立factor模块或factor对象。

pub mod indicators;
pub mod meta;
pub mod model;

use nanoquant_model_sdk::{FeatureFrame, ModelError, Signal, SignalBatch, SignalModel};

/// 完整模型版本号，写入每条信号与 `SignalBatch`。
pub const MODEL_VERSION: &str = "nq-qxqy-1.0.0";

pub struct NqQxqyV1;

impl SignalModel for NqQxqyV1 {
    fn evaluate(&self, frame: &FeatureFrame) -> Result<Vec<Signal>, ModelError> {
        Ok(evaluate_frame(frame)?.signals)
    }
}

pub fn evaluate_frame(frame: &FeatureFrame) -> Result<SignalBatch, ModelError> {
    evaluate_frame_with_params(frame, &meta::MetaParams::default())
}

/// 用 manifest 参数评估；线上进程与回测门禁共用同一入口。
pub fn evaluate_frame_with_params(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
) -> Result<SignalBatch, ModelError> {
    frame.validate()?;
    let context = model::Context::build(&frame.symbols, frame.market.btc_return_24h);
    let mut signals = Vec::new();
    for symbol in &frame.symbols {
        let regime = model::classify_regime(symbol, &frame.market.regime);
        let atr = indicators::atr_pct(&symbol.candles_1h, 14).unwrap_or(0.0);
        let close = symbol
            .candles_1h
            .last()
            .map(|bar| bar.close)
            .unwrap_or(0.0);
        if close <= 0.0 {
            continue;
        }
        let factors = model::evaluate_factors(symbol, &context);
        if let Some(decision) = meta::combine_with(params, &regime, &factors, atr, close) {
            signals.push(meta::signal_with(params, &symbol.symbol, &decision));
        }
    }
    Ok(SignalBatch {
        as_of: frame.as_of,
        model_version: MODEL_VERSION.to_string(),
        signals,
    })
}

#[cfg(test)]
mod tests {
    use nanoquant_model_sdk::{Bar, MarketContext, SymbolFeatures};

    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn symbol(name: &str, prices: &[f64]) -> SymbolFeatures {
        let bars = prices
            .iter()
            .enumerate()
            .map(|(index, price)| Bar {
                open_time: index as i64 * HOUR_MS,
                close_time: (index as i64 + 1) * HOUR_MS,
                open: *price,
                high: price * 1.002,
                low: price * 0.998,
                close: *price,
                volume: 10.0,
            })
            .collect();
        SymbolFeatures {
            symbol: name.to_string(),
            candles_1h: bars,
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: Some(2.0),
            depth_usd: Some(500_000.0),
            quote_volume_24h: Some(100_000_000.0),
            listing_age_days: Some(365),
            cross_section_rank: Some(0.8),
            cross_section_zscore: Some(0.6),
        }
    }

    fn frame(symbols: Vec<SymbolFeatures>) -> FeatureFrame {
        let as_of = 200 * HOUR_MS;
        FeatureFrame {
            as_of,
            mode: "replay".into(),
            market: MarketContext {
                regime: "range".into(),
                btc_return_24h: Some(2.0),
                universe_size: symbols.len() as i64,
                median_spread_bps: Some(2.0),
            },
            symbols,
        }
    }

    #[test]
    fn uptrend_series_produces_long_signal() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let batch = evaluate_frame(&frame(vec![symbol("BTCUSDT", &prices)])).unwrap();
        assert_eq!(batch.model_version, MODEL_VERSION);
        assert!(!batch.signals.is_empty(), "趋势序列必须由内聚模型产出信号");
        let signal = &batch.signals[0];
        assert_eq!(signal.action, nanoquant_model_sdk::Action::Long);
        assert!(signal.score > 0.0);
        assert!(signal.stop_distance_pct > 0.0);
        assert!(signal.invalidation_price < prices.last().copied().unwrap());
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn insufficient_history_is_flat() {
        let prices: Vec<f64> = (0..10).map(|index| 100.0 + index as f64).collect();
        let batch = evaluate_frame(&frame(vec![symbol("BTCUSDT", &prices)])).unwrap();
        assert!(batch.signals.is_empty());
    }

    #[test]
    fn deterministic_output_for_same_frame() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let input = frame(vec![symbol("BTCUSDT", &prices)]);
        let first = evaluate_frame(&input).unwrap();
        let second = evaluate_frame(&input).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn soft_market_and_missing_features_do_not_panic() {
        let prices: Vec<f64> = (0..120)
            .map(|index| 100.0 + ((index as f64) * 0.7).sin() * 2.0)
            .collect();
        let mut symbol = symbol("ETHUSDT", &prices);
        symbol.book_imbalance = None;
        symbol.taker_buy_sell_delta = None;
        symbol.quote_volume_24h = None;
        let batch = evaluate_frame(&frame(vec![symbol])).unwrap();
        for signal in &batch.signals {
            assert!(signal.validate().is_ok());
        }
    }
}