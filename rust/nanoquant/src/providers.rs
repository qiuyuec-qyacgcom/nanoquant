use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, serde::Serialize, Default)]
pub struct MarketSnapshot {
    pub symbol: String,
    pub mark_price: f64,
    pub timestamp: i64,
    pub quote_volume: f64,
    /// 资金费率（小数，已按结算周期折算到 8h；4h ×2、1h ×8、8h 不变）。
    pub funding_rate: f64,
    /// 下一次资金费结算时刻（ms）；不可得时为 0。
    pub next_funding_time_ms: i64,
    /// 资金费结算周期（ms，1h / 4h / 8h）；未知时为 0（调用方按 8h 兜底）。
    pub funding_interval_ms: i64,
    pub open_interest: f64,
    pub open_interest_change_pct: f64,
    /// 最近 4 小时持仓量变化（%）；数据不可用时为 None。
    pub open_interest_change_4h_pct: Option<f64>,
    /// 大户多空持仓比（多头持仓/空头持仓）；数据不可用时为 None。
    pub top_position_ratio: Option<f64>,
    /// 大户多空持仓比在最近窗口内的分位（0-1）；样本不足时为 None。
    pub top_position_ratio_pct: Option<f64>,
    pub bid: f64,
    pub ask: f64,
    pub spread_bps: f64,
    pub candles: Vec<CandleSnapshot>,
}

/// 已收盘 K 线快照；定义在共享信号库 `nanoquant-signals`，主服务与信号模型共用同一类型。
pub use nanoquant_signals::CandleSnapshot;

#[derive(Debug, Clone, PartialEq)]
pub struct ExchangeTicker {
    pub symbol: String,
    pub quote_volume: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BookTop {
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub spread_bps: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AccountSnapshot {
    pub equity: f64,
    pub wallet: f64,
    pub available_balance: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PositionSnapshot {
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub entry_price: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TradingSnapshot {
    pub markets: Vec<MarketSnapshot>,
    pub account: AccountSnapshot,
    pub positions: Vec<PositionSnapshot>,
    pub open_orders: Vec<OpenOrderSnapshot>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OpenOrderSnapshot {
    pub symbol: String,
    pub order_id: i64,
    pub client_order_id: String,
    pub side: String,
    pub order_type: String,
    pub status: String,
    pub original_qty: f64,
    pub executed_qty: f64,
    pub price: f64,
    pub stop_price: f64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderError {
    Unavailable(String),
    Timeout,
    InvalidData(String),
}

pub trait SnapshotProvider: Send + Sync {
    fn snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TradingSnapshot, ProviderError>> + Send + '_>>;
}

#[derive(Debug, Clone)]
#[cfg(test)]
pub struct DemoProvider {
    mark_price: f64,
}

#[cfg(test)]
impl DemoProvider {
    pub fn new() -> Self {
        Self {
            mark_price: 50_000.0,
        }
    }

    pub fn with_mark_price(mark_price: f64) -> Self {
        Self { mark_price }
    }
}

#[cfg(test)]
impl Default for DemoProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// 引擎行情快照请求的 K 线条数。盘中未收盘的最新一根会被剔除，
/// 因此信号内核实际可用条数最多为 `SNAPSHOT_KLINE_LIMIT - 1`。
pub(crate) const SNAPSHOT_KLINE_LIMIT: usize = 250;

/// 一轮快照里同时抓取的标的数。控制突发权重，避免一次性打满交易所限频。
const SNAPSHOT_SYMBOL_CONCURRENCY: usize = 6;

/// 同一标的/周期/条数的原始 K 线缓存：只在下一根 bar 收盘前复用。
#[derive(Clone)]
struct CachedKlines {
    raw: Value,
    expires_ms: i64,
}

fn kline_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, CachedKlines>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, CachedKlines>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn cached_klines(key: &str, now_ms: i64) -> Option<Value> {
    let cache = kline_cache().lock().ok()?;
    let entry = cache.get(key)?;
    (now_ms < entry.expires_ms).then(|| entry.raw.clone())
}

fn store_klines(key: String, raw: &Value, expires_ms: i64) {
    if let Ok(mut cache) = kline_cache().lock() {
        // 标的池可能换池，超过上限直接清空，避免缓存无界增长。
        if cache.len() >= 1_024 {
            cache.clear();
        }
        cache.insert(
            key,
            CachedKlines {
                raw: raw.clone(),
                expires_ms,
            },
        );
    }
}

/// 资金费率结算周期缓存 TTL：间隔按标的固定，但触及费率上限会静默缩到 1h。
const FUNDING_INTERVAL_TTL_MS: i64 = 10 * 60 * 1_000;
const FUNDING_INTERVAL_RETRY_MS: i64 = 60 * 1_000;

fn funding_interval_cache() -> &'static Mutex<HashMap<String, (i64, i64)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i64, i64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_funding_interval(key: &str, now_ms: i64) -> Option<i64> {
    funding_interval_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(key).copied())
        .filter(|(expires_ms, _)| *expires_ms > now_ms)
        .map(|(_, interval_ms)| interval_ms)
}

fn store_funding_interval(key: String, interval_ms: i64, expires_ms: i64) {
    if let Ok(mut cache) = funding_interval_cache().lock() {
        if cache.len() >= 1_024 {
            cache.clear();
        }
        cache.insert(key, (expires_ms, interval_ms));
    }
}

/// 行情请求共享客户端：跨周期复用 TCP/TLS 连接池。
fn shared_http_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(crate::USER_AGENT)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_millis(800))
                .tcp_keepalive(Duration::from_secs(30))
                .tcp_nodelay(true)
                .pool_max_idle_per_host(8)
                .pool_idle_timeout(Duration::from_secs(90))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
        .clone()
}

/// 币安 HTTP 418 是 IP/WAF 级别的限流；429 是请求权重/频率限流。
/// 按域名记录冷却截止时间，避免 live 被封时连累 demo/备份域名。
static EXCHANGE_COOLDOWN_UNTIL: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
const EXCHANGE_418_COOLDOWN_SEC: i64 = 900;
const EXCHANGE_429_COOLDOWN_SEC: i64 = 600;

fn exchange_cooldowns() -> &'static Mutex<HashMap<String, i64>> {
    EXCHANGE_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cooldown_seconds(retry_after_sec: Option<i64>) -> i64 {
    retry_after_sec
        .unwrap_or(EXCHANGE_418_COOLDOWN_SEC)
        .clamp(60, 6 * 3600)
}

fn rate_limit_seconds(retry_after_sec: Option<i64>) -> i64 {
    retry_after_sec
        .unwrap_or(EXCHANGE_429_COOLDOWN_SEC)
        .clamp(60, 3600)
}

fn exchange_cooldown_remaining(host: &str, now_ms: i64) -> i64 {
    let cooldowns = match exchange_cooldowns().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let until = cooldowns.get(host).copied().unwrap_or(0);
    (until - now_ms).max(0) / 1000
}

fn note_exchange_ban(host: &str, now_ms: i64, retry_after_sec: Option<i64>) -> i64 {
    let seconds = cooldown_seconds(retry_after_sec);
    if let Ok(mut cooldowns) = exchange_cooldowns().lock() {
        let until = cooldowns.entry(host.to_string()).or_insert(0);
        *until = (*until).max(now_ms + seconds * 1000);
    }
    seconds
}

fn note_exchange_rate_limit(host: &str, now_ms: i64, retry_after_sec: Option<i64>) -> i64 {
    let seconds = rate_limit_seconds(retry_after_sec);
    if let Ok(mut cooldowns) = exchange_cooldowns().lock() {
        let until = cooldowns.entry(host.to_string()).or_insert(0);
        *until = (*until).max(now_ms + seconds * 1000);
    }
    seconds
}

#[cfg(test)]
impl SnapshotProvider for DemoProvider {
    fn snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TradingSnapshot, ProviderError>> + Send + '_>> {
        Box::pin(async move {
            if !self.mark_price.is_finite() || self.mark_price <= 0.0 {
                return Err(ProviderError::InvalidData(
                    "mark_price 必须是正的有限数值".into(),
                ));
            }
            let timestamp = crate::now();
            let interval_ms = 4 * 60 * 60 * 1_000;
            let last_close = timestamp * 1_000 / interval_ms * interval_ms - 1;
            let candles = (0..SNAPSHOT_KLINE_LIMIT as i64)
                .rev()
                .map(|index| CandleSnapshot {
                    close_time: last_close - index * interval_ms,
                    open: self.mark_price,
                    high: self.mark_price,
                    low: self.mark_price,
                    close: self.mark_price,
                    volume: 100.0,
                })
                .collect();
            Ok(TradingSnapshot {
                markets: vec![MarketSnapshot {
                    symbol: "BTCUSDT".into(),
                    mark_price: self.mark_price,
                    timestamp,
                    quote_volume: 5_000_000.0,
                    funding_rate: 0.0,
                    next_funding_time_ms: 0,
                    open_interest: 1_000_000.0,
                    open_interest_change_pct: 0.0,
                    bid: self.mark_price * 0.9999,
                    ask: self.mark_price * 1.0001,
                    spread_bps: (0.0002 / self.mark_price * 10000.0).max(2.0),
                    candles,
                    ..Default::default()
                }],
                account: AccountSnapshot {
                    equity: 10_000.0,
                    wallet: 10_000.0,
                    available_balance: 10_000.0,
                },
                positions: Vec::new(),
                open_orders: Vec::new(),
            })
        })
    }
}

#[derive(Clone)]
pub struct BinanceProvider {
    client: reqwest::Client,
    /// 单次请求超时：不同接口的合理等待时间不同，共享客户端上按请求设置。
    request_timeout: Duration,
    base_url: String,
    /// 主域名不可用（传输失败/超时/5xx）时依次重试的备用域名。
    backup_urls: Vec<String>,
    symbols: Vec<String>,
    api_key: String,
    secret: String,
    timeframe: String,

