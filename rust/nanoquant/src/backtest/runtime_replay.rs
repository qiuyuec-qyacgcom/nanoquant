//! 线上 runtime 开仓链路的离线回放。
//!
//! 复用 `entry_strategies::evaluate` 的 16 策略竞争、策略族去重、跨策略分数校准，
//! 以及 directions/scan 门禁，尽量贴近 runtime 的入场判断。
//!
//! 本地历史数据缺失的环节按“通过”处理，并在回测结果中明确标注：
//! - AI 复核：没有历史 AI 决策与供应商调用记录；
//! - 新闻否决：新闻快照只覆盖 2026-12，回测窗口没有新闻；
//! - 败率特征门禁：线上 active 规则未随训练库备份；
//! - 盘口大单墙、真实清算流、恐惧贪婪、宏观上下文：没有历史逐笔/日频数据。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use nanoquant_model_sdk::{Action, Signal};
use serde_json::Value;

use crate::backtest::data::{Bar, Dataset, FlowPoint};
use crate::backtest::{EntryMode, RunConfig};
use crate::entry_strategies::{
    best, dedup_by_family, evaluate, EnsembleConfig, FactorSignal, FlowInput, MarketContextInput,
    MarketRegime, ModelSignalInput, StrategyInput,
};
use crate::providers::{candle_metrics, CandleSnapshot};
use crate::score_calibration::{CalibrationCfg, ScoreCalibrator};

/// 预热窗口：只保留回测起点前 30 天，够 240 根 1h 与 100 根 4h 指标使用。
const WARMUP_MS: i64 = 30 * 24 * 3600 * 1000;

/// 综合因子消费的 8 个模型因子名；与 `entry_strategies` 的权重表一致。
const MODEL_FACTORS: [&str; 8] = [
    "trend",
    "mean_reversion",
    "cross_section",
    "breakout",
    "carry_funding",
    "flow",
    "reversal",
    "volume_vol",
];

struct Prepared {
    candles: BTreeMap<String, Vec<CandleSnapshot>>,
    candles_4h: BTreeMap<String, Vec<CandleSnapshot>>,
}

struct ReplayState {
    prepared: Arc<Prepared>,
    calibrator: ScoreCalibrator,
}

fn states() -> &'static Mutex<HashMap<String, Arc<Mutex<ReplayState>>>> {
    static STATES: OnceLock<Mutex<HashMap<String, Arc<Mutex<ReplayState>>>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_key(dataset: &Dataset, config: &RunConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        dataset.hash(),
        config.start_ts,
        config.end_ts,
        config.timeframe,
        config.model_version,
        config.entry_mode as u8,
        config.symbols.join(",")
    )
}

/// 每次回测开始前重置状态，避免复用上一次运行的校准样本。
pub(crate) fn begin_run(dataset: &Dataset, config: &RunConfig) {
    if config.entry_mode != EntryMode::Ensemble {
        return;
    }
    if let Ok(mut map) = states().lock() {
        map.remove(&state_key(dataset, config));
    }
}

fn state_for(dataset: &Dataset, config: &RunConfig) -> Arc<Mutex<ReplayState>> {
    let key = state_key(dataset, config);
    let mut map = states().lock().unwrap_or_else(|poison| poison.into_inner());
    map.entry(key)
        .or_insert_with(|| {
            Arc::new(Mutex::new(ReplayState {
                prepared: Arc::new(build_prepared(dataset, config)),
                calibrator: ScoreCalibrator::default(),
            }))
        })
        .clone()
}

fn snapshot(bar: &Bar) -> CandleSnapshot {
    CandleSnapshot {
        close_time: bar.close_time,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        volume: bar.volume,
    }
}

