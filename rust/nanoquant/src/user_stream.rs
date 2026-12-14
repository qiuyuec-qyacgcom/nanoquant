//! 币安用户数据流：listenKey 生命周期 + ACCOUNT_UPDATE / ORDER_TRADE_UPDATE 缓存。
//!
//! 币安 U 本位永续的账户/持仓/订单变更可以通过用户数据流实时获得；下单、撤单、
//! 设置杠杆等写操作没有 WS 指令接口，仍走 REST。本模块只维护只读缓存：
//! - `ACCOUNT_UPDATE` 更新持仓缓存并标记账户需要刷新（权益/可用仍由 REST 校准）；
//! - `ORDER_TRADE_UPDATE` 更新未结订单缓存；
//! - listenKey 每 30 分钟续期，断线自动重建。
//!
//! 缓存必须带时间戳；任何数据过期都让调用方回退 REST，避免用旧仓位做交易决策。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use crate::db::Db;
use crate::providers::{AccountSnapshot, OpenOrderSnapshot, PositionSnapshot};

const KEEPALIVE: Duration = Duration::from_secs(30 * 60);
const IDLE_CHECK: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const ACCOUNT_STALE_MS: i64 = 30_000;
// 用户流只在变更时推送；缓存有效期不能按秒算，否则持仓/挂单长期不变会误回退 REST。
const POSITION_STALE_MS: i64 = 60_000;
const ORDER_STALE_MS: i64 = 60_000;

#[derive(Debug, Clone)]
struct PositionState {
    symbol: String,
    side: String,
    qty: f64,
    entry_price: f64,
}

#[derive(Debug, Clone)]
struct OrderState {
    snapshot: OpenOrderSnapshot,
}

fn account_cache() -> &'static RwLock<Option<(AccountSnapshot, i64)>> {
    static CACHE: OnceLock<RwLock<Option<(AccountSnapshot, i64)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

fn position_cache() -> &'static RwLock<(HashMap<String, PositionState>, i64)> {
    static CACHE: OnceLock<RwLock<(HashMap<String, PositionState>, i64)>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new((HashMap::new(), 0)))
}

fn order_cache() -> &'static RwLock<(HashMap<i64, OrderState>, i64)> {
    static CACHE: OnceLock<RwLock<(HashMap<i64, OrderState>, i64)>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new((HashMap::new(), 0)))
}

fn env_state() -> &'static RwLock<String> {
    static ENV: OnceLock<RwLock<String>> = OnceLock::new();
    ENV.get_or_init(|| RwLock::new(String::new()))
}

fn account_dirty() -> &'static AtomicBool {
    static DIRTY: OnceLock<AtomicBool> = OnceLock::new();
    DIRTY.get_or_init(|| AtomicBool::new(true))
}

fn normalize_env(mode: &str) -> &'static str {
    if mode == "live" {
        "live"
    } else {
        "demo"
    }
}

fn ws_url(env: &str, listen_key: &str) -> String {
    let host = if env == "live" {
        "wss://fstream.binance.com/ws"
    } else {
        "wss://stream.binancefuture.com/ws"
    };
    format!("{host}/{listen_key}")
}

pub fn env_matches(live: bool) -> bool {
    env_state()
        .read()
        .map(|env| (env.as_str() == "live") == live)
        .unwrap_or(false)
}

/// 标记账户需要刷新；下一次账户任务会立即走一次 REST 校准权益/可用。
pub fn mark_account_dirty() {
    account_dirty().store(true, Ordering::Relaxed);
}

#[cfg(test)]
pub fn take_account_dirty() -> bool {
    account_dirty().swap(false, Ordering::Relaxed)
}

pub fn is_account_dirty() -> bool {
    account_dirty().load(Ordering::Relaxed)
}

pub fn clear_account_dirty() {
    account_dirty().store(false, Ordering::Relaxed);
}

/// 账户 REST 刷新成功后写入缓存，供 providers 快照复用。
pub fn store_account(account: &AccountSnapshot) {
    if let Ok(mut cache) = account_cache().write() {
        *cache = Some((account.clone(), crate::now_millis()));
    }
    clear_account_dirty();
}