    /// demo 无凭证时，账户/持仓/订单从这里读本地账本。
    public_book: Option<crate::db::Db>,

    /// 是否优先读 `book_stream` 的本地盘口；关闭时完全走 REST。
    book_enabled: bool,
    /// 本地盘口超过该毫秒数未更新就回退 REST。
    book_stale_ms: i64,
}

impl BinanceProvider {
    #[cfg(test)]
    pub fn new(
        base_url: impl Into<String>,
        symbol: impl Into<String>,
        api_key: String,
        secret: String,
    ) -> Result<Self, ProviderError> {
        Self::with_symbols(base_url, vec![symbol.into()], api_key, secret)
    }

    pub fn with_symbols(
        base_url: impl Into<String>,
        symbols: Vec<String>,
        api_key: String,
        secret: String,
    ) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() || secret.trim().is_empty() {
            return Err(ProviderError::Unavailable("未配置交易所 API 凭证".into()));
        }
        if symbols.is_empty() || symbols.iter().any(|symbol| symbol.trim().is_empty()) {
            return Err(ProviderError::InvalidData(
                "必须配置至少一个有效交易对".into(),
            ));
        }
        let client = shared_http_client();
        Ok(Self {
            client,
            request_timeout: Duration::from_secs(5),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            backup_urls: Vec::new(),
            symbols,
            api_key,
            secret,
            timeframe: "4h".into(),

            public_book: None,

            book_enabled: false,
            book_stale_ms: 3_000,
        })
    }

    /// 全市场行情读取：无 API 凭证，只访问币安公开接口。
    pub fn public(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        let client = shared_http_client();
        Ok(Self {
            client,
            request_timeout: Duration::from_secs(10),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            backup_urls: Vec::new(),
            symbols: Vec::new(),
            api_key: String::new(),
            secret: String::new(),
            timeframe: "4h".into(),
            public_book: None,

            book_enabled: false,
            book_stale_ms: 3_000,
        })
    }

