//! NQ-QXQY 策略适配：把 Dataset 的 as_of 切片组装成 FeatureFrame，
//! 并只保留方向信号。模型契约失败时整轮回测失败，不回退旧策略。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use nanoquant_model_sdk::{
    Action, FeatureFrame, MarketContext, Signal, SymbolFeatures,
};
use nq_qxqy::weights::Weights;
use nq_qxqy::xs_rank::XsRankArtifact;

use crate::backtest::data::{Bar, Dataset};
use crate::backtest::RunConfig;
use crate::signal_model::seq_dataset::sdk_bar;

const MAIN_LOOKBACK: usize = 240;
const FOUR_HOUR_LOOKBACK: usize = 180;
const DAY_LOOKBACK: usize = 120;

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

fn flow_delta_at(dataset: &Dataset, symbol: &str, as_of: i64) -> Option<f64> {
    let point = dataset.flow_point_at(symbol, as_of)?;
    let total = point.buy_volume + point.sell_volume;
    (total > 0.0).then_some((point.buy_volume - point.sell_volume) / total)
}

fn funding_percentile_at(dataset: &Dataset, symbol: &str, as_of: i64) -> Option<f64> {
    let points = dataset.funding_points_at(symbol, as_of);
    // 与回测主路径、实盘共用同一套 8h 归一 + 固定 30 天时间窗口径。
    crate::funding::percentile_30d(points.as_ref(), as_of, None)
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

fn weights_cache() -> &'static Mutex<BTreeMap<String, Arc<Weights>>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, Arc<Weights>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn weights_fingerprint(path: &str) -> Result<String, String> {
    let meta = std::fs::metadata(path)
        .map_err(|error| format!("读取权重文件元数据失败 {path}: {error}"))?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    Ok(format!("{path}|{}|{modified}", meta.len()))
}

/// 版本目录约定：声明式插件声明 `plugins.json` 与权重同目录。
pub(crate) fn plugins_beside(weights_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let path = weights_path.parent()?.join("plugins.json");
    path.is_file().then_some(path)
}

/// 载入权重，并解析同目录的 `plugins.json`；指纹同时覆盖两者，声明变化后不会命中旧缓存。
fn load_weights(
    path: &str,
) -> Result<(Arc<Weights>, Option<std::path::PathBuf>, String), String> {
    let weights_path = std::path::PathBuf::from(path);
    let plugins_path = plugins_beside(&weights_path);
    let mut fingerprint = weights_fingerprint(path)?;
    if let Some(plugins) = &plugins_path {
        let plugins_fingerprint = weights_fingerprint(
            plugins
                .to_str()
                .ok_or_else(|| format!("插件声明路径不是 UTF-8: {}", plugins.display()))?,
        )
        .map_err(|error| error.replace("权重文件", "插件声明"))?;
        fingerprint.push_str("|plugins:");
        fingerprint.push_str(&plugins_fingerprint);
    }
    if let Ok(cache) = weights_cache().lock() {
        if let Some(weights) = cache.get(&fingerprint) {
            return Ok((weights.clone(), plugins_path, fingerprint));
        }
    }
    let weights = Arc::new(Weights::load(&weights_path).map_err(|error| error.to_string())?);
    if let Ok(mut cache) = weights_cache().lock() {
        if cache.len() > 8 {
            cache.clear();
        }
        cache.insert(fingerprint.clone(), weights.clone());
    }
    Ok((weights, plugins_path, fingerprint))
}

