//! 线上 runtime 开仓链路的离线回放。
//!
//! 复用 `entry_strategies::evaluate` 的 12 策略 + 综合因子竞争、策略族去重、跨策略分数校准，
//! 以及 directions/scan 门禁，尽量贴近 runtime 的入场判断。
//!
//! 本地历史数据缺失的环节按“通过”处理，并在回测结果中明确标注：
//! - AI 复核：没有历史 AI 决策与供应商调用记录；
//! - 新闻否决：新闻快照只覆盖 2026-12，回测窗口没有新闻；
//! - 败率特征门禁：线上 active 规则未随训练库备份；
//! - 盘口大单墙、真实清算流、恐惧贪婪、宏观上下文：没有历史逐笔/日频数据。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use nanoquant_model_sdk::{Action, Signal};
use serde_json::Value;

use crate::backtest::data::{Bar, Dataset};
use crate::backtest::{EntryMode, RunConfig};
use crate::entry_strategies::{
    dedup_by_family_owned, evaluate, EnsembleConfig, FactorSignal, FlowInput, MarketContextInput,
    ModelSignalInput, StrategyInput, StrategySignal,
};
use crate::providers::{candle_metrics, CandleSnapshot};
use crate::score_calibration::{CalibrationCfg, ScoreCalibrator};

/// 预热窗口：只保留回测起点前 30 天，够 240 根 1h 与 100 根 4h 指标使用。
pub(crate) const WARMUP_MS: i64 = 30 * 24 * 3600 * 1000;

/// 策略可见的 1h K 线根数：与线上快照 `providers::SNAPSHOT_KLINE_LIMIT` 一致。
const LIVE_1H_WINDOW: usize = crate::providers::SNAPSHOT_KLINE_LIMIT;

/// 策略可见的 4h K 线根数：与线上 `fetch_candles(..., "4h", 200)` 一致。
const LIVE_4H_WINDOW: usize = 200;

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
    /// 外部预计算的 p_flat：`(symbol, ts)` → 概率；空表示未提供。
    flat_probs: HashMap<(String, i64), f64>,
    /// 外部预计算的 p_meta：`(symbol, ts)` → 概率；空表示未提供。
    meta_probs: HashMap<(String, i64), f64>,
}

fn states() -> &'static Mutex<HashMap<String, Arc<Mutex<ReplayState>>>> {
    static STATES: OnceLock<Mutex<HashMap<String, Arc<Mutex<ReplayState>>>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_key(dataset: &Dataset, config: &RunConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        dataset.hash(),
        config.start_ts,
        config.end_ts,
        config.timeframe,
        config.model_version,
        config.entry_mode as u8,
        config.symbols.join(","),
        config.flat_prob_path.as_deref().unwrap_or("-"),
        config.meta_prob_path.as_deref().unwrap_or("-")
    )
}

/// 读取外部概率 JSONL（`symbol`/`ts`/`field`）；格式非法或文件缺失时返回空表。
fn load_prob_map(path: Option<&str>, field: &str) -> HashMap<(String, i64), f64> {
    let Some(path) = path else {
        return HashMap::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (Some(symbol), Some(ts), Some(prob)) = (
            value.get("symbol").and_then(Value::as_str),
            value.get("ts").and_then(Value::as_i64),
            value.get(field).and_then(Value::as_f64),
        ) else {
            continue;
        };
        map.insert((symbol.to_string(), ts), prob);
    }
    map
}

/// 读取 GPU 预计算的 p_flat JSONL；格式非法或文件缺失时返回空表（不做门控）。
pub(crate) fn load_flat_probs(path: Option<&str>) -> HashMap<(String, i64), f64> {
    load_prob_map(path, "p_flat")
}

/// 读取预计算的 p_meta JSONL；格式非法或文件缺失时返回空表（不做门控）。
pub(crate) fn load_meta_probs(path: Option<&str>) -> HashMap<(String, i64), f64> {
    load_prob_map(path, "p_meta")
}

/// 每次回测开始前重置状态，避免复用上一次运行的校准样本。
pub(crate) fn begin_run(dataset: &Dataset, config: &RunConfig) {
    if config.entry_mode != EntryMode::Ensemble {
        return;
    }
    if let Some(path) = config.signal_snapshot_path.as_deref() {
        let _ = std::fs::remove_file(path);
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
                flat_probs: load_flat_probs(config.flat_prob_path.as_deref()),
                meta_probs: load_meta_probs(config.meta_prob_path.as_deref()),
            }))
        })
        .clone()
}

