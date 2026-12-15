//! 联网获取标的市场状态（公开行情接口）。
//!
//! 模型进程只访问公开行情接口，不接触 API Key、数据库或交易凭证。
//! 取数在后台线程完成，评估时只读缓存，不占用单帧超时；任何失败都退化为「无状态」。
//!
//! 配置（环境变量，主进程拉起时注入）：
//! - `NQ_MODEL_MARKET_URL`：行情基础地址，例如 `https://fapi.binance.com`；为空或缺失表示关闭。
//! - `NQ_MODEL_MARKET_BACKUP_URLS`：备用地址，逗号分隔。
//! - `NQ_MODEL_MARKET_REFRESH_SEC`：每个标的的刷新间隔秒数，缺省 60。
//! - `NQ_MODEL_MARKET_TIMEOUT_MS`：单次请求超时毫秒，缺省 5000。

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use serde::Serialize;
use serde_json::Value;

use crate::seq::SEQ_LEN;

/// 联网配置；`base_url` 为空表示关闭。
#[derive(Debug, Clone, PartialEq)]
pub struct MarketConfig {
    pub base_url: String,
    pub backup_urls: Vec<String>,
    pub refresh_sec: u64,
    pub timeout_ms: u64,
}

impl MarketConfig {
    pub fn new(base_url: &str, backup_urls: &[&str], refresh_sec: u64, timeout_ms: u64) -> Self {
        Self {
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            backup_urls: backup_urls
                .iter()
                .map(|url| url.trim().trim_end_matches('/').to_string())
                .filter(|url| !url.is_empty())
                .collect(),
            refresh_sec: refresh_sec.max(5),
            timeout_ms: timeout_ms.max(200),
        }
    }

    /// 从环境变量读取；`NQ_MODEL_MARKET_URL` 缺失或为空时返回 `None`（关闭联网）。
    pub fn from_env() -> Option<Self> {
        let base = std::env::var("NQ_MODEL_MARKET_URL").ok()?;
        if base.trim().is_empty() {
            return None;
        }
        let backups = std::env::var("NQ_MODEL_MARKET_BACKUP_URLS").unwrap_or_default();
        let backup_urls: Vec<&str> = backups.split(',').map(str::trim).collect();
        let refresh_sec = std::env::var("NQ_MODEL_MARKET_REFRESH_SEC")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(60);
        let timeout_ms = std::env::var("NQ_MODEL_MARKET_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5_000);
        Some(Self::new(&base, &backup_urls, refresh_sec, timeout_ms))
    }

    /// 基础地址在前、备用地址在后。
    pub fn urls(&self) -> Vec<String> {
        let mut urls = vec![self.base_url.clone()];
        urls.extend(self.backup_urls.iter().cloned());
        urls
    }

    /// 缓存有效期：三倍刷新间隔。
    pub fn max_age(&self) -> Duration {
        Duration::from_secs(self.refresh_sec.saturating_mul(3))
    }
}

/// 单个标的的市场状态。`candles` 为最近 1h K 线（收盘时间升序）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MarketState {
    pub symbol: String,
    pub as_of_ms: i64,
    pub last_price: f64,
    pub change_24h_pct: f64,
    pub quote_volume_24h: f64,
    pub funding_rate: f64,
    pub open_interest: f64,
    pub spread_bps: f64,
    pub book_imbalance: f64,
    pub atr_pct: f64,
    pub regime: String,
    pub candles: Vec<Bar>,
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(|item| match item {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        })
        .filter(|value| value.is_finite())
}

fn array_number(row: &Value, index: usize) -> Option<f64> {
    value_number(row.get(index)?)
}

/// 单个元素（数字或数字字符串）转成有限浮点数。
/// 错误及其来源链，拼成一行便于定位网络问题。
fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(item) = source {
        text.push_str(": ");
        text.push_str(&item.to_string());
        source = item.source();
    }
    text
}

fn value_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

