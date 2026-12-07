//! 外部行情上下文：恐惧贪婪指数、全局多空账户比、主动买卖比、基差与真实清算流。
//!
//! 所有数据都是可选增强：缺失、过期或接口失败时策略自动退回原有规则，
//! 不影响开仓与风控链路。行情上下文由独立后台任务轮询，清算流由行情 WS 推送。

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use crate::db::Db;
use crate::providers::{BinanceProvider, CandleSnapshot};

/// 单个标的的外部上下文；`updated_ms` 为写入时刻，读取时按 TTL 过滤。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SymbolContext {
    pub global_long_short_ratio: Option<f64>,
    pub taker_buy_sell_ratio: Option<f64>,
    pub taker_buy_sell_ratio_fast: Option<f64>,
    pub basis_pct: Option<f64>,
    /// 买盘大单墙金额（USD）、距中间价百分比、相对中位档位的倍数。
    pub bid_wall_usd: Option<f64>,
    pub bid_wall_distance_pct: Option<f64>,
    pub bid_wall_ratio: Option<f64>,
    pub ask_wall_usd: Option<f64>,
    pub ask_wall_distance_pct: Option<f64>,
    pub ask_wall_ratio: Option<f64>,
    pub updated_ms: i64,
}

/// 当日清算密集区；`usd` 为该价格档位累计清算名义金额。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LiquidationCluster {
    pub distance_pct: f64,
    pub usd: f64,
}

/// 稳定币供应、MVRV、美元指数、美债收益率与 VIX 的日频宏观上下文。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MacroContext {
    pub stablecoin_supply_usd: Option<f64>,
    pub stablecoin_change_7d_pct: Option<f64>,
    pub btc_mvrv: Option<f64>,
    pub dxy_change_5d_pct: Option<f64>,
    pub us10y_change_bp: Option<f64>,
    pub vix: Option<f64>,
    pub updated_ms: i64,
}

/// 单个标的最近 15 分钟的真实清算统计；金额为名义价值 USD。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LiquidationStats {
    /// 多头被清算（交易所侧 SELL）的金额。
    pub long_usd_5m: f64,
    /// 空头被清算（交易所侧 BUY）的金额。
    pub short_usd_5m: f64,
    pub long_usd_15m: f64,
    pub short_usd_15m: f64,
    pub count_15m: usize,
    pub last_ts_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FearGreed {
    pub value: f64,
    pub classification: String,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
struct LiquidationRecord {
    ts_ms: i64,
    symbol: String,
    price: f64,
    long_usd: f64,
    short_usd: f64,
}

const SYMBOL_CONTEXT_TTL_MS: i64 = 10 * 60 * 1_000;
const FEAR_GREED_TTL_MS: i64 = 30 * 60 * 1_000;
const FEAR_GREED_STALE_MS: i64 = 2 * 60 * 60 * 1_000;
/// 清算事件保留 26 小时：既覆盖最近 15 分钟统计，也覆盖当前 UTC 自然日的热图。
const LIQUIDATION_RETENTION_MS: i64 = 26 * 60 * 60 * 1_000;
const LIQUIDATION_MAX_EVENTS: usize = 20_000;
const MACRO_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const MACRO_STALE_MS: i64 = 48 * 60 * 60 * 1_000;
const CONTEXT_POLL_SEC: u64 = 60;
const LIQUIDATION_BUCKET_LN: f64 = 0.0025;

fn symbol_context_map() -> &'static RwLock<HashMap<String, SymbolContext>> {
    static MAP: OnceLock<RwLock<HashMap<String, SymbolContext>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn liquidation_book() -> &'static RwLock<VecDeque<LiquidationRecord>> {
    static BOOK: OnceLock<RwLock<VecDeque<LiquidationRecord>>> = OnceLock::new();
    BOOK.get_or_init(|| RwLock::new(VecDeque::new()))
}

fn liquidation_ready_flag() -> &'static AtomicBool {
    static READY: AtomicBool = AtomicBool::new(false);
    &READY
}

fn fear_greed_cache() -> &'static RwLock<Option<FearGreed>> {
    static CACHE: OnceLock<RwLock<Option<FearGreed>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