/// 模型否决判定：胜出策略方向与模型相反，且模型方向概率达到阈值。
///
/// `threshold <= 0` 表示关闭；模型没有方向（无信号/观望）时不否决。
fn vetoed_by_model(
    winner_side: &str,
    model_side: Option<&str>,
    model_score: f64,
    threshold: f64,
) -> bool {
    if threshold <= 0.0 || !model_score.is_finite() {
        return false;
    }
    match model_side {
        Some(side) => side != winner_side && model_score >= threshold,
        None => false,
    }
}

/// 只读模型的 flat 概率 `seq.p_flat`；不使用 up/down 方向概率。
fn flat_probability(model: &Signal) -> Option<f64> {
    model
        .factor_scores
        .iter()
        .find(|(name, _)| name == "seq.p_flat")
        .map(|(_, value)| *value)
}

/// Flat 门控：p_flat ≥ threshold 时跳过入场；0 = 关闭。
fn vetoed_by_flat(model: Option<&Signal>, threshold: f64) -> bool {
    if threshold <= 0.0 {
        return false;
    }
    model
        .and_then(flat_probability)
        .map(|value| value.is_finite() && value >= threshold)
        .unwrap_or(false)
}

/// 元标签门控：查到的 p_meta 低于 min_prob 时跳过入场。
///
/// `min_prob <= 0` 表示关闭；查不到概率时不过滤（不 fail-closed）。
fn vetoed_by_meta(p_meta: Option<f64>, min_prob: f64) -> bool {
    if min_prob <= 0.0 {
        return false;
    }
    match p_meta {
        Some(value) => value.is_finite() && value < min_prob,
        None => false,
    }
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
        let availability = dataset.bar_available_at.get(symbol);
        let one_h: Vec<CandleSnapshot> = bars[start..]
            .iter()
            .filter(|bar| {
                availability.is_none_or(|map| {
                    map.get(&bar.close_time)
                        .is_none_or(|available| *available <= bar.close_time)
                })
            })
            .map(snapshot)
            .collect();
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
    crate::market_context::range_and_trend(candles, lookback, price)
}

fn funding_state(
    points: &[crate::backtest::data::FundingPoint],
    as_of: i64,
) -> (Option<f64>, Option<f64>) {
    // 费率折算到 8h 后再算分位；分位用固定 30 天时间窗（与实盘共用 funding 模块）。
    crate::backtest::data::funding_state_at(points, as_of)
}