    /// 账户面板专用：只读账户余额，不需要行情交易对列表。
    pub fn for_account(
        base_url: impl Into<String>,
        api_key: String,
        secret: String,
    ) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() || secret.trim().is_empty() {
            return Err(ProviderError::Unavailable("未配置交易所 API 凭证".into()));
        }
        let client = shared_http_client();
        Ok(Self {
            client,
            request_timeout: Duration::from_secs(5),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            backup_urls: Vec::new(),
            symbols: Vec::new(),
            api_key,
            secret,
            timeframe: "4h".into(),
            public_book: None,

            book_enabled: false,
            book_stale_ms: 3_000,
        })
    }

    /// 只拉账户余额（钱包/可用/权益），供 3 秒级账户面板刷新。
    pub async fn account_snapshot(&self) -> Result<AccountSnapshot, ProviderError> {
        let value = match self.get_json("/fapi/v3/account", &[], true).await {
            Ok(value) => value,
            Err(_) => match self.get_json("/fapi/v2/account", &[], true).await {
                Ok(value) => value,
                Err(_) => {
                    let value = self.get_json("/fapi/v2/balance", &[], true).await?;
                    return parse_balance_snapshot(&value);
                }
            },
        };
        let equity = number(&value, "totalMarginBalance")?;
        let wallet = number(&value, "totalWalletBalance").unwrap_or(equity);
        let available_balance = number(&value, "availableBalance")?;
        let available_balance = if available_balance.is_finite() && available_balance > 0.0 {
            available_balance
        } else {
            equity.max(0.0)
        };
        Ok(AccountSnapshot {
            equity,
            wallet,
            available_balance,
        })
    }

    /// demo 无 API 凭证：行情走公开接口，账户与持仓/订单读本地账本。
    pub fn with_symbols_public(
        base_url: impl Into<String>,
        symbols: Vec<String>,
        db: crate::db::Db,
    ) -> Result<Self, ProviderError> {
        if symbols.is_empty() || symbols.iter().any(|symbol| symbol.trim().is_empty()) {
            return Err(ProviderError::InvalidData(
                "必须配置至少一个有效交易对".into(),
            ));
        }
        let client = shared_http_client();
        Ok(Self {
            client,
            request_timeout: Duration::from_secs(5),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            backup_urls: Vec::new(),
            symbols,
            api_key: String::new(),
            secret: String::new(),
            timeframe: "4h".into(),

            public_book: Some(db),

            book_enabled: false,
            book_stale_ms: 3_000,
        })
    }

    fn local_book(
        &self,
        mode: &str,
    ) -> Result<
        (
            AccountSnapshot,
            Vec<PositionSnapshot>,
            Vec<OpenOrderSnapshot>,
        ),
        ProviderError,
    > {
        let db = self
            .public_book
            .as_ref()
            .ok_or_else(|| ProviderError::Unavailable("本地账本不可用".into()))?;
        let conn = db
            .conn
            .lock()
            .map_err(|_| ProviderError::Unavailable("本地账本锁不可用".into()))?;
        let latest: Option<(f64, f64)> = conn
            .query_row(
                "SELECT wallet, margin_used FROM equity_points WHERE mode=?1 ORDER BY ts DESC LIMIT 1",
                [mode],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        let (equity, margin_used) = latest.unwrap_or_else(|| {
            let initial = conn
                .query_row(
                    "SELECT value FROM app_settings WHERE key='engine'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|value| value["initial_equity"].as_f64())
                .unwrap_or(1000.0);
            (initial, 0.0)
        });
        let positions = {
            let mut stmt = conn
                .prepare(
                    "SELECT symbol, side, qty, entry_price FROM positions WHERE mode=?1 AND status='open'",
                )
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?;
            let rows = stmt
                .query_map([mode], |row| {
                    Ok(PositionSnapshot {
                        symbol: row.get(0)?,
                        side: row.get(1)?,
                        qty: row.get(2)?,
                        entry_price: row.get(3)?,
                    })
                })
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?
        };
        let open_orders = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, symbol, client_order_id, side, order_type, status, qty, price, reduce_only \
                     FROM orders WHERE mode=?1 AND status NOT IN ('FILLED','CANCELED','REJECTED','EXPIRED')",
                )
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?;
            let rows = stmt
                .query_map([mode], |row| {
                    Ok(OpenOrderSnapshot {
                        symbol: row.get(1)?,
                        order_id: row.get(0)?,
                        client_order_id: row.get(2)?,
                        side: row.get(3)?,
                        order_type: row.get(4)?,
                        status: row.get(5)?,
                        original_qty: row.get(6)?,
                        executed_qty: 0.0,
                        price: row.get(7)?,
                        stop_price: 0.0,
                        reduce_only: row.get::<_, i64>(8)? != 0,
                    })
                })
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| ProviderError::InvalidData(error.to_string()))?
        };
        Ok((
            AccountSnapshot {
                equity,
                wallet: equity,
                available_balance: (equity - margin_used).max(0.0),
            },
            positions,
            open_orders,
        ))
    }

    pub fn with_timeframe(mut self, timeframe: &str) -> Result<Self, ProviderError> {
        self.timeframe = match timeframe {
            "1m" | "3m" | "5m" => "15m",
            "15m" | "30m" | "1h" | "4h" => timeframe,
            _ => return Err(ProviderError::InvalidData("策略 K 线周期无效".into())),
        }
        .into();
        Ok(self)
    }

    /// 注入本地盘口开关与过期阈值。只有引擎行情快照需要打开，
    /// 其他只读客户端保持纯 REST，避免测试之间共享全局盘口。
    pub fn with_book_config(mut self, enabled: bool, stale_ms: i64) -> Self {
        self.book_enabled = enabled;
        self.book_stale_ms = stale_ms.clamp(500, 30_000);
        self
    }

    /// 注入实盘/模拟盘备用域名。统一 trim、去空、去重，并排除与主域名相同的值。
    pub fn with_backups(mut self, urls: Vec<String>) -> Self {
        let mut seen = std::collections::HashSet::new();
        seen.insert(self.base_url.clone());
        self.backup_urls = urls
            .into_iter()
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty())
            .filter(|url| seen.insert(url.clone()))
            .collect();
        self
    }

    /// 只拉交易所持仓，不拉行情/K 线。用于手动平仓后的快速对账。
    pub async fn positions_only(&self) -> Result<Vec<PositionSnapshot>, ProviderError> {
        let value = self.get_json("/fapi/v3/positionRisk", &[], true).await?;
        let rows = value
            .as_array()
            .ok_or_else(|| ProviderError::InvalidData("持仓响应不是数组".into()))?;
        let mut positions = Vec::new();
        for row in rows {
            if let Some(position) = parse_position(row)? {
                positions.push(position);
            }
        }
        Ok(positions)
    }

    /// 单个标的的最新标记价，用于补记手动平仓的出场价。
    pub async fn mark_price(&self, symbol: &str) -> Result<f64, ProviderError> {
        if let Some(state) = crate::market_stream::fresh_mark(
            symbol,
            crate::market_stream::MARKET_STALE_MS,
            crate::now_millis(),
        ) {
            return Ok(state.mark_price);
        }
        let params = vec![("symbol".to_string(), symbol.to_string())];
        let value = self
            .get_json("/fapi/v1/premiumIndex", &params, true)
            .await?;
        number(&value, "markPrice")
    }

    /// 公开标记价：不依赖 API 凭证，供账户面板的高频刷新使用。
    pub async fn public_mark_price(&self, symbol: &str) -> Result<f64, ProviderError> {
        if let Some(state) = crate::market_stream::fresh_mark(
            symbol,
            crate::market_stream::MARKET_STALE_MS,
            crate::now_millis(),
        ) {
            return Ok(state.mark_price);
        }
        let params = vec![("symbol".to_string(), symbol.to_string())];
        let value = self
            .get_json("/fapi/v1/premiumIndex", &params, false)
            .await?;
        number(&value, "markPrice")
    }

    /// 全市场 24 小时成交额，供扫描按流动性筛选标的。
    pub async fn tickers_24h(&self) -> Result<Vec<ExchangeTicker>, ProviderError> {
        let cached = crate::market_stream::all_tickers();
        if !cached.is_empty() {
            return Ok(cached);
        }
        let value = self.get_json("/fapi/v1/ticker/24hr", &[], false).await?;
        parse_tickers_24h(&value)
    }

    /// 全市场买一/卖一，供扫描估算点差成本。
    /// 全市场范围超出已启用标的的 bookTicker 订阅集，保留 REST；已启用标的的盘口已走 book_stream。
    pub async fn book_tops(&self) -> Result<Vec<BookTop>, ProviderError> {
        let value = self
            .get_json("/fapi/v1/ticker/bookTicker", &[], false)
            .await?;
        parse_book_tops(&value)
    }

    /// 盘口 ±`band_bps` 范围内的名义深度合计（USD），供 universe 流动性闸门使用。
    /// 缺失或异常返回错误，由调用方记录为缺失，不得填 0 冒充有效深度。
    pub async fn depth_usd(&self, symbol: &str, band_bps: f64) -> Result<f64, ProviderError> {
        let value = self
            .get_json(
                "/fapi/v1/depth",
                &[
                    ("symbol".to_string(), symbol.to_string()),
                    ("limit".to_string(), "100".to_string()),
                ],
                false,
            )
            .await?;
        parse_depth_usd(&value, band_bps)
    }

    /// 结算周期（ms）：按 `/fapi/v1/fundingRate` 历史相邻两期时间差推断，
    /// 吸附到 1h / 4h / 8h；缓存 10 分钟，失败按 8h 兜底并 60 秒后重试。
    async fn funding_interval_ms(&self, symbol: &str, now_ms: i64) -> i64 {
        let key = format!("{}|{}", self.base_url, symbol);
        if let Some(interval) = cached_funding_interval(&key, now_ms) {
            return interval;
        }
        let value = self
            .get_json(
                "/fapi/v1/fundingRate",
                &[
                    ("symbol".to_string(), symbol.to_string()),
                    ("limit".to_string(), "2".to_string()),
                ],
                false,
            )
            .await;
        let interval = value.ok().and_then(|value| parse_funding_interval_ms(&value));
        match interval {
            Some(interval) => {
                store_funding_interval(key, interval, now_ms + FUNDING_INTERVAL_TTL_MS);
                interval
            }
            None => {
                store_funding_interval(
                    key,
                    crate::funding::EIGHT_HOUR_MS,
                    now_ms + FUNDING_INTERVAL_RETRY_MS,
                );
                crate::funding::EIGHT_HOUR_MS
            }
        }
    }

    /// 拉取 `/fapi/v1/fundingRate` 最近 `limit` 期历史（按时间升序）。
    /// 同时顺手刷新结算周期缓存，供分位、时段槽画像与快照归一共用。
    pub async fn funding_samples(
        &self,
        symbol: &str,
        limit: usize,
    ) -> Result<Vec<crate::funding::FundingPoint>, ProviderError> {
        let limit = limit.clamp(1, 1_000);
        let value = self
            .get_json(
                "/fapi/v1/fundingRate",
                &[
                    ("symbol".to_string(), symbol.to_string()),
                    ("limit".to_string(), limit.to_string()),
                ],
                false,
            )
            .await?;
        if let Some(interval) = parse_funding_interval_ms(&value) {
            store_funding_interval(
                format!("{}|{}", self.base_url, symbol),
                interval,
                crate::now_millis() + FUNDING_INTERVAL_TTL_MS,
            );
        }
        let points = parse_funding_history(&value);
        if points.is_empty() {
            Err(ProviderError::InvalidData("资金费历史不足".into()))
        } else {
            Ok(points)
        }
    }

    /// 最近 30 天资金费率的当前分位（[0,1]，含自身，先按结算周期折算到 8h）。
    /// `limit` 最大 1000；1h 合约 30 天最多 720 期，调用方应传 1000。
    /// 说明：runtime 直接使用 [`Self::funding_samples`] 同时算分位与时段槽画像。
    #[allow(dead_code)]
    pub async fn funding_percentile(
        &self,
        symbol: &str,
        limit: usize,
    ) -> Result<f64, ProviderError> {
        let points = self.funding_samples(symbol, limit).await?;
        let latest = points.last().map(|point| point.ts).unwrap_or(0);
        let as_of = crate::now_millis().max(latest);
        crate::funding::percentile_30d(&points, as_of, None)
            .ok_or_else(|| ProviderError::InvalidData("资金费历史不足".into()))
    }

    /// 全局（散户）多空账户比最新值，多空账户数之比。
    pub async fn global_long_short_ratio(&self, symbol: &str) -> Result<f64, ProviderError> {
        let value = self
            .get_json(
                "/futures/data/globalLongShortAccountRatio",
                &[
                    ("symbol".into(), symbol.to_string()),
                    ("period".into(), "1h".into()),
                    ("limit".into(), "1".into()),
                ],
                false,
            )
            .await?;
        parse_latest_ratio(&value, "longShortRatio")
            .ok_or_else(|| ProviderError::InvalidData("全局多空账户比缺失".into()))
    }

    /// 主动买入/卖出成交量比最新值；`period` 支持币安 futures/data 的周期集合。
    pub async fn taker_buy_sell_ratio(
        &self,
        symbol: &str,
        period: &str,
    ) -> Result<f64, ProviderError> {
        const PERIODS: [&str; 9] = ["5m", "15m", "30m", "1h", "2h", "4h", "6h", "12h", "1d"];
        if !PERIODS.contains(&period) {
            return Err(ProviderError::InvalidData(format!(
                "不支持的主动买卖比周期: {period}"
            )));
        }
        let value = self
            .get_json(
                "/futures/data/takerlongshortRatio",
                &[
                    ("symbol".into(), symbol.to_string()),
                    ("period".into(), period.to_string()),
                    ("limit".into(), "1".into()),
                ],
                false,
            )
            .await?;
        parse_latest_ratio(&value, "buySellRatio")
            .ok_or_else(|| ProviderError::InvalidData("主动买卖比缺失".into()))
    }

    /// 标记价相对指数价的基差百分比；升水为正、贴水为负。
    pub async fn index_basis_pct(&self, symbol: &str) -> Result<f64, ProviderError> {
        let value = self
            .get_json(
                "/fapi/v1/premiumIndex",
                &[("symbol".to_string(), symbol.to_string())],
                false,
            )
            .await?;
        let mark = number(&value, "markPrice")?;
        let index = number(&value, "indexPrice")?;
        if index <= 0.0 || !index.is_finite() || !mark.is_finite() {
            return Err(ProviderError::InvalidData("指数价格无效".into()));
        }
        Ok((mark - index) / index * 100.0)
    }

    /// 盘口原始档位，用于本地大单墙检测；返回 (bids, asks)，每档为 (价格, 数量)。
    pub async fn depth_levels(
        &self,
        symbol: &str,
        limit: usize,
    ) -> Result<(Vec<(f64, f64)>, Vec<(f64, f64)>), ProviderError> {
        let limit = limit.clamp(5, 1_000);
        let value = self
            .get_json(
                "/fapi/v1/depth",
                &[
                    ("symbol".to_string(), symbol.to_string()),
                    ("limit".to_string(), limit.to_string()),
                ],
                false,
            )
            .await?;
        parse_depth_levels(&value)
            .ok_or_else(|| ProviderError::InvalidData("盘口档位缺失或无效".into()))
    }

    /// 指定周期与标的的已收盘 K 线，供 NQ-QXQY 多周期特征使用。
    pub async fn klines_with_interval(
        &self,
        symbol: &str,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<CandleSnapshot>, ProviderError> {
        if crate::history::interval_ms(interval).is_none() {
            return Err(ProviderError::InvalidData(format!(
                "不支持的 K 线周期: {interval}"
            )));
        }
        if !(1..=1500).contains(&limit) {
            return Err(ProviderError::InvalidData(
                "K 线条数必须在 1..=1500 之间".into(),
            ));
        }
        let now_ms = crate::now_millis();
        if let Some(cached) = crate::market_stream::cached_candles(symbol, interval, limit) {
            return require_fresh_candles(symbol, interval, cached, crate::now_millis());
        }
        let value = self
            .get_json(
                "/fapi/v1/klines",
                &[
                    ("symbol".into(), symbol.to_string()),
                    ("interval".into(), interval.to_string()),
                    ("limit".into(), limit.to_string()),
                ],
                false,
            )
            .await?;
        let candles = parse_closed_candles(&value, now_ms)?;
        require_fresh_candles(symbol, interval, candles, crate::now_millis())
    }

    /// 指定标的的已收盘 K 线，周期沿用 provider 的 timeframe。
    /// 只返回已收盘 K 线，条数可能少于 limit（未收盘的最新一根会被剔除）。
    pub async fn klines(
        &self,
        symbol: &str,
        limit: usize,
    ) -> Result<Vec<CandleSnapshot>, ProviderError> {
        if !(1..=1500).contains(&limit) {
            return Err(ProviderError::InvalidData(
                "K 线条数必须在 1..=1500 之间".into(),
            ));
        }
        let now_ms = crate::now_millis();
        if let Some(cached) =
            crate::market_stream::cached_candles(symbol, &self.timeframe, limit)
        {
            return require_fresh_candles(symbol, &self.timeframe, cached, crate::now_millis());
        }
        let value = self
            .get_json(
                "/fapi/v1/klines",
                &[
                    ("symbol".into(), symbol.to_string()),
                    ("interval".into(), self.timeframe.clone()),
                    ("limit".into(), limit.to_string()),
                ],
                false,
            )
            .await?;
        let candles = parse_closed_candles(&value, now_ms)?;
        require_fresh_candles(symbol, &self.timeframe, candles, crate::now_millis())
    }

    /// 快照用原始 K 线：按 bar 收盘时间缓存，盘中重复扫描不再重复拉 250 根。
    async fn klines_for_snapshot(&self, symbol: &str, now_ms: i64) -> Result<Value, ProviderError> {
        let key = format!(
            "{}|{}|{}|{}",
            self.base_url, self.timeframe, symbol, SNAPSHOT_KLINE_LIMIT
        );
        if let Some(raw) = cached_klines(&key, now_ms) {
            return Ok(raw);
        }
        let value = self
            .get_json(
                "/fapi/v1/klines",
                &[
                    ("symbol".into(), symbol.to_string()),
                    ("interval".into(), self.timeframe.clone()),
                    ("limit".into(), SNAPSHOT_KLINE_LIMIT.to_string()),
                ],
                false,
            )
            .await?;
        if let Some(interval) = crate::history::interval_ms(&self.timeframe) {
            // 过期时间必须从「已收盘」的最后一根算起：用 i64::MAX 解析会把
            // 正在走的 bar 也算进来，它只有开盘几分钟的成交量，收盘后会被
            // 当成完整 bar 复用，导致信号审计量比虚低。
            if let Some(expires_ms) = kline_cache_expiry_ms(&value, now_ms, interval) {
                store_klines(key, &value, expires_ms);
            }
        }
        Ok(value)
    }

    /// 单个标的的完整快照：5 个公开接口并发拉取，WS 盘口新鲜时省掉 bookTicker。
    async fn market_snapshot(&self, symbol: &str) -> Result<MarketSnapshot, ProviderError> {
        let now_ms = crate::now_millis();
        let local_book =
            crate::book_stream::fresh_quote(self.book_enabled, self.book_stale_ms, symbol, now_ms);
        let local_mark =
            crate::market_stream::fresh_mark(symbol, crate::market_stream::MARKET_STALE_MS, now_ms);
        let local_volume = crate::market_stream::fresh_quote_volume(
            symbol,
            crate::market_stream::MARKET_STALE_MS,
            now_ms,
        );
        let interval_ms = crate::history::interval_ms(&self.timeframe)
            .ok_or_else(|| ProviderError::InvalidData("策略 K 线周期无效".into()))?;
        let local_candles =
            crate::market_stream::cached_candles(symbol, &self.timeframe, SNAPSHOT_KLINE_LIMIT)
                .filter(|candles| candles_are_fresh(candles, interval_ms, now_ms));
        let symbol_param = vec![("symbol".to_string(), symbol.to_string())];
        let ticker_fut = async {
            if local_mark.is_some() {
                Ok(None)
            } else {
                self.get_json("/fapi/v1/premiumIndex", &symbol_param, false)
                    .await
                    .map(Some)
            }
        };
        let quote_fut = async {
            if local_volume.is_some() {
                Ok(None)
            } else {
                self.get_json("/fapi/v1/ticker/24hr", &symbol_param, false)
                    .await
                    .map(Some)
            }
        };
        let oi_fut = async {
            Ok::<_, ProviderError>(
                self.get_json(
                    "/futures/data/openInterestHist",
                    &[
                        ("symbol".into(), symbol.to_string()),
                        ("period".into(), self.timeframe.clone()),
                        ("limit".into(), "2".into()),
                    ],
                    false,
                )
                .await
                .ok(),
            )
        };
        // OI 4h 暴增门禁固定用 1h 粒度，不能跟随策略周期漂移。
        let oi4h_fut = async {
            Ok::<_, ProviderError>(
                self.get_json(
                    "/futures/data/openInterestHist",
                    &[
                        ("symbol".into(), symbol.to_string()),
                        ("period".into(), "1h".into()),
                        ("limit".into(), "5".into()),
                    ],
                    false,
                )
                .await
                .ok(),
            )
        };
        // 大户多空持仓比：取最近 168 小时，用于计算当前值的历史分位。
        let top_ratio_fut = async {
            Ok::<_, ProviderError>(
                self.get_json(
                    "/futures/data/topLongShortPositionRatio",
                    &[
                        ("symbol".into(), symbol.to_string()),
                        ("period".into(), "1h".into()),
                        ("limit".into(), "168".into()),
                    ],
                    false,
                )
                .await
                .ok(),
            )
        };
        let klines_fut = async {
            if local_candles.is_some() {
                Ok(None)
            } else {
                self.klines_for_snapshot(symbol, now_ms).await.map(Some)
            }
        };
        let book_fut = async {
            match local_book {
                Some(_) => Ok(None),
                None => self
                    .get_json("/fapi/v1/ticker/bookTicker", &symbol_param, false)
                    .await
                    .map(Some),
            }
        };
        // 结算周期只用于把 lastFundingRate 折算到 8h；失败按 8h 兜底，不拖垮本轮快照。
        let funding_interval_fut = async {
            Ok::<_, ProviderError>(self.funding_interval_ms(symbol, now_ms).await)
        };
        let (ticker, quote, oi, oi4h, top_ratio, klines, book, funding_interval) =
            tokio::try_join!(
                ticker_fut,
                quote_fut,
                oi_fut,
                oi4h_fut,
                top_ratio_fut,
                klines_fut,
                book_fut,
                funding_interval_fut
            )?;

        let (mark_price, raw_funding_rate, next_funding_time_ms, timestamp) =
            if let Some(state) = local_mark {
                (
                    state.mark_price,
                    state.funding_rate,
                    state.next_funding_time,
                    state.ts / 1_000,
                )
            } else {
                let ticker = ticker
                    .as_ref()
                    .ok_or_else(|| ProviderError::InvalidData("标记价格数据缺失".into()))?;
                let mark_price = number(ticker, "markPrice")?;
                let timestamp = ticker["time"]
                    .as_i64()
                    .filter(|time| *time > 0)
                    .ok_or_else(|| ProviderError::InvalidData("标记价格时间无效".into()))?
                    / 1_000;
                // REST 回退拿不到结算时刻（0 = 不触发窗口回避）。
                (
                    mark_price,
                    number(ticker, "lastFundingRate")?,
                    0,
                    timestamp,
                )
            };
        // 跨标的比较统一折算到 8h：4h 合约 ×2、1h 合约 ×8、8h 不变。
        let funding_rate = crate::funding::rate_8h(raw_funding_rate, funding_interval);
        if mark_price <= 0.0 || !mark_price.is_finite() {
            return Err(ProviderError::InvalidData(format!(
                "{symbol} 标记价格或交易对无效"
            )));
        }
        let candles = match local_candles {
            Some(candles) => candles,
            None => parse_closed_candles(
                klines
                    .as_ref()
                    .ok_or_else(|| ProviderError::InvalidData("K 线数据缺失".into()))?,
                timestamp * 1_000,
            )?,
        };
        let check_now_ms = crate::now_millis();
        if !candles_are_fresh(&candles, interval_ms, check_now_ms) {
            let last = candles.last().map(|candle| candle.close_time).unwrap_or(0);
            return Err(ProviderError::InvalidData(format!(
                "{symbol} K 线过期：最后一根收盘 {last}，期望最新已收盘 {}",
                latest_closed_close_time(check_now_ms, interval_ms)
            )));
        }
        let quote_volume = match local_volume {
            Some(volume) => volume,
            None => {
                let quote = quote
                    .as_ref()
                    .ok_or_else(|| ProviderError::InvalidData("24 小时成交额数据缺失".into()))?;
                if quote["symbol"].as_str() != Some(symbol) {
                    return Err(ProviderError::InvalidData(format!(
                        "{symbol} 24 小时成交额标的无效"
                    )));
                }
                number(quote, "quoteVolume")?
            }
        };
        let (bid, ask, spread_bps) = match (local_book, book) {
            (Some((bid, ask, spread_bps)), _) => (bid, ask, spread_bps),
            (None, Some(book)) => {
                let bid = number(&book, "bidPrice")?;
                let ask = number(&book, "askPrice")?;
                if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask <= 0.0 || ask < bid {
                    return Err(ProviderError::InvalidData(format!(
                        "{symbol} 盘口买一/卖一无效"
                    )));
                }
                crate::book_stream::resolve_for_symbol(
                    self.book_enabled,
                    self.book_stale_ms,
                    symbol,
                    bid,
                    ask,
                    now_ms,
                )
            }
            (None, None) => {
                return Err(ProviderError::InvalidData(format!("{symbol} 盘口数据缺失")))
            }
        };
        let (open_interest, open_interest_change_pct) = oi
            .as_ref()
            .and_then(|payload| payload.as_array())
            .and_then(|rows| parse_open_interest_history(rows))
            .unwrap_or((0.0, f64::NAN));
        let open_interest_change_4h_pct = oi4h
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|rows| parse_open_interest_change_pct(rows, 4));
        let (top_position_ratio, top_position_ratio_pct) = top_ratio
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|rows| parse_top_position_ratio(rows))
            .map(|(ratio, pct)| (Some(ratio), pct))
            .unwrap_or((None, None));
        if quote_volume < 0.0 || candles.is_empty() {
            return Err(ProviderError::InvalidData(format!(
                "{symbol} 行情数据无效或 K 线不足"
            )));
        }
        Ok(MarketSnapshot {
            symbol: symbol.to_string(),
            mark_price,
            timestamp,
            quote_volume,
            funding_rate,
            next_funding_time_ms,
            funding_interval_ms: funding_interval,
            open_interest,
            open_interest_change_pct,
            open_interest_change_4h_pct,
            top_position_ratio,
            top_position_ratio_pct,
            bid,
            ask,
            spread_bps,
            candles,
        })
    }

    async fn get_json(
        &self,
        path: &str,
        params: &[(String, String)],
        signed: bool,
    ) -> Result<Value, ProviderError> {
        if signed && (self.api_key.trim().is_empty() || self.secret.trim().is_empty()) {
            return Err(ProviderError::Unavailable(
                "未配置交易所 API 凭证，公开 provider 不支持签名接口".into(),
            ));
        }
        let mut hosts = Vec::with_capacity(self.backup_urls.len() + 1);
        hosts.push(self.base_url.as_str());
        hosts.extend(self.backup_urls.iter().map(String::as_str));
        let attempts = hosts.len();
        let mut last_error = None;
        for host in hosts {
            match self.get_json_once(host, path, params, signed).await {
                Ok(value) => return Ok(value),
                // 传输错误/超时/5xx 可以换备用域名，签名请求每次尝试都会重新生成时间戳。
                Err(FetchError::Retryable(error)) => last_error = Some(error),
                // 4xx 属于认证/参数错误，重试其它域名没有意义。
                Err(FetchError::Fatal(error)) => return Err(error),
            }
        }
        Err(annotate_attempts(
            last_error
                .unwrap_or_else(|| ProviderError::Unavailable(format!("交易所请求失败 ({path})"))),
            attempts,
        ))
    }

    async fn get_json_once(
        &self,
        host: &str,
        path: &str,
        params: &[(String, String)],
        signed: bool,
    ) -> Result<Value, FetchError> {
        let timestamp = crate::now_millis();
        let cooldown = exchange_cooldown_remaining(host, timestamp);
        if cooldown > 0 {
            return Err(FetchError::Retryable(ProviderError::Unavailable(format!(
                "{host} 限流冷却中（剩余 {cooldown}s）"
            ))));
        }
        let query = if signed {
            let refs: Vec<(&str, &str)> = params
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            crate::sign::signed_query(&refs, &self.secret, timestamp, 5_000).wire
        } else {
            params
                .iter()
                .map(|(key, value)| format!("{}={}", key, crate::sign::urlencode_component(value)))
                .collect::<Vec<_>>()
                .join("&")
        };
        let url = format!("{host}{path}?{query}");
        let mut request = self.client.get(url).timeout(self.request_timeout);
        if signed {
            request = request.header("X-MBX-APIKEY", &self.api_key);
        }
        let transport_error = |error: reqwest::Error| {
            if error.is_timeout() {
                FetchError::Retryable(ProviderError::Timeout)
            } else {
                FetchError::Retryable(ProviderError::Unavailable(format!(
                    "交易所请求传输失败 ({path})"
                )))
            }
        };
        let response = request.send().await.map_err(transport_error)?;
        let status = response.status();
        if status.as_u16() == 418 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<i64>().ok());
            let seconds = note_exchange_ban(host, crate::now_millis(), retry_after);
            return Err(FetchError::Retryable(ProviderError::Unavailable(format!(
                "交易所 IP 被限流（HTTP 418，{host}），{seconds}s 内暂停对外请求"
            ))));
        }
        if status.as_u16() == 429 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<i64>().ok());
            let seconds = note_exchange_rate_limit(host, crate::now_millis(), retry_after);
            return Err(FetchError::Retryable(ProviderError::Unavailable(format!(
                "交易所请求频率/权重超限（HTTP 429，{host}），{seconds}s 内暂停请求"
            ))));
        }
        if status.is_client_error() {
            return Err(FetchError::Fatal(ProviderError::Unavailable(format!(
                "交易所请求失败 ({path}, HTTP {status})"
            ))));
        }
        if !status.is_success() {
            return Err(FetchError::Retryable(ProviderError::Unavailable(format!(
                "交易所请求失败 ({path}, HTTP {status})"
            ))));
        }
        let body = response.bytes().await.map_err(transport_error)?;
        serde_json::from_slice(&body).map_err(|_| {
            FetchError::Fatal(ProviderError::InvalidData(format!(
                "交易所响应不是合法 JSON ({path})"
            )))
        })
    }
}

