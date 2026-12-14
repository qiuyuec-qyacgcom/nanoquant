//! 帧扩展输入（`FeatureFrame::extras`）组装：订单流、新闻、清算、宏观与盘口墙。
//!
//! 键名与 `nanoquant_signals::strategy_plugins::{SYMBOL_EXTRA_KEYS, MARKET_EXTRA_KEYS}` 一致；
//! 模型侧的策略插件按这些键取数，缺失键按 `None` 处理，不会被当作 0。
//!
//! 实盘采集与 `runtime` 多策略评估同源（同一批函数），区别只是把结果写成帧扩展，
//! 而不是 `StrategyInput`。回测帧没有实时订单流/新闻/清算/宏观，保持为空。

use std::collections::{BTreeMap, HashMap};

use nanoquant_model_sdk::{FeatureFrame, FootprintLevel, MARKET_EXTRAS_KEY, MAX_FOOTPRINT_LEVELS};

use crate::providers::MarketSnapshot;

/// 一帧的扩展输入：市场级键 + 标的级键 + 标的级 footprint。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameExtras {
    market: BTreeMap<String, f64>,
    symbols: BTreeMap<String, BTreeMap<String, f64>>,
    footprints: BTreeMap<String, Vec<FootprintLevel>>,
}

impl FrameExtras {
    pub fn new() -> Self {
        Self::default()
    }

    fn put(target: &mut BTreeMap<String, f64>, key: &str, value: Option<f64>) {
        if let Some(value) = value.filter(|value| value.is_finite()) {
            target.insert(key.to_string(), value);
        }
    }

    /// 写市场级键；`None` 与非有限值不写（保持缺失语义）。
    pub fn set_market(&mut self, key: &str, value: Option<f64>) {
        Self::put(&mut self.market, key, value);
    }

    /// 写标的级键；`None` 与非有限值不写。
    pub fn set_symbol(&mut self, symbol: &str, key: &str, value: Option<f64>) {
        Self::put(self.symbols.entry(symbol.to_string()).or_default(), key, value);
    }

    /// 市场级键；仅测试与诊断使用。
    #[cfg(test)]
    pub fn market(&self) -> &BTreeMap<String, f64> {
        &self.market
    }

    /// 标的级键；仅测试与诊断使用。
    #[cfg(test)]
    pub fn symbol(&self, symbol: &str) -> Option<&BTreeMap<String, f64>> {
        self.symbols.get(symbol)
    }

    /// 标的级 footprint；仅测试与诊断使用。
    #[cfg(test)]
    pub fn footprint(&self, symbol: &str) -> Option<&[FootprintLevel]> {
        self.footprints.get(symbol).map(Vec::as_slice)
    }

    /// 写标的级 footprint；非法档位（价格 ≤ 0、金额为负、非有限值）被丢弃，超过上限的部分截断。
    pub fn set_footprint(&mut self, symbol: &str, levels: Vec<FootprintLevel>) {
        let valid: Vec<FootprintLevel> = levels
            .into_iter()
            .filter(|level| {
                level.price.is_finite()
                    && level.price > 0.0
                    && level.buy_usd.is_finite()
                    && level.buy_usd >= 0.0
                    && level.sell_usd.is_finite()
                    && level.sell_usd >= 0.0
            })
            .take(MAX_FOOTPRINT_LEVELS)
            .collect();
        if !valid.is_empty() {
            self.footprints.insert(symbol.to_string(), valid);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.market.is_empty()
            && self.footprints.is_empty()
            && self.symbols.values().all(BTreeMap::is_empty)
    }

    /// 合并进帧：不清空帧上已有的扩展键与 footprint，只覆盖同名的有限值。
    pub fn apply(&self, frame: &mut FeatureFrame) {
        for (symbol, values) in &self.symbols {
            if values.is_empty() {
                continue;
            }
            let target = frame.extras.entry(symbol.clone()).or_default();
            for (key, value) in values {
                if value.is_finite() {
                    target.insert(key.clone(), *value);
                }
            }
        }
        for (symbol, levels) in &self.footprints {
            if levels.is_empty() {
                continue;
            }
            frame.footprints.insert(symbol.clone(), levels.clone());
        }
        if !self.market.is_empty() {
            let target = frame.extras.entry(MARKET_EXTRAS_KEY.to_string()).or_default();
            for (key, value) in &self.market {
                if value.is_finite() {
                    target.insert(key.clone(), *value);
                }
            }
        }
    }
}

/// 实盘采集所需的上下文。
pub struct LiveContext<'a> {
    /// 数据库连接；新闻信号在只读事务里查询。
    pub conn: &'a rusqlite::Connection,
    pub markets: &'a [MarketSnapshot],
    pub now_ms: i64,
    /// 新闻窗口（分钟）与最低重要度；与多策略评估的 `news_event` 配置一致。
    pub news_window_min: i64,
    pub news_min_importance: i64,
    /// 24h 收益与广度使用的 K 线周期（毫秒）。
    pub interval_ms: i64,
    /// ATR 周期；用于截面波动名次。
    pub atr_period: usize,
}