fn build_prepared(dataset: &Dataset, config: &RunConfig) -> Prepared {
    let warmup_start = config.start_ts.saturating_sub(WARMUP_MS);
    let mut candles = BTreeMap::new();
    let mut candles_4h = BTreeMap::new();
    for symbol in &config.symbols {
        let Some(bars) = dataset.bars.get(symbol) else {
            continue;
        };
        let start = bars.partition_point(|bar| bar.close_time < warmup_start);
        let one_h: Vec<CandleSnapshot> = bars[start..].iter().map(snapshot).collect();
        if one_h.is_empty() {
            continue;
        }
        let four_h = resample_4h(&one_h);
        candles_4h.insert(symbol.clone(), four_h);
        candles.insert(symbol.clone(), one_h);
    }
    Prepared {
        candles,
        candles_4h,
    }
}

fn resample_4h(bars: &[CandleSnapshot]) -> Vec<CandleSnapshot> {
    const BUCKET_MS: i64 = 4 * 3600 * 1000;
    let mut out: Vec<CandleSnapshot> = Vec::new();
    let mut current_key = i64::MIN;
    for bar in bars {
        let key = bar.close_time.div_euclid(BUCKET_MS);
        if key != current_key {
            current_key = key;
            out.push(bar.clone());
        } else if let Some(last) = out.last_mut() {
            last.high = last.high.max(bar.high);
            last.low = last.low.min(bar.low);
            last.close = bar.close;
            last.volume += bar.volume;
            last.close_time = bar.close_time;
        }
    }
    out
}

fn slice_until(candles: &[CandleSnapshot], as_of: i64) -> &[CandleSnapshot] {
    let end = candles.partition_point(|candle| candle.close_time <= as_of);
    &candles[..end]
}

fn quote_volume_24h(candles: &[CandleSnapshot]) -> f64 {
    if candles.len() < 24 {
        return 0.0;
    }
    candles[candles.len() - 24..]
        .iter()
        .map(|candle| candle.close * candle.volume)
        .sum()
}

fn return_over(candles: &[CandleSnapshot], lookback: usize) -> Option<f64> {
    if candles.len() <= lookback {
        return None;
    }
    let current = candles.last()?.close;
    let base = candles[candles.len() - 1 - lookback].close;
    (base > 0.0).then_some((current / base - 1.0) * 100.0)
}