/// 单次域名尝试的失败分类：只有可重试的失败才会切换到备用域名。
enum FetchError {
    Retryable(ProviderError),
    Fatal(ProviderError),
}

/// 全部域名失败后保留最后一个错误，并在错误信息中给出尝试过的域名数。
fn annotate_attempts(error: ProviderError, attempts: usize) -> ProviderError {
    if attempts <= 1 {
        return error;
    }
    match error {
        ProviderError::Unavailable(message) => {
            ProviderError::Unavailable(format!("{message}，已尝试 {attempts} 个域名"))
        }
        ProviderError::Timeout => {
            tracing::warn!(attempts, "交易所所有域名请求均超时");
            ProviderError::Timeout
        }
        other => other,
    }
}

/// 从 `data` 配置组按交易环境读取备用域名；缺失或类型不符时返回空列表。
pub fn configured_backup_urls(data: &Value, mode: &str) -> Vec<String> {
    let key = if mode == "live" {
        "backup_base_urls"
    } else {
        "demo_backup_urls"
    };
    data.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl SnapshotProvider for BinanceProvider {
    fn snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TradingSnapshot, ProviderError>> + Send + '_>> {
        Box::pin(async move {
            use futures_util::StreamExt;
            let mut indexed: Vec<(usize, String, Result<MarketSnapshot, ProviderError>)> =
                futures_util::stream::iter(self.symbols.iter().cloned().enumerate().map(
                    |(index, symbol)| async move {
                        let result = self.market_snapshot(&symbol).await;
                        (index, symbol, result)
                    },
                ))
                .buffer_unordered(SNAPSHOT_SYMBOL_CONCURRENCY)
                .collect()
                .await;
            // 并发完成顺序不稳定：按配置顺序还原，保持快照可复现。
            indexed.sort_by_key(|(index, _, _)| *index);
            // 单个标的的行情源失败不应拖垮整轮：能拿到 WS 缓存的标的继续用，
            // 缺数据的标的跳过并在日志里保留原因，避免一个 418 让引擎整轮停摆。
            let mut markets = Vec::with_capacity(indexed.len());
            let mut failures = Vec::new();
            for (_, symbol, result) in indexed {
                match result {
                    Ok(market) => markets.push(market),
                    Err(error) => failures.push(format!("{symbol}: {error:?}")),
                }
            }
            if markets.is_empty() {
                return Err(ProviderError::Unavailable(format!(
                    "全部标的行情不可用：{}",
                    failures.join("；")
                )));
            }
            if !failures.is_empty() {
                tracing::warn!(
                    skipped = failures.len(),
                    details = %failures.join("；"),
                    "部分标的行情快照不可用，本轮跳过"
                );
            }
            if self.public_book.is_some() {
                let (account, positions, open_orders) = self.local_book("demo")?;
                return Ok(TradingSnapshot {
                    markets,
                    account,
                    positions,
                    open_orders,
                });
            }
            // 用户数据流缓存新鲜时直接复用，避免每轮 REST 拉账户/持仓/挂单。
            // 任一项过期都会让 snapshot() 返回 None，回退下面的 REST 快照。
            if crate::user_stream::env_matches(true) {
                if let Some((account, positions, open_orders)) =
                    crate::user_stream::snapshot(crate::now_millis())
                {
                    return Ok(TradingSnapshot {
                        markets,
                        account,
                        positions,
                        open_orders,
                    });
                }
            }
            let (account, positions_value, orders) = tokio::try_join!(
                self.get_json("/fapi/v3/account", &[], true),
                self.get_json("/fapi/v3/positionRisk", &[], true),
                self.get_json("/fapi/v1/openOrders", &[], true),
            )?;
            let equity = number(&account, "totalMarginBalance")?;
            let available_balance = number(&account, "availableBalance")?;
            let wallet = number(&account, "totalWalletBalance").unwrap_or(equity);
            // 已占用保证金：持仓初始保证金 + 挂单初始保证金。用于识别可用余额快照异常。
            let margin_used = number(&account, "totalInitialMargin").unwrap_or(0.0)
                + number(&account, "totalOpenOrderInitialMargin").unwrap_or(0.0);
            let rows = positions_value
                .as_array()
                .ok_or_else(|| ProviderError::InvalidData("持仓响应不是数组".into()))?;
            let mut positions = Vec::new();
            for row in rows {
                if let Some(position) = parse_position(row)? {
                    positions.push(position);
                }
            }
            let open_orders = orders
                .as_array()
                .ok_or_else(|| ProviderError::InvalidData("未结订单响应不是数组".into()))?
                .iter()
                .map(parse_open_order)
                .collect::<Result<Vec<_>, _>>()?;
            let available_balance = sane_available(equity, available_balance, margin_used);
            let account = AccountSnapshot {
                equity,
                wallet,
                available_balance,
            };
            // REST 全量快照作为用户数据流的冷启动种子；之后事件增量更新。
            crate::user_stream::store_snapshot(&account, &positions, &open_orders);
            Ok(TradingSnapshot {
                markets,
                account,
                positions,
                open_orders,
            })
        })
    }
}

