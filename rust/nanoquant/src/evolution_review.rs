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
    /// 已实现收益率（%）；优先使用 trades.roi_pct（保证金口径，已乘杠杆）。
    roi_pct: f64,
    hold_seconds: i64,
    entry_price: f64,
    exit_price: f64,
    leverage: f64,
    qty: f64,
    fees: f64,
    signal_score: f64,
    ai_reason: String,
}

impl TradeReview {
    /// 亏损等级由公式确定，AI 只能解释原因，不得改写等级。
    fn grade(&self) -> &'static str {
        if self.roi_pct >= 0.0 {
            "盈利"
        } else if self.roi_pct > -10.0 {
            "小亏"
        } else if self.roi_pct > -20.0 {
            "中亏"
        } else {
            "大亏"
        }
    }
}

/// 大亏复盘中不允许出现的正面措辞：这些词会把 -20% 以下的亏损说成可接受。
const FORBIDDEN_CALM_WORDS: [&str; 7] =
    ["小亏", "可控", "及时", "做得对", "有限", "不大", "符合预期"];

fn calm_word_violations(text: &str) -> Vec<&'static str> {
    FORBIDDEN_CALM_WORDS
        .iter()
        .copied()
        .filter(|word| text.contains(word))
        .collect()
}

fn load_trade(conn: &rusqlite::Connection, id: i64) -> Result<Option<TradeReview>, String> {
    conn.query_row(
        "SELECT id,symbol,side,pnl,exit_reason,reviewed, \
         CASE WHEN roi_pct IS NOT NULL AND (roi_pct != 0 OR pnl = 0) THEN roi_pct \
              WHEN qty*entry_price>0 THEN pnl/(qty*entry_price)*100*MAX(COALESCE(leverage,1),1) \
              ELSE 0 END, \
         CASE WHEN closed_at>opened_at THEN closed_at-opened_at ELSE 0 END, \
         COALESCE(entry_price,0), COALESCE(exit_price,0), COALESCE(leverage,0), \
         COALESCE(qty,0), COALESCE(fees,0), COALESCE(signal_score,0), COALESCE(ai_reason,'') \
         FROM trades WHERE id=?1",
        [id],
        |row| {
            Ok(TradeReview {
                id: row.get(0)?,
                symbol: row.get(1)?,
                side: row.get(2)?,
                pnl: row.get(3)?,
                exit_reason: row.get(4)?,
                reviewed: row.get::<_, i64>(5)? != 0,
                roi_pct: row.get(6)?,
                hold_seconds: row.get(7)?,
                entry_price: row.get(8)?,
                exit_price: row.get(9)?,
                leverage: row.get(10)?,
                qty: row.get(11)?,
                fees: row.get(12)?,
                signal_score: row.get(13)?,
                ai_reason: row.get(14)?,
            })
        },
    )
    .optional()
    .map_err(|error| error.to_string())
}

