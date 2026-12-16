//! 内置策略证据插件：把 `entry_strategies` 的 10 个规则策略包装成模型证据。
//!
//! 模型内部不再让策略互相竞争，而是把每个策略当成一条带置信度的证据；
//! 哪些证据在当前市场状态下可信，由模型的思考层（注意力门控与自检）决定。
//!
//! `nq_qxqy`（模型自身）与 `composite_factor`（8 因子的加权合成）不进入证据向量：
//! 前者与模型输出循环依赖，后者的信息已经由 8 个因子证据逐条提供。
//! Flow 族（原 OrderFlow / FlowAbsorption / QuarterHour）已降级为执行与风控输入，不再产出开仓证据；
//! 原 LiquidationReversal 已降级为清算级联风控开关，同样不再产出开仓证据。

use serde_json::{json, Map, Value};

use crate::entry_strategies::{
    self, EnsembleConfig, FlowInput, LiquidationClusterInput, LiquidationInput, MacroInput,
    MarketContextInput, MarketRegime, NewsInput, StrategyInput, StrategyKind, StrategySignal,
    WallInput,
};
use crate::plugin::{
    flatten_features, EvidencePlugin, PluginInput, PluginKind, PluginOutput, PluginParams,
};

/// 进入模型证据向量的规则策略。
pub const EVIDENCE_STRATEGIES: [StrategyKind; 10] = [
    StrategyKind::Trend,
    StrategyKind::Tsmom,
    StrategyKind::RegimeSwitch,
    StrategyKind::VolatilityBreakout,
    StrategyKind::TrendPullback,
    StrategyKind::Breakout,
    StrategyKind::MeanReversion,
    StrategyKind::CrossSection,
    StrategyKind::CarryFunding,
    StrategyKind::NewsEvent,
];

/// 标的级扩展键：`PluginInput::extras` 中由主进程写入、策略读取的键。
///
/// 主进程侧写入实现见 `rust/nanoquant/src/signal_model/extras.rs`；两边的键名必须一致。
pub const SYMBOL_EXTRA_KEYS: [&str; 28] = [
    "vpin",
    "taker_delta_usd",
    "oi_change_4h_pct",
    "news_score",
    "news_importance",
    "news_count",
    "liq_long_usd_5m",
    "liq_short_usd_5m",
    "liq_long_usd_15m",
    "liq_short_usd_15m",
    "liq_count_15m",
    "liq_last_ts_ms",
    "liq_cluster_above_pct",
    "liq_cluster_above_usd",
    "liq_cluster_below_pct",
    "liq_cluster_below_usd",
    "bid_wall_usd",
    "bid_wall_distance_pct",
    "bid_wall_ratio",
    "ask_wall_usd",
    "ask_wall_distance_pct",
    "ask_wall_ratio",
    "btc_correlation",
    "global_long_short_ratio",
    "taker_buy_sell_ratio",
    "taker_buy_sell_ratio_fast",
    "basis_pct",
    "vol_rank",
];

/// 市场级扩展键：`PluginInput::market_extras` 中由主进程写入、策略读取的键。
pub const MARKET_EXTRA_KEYS: [&str; 9] = [
    "liquidation_ready",
    "fear_greed",
    "stablecoin_change_7d_pct",
    "btc_mvrv",
    "dxy_change_5d_pct",
    "us10y_change_bp",
    "vix",
    "average_correlation",
    "breadth_pct",
];

/// 策略证据名。
pub fn evidence_name(kind: StrategyKind) -> String {
    format!("strategy.{}", kind.name())
}

/// 10 个策略证据名，按 `EVIDENCE_STRATEGIES` 顺序。
pub fn evidence_names() -> Vec<String> {
    EVIDENCE_STRATEGIES
        .iter()
        .map(|kind| evidence_name(*kind))
        .collect()
}

/// 内置策略插件：一次评估全部规则策略，产出 10 条具名证据。
pub struct StrategyEnsemblePlugin;

impl EvidencePlugin for StrategyEnsemblePlugin {
    fn name(&self) -> String {
        "strategy_ensemble".to_string()
    }

    fn kind(&self) -> PluginKind {
        PluginKind::Strategy
    }

    fn family(&self) -> String {
        "combined".to_string()
    }

    fn outputs(&self) -> Vec<String> {
        evidence_names()
    }

