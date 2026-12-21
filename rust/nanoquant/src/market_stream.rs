//! 引擎行情 WebSocket：markPrice、24h ticker、K 线缓存。
//!
//! 币安 U 本位永续的公开行情都能通过 WebSocket 获取：
//! - `<symbol>@markPrice@1s` 提供标记价、资金费率与下次结算时间；
//! - `!ticker@arr` 提供全市场 24h 行情（成交额、涨跌幅等）；
//! - `<symbol>@kline_<interval>` 提供 K 线增量。
//!
//! 本模块维护进程内缓存，REST 只在冷启动补历史 K 线或 WS 未就绪时兜底。
//! 交易写操作（下单/撤单/杠杆/模式切换）币安没有 WS 指令接口，仍走 REST。

use std::collections::{HashMap, HashSet};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::watch;

use crate::db::{current_mode, enabled_symbols, Db};
use crate::market_context::{normalize_env, wait_backoff};
use crate::providers::{BinanceProvider, CandleSnapshot, ExchangeTicker};

/// 币安 U 本位永续合并流地址（模拟盘=测试网，实盘=主网）。
pub const STREAM_HOSTS: &[(&str, &str)] = &[
    ("demo", "wss://stream.binancefuture.com/stream"),
    ("live", "wss://fstream.binance.com/stream"),
];

const MAX_BACKOFF: Duration = Duration::from_secs(15);
const SETTING_CHECK: Duration = Duration::from_secs(10);
const IDLE_CHECK: Duration = Duration::from_secs(5);
const KLINE_LIMIT: usize = 250;
pub const MARKET_STALE_MS: i64 = 5_000;

#[derive(Debug, Clone, PartialEq)]
pub struct MarkState {
    pub mark_price: f64,
    pub funding_rate: f64,
    pub next_funding_time: i64,
    pub ts: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TickerState {
    pub quote_volume: f64,
    pub ts: i64,
    pub raw: Value,
}

#[derive(Debug, Clone)]
struct KlineSeries {
    bars: Vec<CandleSnapshot>,
    live: Option<CandleSnapshot>,
    updated_ms: i64,
}

fn mark_map() -> &'static RwLock<HashMap<String, MarkState>> {
    static MAP: OnceLock<RwLock<HashMap<String, MarkState>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn ticker_map() -> &'static RwLock<HashMap<String, TickerState>> {
    static MAP: OnceLock<RwLock<HashMap<String, TickerState>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn current_env_state() -> &'static RwLock<String> {
    static ENV: OnceLock<RwLock<String>> = OnceLock::new();
    ENV.get_or_init(|| RwLock::new(String::new()))
}

/// 当前 WS 连接环境；供前端公开行情判断能否复用缓存。
pub fn env_matches(live: bool) -> bool {
    current_env_state()
        .read()
        .map(|env| (env.as_str() == "live") == live)
        .unwrap_or(false)
}

fn kline_map() -> &'static RwLock<HashMap<(String, String), KlineSeries>> {
    static MAP: OnceLock<RwLock<HashMap<(String, String), KlineSeries>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn stream_url(env: &str) -> &'static str {
    STREAM_HOSTS
        .iter()
        .find(|(name, _)| *name == env)
        .map(|(_, url)| *url)
        .unwrap_or(STREAM_HOSTS[0].1)
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_BACKOFF)
}

/// 读取当前环境/启用标的，规则与 `book_stream` 保持一致。
fn read_data(db: &Db) -> Value {
    db.setting("data").ok().flatten().unwrap_or(Value::Null)
}