/// 解析五类公开接口的返回，合成市场状态。
pub fn parse_state(
    symbol: &str,
    klines: &Value,
    ticker: &Value,
    premium: &Value,
    open_interest: &Value,
    depth: &Value,
) -> Result<MarketState, String> {
    let rows = klines
        .as_array()
        .ok_or_else(|| "K 线返回不是数组".to_string())?;
    let mut candles = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(open_time), Some(close_time)) = (array_number(row, 0), array_number(row, 6))
        else {
            continue;
        };
        let (Some(open), Some(high), Some(low), Some(close), Some(volume)) = (
            array_number(row, 1),
            array_number(row, 2),
            array_number(row, 3),
            array_number(row, 4),
            array_number(row, 5),
        ) else {
            continue;
        };
        if close <= 0.0 || high <= 0.0 || low <= 0.0 || open <= 0.0 {
            continue;
        }
        candles.push(Bar {
            open_time: open_time as i64,
            close_time: close_time as i64,
            open,
            high,
            low,
            close,
            volume: volume.max(0.0),
        });
    }
    candles.sort_by_key(|bar| bar.close_time);
    let last = candles
        .last()
        .ok_or_else(|| "K 线为空，无法合成市场状态".to_string())?;
    let last_price = number(ticker, "lastPrice").unwrap_or(last.close);
    let change_24h_pct = number(ticker, "priceChangePercent").unwrap_or(0.0);
    let quote_volume_24h = number(ticker, "quoteVolume").unwrap_or(0.0);
    let funding_rate = number(premium, "lastFundingRate").unwrap_or(0.0);
    let open_interest = number(open_interest, "openInterest").unwrap_or(0.0);

    let best = |key: &str| -> Option<(f64, f64)> {
        let level = depth.get(key)?.as_array()?.first()?.as_array()?;
        Some((value_number(level.first()?)?, value_number(level.get(1)?)?))
    };
    let (spread_bps, book_imbalance) = match (best("bids"), best("asks")) {
        (Some((bid, bid_qty)), Some((ask, ask_qty))) if bid > 0.0 && ask > 0.0 => {
            let mid = (bid + ask) / 2.0;
            let total = bid_qty + ask_qty;
            (
                ((ask - bid) / mid * 10_000.0).max(0.0),
                if total > 0.0 {
                    ((bid_qty - ask_qty) / total).clamp(-1.0, 1.0)
                } else {
                    0.0
                },
            )
        }
        _ => (0.0, 0.0),
    };

    let atr_pct = crate::indicators::atr_pct(&candles, 14).unwrap_or(0.0);
    let regime = crate::model::classify_regime_bars(&candles, "unknown");
    Ok(MarketState {
        symbol: symbol.to_string(),
        as_of_ms: last.close_time,
        last_price,
        change_24h_pct,
        quote_volume_24h,
        funding_rate,
        open_interest,
        spread_bps,
        book_imbalance,
        atr_pct,
        regime,
        candles,
    })
}

struct Entry {
    state: MarketState,
    fetched_at: Instant,
}

/// 市场状态缓存；评估时只读。
#[derive(Default)]
pub struct MarketCache {
    entries: RwLock<HashMap<String, Entry>>,
}