fn macro_cache() -> &'static RwLock<Option<MacroContext>> {
    static CACHE: OnceLock<RwLock<Option<MacroContext>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

/// 行情 WS 是否已订阅 forceOrder 清算流；未连接时策略退回 OI+价格代理。
pub fn liquidation_ready() -> bool {
    liquidation_ready_flag().load(Ordering::Relaxed)
}

pub fn set_liquidation_ready(ready: bool) {
    liquidation_ready_flag().store(ready, Ordering::Relaxed);
}

/// 读取指定标的的外部上下文；超过 TTL 视为不可用。
pub fn symbol_snapshot(symbol: &str, now_ms: i64) -> SymbolContext {
    let cached = symbol_context_map()
        .read()
        .ok()
        .and_then(|map| map.get(&symbol.to_uppercase()).copied());
    match cached {
        Some(data)
            if data.updated_ms > 0
                && now_ms.saturating_sub(data.updated_ms) <= SYMBOL_CONTEXT_TTL_MS =>
        {
            data
        }
        _ => SymbolContext::default(),
    }
}

pub fn fear_greed(now_ms: i64) -> Option<FearGreed> {
    let cached = fear_greed_cache().read().ok()?.clone()?;
    (now_ms.saturating_sub(cached.updated_ms) <= FEAR_GREED_STALE_MS).then_some(cached)
}

/// 记录一条真实清算：`order_side` 是交易所清算单方向，SELL=多头被清算。
pub fn record_liquidation(symbol: &str, order_side: &str, qty: f64, price: f64, ts_ms: i64) {
    if !qty.is_finite() || !price.is_finite() || qty <= 0.0 || price <= 0.0 || ts_ms <= 0 {
        return;
    }
    let notional = qty * price;
    if !notional.is_finite() || notional <= 0.0 {
        return;
    }
    let symbol = symbol.trim().to_uppercase();
    if symbol.is_empty() {
        return;
    }
    // 过旧的事件不写入，保持队列按时间近似有序，统计窗口才能提前结束扫描。
    if ts_ms < crate::now_millis() - LIQUIDATION_RETENTION_MS {
        return;
    }
    let (long_usd, short_usd) = match order_side.to_ascii_uppercase().as_str() {
        "SELL" => (notional, 0.0),
        "BUY" => (0.0, notional),
        _ => return,
    };
    let Ok(mut book) = liquidation_book().write() else {
        return;
    };
    let cutoff = ts_ms - LIQUIDATION_RETENTION_MS;
    while book.front().is_some_and(|event| event.ts_ms < cutoff) {
        book.pop_front();
    }
    while book.len() >= LIQUIDATION_MAX_EVENTS {
        book.pop_front();
    }
    book.push_back(LiquidationRecord {
        ts_ms,
        symbol,
        price,
        long_usd,
        short_usd,
    });
}

/// 最近 5/15 分钟真实清算统计；无记录时返回全零（调用方先看 `liquidation_ready`）。
pub fn liquidation_stats(symbol: &str, now_ms: i64) -> LiquidationStats {
    let symbol = symbol.to_uppercase();
    let Ok(book) = liquidation_book().read() else {
        return LiquidationStats::default();
    };
    let since_5m = now_ms - 5 * 60 * 1_000;
    let since_15m = now_ms - 15 * 60 * 1_000;
    let mut stats = LiquidationStats::default();
    for event in book.iter().rev() {
        if event.ts_ms < since_15m {
            continue;
        }
        if event.symbol != symbol {
            continue;
        }
        stats.long_usd_15m += event.long_usd;
        stats.short_usd_15m += event.short_usd;
        stats.count_15m += 1;
        if event.ts_ms >= since_5m {
            stats.long_usd_5m += event.long_usd;
            stats.short_usd_5m += event.short_usd;
        }
        if stats.last_ts_ms == 0 {
            stats.last_ts_ms = event.ts_ms;
        }
    }
    stats
}