    fn evaluate_many(
        &self,
        input: &PluginInput<'_>,
        params: &PluginParams,
    ) -> Vec<(String, PluginOutput)> {
        let cfg = cached_config(params);
        let strategy_input = to_strategy_input(input);
        let signals = entry_strategies::evaluate(&strategy_input, &cfg);
        let mut by_kind: [Option<&StrategySignal>; StrategyKind::ALL.len()] =
            [None; StrategyKind::ALL.len()];
        for signal in &signals {
            by_kind[signal.strategy.slot()] = Some(signal);
        }
        let names = evidence_names_cached();
        EVIDENCE_STRATEGIES
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let output = by_kind[kind.slot()]
                    .map(to_output)
                    .unwrap_or_else(|| PluginOutput::neutral("未触发"));
                (names[index].clone(), output)
            })
            .collect()
    }
}

fn evidence_names_cached() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(evidence_names)
}

/// 策略证据配置只依赖插件参数：按参数缓存，避免每个标的每轮重新解析配置 JSON。
type StrategyConfigCache =
    std::sync::Mutex<Option<(PluginParams, std::sync::Arc<EnsembleConfig>)>>;

fn cached_config(params: &PluginParams) -> std::sync::Arc<EnsembleConfig> {
    static CACHE: std::sync::OnceLock<StrategyConfigCache> = std::sync::OnceLock::new();
    let mut guard = CACHE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_params, cfg)) = guard.as_ref() {
        if cached_params == params {
            return std::sync::Arc::clone(cfg);
        }
    }
    let cfg = std::sync::Arc::new(config_from_params(params));
    *guard = Some((params.clone(), std::sync::Arc::clone(&cfg)));
    cfg
}

fn to_output(signal: &StrategySignal) -> PluginOutput {
    let sign = if signal.side == "short" { -1.0 } else { 1.0 };
    PluginOutput::new(sign * signal.score, signal.score, signal.reason.clone())
        .with_features(flatten_features(&signal.features))
}

/// 证据口径的策略配置：全部策略开启、不设最低分（是否采信由模型决定）。
///
/// 参数键：`strategy.<策略名>.<参数>` 覆盖单个策略阈值；`ensemble.<参数>` 覆盖根节点参数。
pub fn config_from_params(params: &PluginParams) -> EnsembleConfig {
    let mut cfg = EnsembleConfig::from_strategy(&json!({
        "ensemble": {"enabled": true, "min_score": 0.0}
    }));
    for (kind, strategy_cfg) in cfg.strategies.iter_mut() {
        let prefix = format!("strategy.{}.", kind.name());
        let mut map = Map::new();
        for (key, value) in params {
            if let Some(rest) = key.strip_prefix(&prefix) {
                map.insert(rest.to_string(), json!(value));
            }
        }
        if !map.is_empty() {
            strategy_cfg.params = Value::Object(map);
        }
        strategy_cfg.enabled = true;
    }
    let mut root = cfg.params.as_object().cloned().unwrap_or_default();
    for (key, value) in params {
        if let Some(rest) = key.strip_prefix("ensemble.") {
            root.insert(rest.to_string(), json!(value));
        }
    }
    cfg.params = Value::Object(root);
    cfg
}