fn oi_state(points: &[crate::backtest::data::OiPoint], as_of: i64) -> (f64, Option<f64>) {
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

pub(crate) fn flow_input(dataset: &Dataset, symbol: &str, as_of: i64, price: f64) -> (FlowInput, Option<f64>) {
    let recent = dataset.flow_recent(symbol, as_of, 24);
    if recent.is_empty() {
        return (FlowInput::default(), None);
    }
    let last = *recent.last().unwrap();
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
    let window = dataset.window(symbol, as_of, 49)?;
    if window.len() < 2 {
        return None;
    }
    let mut returns = Vec::with_capacity(window.len().saturating_sub(1));
    for index in 1..window.len() {
        let previous = window[index - 1].close;
        let current = window[index].close;
        if previous > 0.0 && current > 0.0 {
            returns.push((current / previous).ln());
        }
    }
    crate::market_context::pearson(&returns, btc)
}

/// 单个标的在一轮里的纯计算结果；不含校准器状态。
struct SymbolWork {
    symbol: String,
    atr_pct: f64,
    vol_ratio: f64,
    quote_volume: f64,
    funding_rate: Option<f64>,
    oi_change_4h_pct: Option<f64>,
    range_pos_24h: f64,
    prior_24h_trend_pct: f64,
    signals: Vec<StrategySignal>,
    model: Option<Signal>,
    snapshot_row: Option<Value>,
}

/// 一轮（一个 `as_of`）的纯计算结果。
struct RoundWork {
    symbols: Vec<SymbolWork>,
}

/// 一轮里只读的配置：策略、校准、扫描闸门与入场闸门。
struct RoundConfigs {
    ensemble: EnsembleConfig,
    calibration: CalibrationCfg,
    scan_gates: crate::scan::ScanGates,
    guard_cfg: crate::scan::EntryGuardCfg,
}

fn round_configs(config: &RunConfig) -> RoundConfigs {
    // 策略设置与实盘同源：调用方传入 DB 里的 strategy 组（已与默认值合并），
    // 空配置时回退内置默认值。入场（ensemble）与出场（ExitModel）必须用同一份。
    let mut strategy_cfg = if config.strategy.is_object() {
        config.strategy.clone()
    } else {
        crate::settings_api::defaults_of("strategy")
    };
    if !config.disabled_families.is_empty() {
        strategy_cfg["ensemble"]["disabled_families"] = serde_json::json!(config.disabled_families);
    }
    if !config.family_regime_weights.is_empty() {
        strategy_cfg["ensemble"]["family_regime_weights"] =
            serde_json::to_value(&config.family_regime_weights).unwrap_or(serde_json::Value::Null);
    }
    if !config.family_condition_weights.is_empty() {
        strategy_cfg["ensemble"]["family_condition_weights"] =
            serde_json::to_value(&config.family_condition_weights)
                .unwrap_or(serde_json::Value::Null);
    }
    RoundConfigs {
        ensemble: EnsembleConfig::from_strategy(&strategy_cfg),
        calibration: CalibrationCfg::from_strategy(&strategy_cfg),
        scan_gates: crate::scan::ScanGates {
            atr_pct_min: crate::scan::ATR_PCT_MIN,
            atr_pct_max: crate::scan::ATR_PCT_MAX,
            volume_ratio_min: crate::scan::VOLUME_RATIO_MIN,
            min_24h_quote_volume: crate::scan::MIN_24H_QUOTE_VOLUME,
            spread_bps_max: crate::scan::SPREAD_BPS_MAX,
            funding_veto_bps: crate::scan::FUNDING_VETO_BPS,
        },
        guard_cfg: crate::scan::EntryGuardCfg {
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
        },
    }
}

/// 生成 `as_of` 的 ensemble 信号；只返回通过门禁的胜出策略。
pub(crate) fn signals_at(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    let mut batch = signals_batch(dataset, config, &[as_of])?;
    Ok(batch.pop().unwrap_or_default())
}

/// 批量生成信号。
///
/// 纯计算阶段（模型信号、截面上下文、策略评估）按 `as_of` 并行；
/// 校准与门禁阶段按「轮次 → 标的」原顺序串行，保证校准器看到的样本顺序与单轮调用完全一致。
pub(crate) fn signals_batch(
    dataset: &Dataset,
    config: &RunConfig,
    as_ofs: &[i64],
) -> Result<Vec<BTreeMap<String, Signal>>, String> {
    let state = state_for(dataset, config);
    let prepared = {
        let guard = state
            .lock()
            .map_err(|_| "runtime replay 状态锁不可用".to_string())?;
        guard.prepared.clone()
    };
    let configs = round_configs(config);
    let want_snapshot = config.signal_snapshot_path.is_some();
    // 权重与插件声明只解析一次：逐帧 stat 文件并争抢全局权重缓存锁会串行化整批。
    let model = crate::backtest::strategy::prepare_model(config)?;
    let rounds = crate::backtest::parallel_map(as_ofs, |&as_of| {
        prepare_round(
            dataset,
            config,
            &prepared,
            &model,
            &configs,
            as_of,
            want_snapshot,
        )
    });
    let mut state = state
        .lock()
        .map_err(|_| "runtime replay 状态锁不可用".to_string())?;
    let mut snapshot_writer = match config.signal_snapshot_path.as_deref() {
        Some(path) => Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|error| format!("打开信号快照文件失败: {error}"))?,
        ),
        None => None,
    };
    let mut out = Vec::with_capacity(as_ofs.len());
    for (as_of, round) in as_ofs.iter().copied().zip(rounds) {
        let round = round.map_err(|error| format!("回测在 {as_of} 生成信号失败: {error}"))?;
        let signals = finish_round(
            &mut state,
            config,
            &configs,
            as_of,
            round,
            snapshot_writer.as_mut(),
        )
        .map_err(|error| format!("回测在 {as_of} 生成信号失败: {error}"))?;
        out.push(signals);
    }
    Ok(out)
}