/// 当日清算密集区：按 0.25% 对数价格分桶，返回现价上方和下方最近的显著档位。
pub fn liquidation_clusters(
    symbol: &str,
    now_ms: i64,
    current_price: f64,
) -> (Option<LiquidationCluster>, Option<LiquidationCluster>) {
    let symbol = symbol.to_uppercase();
    if !current_price.is_finite() || current_price <= 0.0 {
        return (None, None);
    }
    let day_start = now_ms.div_euclid(86_400_000) * 86_400_000;
    let Ok(book) = liquidation_book().read() else {
        return (None, None);
    };
    let mut buckets: HashMap<i64, f64> = HashMap::new();
    let mut total = 0.0;
    for event in book.iter().rev() {
        if event.ts_ms < day_start {
            continue;
        }
        if event.symbol != symbol || event.price <= 0.0 {
            continue;
        }
        let key = (event.price.ln() / LIQUIDATION_BUCKET_LN).round() as i64;
        let usd = event.long_usd + event.short_usd;
        *buckets.entry(key).or_insert(0.0) += usd;
        total += usd;
    }
    if total <= 0.0 {
        return (None, None);
    }
    // 只保留占当日清算额 5% 以上且不低于 2.5 万美元的档位，避免噪声。
    let threshold = (total * 0.05).max(25_000.0);
    let mut above: Option<LiquidationCluster> = None;
    let mut below: Option<LiquidationCluster> = None;
    for (key, usd) in buckets {
        if usd < threshold {
            continue;
        }
        let price = (key as f64 * LIQUIDATION_BUCKET_LN).exp();
        if !price.is_finite() || price <= 0.0 {
            continue;
        }
        let distance = (price - current_price) / current_price * 100.0;
        let cluster = LiquidationCluster {
            distance_pct: distance.abs(),
            usd,
        };
        if distance > 0.0 {
            if above.is_none_or(|current| cluster.distance_pct < current.distance_pct) {
                above = Some(cluster);
            }
        } else if distance < 0.0
            && below.is_none_or(|current| cluster.distance_pct < current.distance_pct)
        {
            below = Some(cluster);
        }
    }
    (above, below)
}

/// 日频宏观上下文；超过 48 小时未更新视为不可用。
pub fn macro_snapshot(now_ms: i64) -> Option<MacroContext> {
    let cached = *macro_cache().read().ok()?.as_ref()?;
    (cached.updated_ms > 0 && now_ms.saturating_sub(cached.updated_ms) <= MACRO_STALE_MS)
        .then_some(cached)
}

fn macro_fresh(now_ms: i64) -> bool {
    macro_cache()
        .read()
        .ok()
        .and_then(|cache| cache.as_ref().map(|item| item.updated_ms))
        .is_some_and(|updated| now_ms.saturating_sub(updated) < MACRO_TTL_MS)
}

/// 最近 `bars` 根的简单对数收益；基准价无效的区间直接跳过。
pub fn log_returns(candles: &[CandleSnapshot], bars: usize) -> Vec<f64> {
    if bars < 2 || candles.len() < bars + 1 {
        return Vec::new();
    }
    let slice = &candles[candles.len() - bars - 1..];
    slice
        .windows(2)
        .filter_map(|pair| {
            let base = pair[0].close;
            let last = pair[1].close;
            (base > 0.0 && last > 0.0 && base.is_finite() && last.is_finite())
                .then(|| (last / base).ln())
        })
        .collect()
}

/// 皮尔逊相关系数；少于 10 个对齐样本或方差为 0 时返回 None。
pub fn pearson(left: &[f64], right: &[f64]) -> Option<f64> {
    let len = left.len().min(right.len());
    if len < 10 {
        return None;
    }
    let left = &left[left.len() - len..];
    let right = &right[right.len() - len..];
    let mean_left = left.iter().sum::<f64>() / len as f64;
    let mean_right = right.iter().sum::<f64>() / len as f64;
    let mut covariance = 0.0;
    let mut variance_left = 0.0;
    let mut variance_right = 0.0;
    for (a, b) in left.iter().zip(right.iter()) {
        let da = a - mean_left;
        let db = b - mean_right;
        covariance += da * db;
        variance_left += da * da;
        variance_right += db * db;
    }
    let denominator = (variance_left * variance_right).sqrt();
    if denominator <= 1e-12 || !denominator.is_finite() {
        return None;
    }
    Some((covariance / denominator).clamp(-1.0, 1.0))
}