/// REST 全量快照成功后灌入缓存；之后由用户数据流增量更新。
pub fn store_snapshot(
    account: &AccountSnapshot,
    positions: &[PositionSnapshot],
    open_orders: &[OpenOrderSnapshot],
) {
    let now = crate::now_millis();
    store_account(account);
    if let Ok(mut cache) = position_cache().write() {
        cache.0.clear();
        for position in positions {
            cache.0.insert(
                position.symbol.clone(),
                PositionState {
                    symbol: position.symbol.clone(),
                    side: position.side.clone(),
                    qty: position.qty,
                    entry_price: position.entry_price,
                },
            );
        }
        cache.1 = now;
    }
    if let Ok(mut cache) = order_cache().write() {
        cache.0.clear();
        for order in open_orders {
            cache.0.insert(
                order.order_id,
                OrderState {
                    snapshot: order.clone(),
                },
            );
        }
        cache.1 = now;
    }
}

pub fn account_snapshot(now_ms: i64) -> Option<AccountSnapshot> {
    if is_account_dirty() {
        return None;
    }
    let cache = account_cache().read().ok()?;
    let (account, ts) = cache.as_ref()?;
    (now_ms.saturating_sub(*ts) <= ACCOUNT_STALE_MS).then(|| account.clone())
}

pub fn positions(now_ms: i64) -> Option<Vec<PositionSnapshot>> {
    let cache = position_cache().read().ok()?;
    let (map, ts) = &*cache;
    if now_ms.saturating_sub(*ts) > POSITION_STALE_MS {
        return None;
    }
    Some(
        map.values()
            .filter(|position| position.qty.is_finite() && position.qty > 0.0)
            .map(|position| PositionSnapshot {
                symbol: position.symbol.clone(),
                side: position.side.clone(),
                qty: position.qty,
                entry_price: position.entry_price,
            })
            .collect(),
    )
}

pub fn open_orders(now_ms: i64) -> Option<Vec<OpenOrderSnapshot>> {
    let cache = order_cache().read().ok()?;
    let (map, ts) = &*cache;
    if now_ms.saturating_sub(*ts) > ORDER_STALE_MS {
        return None;
    }
    Some(map.values().map(|order| order.snapshot.clone()).collect())
}