/// 采集实盘扩展输入。所有读取失败都退化为缺失，不影响模型主流程。
pub fn collect_live(ctx: &LiveContext<'_>) -> FrameExtras {
    let mut out = FrameExtras::new();
    let markets = ctx.markets;

    // 截面派生量：24h 收益、广度、48 根收益相关性与 ATR 名次（与 collect_entries 同口径）。
    // 这些可由 K 线推出，不落历史；回测侧由证据引擎从帧内标的自行推导。
    let lookback = ((24 * 3_600_000) / ctx.interval_ms.max(1)).max(2) as usize;
    let returns_24h: BTreeMap<&str, f64> = markets
        .iter()
        .filter_map(|market| {
            if market.candles.len() <= lookback {
                return None;
            }
            let last = market.candles.last()?.close;
            let base = market.candles[market.candles.len() - 1 - lookback].close;
            (base > 0.0).then(|| (market.symbol.as_str(), (last / base - 1.0) * 100.0))
        })
        .collect();
    if !returns_24h.is_empty() {
        let btc = returns_24h.get("BTCUSDT").copied().unwrap_or(0.0);
        let winners = returns_24h.values().filter(|value| **value > btc).count();
        out.set_market(
            "breadth_pct",
            Some(winners as f64 / returns_24h.len() as f64),
        );
    }
    let return_series: HashMap<&str, Vec<f64>> = markets
        .iter()
        .map(|market| {
            (
                market.symbol.as_str(),
                crate::market_context::log_returns(&market.candles, 48),
            )
        })
        .filter(|(_, series)| series.len() >= 12)
        .collect();
    let correlation_series: Vec<Vec<f64>> = return_series.values().cloned().collect();
    out.set_market(
        "average_correlation",
        crate::market_context::average_pairwise_correlation(&correlation_series),
    );
    let btc_returns = return_series.get("BTCUSDT");
    let mut atr_sorted: Vec<(&str, f64)> = markets
        .iter()
        .filter_map(|market| {
            crate::providers::candle_metrics(&market.candles, ctx.atr_period)
                .map(|metric| (market.symbol.as_str(), metric.atr_pct))
        })
        .collect();
    atr_sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
    let atr_ranks: HashMap<&str, f64> = atr_sorted
        .iter()
        .enumerate()
        .map(|(index, (symbol, _))| {
            (
                *symbol,
                if atr_sorted.len() <= 1 {
                    0.5
                } else {
                    index as f64 / (atr_sorted.len() - 1) as f64
                },
            )
        })
        .collect();

    // 内存态上下文（恐惧贪婪、宏观、清算流开关、清算统计与密集区、盘口墙、订单流、footprint）：
    // 与回测共用同一套「快照 → 扩展键」映射，快照同时落 context_history 供回放。
    for snapshot in crate::signal_model::context_history::live_snapshots(markets, ctx.now_ms) {
        crate::signal_model::context_history::add_snapshot(&mut out, &snapshot);
    }

    // 标的级：新闻（一次批量查询）、OI 4h 变化、波动名次、与 BTC 的相关性。
    let tx = ctx.conn.unchecked_transaction().ok();
    let symbol_names: Vec<String> = markets.iter().map(|market| market.symbol.clone()).collect();
    let news = tx
        .as_ref()
        .map(|tx| {
            crate::news::event_signals_batch(
                tx,
                &symbol_names,
                ctx.now_ms,
                ctx.news_window_min,
                ctx.news_min_importance,
            )
        })
        .unwrap_or_default();
    for market in markets {
        let symbol = market.symbol.as_str();
        out.set_symbol(symbol, "vol_rank", atr_ranks.get(symbol).copied());
        out.set_symbol(
            symbol,
            "oi_change_4h_pct",
            market.open_interest_change_4h_pct,
        );
        if let Some(signal) = news.get(&market.symbol.to_uppercase()) {
            let sign = if signal.side == "long" { 1.0 } else { -1.0 };
            out.set_symbol(symbol, "news_score", Some(sign * signal.score.abs()));
            out.set_symbol(symbol, "news_importance", Some(signal.importance as f64));
            out.set_symbol(symbol, "news_count", Some(signal.count as f64));
        }
        out.set_symbol(
            symbol,
            "btc_correlation",
            btc_returns.and_then(|benchmark| {
                return_series
                    .get(symbol)
                    .and_then(|series| crate::market_context::pearson(series, benchmark))
            }),
        );
    }
    out
}