/// 可用余额异常回退：当可用余额低于权益 10%，且明显低于「权益 - 已占用保证金」时，
/// 视为快照异常，按账面可用回退，避免用零头开出 1u 小仓。
fn sane_available(equity: f64, available: f64, margin_used: f64) -> f64 {
    let fallback = (equity - margin_used.max(0.0)).max(0.0);
    if !available.is_finite() || available <= 0.0 {
        return fallback;
    }
    if equity > 0.0 && available < equity * 0.1 && available < fallback * 0.5 {
        tracing::warn!(
            equity,
            available,
            margin_used,
            fallback,
            "可用余额显著低于权益与已占用保证金，按快照异常回退"
        );
        return fallback;
    }
    available
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct CandleMetrics {
    pub atr: f64,
    pub atr_pct: f64,
    pub vol_ratio: f64,
}

/// Mirrors legacy 内核（已退役） `indicators.atr` and the rolling volume ratio used by strategy features.
pub fn candle_metrics(candles: &[CandleSnapshot], atr_period: usize) -> Option<CandleMetrics> {
    if atr_period == 0 || candles.len() <= atr_period || candles.len() < 20 {
        return None;
    }
    let start = candles.len() - atr_period - 1;
    let range_sum: f64 = candles[start..]
        .windows(2)
        .map(|pair| {
            let current = &pair[1];
            (current.high - current.low)
                .max((current.high - pair[0].close).abs())
                .max((current.low - pair[0].close).abs())
        })
        .sum();
    let atr = range_sum / atr_period as f64;
    let last = candles.last()?;
    let recent = &candles[candles.len() - 20..];
    let average_volume = recent
        .iter()
        .map(|candle| candle.volume / 20.0)
        .sum::<f64>();
    let atr_pct = atr / last.close * 100.0;
    let vol_ratio = if average_volume > 0.0 {
        last.volume / average_volume
    } else {
        0.0
    };
    if !atr_pct.is_finite() || !vol_ratio.is_finite() {
        return None;
    }
    let round4 = |value: f64| (value * 10_000.0).round_ties_even() / 10_000.0;
    Some(CandleMetrics {
        atr,
        atr_pct: round4(atr_pct),
        vol_ratio: round4(vol_ratio),
    })
}

/// 最新一根应已收盘 bar 的 close_time（毫秒，Binance close_time 为区间末 - 1ms）。
pub(crate) fn latest_closed_close_time(now_ms: i64, interval_ms: i64) -> i64 {
    let interval = interval_ms.max(1);
    (now_ms / interval) * interval - 1
}

/// 交易所收盘推送/接口同步的容忍延迟：最多 60 秒，短周期按 1/4 周期收敛。
pub(crate) fn freshness_slack_ms(interval_ms: i64) -> i64 {
    60_000.min(interval_ms.max(1) / 4).max(1_000)
}

/// 收盘 K 线序列是否已包含当前时间应存在的最新已收盘 bar。
/// 缺最新 bar（哪怕只缺一根）都视为过期，不能继续用于交易决策。
pub(crate) fn candles_are_fresh(
    candles: &[CandleSnapshot],
    interval_ms: i64,
    now_ms: i64,
) -> bool {
    let Some(last) = candles.last() else {
        return false;
    };
    if last.close_time <= 0 || last.close_time >= now_ms {
        return false;
    }
    let expected = latest_closed_close_time(now_ms, interval_ms);
    last.close_time >= expected.saturating_sub(freshness_slack_ms(interval_ms))
}

fn require_fresh_candles(
    symbol: &str,
    interval: &str,
    candles: Vec<CandleSnapshot>,
    now_ms: i64,
) -> Result<Vec<CandleSnapshot>, ProviderError> {
    let interval_ms = crate::history::interval_ms(interval)
        .ok_or_else(|| ProviderError::InvalidData(format!("不支持的 K 线周期: {interval}")))?;
    if !candles_are_fresh(&candles, interval_ms, now_ms) {
        let last = candles.last().map(|candle| candle.close_time).unwrap_or(0);
        return Err(ProviderError::InvalidData(format!(
            "{symbol} {interval} K 线过期：最后一根收盘 {last}，期望最新已收盘 {}",
            latest_closed_close_time(now_ms, interval_ms)
        )));
    }
    Ok(candles)
}

/// 原始 K 线缓存的过期时间：最后一根「已收盘」bar 的下一根收盘时刻。
///
/// 不能把正在走的 bar 计入：它在响应里的成交量只是开盘几分钟的部分量，
/// 等它收盘后被当成完整 bar 复用，量比会虚低。
fn kline_cache_expiry_ms(raw: &Value, now_ms: i64, interval_ms: i64) -> Option<i64> {
    let closed = parse_closed_candles(raw, now_ms).ok()?;
    let last = closed.last()?;
    Some(last.close_time.saturating_add(interval_ms.max(1)))
}

fn parse_closed_candles(value: &Value, now_ms: i64) -> Result<Vec<CandleSnapshot>, ProviderError> {
    let rows = value
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("K 线响应不是数组".into()))?;
    let mut candles = Vec::with_capacity(rows.len());
    let mut previous_close_time = 0_i64;
    for row in rows {
        let fields = row
            .as_array()
            .ok_or_else(|| ProviderError::InvalidData("K 线行不是数组".into()))?;
        if fields.len() < 7 {
            return Err(ProviderError::InvalidData("K 线字段不足".into()));
        }
        let timestamp = |index: usize| {
            fields[index]
                .as_i64()
                .ok_or_else(|| ProviderError::InvalidData("K 线时间无效".into()))
        };
        let numeric = |index: usize| {
            fields[index]
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .or_else(|| fields[index].as_f64())
                .filter(|value| value.is_finite())
                .ok_or_else(|| ProviderError::InvalidData("K 线价量无效".into()))
        };
        let close_time = timestamp(6)?;
        if close_time >= now_ms {
            continue;
        }
        let open = numeric(1)?;
        let high = numeric(2)?;
        let low = numeric(3)?;
        let close = numeric(4)?;
        let volume = numeric(5)?;
        if timestamp(0)? >= close_time
            || close_time <= previous_close_time
            || low <= 0.0
            || high < low
            || open < low
            || open > high
            || close < low
            || close > high
            || volume < 0.0
        {
            return Err(ProviderError::InvalidData("K 线 OHLCV 或顺序无效".into()));
        }
        previous_close_time = close_time;
        candles.push(CandleSnapshot {
            close_time,
            open,
            high,
            low,
            close,
            volume,
        });
    }
    Ok(candles)
}

