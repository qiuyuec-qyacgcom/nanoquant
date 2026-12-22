//! 测试共享辅助：临时库、请求/响应 JSON、固定主密钥。
//!
//! 只编译进测试目标，避免把夹具暴露成正式 API。

use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;

/// 测试统一使用的主密钥。
pub(crate) const MASTER_KEY: &str = "MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDA=";

/// AI 测试共用表结构；各夹具只插入自己需要的数据。
pub(crate) const AI_SCHEMA: &str = r#"
CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, purpose TEXT,
  ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT);
CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);
CREATE TABLE ai_providers(id INTEGER PRIMARY KEY, name TEXT, protocol TEXT, base_url TEXT,
  api_key_enc TEXT, model TEXT, temperature REAL, max_tokens INTEGER, reasoning_effort TEXT,
  timeout_sec INTEGER, json_mode INTEGER, enabled INTEGER, priority INTEGER, role TEXT,
  extra TEXT, created_at INTEGER, updated_at INTEGER);
CREATE TABLE ai_models(id INTEGER PRIMARY KEY, provider_id INTEGER NOT NULL, model TEXT NOT NULL,
  temperature REAL NOT NULL, max_tokens INTEGER NOT NULL, reasoning_effort TEXT NOT NULL,
  timeout_sec INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE(provider_id, model));
CREATE INDEX ix_ai_models_provider ON ai_models(provider_id);


"#;

pub(crate) fn scan_gates(
    atr_pct_min: f64,
    atr_pct_max: f64,
    volume_ratio_min: f64,
    min_24h_quote_volume: f64,
    spread_pct_max: f64,
    funding_veto_pct: f64,
) -> crate::scan::ScanGates {
    crate::scan::ScanGates {
        atr_pct_min,
        atr_pct_max,
        volume_ratio_min,
        min_24h_quote_volume,
        spread_pct_max,
        funding_veto_pct,
    }
}

pub(crate) fn contract_json(symbol: &str, contract_type: &str, status: &str, quote: &str) -> Value {
    contract_json_underlying(symbol, contract_type, status, quote, "COIN")
}

pub(crate) fn contract_json_underlying(
    symbol: &str,
    contract_type: &str,
    status: &str,
    quote: &str,
    underlying: &str,
) -> Value {
    serde_json::json!({
        "symbol": symbol,
        "baseAsset": symbol.strip_suffix(quote).unwrap_or(symbol),
        "contractType": contract_type,
        "status": status,
        "quoteAsset": quote,
        "underlyingType": underlying,
        "filters": [
            {"filterType": "LOT_SIZE", "stepSize": "0.0010", "minQty": "0.0010"},
            {"filterType": "PRICE_FILTER", "tickSize": "0.010"},
            {"filterType": "MIN_NOTIONAL", "notional": "5"}
        ]
    })
}

/// 建一个只含测试所需表的最小临时库，并返回已打开的 `Db`。
pub(crate) fn temp_db(path: &Path, sql: &str) -> crate::db::Db {
    let _ = std::fs::remove_file(path);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
    drop(conn);
    crate::db::Db::open(path.to_str().unwrap()).unwrap()
}

/// 测试用行情快照：固定一组成交量/持仓量字段，只覆盖测试关心的部分。
pub(crate) fn market_snapshot(
    symbol: &str,
    mark_price: f64,
    candles: Vec<crate::providers::CandleSnapshot>,
) -> crate::providers::MarketSnapshot {
    crate::providers::MarketSnapshot {
        symbol: symbol.to_string(),
        mark_price,
        timestamp: 1_700_000_000,
        quote_volume: 5_000_000.0,
        funding_rate: 0.0001,
        open_interest: 1000.0,
        open_interest_change_pct: 1.5,
        bid: 100.0,
        ask: 100.01,
        spread_pct: 0.01,
        candles,
        ..Default::default()
    }
}

/// 读取响应 JSON；解析失败直接 panic（接口响应必须是合法 JSON）。
pub(crate) async fn response_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// 读取响应文本；用于非 JSON 响应（指标文本等）。
pub(crate) async fn response_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

/// 发出一个测试请求并返回状态码与 JSON 响应体。
pub(crate) async fn request_json(
    app: Router,
    method: Method,
    uri: &str,
    body: Option<String>,
) -> (StatusCode, Value) {
    let body = body.map(Body::from).unwrap_or_else(Body::empty);
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    (status, response_json(response).await)
}
