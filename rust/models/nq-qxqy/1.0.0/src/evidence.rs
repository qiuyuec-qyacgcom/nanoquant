//! 证据层：把 8 因子、14 策略与声明式插件统一成每个标的的具名证据。
//!
//! 因子需要全帧截面上下文，策略与声明式插件只需要单标的输入；这里统一装配，
//! 训练导出与线上推理共用同一份实现，保证证据向量逐位一致。

use std::collections::BTreeMap;

use nanoquant_model_sdk::{Bar, FeatureFrame, SymbolFeatures, MARKET_EXTRAS_KEY};
use nanoquant_signals::declarative::DeclarativeSpec;
use nanoquant_signals::entry_strategies as strategies;
use nanoquant_signals::plugin::{
    EvidencePlugin, PluginInput, PluginOutput, PluginParams, PluginRegistry,
};
use nanoquant_signals::strategy_plugins::StrategyEnsemblePlugin;
use nanoquant_signals::{candle_metrics, CandleSnapshot};

use crate::meta::{MetaParams, FACTOR_ORDER};
use crate::model::{evaluate_factors_with_vol_rank, Context};
use crate::timeframe::{atr_to_24h_scale, bars_for_24h, infer_interval_ms};

/// 单标的证据可用的最大 K 线根数（策略回看上限为 500 根）。
pub const MAX_EVIDENCE_BARS: usize = 600;

/// 内置因子的证据名。
pub fn factor_evidence_name(factor: &str) -> String {
    format!("factor.{factor}")
}

/// 8 个内置因子的证据名，顺序与 `FACTOR_ORDER` 一致。
pub fn factor_evidence_names() -> Vec<String> {
    FACTOR_ORDER
        .iter()
        .map(|name| factor_evidence_name(name))
        .collect()
}

/// 证据引擎：持有插件注册表与因子参数。
pub struct EvidenceEngine {
    registry: PluginRegistry,
    meta: MetaParams,
    plugin_params: PluginParams,
    names: Vec<String>,
}

impl EvidenceEngine {
    fn collect_names(registry: &PluginRegistry) -> Vec<String> {
        let mut names = factor_evidence_names();
        names.extend(registry.outputs());
        names
    }

    /// 内置引擎：8 因子 + 14 策略。
    pub fn builtin(meta: MetaParams) -> Self {
        let mut registry = PluginRegistry::new();
        registry
            .register(Box::new(StrategyEnsemblePlugin))
            .expect("内置策略插件注册");
        let names = Self::collect_names(&registry);
        Self {
            registry,
            meta,
            plugin_params: PluginParams::new(),
            names,
        }
    }

    /// 内置引擎 + 声明式插件。
    pub fn with_declarative(meta: MetaParams, spec: DeclarativeSpec) -> Result<Self, String> {
        let mut engine = Self::builtin(meta);
        for plugin in spec.into_plugins() {
            engine.registry.register(plugin)?;
        }
        engine.names = Self::collect_names(&engine.registry);
        Ok(engine)
    }

    /// 追加一个自定义插件（Rust 实现的快捷入口）。
    pub fn with_plugin(mut self, plugin: Box<dyn EvidencePlugin>) -> Result<Self, String> {
        self.registry.register(plugin)?;
        self.names = Self::collect_names(&self.registry);
        Ok(self)
    }

    pub fn set_plugin_params(&mut self, params: PluginParams) {
        self.plugin_params = params;
    }

    pub fn plugin_params(&self) -> &PluginParams {
        &self.plugin_params
    }

    /// 全部证据名：8 因子在前，随后是注册表顺序。
    pub fn names(&self) -> Vec<String> {
        self.names.clone()
    }

    /// 权重需要的证据名中，本引擎产不出的那些（升序、去重）。
    ///
    /// 统一路径对缺名会按「无证据」继续计算；调用方应在评估前据此报错，
    /// 避免插件声明缺失时静默给出错误信号。权重没有 `evidence` 分支时恒为空。
    pub fn missing_evidence(&self, weights: &crate::weights::Weights) -> Vec<String> {
        let Some(evidence) = weights.evidence.as_ref() else {
            return Vec::new();
        };
        let mut missing: Vec<String> = evidence
            .names
            .iter()
            .filter(|name| !self.names.iter().any(|available| available == *name))
            .cloned()
            .collect();
        missing.sort();
        missing.dedup();
        missing
    }