pub fn parse_tickers_24h(value: &Value) -> Result<Vec<ExchangeTicker>, ProviderError> {
    let rows = value
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("全市场 24 小时行情响应不是数组".into()))?;
    if rows.is_empty() {
        return Err(ProviderError::InvalidData("全市场行情无有效行".into()));
    }
    let mut tickers = Vec::with_capacity(rows.len());
    let mut skipped = 0_usize;
    for row in rows {
        let Some(symbol) = row["symbol"].as_str().filter(|symbol| !symbol.is_empty()) else {
            skipped += 1;
            continue;
        };
        // 单行缺字段/非有限/负成交额只跳过该行，不能让整批行情失败。
        let Ok(quote_volume) = number(row, "quoteVolume") else {
            skipped += 1;
            continue;
        };
        if !quote_volume.is_finite() || quote_volume < 0.0 {
            skipped += 1;
            continue;
        }
        tickers.push(ExchangeTicker {
            symbol: symbol.to_string(),
            quote_volume,
        });
    }
    if tickers.is_empty() {
        return Err(ProviderError::InvalidData("全市场行情无有效行".into()));
    }
    if skipped > 0 {
        tracing::warn!(skipped, "24 小时行情存在非法行，已跳过");
    }
    Ok(tickers)
}

/// 解析 `/fapi/v1/fundingRate` 历史：按 `fundingTime` 升序，过滤非法行。
pub fn parse_funding_history(value: &Value) -> Vec<crate::funding::FundingPoint> {
    let Some(rows) = value.as_array() else {
        return Vec::new();
    };
    let mut points: Vec<crate::funding::FundingPoint> = rows
        .iter()
        .filter_map(|row| {
            let ts = row["fundingTime"]
                .as_i64()
                .or_else(|| row["fundingTime"].as_str()?.trim().parse::<i64>().ok())?;
            let rate = row["fundingRate"]
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
                .or_else(|| row["fundingRate"].as_f64())?;
            (ts > 0 && rate.is_finite()).then_some(crate::funding::FundingPoint { ts, rate })
        })
        .collect();
    points.sort_by_key(|point| point.ts);
    points
}