/// 一轮的纯计算：模型信号、截面上下文与每个标的的策略评估。
fn prepare_round(
    dataset: &Dataset,
    config: &RunConfig,
    prepared: &Prepared,
    model: &crate::backtest::strategy::PreparedModel,
    configs: &RoundConfigs,
    as_of: i64,
    want_snapshot: bool,
) -> Result<RoundWork, String> {
    let model_signals = crate::backtest::strategy::model_signals_with(dataset, config, as_of, model)?;
    if !configs.ensemble.enabled {
        return Ok(RoundWork {
            symbols: Vec::new(),
        });
    }
    // 与线上同口径：线上按策略周期换算 24h ATR 尺度与 interval_hours（默认周期是 4h），
    // 回测写死 1h 会让同一特征在两边差好几倍，信号不可比。
    let interval_ms = crate::history::interval_ms(&config.timeframe).unwrap_or(3_600_000) as f64;
    let atr_24h_scale = 24.0 * 3_600_000.0 / interval_ms.max(1.0);
    let interval_hours = interval_ms / 3_600_000.0;

    // 点时标的池：存在历史 universe 时只评估 as_of 当时可交易的标的，
    // 不能把今天仍在交易的幸存者回填到历史每一根 bar。
    let active_symbols = dataset.symbols_at(as_of, config);
    // 截面上下文：24h 收益、排名、广度与 ATR 排名。
    let mut returns_24h: BTreeMap<String, f64> = BTreeMap::new();
    let mut atr_values: BTreeMap<String, f64> = BTreeMap::new();
    for symbol in &active_symbols {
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
    let crate::market_context::CrossSectionContext {
        returns_24h,
        cross_ranks,
        cross_zscores,
        btc_return_24h,
        breadth_pct,
        market_regime,
    } = crate::market_context::cross_section_from_returns(returns_24h);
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

    // CrossSection 新实现：短回看反转 + 慢速动量，按 as_of 当时的点时标的池做截面 zscore。
    let cs_cfg = configs
        .ensemble
        .cfg(crate::entry_strategies::StrategyKind::CrossSection);
    let reversal_bars = cs_cfg.i64_of("reversal_bars", 3).clamp(1, 12) as usize;
    let momentum_hours = cs_cfg.f64_of("momentum_hours", 336.0).clamp(24.0, 1000.0);
    let mut reversal_raw: BTreeMap<String, f64> = BTreeMap::new();
    let mut momentum_raw: BTreeMap<String, f64> = BTreeMap::new();
    for symbol in &active_symbols {
        let Some(candles) = prepared.candles.get(symbol) else {
            continue;
        };
        let slice = slice_until(candles, as_of);
        if slice.len() < 60 {
            continue;
        }
        let closes = crate::entry_strategies::closes(slice);
        if let Some(value) =
            crate::entry_strategies::short_reversal_return_pct(&closes, reversal_bars)
        {
            reversal_raw.insert(symbol.clone(), value);
        }
        if let Some(candles_4h) = prepared.candles_4h.get(symbol) {
            let slice_4h = slice_until(candles_4h, as_of);
            if let Some(value) =
                crate::entry_strategies::slow_momentum_return_pct(slice_4h, momentum_hours)
            {
                momentum_raw.insert(symbol.clone(), value);
            }
        }
    }
    let reversal_zscores = crate::signal_model::features::cross_section_zscore(&reversal_raw);
    let momentum_zscores = crate::signal_model::features::cross_section_zscore(&momentum_raw);
    let mut funding_rates_raw: BTreeMap<String, f64> = BTreeMap::new();
    for symbol in &active_symbols {
        let points = dataset.funding_points_at(symbol, as_of);
        if !points.is_empty() {
            let (rate, _) = funding_state(points.as_ref(), as_of);
            if let Some(rate) = rate.filter(|value| value.is_finite()) {
                funding_rates_raw.insert(symbol.clone(), rate);
            }
        }
    }
    let funding_cross_ranks =
        crate::signal_model::features::cross_section_rank(&funding_rates_raw);
    let universe_size = active_symbols.len();
    let mut symbols = Vec::with_capacity(active_symbols.len());
    for symbol in &active_symbols {
        let Some(candles) = prepared.candles.get(symbol) else {
            continue;
        };
        let full_slice = slice_until(candles, as_of);
        if full_slice.len() < 60 {
            continue;
        }
        // 与线上快照同形：线上只给策略最近 250 根 1h（`SNAPSHOT_KLINE_LIMIT`）与 200 根 4h。
        // 回测若把整段历史喂进去，EMA/分位这类「用整段序列」的指标在回测与实盘就不是同一个数，
        // 而且每根 bar 的计算量随历史长度线性增长。这里按线上窗口截断，口径与耗时同时对齐。
        let slice = &full_slice[full_slice.len().saturating_sub(LIVE_1H_WINDOW)..];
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
            .map(|candles| {
                let all = slice_until(candles, as_of);
                &all[all.len().saturating_sub(LIVE_4H_WINDOW)..]
            })
            .unwrap_or(&[]);
        let (_, _, range_pos_24h, prior_24h_trend_pct) = range_and_trend(slice, 24);
        let (funding_rate, funding_percentile) = {
            let points = dataset.funding_points_at(symbol, as_of);
            if points.is_empty() {
                (None, None)
            } else {
                funding_state(points.as_ref(), as_of)
            }
        };
        let (oi_change_pct, oi_change_4h_pct) = {
            let points = dataset.open_interest_points_at(symbol, as_of);
            if points.is_empty() {
                (0.0, None)
            } else {
                oi_state(points.as_ref(), as_of)
            }
        };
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
            closing: crate::entry_strategies::closes(slice),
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
            atr_pct_24h: Some(metric.atr_pct * atr_24h_scale),
            btc_return_24h,
            cross_section_rank: cross_ranks.get(symbol).copied(),
            cross_section_zscore: cross_zscores.get(symbol).copied(),
            reversal_zscore: reversal_zscores.get(symbol).copied(),
            slow_momentum_zscore: momentum_zscores.get(symbol).copied(),
            universe_size,
            vol_rank: atr_ranks.get(symbol).copied(),
            funding_rate,
            funding_percentile,
            funding_cross_rank: funding_cross_ranks.get(symbol).copied(),
            interval_hours,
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
            // 回测不消费 market_context 审计快照，省去逐信号的 22 键 JSON 构造。
            emit_market_context: false,
        };
        let signals = evaluate(&input, &configs.ensemble);
        let snapshot_row = want_snapshot.then(|| {
            let mut scores = serde_json::Map::new();
            let mut sides = serde_json::Map::new();
            for kind in crate::entry_strategies::StrategyKind::ALL {
                let found = signals.iter().find(|signal| signal.strategy == kind);
                scores.insert(
                    kind.name().to_string(),
                    Value::from(found.map(|signal| signal.score).unwrap_or(0.0)),
                );
                sides.insert(
                    kind.name().to_string(),
                    Value::from(found.map(|signal| signal.side).unwrap_or("flat")),
                );
            }
            let top = signals
                .iter()
                .max_by(|left, right| left.score.total_cmp(&right.score));
            serde_json::json!({
                "ts": as_of,
                "symbol": symbol,
                "regime": format!("{:?}", market_regime).to_lowercase(),
                "scores": scores,
                "sides": sides,
                "context": serde_json::json!({
                    "atr_pct": input.atr_pct,
                    "atr_pct_24h": input.atr_pct * 24.0,
                    "atr_percentile": input.atr_percentile,
                    "bb_width_percentile": input.bb_width_percentile,
                    "breadth_pct": input.breadth_pct,
                    "btc_return_24h": input.btc_return_24h,
                    "vol_ratio": input.vol_ratio,
                    "range_pos_24h": input.range_pos_24h,
                    "prior_24h_trend_pct": input.prior_24h_trend_pct,
                    "funding_rate": input.funding_rate,
                    "oi_change_pct": input.oi_change_pct,
                    "quote_volume": input.quote_volume,
                }),
                "top": top.map(|signal| signal.strategy.name()).unwrap_or("none"),
                "top_score": top.map(|signal| signal.score).unwrap_or(0.0),
            })
        });
        symbols.push(SymbolWork {
            symbol: symbol.clone(),
            atr_pct: metric.atr_pct,
            vol_ratio: metric.vol_ratio,
            quote_volume,
            funding_rate,
            oi_change_4h_pct,
            range_pos_24h,
            prior_24h_trend_pct,
            signals,
            model: model.cloned(),
            snapshot_row,
        });
    }
    // Second pass for the 169-dim xs-rank model: expose the already-evaluated 12 entry-strategy
    // scores/sides as snapshot features in FeatureFrame.extras, then re-score model signals.
    let mut snap_extras = crate::signal_model::extras::FrameExtras::new();
    for work in &symbols {
        for signal in &work.signals {
            let name = signal.strategy.name();
            if name == "nq_qxqy" { continue; }
            snap_extras.set_symbol(&work.symbol, &format!("xs_snap_sc_{name}"), Some(signal.score));
            let code = match signal.side { "long" => 1.0, "short" => -1.0, _ => 0.0 };
            snap_extras.set_symbol(&work.symbol, &format!("xs_snap_sd_{name}"), Some(code));
        }
    }
    if !snap_extras.is_empty() {
        if let Ok(model_signals2) = crate::backtest::strategy::model_signals_with_extras(dataset, config, as_of, model, Some(&snap_extras)) {
            for work in &mut symbols {
                work.model = model_signals2.get(&work.symbol).cloned();
            }
        }
    }
    Ok(RoundWork { symbols })
}

