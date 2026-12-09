//! NQ-全新全异 v1 信号模型。
//!
//! 输入 `FeatureFrame`（全市场点时特征），输出 `SignalBatch`。
//! 六个因子（趋势/均值回归/突破/资金费/截面/订单流）与 regime 闸门全部内聚在本模型内，
//! 不再存在独立factor模块或factor对象。
//!
//! 主周期不写死 1h：按输入 K 线时间戳自动识别 15m/30m/1h/4h 等周期，
//! 24h 窗口、regime 波动阈值与 horizon 随时间周期换算；1h 下行为与历史版本一致，版本号不变。
//! 指标周期本身仍按 bar 数计算（EMA12/48、ATR14 等为技术指标标准窗口）。

pub mod indicators;
pub mod meta;
pub mod model;
pub mod timeframe;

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
        let interval = timeframe::infer_interval_ms(&symbol.candles_1h);
        // horizon_bars 以 1h 为基准配置；换到 15m/4h 等周期时按时间等价换算，
        // 保证 max_hold_minutes 对应的持仓时长不变。
        let mut symbol_params = params.clone();
        symbol_params.horizon_bars =
            timeframe::scale_horizon_bars(params.horizon_bars, interval);
        let atr = indicators::atr_pct(&symbol.candles_1h, 14).unwrap_or(0.0);
        let close = symbol
            .candles_1h
            .last()
            .map(|bar| bar.close)
            .unwrap_or(0.0);
        if close <= 0.0 {
            continue;
        }
        let factors = model::evaluate_factors_with_params(symbol, &context, &symbol_params);
        if let Some(decision) =
            meta::combine_with(&symbol_params, &regime, &factors, atr, close)
        {
            signals.push(meta::signal_with(&symbol_params, &symbol.symbol, &decision));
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

    fn symbol_with_interval(name: &str, prices: &[f64], interval_ms: i64) -> SymbolFeatures {
        let bars = prices
            .iter()
            .enumerate()
            .map(|(index, price)| Bar {
                open_time: index as i64 * interval_ms,
                close_time: (index as i64 + 1) * interval_ms,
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

    fn symbol(name: &str, prices: &[f64]) -> SymbolFeatures {
        symbol_with_interval(name, prices, HOUR_MS)
    }

    fn frame_with_interval(symbols: Vec<SymbolFeatures>, interval_ms: i64) -> FeatureFrame {
        let as_of = symbols
            .first()
            .and_then(|symbol| symbol.candles_1h.last().map(|bar| bar.close_time))
            .unwrap_or(200 * interval_ms);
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

    fn frame(symbols: Vec<SymbolFeatures>) -> FeatureFrame {
        frame_with_interval(symbols, HOUR_MS)
    }

    #[test]
    fn uptrend_series_produces_long_signal() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let batch = evaluate_frame(&frame(vec![symbol("BTCUSDT", &prices)])).unwrap();
        assert_eq!(batch.model_version, MODEL_VERSION);
        assert!(!batch.signals.is_empty(), "趋势序列必须由内聚模型产出信号");
        let signal = &batch.signals[0];
        assert_eq!(signal.action, nanoquant_model_sdk::Action::Long);
        assert_eq!(signal.horizon_bars, 8);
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

    #[test]
    fn eight_factors_are_optional_and_default_off() {
        let mut prices: Vec<f64> = (0..120)
            .map(|index| 100.0 * 1.003f64.powi(index))
            .collect();
        let peak = prices[95];
        for index in 96..120 {
            prices[index] = peak * 0.995f64.powi((index - 95) as i32);
        }
        let mut sym = symbol("BTCUSDT", &prices);
        // 放大最后 14 根波动，让 volume_vol 产生信号。
        for bar in sym.candles_1h.iter_mut().rev().take(14) {
            bar.high = bar.close * 1.05;
            bar.low = bar.close * 0.95;
        }
        let frame = frame(vec![sym]);
        let context = model::Context::build(&frame.symbols, frame.market.btc_return_24h);
        let defaults = meta::MetaParams::default();
        assert_eq!(defaults.weights[2][6], 0.0);
        assert_eq!(defaults.weights[2][7], 0.0);
        let factors =
            model::evaluate_factors_with_params(&frame.symbols[0], &context, &defaults);
        assert!(factors.iter().any(|factor| factor.name == "reversal"));
        assert!(factors.iter().any(|factor| factor.name == "volume_vol"));

        let mut map = std::collections::BTreeMap::new();
        for spec in meta::TRAINABLE_PARAMS {
            if spec.key.starts_with("weight.default.") {
                map.insert(spec.key.to_string(), 0.0);
            }
        }
        map.insert("weight.default.reversal".into(), 1.0);
        map.insert("weight.default.volume_vol".into(), 1.0);
        let params = meta::MetaParams::from_map(&map);
        assert!(params.weights[2][6] > 0.0);
        assert!(params.weights[2][7] > 0.0);
        let factors =
            model::evaluate_factors_with_params(&frame.symbols[0], &context, &params);
        let decision =
            meta::combine_with(&params, "default", &factors, 1.0, *prices.last().unwrap())
                .expect("启用新因子后应能组合出信号");
        assert!(decision
            .factors
            .iter()
            .any(|(name, _)| name == "reversal"));
        assert!(decision
            .factors
            .iter()
            .any(|(name, _)| name == "volume_vol"));
    }

    #[test]
    fn horizon_adapts_to_non_hourly_timeframes() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();

        let fifteen = evaluate_frame(&frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, 900_000)],
            900_000,
        ))
        .unwrap();
        assert!(!fifteen.signals.is_empty(), "15m 上升趋势应产出信号");
        assert!(fifteen
            .signals
            .iter()
            .all(|signal| signal.horizon_bars == 32));

        let four_hour = evaluate_frame(&frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, 14_400_000)],
            14_400_000,
        ))
        .unwrap();
        assert!(!four_hour.signals.is_empty(), "4h 上升趋势应产出信号");
        assert!(four_hour
            .signals
            .iter()
            .all(|signal| signal.horizon_bars == 2));
    }
}