/// 由 `/fapi/v1/fundingRate` 最近两期时间差推断结算周期（ms）。
pub fn parse_funding_interval_ms(value: &Value) -> Option<i64> {
    let points = parse_funding_history(value);
    let last = points.last()?;
    let prev = points.len().checked_sub(2).map(|index| points[index].ts)?;
    Some(crate::funding::interval_ms(Some(prev), last.ts))
}

/// 当前资金费率的固定 30 天窗口分位（含自身）：窗口内每一期先按各自结算周期
/// 折算到 8h，窗口内不足 30 期视为缺失。
#[allow(dead_code)]
pub fn parse_funding_percentile(value: &Value) -> Option<f64> {
    let points = parse_funding_history(value);
    let latest = points.last()?.ts;
    // 交易所时钟可能略快于本机；用两者较大值作截止，避免丢掉最新一期。
    let as_of = crate::now_millis().max(latest);
    crate::funding::percentile_30d(&points, as_of, None)
}

/// 解析 `/fapi/v1/depth` 响应，累计中间价 ±`band_bps` 范围内的名义深度。
/// 只统计有效价位；空盘口或没有落在带宽内的档位视为缺失。
pub fn parse_depth_usd(value: &Value, band_bps: f64) -> Result<f64, ProviderError> {
    if !band_bps.is_finite() || band_bps <= 0.0 {
        return Err(ProviderError::InvalidData("深度带宽必须为正".into()));
    }
    let bids = value["bids"]
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("盘口买盘不是数组".into()))?;
    let asks = value["asks"]
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("盘口卖盘不是数组".into()))?;
    let best_bid = bids
        .first()
        .and_then(depth_level)
        .map(|(price, _)| price)
        .ok_or_else(|| ProviderError::InvalidData("盘口缺少有效买一".into()))?;
    let best_ask = asks
        .first()
        .and_then(depth_level)
        .map(|(price, _)| price)
        .ok_or_else(|| ProviderError::InvalidData("盘口缺少有效卖一".into()))?;
    if best_bid <= 0.0 || best_ask <= 0.0 || best_ask < best_bid {
        return Err(ProviderError::InvalidData("盘口买卖价无效".into()));
    }
    let mid = (best_bid + best_ask) / 2.0;
    let band = mid * band_bps / 10_000.0;
    let mut depth = 0.0;
    for (rows, is_bid) in [(bids, true), (asks, false)] {
        for row in rows {
            let Some((price, qty)) = depth_level(row) else {
                continue;
            };
            if price <= 0.0 || qty <= 0.0 {
                continue;
            }
            let within = if is_bid {
                price <= mid && price >= mid - band
            } else {
                price >= mid && price <= mid + band
            };
            if within {
                depth += price * qty;
            }
        }
    }
    if !depth.is_finite() || depth <= 0.0 {
        return Err(ProviderError::InvalidData("盘口深度为空".into()));
    }
    Ok(depth)
}