fn configured_intervals(db: &Db) -> Vec<String> {
    let timeframe = db
        .setting("strategy")
        .ok()
        .flatten()
        .and_then(|value| {
            value
                .get("timeframe")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_else(|| "4h".to_string());
    let mut intervals = if crate::history::interval_ms(&timeframe).is_some() {
        vec![timeframe]
    } else {
        vec!["1h".to_string()]
    };
    if let Ok(Some(value)) = db.setting("exit_model") {
        let cfg = crate::exit_model::ExitModelConfig::from_value(&value);
        if cfg.mode != crate::exit_model::ExitMode::Rules
            && crate::history::interval_ms(&cfg.interval).is_some()
            && !intervals.contains(&cfg.interval)
        {
            intervals.push(cfg.interval);
        }
    }
    intervals
}
fn base_url(db: &Db, mode: &str) -> String {
    let data = read_data(db);
    let key = if normalize_env(mode) == "live" {
        "live_base_url"
    } else {
        "demo_base_url"
    };
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or(if normalize_env(mode) == "live" {
            "https://fapi.binance.com"
        } else {
            "https://testnet.binancefuture.com"
        })
        .trim_end_matches('/')
        .to_string()
}

pub fn mark(symbol: &str) -> Option<MarkState> {
    mark_map().read().ok()?.get(&symbol.to_uppercase()).cloned()
}

pub fn fresh_mark(symbol: &str, stale_ms: i64, now_ms: i64) -> Option<MarkState> {
    let state = mark(symbol)?;
    let fresh = state.ts > 0 && now_ms.saturating_sub(state.ts) <= stale_ms;
    if !fresh || !state.mark_price.is_finite() || state.mark_price <= 0.0 {
        return None;
    }
    Some(state)
}

pub fn ticker(symbol: &str) -> Option<TickerState> {
    ticker_map()
        .read()
        .ok()?
        .get(&symbol.to_uppercase())
        .cloned()
}

pub fn fresh_quote_volume(symbol: &str, stale_ms: i64, now_ms: i64) -> Option<f64> {
    let state = ticker(symbol)?;
    let fresh = state.ts > 0 && now_ms.saturating_sub(state.ts) <= stale_ms;
    if !fresh || !state.quote_volume.is_finite() || state.quote_volume < 0.0 {
        return None;
    }
    Some(state.quote_volume)
}

/// 全市场 24h 成交额快照；仅在 WS 已有数据时返回，调用方负责 REST 兜底。
pub fn all_tickers() -> Vec<ExchangeTicker> {
    let Ok(map) = ticker_map().read() else {
        return Vec::new();
    };
    let now = crate::now_millis();
    map.iter()
        .filter(|(_, state)| {
            state.quote_volume.is_finite()
                && state.quote_volume >= 0.0
                && state.ts > 0
                && now.saturating_sub(state.ts) <= MARKET_STALE_MS
        })
        .map(|(symbol, state)| ExchangeTicker {
            symbol: symbol.clone(),
            quote_volume: state.quote_volume,
        })
        .collect()
}

/// 全市场 ticker 原始 JSON；供 `/public/quotes` 复用 WS 数据。
pub fn all_ticker_rows() -> Vec<Value> {
    let Ok(map) = ticker_map().read() else {
        return Vec::new();
    };
    let now = crate::now_millis();
    map.values()
        .filter(|state| state.ts > 0 && now.saturating_sub(state.ts) <= MARKET_STALE_MS)
        .map(|state| state.raw.clone())
        .collect()
}

/// 缓存是否覆盖最近一根已收盘 K 线。
///
/// WS 断线重连会漏掉某根 bar 的收盘事件；只按 `updated_ms` 判断新鲜度，
/// 会把缺少最新 bar 的旧序列当成可用数据，换池扫描与信号审计因此看到不同的量比。
fn cache_covers_latest_closed(last_close_time: i64, now_ms: i64, interval_ms: i64) -> bool {
    let interval_ms = interval_ms.max(1);
    let latest_closed = crate::providers::latest_closed_close_time(now_ms, interval_ms);
    // 收盘事件允许 60 秒延迟；短周期按 1/4 周期收敛。
    let slack_ms = crate::providers::freshness_slack_ms(interval_ms);
    last_close_time >= latest_closed.saturating_sub(slack_ms)
}

/// 已收盘 K 线缓存；数量不足、过期或缺最新已收盘 bar 时返回 None，让调用方走 REST 补齐。
pub fn cached_candles(symbol: &str, interval: &str, limit: usize) -> Option<Vec<CandleSnapshot>> {
    let map = kline_map().read().ok()?;
    let series = map.get(&(symbol.to_uppercase(), interval.to_string()))?;
    if series.bars.len() < limit || limit == 0 {
        return None;
    }
    let interval_ms = crate::history::interval_ms(interval)?;
    let now = crate::now_millis();
    if now.saturating_sub(series.updated_ms) > interval_ms * 3 {
        return None;
    }
    if !cache_covers_latest_closed(series.bars.last()?.close_time, now, interval_ms) {
        return None;
    }
    let start = series.bars.len() - limit;
    Some(series.bars[start..].to_vec())
}

/// Cached closed bars with the current unclosed WS bar (real OHLCV) appended when newer.
pub fn cached_candles_with_live(
    symbol: &str,
    interval: &str,
    limit: usize,
) -> Option<Vec<CandleSnapshot>> {
    let mut bars = cached_candles(symbol, interval, limit)?;
    let map = kline_map().read().ok()?;
    let series = map.get(&(symbol.to_uppercase(), interval.to_string()))?;
    if let Some(live) = &series.live {
        if bars
            .last()
            .is_none_or(|last| live.close_time > last.close_time)
        {
            bars.push(live.clone());
            if bars.len() > limit {
                bars.remove(0);
            }
        }
    }
    Some(bars)
}

fn stream_symbols(db: &Db) -> Vec<String> {
    let mut symbols = enabled_symbols(db);
    if let Ok(conn) = db.conn.lock() {
        if let Ok(mut stmt) =
            conn.prepare("SELECT DISTINCT symbol FROM positions WHERE status='open' AND qty>0")
        {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                for symbol in rows.filter_map(Result::ok) {
                    if !symbols
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(&symbol))
                    {
                        symbols.push(symbol);
                    }
                }
            }
        }
    }
    symbols
}