/// 把插件输入映射成策略输入；缺失项一律保持 `None`，由策略自行降级。
pub fn to_strategy_input<'a>(input: &'a PluginInput<'a>) -> StrategyInput<'a> {
    let extra = |key: &str| {
        input
            .extras
            .get(key)
            .copied()
            .filter(|value| value.is_finite())
    };
    let market = |key: &str| {
        input
            .market_extras
            .get(key)
            .copied()
            .filter(|value| value.is_finite())
    };
    let liquidation_ready = market("liquidation_ready").is_some_and(|value| value > 0.5);
    let liquidation_keys = [
        "liq_long_usd_5m",
        "liq_short_usd_5m",
        "liq_long_usd_15m",
        "liq_short_usd_15m",
    ];
    // 清算金额是标的级数据（每个标的各自的强平流）；`liquidation_ready` 是全局开关。
    let liquidation = if liquidation_ready && liquidation_keys.iter().any(|key| extra(key).is_some())
    {
        Some(LiquidationInput {
            long_usd_5m: extra("liq_long_usd_5m").unwrap_or(0.0),
            short_usd_5m: extra("liq_short_usd_5m").unwrap_or(0.0),
            long_usd_15m: extra("liq_long_usd_15m").unwrap_or(0.0),
            short_usd_15m: extra("liq_short_usd_15m").unwrap_or(0.0),
            count_15m: extra("liq_count_15m").unwrap_or(0.0).max(0.0) as usize,
            last_ts_ms: extra("liq_last_ts_ms").unwrap_or(0.0) as i64,
        })
    } else {
        None
    };
    // 散户多空比、主动买卖比与基差按标的给出；缺省时回退到市场级同名键。
    let context_value = |key: &str| extra(key).or_else(|| market(key));
    let wall = |prefix: &str| WallInput {
        usd: extra(&format!("{prefix}_usd")),
        distance_pct: extra(&format!("{prefix}_distance_pct")),
        ratio: extra(&format!("{prefix}_ratio")),
    };
    let news = extra("news_score").map(|score| NewsInput {
        side: if score >= 0.0 { "long" } else { "short" },
        score: score.abs(),
        title: String::new(),
        importance: extra("news_importance").unwrap_or(0.0) as i64,
        count: extra("news_count").unwrap_or(0.0).max(0.0) as usize,
    });
    StrategyInput {
        candles: input.candles,
        candles_4h: input.candles_4h,
        atr_pct: input.atr_pct,
        vol_ratio: input.vol_ratio,
        spread_bps: input.spread_bps.unwrap_or(0.0),
        quote_volume: input.quote_volume_24h.unwrap_or(0.0),
        oi_change_pct: input.oi_change_pct.unwrap_or(0.0),
        oi_change_4h_pct: extra("oi_change_4h_pct"),
        range_pos_24h: input.range_pos_24h,
        prior_24h_trend_pct: input.prior_24h_trend_pct,
        return_24h_pct: input.return_24h_pct,
        atr_pct_24h: input.atr_pct_24h,
        btc_return_24h: input.btc_return_24h,
        cross_section_rank: input.cross_section_rank,
        cross_section_zscore: input.cross_section_zscore,
        reversal_zscore: extra("cross_section_reversal_zscore"),
        slow_momentum_zscore: extra("cross_section_momentum_zscore"),
        universe_size: input.universe_size,
        vol_rank: input.vol_rank,
        funding_rate: input.funding_rate,
        funding_percentile: input.funding_percentile,
        funding_cross_rank: extra("funding_cross_rank"),
        interval_hours: input.interval_hours,
        now_sec: input.now_sec,
        atr_percentile: input.atr_percentile,
        bb_width_percentile: input.bb_width_percentile,
        breadth_pct: input.breadth_pct,
        market_regime: MarketRegime::from_name(input.market_regime).unwrap_or(MarketRegime::Neutral),
        flow: FlowInput {
            imbalance: input.book_imbalance,
            taker_delta: extra("taker_delta_usd"),
            cvd_usd: input.cvd_usd,
            vpin: extra("vpin"),
            // footprint 由帧的可选 `footprints` 字段承载；缺失时为空数组。
            footprint: input.footprint.to_vec(),
        },
        news,
        model_signal: None,
        context: MarketContextInput {
            fear_greed: market("fear_greed"),
            global_long_short_ratio: context_value("global_long_short_ratio"),
            taker_buy_sell_ratio: context_value("taker_buy_sell_ratio"),
            taker_buy_sell_ratio_fast: context_value("taker_buy_sell_ratio_fast"),
            basis_pct: context_value("basis_pct"),
            liquidation_ready,
            liquidation,
            liquidation_cluster: LiquidationClusterInput {
                above_pct: extra("liq_cluster_above_pct"),
                below_pct: extra("liq_cluster_below_pct"),
                above_usd: extra("liq_cluster_above_usd"),
                below_usd: extra("liq_cluster_below_usd"),
            },
            bid_wall: wall("bid_wall"),
            ask_wall: wall("ask_wall"),
            macro_context: MacroInput {
                stablecoin_change_7d_pct: market("stablecoin_change_7d_pct"),
                btc_mvrv: market("btc_mvrv"),
                dxy_change_5d_pct: market("dxy_change_5d_pct"),
                us10y_change_bp: market("us10y_change_bp"),
                vix: market("vix"),
            },
            average_correlation: market("average_correlation"),
            btc_correlation: extra("btc_correlation"),
        },
        factor_signals: &[],
        closing: entry_strategies::closes(input.candles),
        emit_market_context: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CandleSnapshot;
    use std::collections::BTreeMap;

    fn candles(prices: &[f64]) -> Vec<CandleSnapshot> {
        prices
            .iter()
            .enumerate()
            .map(|(index, price)| CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open: if index == 0 { *price } else { prices[index - 1] },
                high: price * 1.003,
                low: price * 0.997,
                close: *price,
                volume: 100.0,
            })
            .collect()
    }

    fn uptrend() -> Vec<CandleSnapshot> {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.01f64.powi(index)).collect();
        candles(&prices)
    }

    #[test]
    fn every_strategy_emits_one_evidence() {
        let bars = uptrend();
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
        let outputs = StrategyEnsemblePlugin.evaluate_many(&input, &PluginParams::new());
        assert_eq!(outputs.len(), EVIDENCE_STRATEGIES.len());
        let mut names: Vec<String> = outputs.iter().map(|(name, _)| name.clone()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), EVIDENCE_STRATEGIES.len());
        for (name, output) in &outputs {
            assert!(name.starts_with("strategy."), "{name}");
            assert!(output.available, "{name} 应可用");
            assert!((-1.0..=1.0).contains(&output.score));
            assert!((0.0..=1.0).contains(&output.confidence));
        }
    }

    #[test]
    fn uptrend_gives_long_opinion_from_tsmom() {
        let bars = uptrend();
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
        let outputs = StrategyEnsemblePlugin.evaluate_many(&input, &PluginParams::new());
        let tsmom = outputs
            .iter()
            .find(|(name, _)| name == "strategy.tsmom")
            .map(|(_, output)| output)
            .expect("tsmom 证据");
        assert!(tsmom.has_opinion());
        assert!(tsmom.score > 0.0, "{tsmom:?}");
    }

    #[test]
    fn params_override_strategy_thresholds() {
        let bars = uptrend();
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
        let mut params = PluginParams::new();
        // 把 tsmom 的最低分抬到不可能达到，证据应变为无观点。
        params.insert("strategy.tsmom.signal_min_score".to_string(), 10.0);
        let outputs = StrategyEnsemblePlugin.evaluate_many(&input, &params);
        let tsmom = outputs
            .iter()
            .find(|(name, _)| name == "strategy.tsmom")
            .map(|(_, output)| output)
            .expect("tsmom 证据");
        assert!(!tsmom.has_opinion(), "{tsmom:?}");
    }

    #[test]
    fn extras_map_to_strategy_inputs_per_symbol() {
        let bars = uptrend();
        let mut input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
        let mut extras = BTreeMap::new();
        extras.insert("vpin".to_string(), 0.4);
        extras.insert("taker_delta_usd".to_string(), 35.0);
        extras.insert("news_score".to_string(), -0.7);
        extras.insert("news_importance".to_string(), 3.0);
        extras.insert("news_count".to_string(), 2.0);
        extras.insert("liq_long_usd_5m".to_string(), 5e6);
        extras.insert("liq_short_usd_5m".to_string(), 1e5);
        extras.insert("liq_count_15m".to_string(), 7.0);
        extras.insert("liq_last_ts_ms".to_string(), 1_699_999_000.0);
        extras.insert("bid_wall_usd".to_string(), 2e5);
        extras.insert("bid_wall_distance_pct".to_string(), 0.3);
        extras.insert("bid_wall_ratio".to_string(), 6.0);
        extras.insert("basis_pct".to_string(), -0.3);
        extras.insert("btc_correlation".to_string(), 0.8);
        let mut market = BTreeMap::new();
        market.insert("liquidation_ready".to_string(), 1.0);
        market.insert("fear_greed".to_string(), 55.0);
        market.insert("taker_buy_sell_ratio".to_string(), 1.2);
        market.insert("vix".to_string(), 18.0);
        input.extras = &extras;
        input.market_extras = &market;

        let strategy_input = to_strategy_input(&input);
        assert_eq!(strategy_input.flow.vpin, Some(0.4));
        assert_eq!(strategy_input.flow.taker_delta, Some(35.0));
        let news = strategy_input.news.expect("新闻输入");
        assert_eq!(news.side, "short");
        assert!((news.score - 0.7).abs() < 1e-9);
        assert_eq!(news.importance, 3);
        assert_eq!(news.count, 2);
        assert!(strategy_input.context.liquidation_ready);
        let liquidation = strategy_input.context.liquidation.expect("清算输入");
        assert_eq!(liquidation.long_usd_5m, 5e6);
        assert_eq!(liquidation.count_15m, 7);
        assert_eq!(strategy_input.context.bid_wall.usd, Some(2e5));
        assert_eq!(strategy_input.context.basis_pct, Some(-0.3));
        assert_eq!(strategy_input.context.btc_correlation, Some(0.8));
        assert_eq!(strategy_input.context.fear_greed, Some(55.0));
        // 标的级缺省时回退到市场级。
        assert_eq!(strategy_input.context.taker_buy_sell_ratio, Some(1.2));
        assert_eq!(strategy_input.context.macro_context.vix, Some(18.0));
    }

    #[test]
    fn footprint_feeds_flow_pressure_and_flow_entry_strategies_are_removed() {
        let bars = uptrend();
        let extra = BTreeMap::new();
        let pressure = |levels: &[crate::FootprintLevel]| {
            let mut input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
            input.book_imbalance = Some(0.2);
            input.cvd_usd = None;
            input.quote_volume_24h = Some(1e8);
            input.extras = &extra;
            input.footprint = levels;
            let strategy_input = to_strategy_input(&input);
            assert_eq!(strategy_input.flow.footprint.len(), levels.len());
            entry_strategies::flow_pressure(&strategy_input.flow, 1e8).expect("应有流压力")
        };
        let buy_heavy = [crate::FootprintLevel {
            price: 100.0,
            buy_usd: 9e5,
            sell_usd: 1e5,
        }];
        let sell_heavy = [crate::FootprintLevel {
            price: 100.0,
            buy_usd: 1e5,
            sell_usd: 9e5,
        }];
        let base = pressure(&[]);
        let supportive = pressure(&buy_heavy);
        let opposing = pressure(&sell_heavy);
        assert!(supportive > base && base > opposing, "{supportive} {base} {opposing}");
        // Flow 族已从开仓信号降级，模型证据里不再出现 order_flow / flow_absorption / quarter_hour。
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 1_699_999_200);
        let names: Vec<String> = StrategyEnsemblePlugin
            .evaluate_many(&input, &PluginParams::new())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        for removed in ["strategy.order_flow", "strategy.flow_absorption", "strategy.quarter_hour"] {
            assert!(!names.iter().any(|name| name == removed), "{removed}");
        }
    }

    #[test]
    fn liquidation_needs_ready_flag_and_symbol_amounts() {
        let bars = uptrend();
        let mut input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let mut extras = BTreeMap::new();
        extras.insert("liq_long_usd_5m".to_string(), 5e6);
        input.extras = &extras;
        // 未连接清算流：有金额也不使用。
        assert!(to_strategy_input(&input).context.liquidation.is_none());
        let mut market = BTreeMap::new();
        market.insert("liquidation_ready".to_string(), 1.0);
        input.market_extras = &market;
        assert!(to_strategy_input(&input).context.liquidation.is_some());
        // 市场级金额不会泄漏到标的。
        let mut market_only = BTreeMap::new();
        market_only.insert("liquidation_ready".to_string(), 1.0);
        market_only.insert("liq_long_usd_5m".to_string(), 9e9);
        let empty = BTreeMap::new();
        input.extras = &empty;
        input.market_extras = &market_only;
        assert!(to_strategy_input(&input).context.liquidation.is_none());
    }

    #[test]
    fn extra_key_lists_are_unique_and_match_readers() {
        let mut seen = std::collections::HashSet::new();
        for key in SYMBOL_EXTRA_KEYS.iter().chain(MARKET_EXTRA_KEYS.iter()) {
            assert!(seen.insert(*key), "重复键 {key}");
        }
        assert_eq!(SYMBOL_EXTRA_KEYS.len(), 28);
        assert_eq!(MARKET_EXTRA_KEYS.len(), 9);
    }

    #[test]
    fn short_history_is_neutral_not_panicking() {
        let bars = candles(&[100.0, 101.0, 102.0]);
        let input = PluginInput::new("BTCUSDT", &bars, &[], 1.0, 0);
        let outputs = StrategyEnsemblePlugin.evaluate_many(&input, &PluginParams::new());
        assert_eq!(outputs.len(), EVIDENCE_STRATEGIES.len());
        assert!(outputs.iter().all(|(_, output)| !output.has_opinion()));
    }
}