/// providers 快照使用：账户、持仓、订单任一过期返回 None，调用方回退 REST。
pub fn snapshot(
    now_ms: i64,
) -> Option<(
    AccountSnapshot,
    Vec<PositionSnapshot>,
    Vec<OpenOrderSnapshot>,
)> {
    let account = account_snapshot(now_ms)?;
    let positions = positions(now_ms)?;
    let orders = open_orders(now_ms)?;
    Some((account, positions, orders))
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(|item| {
            item.as_f64()
                .or_else(|| item.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
        .filter(|number| number.is_finite())
}

fn parse_account_update(raw: &str) -> Option<Vec<PositionState>> {
    let message: Value = serde_json::from_str(raw).ok()?;
    let data = message.get("data").unwrap_or(&message);
    if data.get("e").and_then(Value::as_str) != Some("ACCOUNT_UPDATE") {
        return None;
    }

    let positions = data
        .get("a")
        .and_then(|account| account.get("P"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let symbol = row.get("s")?.as_str()?.to_uppercase();
                    let amount = number(row, "pa")?;
                    if amount == 0.0 {
                        return Some(PositionState {
                            symbol,
                            side: "flat".into(),
                            qty: 0.0,
                            entry_price: 0.0,
                        });
                    }
                    let side = row
                        .get("ps")
                        .and_then(Value::as_str)
                        .map(|side| match side {
                            "LONG" => "long".to_string(),
                            "SHORT" => "short".to_string(),
                            _ => {
                                if amount >= 0.0 {
                                    "long".into()
                                } else {
                                    "short".into()
                                }
                            }
                        })
                        .unwrap_or_else(|| {
                            if amount >= 0.0 {
                                "long".to_string()
                            } else {
                                "short".to_string()
                            }
                        });
                    Some(PositionState {
                        symbol,
                        side,
                        qty: amount.abs(),
                        entry_price: number(row, "ep").unwrap_or(0.0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    mark_account_dirty();
    Some(positions)
}

fn parse_order_update(raw: &str) -> Option<Option<OrderState>> {
    let message: Value = serde_json::from_str(raw).ok()?;
    let data = message.get("data").unwrap_or(&message);
    if data.get("e").and_then(Value::as_str) != Some("ORDER_TRADE_UPDATE") {
        return None;
    }
    let order = data.get("o")?;
    let order_id = order
        .get("i")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)?;
    let status = order.get("X").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "NEW" | "PARTIALLY_FILLED") {
        return Some(None);
    }
    let symbol = order.get("s")?.as_str()?.to_uppercase();
    let side = order.get("S")?.as_str()?.to_string();
    let order_type = order.get("o")?.as_str()?.to_string();
    let original_qty = number(order, "q")?;
    let executed_qty = number(order, "z").unwrap_or(0.0);
    let price = number(order, "p").unwrap_or(0.0);
    let stop_price = number(order, "sp").unwrap_or(0.0);
    if !matches!(side.as_str(), "BUY" | "SELL")
        || original_qty <= 0.0
        || executed_qty < 0.0
        || executed_qty > original_qty
    {
        return None;
    }
    Some(Some(OrderState {
        snapshot: OpenOrderSnapshot {
            symbol,
            order_id,
            client_order_id: order
                .get("c")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            side,
            order_type,
            status: status.to_string(),
            original_qty,
            executed_qty,
            price,
            stop_price,
            reduce_only: order.get("R").and_then(Value::as_bool).unwrap_or(false),
        },
    }))
}

fn apply_message(raw: &str) {
    if let Some(positions) = parse_account_update(raw) {
        if let Ok(mut cache) = position_cache().write() {
            let now = crate::now_millis();
            for position in positions {
                if position.qty <= 0.0 {
                    cache.0.remove(&position.symbol);
                } else {
                    cache.0.insert(position.symbol.clone(), position);
                }
            }
            cache.1 = now;
        }
    }
    if let Some(order) = parse_order_update(raw) {
        if let Ok(mut cache) = order_cache().write() {
            if let Some(order) = order {
                cache.0.insert(order.snapshot.order_id, order);
            } else if let Ok(message) = serde_json::from_str::<Value>(raw) {
                // 与 `parse_order_update` 同形：组合流带 `data` 包装，裸 listenKey 流没有。
                // 只读顶层 `o` 的话，一旦换成组合流，已成交/已撤的订单永远不会从缓存里移除。
                let data = message.get("data").unwrap_or(&message);
                if let Some(order_id) = data
                    .get("o")
                    .and_then(|order| order.get("i"))
                    .and_then(Value::as_i64)
                {
                    cache.0.remove(&order_id);
                }
            }
            cache.1 = crate::now_millis();
        }
    }
}

fn read_data(db: &Db, mode: &str) -> (String, Option<String>) {
    let data = db.setting("data").ok().flatten().unwrap_or(Value::Null);
    let base_key = if normalize_env(mode) == "live" {
        "live_base_url"
    } else {
        "demo_base_url"
    };
    let base = data
        .get(base_key)
        .and_then(Value::as_str)
        .unwrap_or(if normalize_env(mode) == "live" {
            "https://fapi.binance.com"
        } else {
            "https://testnet.binancefuture.com"
        })
        .trim_end_matches('/')
        .to_string();
    let key = data
        .get(&format!("{mode}_api_key_enc"))
        .or_else(|| {
            if normalize_env(mode) == "live" {
                data.get("api_key_enc")
            } else {
                None
            }
        })
        .and_then(Value::as_str)
        .map(str::to_string);
    (base, key)
}

fn decrypt_key(master_key: &[u8], encrypted: &str) -> Option<String> {
    let key = std::str::from_utf8(master_key).ok()?;
    crate::secret::decrypt_secret(key, encrypted)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

async fn create_listen_key(base: &str, api_key: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .post(format!("{base}/fapi/v1/listenKey"))
        .header("X-MBX-APIKEY", api_key)
        .send()
        .await
        .map_err(|error| format!("创建 listenKey 失败: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("创建 listenKey HTTP {}", response.status()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("listenKey 响应非法: {error}"))?;
    body.get("listenKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "listenKey 响应缺少字段".to_string())
}

async fn keepalive_listen_key(base: &str, api_key: &str) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .put(format!("{base}/fapi/v1/listenKey"))
        .header("X-MBX-APIKEY", api_key)
        .send()
        .await
        .map_err(|error| format!("续期 listenKey 失败: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("续期 listenKey HTTP {}", response.status()));
    }
    Ok(())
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

async fn wait_backoff(stop: &mut watch::Receiver<bool>, backoff: Duration) -> bool {
    tokio::select! {
        _ = stop.changed() => true,
        _ = tokio::time::sleep(backoff) => false,
    }
}

/// 用户数据流后台任务：创建 listenKey → 连接 → 续期 → 断线重建。
pub async fn run_task(db: Db, master_key: Vec<u8>, mut stop: watch::Receiver<bool>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        if *stop.borrow() {
            break;
        }
        let mode = current_mode(&db);
        if !matches!(mode.as_str(), "live" | "demo") {
            if wait_backoff(&mut stop, IDLE_CHECK).await {
                break;
            }
            continue;
        }
        let (base, encrypted_key) = read_data(&db, &mode);
        let Some(encrypted_key) = encrypted_key else {
            if wait_backoff(&mut stop, IDLE_CHECK).await {
                break;
            }
            continue;
        };
        let Some(api_key) = decrypt_key(&master_key, &encrypted_key) else {
            if wait_backoff(&mut stop, IDLE_CHECK).await {
                break;
            }
            continue;
        };
        let listen_key = match create_listen_key(&base, &api_key).await {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(%error, mode, "用户数据流 listenKey 创建失败");
                if wait_backoff(&mut stop, backoff).await {
                    break;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };
        let env = normalize_env(&mode);
        if let Ok(mut current) = env_state().write() {
            *current = env.to_string();
        }
        let url = ws_url(env, &listen_key);
        let connected = tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio_tungstenite::connect_async(url.clone()) => result,
        };
        let (mut ws, _response) = match connected {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(%error, url, "用户数据流连接失败");
                if wait_backoff(&mut stop, backoff).await {
                    break;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        tracing::info!(mode, "用户数据流已连接");
        let mut keepalive = tokio::time::interval(KEEPALIVE);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = keepalive.tick() => {
                    if let Err(error) = keepalive_listen_key(&base, &api_key).await {
                        tracing::warn!(%error, "用户数据流 listenKey 续期失败");
                        break;
                    }
                }
                message = ws.next() => match message {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        if text.contains("listenKeyExpired") {
                            tracing::warn!("用户数据流 listenKey 已过期，准备重建");
                            break;
                        }
                        apply_message(&text);
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => {
                        if let Ok(text) = String::from_utf8(data.to_vec()) {
                            if text.contains("listenKeyExpired") {
                                tracing::warn!("用户数据流 listenKey 已过期，准备重建");
                                break;
                            }
                            apply_message(&text);
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(payload))) => {
                        let _ = ws.send(tokio_tungstenite::tungstenite::Message::Pong(payload)).await;
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        tracing::warn!(%error, "用户数据流断开");
                        break;
                    }
                }
            }
        }
        if wait_backoff(&mut stop, backoff).await {
            break;
        }
        backoff = next_backoff(backoff);
    }
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_update_parses_positions_and_marks_dirty() {
        account_dirty().store(false, Ordering::Relaxed);
        let raw = r#"{"e":"ACCOUNT_UPDATE","E":1700000000000,"T":1700000000000,"a":{"B":[{"a":"USDT","wb":"1000.5","cw":"1000.5","bc":"0"}],"P":[{"s":"BTCUSDT","pa":"0.01","ep":"42000","up":"5","ps":"LONG"}]}}"#;
        let positions = parse_account_update(raw).unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].symbol, "BTCUSDT");
        assert_eq!(positions[0].side, "long");
        assert!(take_account_dirty());
    }

    #[test]
    fn order_update_keeps_open_orders_and_removes_closed() {
        order_cache().write().unwrap().0.clear();
        let open = r#"{"e":"ORDER_TRADE_UPDATE","E":1700000000000,"o":{"s":"BTCUSDT","i":11,"c":"c1","S":"BUY","o":"LIMIT","X":"NEW","q":"0.1","z":"0","p":"42000","sp":"0","R":false}}"#;
        apply_message(open);
        let rows = open_orders(crate::now_millis()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].order_id, 11);
        let filled = r#"{"e":"ORDER_TRADE_UPDATE","E":1700000000001,"o":{"s":"BTCUSDT","i":11,"c":"c1","S":"BUY","o":"LIMIT","X":"FILLED","q":"0.1","z":"0.1","p":"42000","sp":"0","R":false}}"#;
        apply_message(filled);
        assert!(open_orders(crate::now_millis()).unwrap().is_empty());
    }

    #[test]
    fn ws_url_uses_testnet_for_demo() {
        assert!(ws_url("demo", "key").starts_with("wss://stream.binancefuture.com/ws/"));
        assert!(ws_url("live", "key").starts_with("wss://fstream.binance.com/ws/"));
    }
}