/// 回测侧的模型评估入口：权重含证据分支时走统一路径（与线上模型进程同一入口），
/// 否则保持旧行为。`plugins_path` 是权重旁的声明式插件声明。
pub(crate) fn evaluate_frame_routed(
    frame: &FeatureFrame,
    params: &BTreeMap<String, f64>,
    weights: Option<&Weights>,
    plugins_path: Option<&std::path::Path>,
) -> Result<nanoquant_model_sdk::SignalBatch, String> {
    let meta = nq_qxqy::meta::MetaParams::from_map(params);
    match weights {
        Some(weights) if weights.evidence.is_some() => {
            let mut engine = match plugins_path {
                Some(path) => {
                    let text = std::fs::read_to_string(path)
                        .map_err(|error| format!("读取插件声明 {} 失败: {error}", path.display()))?;
                    let spec = nanoquant_signals::declarative::DeclarativeSpec::from_json(&text)?;
                    nq_qxqy::evidence::EvidenceEngine::with_declarative(meta.clone(), spec)?
                }
                None => nq_qxqy::evidence::EvidenceEngine::builtin(meta.clone()),
            };
            engine.set_plugin_params(params.clone());
            nq_qxqy::evaluate_frame_with_plugins(frame, &meta, Some(weights), &engine)
                .map_err(|error| error.to_string())
        }
        _ => nq_qxqy::evaluate_frame_with_weights(frame, &meta, weights)
            .map_err(|error| error.to_string()),
    }
}