/// AI 复盘的结构化输出：计划执行、主要失误、可验证证据与结论分开，
/// 避免一整段自由文本把大亏写成「小亏」。
#[derive(Clone, Default)]
struct StructuredReview {
    plan_followed: String,
    key_mistake: String,
    evidence: String,
    summary: String,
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
    let ai_note = ai_review_structured(state, &trade).await;
    let grade = trade.grade();
    let (plan_followed, key_mistake, evidence, conclusion, violations) = match ai_note {
        Some(review) => {
            let combined = format!(
                "{} {} {}",
                review.summary, review.key_mistake, review.evidence
            );
            let violations = if grade == "大亏" {
                calm_word_violations(&combined)
            } else {
                Vec::new()
            };
            (
                review.plan_followed,
                review.key_mistake,
                review.evidence,
                review.summary,
                violations,
            )
        }
        None => (
            "未提供".to_string(),
            "未提供".to_string(),
            format!(
                "本地台账：盈亏 {:.4} USDT，退出原因 {}，持有 {} 分钟",
                trade.pnl,
                trade.exit_reason,
                trade.hold_seconds / 60
            ),
            String::new(),
            Vec::new(),
        ),
    };
    let mut note = format!(
        "[等级={grade}][ROI={:.2}%][持有{}分钟] 计划执行：{}；主要失误：{}；证据：{}",
        trade.roi_pct,
        trade.hold_seconds / 60,
        plan_followed,
        key_mistake,
        evidence
    );
    if !conclusion.trim().is_empty() {
        note.push_str(&format!("；结论：{conclusion}"));
    }
    if !violations.is_empty() {
        note = format!("[措辞违规:{}]{note}", violations.join("、"));
    }
    let note = note.chars().take(1000).collect::<String>();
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
                "roi_pct": trade.roi_pct,
                "hold_seconds": trade.hold_seconds,
                "exit_reason": trade.exit_reason,
                "grade": grade,
                "plan_followed": plan_followed,
                "key_mistake": key_mistake,
                "evidence": evidence,
                "wording_violation": violations,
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

async fn ai_review_structured(state: &AiState, trade: &TradeReview) -> Option<StructuredReview> {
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
        "roi_pct": trade.roi_pct,
        "entry_price": trade.entry_price,
        "exit_price": trade.exit_price,
        "leverage": trade.leverage,
        "qty": trade.qty,
        "fees": trade.fees,
        "signal_score": trade.signal_score,
        "ai_reason": trade.ai_reason,
        "hold_seconds": trade.hold_seconds,
        "exit_reason": trade.exit_reason,
        "grade": trade.grade(),
        "instruction": "只输出一个 JSON 对象 {\"plan_followed\":\"是|部分|否\",\"key_mistake\":\"<=200字\",\"evidence\":\"<=300字\",\"summary\":\"<=200字\"}。\
    亏损等级由系统按保证金 ROI（已乘杠杆）计算，不得改写；大亏不得描述为小亏/可控/及时/做得对/有限/不大/符合预期。\
    只能引用给定字段，不得编造指标、价格或新闻；没有依据就写「未提供」。"
    });
    let messages = vec![
        ChatMessage::new(
            "system",
            "你是交易复盘助手。只输出 JSON，不生成心法或规则。",
        ),
        ChatMessage::new("user", &context.to_string()),
    ];
    let mut call = ChatCall::new(&messages, "trade_review");
    call.temperature = Some(0.1);
    call.max_tokens = Some(1200);
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return None;
    }
    let data = ai_client::extract_json(&outcome.text).ok()?;
    let field = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(|text| text.trim().chars().take(400).collect::<String>())
            .unwrap_or_default()
    };
    let review = StructuredReview {
        plan_followed: field("plan_followed"),
        key_mistake: field("key_mistake"),
        evidence: field("evidence"),
        summary: field("summary"),
    };
    if review.plan_followed.is_empty()
        && review.key_mistake.is_empty()
        && review.evidence.is_empty()
        && review.summary.is_empty()
    {
        return None;
    }
    Some(review)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(roi_pct: f64) -> TradeReview {
        TradeReview {
            id: 1,
            symbol: "BTCUSDT".to_string(),
            side: "long".to_string(),
            pnl: -10.0,
            exit_reason: "stop_loss".to_string(),
            reviewed: false,
            roi_pct,
            hold_seconds: 300,
            entry_price: 100.0,
            exit_price: 99.0,
            leverage: 5.0,
            qty: 1.0,
            fees: 0.1,
            signal_score: 0.6,
            ai_reason: String::new(),
        }
    }

    #[test]
    fn load_trade_prefers_stored_leveraged_roi() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, exit_price REAL, leverage REAL, pnl REAL, pnl_pct REAL, roi_pct REAL, \
             fees REAL, opened_at INTEGER, closed_at INTEGER, exit_reason TEXT, ai_reason TEXT, \
             signal_score REAL, reviewed INTEGER); \
             INSERT INTO trades VALUES(1,'PONSUSDT','long',555,0.1441,0.14520951,7,0.53549466, \
             0.6696,4.687,0.08028339,100,200,'manual','trend review',0.75,1);",
        )
        .unwrap();
        let loaded = load_trade(&conn, 1).unwrap().unwrap();
        assert!(
            (loaded.roi_pct - 4.687).abs() < 1e-9,
            "必须使用 trades.roi_pct（杠杆后），不能重算成 pnl_pct: {}",
            loaded.roi_pct
        );
        assert!((loaded.entry_price - 0.1441).abs() < 1e-9);
        assert!((loaded.leverage - 7.0).abs() < 1e-9);
        assert_eq!(loaded.ai_reason, "trend review");
        assert_eq!(loaded.grade(), "盈利");
    }

    #[test]
    fn grade_is_decided_by_roi_not_by_ai_text() {
        assert_eq!(trade(3.0).grade(), "盈利");
        assert_eq!(trade(-5.0).grade(), "小亏");
        assert_eq!(trade(-15.0).grade(), "中亏");
        assert_eq!(trade(-25.0).grade(), "大亏");
    }

    #[test]
    fn big_loss_flags_calm_wording() {
        assert_eq!(
            calm_word_violations("这笔大亏整体可控，止损及时"),
            vec!["可控", "及时"]
        );
        assert!(calm_word_violations("止损执行到位，亏损符合计划").is_empty());
    }
}