impl MarketCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&self, state: MarketState) {
        if let Ok(mut entries) = self.entries.write() {
            entries.insert(
                state.symbol.clone(),
                Entry {
                    state,
                    fetched_at: Instant::now(),
                },
            );
        }
    }

    /// 缓存中的状态；超过有效期返回 `None`。
    pub fn get(&self, symbol: &str, max_age: Duration) -> Option<MarketState> {
        let entries = self.entries.read().ok()?;
        let entry = entries.get(&symbol.to_uppercase())?;
        (entry.fetched_at.elapsed() <= max_age).then(|| entry.state.clone())
    }

    /// 用缓存补齐帧里缺失的字段；引擎已给的数据优先。返回被补齐的标的数。
    ///
    /// 只补 `as_of` 之前的状态；`replay` 帧不回填（回放必须用点时数据）。
    pub fn apply(&self, frame: &mut FeatureFrame, max_age: Duration) -> usize {
        if frame.mode == "replay" {
            return 0;
        }
        let mut touched = 0usize;
        let mut spreads: Vec<f64> = Vec::new();
        for symbol in frame.symbols.iter_mut() {
            let Some(state) = self.get(&symbol.symbol, max_age) else {
                continue;
            };
            if state.as_of_ms > frame.as_of {
                continue;
            }
            let mut changed = false;
            let interval = state
                .candles
                .last()
                .and_then(|bar| {
                    state
                        .candles
                        .iter()
                        .rev()
                        .nth(1)
                        .map(|prev| (bar.close_time - prev.close_time).max(60_000))
                })
                .unwrap_or(3_600_000);
            let stale = symbol
                .candles_1h
                .last()
                .map(|bar| bar.close_time < frame.as_of.saturating_sub(2 * interval))
                .unwrap_or(true);
            if symbol.candles_1h.len() < SEQ_LEN || stale {
                // 合并而不是整段替换：子进程缓存可能比主进程帧旧，
                // 不能让旧的尾部覆盖主进程已经校验过的新 K 线。
                let mut merged = std::collections::BTreeMap::new();
                for bar in &symbol.candles_1h {
                    merged.insert(bar.close_time, bar.clone());
                }
                for bar in state
                    .candles
                    .iter()
                    .filter(|bar| bar.close_time <= frame.as_of)
                {
                    merged.entry(bar.close_time).or_insert_with(|| bar.clone());
                }
                let bars: Vec<Bar> = merged.into_values().collect();
                if bars.len() > symbol.candles_1h.len() {
                    symbol.candles_1h = bars;
                    changed = true;
                }
            }
            if symbol.funding_rate.is_none() {
                symbol.funding_rate = Some(state.funding_rate);
                changed = true;
            }
            if symbol.open_interest.is_none() && state.open_interest > 0.0 {
                symbol.open_interest = Some(state.open_interest);
                changed = true;
            }
            if symbol.quote_volume_24h.is_none() && state.quote_volume_24h > 0.0 {
                symbol.quote_volume_24h = Some(state.quote_volume_24h);
                changed = true;
            }
            if symbol.spread_bps.is_none() && state.spread_bps > 0.0 {
                symbol.spread_bps = Some(state.spread_bps);
                changed = true;
            }
            if symbol.book_imbalance.is_none() {
                symbol.book_imbalance = Some(state.book_imbalance);
                changed = true;
            }
            if state.spread_bps > 0.0 {
                spreads.push(state.spread_bps);
            }
            touched += usize::from(changed);
        }
        if let Some(btc) = self.get("BTCUSDT", max_age) {
            if btc.as_of_ms <= frame.as_of {
                if frame.market.regime == "unknown" || frame.market.regime.trim().is_empty() {
                    frame.market.regime = btc.regime.clone();
                }
                if frame.market.btc_return_24h.is_none() {
                    frame.market.btc_return_24h = Some(btc.change_24h_pct);
                }
            }
        }
        if frame.market.median_spread_bps.is_none() && !spreads.is_empty() {
            spreads.sort_by(f64::total_cmp);
            frame.market.median_spread_bps = Some(spreads[spreads.len() / 2]);
        }
        touched
    }
}

/// 公开行情取数器：基础地址失败时依次尝试备用地址。
pub struct Fetcher {
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
    urls: Vec<String>,
}

impl Fetcher {
    pub fn new(config: &MarketConfig) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("nq-signal-model")
            .connect_timeout(Duration::from_millis(config.timeout_ms.min(3_000)))
            .timeout(Duration::from_millis(config.timeout_ms))
            .build()
            .map_err(|error| format!("创建行情客户端失败: {error}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("创建行情运行时失败: {error}"))?;
        Ok(Self {
            client,
            runtime,
            urls: config.urls(),
        })
    }

    fn get_json(&self, path: &str) -> Result<Value, String> {
        let mut last = String::new();
        for base in &self.urls {
            let url = format!("{base}{path}");
            let result = self.runtime.block_on(async {
                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|error| describe(&error))?;
                if !response.status().is_success() {
                    return Err(format!("HTTP {}", response.status()));
                }
                response.json::<Value>().await.map_err(|error| describe(&error))
            });
            match result {
                Ok(value) => return Ok(value),
                Err(error) => last = format!("{url}: {error}"),
            }
        }
        Err(last)
    }