/// 全池平均两两相关性；少于两段序列返回 None。
pub fn average_pairwise_correlation(series: &[Vec<f64>]) -> Option<f64> {
    if series.len() < 2 {
        return None;
    }
    let mut sum = 0.0;
    let mut count = 0usize;
    for left in 0..series.len() {
        for right in left + 1..series.len() {
            if let Some(value) = pearson(&series[left], &series[right]) {
                sum += value;
                count += 1;
            }
        }
    }
    (count > 0).then_some(sum / count as f64)
}

fn parse_fear_greed(value: &Value) -> Option<(f64, String, i64)> {
    let row = value.get("data")?.as_array()?.first()?;
    let score = row
        .get("value")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<f64>().ok())
        .or_else(|| row.get("value").and_then(Value::as_f64))?;
    if !score.is_finite() || !(0.0..=100.0).contains(&score) {
        return None;
    }
    let classification = row
        .get("value_classification")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let timestamp = row
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<i64>().ok())
        .or_else(|| row.get("timestamp").and_then(Value::as_i64))
        .unwrap_or(0)
        * 1_000;
    Some((score, classification, timestamp))
}

fn fear_greed_fresh(now_ms: i64) -> bool {
    fear_greed_cache()
        .read()
        .ok()
        .and_then(|cache| cache.as_ref().map(|item| item.updated_ms))
        .is_some_and(|updated| now_ms.saturating_sub(updated) < FEAR_GREED_TTL_MS)
}

fn fear_greed_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(crate::USER_AGENT)
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn refresh_fear_greed(now_ms: i64) {
    if fear_greed_fresh(now_ms) {
        return;
    }
    let Ok(response) = fear_greed_client()
        .get("https://api.alternative.me/fng/?limit=1")
        .send()
        .await
    else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    let Ok(value) = response.json::<Value>().await else {
        return;
    };
    let Some((score, classification, updated_ms)) = parse_fear_greed(&value) else {
        return;
    };
    tracing::debug!(
        score,
        classification = %classification,
        "恐惧贪婪指数已更新"
    );
    if let Ok(mut cache) = fear_greed_cache().write() {
        *cache = Some(FearGreed {
            value: score,
            classification,
            updated_ms: if updated_ms > 0 { updated_ms } else { now_ms },
        });
    }
}

fn macro_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(crate::USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn number_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
        .filter(|value| value.is_finite())
}

/// DefiLlama 稳定币列表：返回 (总供应, 7 天前供应)。
fn parse_stablecoins(value: &Value) -> Option<(f64, Option<f64>)> {
    let assets = value.get("peggedAssets")?.as_array()?;
    let mut total = 0.0;
    let mut previous_week = 0.0;
    let mut has_previous = false;
    let mut count = 0usize;
    for asset in assets {
        if asset.get("pegType").and_then(Value::as_str) != Some("peggedUSD") {
            continue;
        }
        let circulating = asset.get("circulating")?;
        let Some(current) = circulating
            .get("peggedUSD")
            .and_then(number_value)
            .or_else(|| number_value(circulating))
        else {
            continue;
        };
        if current <= 0.0 {
            continue;
        }
        total += current;
        count += 1;
        if let Some(previous) = asset
            .get("circulatingPrevWeek")
            .and_then(|item| item.get("peggedUSD"))
            .and_then(number_value)
            .or_else(|| asset.get("circulatingPrevWeek").and_then(number_value))
        {
            if previous > 0.0 {
                previous_week += previous;
                has_previous = true;
            }
        }
    }
    (count > 0 && total > 0.0).then_some((total, has_previous.then_some(previous_week)))
}

fn parse_mvrv(value: &Value) -> Option<f64> {
    let rows = value.get("data")?.as_array()?;
    let row = rows.last()?;
    row.get("CapMVRVCur")
        .and_then(number_value)
        .filter(|value| *value > 0.0)
}