fn range_and_trend(candles: &[CandleSnapshot], lookback: usize) -> (f64, f64, f64, f64) {
    let price = candles.last().map(|candle| candle.close).unwrap_or(0.0);
    let prior = &candles[candles.len().saturating_sub(lookback)..];
    if prior.is_empty() {
        return (0.0, 0.0, 0.5, 0.0);
    }
    let low = prior
        .iter()
        .map(|candle| candle.low)
        .filter(|value| value.is_finite())
        .fold(f64::MAX, f64::min);
    let high = prior
        .iter()
        .map(|candle| candle.high)
        .filter(|value| value.is_finite())
        .fold(f64::MIN, f64::max);
    let base = prior[0].close;
    let trend = if base > 0.0 {
        (price / base - 1.0) * 100.0
    } else {
        0.0
    };
    let range_pos = if high > low && low.is_finite() {
        ((price - low) / (high - low)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    (low, high, range_pos, trend)
}

fn funding_state(points: &[crate::backtest::data::FundingPoint], as_of: i64) -> (Option<f64>, Option<f64>) {
    let end = points.partition_point(|point| point.ts <= as_of);
    if end == 0 {
        return (None, None);
    }
    let rate = points[end - 1].rate;
    let start = end.saturating_sub(30);
    let window = &points[start..end];
    let percentile = (window.len() >= 30).then(|| {
        let below = window.iter().filter(|point| point.rate <= rate).count();
        below as f64 / window.len() as f64
    });
    (Some(rate), percentile)
}

fn oi_state(
    points: &[crate::backtest::data::OiPoint],
    as_of: i64,
) -> (f64, Option<f64>) {
    let end = points.partition_point(|point| point.ts <= as_of);
    if end == 0 {
        return (0.0, None);
    }
    let last = points[end - 1].value;
    let change = if end >= 2 && points[end - 2].value > 0.0 {
        (last - points[end - 2].value) / points[end - 2].value * 100.0
    } else {
        0.0
    };
    let target = as_of - 4 * 3600 * 1000;
    let base_end = points[..end].partition_point(|point| point.ts <= target);
    let four_hour = base_end.checked_sub(1).and_then(|index| {
        let base = points[index].value;
        (base > 0.0).then_some((last - base) / base * 100.0)
    });
    (change, four_hour)
}

fn flow_input(dataset: &Dataset, symbol: &str, as_of: i64, price: f64) -> (FlowInput, Option<f64>) {
    let Some(points) = dataset.flow.get(symbol) else {
        return (FlowInput::default(), None);
    };
    let end = points.partition_point(|point: &FlowPoint| point.ts <= as_of);
    if end == 0 {
        return (FlowInput::default(), None);
    }
    let start = end.saturating_sub(24);
    let recent = &points[start..end];
    let last = &recent[recent.len() - 1];
    let total = last.buy_volume + last.sell_volume;
    let taker_delta = (total > 0.0).then_some((last.buy_volume - last.sell_volume) / total);
    let cvd_usd = recent
        .iter()
        .map(|point| (point.buy_volume - point.sell_volume) * price)
        .sum::<f64>();
    let ratio = (last.sell_volume > 0.0).then_some(last.buy_volume / last.sell_volume);
    (
        FlowInput {
            imbalance: None,
            taker_delta,
            cvd_usd: Some(cvd_usd),
            vpin: None,
            footprint: Vec::new(),
        },
        ratio,
    )
}

fn factor_signals(signal: &Signal) -> Vec<FactorSignal> {
    MODEL_FACTORS
        .iter()
        .filter_map(|name| {
            signal
                .factor_scores
                .iter()
                .find(|(factor, _)| factor == name)
                .map(|(_, score)| FactorSignal {
                    name,
                    score: *score,
                })
        })
        .collect()
}

fn model_input(signal: &Signal) -> Option<ModelSignalInput> {
    signal.action.is_directional().then_some(ModelSignalInput {
        side: signal.action.as_str(),
        score: signal.score,
    })
}

fn correlation_with_btc(
    dataset: &Dataset,
    symbol: &str,
    as_of: i64,
    btc_returns: Option<&[f64]>,
) -> Option<f64> {
    let btc = btc_returns?;
    let candles = dataset.bars.get(symbol)?;
    let end = candles.partition_point(|bar| bar.close_time <= as_of);
    if end < 2 {
        return None;
    }
    let start = end.saturating_sub(49);
    let closes: Vec<f64> = candles[start..end].iter().map(|bar| bar.close).collect();
    let mut returns = Vec::new();
    for pair in closes.windows(2) {
        if pair[0] > 0.0 && pair[1] > 0.0 {
            returns.push((pair[1] / pair[0]).ln());
        }
    }
    crate::market_context::pearson(&returns, btc)
}

/// 生成 `as_of` 的 ensemble 信号；只返回通过门禁的胜出策略。
pub(crate) fn signals_at(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    let state = state_for(dataset, config);
    let mut state = state
        .lock()
        .map_err(|_| "runtime replay 状态锁不可用".to_string())?;
    let prepared = state.prepared.clone();

    let model_signals = crate::backtest::strategy::model_signals_at(dataset, config, as_of)?;
    let strategy_cfg = crate::settings_api::defaults_of("strategy");
    let ensemble = EnsembleConfig::from_strategy(&strategy_cfg);
    if !ensemble.enabled {
        return Ok(BTreeMap::new());
    }
    let calibration_cfg = CalibrationCfg::from_strategy(&strategy_cfg);
    let direction_guard = strategy_cfg["direction_guard_enabled"]
        .as_bool()
        .unwrap_or(true);
    let reversion_bypass = strategy_cfg["reversion_guard_bypass"]
        .as_bool()
        .unwrap_or(true);
    let regime_guard = strategy_cfg["regime_direction_guard_enabled"]
        .as_bool()
        .unwrap_or(true);
    let scan_gates = crate::scan::ScanGates {
        atr_pct_min: crate::scan::ATR_PCT_MIN,
        atr_pct_max: crate::scan::ATR_PCT_MAX,
        volume_ratio_min: crate::scan::VOLUME_RATIO_MIN,
        min_24h_quote_volume: crate::scan::MIN_24H_QUOTE_VOLUME,
        spread_bps_max: crate::scan::SPREAD_BPS_MAX,
        funding_veto_bps: crate::scan::FUNDING_VETO_BPS,
    };
    let guard_cfg = crate::scan::EntryGuardCfg {
        tradfi_entry_enabled: strategy_cfg["tradfi_entry_enabled"]
            .as_bool()
            .unwrap_or(false),
        extreme_move_pct: strategy_cfg["entry_extreme_move_pct"]
            .as_f64()
            .unwrap_or(15.0)
            .max(0.0),
        chase_guard_enabled: strategy_cfg["entry_chase_guard_enabled"]
            .as_bool()
            .unwrap_or(true),
        chase_range_pos: strategy_cfg["entry_chase_range_pos"]
            .as_f64()
            .unwrap_or(0.75)
            .clamp(0.5, 1.0),
        chase_trend_pct: strategy_cfg["entry_chase_trend_pct"]
            .as_f64()
            .unwrap_or(5.0)
            .max(0.0),
        oi_surge_guard_enabled: strategy_cfg["oi_surge_guard_enabled"]
            .as_bool()
            .unwrap_or(true),
        oi_surge_4h_pct: strategy_cfg["oi_surge_4h_pct"]
            .as_f64()
            .unwrap_or(20.0)
            .max(0.0),
        top_ratio_guard_enabled: strategy_cfg["top_ratio_guard_enabled"]
            .as_bool()
            .unwrap_or(true),
        top_ratio_short_low_pct: strategy_cfg["top_ratio_short_low_pct"]
            .as_f64()
            .unwrap_or(0.1),
        top_ratio_short_high_pct: strategy_cfg["top_ratio_short_high_pct"]
            .as_f64()
            .unwrap_or(0.85),
        top_ratio_long_high_pct: strategy_cfg["top_ratio_long_high_pct"]
            .as_f64()
            .unwrap_or(0.9),
    };

    // 截面上下文：24h 收益、排名、广度与 ATR 排名。
    let mut returns_24h: BTreeMap<String, f64> = BTreeMap::new();
    let mut atr_values: BTreeMap<String, f64> = BTreeMap::new();
    for symbol in &config.symbols {
        let Some(candles) = prepared.candles.get(symbol) else {
            continue;
        };
        let slice = slice_until(candles, as_of);
        if let Some(value) = return_over(slice, 24) {
            returns_24h.insert(symbol.clone(), value);
        }
        if let Some(metric) = candle_metrics(slice, 14) {
            atr_values.insert(symbol.clone(), metric.atr_pct);
        }
    }
    let cross_ranks = crate::signal_model::features::cross_section_rank(&returns_24h);
    let cross_zscores = crate::signal_model::features::cross_section_zscore(&returns_24h);
    let btc_return_24h = returns_24h.get("BTCUSDT").copied();
    let breadth_pct = if returns_24h.is_empty() {
        None
    } else {
        let btc = btc_return_24h.unwrap_or(0.0);
        let winners = returns_24h.values().filter(|value| **value > btc).count();
        Some(winners as f64 / returns_24h.len() as f64)
    };
    let market_regime = match (btc_return_24h, breadth_pct) {
        (Some(btc), Some(breadth)) if btc > 2.0 && breadth > 0.6 => MarketRegime::RiskOn,
        (Some(btc), Some(breadth)) if btc < -2.0 && breadth < 0.4 => MarketRegime::RiskOff,
        _ => MarketRegime::Neutral,
    };
    let mut atr_sorted: Vec<(String, f64)> = atr_values.into_iter().collect();
    atr_sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
    let atr_count = atr_sorted.len();
    let atr_ranks: BTreeMap<String, f64> = atr_sorted
        .into_iter()
        .enumerate()
        .map(|(index, (symbol, _))| {
            let rank = if atr_count > 1 {
                index as f64 / (atr_count - 1) as f64
            } else {
                1.0
            };
            (symbol, rank)
        })
        .collect();
    let btc_returns = prepared.candles.get("BTCUSDT").and_then(|candles| {
        let slice = slice_until(candles, as_of);
        (slice.len() >= 49).then(|| {
            let closes: Vec<f64> = slice[slice.len() - 49..]
                .iter()
                .map(|candle| candle.close)
                .collect();
            closes
                .windows(2)
                .filter(|pair| pair[0] > 0.0 && pair[1] > 0.0)
                .map(|pair| (pair[1] / pair[0]).ln())
                .collect::<Vec<f64>>()
        })
    });

    let universe_size = returns_24h.len();
    let mut out = BTreeMap::new();
    for symbol in &config.symbols {
        let Some(candles) = prepared.candles.get(symbol) else {
            continue;
        };
        let slice = slice_until(candles, as_of);
        if slice.len() < 60 {
            continue;
        }
        let Some(metric) = candle_metrics(slice, 14) else {
            continue;
        };
        let price = slice.last().map(|candle| candle.close).unwrap_or(0.0);
        if !price.is_finite() || price <= 0.0 {
            continue;
        }
        let candles_4h = prepared
            .candles_4h
            .get(symbol)
            .map(|candles| slice_until(candles, as_of))
            .unwrap_or(&[]);
        let (_, _, range_pos_24h, prior_24h_trend_pct) = range_and_trend(slice, 24);
        let (funding_rate, funding_percentile) = dataset
            .funding
            .get(symbol)
            .map(|points| funding_state(points, as_of))
            .unwrap_or((None, None));
        let (oi_change_pct, oi_change_4h_pct) = dataset
            .open_interest
            .get(symbol)
            .map(|points| oi_state(points, as_of))
            .unwrap_or((0.0, None));
        let (flow, taker_ratio) = flow_input(dataset, symbol, as_of, price);
        let model = model_signals.get(symbol);
        let model_view = model.and_then(model_input);
        let platform_factors = model.map(factor_signals).unwrap_or_default();
        let btc_correlation = correlation_with_btc(dataset, symbol, as_of, btc_returns.as_deref());
        let context = MarketContextInput {
            taker_buy_sell_ratio: taker_ratio,
            btc_correlation,
            ..MarketContextInput::default()
        };
        let quote_volume = quote_volume_24h(slice);
        let input = StrategyInput {
            candles: slice,
            candles_4h,
            atr_pct: metric.atr_pct,
            vol_ratio: metric.vol_ratio,
            // 历史数据没有逐笔盘口，点差按 0 处理，避免误杀。
            spread_bps: 0.0,
            quote_volume,
            oi_change_pct,
            oi_change_4h_pct,
            range_pos_24h,
            prior_24h_trend_pct,
            return_24h_pct: returns_24h.get(symbol).copied(),
            atr_pct_24h: Some(metric.atr_pct * 24.0),
            btc_return_24h,
            cross_section_rank: cross_ranks.get(symbol).copied(),
            cross_section_zscore: cross_zscores.get(symbol).copied(),
            universe_size,
            vol_rank: atr_ranks.get(symbol).copied(),
            funding_rate,
            funding_percentile,
            interval_hours: 1.0,
            now_sec: as_of / 1000,
            atr_percentile: crate::entry_strategies::atr_percentile(slice, 14, 100),
            bb_width_percentile: crate::entry_strategies::bb_width_percentile(slice, 20, 100),
            breadth_pct,
            market_regime,
            flow,
            news: None,
            model_signal: model_view,
            context,
            factor_signals: &platform_factors,
        };
        let mut signals = evaluate(&input, &ensemble);
        state.calibrator.calibrate(&mut signals, &calibration_cfg);
        let candidates = dedup_by_family(&signals);
        let Some(mut winner) = best(&candidates).cloned() else {
            continue;
        };
        if let Some(raw) = winner
            .features
            .pointer("/score_calibration/raw")
            .and_then(Value::as_f64)
        {
            winner.score = raw;
        }
        if direction_guard
            && crate::runtime::direction_guard_reject(
                &winner.side,
                winner.strategy.name(),
                market_regime,
                reversion_bypass,
                regime_guard,
            )
            .is_some()
        {
            continue;
        }
        let preview_side = model.map(|signal| signal.action.as_str());
        let candidate = crate::scan::Candidate {
            symbol: symbol.clone(),
            data_ok: true,
            atr_pct: metric.atr_pct,
            vol_ratio: metric.vol_ratio,
            quote_volume,
            spread_bps: 0.0,
            funding_rate: funding_rate.unwrap_or(0.0),
            strength: winner.score,
            preview_side,
        };
        if !crate::scan::risk_gate(&candidate, &scan_gates).is_empty() {
            continue;
        }
        let entry_context = crate::scan::EntryContext {
            side: &winner.side,
            prior_24h_trend_pct,
            range_pos_24h,
            // 历史备份没有交易池备注，按非 TradFi 处理。
            is_tradfi: false,
            oi_change_4h_pct,
            top_position_ratio_pct: None,
        };
        if crate::scan::entry_context_veto(&entry_context, &guard_cfg).is_some() {
            continue;
        }
        let action = if winner.side == "long" {
            Action::Long
        } else {
            Action::Short
        };
        out.insert(
            symbol.clone(),
            Signal {
                symbol: symbol.clone(),
                action,
                score: winner.score.clamp(0.0, 1.0),
                expected_edge_bps: (winner.score * metric.atr_pct * 60.0).max(1.0),
                horizon_bars: 4,
                stop_distance_pct: (2.0 * metric.atr_pct).clamp(0.5, 6.0),
                invalidation_price: 0.0,
                max_hold_minutes: 240,
                factor_scores: vec![(
                    winner.strategy.name().to_string(),
                    winner.score,
                )],
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(ts: i64, open: f64, high: f64, low: f64, close: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time: ts,
            open,
            high,
            low,
            close,
            volume: 1.0,
        }
    }

    #[test]
    fn resample_4h_aggregates_ohlcv() {
        let bars: Vec<CandleSnapshot> = (0..8)
            .map(|index| {
                let base = 100.0 + index as f64;
                candle(
                    index * 3_600_000 + 3_599_999,
                    base,
                    base + 1.0,
                    base - 1.0,
                    base + 0.5,
                )
            })
            .collect();
        let out = resample_4h(&bars);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].open, 100.0);
        assert_eq!(out[0].high, 104.0);
        assert_eq!(out[0].low, 99.0);
        assert_eq!(out[0].close, 103.5);
        assert!((out[0].volume - 4.0).abs() < 1e-9);
        assert_eq!(out[1].close_time, bars[7].close_time);
    }

    #[test]
    fn slice_until_never_includes_future_bars() {
        let bars = vec![
            candle(1_000, 1.0, 1.0, 1.0, 1.0),
            candle(2_000, 1.0, 1.0, 1.0, 1.0),
            candle(3_000, 1.0, 1.0, 1.0, 1.0),
        ];
        assert_eq!(slice_until(&bars, 2_000).len(), 2);
        assert_eq!(slice_until(&bars, 1_500).len(), 1);
        assert!(slice_until(&bars, 0).is_empty());
    }
}
