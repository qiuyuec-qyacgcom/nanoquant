//! NQ-QXQY 策略适配：把 Dataset 的 as_of 切片组装成 FeatureFrame，
//! 并只保留方向信号。模型契约失败时整轮回测失败，不回退旧策略。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use nanoquant_model_sdk::{
    Action, Bar as SdkBar, FeatureFrame, MarketContext, Signal, SymbolFeatures,
};

use crate::backtest::data::{Bar, Dataset};
use crate::backtest::RunConfig;

const MAIN_LOOKBACK: usize = 240;
const FOUR_HOUR_LOOKBACK: usize = 180;
const DAY_LOOKBACK: usize = 120;

fn sdk_bar(bar: &Bar) -> SdkBar {
    SdkBar {
        open_time: bar.open_time,
        close_time: bar.close_time,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        volume: bar.volume,
    }
}

fn quote_volume_24h(bars: &[Bar]) -> Option<f64> {
    if bars.len() < 24 {
        return None;
    }
    let sum: f64 = bars[bars.len() - 24..]
        .iter()
        .map(|bar| bar.close * bar.volume)
        .sum();
    (sum.is_finite() && sum >= 0.0).then_some(sum)
}

fn return_since(bars: &[Bar], lookback: usize) -> Option<f64> {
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

/// 进程内信号缓存：同一数据哈希 + as_of + 模型 + 点差 + 标的只评估一次。
fn signal_cache() -> &'static Mutex<BTreeMap<String, BTreeMap<String, Signal>>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, BTreeMap<String, Signal>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// 只支持内置 1.0.0 模型；未知版本直接失败，避免回测结果贴错版本号。
fn evaluate_model(
    version: &str,
    frame: &FeatureFrame,
    params: &BTreeMap<String, f64>,
) -> Result<nanoquant_model_sdk::SignalBatch, String> {
    if version != "nq-qxqy-1.0.0" {
        return Err(format!("回测不支持模型版本 {version}"));
    }
    let params = nq_qxqy::meta::MetaParams::from_map(params);
    nq_qxqy::evaluate_frame_with_params(frame, &params).map_err(|error| error.to_string())
}

/// 生成 `as_of` 的所有方向信号。
pub fn signals_at(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    match config.entry_mode {
        crate::backtest::EntryMode::Model => model_signals_at(dataset, config, as_of),
        crate::backtest::EntryMode::Ensemble => {
            crate::backtest::runtime_replay::signals_at(dataset, config, as_of)
        }
    }
}

/// 单模型方向信号；供 model 模式与 ensemble 模式的 nq_qxqy 候选共用。
pub(crate) fn model_signals_at(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    let params_key = serde_json::to_string(&config.model_params).unwrap_or_default();
    let cache_key = format!(
        "{}|{}|{}|{}|{:.6}|{}",
        dataset.hash(),
        as_of,
        config.model_version,
        params_key,
        config.costs.spread_bps,
        config.symbols.join(",")
    );
    if let Ok(cache) = signal_cache().lock() {
        if let Some(cached) = cache.get(&cache_key) {
            return Ok(cached.clone());
        }
    }
    let symbols_at = dataset.symbols_at(as_of, config);
    if symbols_at.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut returns_24h = BTreeMap::new();
    for symbol in &symbols_at {
        if let Some(window) = dataset.window(symbol, as_of, 60) {
            if let Some(value) = return_since(window, 24) {
                returns_24h.insert(symbol.clone(), value);
            }
        }
    }
    let ranks = crate::signal_model::features::cross_section_rank(&returns_24h);
    let zscores = crate::signal_model::features::cross_section_zscore(&returns_24h);
    let btc_return = dataset
        .window("BTCUSDT", as_of, 60)
        .and_then(|window| return_since(window, 24));

    let mut symbols = Vec::new();
    for symbol in &symbols_at {
        let Some(window) = dataset.window(symbol, as_of, MAIN_LOOKBACK) else {
            continue;
        };
        if window.len() < 2 {
            continue;
        }
        let bars_4h = dataset.window_4h(symbol, as_of, FOUR_HOUR_LOOKBACK);
        let bars_1d = dataset.window_1d(symbol, as_of, DAY_LOOKBACK);
        let oi = dataset
            .open_interest
            .get(symbol)
            .and_then(|points| points.iter().rev().find(|point| point.ts <= as_of));
        symbols.push(SymbolFeatures {
            symbol: symbol.clone(),
            candles_1h: window.iter().map(sdk_bar).collect(),
            candles_4h: bars_4h.iter().map(sdk_bar).collect(),
            candles_1d: bars_1d.iter().map(sdk_bar).collect(),
            funding_rate: dataset.funding_rate_at(symbol, as_of),
            funding_percentile: None,
            open_interest: oi
                .map(|point| point.value)
                .filter(|value| value.is_finite() && *value > 0.0),
            oi_change_pct: oi
                .map(|point| point.change_pct)
                .filter(|value| value.is_finite()),
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: Some(config.costs.spread_bps),
            depth_usd: None,
            quote_volume_24h: quote_volume_24h(window),
            listing_age_days: None,
            cross_section_rank: ranks.get(symbol).copied(),
            cross_section_zscore: zscores.get(symbol).copied(),
        });
    }
    if symbols.is_empty() {
        return Ok(BTreeMap::new());
    }
    let frame = FeatureFrame {
        as_of,
        mode: "replay".into(),
        symbols,
        market: MarketContext {
            regime: "unknown".into(),

            btc_return_24h: btc_return,
            universe_size: symbols_at.len() as i64,
            median_spread_bps: Some(config.costs.spread_bps),
        },
    };
    frame
        .validate()
        .map_err(|error| format!("回测特征帧非法: {error}"))?;
    let batch = evaluate_model(&config.model_version, &frame, &config.model_params)
        .map_err(|error| format!("NQ-QXQY 回测失败: {error}"))?;
    batch
        .validate(frame.as_of, &config.model_version)
        .map_err(|error| format!("NQ-QXQY 输出契约失败: {error}"))?;

    let mut signals = BTreeMap::new();
    for signal in batch.signals {
        if matches!(signal.action, Action::Long | Action::Short) {
            signals.insert(signal.symbol.clone(), signal);
        }
    }
    if let Ok(mut cache) = signal_cache().lock() {
        if cache.len() > 256 {
            cache.clear();
        }
        cache.insert(cache_key, signals.clone());
    }
    Ok(signals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::data::Dataset;

    fn bars(count: usize, start: f64) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = start * 1.003f64.powi(index as i32);
                Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: close,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    #[test]
    fn signals_only_use_bars_until_as_of() {
        let mut map = BTreeMap::new();
        map.insert("BTCUSDT".to_string(), bars(120, 100.0));
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 200 * 3_600_000, "test"),
            map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            ..RunConfig::default()
        };
        let as_of = 100 * 3_600_000;
        let signals = signals_at(&dataset, &config, as_of).unwrap();
        assert!(signals.len() <= 1);
        if let Some(signal) = signals.get("BTCUSDT") {
            assert!(signal.validate().is_ok());
        }
    }

    #[test]
    fn insufficient_bars_return_no_signal() {
        let mut map = BTreeMap::new();
        map.insert("BTCUSDT".to_string(), bars(10, 100.0));
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 20 * 3_600_000, "test"),
            map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            ..RunConfig::default()
        };
        assert!(signals_at(&dataset, &config, 10 * 3_600_000)
            .unwrap()
            .is_empty());
    }
}