fn parse_fred_series(text: &str) -> Vec<f64> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split(',');
            let _date = parts.next()?;
            let value = parts.next()?.trim();
            if value.is_empty() || value == "." {
                return None;
            }
            value.parse::<f64>().ok().filter(|value| value.is_finite())
        })
        .collect()
}

fn series_change(series: &[f64], back: usize) -> Option<(f64, f64)> {
    if back == 0 || series.len() <= back {
        return None;
    }
    let last = *series.last()?;
    let base = series[series.len() - 1 - back];
    Some((last, last - base))
}

fn series_pct_change(series: &[f64], back: usize) -> Option<f64> {
    if back == 0 || series.len() <= back {
        return None;
    }
    let last = *series.last()?;
    let base = series[series.len() - 1 - back];
    if base <= 0.0 || !base.is_finite() || !last.is_finite() {
        return None;
    }
    Some((last / base - 1.0) * 100.0)
}

async fn fetch_stablecoins(client: &reqwest::Client) -> Option<(f64, Option<f64>)> {
    let response = client
        .get("https://stablecoins.llama.fi/stablecoins")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = response.json::<Value>().await.ok()?;
    parse_stablecoins(&value)
}

async fn fetch_mvrv(client: &reqwest::Client) -> Option<f64> {
    let response = client
        .get("https://community-api.coinmetrics.io/v4/timeseries/asset-metrics")
        .query(&[
            ("assets", "btc"),
            ("metrics", "CapMVRVCur"),
            ("frequency", "1d"),
            ("page_size", "2"),
        ])
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = response.json::<Value>().await.ok()?;
    parse_mvrv(&value)
}

async fn fetch_fred(client: &reqwest::Client, series: &str) -> Option<Vec<f64>> {
    let response = client
        .get("https://fred.stlouisfed.org/graph/fredgraph.csv")
        .query(&[("id", series)])
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let text = response.text().await.ok()?;
    Some(parse_fred_series(&text))
}

/// 日频宏观：稳定币供应、BTC MVRV、美元指数、10 年美债收益率与 VIX。
async fn refresh_macro(now_ms: i64) {
    if macro_fresh(now_ms) {
        return;
    }
    let client = macro_client();
    let (stablecoins, mvrv, dxy, us10y, vix) = tokio::join!(
        fetch_stablecoins(client),
        fetch_mvrv(client),
        fetch_fred(client, "DTWEXBGS"),
        fetch_fred(client, "DGS10"),
        fetch_fred(client, "VIXCLS"),
    );
    let mut context = macro_cache()
        .read()
        .ok()
        .and_then(|cache| *cache)
        .unwrap_or_default();
    if let Some((supply, previous_week)) = stablecoins {
        context.stablecoin_supply_usd = Some(supply);
        context.stablecoin_change_7d_pct = previous_week
            .filter(|previous| *previous > 0.0)
            .map(|previous| (supply - previous) / previous * 100.0);
    }
    if let Some(value) = mvrv {
        context.btc_mvrv = Some(value);
    }
    if let Some(change) = dxy
        .as_deref()
        .and_then(|series| series_pct_change(series, 5))
    {
        context.dxy_change_5d_pct = Some(change);
    }
    if let Some((_, change)) = us10y.as_deref().and_then(|series| series_change(series, 5)) {
        context.us10y_change_bp = Some(change * 100.0);
    }
    if let Some((last, _)) = vix.as_deref().and_then(|series| series_change(series, 1)) {
        context.vix = Some(last);
    }
    context.updated_ms = now_ms;
    tracing::debug!(
        stablecoin = ?context.stablecoin_supply_usd,
        mvrv = ?context.btc_mvrv,
        dxy = ?context.dxy_change_5d_pct,
        vix = ?context.vix,
        "日频宏观上下文已更新"
    );
    if let Ok(mut cache) = macro_cache().write() {
        *cache = Some(context);
    }
}

fn current_mode(db: &Db) -> String {
    db.conn
        .lock()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|mode| !mode.is_empty())
        .or_else(|| {
            db.setting("engine")
                .ok()
                .flatten()
                .and_then(|value| value.get("mode").and_then(Value::as_str).map(String::from))
        })
        .unwrap_or_else(|| "demo".to_string())
}

