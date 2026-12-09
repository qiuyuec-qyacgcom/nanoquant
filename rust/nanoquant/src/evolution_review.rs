//! 平仓复盘：只保留 `trades.reviewed` / `review_note` 与 `evolution_runs` 审计。
//!
//! 心法/经验库/全局规则生成已整链删除；复盘不再产出或注入任何规则。

use std::time::Duration;

use axum::Router;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::{provider_chain_for_model, AiState};

pub(crate) const BATCH_REVIEW_LIMIT: i64 = 10;

/// 复盘路由已并入 evolution_api，保留空路由以兼容主进程挂载。
pub fn routes() -> Router<AiState> {
    Router::new()
}

/// 可选定时复盘：每 60 秒把未复盘交易逐条复盘，失败只记 debug 日志。
pub async fn spawn_scheduler(state: AiState, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            break;
        }
        if let Err(error) = review_pending_once(&state).await {
            tracing::debug!(%error, "定时复盘失败");
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = stop.changed() => break,
        }
    }
}

async fn review_pending_once(state: &AiState) -> Result<(), String> {
    let ids: Vec<i64> = {
        let conn = state.db.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id FROM trades WHERE reviewed=0 \
                 AND COALESCE(closed_at,0)>0 ORDER BY closed_at ASC LIMIT ?1",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([BATCH_REVIEW_LIMIT], |row| row.get::<_, i64>(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    for trade_id in ids {
        let _ = review_trade_inner(state, trade_id).await;
    }
    Ok(())
}

/// 平仓事务提交后的复盘入口：进程内去重，并把结果写进事件流。
pub(crate) async fn review_trade_and_record(
    state: AiState,
    reviewing: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
    trade_id: i64,
) {
    {
        let mut guard = reviewing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.insert(trade_id) {
            return;
        }
    }
    let enabled = {
        let conn = state.db.lock();
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='evolution'",
                [],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        value
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .map(|cfg| {
                cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                    && cfg
                        .get("review_on_close")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
            })
            .unwrap_or(true)
    };
    if enabled {
        let result = review_trade_inner(&state, trade_id).await;
        if let Err(error) = crate::loss_signature::observe_loss(&state, trade_id).await {
            tracing::debug!(%error, %trade_id, "败率特征归因观察失败，不影响复盘");
        }
        let (level, message, payload) = match result {
            Ok(value) => (
                "info",
                format!(
                    "交易 #{trade_id} 复盘完成: {}",
                    value["summary"].as_str().unwrap_or("已记录")
                ),
                json!({"trade_id": trade_id, "result": value}),
            ),
            Err(error) => (
                "warn",
                format!("交易 #{trade_id} 复盘失败: {error}"),
                json!({"trade_id": trade_id, "error": error}),
            ),
        };
        if let Ok(conn) = state.db.conn.lock() {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) VALUES(?1,?2,'evolution',?3,?4)",
                (
                    crate::now(),
                    level,
                    message.chars().take(400).collect::<String>(),
                    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string()),
                ),
            );
        }
    }
    reviewing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&trade_id);
}

#[derive(Clone)]
struct TradeReview {
    id: i64,
    symbol: String,
    side: String,
    pnl: f64,
    exit_reason: String,
    reviewed: bool,
}

fn load_trade(conn: &rusqlite::Connection, id: i64) -> Result<Option<TradeReview>, String> {
    conn.query_row(
        "SELECT id,symbol,side,pnl,exit_reason,reviewed FROM trades WHERE id=?1",
        [id],
        |row| {
            Ok(TradeReview {
                id: row.get(0)?,
                symbol: row.get(1)?,
                side: row.get(2)?,
                pnl: row.get(3)?,
                exit_reason: row.get(4)?,
                reviewed: row.get::<_, i64>(5)? != 0,
            })
        },
    )
    .optional()
    .map_err(|error| error.to_string())
}

async fn review_trade_inner(state: &AiState, trade_id: i64) -> Result<Value, String> {
    let trade = {
        let conn = state.db.lock();
        load_trade(&conn, trade_id)?.ok_or_else(|| "交易不存在".to_string())?
    };
    if trade.reviewed {
        return Ok(json!({
            "ok": true,
            "skipped": true,
            "summary": "已复盘",
            "trade_id": trade.id,
        }));
    }
    let ai_note = ai_review_summary(state, &trade).await;
    let summary = ai_note.unwrap_or_else(|| {
        format!(
            "本地台账: {} {} 盈亏 {:.4} USDT，退出原因 {}",
            trade.symbol, trade.side, trade.pnl, trade.exit_reason
        )
    });
    let note = summary.chars().take(1000).collect::<String>();
    let conn = state.db.lock();
    conn.execute(
        "UPDATE trades SET reviewed=1, review_note=?1 WHERE id=?2",
        (&note, trade.id),
    )
    .map_err(|error| error.to_string())?;
    let _ = conn.execute(
        "INSERT INTO evolution_runs(ts,kind,input_count,produced,replaced,ok,summary,raw) \
         VALUES(?1,'trade_review',1,0,0,1,?2,?3)",
        (
            crate::now(),
            &note,
            json!({
                "trade_id": trade.id,
                "symbol": trade.symbol,
                "side": trade.side,
                "pnl": trade.pnl,
                "exit_reason": trade.exit_reason,
            })
            .to_string(),
        ),
    );
    Ok(json!({
        "ok": true,
        "skipped": false,
        "trade_id": trade.id,
        "summary": note,
        "sample_size": 1,
        "change_status": "NO_CHANGE",
    }))
}

async fn ai_review_summary(state: &AiState, trade: &TradeReview) -> Option<String> {
    let selected = {
        let conn = state.db.lock();
        conn.query_row(
            "SELECT value FROM app_settings WHERE key='evolution'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|cfg| {
            cfg.get("model_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "auto".to_string())
    };
    let (cfg, chain) = provider_chain_for_model(state, &selected);
    if chain.is_empty() {
        return None;
    }
    let context = json!({
        "symbol": trade.symbol,
        "side": trade.side,
        "pnl_usdt": trade.pnl,
        "exit_reason": trade.exit_reason,
        "instruction": "只输出一个 JSON 对象 {\"summary\":\"中文复盘结论<=400字\"}，总结这笔交易做得对/错的地方，不生成规则。"
    });
    let messages = vec![
        ChatMessage::new(
            "system",
            "你是交易复盘助手。只输出 JSON，不要生成心法或规则。",
        ),
        ChatMessage::new("user", &context.to_string()),
    ];
    let mut call = ChatCall::new(&messages, "trade_review");
    call.temperature = Some(0.2);
    call.max_tokens = Some(2000);
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return None;
    }
    ai_client::extract_json(&outcome.text)
        .ok()
        .and_then(|data| {
            data.get("summary")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|text| !text.trim().is_empty())
}