/// 信号预期持有窗口：回测显式配置了慢速持有（>1 天）时按其取，
/// 否则沿用 4h 默认。X2 资金费预估以此为跨槽窗口，避免慢速策略被按 4h 低估。
/// 阈值 24h 只影响慢速研究配置，保持日内容默认配置与黄金基准逐字节不变。
fn configured_signal_horizon(config: &RunConfig) -> (i64, i64) {
    let step_ms = crate::history::interval_ms(&config.timeframe).unwrap_or(3_600_000);
    let mut minutes: Option<i64> = None;
    if config.max_hold_bars > 24 {
        let value = (config.max_hold_bars as i64)
            .saturating_mul(step_ms.max(1))
            / 60_000;
        minutes = Some(minutes.map_or(value, |current: i64| current.min(value)));
    }
    if config.exit.max_hold_hours > 24.0 {
        let value = (config.exit.max_hold_hours * 60.0).round() as i64;
        minutes = Some(minutes.map_or(value, |current: i64| current.min(value)));
    }
    match minutes {
        Some(value) => (config.max_hold_bars as i64, value),
        None => (4, 240),
    }
}

/// 校准与门禁：校准器按「轮次 → 标的」累积样本，有顺序依赖，必须串行。
fn finish_round(
    state: &mut ReplayState,
    config: &RunConfig,
    configs: &RoundConfigs,
    as_of: i64,
    work: RoundWork,
    mut snapshot_writer: Option<&mut std::fs::File>,
) -> Result<BTreeMap<String, Signal>, String> {
    let mut out = BTreeMap::new();
    for work in work.symbols {
        let symbol = work.symbol;
        let model = work.model.as_ref();
        if let (Some(writer), Some(row)) =
            (snapshot_writer.as_deref_mut(), work.snapshot_row.as_ref())
        {
            writeln!(writer, "{row}").map_err(|error| format!("写入信号快照失败: {error}"))?;
        }
        let mut signals = work.signals;
        state
            .calibrator
            .calibrate(&mut signals, &configs.calibration);
        let Some(mut winner) = dedup_by_family_owned(signals).into_iter().max_by(|left, right| {
            left.score
                .total_cmp(&right.score)
                .then(left.strategy.priority().cmp(&right.strategy.priority()))
        }) else {
            continue;
        };
        if let Some(raw) = winner
            .features
            .pointer("/score_calibration/raw")
            .and_then(Value::as_f64)
        {
            winner.score = raw;
        }
        // 模型否决：胜出策略的方向与模型相反、且模型方向概率足够高时，放弃该信号。
        // 模型在这里只是过滤器，不改变它作为独立策略参与竞争的行为。
        if vetoed_by_model(
            &winner.side,
            model.and_then(|signal| match signal.action {
                Action::Long => Some("long"),
                Action::Short => Some("short"),
                Action::Flat => None,
            }),
            model.map(|signal| signal.score).unwrap_or(0.0),
            config.model_veto_threshold,
        ) {
            continue;
        }
        // Flat 门控：优先使用 GPU 预计算的外部 p_flat；没有外部文件时退回本次模型信号。
        // 只读 flat 概率，不使用方向概率，属于 RETIRED.json 允许的 flat 门控研究。
        if config.model_flat_veto > 0.0 {
            let external = state.flat_probs.get(&(symbol.clone(), as_of)).copied();
            let vetoed = match external {
                Some(p_flat) => p_flat.is_finite() && p_flat >= config.model_flat_veto,
                None => vetoed_by_flat(model, config.model_flat_veto),
            };
            if vetoed {
                continue;
            }
        }
        // 元标签门控：按外部 p_meta 拒绝低概率入场；查不到概率时不过滤。
        if config.meta_min_prob > 0.0 {
            let p_meta = state.meta_probs.get(&(symbol.clone(), as_of)).copied();
            if vetoed_by_meta(p_meta, config.meta_min_prob) {
                continue;
            }
        }
        let preview_side = model.map(|signal| signal.action.as_str());
        let candidate = crate::scan::Candidate {
            symbol: symbol.clone(),
            data_ok: true,
            atr_pct: work.atr_pct,
            vol_ratio: work.vol_ratio,
            quote_volume: work.quote_volume,
            spread_bps: 0.0,
            funding_rate: work.funding_rate.unwrap_or(0.0),
            strength: winner.score,
            preview_side,
        };
        if !crate::scan::risk_gate(&candidate, &configs.scan_gates).is_empty() {
            continue;
        }
        let entry_context = crate::scan::EntryContext {
            side: &winner.side,
            prior_24h_trend_pct: work.prior_24h_trend_pct,
            range_pos_24h: work.range_pos_24h,
            // 历史备份没有交易池备注，按非 TradFi 处理。
            is_tradfi: false,
            oi_change_4h_pct: work.oi_change_4h_pct,
            top_position_ratio_pct: None,
        };
        if crate::scan::entry_context_veto(&entry_context, &configs.guard_cfg).is_some() {
            continue;
        }
        let action = if winner.side == "long" {
            Action::Long
        } else {
            Action::Short
        };
        // 把胜出策略与模型方向一起记进 factor_scores：回测结果里可以离线按任意阈值
        // 评估否决效果，不必为每个阈值重跑一遍。
        let mut factor_scores = vec![(winner.strategy.name().to_string(), winner.score)];
        factor_scores.push((
            "winner.side".to_string(),
            if winner.side == "long" { 1.0 } else { -1.0 },
        ));
        if let Some(signal) = model {
            factor_scores.push((
                "veto.model_side".to_string(),
                match signal.action {
                    Action::Long => 1.0,
                    Action::Short => -1.0,
                    Action::Flat => 0.0,
                },
            ));
            factor_scores.push(("veto.model_score".to_string(), signal.score));
            // 把 p_flat 落进成交记录，便于离线复算门控阈值。
            if let Some(p_flat) = flat_probability(signal) {
                factor_scores.push(("veto.model_p_flat".to_string(), p_flat));
            }
        }
        let (horizon_bars, max_hold_minutes) = configured_signal_horizon(config);
        out.insert(
            symbol.clone(),
            Signal {
                symbol: symbol.clone(),
                action,
                score: winner.score.clamp(0.0, 1.0),
                expected_edge_bps: (winner.score * work.atr_pct * 60.0).max(1.0),
                horizon_bars,
                max_hold_minutes,
                direction_probs: [0.0; 3],
                direction_strength: 0,
                stop_atr_band: [2.0, 2.0],
                factor_scores,
                plan_band: None,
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
    fn configured_signal_horizon_matches_explicit_hold_and_defaults_to_4h() {
        let mut config = RunConfig::default();
        assert_eq!(configured_signal_horizon(&config), (4, 240));
        config.max_hold_bars = 8;
        config.exit.max_hold_hours = 12.0;
        assert_eq!(configured_signal_horizon(&config), (4, 240));
        config.max_hold_bars = 336;
        assert_eq!(configured_signal_horizon(&config), (336, 336 * 60));
        config.exit.max_hold_hours = 48.0;
        assert_eq!(configured_signal_horizon(&config), (336, 48 * 60));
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

    #[test]
    fn model_veto_needs_opposite_side_and_threshold() {
        // 关闭
        assert!(!vetoed_by_model("long", Some("short"), 0.99, 0.0));
        // 方向一致不否决
        assert!(!vetoed_by_model("long", Some("long"), 0.99, 0.5));
        // 模型无方向不否决
        assert!(!vetoed_by_model("long", None, 0.0, 0.5));
        // 方向相反但概率不足
        assert!(!vetoed_by_model("long", Some("short"), 0.49, 0.5));
        // 方向相反且达到阈值
        assert!(vetoed_by_model("long", Some("short"), 0.50, 0.5));
        assert!(vetoed_by_model("short", Some("long"), 0.80, 0.5));
    }

    fn model_with_flat(p_flat: Option<f64>) -> Signal {
        let mut factor_scores = vec![("trend".to_string(), 0.1)];
        if let Some(value) = p_flat {
            factor_scores.push(("seq.p_flat".to_string(), value));
        }
        Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 0.6,
            expected_edge_bps: 10.0,
            horizon_bars: 4,
            max_hold_minutes: 240,
            direction_probs: [0.0; 3],
            direction_strength: 0,
            stop_atr_band: [2.0, 2.0],
            factor_scores,
            plan_band: None,
        }
    }

    #[test]
    fn flat_veto_reads_only_p_flat() {
        // 无模型 / 无 p_flat / 低于阈值 / 非有限值都不否决。
        assert!(!vetoed_by_flat(None, 0.5));
        assert!(!vetoed_by_flat(Some(&model_with_flat(None)), 0.5));
        assert!(!vetoed_by_flat(Some(&model_with_flat(Some(0.49))), 0.5));
        assert!(!vetoed_by_flat(
            Some(&model_with_flat(Some(f64::NAN))),
            0.5
        ));
        // 达到阈值否决；方向概率不参与。
        assert!(vetoed_by_flat(Some(&model_with_flat(Some(0.50))), 0.5));
        assert!(vetoed_by_flat(Some(&model_with_flat(Some(0.90))), 0.5));
        // 0 = 关闭。
        assert!(!vetoed_by_flat(Some(&model_with_flat(Some(0.99))), 0.0));
    }

    #[test]
    fn funding_rate_is_normalized_to_eight_hours() {
        // 4h 结算的合约：同样的费率折算到 8h 要乘 2；8h 的不动。
        let four_h = vec![
            crate::backtest::data::FundingPoint {
                ts: 0,
                rate: 0.0001,
            },
            crate::backtest::data::FundingPoint {
                ts: 4 * 3_600_000,
                rate: 0.0001,
            },
        ];
        let eight_h = vec![
            crate::backtest::data::FundingPoint {
                ts: 0,
                rate: 0.0001,
            },
            crate::backtest::data::FundingPoint {
                ts: 8 * 3_600_000,
                rate: 0.0001,
            },
        ];
        assert!(
            (crate::backtest::data::funding_rate_8h(&four_h, 1) - 0.0002).abs() < 1e-12,
            "4h 费率必须折算到 8h"
        );
        assert!(
            (crate::backtest::data::funding_rate_8h(&eight_h, 1) - 0.0001).abs() < 1e-12
        );
        // 1h 结算（触及费率上限会静默缩到 1h）：折算到 8h 要乘 8。
        let one_h = vec![
            crate::backtest::data::FundingPoint {
                ts: 0,
                rate: 0.0001,
            },
            crate::backtest::data::FundingPoint {
                ts: 3_600_000,
                rate: 0.0001,
            },
        ];
        assert!(
            (crate::backtest::data::funding_rate_8h(&one_h, 1) - 0.0008).abs() < 1e-12
        );
    }

    #[test]
    fn funding_percentile_normalizes_window_and_uses_fixed_time_window() {
        let hour = 3_600_000_i64;
        // 4h 合约：最近 30 期里 29 期 raw 0.00015（8h 0.0003），最新 raw 0.0001（8h 0.0002）。
        // 先折算再比较应只有最新一期 <= 现价 → 1/30；旧口径 raw 0.00015 <= 归一后的 0.0002 → 1.0。
        let last_ts = 1_000 * 4 * hour;
        let mut points: Vec<crate::backtest::data::FundingPoint> = (0..29_i64)
            .map(|index| crate::backtest::data::FundingPoint {
                ts: last_ts - (29 - index) * 4 * hour,
                rate: 0.00015,
            })
            .collect();
        points.push(crate::backtest::data::FundingPoint {
            ts: last_ts,
            rate: 0.0001,
        });
        let (rate, percentile) = funding_state(&points, last_ts);
        assert!((rate.unwrap() - 0.0002).abs() < 1e-12);
        assert!(
            (percentile.unwrap() - 1.0 / 30.0).abs() < 1e-9,
            "窗口内每一期都要先折算到 8h 再排名"
        );

        // 固定 30 天时间窗：180 期 4h 数据（29.8 天）内 150 期低费率 + 29 期高费率 + 最新 0.0002；
        // 31 天前的一期低费率不得计入窗口（计入会改变分母）。
        let as_of = 1_000 * hour;
        let mut wide = vec![crate::backtest::data::FundingPoint {
            ts: as_of - 31 * 24 * hour,
            rate: 0.00001,
        }];
        for index in 0..180_i64 {
            wide.push(crate::backtest::data::FundingPoint {
                ts: as_of - (179 - index) * 4 * hour,
                rate: if index < 150 {
                    0.0001
                } else if index == 179 {
                    0.0002
                } else {
                    0.0005
                },
            });
        }
        let (_, percentile) = funding_state(&wide, as_of);
        assert!(
            (percentile.unwrap() - 151.0 / 180.0).abs() < 1e-9,
            "必须按 30 天时间窗算分位，不能用固定 30 个点"
        );
    }

    #[test]
    fn meta_gate_filters_below_threshold() {
        // 低于阈值拒绝。
        assert!(vetoed_by_meta(Some(0.54), 0.55));
        // 达到阈值放行。
        assert!(!vetoed_by_meta(Some(0.55), 0.55));
        assert!(!vetoed_by_meta(Some(0.90), 0.55));
        // 缺失放行（不 fail-closed）。
        assert!(!vetoed_by_meta(None, 0.55));
        // 0 = 关闭。
        assert!(!vetoed_by_meta(Some(0.10), 0.0));
        // 非有限值不否决。
        assert!(!vetoed_by_meta(Some(f64::NAN), 0.55));
    }
}