/// 扩展输入的写入规模（供日志与指标使用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtrasStats {
    /// 写入的市场级键数。
    pub market_keys: usize,
    /// 至少写了一个标的级键的标的数。
    pub symbols: usize,
    /// 写入 footprint 的标的数。
    pub footprint_symbols: usize,
}

/// 实盘模型帧的扩展输入装配：按策略配置采集 → 写入帧 → 返回写入规模。
///
/// 采集失败退化为缺失；没有任何可写内容时不改动帧。
pub fn apply_live_extras(
    conn: &rusqlite::Connection,
    strategy: &serde_json::Value,
    timeframe: &str,
    markets: &[MarketSnapshot],
    as_of_ms: i64,
    frame: &mut FeatureFrame,
) -> ExtrasStats {
    let ensemble = crate::entry_strategies::EnsembleConfig::from_strategy(strategy);
    let news_cfg = ensemble.cfg(crate::entry_strategies::StrategyKind::NewsEvent);
    let context = LiveContext {
        conn,
        markets,
        now_ms: as_of_ms,
        news_window_min: news_cfg.i64_of("window_min", 120),
        news_min_importance: news_cfg.i64_of("min_importance", 2),
        interval_ms: crate::history::interval_ms(timeframe).unwrap_or(3_600_000),
        atr_period: crate::param_registry::strategy_int(strategy, "atr_period")
            .unwrap_or(crate::ai_analysis::ATR_PERIOD),
    };
    let extras = collect_live(&context);
    let stats = ExtrasStats {
        market_keys: extras.market.len(),
        symbols: extras
            .symbols
            .values()
            .filter(|values| !values.is_empty())
            .count(),
        footprint_symbols: extras.footprints.len(),
    };
    if !extras.is_empty() {
        extras.apply(frame);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::CandleSnapshot;
    use nanoquant_signals::strategy_plugins::{MARKET_EXTRA_KEYS, SYMBOL_EXTRA_KEYS};

    const HOUR_MS: i64 = 3_600_000;

    fn candles(count: usize, start: f64, step: f64) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| {
                let close = start + step * index as f64;
                CandleSnapshot {
                    close_time: (index as i64 + 1) * HOUR_MS,
                    open: close - step,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 100.0 + index as f64,
                }
            })
            .collect()
    }

    fn market(symbol: &str, start: f64, step: f64) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.to_string(),
            mark_price: start + step * 119.0,
            timestamp: 120 * HOUR_MS,
            quote_volume: 1e8,
            funding_rate: 0.0001,
            open_interest: 1e6,
            open_interest_change_pct: 1.0,
            open_interest_change_4h_pct: Some(2.5),
            top_position_ratio: None,
            top_position_ratio_pct: None,
            bid: 99.0,
            ask: 101.0,
            spread_bps: 2.0,
            candles: candles(120, start, step),
        }
    }

    fn fixture_db(tag: &str, sql: &str) -> (crate::db::Db, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("nq-frame-extras-{tag}-{}.db", std::process::id()));
        let db = crate::test_support::temp_db(&path, sql);
        (db, path)
    }

    fn base_sql() -> String {
        format!(
            "{}\n{}",
            crate::test_support::AI_SCHEMA,
            crate::market_store::CREATE_TABLE
        )
    }

    fn frame() -> FeatureFrame {
        FeatureFrame {
            footprints: Default::default(),
            as_of: 120 * HOUR_MS,
            mode: "live".into(),
            symbols: vec![nanoquant_model_sdk::SymbolFeatures {
                symbol: "BTCUSDT".into(),
                candles_1h: vec![],
                candles_4h: vec![],
                candles_1d: vec![],
                funding_rate: None,
                funding_percentile: None,
                open_interest: None,
                oi_change_pct: None,
                book_imbalance: None,
                taker_buy_sell_delta: None,
                cvd_usd: None,
                spread_bps: None,
                depth_usd: None,
                quote_volume_24h: None,
                listing_age_days: None,
                cross_section_rank: None,
                cross_section_zscore: None,
            }],
            market: nanoquant_model_sdk::MarketContext {
                regime: "unknown".into(),
                btc_return_24h: None,
                universe_size: 1,
                median_spread_bps: None,
            },
            extras: BTreeMap::new(),
        }
    }

    #[test]
    fn setters_skip_missing_and_non_finite_values() {
        let mut extras = FrameExtras::new();
        assert!(extras.is_empty());
        extras.set_market("fear_greed", None);
        extras.set_market("vix", Some(f64::NAN));
        extras.set_symbol("BTCUSDT", "vpin", Some(f64::INFINITY));
        assert!(extras.is_empty(), "缺失与非有限值不应写入");
        extras.set_market("fear_greed", Some(55.0));
        extras.set_symbol("BTCUSDT", "vpin", Some(0.4));
        assert!(!extras.is_empty());
        assert_eq!(extras.market().get("fear_greed"), Some(&55.0));
        assert_eq!(extras.symbol("BTCUSDT").unwrap().get("vpin"), Some(&0.4));
    }

    #[test]
    fn apply_merges_into_frame_and_keeps_it_valid() {
        let mut extras = FrameExtras::new();
        extras.set_market("liquidation_ready", Some(1.0));
        extras.set_symbol("BTCUSDT", "vpin", Some(0.4));
        extras.set_symbol("ETHUSDT", "news_score", Some(-0.6));
        extras.set_footprint(
            "BTCUSDT",
            vec![FootprintLevel {
                price: 100.0,
                buy_usd: 9e5,
                sell_usd: 1e5,
            }],
        );
        let mut frame = frame();
        frame
            .extras
            .entry("BTCUSDT".into())
            .or_default()
            .insert("vol_rank".into(), 0.9);
        extras.apply(&mut frame);
        assert!(frame.validate().is_ok());
        assert_eq!(frame.extras[MARKET_EXTRAS_KEY]["liquidation_ready"], 1.0);
        assert_eq!(frame.extras["BTCUSDT"]["vpin"], 0.4);
        assert_eq!(frame.extras["BTCUSDT"]["vol_rank"], 0.9, "已有键保留");
        assert_eq!(frame.extras["ETHUSDT"]["news_score"], -0.6);
        assert_eq!(frame.footprints["BTCUSDT"].len(), 1);
        assert_eq!(frame.footprints["BTCUSDT"][0].buy_usd, 9e5);
    }

    #[test]
    fn footprint_setter_drops_invalid_levels_and_caps_length() {
        let mut extras = FrameExtras::new();
        extras.set_footprint(
            "BTCUSDT",
            vec![
                FootprintLevel {
                    price: 0.0,
                    buy_usd: 1.0,
                    sell_usd: 1.0,
                },
                FootprintLevel {
                    price: 100.0,
                    buy_usd: -1.0,
                    sell_usd: 1.0,
                },
                FootprintLevel {
                    price: 100.0,
                    buy_usd: 1.0,
                    sell_usd: f64::NAN,
                },
            ],
        );
        assert!(extras.is_empty(), "非法档位不应写入");
        let many = vec![
            FootprintLevel {
                price: 100.0,
                buy_usd: 1.0,
                sell_usd: 1.0,
            };
            MAX_FOOTPRINT_LEVELS + 10
        ];
        extras.set_footprint("BTCUSDT", many);
        assert_eq!(extras.footprint("BTCUSDT").unwrap().len(), MAX_FOOTPRINT_LEVELS);
        let mut frame = frame();
        extras.apply(&mut frame);
        assert!(frame.validate().is_ok());
    }

    #[test]
    fn apply_live_extras_uses_strategy_news_config() {
        let sql = format!(
            "{}
;
CREATE TABLE news_messages(id INTEGER PRIMARY KEY, ts INTEGER, title TEXT,              sentiment TEXT, importance INTEGER, symbols TEXT, fetched_at INTEGER, source_id TEXT)",
            base_sql()
        );
        let (db, path) = fixture_db("apply", &sql);
        let now = crate::now_millis();
        {
            let conn = db.conn.lock().unwrap();
            for (id, importance) in [(1, 3), (2, 2)] {
                conn.execute(
                    "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at)                      VALUES(?1,?2,'t','up',?3,'[\"BTCUSDT\"]',?2)",
                    rusqlite::params![id, now, importance],
                )
                .unwrap();
            }
        }
        let markets = vec![market("BTCUSDT", 100.0, 0.5)];
        // min_importance = 3：重要度 2 的那条不计入。
        let strategy = serde_json::json!({
            "ensemble": {"news_event": {"window_min": 120, "min_importance": 3}}
        });
        let conn = db.conn.lock().unwrap();
        let mut frame = frame();
        let stats = apply_live_extras(&conn, &strategy, "1h", &markets, now, &mut frame);
        assert!(frame.validate().is_ok());
        assert!(stats.market_keys >= 2, "{stats:?}");
        assert_eq!(stats.symbols, 1);
        let btc = &frame.extras["BTCUSDT"];
        assert!(btc["news_score"] > 0.0);
        assert_eq!(btc["news_importance"], 3.0);
        assert_eq!(btc["news_count"], 1.0);
        assert!(btc.get("vol_rank").is_some());
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn collect_live_writes_only_known_keys() {
        let (db, path) = fixture_db("keys", &base_sql());
        let markets = vec![
            market("BTCUSDT", 100.0, 0.5),
            market("ETHUSDT", 200.0, -0.2),
        ];
        let conn = db.conn.lock().unwrap();
        let extras = collect_live(&LiveContext {
            conn: &conn,
            markets: &markets,
            now_ms: 120 * HOUR_MS,
            news_window_min: 120,
            news_min_importance: 2,
            interval_ms: HOUR_MS,
            atr_period: 14,
        });
        for key in extras.market().keys() {
            assert!(MARKET_EXTRA_KEYS.contains(&key.as_str()), "未知市场键 {key}");
        }
        for (symbol, values) in [("BTCUSDT", extras.symbol("BTCUSDT")), ("ETHUSDT", extras.symbol("ETHUSDT"))] {
            let values = values.unwrap_or_else(|| panic!("{symbol} 缺少扩展输入"));
            for key in values.keys() {
                assert!(SYMBOL_EXTRA_KEYS.contains(&key.as_str()), "未知标的键 {key}");
                assert!(values[key].is_finite());
            }
            // 与 K 线无关的输入缺失时不写键。
            let rank = values.get("vol_rank").copied().expect("vol_rank");
            assert!((0.0..=1.0).contains(&rank));
            assert_eq!(values.get("oi_change_4h_pct"), Some(&2.5));
        }
        assert!(extras.market().contains_key("liquidation_ready"));
        let breadth = extras.market().get("breadth_pct").copied().expect("breadth_pct");
        assert!((0.0..=1.0).contains(&breadth));
        assert!(extras.market().contains_key("average_correlation"));
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn collect_live_reads_news_signal() {
        let sql = format!(
            "{}\n;\nCREATE TABLE news_messages(id INTEGER PRIMARY KEY, ts INTEGER, title TEXT, \
             sentiment TEXT, importance INTEGER, symbols TEXT, fetched_at INTEGER, source_id TEXT)",
            base_sql()
        );
        let (db, path) = fixture_db("news", &sql);
        let now = crate::now_millis();
        {
            let conn = db.conn.lock().unwrap();
            for (id, sentiment) in [(1, "down"), (2, "down"), (3, "up")] {
                conn.execute(
                    "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
                     VALUES(?1,?2,'t',?3,3,'[\"BTCUSDT\"]',?2)",
                    rusqlite::params![id, now, sentiment],
                )
                .unwrap();
            }
        }
        let markets = vec![market("BTCUSDT", 100.0, 0.5)];
        let conn = db.conn.lock().unwrap();
        let extras = collect_live(&LiveContext {
            conn: &conn,
            markets: &markets,
            now_ms: now,
            news_window_min: 120,
            news_min_importance: 2,
            interval_ms: HOUR_MS,
            atr_period: 14,
        });
        let btc = extras.symbol("BTCUSDT").expect("BTC 扩展输入");
        let score = btc.get("news_score").copied().expect("news_score");
        assert!(score < 0.0, "两空一多应判为空头: {score}");
        assert_eq!(btc.get("news_importance"), Some(&3.0));
        assert_eq!(btc.get("news_count"), Some(&2.0));
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }
}