fn store_mark(state: &MarkState, symbol: &str) {
    if let Ok(mut map) = mark_map().write() {
        map.insert(symbol.to_uppercase(), state.clone());
    }
}

fn store_ticker(symbol: &str, state: TickerState) {
    if let Ok(mut map) = ticker_map().write() {
        map.insert(symbol.to_uppercase(), state);
    }
}

fn store_kline(bar: &crate::kline_stream::KlineBar) {
    let candle = CandleSnapshot {
        close_time: bar.next_close_at.saturating_sub(1),
        open: bar.o,
        high: bar.h,
        low: bar.l,
        close: bar.c,
        volume: bar.v,
        quote_volume: bar.q,
        taker_buy_quote_volume: bar.tbq,
    };
    if !candle.open.is_finite()
        || !candle.high.is_finite()
        || !candle.low.is_finite()
        || !candle.close.is_finite()
        || !candle.volume.is_finite()
        || !candle.quote_volume.is_finite()
        || !candle.taker_buy_quote_volume.is_finite()
        || candle.quote_volume < 0.0
        || candle.taker_buy_quote_volume < 0.0
        || candle.close <= 0.0
    {
        return;
    }
    let key = (bar.symbol.to_uppercase(), bar.interval.clone());
    if let Ok(mut map) = kline_map().write() {
        let series = map.entry(key).or_insert_with(|| KlineSeries {
            bars: Vec::new(),
            live: None,
            updated_ms: 0,
        });
        if !bar.closed {
            let newer_than_closed = series
                .bars
                .last()
                .is_none_or(|last| candle.close_time > last.close_time);
            if newer_than_closed {
                series.live = Some(candle);
                series.updated_ms = crate::now_millis();
            }
            return;
        }
        if series
            .bars
            .last()
            .is_none_or(|last| last.close_time < candle.close_time)
        {
            series.bars.push(candle.clone());
        }
        if series
            .live
            .as_ref()
            .is_some_and(|live| live.close_time <= candle.close_time)
        {
            series.live = None;
        }
        if series.bars.len() > KLINE_LIMIT {
            let drain = series.bars.len() - KLINE_LIMIT;
            series.bars.drain(..drain);
        }
        series.updated_ms = crate::now_millis();
    }
}
/// 解析 markPrice 推送，兼容原始流与组合流。
pub fn parse_mark_price(raw: &str) -> Option<(String, MarkState)> {
    let message: Value = serde_json::from_str(raw).ok()?;
    let data = match message.get("data") {
        Some(inner) if inner.is_object() => inner,
        _ => &message,
    };
    if data.get("e").and_then(Value::as_str) != Some("markPriceUpdate") {
        return None;
    }
    let symbol = data.get("s")?.as_str()?.to_uppercase();
    let mark_price = data
        .get("p")
        .and_then(|value| value.as_str().and_then(|text| text.parse::<f64>().ok()))?;
    let funding_rate = data
        .get("r")
        .and_then(|value| value.as_str().and_then(|text| text.parse::<f64>().ok()))?;
    let ts = data
        .get("E")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or_else(crate::now_millis);
    if !mark_price.is_finite() || mark_price <= 0.0 || !funding_rate.is_finite() {
        return None;
    }
    Some((
        symbol,
        MarkState {
            mark_price,
            funding_rate,
            next_funding_time: data.get("T").and_then(Value::as_i64).unwrap_or(0),
            ts,
        },
    ))
}