/// 只支持内置 1.0.0 模型；未知版本直接失败，避免回测结果贴错版本号。
#[cfg(test)]
fn evaluate_model(
    version: &str,
    frame: &FeatureFrame,
    params: &BTreeMap<String, f64>,
    weights: Option<&Weights>,
    plugins_path: Option<&std::path::Path>,
) -> Result<nanoquant_model_sdk::SignalBatch, String> {
    if version != "nq-qxqy-1.0.0" {
        return Err(format!("回测不支持模型版本 {version}"));
    }
    evaluate_frame_routed(frame, params, weights, plugins_path)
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
/// 构建某一时刻的全市场特征帧；回测推理与特征审计共用，保证逐值一致。
///
/// 返回 `Ok(None)` 表示该时刻没有可交易标的或历史不足——调用方应按「无信号」处理，
/// 而不是当成错误中断整轮回测。
pub(crate) fn build_frame(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<Option<nanoquant_model_sdk::FeatureFrame>, String> {
    let symbols_at = dataset.symbols_at(as_of, config);
    if symbols_at.is_empty() {
        return Ok(None);
    }
    let mut returns_24h = BTreeMap::new();
    for symbol in &symbols_at {
        if let Some(window) = dataset.window(symbol, as_of, 60) {
            if let Some(value) = return_since(&window, 24) {
                returns_24h.insert(symbol.clone(), value);
            }
        }
    }
    let ranks = crate::signal_model::features::cross_section_rank(&returns_24h);
    let zscores = crate::signal_model::features::cross_section_zscore(&returns_24h);
    let btc_return = dataset
        .window("BTCUSDT", as_of, 60)
        .and_then(|window| return_since(&window, 24));

    let mut symbols = Vec::new();
    for symbol in &symbols_at {
        let Some(window) = dataset.window(symbol, as_of, MAIN_LOOKBACK) else {
            continue;
        };
        if window.len() < 2 {
            continue;
        }
        let bars_4h = if config.model_weights_path.is_some() {
            dataset.window_4h(symbol, as_of, FOUR_HOUR_LOOKBACK)
        } else {
            crate::backtest::data::BarWindow::Borrowed(&[])
        };
        let bars_1d = if config.model_weights_path.is_some() {
            dataset.window_1d(symbol, as_of, DAY_LOOKBACK)
        } else {
            crate::backtest::data::BarWindow::Borrowed(&[])
        };
        let oi = dataset.open_interest_at(symbol, as_of);
        symbols.push(SymbolFeatures {
            symbol: symbol.clone(),
            candles_1h: window.iter().map(sdk_bar).collect(),
            candles_4h: bars_4h.iter().map(sdk_bar).collect(),
            candles_1d: bars_1d.iter().map(sdk_bar).collect(),
            funding_rate: dataset.funding_rate_at(symbol, as_of),
            funding_percentile: funding_percentile_at(dataset, symbol, as_of),
            open_interest: oi
                .map(|point| point.value)
                .filter(|value| value.is_finite() && *value > 0.0),
            oi_change_pct: oi
                .map(|point| point.change_pct)
                .filter(|value| value.is_finite()),
            taker_buy_sell_delta: flow_delta_at(dataset, symbol, as_of),
            spread_bps: Some(config.costs.spread_bps),
            quote_volume_24h: quote_volume_24h(&window),
            cross_section_rank: ranks.get(symbol).copied(),
            cross_section_zscore: zscores.get(symbol).copied(),
            ..Default::default()
        });
    }
    if symbols.is_empty() {
        return Ok(None);
    }
    let mut frame = FeatureFrame {
        as_of,
        mode: "replay".into(),
        symbols,
        market: MarketContext {
            regime: "unknown".into(),

            btc_return_24h: btc_return,
            universe_size: symbols_at.len() as i64,
            median_spread_bps: Some(config.costs.spread_bps),
        },
        ..Default::default()
    };
    // 扩展输入：按 as_of 取上下文历史与新闻；没有读取器时保持为空（与旧行为一致）。
    if let Some(loader) = &dataset.context_loader {
        let extras = loader.extras_at(
            &symbols_at,
            as_of,
            crate::signal_model::context_history::DEFAULT_NEWS_WINDOW_MIN,
            crate::signal_model::context_history::DEFAULT_NEWS_MIN_IMPORTANCE,
        );
        if !extras.is_empty() {
            extras.apply(&mut frame);
        }
    }
    crate::signal_model::xs_extras::apply_replay(
        &mut frame,
        &symbols_at,
        &dataset.funding,
        &dataset.open_interest,
        &dataset.flow,
    );
    frame
        .validate()
        .map_err(|error| format!("回测特征帧非法: {error}"))?;
    Ok(Some(frame))
}

pub(crate) fn model_signals_at(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    let params_key = serde_json::to_string(&config.model_params).unwrap_or_default();
    let weights_key = match config.model_weights_path.as_deref() {
        Some(path) => match load_weights(path) {
            Ok((_, _, fingerprint)) => fingerprint,
            Err(_) => weights_fingerprint(path).unwrap_or_else(|_| path.to_string()),
        },
        None => "-".to_string(),
    };
    let context_key = dataset
        .context_loader
        .as_ref()
        .map(|loader| loader.fingerprint())
        .unwrap_or_else(|| "-".to_string());
    let cache_key = format!(
        "{}|{}|{}|{}|{:.6}|{}|{}|{:.6}|{}|{}",
        dataset.hash(),
        as_of,
        config.model_version,
        params_key,
        config.costs.spread_bps,
        config.symbols.join(","),
        weights_key,
        config.min_signal_margin,
        config.btc_trend_filter,
        context_key
    );
    if let Ok(cache) = signal_cache().lock() {
        if let Some(cached) = cache.get(&cache_key) {
            return Ok(cached.clone());
        }
    }
    let signals = model_signals_uncached(dataset, config, as_of)?;
    if let Ok(mut cache) = signal_cache().lock() {
        if cache.len() > 256 {
            cache.clear();
        }
        cache.insert(cache_key, signals.clone());
    }
    Ok(signals)
}

/// 批量生成信号前一次性解析的模型资源。
///
/// 逐帧 `load_weights` 每次都要 stat 权重与插件文件、再去争抢全局权重缓存锁；
/// 并行生成信号时这把锁会把 16 个线程串起来。批量路径只解析一次。
pub(crate) struct PreparedModel {
    weights: Option<Arc<Weights>>,
    meta: nq_qxqy::meta::MetaParams,
    engine: Option<nq_qxqy::evidence::EvidenceEngine>,
    xs_rank: Option<Arc<XsRankArtifact>>,
}

pub(crate) fn prepare_model(config: &RunConfig) -> Result<PreparedModel, String> {
    let meta = nq_qxqy::meta::MetaParams::from_map(&config.model_params);
    match config.model_weights_path.as_deref() {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读取权重文件失败 {path}: {error}"))?;
            if text.contains("nq-xs-rank-v1") {
                let artifact = XsRankArtifact::load(std::path::Path::new(path))
                    .map_err(|error| error.to_string())?;
                return Ok(PreparedModel {
                    weights: None,
                    meta,
                    engine: None,
                    xs_rank: Some(Arc::new(artifact)),
                });
            }
            let (weights, plugins, _fingerprint) = load_weights(path)?;
            // 证据引擎与插件声明只依赖权重与参数，整批构建一次，避免每个 as_of 轮次重复解析。
            let engine = if weights.evidence.is_some() {
                let mut engine = match &plugins {
                    Some(path) => {
                        let text = std::fs::read_to_string(path).map_err(|error| {
                            format!("读取插件声明 {} 失败: {error}", path.display())
                        })?;
                        let spec =
                            nanoquant_signals::declarative::DeclarativeSpec::from_json(&text)?;
                        nq_qxqy::evidence::EvidenceEngine::with_declarative(meta.clone(), spec)?
                    }
                    None => nq_qxqy::evidence::EvidenceEngine::builtin(meta.clone()),
                };
                engine.set_plugin_params(config.model_params.clone());
                Some(engine)
            } else {
                None
            };
            Ok(PreparedModel {
                weights: Some(weights),
                meta,
                engine,
                xs_rank: None,
            })
        }
        None => Ok(PreparedModel {
            weights: None,
            meta,
            engine: None,
            xs_rank: None,
        }),
    }
}

impl PreparedModel {
    /// 使用批次级预解析资源评估一帧；证据路径走单线程内部评估，避免与回测外层并行嵌套。
    pub(crate) fn evaluate_frame(
        &self,
        version: &str,
        frame: &nanoquant_model_sdk::FeatureFrame,
    ) -> Result<nanoquant_model_sdk::SignalBatch, String> {
        if version != "nq-qxqy-1.0.0" {
            return Err(format!("回测不支持模型版本 {version}"));
        }
        if let Some(artifact) = self.xs_rank.as_deref() {
            return nq_qxqy::xs_rank::evaluate_frame(frame, artifact, &self.meta)
                .map_err(|error| error.to_string());
        }
        if let (Some(weights), Some(engine)) = (self.weights.as_deref(), self.engine.as_ref()) {
            if weights.evidence.is_some() {
                return nq_qxqy::evaluate_frame_with_plugins_serial_prevalidated(
                    frame,
                    &self.meta,
                    Some(weights),
                    engine,
                )
                .map_err(|error| error.to_string());
            }
        }
        // build_frame 已校验过整帧，这里使用预校验入口避免重复逐 bar 校验。
        nq_qxqy::evaluate_frame_with_weights_prevalidated(
            frame,
            &self.meta,
            self.weights.as_deref(),
        )
        .map_err(|error| error.to_string())
    }
}

/// 不走进程内缓存的模型信号。
///
/// 回测批量预取时每个 `as_of` 只算一次，缓存不可能命中，反而让多线程争抢同一把锁。
pub(crate) fn model_signals_uncached(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
) -> Result<BTreeMap<String, Signal>, String> {
    model_signals_with(dataset, config, as_of, &prepare_model(config)?)
}

/// 与 `model_signals_uncached` 相同，但复用已解析的模型资源。
pub(crate) fn model_signals_with(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
    model: &PreparedModel,
) -> Result<BTreeMap<String, Signal>, String> {
    model_signals_with_extras(dataset, config, as_of, model, None)
}

pub(crate) fn model_signals_with_extras(
    dataset: &Dataset,
    config: &RunConfig,
    as_of: i64,
    model: &PreparedModel,
    extra_extras: Option<&crate::signal_model::extras::FrameExtras>,
) -> Result<BTreeMap<String, Signal>, String> {
    let Some(mut frame) = build_frame(dataset, config, as_of)? else {
        return Ok(BTreeMap::new());
    };
    if let Some(extras) = extra_extras {
        extras.apply(&mut frame);
    }
    let batch = model
        .evaluate_frame(&config.model_version, &frame)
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
    // 只做与 BTC 24h 同向的信号：上涨 regime 只做多，下跌 regime 只做空。
    if config.btc_trend_filter {
        if let Some(ret) = frame.market.btc_return_24h {
            if ret > 0.0 {
                signals.retain(|_, signal| signal.action == Action::Long);
            } else if ret < 0.0 {
                signals.retain(|_, signal| signal.action == Action::Short);
            }
        }
    }
    // 分数必须贴近当根最高分，避免在没有明显优势时开仓。
    if config.min_signal_margin > 0.0 && !signals.is_empty() {
        let top = signals
            .values()
            .map(|signal| signal.score)
            .fold(f64::MIN, f64::max);
        signals.retain(|_, signal| signal.score >= top - config.min_signal_margin);
    }
    Ok(signals)
}

/// 批量生成信号：单轮计算彼此独立，按 `as_of` 并行；输出顺序与输入一致。
pub(crate) fn signals_batch(
    dataset: &Dataset,
    config: &RunConfig,
    as_ofs: &[i64],
) -> Result<Vec<BTreeMap<String, Signal>>, String> {
    match config.entry_mode {
        crate::backtest::EntryMode::Model => {
            let model = prepare_model(config)?;
            crate::backtest::parallel_map(as_ofs, |&as_of| {
                model_signals_with(dataset, config, as_of, &model)
                    .map_err(|error| format!("回测在 {as_of} 生成信号失败: {error}"))
            })
            .into_iter()
            .collect()
        }
        crate::backtest::EntryMode::Ensemble => {
            crate::backtest::runtime_replay::signals_batch(dataset, config, as_ofs)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanoquant_model_sdk::Bar as SdkBar;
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

    struct FixedLoader(crate::signal_model::extras::FrameExtras);

    impl crate::signal_model::context_history::ContextLoader for FixedLoader {
        fn context_at(
            &self,
            _symbols: &[String],
            _as_of_ms: i64,
        ) -> crate::signal_model::extras::FrameExtras {
            self.0.clone()
        }

        fn news_rows(&self, _start_ms: i64, _end_ms: i64) -> Vec<crate::news::NewsRow> {
            Vec::new()
        }

        fn extras_at(
            &self,
            _symbols: &[String],
            _as_of_ms: i64,
            _news_window_min: i64,
            _news_min_importance: i64,
        ) -> crate::signal_model::extras::FrameExtras {
            self.0.clone()
        }

        fn fingerprint(&self) -> String {
            "fixed".to_string()
        }
    }

    #[test]
    fn replay_frame_carries_context_extras() {
        let mut map = BTreeMap::new();
        map.insert("BTCUSDT".to_string(), bars(120, 100.0));
        let mut dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 200 * 3_600_000, "test"),
            map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            ..RunConfig::default()
        };
        let as_of = 100 * 3_600_000;

        // 没有读取器：与旧行为一致，扩展输入为空。
        let plain = build_frame(&dataset, &config, as_of).unwrap().unwrap();
        assert!(!plain.extras.contains_key(nanoquant_model_sdk::MARKET_EXTRAS_KEY));
        assert!(plain.extras.get("BTCUSDT").is_none_or(|m| m.keys().all(|k| k.starts_with("xs_"))));
        assert!(plain.footprints.is_empty());

        let mut extras = crate::signal_model::extras::FrameExtras::new();
        extras.set_market("fear_greed", Some(55.0));
        extras.set_symbol("BTCUSDT", "vpin", Some(0.4));
        extras.set_symbol("BTCUSDT", "news_score", Some(-0.6));
        extras.set_footprint(
            "BTCUSDT",
            vec![nanoquant_model_sdk::FootprintLevel {
                price: 100.0,
                buy_usd: 9e5,
                sell_usd: 1e5,
            }],
        );
        dataset.context_loader = Some(crate::backtest::data::ContextLoaderHandle::new(
            std::sync::Arc::new(FixedLoader(extras)),
        ));

        let frame = build_frame(&dataset, &config, as_of).unwrap().unwrap();
        assert_eq!(
            frame.extras[nanoquant_model_sdk::MARKET_EXTRAS_KEY]["fear_greed"],
            55.0
        );
        assert_eq!(frame.extras["BTCUSDT"]["vpin"], 0.4);
        assert_eq!(frame.extras["BTCUSDT"]["news_score"], -0.6);
        assert_eq!(frame.footprints["BTCUSDT"].len(), 1);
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
    fn model_weights_path_is_loaded_by_backtest() {
        use crate::signal_model::seq_dataset::{SampleIndex, SeqDataset};
        use crate::signal_model::tcn_train::{self, TrainConfig};
        use nq_qxqy::seq::{CONTEXT_FEATURES, SEQ_CHANNELS, SEQ_LEN};

        let samples = 64usize;
        let mut channels = vec![Vec::new()];
        let mut contexts = vec![Vec::new()];
        let mut labels = vec![Vec::new()];
        let mut indices = Vec::new();
        for sample in 0..samples {
            let label = if sample % 2 == 0 { 0 } else { 1 };
            for time in 0..SEQ_LEN {
                channels[0].push(vec![
                    (time as f32 / SEQ_LEN as f32) * 0.1,
                    0.1,
                    0.05,
                    0.02,
                    0.02,
                    0.0,
                    1.0,
                ]);
                contexts[0].push([0.1; CONTEXT_FEATURES]);
                labels[0].push(Some(label));
            }
            let end = channels[0].len() - 1;
            indices.push(SampleIndex {
                symbol: 0,
                end,
                ts: end as i64,
            });
        }
        let data = SeqDataset {
            symbols: vec!["BTCUSDT".into()],
            channels,
            channel_version: nq_qxqy::seq::CHANNEL_VERSION,
            channel_dim: SEQ_CHANNELS,
            contexts,
            labels,
            returns: Vec::new(),
            indices,
            interval_ms: 3_600_000,
            label_horizon: 8,
        };
        let trained = tcn_train::train(
            &data,
            &TrainConfig {
                hidden: 2,
                dilations: vec![1],
                epochs: 1,
                batch_size: 8,
                patience: 1,
                ..TrainConfig::default()
            },
        )
        .unwrap();
        let weights = trained.to_weights(0.01).unwrap();
        let path =
            std::env::temp_dir().join(format!("nq-strategy-weights-{}.json", std::process::id()));
        std::fs::write(&path, serde_json::to_string(&weights).unwrap()).unwrap();

        let mut map = BTreeMap::new();
        map.insert("BTCUSDT".to_string(), bars(240, 100.0));
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 300 * 3_600_000, "test"),
            map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            timeframe: "1h".into(),
            model_weights_path: Some(path.to_string_lossy().to_string()),
            ..RunConfig::default()
        };
        assert_eq!(SEQ_CHANNELS, 7);
        let signals = model_signals_at(&dataset, &config, 240 * 3_600_000).unwrap();
        assert!(signals.len() <= 1);
        if let Some(signal) = signals.get("BTCUSDT") {
            assert!(signal.validate().is_ok());
        }
        let _ = std::fs::remove_file(&path);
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

    fn trending_frame(as_of: i64, interval_ms: i64) -> FeatureFrame {
        let mut frame = crate::signal_model::forge::contract_frame(as_of);
        let bars: Vec<SdkBar> = (0..200)
            .map(|index| {
                let close = 100.0 * 1.003f64.powi(index);
                let close_time = as_of - (199 - index) as i64 * interval_ms;
                SdkBar {
                    open_time: close_time - interval_ms + 1,
                    close_time,
                    open: close,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 10.0,
                }
            })
            .collect();
        frame.symbols[0].candles_1h = bars;
        frame
    }

    fn unified_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/backtest/unified")
    }

    #[test]
    fn evidence_weights_route_to_unified_path() {
        let weights_path = unified_root().join("runs/builtin_s42/weights.json");
        if !weights_path.is_file() {
            return; // 训练产物不在时跳过
        }
        let (weights, plugins, _) = load_weights(weights_path.to_str().unwrap()).unwrap();
        assert!(weights.evidence.is_some());
        assert!(plugins.is_none(), "builtin 权重旁没有 plugins.json");

        let frame = trending_frame(1_700_000_000_000, weights.interval_ms);
        let params = BTreeMap::new();
        let routed =
            evaluate_model("nq-qxqy-1.0.0", &frame, &params, Some(&weights), None).unwrap();
        let meta = nq_qxqy::meta::MetaParams::from_map(&params);
        let engine = nq_qxqy::evidence::EvidenceEngine::builtin(meta.clone());
        let expected =
            nq_qxqy::evaluate_frame_with_plugins(&frame, &meta, Some(&weights), &engine).unwrap();
        assert_eq!(routed, expected);
        // 统一路径的信号带模糊计划；旧入口在统一权重上只会用到全零的旧头。
        assert!(routed.signals.iter().all(|signal| signal.plan_band.is_some()));
        let legacy = nq_qxqy::evaluate_frame_with_weights(&frame, &meta, Some(&weights)).unwrap();
        assert!(legacy.signals.iter().all(|signal| signal.plan_band.is_none()));
    }

    #[test]
    fn extended_weights_require_plugins_declaration() {
        let root = unified_root();
        let weights_path = root.join("runs/extended_s42/weights.json");
        let plugins_path = root.join("plugins.json");
        if !weights_path.is_file() || !plugins_path.is_file() {
            return; // 训练产物不在时跳过
        }
        let (weights, plugins, _) = load_weights(weights_path.to_str().unwrap()).unwrap();
        assert!(plugins.is_none(), "训练产物目录里没有 plugins.json");
        let frame = trending_frame(1_700_000_000_000, weights.interval_ms);
        let params = BTreeMap::new();

        // 缺声明：必须报错并点名缺失的证据，而不是按「无证据」静默计算。
        let error =
            evaluate_model("nq-qxqy-1.0.0", &frame, &params, Some(&weights), None).unwrap_err();
        assert!(error.contains("custom.rsi_reversion"), "{error}");

        // 有声明：与统一入口逐值一致。
        let routed = evaluate_model(
            "nq-qxqy-1.0.0",
            &frame,
            &params,
            Some(&weights),
            Some(&plugins_path),
        )
        .unwrap();
        let meta = nq_qxqy::meta::MetaParams::from_map(&params);
        let spec = nanoquant_signals::declarative::DeclarativeSpec::from_json(
            &std::fs::read_to_string(&plugins_path).unwrap(),
        )
        .unwrap();
        let engine =
            nq_qxqy::evidence::EvidenceEngine::with_declarative(meta.clone(), spec).unwrap();
        let expected =
            nq_qxqy::evaluate_frame_with_plugins(&frame, &meta, Some(&weights), &engine).unwrap();
        assert_eq!(routed, expected);
    }

    #[test]
    fn plugins_beside_reads_version_dir_convention() {
        let dir = std::env::temp_dir().join(format!("nq-strategy-plugins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let weights = dir.join("weights.json");
        std::fs::write(&weights, b"{}").unwrap();
        assert!(plugins_beside(&weights).is_none());
        std::fs::write(dir.join("plugins.json"), b"{}").unwrap();
        assert_eq!(plugins_beside(&weights), Some(dir.join("plugins.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_model_version_is_rejected() {
        let frame = trending_frame(1_700_000_000_000, 3_600_000);
        let error =
            evaluate_model("nq-qxqy-1.0.1", &frame, &BTreeMap::new(), None, None).unwrap_err();
        assert!(error.contains("1.0.1"), "{error}");
    }
}