fn enabled_symbols(db: &Db) -> Vec<String> {
    let Ok(conn) = db.conn.lock() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT symbol FROM trading_symbols WHERE enabled != 0 ORDER BY sort_order, symbol",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn base_url(db: &Db) -> String {
    let data = db.setting("data").ok().flatten().unwrap_or(Value::Null);
    let live = current_mode(db) == "live";
    let key = if live {
        "live_base_url"
    } else {
        "demo_base_url"
    };
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or(if live {
            "https://fapi.binance.com"
        } else {
            "https://testnet.binancefuture.com"
        })
        .trim_end_matches('/')
        .to_string()
}

fn store_symbol_context(symbol: &str, data: SymbolContext) {
    if let Ok(mut map) = symbol_context_map().write() {
        map.insert(symbol.to_uppercase(), data);
    }
}

fn detect_wall(levels: &[(f64, f64)], mid: f64) -> Option<(f64, f64, f64)> {
    let band = mid * 0.02;
    let mut notionals: Vec<(f64, f64)> = levels
        .iter()
        .filter(|(price, _)| (*price - mid).abs() <= band)
        .map(|(price, qty)| (*price, price * qty))
        .filter(|(_, notional)| notional.is_finite() && *notional > 0.0)
        .collect();
    if notionals.len() < 5 {
        return None;
    }
    let mut sorted: Vec<f64> = notionals.iter().map(|(_, notional)| *notional).collect();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    if !median.is_finite() || median <= 0.0 {
        return None;
    }
    let (price, notional) = notionals
        .drain(..)
        .max_by(|left, right| left.1.total_cmp(&right.1))?;
    let ratio = notional / median;
    if ratio < 3.0 || notional < 20_000.0 {
        return None;
    }
    Some((notional, ((price - mid) / mid * 100.0).abs(), ratio))
}

async fn refresh_symbols(provider: &BinanceProvider, symbols: &[String]) {
    let mut queue = symbols.iter();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        while tasks.len() < 4 {
            let Some(symbol) = queue.next() else { break };
            let provider = provider.clone();
            let symbol = symbol.clone();
            tasks.spawn(async move {
                let global = provider.global_long_short_ratio(&symbol).await.ok();
                let taker = provider.taker_buy_sell_ratio(&symbol, "1h").await.ok();
                let fast = provider.taker_buy_sell_ratio(&symbol, "5m").await.ok();
                let basis = provider.index_basis_pct(&symbol).await.ok();
                let depth = provider.depth_levels(&symbol, 500).await.ok();
                (symbol, global, taker, fast, basis, depth)
            });
        }
        let Some(joined) = tasks.join_next().await else {
            break;
        };
        let Ok((symbol, global, taker, fast, basis, depth)) = joined else {
            continue;
        };
        if global.is_none()
            && taker.is_none()
            && fast.is_none()
            && basis.is_none()
            && depth.is_none()
        {
            continue;
        }
        let walls = depth.as_ref().and_then(|(bids, asks)| {
            let mid = (bids.first()?.0 + asks.first()?.0) / 2.0;
            (mid > 0.0 && mid.is_finite()).then(|| (detect_wall(bids, mid), detect_wall(asks, mid)))
        });
        let (bid_wall, ask_wall) = walls.unwrap_or((None, None));
        store_symbol_context(
            &symbol,
            SymbolContext {
                global_long_short_ratio: global,
                taker_buy_sell_ratio: taker,
                taker_buy_sell_ratio_fast: fast,
                basis_pct: basis,
                bid_wall_usd: bid_wall.map(|(usd, _, _)| usd),
                bid_wall_distance_pct: bid_wall.map(|(_, distance, _)| distance),
                bid_wall_ratio: bid_wall.map(|(_, _, ratio)| ratio),
                ask_wall_usd: ask_wall.map(|(usd, _, _)| usd),
                ask_wall_distance_pct: ask_wall.map(|(_, distance, _)| distance),
                ask_wall_ratio: ask_wall.map(|(_, _, ratio)| ratio),
                updated_ms: crate::now_millis(),
            },
        );
    }
}