    /// 拉取一个标的的市场状态。
    pub fn fetch(&self, symbol: &str) -> Result<MarketState, String> {
        let symbol = symbol.trim().to_uppercase();
        if symbol.is_empty() {
            return Err("标的为空".to_string());
        }
        let klines = self.get_json(&format!("/fapi/v1/klines?symbol={symbol}&interval=1h&limit=200"))?;
        let ticker = self.get_json(&format!("/fapi/v1/ticker/24hr?symbol={symbol}"))?;
        let premium = self.get_json(&format!("/fapi/v1/premiumIndex?symbol={symbol}"))?;
        let open_interest = self.get_json(&format!("/fapi/v1/openInterest?symbol={symbol}"))?;
        let depth = self.get_json(&format!("/fapi/v1/depth?symbol={symbol}&limit=5"))?;
        parse_state(&symbol, &klines, &ticker, &premium, &open_interest, &depth)
    }
}

/// 启动后台刷新线程；返回标的列表的发送端。取数失败只写 stderr，不影响评估。
pub fn spawn_refresher(config: MarketConfig, cache: Arc<MarketCache>) -> mpsc::Sender<Vec<String>> {
    let (sender, receiver) = mpsc::channel::<Vec<String>>();
    std::thread::spawn(move || {
        let fetcher = match Fetcher::new(&config) {
            Ok(fetcher) => fetcher,
            Err(error) => {
                eprintln!("行情联网不可用: {error}");
                return;
            }
        };
        let mut wanted: Vec<String> = Vec::new();
        loop {
            while let Ok(symbols) = receiver.try_recv() {
                wanted = symbols;
            }
            for symbol in &wanted {
                match fetcher.fetch(symbol) {
                    Ok(state) => cache.put(state),
                    Err(error) => eprintln!("行情刷新失败 {symbol}: {error}"),
                }
            }
            let deadline = Instant::now() + Duration::from_secs(config.refresh_sec);
            while Instant::now() < deadline {
                match receiver.recv_timeout(Duration::from_millis(500)) {
                    Ok(symbols) => wanted = symbols,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        }
    });
    sender
}

/// 用单个标的的市场状态组装一帧（单标的分析入口）。
pub fn frame_from_state(state: &MarketState, btc: Option<&MarketState>) -> FeatureFrame {
    let as_of = state.as_of_ms;
    let market = MarketContext {
        regime: btc
            .map(|item| item.regime.clone())
            .unwrap_or_else(|| state.regime.clone()),
        btc_return_24h: btc.map(|item| item.change_24h_pct),
        universe_size: 1,
        median_spread_bps: Some(state.spread_bps).filter(|value| *value > 0.0),
    };
    FeatureFrame {
        as_of,
        mode: "live".to_string(),
        symbols: vec![SymbolFeatures {
            symbol: state.symbol.clone(),
            candles_1h: state.candles.clone(),
            funding_rate: Some(state.funding_rate),
            open_interest: Some(state.open_interest).filter(|value| *value > 0.0),
            book_imbalance: Some(state.book_imbalance),
            spread_bps: Some(state.spread_bps).filter(|value| *value > 0.0),
            quote_volume_24h: Some(state.quote_volume_24h).filter(|value| *value > 0.0),
            ..Default::default()
        }],
        market,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn klines(count: usize, step: f64) -> Value {
        let start = 1_700_000_000_000i64;
        Value::Array(
            (0..count)
                .map(|index| {
                    let close = 100.0 * (1.0 + step).powi(index as i32);
                    let open_time = start + index as i64 * 3_600_000;
                    json!([
                        open_time,
                        close.to_string(),
                        (close * 1.002).to_string(),
                        (close * 0.998).to_string(),
                        close.to_string(),
                        "10.0",
                        open_time + 3_599_999,
                        "1000.0",
                        100
                    ])
                })
                .collect(),
        )
    }

    fn state(symbol: &str, step: f64) -> MarketState {
        let ticker = json!({"lastPrice": "150.0", "priceChangePercent": "2.5", "quoteVolume": "123456789.0"});
        let premium = json!({"lastFundingRate": "0.0001"});
        let oi = json!({"openInterest": "98765.0"});
        let depth = json!({"bids": [["149.9", "8.0"]], "asks": [["150.1", "2.0"]]});
        parse_state(symbol, &klines(200, step), &ticker, &premium, &oi, &depth).unwrap()
    }

    #[test]
    fn parse_state_reads_public_endpoints() {
        let state = state("BTCUSDT", 0.003);
        assert_eq!(state.symbol, "BTCUSDT");
        assert_eq!(state.candles.len(), 200);
        assert_eq!(state.last_price, 150.0);
        assert_eq!(state.change_24h_pct, 2.5);
        assert_eq!(state.quote_volume_24h, 123_456_789.0);
        assert_eq!(state.funding_rate, 0.0001);
        assert_eq!(state.open_interest, 98_765.0);
        assert!((state.spread_bps - (0.2 / 150.0 * 10_000.0)).abs() < 1e-9);
        assert!((state.book_imbalance - 0.6).abs() < 1e-9);
        assert!(state.atr_pct > 0.0);
        assert_eq!(state.regime, "trend_up");
        assert!(klines(0, 0.0).as_array().unwrap().is_empty());
        assert!(parse_state("BTCUSDT", &json!({}), &json!({}), &json!({}), &json!({}), &json!({})).is_err());
    }

    #[test]
    fn cache_fills_missing_fields_and_keeps_engine_values() {
        let cache = MarketCache::new();
        cache.put(state("BTCUSDT", 0.003));
        let mut frame = frame_from_state(&cache.get("BTCUSDT", Duration::from_secs(60)).unwrap(), None);
        frame.symbols[0].candles_1h.clear();
        frame.symbols[0].funding_rate = Some(0.0005);
        frame.symbols[0].open_interest = None;
        frame.market.regime = "unknown".to_string();
        frame.market.btc_return_24h = None;
        let touched = cache.apply(&mut frame, Duration::from_secs(60));
        assert_eq!(touched, 1);
        assert_eq!(frame.symbols[0].candles_1h.len(), 200);
        assert_eq!(frame.symbols[0].funding_rate, Some(0.0005), "引擎给的值优先");
        assert_eq!(frame.symbols[0].open_interest, Some(98_765.0));
        assert_eq!(frame.market.regime, "trend_up");
        assert_eq!(frame.market.btc_return_24h, Some(2.5));
        // 已有 regime 时不覆盖。
        frame.market.regime = "range".to_string();
        cache.apply(&mut frame, Duration::from_secs(60));
        assert_eq!(frame.market.regime, "range");
    }

    #[test]
    fn cache_skips_replay_and_expired_entries() {
        let cache = MarketCache::new();
        cache.put(state("BTCUSDT", 0.003));
        let mut frame = frame_from_state(&cache.get("BTCUSDT", Duration::from_secs(60)).unwrap(), None);
        frame.mode = "replay".to_string();
        frame.symbols[0].candles_1h.clear();
        assert_eq!(cache.apply(&mut frame, Duration::from_secs(60)), 0);
        assert!(frame.symbols[0].candles_1h.is_empty());
        frame.mode = "live".to_string();
        assert_eq!(cache.apply(&mut frame, Duration::ZERO), 0, "过期缓存不补齐");
        assert!(cache.get("ETHUSDT", Duration::from_secs(60)).is_none());
    }

    #[test]
    fn config_reads_env_shape_and_defaults() {
        let config = MarketConfig::new("https://fapi.binance.com/", &["https://fapi1.binance.com", " "], 0, 0);
        assert_eq!(config.base_url, "https://fapi.binance.com");
        assert_eq!(config.urls().len(), 2);
        assert_eq!(config.refresh_sec, 5);
        assert_eq!(config.timeout_ms, 200);
        assert_eq!(config.max_age(), Duration::from_secs(15));
    }
}