/// 解析 `@ticker` / `!ticker@arr` 推送。
pub fn parse_ticker(raw: &str) -> Vec<(String, TickerState)> {
    let Ok(message) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let data = message.get("data").unwrap_or(&message);
    let array = match data {
        Value::Array(rows) => rows.clone(),
        Value::Object(_) => vec![data.clone()],
        _ => return Vec::new(),
    };
    let mut result = Vec::new();
    for row in array {
        let Some(symbol) = row.get("s").and_then(Value::as_str) else {
            continue;
        };
        let quote_volume = row
            .get("q")
            .and_then(|value| value.as_str().and_then(|text| text.parse::<f64>().ok()))
            .or_else(|| row.get("q").and_then(Value::as_f64));
        let Some(quote_volume) = quote_volume else {
            continue;
        };
        if !quote_volume.is_finite() || quote_volume < 0.0 {
            continue;
        }
        let ts = row
            .get("E")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            .unwrap_or_else(crate::now_millis);
        let symbol = symbol.to_uppercase();
        let raw = row.clone();
        result.push((
            symbol,
            TickerState {
                quote_volume,
                ts,
                raw,
            },
        ));
    }
    result
}

fn stream_name_mark(symbol: &str) -> String {
    format!("{}@markPrice@1s", symbol.to_lowercase())
}

fn stream_name_kline(symbol: &str, interval: &str) -> String {
    format!("{}@kline_{}", symbol.to_lowercase(), interval)
}

fn stream_name_force_order(symbol: &str) -> String {
    format!("{}@forceOrder", symbol.to_lowercase())
}

fn combined_url(env: &str, symbols: &[String], intervals: &[String]) -> String {
    let mut streams = vec!["!ticker@arr".to_string()];
    for symbol in symbols {
        streams.push(stream_name_mark(symbol));
        streams.push(stream_name_force_order(symbol));
        for interval in intervals {
            streams.push(stream_name_kline(symbol, interval));
        }
    }
    format!("{}?streams={}", stream_url(env), streams.join("/"))
}