async fn wait(stop: &mut watch::Receiver<bool>, seconds: u64) -> bool {
    tokio::select! {
        _ = stop.changed() => true,
        _ = tokio::time::sleep(Duration::from_secs(seconds)) => false,
    }
}

/// 外部上下文轮询任务：Fear&Greed 30 分钟、标的数据 60 秒。
pub async fn run_task(db: Db, mut stop: watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            break;
        }
        let mode = current_mode(&db);
        let symbols = enabled_symbols(&db);
        if matches!(mode.as_str(), "live" | "demo") && !symbols.is_empty() {
            let now = crate::now_millis();
            refresh_fear_greed(now).await;
            if let Ok(provider) = BinanceProvider::public(base_url(&db)) {
                let _ = tokio::join!(refresh_symbols(&provider, &symbols), refresh_macro(now));
            }
        }
        if wait(&mut stop, CONTEXT_POLL_SEC).await {
            break;
        }
    }
    tracing::info!("外部行情上下文任务已停止");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(close: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time: 0,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        }
    }

    #[test]
    fn parse_fear_greed_reads_score_and_classification() {
        let value = serde_json::json!({
            "data": [{
                "value": "27",
                "value_classification": "Fear",
                "timestamp": "1700000000"
            }]
        });
        let (score, classification, ts) = parse_fear_greed(&value).unwrap();
        assert!((score - 27.0).abs() < 1e-9);
        assert_eq!(classification, "Fear");
        assert_eq!(ts, 1_700_000_000_000);
    }

    #[test]
    fn parse_fear_greed_rejects_out_of_range() {
        let value = serde_json::json!({"data": [{"value": "120"}]});
        assert!(parse_fear_greed(&value).is_none());
        assert!(parse_fear_greed(&serde_json::json!({"data": []})).is_none());
        assert!(parse_fear_greed(&serde_json::json!({})).is_none());
    }

    #[test]
    fn log_returns_uses_only_the_requested_tail() {
        let candles: Vec<CandleSnapshot> = [100.0, 110.0, 121.0, 133.1]
            .into_iter()
            .map(candle)
            .collect();
        let returns = log_returns(&candles, 3);
        assert_eq!(returns.len(), 3);
        for value in returns {
            assert!((value - 1.1_f64.ln()).abs() < 1e-9);
        }
        assert!(log_returns(&candles, 6).is_empty());
        assert!(log_returns(&candles, 1).is_empty());
    }

    #[test]
    fn pearson_handles_perfect_inverse_and_short_samples() {
        let up: Vec<f64> = (0..20).map(|index| index as f64).collect();
        let down: Vec<f64> = up.iter().map(|value| -value).collect();
        assert!((pearson(&up, &up).unwrap() - 1.0).abs() < 1e-9);
        assert!((pearson(&up, &down).unwrap() + 1.0).abs() < 1e-9);
        assert!(pearson(&up[..5], &up[..5]).is_none());
        assert!(pearson(&[1.0; 12], &[1.0; 12]).is_none());
    }

    #[test]
    fn average_pairwise_correlation_needs_two_series() {
        let series = vec![(0..20).map(|index| index as f64).collect::<Vec<_>>()];
        assert!(average_pairwise_correlation(&series).is_none());
        let series = vec![
            (0..20).map(|index| index as f64).collect::<Vec<_>>(),
            (0..20).map(|index| index as f64 * 2.0).collect::<Vec<_>>(),
        ];
        assert!((average_pairwise_correlation(&series).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn liquidation_stats_aggregate_long_and_short_by_window() {
        let now = crate::now_millis();
        let symbol = "CTXLIQTESTUSDT";
        record_liquidation(symbol, "SELL", 2.0, 100.0, now - 60_000);
        record_liquidation(symbol, "BUY", 1.0, 100.0, now - 120_000);
        record_liquidation(symbol, "SELL", 3.0, 100.0, now - 10 * 60_000);
        record_liquidation(symbol, "SELL", 9.0, 100.0, now - 2 * 60 * 60_000);
        record_liquidation(symbol, "HOLD", 1.0, 100.0, now);

        let stats = liquidation_stats(symbol, now);
        assert!((stats.long_usd_5m - 200.0).abs() < 1e-9);
        assert!((stats.short_usd_5m - 100.0).abs() < 1e-9);
        assert!((stats.long_usd_15m - 500.0).abs() < 1e-9);
        assert!((stats.short_usd_15m - 100.0).abs() < 1e-9);
        assert_eq!(stats.count_15m, 3);
        assert!(stats.last_ts_ms > 0);
    }

    #[test]
    fn liquidation_stats_ignore_other_symbols() {
        let now = crate::now_millis();
        record_liquidation("CTXOTHERUSDT", "BUY", 5.0, 10.0, now - 30_000);
        let stats = liquidation_stats("CTXMISSINGUSDT", now);
        assert_eq!(stats, LiquidationStats::default());
    }

    #[test]
    fn liquidation_clusters_pick_nearest_significant_bucket() {
        let now = crate::now_millis();
        let symbol = "CTXCLUSTERUSDT";
        record_liquidation(symbol, "SELL", 0.6, 100_000.0, now - 60_000);
        record_liquidation(symbol, "BUY", 0.4, 110_000.0, now - 120_000);
        record_liquidation(symbol, "SELL", 0.01, 200_000.0, now - 30_000);
        let (above, below) = liquidation_clusters(symbol, now, 105_000.0);
        let above = above.expect("above cluster");
        let below = below.expect("below cluster");
        assert!(above.distance_pct > 0.0 && above.distance_pct < 6.0);
        assert!(below.distance_pct > 0.0 && below.distance_pct < 6.0);
        assert!(above.usd >= 25_000.0);
        assert!(below.usd >= 25_000.0);
    }

    #[test]
    fn stablecoin_parser_sums_usd_pegs_and_week_change() {
        let value = serde_json::json!({
            "peggedAssets": [
                {"pegType":"peggedUSD","circulating":{"peggedUSD":1000.0},"circulatingPrevWeek":{"peggedUSD":900.0}},
                {"pegType":"peggedUSD","circulating":{"peggedUSD":500.0},"circulatingPrevWeek":{"peggedUSD":500.0}},
                {"pegType":"peggedEUR","circulating":{"peggedEUR":800.0}}
            ]
        });
        let (total, previous) = parse_stablecoins(&value).unwrap();
        assert!((total - 1500.0).abs() < 1e-9);
        assert!((previous.unwrap() - 1400.0).abs() < 1e-9);
    }

    #[test]
    fn mvrv_and_fred_parsers_read_latest_values() {
        let mvrv = serde_json::json!({"data":[{"CapMVRVCur":"2.5"}]});
        assert!((parse_mvrv(&mvrv).unwrap() - 2.5).abs() < 1e-9);
        assert!(parse_mvrv(&serde_json::json!({"data":[]})).is_none());

        let csv = "DATE,DGS10\n2026-12-01,4.10\n2026-12-02,.\n2026-12-03,4.25\n";
        let series = parse_fred_series(csv);
        assert_eq!(series, vec![4.10, 4.25]);
        let (last, change) = series_change(&series, 1).unwrap();
        assert!((last - 4.25).abs() < 1e-9);
        assert!((change - 0.15).abs() < 1e-9);
    }

    #[test]
    fn wall_detection_requires_size_and_distance() {
        let levels = vec![
            (99.0, 100.0),
            (98.8, 100.0),
            (98.6, 100.0),
            (98.4, 100.0),
            (98.2, 1000.0),
            (98.0, 100.0),
        ];
        let (usd, distance, ratio) = detect_wall(&levels, 99.0).expect("wall");
        assert!((usd - 98_200.0).abs() < 1e-9);
        assert!((distance - 0.808).abs() < 0.01);
        assert!(ratio > 3.0);

        let flat = vec![
            (99.0, 100.0),
            (98.8, 100.0),
            (98.6, 100.0),
            (98.4, 100.0),
            (98.2, 100.0),
        ];
        assert!(detect_wall(&flat, 99.0).is_none());
    }
}