    /// 对整帧求证据：`标的 → 证据名 → 输出`。未产出的证据不会出现在表里。
    pub fn evaluate_frame(
        &self,
        frame: &FeatureFrame,
    ) -> BTreeMap<String, BTreeMap<String, PluginOutput>> {
        self.evaluate_frame_with_threads(frame, thread_count(frame.symbols.len()))
    }

    pub(crate) fn evaluate_frame_with_threads(
        &self,
        frame: &FeatureFrame,
        threads: usize,
    ) -> BTreeMap<String, BTreeMap<String, PluginOutput>> {
        let mut context = Context::build(&frame.symbols, frame.market.btc_return_24h);
        // 帧内标的数只是本帧实际携带的符号数；真实 universe 以 market.universe_size 为准，
        // 否则训练导出用的单标的帧会让截面因子永远不可用。
        context.universe = context
            .universe
            .max(frame.market.universe_size.max(0) as usize);
        let market_extras = frame.extras.get(MARKET_EXTRAS_KEY).cloned().unwrap_or_default();
        let empty = BTreeMap::new();
        let derived = FrameDerived::build(frame, &context, &market_extras);
        let threads = threads.max(1).min(frame.symbols.len().max(1));
        if threads <= 1 {
            let mut out = BTreeMap::new();
            for symbol in &frame.symbols {
                let (name, map) = self.evaluate_symbol(
                    symbol,
                    frame,
                    &context,
                    &market_extras,
                    &empty,
                    &derived,
                );
                out.insert(name, map);
            }
            return out;
        }
        // 标的之间互不依赖：按线程数并行，结果按标的顺序合并，逐位确定。
        let chunk_size = frame.symbols.len().div_ceil(threads).max(1);
        let engine = &*self;
        let context_ref = &context;
        let market_extras_ref = &market_extras;
        let empty_ref = &empty;
        let derived_ref = &derived;
        let chunks: Vec<Vec<(String, BTreeMap<String, PluginOutput>)>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = frame
                    .symbols
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|symbol| {
                                    engine.evaluate_symbol(
                                        symbol,
                                        frame,
                                        context_ref,
                                        market_extras_ref,
                                        empty_ref,
                                        derived_ref,
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("证据线程异常"))
                    .collect()
            });
        let mut out = BTreeMap::new();
        for chunk in chunks {
            for (symbol, map) in chunk {
                out.insert(symbol, map);
            }
        }
        out
    }

    /// 单标的证据：插件注册表 + 8 因子。
    fn evaluate_symbol(
        &self,
        symbol: &SymbolFeatures,
        frame: &FeatureFrame,
        context: &Context,
        market_extras: &BTreeMap<String, f64>,
        empty: &BTreeMap<String, f64>,
        derived: &FrameDerived,
    ) -> (String, BTreeMap<String, PluginOutput>) {
        let candles = to_snapshots(&symbol.candles_1h, MAX_EVIDENCE_BARS);
        let candles_4h = to_snapshots(&symbol.candles_4h, MAX_EVIDENCE_BARS);
        let extras = frame.extras.get(&symbol.symbol).unwrap_or(&empty);
        let footprint: Vec<nanoquant_signals::FootprintLevel> = frame
            .footprints
            .get(&symbol.symbol)
            .map(|levels| {
                levels
                    .iter()
                    .map(|level| nanoquant_signals::FootprintLevel {
                        price: level.price,
                        buy_usd: level.buy_usd,
                        sell_usd: level.sell_usd,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let input = build_input(
            symbol,
            frame,
            &candles,
            &candles_4h,
            &footprint,
            extras,
            &market_extras,
            &context,
            &derived,
        );
        let mut map: BTreeMap<String, PluginOutput> = BTreeMap::new();
        for (name, output) in self.registry.evaluate(&input, &self.plugin_params) {
            map.insert(name, output);
        }
        let vol_rank_override = extras
            .get("vol_rank")
            .copied()
            .filter(|value| value.is_finite());
        for factor in evaluate_factors_with_vol_rank(symbol, context, &self.meta, vol_rank_override) {
            map.insert(
                factor_evidence_name(factor.name),
                PluginOutput::new(factor.score, factor.weight, "内置因子")
                    .with_features(vec![("weight".to_string(), factor.weight)]),
            );
        }
        (symbol.symbol.clone(), map)
    }
}

/// 并行线程数：默认按可用核数，上限为标的数；`NQ_MODEL_THREADS` 可覆盖（基准测试用）。
pub(crate) fn thread_count(symbols: usize) -> usize {
    static CONFIGURED: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let configured = *CONFIGURED.get_or_init(|| {
        std::env::var("NQ_MODEL_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
    });
    configured
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(1)
        })
        .clamp(1, symbols.max(1))
}

/// 帧级派生量：市场广度与 risk_on/risk_off 状态。
struct FrameDerived {
    breadth_pct: Option<f64>,
    market_regime: &'static str,
}

impl FrameDerived {
    fn build(
        frame: &FeatureFrame,
        context: &Context,
        market_extras: &BTreeMap<String, f64>,
    ) -> Self {
        let btc = frame.market.btc_return_24h;
        let breadth_pct = market_extras
            .get("breadth_pct")
            .copied()
            .filter(|value| value.is_finite())
            .or_else(|| {
                let btc = btc?;
                let total = context.returns_24h.len();
                (total > 0).then(|| {
                    context
                        .returns_24h
                        .values()
                        .filter(|value| **value > btc)
                        .count() as f64
                        / total as f64
                })
            });
        let market_regime = match (btc, breadth_pct) {
            (Some(btc), Some(breadth)) if btc > 2.0 && breadth > 0.6 => "risk_on",
            (Some(btc), Some(breadth)) if btc < -2.0 && breadth < 0.4 => "risk_off",
            _ => "neutral",
        };
        Self {
            breadth_pct,
            market_regime,
        }
    }
}

fn to_snapshots(bars: &[Bar], limit: usize) -> Vec<CandleSnapshot> {
    let start = bars.len().saturating_sub(limit);
    bars[start..]
        .iter()
        .map(|bar| CandleSnapshot {
            close_time: bar.close_time,
            open: bar.open,
            high: bar.high,
            low: bar.low,
            close: bar.close,
            volume: bar.volume,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_input<'a>(
    symbol: &'a SymbolFeatures,
    frame: &'a FeatureFrame,
    candles: &'a [CandleSnapshot],
    candles_4h: &'a [CandleSnapshot],
    footprint: &'a [nanoquant_signals::FootprintLevel],
    extras: &'a BTreeMap<String, f64>,
    market_extras: &'a BTreeMap<String, f64>,
    context: &Context,
    derived: &FrameDerived,
) -> PluginInput<'a> {
    let interval_ms = infer_interval_ms(&symbol.candles_1h);
    let (atr_pct, vol_ratio) = candle_metrics(candles, 14).unwrap_or((0.0, 0.0));
    let bars_24h = bars_for_24h(interval_ms);
    let count = candles.len();
    let (range_pos_24h, prior_24h_trend_pct, return_24h_pct) = if count > bars_24h + 1 {
        let window = &candles[count - bars_24h - 1..];
        let high = window
            .iter()
            .map(|candle| candle.high)
            .fold(f64::MIN, f64::max);
        let low = window
            .iter()
            .map(|candle| candle.low)
            .fold(f64::MAX, f64::min);
        let last = candles[count - 1].close;
        let previous = candles[count - 2].close;
        let base = candles[count - 1 - bars_24h].close;
        let prior_base = candles[count - 2 - bars_24h].close;
        let range_pos = if high > low {
            ((last - low) / (high - low)).clamp(0.0, 1.0)
        } else {
            0.5
        };
        let return_24h = (base > 0.0).then(|| (last / base - 1.0) * 100.0);
        let prior_trend = if prior_base > 0.0 {
            (previous / prior_base - 1.0) * 100.0
        } else {
            0.0
        };
        (range_pos, prior_trend, return_24h)
    } else {
        (0.5, 0.0, None)
    };
    let atr_pct_24h = context
        .atr_24h
        .get(&symbol.symbol)
        .copied()
        .or_else(|| (atr_pct > 0.0).then(|| atr_pct * atr_to_24h_scale(interval_ms)));
    let vol_rank = extras
        .get("vol_rank")
        .copied()
        .filter(|value| value.is_finite())
        .or_else(|| context.vol_rank.get(&symbol.symbol).copied());
    let mut input = PluginInput::new(
        &symbol.symbol,
        candles,
        candles_4h,
        interval_ms as f64 / 3_600_000.0,
        frame.as_of / 1000,
    );
    input.atr_pct = atr_pct;
    input.vol_ratio = vol_ratio;
    input.range_pos_24h = range_pos_24h;
    input.prior_24h_trend_pct = prior_24h_trend_pct;
    input.return_24h_pct = return_24h_pct;
    input.atr_pct_24h = atr_pct_24h;
    input.btc_return_24h = frame.market.btc_return_24h;
    input.breadth_pct = derived.breadth_pct;
    input.universe_size = frame
        .symbols
        .len()
        .max(frame.market.universe_size.max(0) as usize);
    input.vol_rank = vol_rank;
    input.cross_section_rank = symbol.cross_section_rank;
    input.cross_section_zscore = symbol.cross_section_zscore;
    input.funding_rate = symbol.funding_rate;
    input.funding_percentile = symbol.funding_percentile;
    input.oi_change_pct = symbol.oi_change_pct;
    input.quote_volume_24h = symbol.quote_volume_24h;
    input.spread_bps = symbol.spread_bps;
    input.book_imbalance = symbol.book_imbalance;
    input.taker_delta = symbol.taker_buy_sell_delta;
    input.cvd_usd = symbol.cvd_usd;
    input.depth_usd = symbol.depth_usd;
    input.listing_age_days = symbol.listing_age_days.map(|days| days as f64);
    input.atr_percentile = strategies::atr_percentile(candles, 14, 100);
    input.bb_width_percentile = strategies::bb_width_percentile(candles, 20, 100);
    input.market_regime = derived.market_regime;
    input.extras = extras;
    input.market_extras = market_extras;
    input.footprint = footprint;
    input
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanoquant_model_sdk::MarketContext;
    use nanoquant_signals::plugin::{PluginInput, PluginKind};

    fn symbol(name: &str, prices: &[f64]) -> SymbolFeatures {
        SymbolFeatures {
            symbol: name.to_string(),
            candles_1h: prices
                .iter()
                .enumerate()
                .map(|(index, price)| Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: *price,
                    high: price * 1.002,
                    low: price * 0.998,
                    close: *price,
                    volume: 100.0 + index as f64,
                })
                .collect(),
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: Some(0.0001),
            funding_percentile: Some(0.5),
            open_interest: None,
            oi_change_pct: Some(1.0),
            book_imbalance: Some(0.3),
            taker_buy_sell_delta: Some(0.2),
            cvd_usd: Some(1_000_000.0),
            spread_bps: Some(2.0),
            depth_usd: Some(500_000.0),
            quote_volume_24h: Some(1e8),
            listing_age_days: Some(365),
            cross_section_rank: Some(0.8),
            cross_section_zscore: Some(0.6),
        }
    }

    fn frame(symbols: Vec<SymbolFeatures>) -> FeatureFrame {
        let as_of = symbols
            .first()
            .and_then(|symbol| symbol.candles_1h.last().map(|bar| bar.close_time))
            .unwrap_or(0);
        FeatureFrame {
            footprints: Default::default(),
            as_of,
            mode: "replay".into(),
            symbols,
            market: MarketContext {
                regime: "unknown".into(),
                btc_return_24h: Some(1.0),
                universe_size: 2,
                median_spread_bps: Some(2.0),
            },
            extras: BTreeMap::new(),
        }
    }

    fn uptrend() -> Vec<f64> {
        (0..200).map(|index| 100.0 * 1.003f64.powi(index)).collect()
    }

    #[test]
    fn builtin_engine_exposes_factors_and_strategies() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let names = engine.names();
        assert_eq!(names.len(), 8 + 14);
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        assert_eq!(names[0], "factor.trend");
        assert!(names.contains(&"strategy.tsmom".to_string()));
    }

    #[test]
    fn uptrend_frame_produces_long_evidence() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let frame = frame(vec![
            symbol("BTCUSDT", &uptrend()),
            symbol("ETHUSDT", &uptrend()),
        ]);
        let evidence = engine.evaluate_frame(&frame);
        let btc = evidence.get("BTCUSDT").expect("BTC 证据");
        let tsmom = btc.get("strategy.tsmom").expect("tsmom 证据");
        assert!(tsmom.has_opinion(), "{tsmom:?}");
        assert!(tsmom.score > 0.0);
        let trend = btc.get("factor.trend").expect("trend 因子");
        assert!(trend.available);
        assert!(trend.score > 0.0, "{trend:?}");
        assert!(trend.confidence > 0.0);
    }

    #[test]
    fn extras_enable_flow_and_news_evidence() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let mut sym = symbol("BTCUSDT", &uptrend());
        // 最后一根改成阳线，满足新闻策略的价格确认。
        let last = sym.candles_1h.last_mut().unwrap();
        last.open = last.close * 0.99;
        sym.book_imbalance = Some(0.6);
        sym.cvd_usd = Some(5e6);
        let mut frame = frame(vec![sym]);
        frame.extras.insert(
            "BTCUSDT".into(),
            BTreeMap::from([
                ("taker_delta_usd".to_string(), 50.0),
                ("news_score".to_string(), 0.8),
                ("news_importance".to_string(), 3.0),
                ("news_count".to_string(), 1.0),
            ]),
        );
        let evidence = engine.evaluate_frame(&frame);
        let btc = evidence.get("BTCUSDT").expect("BTC 证据");
        let order_flow = btc.get("strategy.order_flow").expect("order_flow 证据");
        assert!(order_flow.has_opinion() && order_flow.score > 0.0, "{order_flow:?}");
        let news = btc.get("strategy.news_event").expect("news_event 证据");
        assert!(news.has_opinion() && news.score > 0.0, "{news:?}");
    }

    #[test]
    fn footprints_reach_order_flow_evidence() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let base = {
            let mut sym = symbol("BTCUSDT", &uptrend());
            sym.book_imbalance = Some(0.6);
            sym.cvd_usd = Some(5e6);
            let mut frame = frame(vec![sym]);
            frame.extras.insert(
                "BTCUSDT".into(),
                BTreeMap::from([("taker_delta_usd".to_string(), 50.0)]),
            );
            frame
        };
        let score = |frame: &nanoquant_model_sdk::FeatureFrame| {
            engine
                .evaluate_frame(frame)
                .get("BTCUSDT")
                .and_then(|map| map.get("strategy.order_flow"))
                .map(|output| output.score)
                .expect("order_flow 证据")
        };
        let mut with_buy_footprint = base.clone();
        with_buy_footprint.footprints.insert(
            "BTCUSDT".into(),
            vec![nanoquant_model_sdk::FootprintLevel {
                price: 100.0,
                buy_usd: 9e5,
                sell_usd: 1e5,
            }],
        );
        let mut with_sell_footprint = base.clone();
        with_sell_footprint.footprints.insert(
            "BTCUSDT".into(),
            vec![nanoquant_model_sdk::FootprintLevel {
                price: 100.0,
                buy_usd: 1e5,
                sell_usd: 9e5,
            }],
        );
        let plain = score(&base);
        let supportive = score(&with_buy_footprint);
        let opposing = score(&with_sell_footprint);
        assert!(supportive > plain && plain > opposing, "{supportive} {plain} {opposing}");
    }

    #[test]
    fn short_history_produces_no_factor_evidence() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let frame = frame(vec![symbol("BTCUSDT", &[100.0, 101.0, 102.0])]);
        let evidence = engine.evaluate_frame(&frame);
        let btc = evidence.get("BTCUSDT").expect("BTC 证据");
        // 需要 K 线历史的因子不产出证据；只依赖盘口/资金费的因子仍可能产出。
        for name in ["factor.trend", "factor.mean_reversion", "factor.breakout", "factor.reversal", "factor.volume_vol"] {
            assert!(!btc.contains_key(name), "{name} 不应有证据");
        }
        // 14 条策略证据仍然存在，但全部无观点。
        let strategies = btc
            .iter()
            .filter(|(name, _)| name.starts_with("strategy."))
            .count();
        assert_eq!(strategies, 14);
        assert!(btc
            .iter()
            .filter(|(name, _)| name.starts_with("strategy."))
            .all(|(_, output)| !output.has_opinion()));
    }

    #[test]
    fn declarative_plugins_are_appended() {
        let spec = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[{"name":"custom.always_long","kind":"factor",
                "mode":"linear","bias":0.7}]}"#,
        )
        .unwrap();
        let engine = EvidenceEngine::with_declarative(MetaParams::default(), spec).unwrap();
        assert!(engine.names().contains(&"custom.always_long".to_string()));
        let frame = frame(vec![symbol("BTCUSDT", &uptrend())]);
        let evidence = engine.evaluate_frame(&frame);
        let custom = evidence
            .get("BTCUSDT")
            .and_then(|map| map.get("custom.always_long"))
            .expect("声明式证据");
        assert!((custom.score - 0.7).abs() < 1e-9);
    }

    struct CollidingPlugin;

    impl EvidencePlugin for CollidingPlugin {
        fn name(&self) -> String {
            "colliding".to_string()
        }
        fn kind(&self) -> PluginKind {
            PluginKind::Factor
        }
        fn family(&self) -> String {
            "test".to_string()
        }
        fn outputs(&self) -> Vec<String> {
            vec!["strategy.tsmom".to_string()]
        }
        fn evaluate_many(
            &self,
            _input: &PluginInput<'_>,
            _params: &PluginParams,
        ) -> Vec<(String, PluginOutput)> {
            vec![("strategy.tsmom".to_string(), PluginOutput::neutral("x"))]
        }
    }

    #[test]
    fn duplicate_declarative_name_is_rejected() {
        let error = DeclarativeSpec::from_json(
            r#"{"api_version":1,"plugins":[
                {"name":"custom.x","kind":"factor","mode":"linear","bias":0.5},
                {"name":"custom.x","kind":"factor","mode":"linear","bias":0.5}]}"#,
        )
        .unwrap_err();
        assert!(error.contains("重复"), "{error}");
    }

    #[test]
    fn plugin_colliding_with_builtin_evidence_is_rejected() {
        let error = match EvidenceEngine::builtin(MetaParams::default()).with_plugin(Box::new(CollidingPlugin)) {
            Ok(_) => panic!("与内置证据同名必须被拒绝"),
            Err(error) => error,
        };
        assert!(error.contains("重复"), "{error}");
    }

    #[test]
    fn extras_override_derived_inputs() {
        let engine = EvidenceEngine::builtin(MetaParams::default());
        let mut frame = frame(vec![symbol("BTCUSDT", &uptrend())]);
        frame
            .extras
            .entry("BTCUSDT".into())
            .or_default()
            .insert("vol_rank".into(), 0.9);
        frame
            .extras
            .entry(MARKET_EXTRAS_KEY.into())
            .or_default()
            .insert("breadth_pct".into(), 0.8);
        // 不应 panic，且证据仍可产出。
        let evidence = engine.evaluate_frame(&frame);
        assert!(evidence.contains_key("BTCUSDT"));
    }
}