/// 解析币安强平单事件；返回 (标的, 清算单方向, 成交量, 成交均价, 事件时间)。
fn parse_force_order(text: &str) -> Option<(String, String, f64, f64, i64)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let data = value.get("data").unwrap_or(&value);
    if data.get("e").and_then(Value::as_str) != Some("forceOrder") {
        return None;
    }
    let order = data.get("o")?;
    let symbol = order.get("s").and_then(Value::as_str)?.to_uppercase();
    let side = order.get("S").and_then(Value::as_str)?.to_uppercase();
    let qty = order
        .get("z")
        .or_else(|| order.get("q"))
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse::<f64>().ok())
                .or_else(|| value.as_f64())
        })?;
    let price = order
        .get("ap")
        .or_else(|| order.get("p"))
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse::<f64>().ok())
                .or_else(|| value.as_f64())
        })?;
    let ts = order
        .get("T")
        .or_else(|| data.get("E"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some((symbol, side, qty, price, ts))
}

fn handle_message(text: &str) {
    if let Some((symbol, state)) = parse_mark_price(text) {
        store_mark(&state, &symbol);
    }
    for (symbol, state) in parse_ticker(text) {
        store_ticker(&symbol, state);
    }

    if let Some(bar) = crate::kline_stream::parse_kline(text) {
        store_kline(&bar);
    }

    if let Some((symbol, side, qty, price, ts)) = parse_force_order(text) {
        crate::market_context::record_liquidation(&symbol, &side, qty, price, ts);
    }
}

async fn seed_klines(db: &Db, symbols: &[String], intervals: &[String]) {
    let base = base_url(db, &current_mode(db));
    let Ok(provider) = BinanceProvider::public(base) else {
        return;
    };
    for symbol in symbols {
        for interval in intervals {
            if cached_candles(symbol, interval, KLINE_LIMIT).is_some() {
                continue;
            }
            match provider
                .klines_with_interval(symbol, interval, KLINE_LIMIT)
                .await
            {
                Ok(candles) if candles.len() >= 20 => {
                    if let Ok(mut map) = kline_map().write() {
                        map.insert(
                            (symbol.to_uppercase(), interval.clone()),
                            KlineSeries {
                                bars: candles,
                                live: None,
                                updated_ms: crate::now_millis(),
                            },
                        );
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(%symbol, interval, ?error, "K 线 WS 冷启动补齐失败");
                }
            }
        }
    }
}

/// 启动引擎行情 WS：markPrice + 全市场 ticker + 多周期 K 线。
pub async fn run_task(db: Db, mut stop: watch::Receiver<bool>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        if *stop.borrow() {
            break;
        }
        let mode = current_mode(&db);
        let symbols = stream_symbols(&db);
        let intervals = configured_intervals(&db);
        if !matches!(mode.as_str(), "live" | "demo") || symbols.is_empty() {
            if wait_backoff(&mut stop, IDLE_CHECK).await {
                break;
            }
            continue;
        }
        seed_klines(&db, &symbols, &intervals).await;
        let env = normalize_env(&mode);
        if let Ok(mut current) = current_env_state().write() {
            *current = env.to_string();
        }
        let url = combined_url(env, &symbols, &intervals);
        let connected = tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio_tungstenite::connect_async(url.clone()) => result,
        };
        let (mut ws, _response) = match connected {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(%error, url, "引擎行情流连接失败");
                if wait_backoff(&mut stop, backoff).await {
                    break;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        // 本连接同时订阅了池内 forceOrder，清算流从此刻起可作为权威数据源。
        crate::market_context::set_liquidation_ready(true);
        tracing::info!(
            url,
            symbols = symbols.len(),
            intervals = intervals.len(),
            "引擎行情流已连接"
        );
        let wanted_symbols: HashSet<String> = symbols.iter().map(|s| s.to_uppercase()).collect();
        let wanted_intervals: HashSet<String> = intervals.iter().cloned().collect();
        let mut check = tokio::time::interval(SETTING_CHECK);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => {
                    crate::market_context::set_liquidation_ready(false);
                    return;
                },
                message = ws.next() => match message {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => handle_message(&text),
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => {
                        if let Ok(text) = String::from_utf8(data.to_vec()) {
                            handle_message(&text);
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        tracing::warn!(%error, "引擎行情流断开");
                        break;
                    }
                },
                _ = check.tick() => {
                    let next_mode = current_mode(&db);
                    let next_symbols: HashSet<String> = stream_symbols(&db)
                        .iter()
                        .map(|s| s.to_uppercase())
                        .collect();
                    let next_intervals: HashSet<String> = configured_intervals(&db).into_iter().collect();
                    if normalize_env(&next_mode) != env
                        || next_symbols != wanted_symbols
                        || next_intervals != wanted_intervals
                    {
                        break;
                    }
                }
            }
        }
        crate::market_context::set_liquidation_ready(false);
        if wait_backoff(&mut stop, backoff).await {
            break;
        }
        backoff = next_backoff(backoff);
    }
    crate::market_context::set_liquidation_ready(false);
    tracing::info!("引擎行情流任务已停止");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mark_price_handles_combined_stream() {
        let raw = r#"{"stream":"btcusdt@markPrice@1s","data":{"e":"markPriceUpdate","E":1700000000123,"s":"BTCUSDT","p":"42000.5","r":"0.0001","T":1700003600000}}"#;
        let (symbol, state) = parse_mark_price(raw).unwrap();
        assert_eq!(symbol, "BTCUSDT");
        assert_eq!(state.mark_price, 42000.5);
        assert_eq!(state.funding_rate, 0.0001);
    }

    #[test]
    fn parse_ticker_array_updates_quote_volume() {
        let raw = r#"{"stream":"!ticker@arr","data":[{"e":"24hrTicker","E":1700000000000,"s":"BTCUSDT","q":"123456.7"},{"e":"24hrTicker","E":1700000000000,"s":"ETHUSDT","q":"999.5"}]}"#;
        let rows = parse_ticker(raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "BTCUSDT");
        assert!(rows
            .iter()
            .any(|(symbol, state)| symbol == "ETHUSDT" && state.quote_volume == 999.5));
    }

    #[test]
    fn kline_cache_keeps_only_closed_bars() {
        let interval_ms = 4 * 3600 * 1_000_i64;
        let close_time = (crate::now_millis() / interval_ms) * interval_ms - 1;
        let bar = crate::kline_stream::KlineBar {
            symbol: "CACHETESTUSDT".into(),
            interval: "4h".into(),
            t: close_time - interval_ms + 1,
            o: 100.0,
            h: 110.0,
            l: 90.0,
            c: 105.0,
            v: 1.0,
            q: 105.0,
            tbq: 55.0,
            closed: true,
            next_close_at: close_time + 1,
            event_time: 0,
        };
        store_kline(&bar);
        let cached = cached_candles("CACHETESTUSDT", "4h", 1).unwrap();
        assert_eq!(cached[0].close, 105.0);
        assert_eq!(cached[0].close_time, close_time);
    }

    #[test]
    fn kline_cache_requires_the_latest_closed_bar() {
        let interval_ms = 3_600_000_i64;
        let now = 1_800_000_000_000_i64;
        let latest_closed = (now / interval_ms) * interval_ms - 1;
        assert!(cache_covers_latest_closed(latest_closed, now, interval_ms));
        assert!(
            !cache_covers_latest_closed(latest_closed - interval_ms, now, interval_ms),
            "缺少最新已收盘 bar 的旧序列不能当新鲜缓存"
        );
        // 收盘事件允许 60 秒延迟。
        assert!(cache_covers_latest_closed(
            latest_closed,
            now + 30_000,
            interval_ms
        ));
        assert!(!cache_covers_latest_closed(
            latest_closed - interval_ms,
            now + 30_000,
            interval_ms
        ));
    }

    #[test]
    fn parse_force_order_reads_liquidation_side_and_notional() {
        let raw = r#"{"stream":"btcusdt@forceOrder","data":{"e":"forceOrder","E":1700000000123,"o":{"s":"BTCUSDT","S":"SELL","q":"0.5","p":"42000","ap":"42010","T":1700000000100}}}"#;
        let (symbol, side, qty, price, ts) = parse_force_order(raw).unwrap();
        assert_eq!(symbol, "BTCUSDT");
        assert_eq!(side, "SELL");
        assert!((qty - 0.5).abs() < 1e-9);
        assert!((price - 42010.0).abs() < 1e-9);
        assert_eq!(ts, 1_700_000_000_100);
        assert!(parse_force_order(r#"{"e":"markPriceUpdate"}"#).is_none());
    }

    #[test]
    fn combined_url_contains_mark_ticker_kline_and_force_order_streams() {
        let url = combined_url("live", &["BTCUSDT".into()], &["4h".into()]);
        assert!(url.contains("!ticker@arr"));
        assert!(url.contains("btcusdt@markPrice@1s"));
        assert!(url.contains("btcusdt@kline_4h"));
        assert!(url.contains("btcusdt@forceOrder"));
    }

    #[test]
    fn store_kline_ignores_out_of_order_old_bars() {
        let interval_ms = 3_600_000_i64;
        let latest = crate::providers::latest_closed_close_time(crate::now_millis(), interval_ms);
        let older = latest - interval_ms;
        let bar = |close_time: i64| crate::kline_stream::KlineBar {
            symbol: "ORDERTESTUSDT".into(),
            interval: "1h".into(),
            t: close_time - interval_ms + 1,
            o: 100.0,
            h: 110.0,
            l: 90.0,
            c: 105.0,
            v: 1.0,
            q: 105.0,
            tbq: 55.0,
            closed: true,
            next_close_at: close_time + 1,
            event_time: 0,
        };
        store_kline(&bar(latest));
        store_kline(&bar(older));
        let cached = cached_candles("ORDERTESTUSDT", "1h", 1).unwrap();
        assert_eq!(cached[0].close_time, latest, "旧 bar 迟到不得覆盖最新序列");
    }
}