/// 解析 `/fapi/v1/depth` 的原始档位，供本地大单墙检测使用。
fn parse_depth_levels(value: &Value) -> Option<(Vec<(f64, f64)>, Vec<(f64, f64)>)> {
    let levels = |rows: &Value| -> Option<Vec<(f64, f64)>> {
        let rows = rows.as_array()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Some((price, qty)) = depth_level(row) else {
                continue;
            };
            if price > 0.0 && qty > 0.0 && price.is_finite() && qty.is_finite() {
                out.push((price, qty));
            }
        }
        (!out.is_empty()).then_some(out)
    };
    Some((levels(value.get("bids")?)?, levels(value.get("asks")?)?))
}

fn depth_level(row: &Value) -> Option<(f64, f64)> {
    let price = level_number(row.get(0)?)?;
    let qty = level_number(row.get(1)?)?;
    Some((price, qty))
}

fn level_number(value: &Value) -> Option<f64> {
    value
        .as_str()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .or_else(|| value.as_f64())
        .filter(|value| value.is_finite())
}

pub fn parse_book_tops(value: &Value) -> Result<Vec<BookTop>, ProviderError> {
    let rows = value
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("全市场盘口响应不是数组".into()))?;
    if rows.is_empty() {
        return Err(ProviderError::InvalidData("全市场行情无有效行".into()));
    }
    let mut tops = Vec::with_capacity(rows.len());
    let mut skipped = 0_usize;
    for row in rows {
        let Some(symbol) = row["symbol"].as_str().filter(|symbol| !symbol.is_empty()) else {
            skipped += 1;
            continue;
        };
        // 休市/异常标的常返回 0 或交叉盘口，逐行跳过而不是整批失败。
        let (Ok(bid), Ok(ask)) = (number(row, "bidPrice"), number(row, "askPrice")) else {
            skipped += 1;
            continue;
        };
        if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask <= 0.0 || ask < bid {
            skipped += 1;
            continue;
        }
        let mid = (bid + ask) / 2.0;
        let spread_bps = (ask - bid) / mid * 10_000.0;
        tops.push(BookTop {
            symbol: symbol.to_string(),
            bid,
            ask,
            spread_bps,
        });
    }
    if tops.is_empty() {
        return Err(ProviderError::InvalidData("全市场行情无有效行".into()));
    }
    if skipped > 0 {
        tracing::warn!(skipped, "全市场盘口存在非法行，已跳过");
    }
    Ok(tops)
}

fn parse_balance_snapshot(value: &Value) -> Result<AccountSnapshot, ProviderError> {
    let rows = value
        .as_array()
        .ok_or_else(|| ProviderError::InvalidData("账户余额响应不是数组".into()))?;
    let row = rows
        .iter()
        .find(|row| row["asset"].as_str() == Some("USDT"))
        .or_else(|| rows.first())
        .ok_or_else(|| ProviderError::InvalidData("账户余额响应为空".into()))?;
    let wallet = number(row, "balance")?;
    let available_balance = number(row, "availableBalance").unwrap_or(wallet);
    let unrealized = number(row, "crossUnPnl").unwrap_or(0.0);
    let equity = wallet + unrealized;
    let available_balance = if available_balance.is_finite() && available_balance > 0.0 {
        available_balance
    } else {
        equity.max(0.0)
    };
    Ok(AccountSnapshot {
        equity,
        wallet,
        available_balance,
    })
}

fn number(value: &Value, key: &str) -> Result<f64, ProviderError> {
    value[key]
        .as_str()
        .and_then(|v| v.parse().ok())
        .or_else(|| value[key].as_f64())
        .filter(|v: &f64| v.is_finite())
        .ok_or_else(|| ProviderError::InvalidData(format!("账户字段 {key} 无效")))
}

fn parse_open_interest_history(rows: &[Value]) -> Option<(f64, f64)> {
    let values: Vec<f64> = rows
        .iter()
        .filter_map(|row| {
            row.get("sumOpenInterest")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
        })
        .collect();
    let last = *values.last()?;
    let previous = *values.get(values.len().checked_sub(2)?)?;
    Some((last, (last - previous) / previous * 100.0))
}

/// 从 1h OI 历史计算最近 `hours` 小时的变化百分比；不足 `hours+1` 行返回 None。
fn parse_open_interest_change_pct(rows: &[Value], hours: usize) -> Option<f64> {
    let values: Vec<f64> = rows
        .iter()
        .filter_map(|row| {
            row.get("sumOpenInterest")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
        })
        .collect();
    if values.len() < hours + 1 {
        return None;
    }
    let last = *values.last()?;
    let base = *values.get(values.len() - 1 - hours)?;
    Some((last - base) / base * 100.0)
}

/// 币安 futures/data 序列的最后一个比率值；字段可能是字符串或数字。
fn parse_latest_ratio(rows: &Value, field: &str) -> Option<f64> {
    let row = rows.as_array()?.last()?;
    let ratio = row.get(field).and_then(|value| {
        value
            .as_str()
            .and_then(|text| text.parse::<f64>().ok())
            .or_else(|| value.as_f64())
    })?;
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

/// 大户多空持仓比：返回 (当前值, 最近窗口分位)。
/// 分位需要至少 24 个 1h 样本；样本不足时仍返回当前值，分位为 None。
fn parse_top_position_ratio(rows: &[Value]) -> Option<(f64, Option<f64>)> {
    let mut points: Vec<(i64, f64)> = rows
        .iter()
        .filter_map(|row| {
            let ts = row.get("timestamp").and_then(Value::as_i64)?;
            let ratio = row
                .get("longShortRatio")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .or_else(|| row.get("longShortRatio").and_then(Value::as_f64))?;
            (ratio.is_finite() && ratio > 0.0).then_some((ts, ratio))
        })
        .collect();
    if points.is_empty() {
        return None;
    }
    points.sort_by_key(|(ts, _)| *ts);
    let current = points.last()?.1;
    let percentile = (points.len() >= 24).then(|| {
        let below = points.iter().filter(|(_, value)| *value <= current).count();
        below as f64 / points.len() as f64
    });
    Some((current, percentile))
}

fn parse_open_order(value: &Value) -> Result<OpenOrderSnapshot, ProviderError> {
    let text = |key: &str| {
        value[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::InvalidData(format!("未结订单字段 {key} 无效")))
    };
    let order_id = value["orderId"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| ProviderError::InvalidData("未结订单 ID 无效".into()))?;
    let side = text("side")?;
    let status = text("status")?;
    let original_qty = number(value, "origQty")?;
    let executed_qty = number(value, "executedQty")?;
    let price = number(value, "price")?;
    let stop_price = number(value, "stopPrice")?;
    if !matches!(side.as_str(), "BUY" | "SELL")
        || !matches!(status.as_str(), "NEW" | "PARTIALLY_FILLED")
        || original_qty <= 0.0
        || executed_qty < 0.0
        || executed_qty > original_qty
        || price < 0.0
        || stop_price < 0.0
        || !price.is_finite()
        || !stop_price.is_finite()
    {
        return Err(ProviderError::InvalidData(
            "未结订单方向、状态或价量无效".into(),
        ));
    }
    Ok(OpenOrderSnapshot {
        symbol: text("symbol")?,
        order_id,
        client_order_id: text("clientOrderId")?,
        side,
        order_type: text("type")?,
        status,
        original_qty,
        executed_qty,
        price,
        stop_price,
        reduce_only: value["reduceOnly"]
            .as_bool()
            .ok_or_else(|| ProviderError::InvalidData("未结订单 reduceOnly 无效".into()))?,
    })
}

fn parse_position(value: &Value) -> Result<Option<PositionSnapshot>, ProviderError> {
    let qty = number(value, "positionAmt")?;
    if qty == 0.0 {
        return Ok(None);
    }
    let symbol = value["symbol"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProviderError::InvalidData("持仓缺少 symbol".into()))?;
    let entry_price = number(value, "entryPrice")?;
    if !entry_price.is_finite() || entry_price <= 0.0 {
        return Err(ProviderError::InvalidData("持仓开仓价无效".into()));
    }
    Ok(Some(PositionSnapshot {
        symbol: symbol.into(),
        side: if qty > 0.0 { "long" } else { "short" }.into(),
        qty: qty.abs(),
        entry_price,
    }))
}

#[cfg(test)]
mod tests;
