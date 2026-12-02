//! 自进化复盘：批量复盘、全局复盘、健康分重算与效果对照。
//!
//! 对齐 legacy 内核（已退役） `evolution/review.py` 的语义：攒够样本才复盘；AI 失败或模型给不出
//! 有效提案时只输出「本地台账推导」的事实，恒 `NO_CHANGE`，绝不回填规则心法。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::{provider_chain_for_model, AiState};
use crate::evolution_quality::{
    analyze_exit_quality, audit_snapshot, derive_evidence_coverage, multi_dimensional_breakdown,
    render_exit_quality_brief, render_observability_brief, QualityTrade,
};

use crate::evolution_api::{
    audit, evolution_cfg, lesson_similarity, load_mantras, round_n, sanitize, write_cfg,
    EvolutionCfg, MantraRow, WriteCfg,
};

const DETERMINISTIC_PREFIX: &str = "[本地台账推导]";
pub(crate) const MIN_STRUCTURAL_SAMPLE: i64 = 10;
/// 单次复盘固定只取最新 10 条待复盘交易。
pub(crate) const BATCH_REVIEW_LIMIT: i64 = 10;
/// 样本不足 cohort 评分时使用的固定先验健康分，避免沿用可能被污染的 row.health。
const PRIOR_HEALTH: f64 = 0.55;
const REPLACE_SIM: f64 = 0.62;
const MERGE_WINDOW_SEC: i64 = 6 * 3600;
const GLOBAL_REVIEW_LAST_KEY: &str = "evolution.global_review_last";
const SCHEDULER_LAST_KEY: &str = "evolution.scheduler_last_ts";
const SCHEDULER_TICK_SEC: u64 = 60;

static GLOBAL_REVIEWING: AtomicBool = AtomicBool::new(false);
static SCHEDULER_RUNNING: AtomicBool = AtomicBool::new(false);

/// 无论正常返回还是 panic，都在作用域结束时释放并发闸门。
struct GlobalReviewGuard;

impl Drop for GlobalReviewGuard {
    fn drop(&mut self) {
        GLOBAL_REVIEWING.store(false, Ordering::SeqCst);
    }
}

/// 无论正常返回还是 panic，都在作用域结束时释放定时复盘的并发闸门。
struct SchedulerGuard;

impl Drop for SchedulerGuard {
    fn drop(&mut self) {
        SCHEDULER_RUNNING.store(false, Ordering::SeqCst);
    }
}

pub fn routes() -> Router<AiState> {
    Router::new()
        .route("/evolution/review/{trade_id}", post(review_trade))
        .route("/evolution/review-batch", post(review_batch))
        .route("/evolution/health-refresh", post(health_refresh))
        .route("/evolution/global-review", post(global_review))
        .route("/evolution/effectiveness", get(effectiveness))
        .route("/evolution/report", get(report))
        .route("/evolution/config", get(get_config).put(put_config))
        .route("/evolution/models", get(models))
        .route("/evolution/test-model", post(test_model))
        .route("/evolution/run", post(run))
}

#[derive(Clone)]
struct TradeRow {
    id: i64,
    symbol: String,
    side: String,
    leverage: f64,
    qty: f64,
    entry_price: f64,
    exit_price: f64,
    pnl: f64,
    pnl_pct: f64,
    roi_pct: f64,
    fees: f64,
    hold_seconds: i64,
    closed_at: i64,
    exit_reason: String,
    ai_confidence: f64,
    ai_reason: String,
    signal_score: f64,
    features: Value,
    mantra_ids: Value,
}

const TRADE_COLUMNS: &str =
    "id, symbol, side, leverage, qty, entry_price, exit_price, pnl, pnl_pct, \
     roi_pct, fees, hold_seconds, exit_reason, ai_confidence, ai_reason, signal_score, \
     features, mantra_ids, closed_at";

impl TradeRow {
    fn quality(&self) -> QualityTrade {
        QualityTrade {
            symbol: self.symbol.clone(),
            side: self.side.clone(),
            entry_price: self.entry_price,
            exit_price: self.exit_price,
            pnl: self.pnl,
            hold_seconds: self.hold_seconds,
            exit_reason: self.exit_reason.clone(),
            features: self.features.clone(),
        }
    }
}

fn quality_trades(rows: &[TradeRow]) -> Vec<QualityTrade> {
    rows.iter().map(TradeRow::quality).collect()
}

fn load_trades(
    conn: &rusqlite::Connection,
    limit: i64,
    only_pending: bool,
    mode: &str,
) -> Vec<TradeRow> {
    let mut sql = format!("SELECT {TRADE_COLUMNS} FROM trades");

    let mut clauses: Vec<&str> = Vec::new();
    if only_pending {
        clauses.push("reviewed = 0");
    }
    if !mode.is_empty() {
        clauses.push("mode = ?");
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY closed_at DESC LIMIT ?");
    let Ok(mut statement) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TradeRow> {
        Ok(TradeRow {
            id: row.get(0)?,
            symbol: row.get(1)?,
            side: row.get(2)?,
            leverage: row.get(3)?,
            qty: row.get(4)?,
            entry_price: row.get(5)?,
            exit_price: row.get(6)?,
            pnl: row.get(7)?,
            pnl_pct: row.get(8)?,
            roi_pct: row.get(9)?,
            fees: row.get(10)?,
            hold_seconds: row.get(11)?,
            exit_reason: row.get(12)?,
            ai_confidence: row.get(13)?,
            ai_reason: row.get(14)?,
            signal_score: row.get(15)?,
            features: row
                .get::<_, Option<String>>(16)?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or_else(|| json!({})),
            mantra_ids: row
                .get::<_, Option<String>>(17)?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or_else(|| json!([])),
            closed_at: row.get(18)?,
        })
    };
    let rows = if mode.is_empty() {
        statement.query_map([limit], map)
    } else {
        statement.query_map((mode, limit), map)
    };
    match rows {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

fn trade_payload(trade: &TradeRow, compact: bool) -> Value {
    let mut payload = json!({
        "symbol": trade.symbol,
        "side": trade.side,
        "leverage": trade.leverage,
        "qty": trade.qty,
        "entry_price": trade.entry_price,
        "exit_price": trade.exit_price,
        "pnl_usdt": round_n(trade.pnl, 6),
        "pnl_pct": round_n(trade.pnl_pct, 4),
        "roi_pct": round_n(trade.roi_pct, 4),
        "fees": round_n(trade.fees, 6),
        "hold_seconds": trade.hold_seconds,
        "exit_reason": trade.exit_reason,
        "signal_score": trade.signal_score,
        "ai_confidence": trade.ai_confidence,
        "ai_reason": trade.ai_reason.chars().take(if compact { 120 } else { 300 }).collect::<String>(),
    });
    if !compact {
        payload["features"] = trade.features.clone();
    }
    payload
}

fn batch_stats(rows: &[TradeRow]) -> Value {
    let total = rows.len() as i64;
    if total == 0 {
        return json!({"sample_size": 0, "do_not_assert": ["台账为空"]});
    }
    let wins = rows.iter().filter(|trade| trade.pnl > 0.0).count() as i64;
    let net: f64 = rows.iter().map(|trade| trade.pnl).sum();
    let fees: f64 = rows.iter().map(|trade| trade.fees).sum();
    let hold: i64 = rows.iter().map(|trade| trade.hold_seconds).sum();
    let quality_rows = quality_trades(rows);
    let quality = analyze_exit_quality(&quality_rows);
    let snapshot_audit = audit_snapshot(&quality_rows);
    let breakdown = multi_dimensional_breakdown(&quality_rows);
    let (evidence_coverage_pct, exit_cause_coverage_pct, evidence_gap_reasons) =
        derive_evidence_coverage(&snapshot_audit);
    let mut by_reason: Map<String, Value> = Map::new();
    for trade in rows {
        let key = if trade.exit_reason.is_empty() {
            "unknown".to_string()
        } else {
            trade.exit_reason.clone()
        };
        let cell = by_reason
            .entry(key)
            .or_insert_with(|| json!({"n": 0, "pnl": 0.0, "wins": 0}));
        let n = cell["n"].as_i64().unwrap_or(0) + 1;
        let pnl = round_n(cell["pnl"].as_f64().unwrap_or(0.0) + trade.pnl, 6);
        let wins_cell = cell["wins"].as_i64().unwrap_or(0) + i64::from(trade.pnl > 0.0);
        cell["n"] = json!(n);
        cell["pnl"] = json!(pnl);
        cell["wins"] = json!(wins_cell);
    }
    json!({
        "sample_size": total,
        "win_rate_pct": round_n(wins as f64 / total as f64 * 100.0, 2),
        "net_pnl": round_n(net, 6),
        "fees": round_n(fees, 6),
        "avg_hold_seconds": hold / total,
        "by_reason": Value::Object(by_reason),
        "quality": quality,
        "snapshot_audit": snapshot_audit,
        "breakdown": breakdown,
        "evidence_coverage_pct": evidence_coverage_pct,
        "exit_cause_coverage_pct": exit_cause_coverage_pct,
        "evidence_gap_reasons": evidence_gap_reasons,
        "min_structural_sample": MIN_STRUCTURAL_SAMPLE,
        "do_not_assert": [
            format!("样本 < {MIN_STRUCTURAL_SAMPLE} 笔时的分组统计只能作为线索，不得直接写成长期规则"),
            "PRICE_ONLY / NONE 快照的因子因果归因",
            "单笔极值外推为长期规律",
        ],
    })
}

fn deterministic_insights(rows: &[TradeRow]) -> Vec<String> {
    if rows.is_empty() {
        return vec![format!(
            "{DETERMINISTIC_PREFIX} 台账内没有可观测的已平仓交易，无法形成认知。"
        )];
    }
    let n = rows.len() as i64;
    let wins = rows.iter().filter(|trade| trade.pnl > 0.0).count() as i64;
    let net: f64 = rows.iter().map(|trade| trade.pnl).sum();
    let fees: f64 = rows.iter().map(|trade| trade.fees).sum();
    let mut lines = vec![format!(
        "{DETERMINISTIC_PREFIX} 样本 {n} 笔：胜率 {:.1}%、净盈亏 {:+.4} USDT、手续费 {:.4} USDT。",
        wins as f64 / n as f64 * 100.0,
        net,
        fees
    )];
    if n < MIN_STRUCTURAL_SAMPLE {
        lines.push(format!(
            "{DETERMINISTIC_PREFIX} 样本仅 {n} 笔（< {MIN_STRUCTURAL_SAMPLE} 笔），证据不足，本轮不形成结构性结论。"
        ));
        return lines;
    }
    let mut by_reason: BTreeMap<String, (i64, f64)> = BTreeMap::new();
    for trade in rows {
        let key = if trade.exit_reason.is_empty() {
            "unknown".to_string()
        } else {
            trade.exit_reason.clone()
        };
        let cell = by_reason.entry(key).or_insert((0, 0.0));
        cell.0 += 1;
        cell.1 += trade.pnl;
    }
    let dist = by_reason
        .iter()
        .map(|(reason, (count, pnl))| format!("{reason} {count} 笔/净 {pnl:+.3}U"))
        .collect::<Vec<_>>()
        .join("、");
    lines.push(format!("{DETERMINISTIC_PREFIX} 离场机制分布：{dist}。"));
    let avg_hold = rows.iter().map(|trade| trade.hold_seconds).sum::<i64>() / n;
    lines.push(format!("{DETERMINISTIC_PREFIX} 平均持仓 {avg_hold} 秒。"));
    let quality_rows = quality_trades(rows);
    lines.push(format!(
        "{DETERMINISTIC_PREFIX} {}",
        render_exit_quality_brief(&analyze_exit_quality(&quality_rows)).replace('\n', " ")
    ));
    lines.push(format!(
        "{DETERMINISTIC_PREFIX} {}",
        render_observability_brief(&audit_snapshot(&quality_rows))
    ));
    lines.push(format!(
        "{DETERMINISTIC_PREFIX} 以上仅为台账事实，未作因果归因，不代表可执行策略。"
    ));
    lines
}

fn normalize_change(data: &Map<String, Value>, lessons: &[Value]) -> String {
    if let Some(status) = data.get("change_status").and_then(Value::as_str) {
        let status = status.trim().to_uppercase();
        if status == "CHANGE" || status == "NO_CHANGE" {
            return status;
        }
    }
    if lessons.is_empty() {
        "NO_CHANGE".to_string()
    } else {
        "CHANGE".to_string()
    }
}

fn upsert_lesson(
    conn: &rusqlite::Connection,
    cfg: &WriteCfg,
    item: &Value,
    source: &str,
    sample_size: i64,
    run_evidence: &Value,
) -> Value {
    let title = sanitize(item.get("title").and_then(Value::as_str).unwrap_or(""));
    let rule = match item.get("rule") {
        Some(Value::String(text)) => sanitize(text),
        Some(Value::Array(items)) => sanitize(
            &items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("；"),
        ),
        _ => String::new(),
    };
    let category = item
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("entry")
        .to_string();
    let confidence = item
        .get("confidence")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
        .unwrap_or(0.55);
    if let Some(reason) = audit(&title, &rule, &category, confidence, cfg) {
        return json!({"action": "rejected", "reason": reason, "title": title});
    }
    let rows = load_mantras(conn);
    let active: Vec<&MantraRow> = rows.iter().filter(|row| row.superseded_by == 0).collect();
    let replaced_target = item
        .get("replaces")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());

    let mut best: Option<(&MantraRow, f64)> = None;
    for row in &active {
        let score = lesson_similarity(&row.title, &row.rule, &title, &rule);
        if best.map(|(_, current)| score > current).unwrap_or(true) {
            best = Some((row, score));
        }
    }
    if let Some((row, score)) = best {
        let should_replace = replaced_target.is_some();
        if score >= REPLACE_SIM {
            let fresh = crate::now() - row.updated_at.max(row.created_at) < MERGE_WINDOW_SEC;
            if fresh && row.hits < 10 {
                conn.execute(
                    "UPDATE mantras SET hits = hits + ?2, wins = wins + ?3, losses = losses + ?4, \
                     updated_at = ?5 WHERE id = ?1",
                    (
                        row.id,
                        i64::from(score >= 0.32),
                        i64::from(score >= 0.32),
                        0_i64,
                        crate::now(),
                    ),
                )
                .ok();
                return json!({
                    "action": "merged",
                    "reason": "库内不足 6 小时且未验证，仅合并",
                    "mantra": {"id": row.id, "title": row.title},
                });
            }
            if confidence > row.confidence || should_replace {
                let evidence = merged_evidence(row, run_evidence, sample_size);
                return insert_lesson(
                    conn,
                    cfg,
                    &title,
                    &rule,
                    &category,
                    confidence,
                    source,
                    &evidence,
                    Some(row.id),
                    row.version + 1,
                );
            }
            return json!({
                "action": "rejected",
                "reason": format!("与已存在心法 #{}「{}」语义重复且置信度不更高", row.id, row.title),
                "title": title,
            });
        }
    }
    if active.iter().filter(|row| row.enabled).count() as i64 >= cfg.max_active {
        return json!({"action": "rejected", "reason": "有效心法已达容量上限", "title": title});
    }
    let evidence = json!({
        "source": source,
        "sample_size": sample_size,
        "detail": item.get("evidence").and_then(Value::as_str).unwrap_or("").chars().take(300).collect::<String>(),
        "batch": run_evidence,
    });
    insert_lesson(
        conn, cfg, &title, &rule, &category, confidence, source, &evidence, None, 1,
    )
}

fn merged_evidence(row: &MantraRow, run_evidence: &Value, sample_size: i64) -> Value {
    let mut evidence = serde_json::from_str::<Value>(&row.evidence).unwrap_or_else(|_| json!({}));
    evidence["sample_size"] = json!(sample_size);
    evidence["batch"] = run_evidence.clone();
    evidence
}

fn insert_lesson(
    conn: &rusqlite::Connection,
    cfg: &WriteCfg,
    title: &str,
    rule: &str,
    category: &str,
    confidence: f64,
    source: &str,
    evidence: &Value,
    supersedes: Option<i64>,
    version: i64,
) -> Value {
    let now = crate::now();
    let expires = now + (cfg.ttl_days as i64) * 86_400;
    conn.execute(
        "INSERT INTO mantras(title, rule, tags, category, source, confidence, health, hits, wins, \
         losses, enabled, visible, version, superseded_by, evidence, created_at, updated_at, expires_at) \
         VALUES(?1,?2,'[]',?3,?4,?5,0,0,0,0,1,1,?6,0,?7,?8,?8,?9)",
        (
            title,
            rule,
            category,
            source,
            confidence,
            version,
            serde_json::to_string(evidence).unwrap_or_else(|_| "{}".to_string()),
            now,
            expires,
        ),
    )
    .ok();
    let id = conn.last_insert_rowid();
    if let Some(old) = supersedes {
        conn.execute(
            "UPDATE mantras SET superseded_by = ?2, updated_at = ?3 WHERE id = ?1",
            (old, id, now),
        )
        .ok();
    }
    json!({
        "action": if supersedes.is_some() { "replaced" } else { "created" },
        "mantra": {"id": id, "title": title, "rule": rule, "confidence": confidence, "version": version},
    })
}

fn purge_superseded(conn: &rusqlite::Connection) -> Vec<String> {
    let rows = load_mantras(conn);
    let mut purged = Vec::new();
    for row in rows {
        if row.superseded_by != 0 && row.enabled {
            conn.execute("DELETE FROM mantras WHERE id = ?1", [row.id])
                .ok();
            purged.push(row.title);
        }
    }
    purged
}

fn trade_side(trade: &TradeRow) -> String {
    match trade.side.to_lowercase().as_str() {
        "多" | "long" | "buy" => "long".to_string(),
        "空" | "short" | "sell" => "short".to_string(),
        _ => String::new(),
    }
}

fn trade_exit_cause(trade: &TradeRow) -> String {
    if let Some(cause) = trade.features.get("exit_cause").and_then(Value::as_str) {
        if !cause.is_empty() {
            return cause.to_string();
        }
    }
    let reason = trade.exit_reason.to_lowercase();
    let pairs = [
        ("止损", "hard_stop"),
        ("保本", "breakeven"),
        ("时间", "time_stop"),
        ("移动止盈", "momentum_tp"),
        ("分批", "scale_out"),
        ("止盈", "momentum_tp"),
        ("ai", "ai_close"),
    ];
    pairs
        .iter()
        .find(|(word, _)| reason.contains(word))
        .map(|(_, cause)| cause.to_string())
        .unwrap_or_default()
}

fn rule_cohort(rule: &str, symbols: &[String]) -> (Vec<String>, String, Vec<String>) {
    let insts = symbols
        .iter()
        .filter(|symbol| !symbol.is_empty() && rule.to_lowercase().contains(&symbol.to_lowercase()))
        .cloned()
        .collect::<Vec<_>>();
    let long_hit = ["做多", "多头", "追多", "低吸", "买入", "看涨"]
        .iter()
        .any(|word| rule.contains(word));
    let short_hit = ["做空", "空头", "高空", "卖出", "看跌"]
        .iter()
        .any(|word| rule.contains(word));
    let side = if long_hit != short_hit {
        if long_hit {
            "long"
        } else {
            "short"
        }
    } else {
        ""
    }
    .to_string();
    let causes = [
        ("硬止损", "hard_stop"),
        ("保护失效", "protection_fail"),
        ("时间止损", "time_stop"),
        ("阶梯锁利", "ratchet_lock"),
        ("移动止盈", "momentum_tp"),
        ("分批止盈", "scale_out"),
        ("保本", "breakeven"),
        ("主动退出", "ai_close"),
    ]
    .iter()
    .filter(|(word, _)| rule.contains(word))
    .map(|(_, cause)| cause.to_string())
    .collect::<Vec<_>>();
    (insts, side, causes)
}

fn score_cohort(
    trades: &[TradeRow],
    cohort: &(Vec<String>, String, Vec<String>),
    min_sample: i64,
) -> Option<(f64, i64, f64, f64)> {
    let (insts, side, causes) = cohort;
    let subset: Vec<&TradeRow> = trades
        .iter()
        .filter(|trade| {
            (insts.is_empty() || insts.contains(&trade.symbol))
                && (side.is_empty() || &trade_side(trade) == side)
                && (causes.is_empty() || causes.contains(&trade_exit_cause(trade)))
        })
        .collect();
    let sample = subset.len() as i64;
    if sample < min_sample.max(1) {
        return None;
    }
    let wins = subset.iter().filter(|trade| trade.pnl > 0.0).count() as f64;
    let win_rate = wins / sample as f64 * 100.0;
    let total: f64 = subset.iter().map(|trade| trade.pnl).sum();
    let avg_abs = subset.iter().map(|trade| trade.pnl.abs()).sum::<f64>() / sample as f64;
    let expectancy = if avg_abs > 0.0 {
        total / sample as f64 / avg_abs
    } else {
        0.0
    };
    let raw = (50.0 + (win_rate - 50.0) * 0.5 + expectancy * 30.0).clamp(0.0, 100.0);
    let confidence = (sample as f64 / (2.0 * min_sample.max(1) as f64)).min(1.0);
    let health = (50.0 + (raw - 50.0) * confidence) / 100.0;
    Some((health.clamp(0.0, 1.0), sample, win_rate, expectancy))
}

fn refresh_health(conn: &rusqlite::Connection, cfg: &EvolutionCfg) -> Value {
    let trades = load_trades(conn, 2000, false, "");
    let now = crate::now();
    let symbols: Vec<String> = trades.iter().map(|trade| trade.symbol.clone()).collect();
    let mut updated = 0_i64;
    let mut archived = 0_i64;
    for row in load_mantras(conn) {
        let mut hits = 0_i64;
        let mut wins = 0_i64;
        for trade in &trades {
            let injected = trade
                .features
                .get("injected_mantra_ids")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let in_features = injected.iter().any(|value| value.as_i64() == Some(row.id));
            let in_trade = trade
                .mantra_ids
                .as_array()
                .map(|ids| ids.iter().any(|value| value.as_i64() == Some(row.id)))
                .unwrap_or(false);
            if in_features || in_trade {
                hits += 1;
                if trade.pnl > 0.0 {
                    wins += 1;
                }
            }
        }
        let losses = hits - wins;
        let cohort = rule_cohort(&row.rule, &symbols);
        let scored = score_cohort(&trades, &cohort, cfg.min_health_sample);
        let (health, sample, basis, win_rate, expectancy) = match scored {
            Some((health, sample, win_rate, expectancy)) => (
                health,
                sample,
                format!(
                    "{}{}{}",
                    if cohort.0.is_empty() {
                        "全样本".to_string()
                    } else {
                        cohort.0.join("/")
                    },
                    if cohort.1.is_empty() {
                        String::new()
                    } else {
                        format!("·{}", cohort.1)
                    },
                    if cohort.2.is_empty() {
                        String::new()
                    } else {
                        format!("·{}", cohort.2.join("+"))
                    }
                ),
                win_rate,
                expectancy,
            ),
            None => (
                PRIOR_HEALTH,
                0,
                "evidence_insufficient".to_string(),
                0.0,
                0.0,
            ),
        };
        let mut evidence =
            serde_json::from_str::<Value>(&row.evidence).unwrap_or_else(|_| json!({}));
        evidence["health_basis"] = json!({
            "sample_size": sample,
            "basis": basis,
            "win_rate": round_n(win_rate, 4),
            "expectancy_norm": round_n(expectancy, 4),
            "scored_at": now,
        });
        conn.execute(
            "UPDATE mantras SET hits = ?2, wins = ?3, losses = ?4, health = ?5, updated_at = ?6, \
             evidence = ?7 WHERE id = ?1",
            (
                row.id,
                hits,
                wins,
                losses,
                round_n(health, 4),
                now,
                serde_json::to_string(&evidence).unwrap_or_else(|_| "{}".to_string()),
            ),
        )
        .ok();
        updated += 1;
        if cfg.auto_disable_negative && health < cfg.archive_health_threshold && row.enabled {
            let reason = format!(
                "健康分 {:.2} < {:.2}（样本 {} 笔，依据 {}）：归档为停用存档，可人工复核恢复",
                health, cfg.archive_health_threshold, sample, basis
            );
            evidence["archived_reason"] = json!(reason);
            evidence["archived_at"] = json!(now);
            conn.execute(
                "UPDATE mantras SET enabled = 0, updated_at = ?2, evidence = ?3 WHERE id = ?1",
                (
                    row.id,
                    now,
                    serde_json::to_string(&evidence).unwrap_or_else(|_| "{}".to_string()),
                ),
            )
            .ok();
            archived += 1;
        }
    }
    json!({
        "updated": updated,
        "archived": archived,
        "items": load_mantras(conn)
            .into_iter()
            .filter(|row| row.superseded_by == 0)
            .map(|row| {
                let evidence = serde_json::from_str::<Value>(&row.evidence).unwrap_or_else(|_| json!({}));
                json!({
                    "id": row.id,
                    "title": row.title,
                    "hits": row.hits,
                    "wins": row.wins,
                    "losses": row.losses,
                    "health": row.health,
                    "enabled": row.enabled,
                    "sample_size": evidence.get("health_basis").and_then(|v| v.get("sample_size")).cloned().unwrap_or(json!(0)),
                    "basis": evidence.get("health_basis").and_then(|v| v.get("basis")).cloned().unwrap_or(json!("")),
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// 按配置间隔决定是否自动全局复盘：`every <= 0` 视为关闭。
fn should_run_global_review(total_trades: i64, last: i64, every: i64) -> bool {
    every > 0 && total_trades - last >= every
}

/// 定时复盘是否到期：非正间隔视为关闭，从未跑过或达到间隔即到期。
fn scheduler_due(last_ts: i64, now: i64, interval_min: i64) -> bool {
    if interval_min <= 0 {
        return false;
    }
    if last_ts <= 0 {
        return true;
    }
    now - last_ts >= interval_min * 60
}

/// 进程内定时复盘：默认关闭；开启后每 60 秒检查一次是否到期。
pub async fn spawn_scheduler(state: AiState, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(SCHEDULER_TICK_SEC)) => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
        }
        if *stop.borrow() {
            return;
        }
        let due = {
            let conn = state.db.lock();
            let cfg = evolution_cfg(&conn);
            if !(cfg.enabled && cfg.scheduler_enabled) {
                false
            } else {
                let last = read_engine_i64(&conn, SCHEDULER_LAST_KEY).unwrap_or(0);
                scheduler_due(last, crate::now(), cfg.scheduler_interval_min)
            }
        };
        if !due || SCHEDULER_RUNNING.swap(true, Ordering::SeqCst) {
            continue;
        }
        let _guard = SchedulerGuard;
        match run_batch(state.clone(), false, None, None).await {
            Ok(_) => {
                // 即使批量复盘因样本不足被 skipped 也前移时间戳，避免每个 tick 重跑。
                let conn = state.db.lock();
                write_engine_i64(&conn, SCHEDULER_LAST_KEY, crate::now());
            }
            Err((status, body)) => {
                let detail = body["detail"]
                    .as_str()
                    .or_else(|| body["error"].as_str())
                    .unwrap_or("未知错误");
                tracing::warn!(
                    status = status.as_u16(),
                    detail = %detail,
                    "定时复盘失败，下一轮重试"
                );
            }
        }
    }
}

fn read_engine_i64(conn: &rusqlite::Connection, key: &str) -> Option<i64> {
    conn.query_row(
        "SELECT value FROM engine_state WHERE key = ?1",
        [key],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| raw.trim().parse::<i64>().ok())
}

fn write_engine_i64(conn: &rusqlite::Connection, key: &str, value: i64) {
    conn.execute(
        "INSERT OR REPLACE INTO engine_state(key, value, updated_at) VALUES(?1, ?2, ?3)",
        (key, value.to_string(), crate::now()),
    )
    .ok();
}

/// 自动全局复盘：失败只告警，不阻断平仓复盘链路；并发时直接跳过。
async fn maybe_run_global_review(state: &AiState) {
    let (cfg, total, last) = {
        let conn = state.db.lock();
        let cfg = evolution_cfg(&conn);
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE closed_at > 0",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let last = read_engine_i64(&conn, GLOBAL_REVIEW_LAST_KEY).unwrap_or(0);
        (cfg, total, last)
    };
    if !should_run_global_review(total, last, cfg.global_review_every_trades) {
        return;
    }
    if GLOBAL_REVIEWING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _guard = GlobalReviewGuard;
    // 进度只在复盘成功后由 global_review_inner 写入；失败时保留旧值，
    // 下一笔成交后会重试，而不是被提前写掉导致长期不再自动触发。
    if let Err((status, body)) = global_review_inner(state, &cfg).await {
        let detail = body["detail"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("未知错误");
        if let Ok(conn) = state.db.conn.lock() {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'warn','evolution',?2,?3)",
                (
                    crate::now(),
                    format!("自动全局复盘失败({}): {detail}", status.as_u16())
                        .chars()
                        .take(400)
                        .collect::<String>(),
                    serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
                ),
            );
        }
    }
}

fn insert_run(
    conn: &rusqlite::Connection,
    kind: &str,
    input_count: i64,
    produced: i64,
    replaced: i64,
    ok: bool,
    summary: &str,
    raw: &Value,
) {
    conn.execute(
        "INSERT INTO evolution_runs(ts, kind, input_count, produced, replaced, ok, summary, raw) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        (
            crate::now(),
            kind,
            input_count,
            produced,
            replaced,
            i64::from(ok),
            summary.chars().take(500).collect::<String>(),
            serde_json::to_string(raw).unwrap_or_else(|_| "{}".to_string()),
        ),
    )
    .ok();
}

fn review_messages(stats: &Value, trades: &[Value], existing: &[String]) -> Vec<ChatMessage> {
    vec![
        ChatMessage::new(
            "system",
            "你是交易复盘引擎。只输出一个 JSON 对象：{\"change_status\":\"CHANGE|NO_CHANGE\",\
             \"verdict\":\"...\",\"score\":0,\"diagnosis\":[\"...\"],\
             \"lessons\":[{\"title\":\"...\",\"rule\":\"...\",\"category\":\"entry|exit|risk|timing|position|market\",\
             \"confidence\":0.0,\"evidence\":\"...\",\"replaces\":\"\"}]}。\
             示例格式：{\"change_status\":\"CHANGE\",\"verdict\":\"...\",\"score\":60,\"diagnosis\":[\"...\"],\
             \"lessons\":[{\"title\":\"硬止损执行\",\"rule\":\"当空头仓位 ROE 低于 -12% 时必须立即市价平仓\",\
             \"category\":\"risk\",\"confidence\":0.7,\"evidence\":\"3 笔止损记录\"}]}。\
             lessons.rule 必须是字符串；禁止输出数组、空字符串或 title=null；每条规则必须含当/若/如果/一旦。\
             规则必须含触发条件（当/若/如果/一旦）。没有明确逐笔证据或规则无法验证时必须返回 NO_CHANGE 且 lessons 为空；\
不要仅因样本少于 10 笔就拒绝证据充分的单条规则，但不得把单笔极值或小样本分组统计外推为长期规律。\
              输出预算有限：diagnosis 最多 6 条、每条不超过 120 字；lessons 最多 3 条、rule 不超过 300 字。\
              不得给出杠杆建议。",
        ),
        ChatMessage::new(
            "user",
            &serde_json::to_string(&json!({
                "stats": stats,
                "trades": trades,
                "existing_titles": existing,
            }))
            .unwrap_or_else(|_| "{}".to_string()),
        ),
    ]
}

fn global_messages(stats: &Value, trades: &[Value], existing: &[Value]) -> Vec<ChatMessage> {
    vec![
        ChatMessage::new(
            "system",
            "你是跨交易全局复盘引擎。只输出一个 JSON 对象：{\"change_status\":\"CHANGE|NO_CHANGE\",\
             \"diagnosis\":[\"...\"],\"lessons\":[{\"title\":\"...\",\"rule\":\"...\",\
             \"category\":\"entry|exit|risk|timing|position|market\",\"confidence\":0.0,\
             \"evidence\":\"...\",\"replaces\":\"\"}],\"retire\":[{\"title\":\"...\",\"reason\":\"...\"}]}。\
             规则必须含触发条件；没有明确逐笔证据或规则无法验证时返回 NO_CHANGE；\
             不要仅因分组样本少于 10 笔就拒绝证据充分的单条规则，但不得把单笔极值或小样本分组统计外推为长期规律。\
             输出预算有限：diagnosis 最多 6 条、每条不超过 120 字；lessons 最多 3 条、retire 最多 3 条、rule 不超过 300 字。",
        ),
        ChatMessage::new(
            "user",
            &serde_json::to_string(&json!({
                "stats": stats,
                "trades": trades,
                "existing": existing,
            }))
            .unwrap_or_else(|_| "{}".to_string()),
        ),
    ]
}

async fn call_ai(
    state: &AiState,
    messages: &[ChatMessage],
    purpose: &str,
) -> Result<Option<Value>, String> {
    let selected = {
        let conn = state.db.lock();
        evolution_setting(&conn)
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string()
    };
    let (cfg, chain) = provider_chain_for_model(state, &selected);
    if chain.is_empty() {
        return Ok(None);
    }
    let mut call = ChatCall::new(messages, purpose);
    call.temperature = Some(0.3);
    // 8000 只是预算下限：供应商配置更大时按供应商上限请求，避免复盘 JSON 被思考耗尽后截断。
    call.max_tokens = Some(8000);
    call.min_max_tokens = true;
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return Err(outcome.error);
    }
    ai_client::extract_json(&outcome.text).map(|data| Some(Value::Object(data)))
}

#[derive(Deserialize)]
struct ReviewQuery {
    #[serde(default = "default_true")]
    force: bool,
}

fn default_true() -> bool {
    true
}

async fn review_trade(
    State(state): State<AiState>,
    Path(trade_id): Path<i64>,
    Query(query): Query<ReviewQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    review_trade_inner(&state, trade_id, query.force)
        .await
        .map(Json)
        .map_err(|(status, body)| (status, Json(body)))
}

/// 平仓触发与 HTTP 复盘共用同一条链路：攒够样本 → 调模型 → 审计入库。
pub(crate) async fn review_trade_inner(
    state: &AiState,
    trade_id: i64,
    force: bool,
) -> Result<Value, (StatusCode, Value)> {
    let (pending, injected, pnl) = {
        let conn = state.db.lock();
        let trade = load_trades(&conn, 5000, false, "")
            .into_iter()
            .find(|trade| trade.id == trade_id);
        let Some(trade) = trade else {
            return Err((StatusCode::BAD_REQUEST, json!({"detail": "交易不存在"})));
        };
        let injected = trade
            .features
            .get("injected_mantra_ids")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_i64)
            .collect::<Vec<_>>();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE reviewed = 0",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        (pending, injected, trade.pnl)
    };
    // 自动复盘固定等满 10 笔未复盘交易，再一次性复盘最新 10 条。
    let required = BATCH_REVIEW_LIMIT;
    if !force && pending < required {
        return Ok(json!({
            "ok": true,
            "skipped": true,
            "change_status": "NO_CHANGE",
            "reason": format!("等待批量样本（{pending}/{required}）"),
            "pending": pending,
            "applied": [],
            "insights": [],
        }));
    }
    if !injected.is_empty() {
        let conn = state.db.lock();
        for id in injected {
            conn.execute(
                "UPDATE mantras SET hits = hits + 1, wins = wins + ?2, losses = losses + ?3, \
                 updated_at = ?4 WHERE id = ?1",
                (
                    id,
                    i64::from(pnl > 0.0),
                    i64::from(pnl <= 0.0),
                    crate::now(),
                ),
            )
            .ok();
        }
    }
    let Json(value) = run_batch(state.clone(), force, None, Some(trade_id))
        .await
        .map_err(|(status, body)| (status, body.0))?;
    Ok(value)
}

/// 平仓事务提交后的复盘入口：进程内去重，并把结果/跳过原因写进事件流。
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
        let cfg = evolution_cfg(&conn);
        cfg.enabled && cfg.review_on_close
    };
    if !enabled {
        reviewing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&trade_id);
        return;
    }
    let result = review_trade_inner(&state, trade_id, false).await;
    let mut consumed = false;
    let (level, message, payload) = match result {
        Ok(value) if value["skipped"].as_bool().unwrap_or(false) => {
            // 低样本批量会先把样本标记已复盘，虽然没有调 AI，也算消费了样本；
            // 这种轮次同样要检查全局复盘，否则自动全局复盘永远等不到触发。
            consumed = value["sample_size"].as_i64().unwrap_or(0) > 0;
            (
                "warn",
                format!(
                    "交易 #{trade_id} 复盘跳过: {}",
                    value["reason"].as_str().unwrap_or("样本不足")
                ),
                json!({"trade_id": trade_id, "skipped": true, "result": value}),
            )
        }
        Ok(value) => {
            consumed = true;
            (
                "info",
                format!(
                    "交易 #{trade_id} 复盘完成: {} 笔样本, change_status={}",
                    value["sample_size"].as_i64().unwrap_or(0),
                    value["change_status"].as_str().unwrap_or("NO_CHANGE")
                ),
                json!({"trade_id": trade_id, "result": value}),
            )
        }
        Err((_, body)) => (
            "warn",
            format!(
                "交易 #{trade_id} 复盘失败: {}",
                body["detail"].as_str().unwrap_or("未知错误")
            ),
            json!({"trade_id": trade_id, "error": body}),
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
    reviewing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&trade_id);
    if consumed {
        maybe_run_global_review(&state).await;
    }
}

#[derive(Deserialize)]
struct BatchQuery {
    #[serde(default)]
    limit: i64,
    #[serde(default)]
    force: bool,
}

fn repair_rule_from_tags(conn: &rusqlite::Connection) -> usize {
    // 历史版本把 rule 参数写进了 tags，rule 列固定成 '[]'；这里迁回真实规则。
    conn.execute(
        "UPDATE mantras SET rule = tags, tags = '[]', updated_at = ?1 \
         WHERE (rule IS NULL OR trim(rule) IN ('', '[]')) \
           AND tags IS NOT NULL AND trim(tags) NOT IN ('', '[]') \
           AND (tags LIKE '%当%' OR tags LIKE '%若%' OR tags LIKE '%如果%' OR tags LIKE '%一旦%')",
        [crate::now()],
    )
    .unwrap_or(0)
}

fn cleanup_invalid_mantras(conn: &rusqlite::Connection) -> usize {
    repair_rule_from_tags(conn);
    let mut changed = conn
        .execute(
            "UPDATE mantras SET enabled = 0, visible = 0, updated_at = ?1 \
             WHERE enabled = 1 AND (rule IS NULL OR trim(rule) = '' OR trim(rule) = '[]')",
            [crate::now()],
        )
        .unwrap_or(0);
    changed += disable_low_sample_mantras(conn);
    changed
}

/// 批量复盘产出的心法必须过 10 笔证据门；历史低样本条目统一禁用。
fn disable_low_sample_mantras(conn: &rusqlite::Connection) -> usize {
    let now = crate::now();
    if let Ok(rows) = conn.execute(
        "UPDATE mantras SET enabled = 0, visible = 0, updated_at = ?1 \
         WHERE enabled = 1 AND source = 'batch_review' \
           AND CAST(json_extract(evidence, '$.sample_size') AS INTEGER) < ?2",
        (now, MIN_STRUCTURAL_SAMPLE),
    ) {
        return rows;
    }
    // 未编译 JSON1 或 evidence 非法 JSON 时退回 Rust 侧解析。
    let mut changed = 0;
    let mut ids: Vec<i64> = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT id, evidence FROM mantras WHERE enabled = 1 AND source = 'batch_review'")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (id, evidence) in rows.flatten() {
                let sample = evidence
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|value| value.get("sample_size").and_then(Value::as_i64));
                if sample.unwrap_or(0) < MIN_STRUCTURAL_SAMPLE {
                    ids.push(id);
                }
            }
        }
    }
    for id in ids {
        changed += conn
            .execute(
                "UPDATE mantras SET enabled = 0, visible = 0, updated_at = ?2 WHERE id = ?1",
                (id, now),
            )
            .unwrap_or(0);
    }
    changed
}

async fn review_batch(
    State(state): State<AiState>,
    Query(query): Query<BatchQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    run_batch(state, query.force, Some(query.limit), None).await
}

async fn run_batch(
    state: AiState,
    _force: bool,
    limit: Option<i64>,
    focus: Option<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (cfg, rows) = {
        let conn = state.db.lock();
        let cfg = evolution_cfg(&conn);
        let enabled: bool = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = 'evolution'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value.get("enabled").and_then(Value::as_bool))
            .unwrap_or(true);
        if !enabled {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"detail": "自进化已关闭"}).into(),
            ));
        }
        cleanup_invalid_mantras(&conn);
        let size = limit
            .filter(|value| *value > 0)
            .unwrap_or(BATCH_REVIEW_LIMIT)
            .clamp(1, BATCH_REVIEW_LIMIT);
        // 复盘的样本必须是待复盘的交易；force 只是绕过样本门槛，不能把已复盘交易重新拉进来。
        let mut rows = load_trades(&conn, size, true, "");
        let start = evolution_setting(&conn)
            .get("start_time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let start_epoch = start_time_epoch(&conn, &start);
        rows.retain(|trade| start_epoch <= 0 || trade.closed_at >= start_epoch);
        if let Some(id) = focus {
            if !rows.iter().any(|trade| trade.id == id) {
                if let Some(trade) = load_trades(&conn, 5000, true, "")
                    .into_iter()
                    .find(|trade| trade.id == id)
                {
                    // 手动复盘一条不在最新 10 条内的交易时，只复盘这一条。
                    rows = vec![trade];
                }
            }
        }
        (cfg, rows)
    };
    let sample_required = cfg.min_lesson_sample.clamp(1, BATCH_REVIEW_LIMIT);
    if (rows.len() as i64) < sample_required {
        let note = format!(
            "样本不足（{}/{}），已标记复盘但未形成规则",
            rows.len(),
            sample_required
        );
        if let Ok(conn) = state.db.conn.lock() {
            for trade in &rows {
                let _ = conn.execute(
                    "UPDATE trades SET reviewed = 1, review_note = ?2 WHERE id = ?1",
                    (trade.id, note.chars().take(900).collect::<String>()),
                );
            }
        }
        return Ok(json!({
            "ok": true,
            "skipped": true,
            "used_ai": false,
            "change_status": "NO_CHANGE",
            "reason": note,
            "pending": rows.len(),
            "sample_size": rows.len(),
            "applied": [],
            "insights": [],
        })
        .into());
    }
    // 心法属于结构性结论：不足 10 笔一律不调 AI、不写心法，只标记已复盘。
    if (rows.len() as i64) < MIN_STRUCTURAL_SAMPLE {
        let note = format!(
            "样本不足（{}/{}），已标记复盘但未形成心法",
            rows.len(),
            MIN_STRUCTURAL_SAMPLE
        );
        if let Ok(conn) = state.db.conn.lock() {
            for trade in &rows {
                let _ = conn.execute(
                    "UPDATE trades SET reviewed = 1, review_note = ?2 WHERE id = ?1",
                    (trade.id, note.chars().take(900).collect::<String>()),
                );
            }
        }
        return Ok(json!({
            "ok": true,
            "skipped": true,
            "used_ai": false,
            "change_status": "NO_CHANGE",
            "reason": note,
            "pending": rows.len(),
            "sample_size": rows.len(),
            "applied": [],
            "insights": [],
        })
        .into());
    }
    let stats = batch_stats(&rows);
    let payloads: Vec<Value> = rows
        .iter()
        .map(|trade| trade_payload(trade, false))
        .collect();
    let (existing, write_cfg) = {
        let conn = state.db.lock();
        let existing: Vec<String> = load_mantras(&conn)
            .into_iter()
            .filter(|row| row.superseded_by == 0)
            .map(|row| row.title)
            .collect();
        (existing, write_cfg(&conn))
    };
    let (ai_data, ai_error) = match call_ai(
        &state,
        &review_messages(&stats, &payloads, &existing),
        "review",
    )
    .await
    {
        Ok(data) => (data, String::new()),
        Err(error) => (None, error),
    };
    let mut lessons: Vec<Value> = Vec::new();
    let mut diagnosis: Vec<String> = Vec::new();
    let mut verdict = String::new();
    let mut score = 0_i64;
    let mut used_ai = false;
    let mut change_status = "NO_CHANGE".to_string();
    if let Some(data) = &ai_data {
        if let Some(map) = data.as_object() {
            lessons = map
                .get("lessons")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.is_object())
                        .take(3)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            diagnosis = map
                .get("diagnosis")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .take(4)
                        .map(|text| text.chars().take(200).collect::<String>())
                        .collect()
                })
                .unwrap_or_default();
            verdict = map
                .get("verdict")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            score = map.get("score").and_then(Value::as_i64).unwrap_or(0);
            used_ai = true;
            change_status = normalize_change(map, &lessons);
            if change_status == "NO_CHANGE" {
                lessons.clear();
            }
        }
    }
    let insights = if !used_ai || lessons.is_empty() {
        deterministic_insights(&rows)
    } else {
        Vec::new()
    };
    let applied = {
        let conn = state.db.lock();
        let mut applied: Vec<Value> = Vec::new();
        for item in &lessons {
            let result = upsert_lesson(
                &conn,
                &write_cfg,
                item,
                "batch_review",
                rows.len() as i64,
                &stats,
            );
            let action = result["action"].as_str().unwrap_or("");
            if action == "rejected" {
                applied.push(json!({
                    "action": "rejected",
                    "reason": result["reason"],
                    "title": result["title"],
                }));
            } else {
                applied.push(json!({
                    "action": action,
                    "title": result["mantra"]["title"],
                    "reason": "",
                }));
            }
        }
        applied
    };
    let produced = applied
        .iter()
        .filter(|item| matches!(item["action"].as_str(), Some("created") | Some("replaced")))
        .count() as i64;
    let replaced = applied
        .iter()
        .filter(|item| item["action"] == "replaced")
        .count() as i64;
    let note = if verdict.is_empty() {
        if insights.is_empty() {
            format!("NO_CHANGE（{} 笔台账样本）", rows.len())
        } else {
            insights.join("; ")
        }
    } else {
        verdict.clone()
    };
    {
        let conn = state.db.lock();
        for trade in &rows {
            conn.execute(
                "UPDATE trades SET reviewed = 1, review_note = ?2 WHERE id = ?1",
                (trade.id, note.chars().take(900).collect::<String>()),
            )
            .ok();
        }
        let archived = purge_superseded(&conn);
        let health = refresh_health(&conn, &cfg);
        let raw = json!({
            "change_status": change_status,
            "applied": applied,
            "diagnosis": diagnosis,
            "insights": insights,
            "used_ai": used_ai,
            "error": ai_error,
            "score": score,
            "sample_size": rows.len(),
            "stats": stats,
            "archived": archived,
            "health": health,
        });
        insert_run(
            &conn,
            "batch_review",
            rows.len() as i64,
            produced,
            replaced,
            true,
            &note,
            &raw,
        );
        let report = build_report(
            &conn,
            "batch_review",
            &stats,
            &rows,
            &change_status,
            &insights,
            &diagnosis,
            &applied,
            &ai_error,
        );
        persist_report(&conn, &report);
    }
    Ok(json!({
        "ok": true,
        "used_ai": used_ai,
        "error": ai_error,
        "change_status": change_status,
        "sample_size": rows.len(),
        "verdict": verdict,
        "score": score,
        "diagnosis": diagnosis,
        "insights": insights,
        "stats": stats,
        "applied": applied,
    })
    .into())
}

async fn health_refresh(State(state): State<AiState>) -> Json<Value> {
    let conn = state.db.lock();
    let cfg = evolution_cfg(&conn);
    let purged = purge_superseded(&conn);
    let result = refresh_health(&conn, &cfg);
    json!({
        "purged": purged,
        "health": result,
    })
    .into()
}

async fn global_review(
    State(state): State<AiState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cfg = {
        let conn = state.db.lock();
        evolution_cfg(&conn)
    };
    global_review_inner(&state, &cfg)
        .await
        .map(Json)
        .map_err(|(status, body)| (status, Json(body)))
}

async fn global_review_inner(
    state: &AiState,
    cfg: &EvolutionCfg,
) -> Result<Value, (StatusCode, Value)> {
    let (stats, rows, existing) = {
        let conn = state.db.lock();
        let mut rows = load_trades(&conn, 60, false, "");
        let start = evolution_setting(&conn)
            .get("start_time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let start_epoch = start_time_epoch(&conn, &start);
        rows.retain(|trade| start_epoch <= 0 || trade.closed_at >= start_epoch);
        let stats = batch_stats(&rows);
        let existing: Vec<Value> = load_mantras(&conn)
            .into_iter()
            .filter(|row| row.superseded_by == 0)
            .filter(|row| row.enabled)
            .take(40)
            .map(|row| json!({"title": row.title, "health": row.health}))
            .collect();
        (stats, rows, existing)
    };
    if (rows.len() as i64) < cfg.min_lesson_sample {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({"detail": format!("样本不足 (至少 {} 笔闭环交易)", cfg.min_lesson_sample)}),
        ));
    }
    let payloads: Vec<Value> = rows
        .iter()
        .map(|trade| trade_payload(trade, true))
        .collect();
    let (ai_data, ai_error) = match call_ai(
        state,
        &global_messages(&stats, &payloads, &existing),
        "global_review",
    )
    .await
    {
        Ok(data) => (data, String::new()),
        Err(error) => (None, error),
    };
    let mut diagnosis: Vec<String> = Vec::new();
    let mut applied: Vec<Value> = Vec::new();
    let mut retired: Vec<String> = Vec::new();
    let mut used_ai = false;
    let mut change_status = "NO_CHANGE".to_string();
    if let Some(data) = &ai_data {
        if let Some(map) = data.as_object() {
            used_ai = true;
            diagnosis = map
                .get("diagnosis")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .take(6)
                        .map(|text| text.chars().take(200).collect::<String>())
                        .collect()
                })
                .unwrap_or_default();
            let proposals: Vec<Value> = map
                .get("lessons")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.is_object())
                        .take(5)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            change_status = normalize_change(map, &proposals);
            let conn = state.db.lock();
            let cfg_write = write_cfg(&conn);
            if change_status != "NO_CHANGE" {
                for item in &proposals {
                    let result = upsert_lesson(
                        &conn,
                        &cfg_write,
                        item,
                        "global_review",
                        rows.len() as i64,
                        &stats,
                    );
                    applied.push(json!({
                        "action": if result["action"] == "rejected" { json!("rejected") } else { result["action"].clone() },
                        "title": result["mantra"]["title"],
                        "reason": result["reason"],
                    }));
                }
            }
            if let Some(items) = map.get("retire").and_then(Value::as_array) {
                for item in items.iter().take(5) {
                    let title = item.get("title").and_then(Value::as_str).unwrap_or("");
                    if title.is_empty() {
                        continue;
                    }
                    if let Some(row) = load_mantras(&conn).into_iter().find(|row| {
                        lesson_similarity(&row.title, "", title, "") >= 0.55
                            && row.superseded_by == 0
                    }) {
                        conn.execute(
                            "UPDATE mantras SET enabled = 0, updated_at = ?2 WHERE id = ?1",
                            (row.id, crate::now()),
                        )
                        .ok();
                        retired.push(row.title);
                    }
                }
            }
        }
    }
    if !used_ai {
        change_status = "NO_CHANGE".to_string();
        applied.clear();
        diagnosis = stats
            .get("by_reason")
            .and_then(Value::as_object)
            .map(|reasons| {
                reasons
                    .iter()
                    .map(|(reason, cell)| {
                        format!(
                            "{DETERMINISTIC_PREFIX} {reason}: {} 笔, 净 {:.4}U",
                            cell["n"].as_i64().unwrap_or(0),
                            cell["pnl"].as_f64().unwrap_or(0.0)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
    }
    {
        let conn = state.db.lock();
        let archived = purge_superseded(&conn);
        let health = refresh_health(&conn, cfg);
        let produced = applied
            .iter()
            .filter(|item| matches!(item["action"].as_str(), Some("created") | Some("replaced")))
            .count() as i64;
        let replaced = applied
            .iter()
            .filter(|item| item["action"] == "replaced")
            .count() as i64;
        let summary = if diagnosis.is_empty() {
            format!("全局复盘 NO_CHANGE（{} 笔样本）", rows.len())
        } else {
            diagnosis.join("; ")
        };
        let report = build_report(
            &conn,
            "global_review",
            &stats,
            &rows,
            &change_status,
            &[],
            &diagnosis,
            &applied,
            &ai_error,
        );
        insert_run(
            &conn,
            "global_review",
            rows.len() as i64,
            produced,
            replaced,
            true,
            &summary,
            &json!({
                "change_status": change_status,
                "applied": applied,
                "retired": retired,
                "stats": stats,
                "used_ai": used_ai,
                "error": ai_error,
                "archived": archived,
                "health": health,
            }),
        );
        persist_report(&conn, &report);
        // 全局复盘已经把样本消化掉了，待复盘状态必须清掉；否则面板会一直显示
        // 「待复盘」，而且同一批交易还会被下一次批量复盘重复消费。
        // 只更新 pending，避免覆盖逐笔复盘写下的 review_note。
        let note = format!("全局复盘：{}（{} 笔样本）", change_status, rows.len());
        for trade in &rows {
            let _ = conn.execute(
                "UPDATE trades SET reviewed = 1, review_note = ?2 \
                 WHERE id = ?1 AND reviewed = 0",
                (trade.id, note.chars().take(900).collect::<String>()),
            );
        }
        // 手动与自动共用同一条链路：成功后才前移进度，失败时下一笔成交还能重试。
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE closed_at > 0",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        write_engine_i64(&conn, GLOBAL_REVIEW_LAST_KEY, total);
    }
    Ok(json!({
        "ok": true,
        "used_ai": used_ai,
        "error": ai_error,
        "change_status": change_status,
        "diagnosis": diagnosis,
        "applied": applied,
        "retired": retired,
        "stats": stats,
    }))
}

#[derive(Deserialize)]
struct EffectivenessQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    mode: String,
}

fn default_limit() -> i64 {
    500
}

async fn effectiveness(
    State(state): State<AiState>,
    Query(query): Query<EffectivenessQuery>,
) -> Json<Value> {
    let limit = query.limit.clamp(1, 2000);
    let mode = query.mode.as_str();
    let mode = if matches!(mode, "demo" | "live") {
        mode
    } else {
        ""
    };
    let conn = state.db.lock();
    let rows = load_trades(&conn, limit, false, mode);
    drop(conn);
    let mut adopted: Vec<&TradeRow> = Vec::new();
    let mut control: Vec<&TradeRow> = Vec::new();
    for row in &rows {
        let injected = row
            .features
            .get("injected_mantra_ids")
            .and_then(Value::as_array)
            .map(|items| !items.is_empty())
            .unwrap_or(false);
        let ids = row
            .mantra_ids
            .as_array()
            .map(|items| !items.is_empty())
            .unwrap_or(false);
        if injected || ids {
            adopted.push(row);
        } else {
            control.push(row);
        }
    }
    let summarize = |group: &[&TradeRow]| -> Value {
        let total = group.len() as i64;
        if total == 0 {
            return json!({"trades": 0, "win_rate": 0.0, "pnl": 0.0, "avg_pnl": 0.0});
        }
        let wins = group.iter().filter(|trade| trade.pnl > 0.0).count() as i64;
        let pnl: f64 = group.iter().map(|trade| trade.pnl).sum();
        json!({
            "trades": total,
            "win_rate": round_n(wins as f64 / total as f64 * 100.0, 2),
            "pnl": round_n(pnl, 6),
            "avg_pnl": round_n(pnl / total as f64, 6),
        })
    };
    let adopted_view = summarize(&adopted);
    let control_view = summarize(&control);
    let sample_enough = adopted.len() >= 10 && control.len() >= 10;
    let conclusion = if !sample_enough {
        format!(
            "样本不足（采用 {} 笔 / 对照 {} 笔，各需 10 笔），仅展示数据，不下结论",
            adopted.len(),
            control.len()
        )
    } else {
        let a = adopted_view["avg_pnl"].as_f64().unwrap_or(0.0);
        let c = control_view["avg_pnl"].as_f64().unwrap_or(0.0);
        if a > c {
            "采用组平均盈亏高于对照组（观察性，不代表因果）".to_string()
        } else if a < c {
            "采用组平均盈亏低于对照组（观察性，不代表因果）".to_string()
        } else {
            "采用组与对照组平均盈亏相同（观察性，不代表因果）".to_string()
        }
    };
    json!({
        "adopted": adopted_view,
        "control": control_view,
        "min_sample": 10,
        "sample_enough": sample_enough,
        "conclusion": conclusion,
    })
    .into()
}

#[derive(Deserialize, Default)]
struct RunQuery {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    force: bool,
}

fn evolution_setting(conn: &rusqlite::Connection) -> Value {
    let raw = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'evolution'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
        .unwrap_or_else(|| json!({}));
    json!({
        "model_id": raw.get("model_id").and_then(Value::as_str).unwrap_or("auto"),
        "reasoning_effort": raw.get("reasoning_effort").and_then(Value::as_str).unwrap_or("high"),
        "thinking_timeout": raw.get("thinking_timeout").and_then(Value::as_f64).unwrap_or(300.0).clamp(60.0, 600.0),
        "analysis_depth": raw.get("analysis_depth").and_then(Value::as_str).unwrap_or("deep"),
        "start_time": raw.get("start_time").and_then(Value::as_str).unwrap_or("2026-09-01 00:00:00"),
    })
}

fn save_evolution_setting(conn: &rusqlite::Connection, patch: &Value) -> Value {
    let mut current = evolution_setting(conn);
    let Some(object) = current.as_object_mut() else {
        return current;
    };
    if let Some(model_id) = patch.get("model_id").and_then(Value::as_str) {
        object.insert(
            "model_id".to_string(),
            json!(if model_id.trim().is_empty() {
                "auto".to_string()
            } else {
                model_id.trim().to_string()
            }),
        );
    }
    if let Some(effort) = patch.get("reasoning_effort").and_then(Value::as_str) {
        if ["low", "medium", "high", "max"].contains(&effort) {
            object.insert("reasoning_effort".to_string(), json!(effort));
        }
    }
    if let Some(timeout) = patch.get("thinking_timeout").and_then(Value::as_f64) {
        object.insert(
            "thinking_timeout".to_string(),
            json!(timeout.clamp(60.0, 600.0)),
        );
    }
    if let Some(depth) = patch.get("analysis_depth").and_then(Value::as_str) {
        if ["standard", "deep"].contains(&depth) {
            object.insert("analysis_depth".to_string(), json!(depth));
        }
    }
    if let Some(start) = patch.get("start_time").and_then(Value::as_str) {
        if !start.trim().is_empty() {
            object.insert("start_time".to_string(), json!(start.trim()));
        }
    }
    let now = crate::now();
    conn.execute(
        "INSERT INTO app_settings(key,value,updated_at) VALUES('evolution',?1,?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (
            serde_json::to_string(&current).unwrap_or_else(|_| "{}".to_string()),
            now,
        ),
    )
    .ok();
    current
}

fn available_models(conn: &rusqlite::Connection) -> Vec<Value> {
    let Ok(mut statement) = conn.prepare(
        "SELECT m.id, m.provider_id, p.name, m.model, p.enabled, p.api_key_enc \
         FROM ai_models m JOIN ai_providers p ON p.id = m.provider_id \
         ORDER BY p.priority ASC, p.id ASC, m.id ASC",
    ) else {
        return Vec::new();
    };
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "id": row.get::<_, i64>(0)?,
            "provider_id": row.get::<_, i64>(1)?,
            "name": row.get::<_, String>(2).unwrap_or_default(),
            "model": row.get::<_, String>(3).unwrap_or_default(),
            "enabled": row.get::<_, i64>(4).unwrap_or(0) != 0,
            "has_key": !row.get::<_, String>(5).unwrap_or_default().is_empty(),
        }))
    });
    match rows {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

fn effective_model_id(cfg: &Value, models: &[Value]) -> String {
    let model_id = cfg
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if model_id != "auto" && !model_id.is_empty() {
        return model_id.to_string();
    }
    models
        .iter()
        .find(|model| {
            model
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .and_then(|model| model.get("model").and_then(Value::as_str))
        .filter(|model| !model.is_empty())
        .unwrap_or("auto")
        .to_string()
}

fn start_time_epoch(conn: &rusqlite::Connection, value: &str) -> i64 {
    if value.trim().is_empty() {
        return 0;
    }
    conn.query_row(
        "SELECT CAST(strftime('%s', ?1) AS INTEGER)",
        [value.trim()],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

fn build_report(
    conn: &rusqlite::Connection,
    kind: &str,
    stats: &Value,
    rows: &[TradeRow],
    change_status: &str,
    insights: &[String],
    diagnosis: &[String],
    applied: &[Value],
    ai_error: &str,
) -> Value {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for trade in rows {
        trade.id.hash(&mut hasher);
        trade.closed_at.hash(&mut hasher);
        trade.pnl.to_bits().hash(&mut hasher);
    }
    let ledger_revision = format!("{:016x}", hasher.finish());
    let total = rows.len() as i64;
    let wins = rows.iter().filter(|trade| trade.pnl > 0.0).count() as f64;
    let gross_win: f64 = rows
        .iter()
        .filter(|trade| trade.pnl > 0.0)
        .map(|trade| trade.pnl)
        .sum();
    let gross_loss: f64 = rows
        .iter()
        .filter(|trade| trade.pnl <= 0.0)
        .map(|trade| trade.pnl.abs())
        .sum();
    let profit_factor = if gross_loss > 0.0 {
        (gross_win / gross_loss * 100.0).round() / 100.0
    } else if gross_win > 0.0 {
        99.0
    } else {
        0.0
    };
    let core_lessons: Vec<String> = load_mantras(conn)
        .into_iter()
        .filter(|row| row.enabled && row.superseded_by == 0)
        .map(|row| format!("【{}】{}", row.title, row.rule))
        .collect();
    json!({
        "timestamp": crate::now(),
        "kind": kind,
        "ledger_revision": ledger_revision,
        "total_trades": total,
        "win_rate": if total > 0 { (wins / total as f64 * 1000.0).round() / 10.0 } else { 0.0 },
        "profit_factor": profit_factor,
        "mode": "NanoQuant Native Heuristic Memory",
        "change_status": change_status,
        "retired_lessons": [],
        "retired_count": 0,
        "memory_preserved": false,
        "insights": insights,
        "diagnosis_insights": insights,
        "actions_taken": applied,
        "core_lessons": core_lessons,
        "snapshot_audit": stats.get("snapshot_audit").cloned().unwrap_or(Value::Null),
        "quality": stats.get("quality").cloned().unwrap_or(Value::Null),
        "breakdown": stats.get("breakdown").cloned().unwrap_or(Value::Null),
        "evidence_coverage_pct": stats.get("evidence_coverage_pct").cloned().unwrap_or(json!(0.0)),
        "exit_cause_coverage_pct": stats.get("exit_cause_coverage_pct").cloned().unwrap_or(json!(0.0)),
        "evidence_gap_reasons": stats.get("evidence_gap_reasons").cloned().unwrap_or(json!([])),
        "llm_error": ai_error,
        "diagnosis": diagnosis,
        "stats": stats,
    })
}

fn persist_report(conn: &rusqlite::Connection, report: &Value) {
    let now = crate::now();
    let _ = conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES('evolution.last_report',?1,?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (
            serde_json::to_string(report).unwrap_or_else(|_| "{}".to_string()),
            now,
        ),
    );
}

async fn report(State(state): State<AiState>) -> Json<Value> {
    let conn = state.db.lock();
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='evolution.last_report'",
            [],
            |row| row.get(0),
        )
        .ok();
    drop(conn);
    let parsed = raw
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok());
    json!({
        "ok": true,
        "report": parsed,
        "message": if parsed.is_some() { "" } else { "暂无复盘报告，请先执行批量或全局复盘" },
    })
    .into()
}

async fn get_config(State(state): State<AiState>) -> Json<Value> {
    let conn = state.db.lock();
    let cfg = evolution_setting(&conn);
    let models = available_models(&conn);
    let active_trades_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM trades WHERE closed_at > 0",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    drop(conn);
    json!({
        "ok": true,
        "evolution_start_time": cfg.get("start_time").cloned().unwrap_or(json!("2026-09-01 00:00:00")),
        "active_trades_count": active_trades_count,
        "model_id": cfg.get("model_id").cloned().unwrap_or(json!("auto")),
        "effective_model_id": effective_model_id(&cfg, &models),
        "reasoning_effort": cfg.get("reasoning_effort").cloned().unwrap_or(json!("high")),
        "thinking_timeout": cfg.get("thinking_timeout").cloned().unwrap_or(json!(300.0)),
        "analysis_depth": cfg.get("analysis_depth").cloned().unwrap_or(json!("deep")),
        "available_models": models,
        "note": "早于此时间的历史人工合约订单将被自动过滤，仅复盘此时间之后的量化实盘单。",
    })
    .into()
}

async fn put_config(State(state): State<AiState>, Json(body): Json<Value>) -> Json<Value> {
    let conn = state.db.lock();
    let cfg = save_evolution_setting(&conn, &body);
    let models = available_models(&conn);
    drop(conn);
    json!({
        "ok": true,
        "evolution_start_time": cfg.get("start_time").cloned().unwrap_or(json!("2026-09-01 00:00:00")),
        "model_id": cfg.get("model_id").cloned().unwrap_or(json!("auto")),
        "effective_model_id": effective_model_id(&cfg, &models),
        "reasoning_effort": cfg.get("reasoning_effort").cloned().unwrap_or(json!("high")),
        "thinking_timeout": cfg.get("thinking_timeout").cloned().unwrap_or(json!(300.0)),
        "analysis_depth": cfg.get("analysis_depth").cloned().unwrap_or(json!("deep")),
        "available_models": models,
        "effect": "自进化配置已保存，下次复盘生效",
    })
    .into()
}

async fn models(State(state): State<AiState>) -> Json<Value> {
    let conn = state.db.lock();
    let models = available_models(&conn);
    drop(conn);
    json!({ "ok": true, "models": models }).into()
}

async fn test_model(State(state): State<AiState>, Json(body): Json<Value>) -> Json<Value> {
    let started = std::time::Instant::now();
    let messages = vec![
        ChatMessage::new(
            "system",
            "You are a quantitative trading evolution probe. Respond strictly with {\"status\":\"ok\"}.",
        ),
        ChatMessage::new("user", "Ping: verify reasoning and connection."),
    ];
    let outcome = call_ai(&state, &messages, "evolution_test").await;
    match outcome {
        Ok(Some(value)) => json!({
            "ok": true,
            "model": body.get("model_id").and_then(Value::as_str).unwrap_or("auto"),
            "latency_ms": started.elapsed().as_millis() as i64,
            "message": value,
        }),
        Ok(None) => json!({
            "ok": false,
            "model": body.get("model_id").and_then(Value::as_str).unwrap_or("auto"),
            "latency_ms": started.elapsed().as_millis() as i64,
            "message": "没有可用的 AI provider（请先在 AI 设置中配置并启用）",
        }),
        Err(error) => json!({
            "ok": false,
            "model": body.get("model_id").and_then(Value::as_str).unwrap_or("auto"),
            "latency_ms": started.elapsed().as_millis() as i64,
            "message": error,
        }),
    }
    .into()
}

async fn run(
    State(state): State<AiState>,
    Query(query): Query<RunQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if query.kind == "global" {
        let cfg = {
            let conn = state.db.lock();
            evolution_cfg(&conn)
        };
        global_review_inner(&state, &cfg)
            .await
            .map(Json)
            .map_err(|(status, body)| (status, Json(body)))
    } else {
        run_batch(state, query.force, None, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_client::{AiTransport, BoxFuture, HttpReply};
    use crate::ai_market::UnavailableMarket;
    use crate::ai_providers::AiState;
    use crate::db::Db;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use std::sync::Mutex;
    use tower::ServiceExt;

    use crate::test_support::MASTER_KEY;

    struct FakeTransport {
        replies: Mutex<Vec<HttpReply>>,
    }

    impl AiTransport for FakeTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            let reply = self
                .replies
                .lock()
                .unwrap()
                .drain(..1)
                .next()
                .unwrap_or(HttpReply {
                    status: 500,
                    body: "fixture exhausted".to_string(),
                });
            Box::pin(async move { Ok(reply) })
        }

        fn get_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            Box::pin(async move {
                Ok(HttpReply {
                    status: 404,
                    body: "not found".to_string(),
                })
            })
        }
    }

    fn fixture(path: &std::path::Path, with_ai: bool) -> Db {
        let provider_sql = if with_ai {
            "INSERT INTO ai_providers VALUES(1,'alpha','openai_chat','https://api.example.com/v1', \
             'k', 'deepseek-v4', 0.2, 1024, 'auto', 5, 1, 1, 10, 'primary', '{}', 1, 1);"
        } else {
            ""
        };
        let cipher = crate::secret::encrypt_secret(MASTER_KEY, "sk-test").unwrap();
        let sql = format!(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, purpose TEXT, \
             ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT); \
             CREATE TABLE ai_providers(id INTEGER PRIMARY KEY, name TEXT, protocol TEXT, base_url TEXT, \
             api_key_enc TEXT, model TEXT, temperature REAL, max_tokens INTEGER, reasoning_effort TEXT, \
             timeout_sec INTEGER, json_mode INTEGER, enabled INTEGER, priority INTEGER, role TEXT, \
             extra TEXT, created_at INTEGER, updated_at INTEGER); \
             CREATE TABLE mantras(id INTEGER PRIMARY KEY, title TEXT, rule TEXT, tags TEXT, category TEXT, \
             source TEXT, confidence REAL, health REAL, hits INTEGER, wins INTEGER, losses INTEGER, \
             enabled INTEGER, visible INTEGER, version INTEGER, superseded_by INTEGER, evidence TEXT, \
             created_at INTEGER, updated_at INTEGER, expires_at INTEGER); \
             CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
             exit_price REAL, leverage REAL, notional REAL, pnl REAL, pnl_pct REAL, roi_pct REAL, fees REAL, \
             opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, exit_reason TEXT, ai_confidence REAL, \
             ai_reason TEXT, signal_score REAL, slippage_bps REAL, mode TEXT, reviewed INTEGER, review_note TEXT, \
             features TEXT, mantra_ids TEXT); \
             CREATE TABLE evolution_runs(id INTEGER PRIMARY KEY, ts INTEGER, kind TEXT, input_count INTEGER, \
             produced INTEGER, replaced INTEGER, ok INTEGER, summary TEXT, raw TEXT); \
             INSERT INTO app_settings VALUES('evolution','{{\"enabled\":true,\"start_time\":\"\",\"min_lesson_sample\":2,\"min_health_sample\":10,\"min_confidence\":0.5,\"guard_strict\":true,\"max_active_mantras\":40,\"ttl_days\":7,\"max_rule_chars\":420}}',0); \
             INSERT INTO app_settings VALUES('ai','{{\"enabled\":true,\"mode\":\"single\",\"provider_id\":1,\"fallback_provider_ids\":[],\"min_confidence\":0.45,\"max_calls_per_hour\":30,\"timeout_sec\":5,\"decision_schema_version\":2}}',0); \
             INSERT INTO engine_state VALUES('mode','demo',0); \
             INSERT INTO mantras VALUES(1,'追高','当突破前高时追多','[]','entry','manual',0.8,0.7,0,0,0,1,1,1,0,'{{}}',100,100,0); \
             {provider_sql}"
        );
        let db = crate::test_support::temp_db(path, &sql);
        if with_ai {
            db.lock()
                .execute("UPDATE ai_providers SET api_key_enc = ?1", [&cipher])
                .unwrap();
        }
        db.lock()
            .execute_batch(
                "INSERT INTO trades VALUES(1,'BTCUSDT','long',0.1,100,110,5,0,10,10,50,0.2,900,1000,100,'tp',0.7,'ok',0.8,0,'demo',0,'', \
             '{\"injected_mantra_ids\":[1]}','[1]'); \
             INSERT INTO trades VALUES(2,'BTCUSDT','short',0.1,100,90,5,0,-10,-10,-50,0.2,800,900,100,'sl',0.6,'bad',0.5,0,'demo',0,'', \
             '{\"injected_mantra_ids\":[1]}','[]'); \
             INSERT INTO trades VALUES(3,'ETHUSDT','long',0.1,100,120,5,0,20,20,100,0.2,700,800,100,'tp',0.8,'ok',0.9,0,'demo',0,'', \
             '{}','[]');",
            )
            .unwrap();
        db
    }

    /// 追加 `count` 笔待复盘闭环交易，用于跨过 10 笔结构性证据门。
    fn seed_pending_trades(db: &Db, count: i64) {
        let conn = db.lock();
        for offset in 0..count {
            let id = 10 + offset;
            conn.execute(
                "INSERT INTO trades VALUES(?1,'BTCUSDT','long',0.1,100,105,5,0,5,5,25,0.1,600,700,100,'tp',0.7,'ok',0.7,0,'demo',0,'','{}','[]')",
                [id],
            )
            .unwrap();
        }
    }

    fn ai_lesson_reply() -> HttpReply {
        let inner = r#"{"change_status":"CHANGE","verdict":"样本显示止盈有效","score":70,"diagnosis":["tp 组表现更好"],"lessons":[{"title":"止盈优先","rule":"当浮盈达到 2R 时先落袋一半","category":"exit","confidence":0.7,"evidence":"10 笔样本"}]}"#;
        HttpReply {
            status: 200,
            body: json!({"choices":[{"message":{"content":inner},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}).to_string(),
        }
    }

    struct CaptureTransport {
        bodies: Mutex<Vec<Value>>,
        status: u16,
        body: String,
    }

    impl AiTransport for CaptureTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            body: &'a Value,
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            self.bodies.lock().unwrap().push(body.clone());
            let status = self.status;
            let text = self.body.clone();
            Box::pin(async move { Ok(HttpReply { status, body: text }) })
        }

        fn get_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            Box::pin(async move {
                Ok(HttpReply {
                    status: 404,
                    body: "not found".to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn review_budget_uses_provider_ceiling_as_floor() {
        let path = std::env::temp_dir().join("nq-evo-review-budget.db");
        let db = fixture(&path, true);
        let reply = ai_lesson_reply();
        let capture = Arc::new(CaptureTransport {
            bodies: Mutex::new(Vec::new()),
            status: reply.status,
            body: reply.body,
        });
        let transport: Arc<dyn AiTransport> = capture.clone();
        let state = AiState::with_transport(db.clone(), MASTER_KEY.as_bytes().to_vec(), transport)
            .with_market(Arc::new(UnavailableMarket));
        let messages = review_messages(&json!({"sample_size": 0}), &[], &[]);

        assert!(call_ai(&state, &messages, "review")
            .await
            .unwrap()
            .is_some());
        // fixture 的供应商上限是 1024：显式 8000 必须作为下限生效。
        assert_eq!(capture.bodies.lock().unwrap()[0]["max_tokens"], json!(8000));

        db.lock()
            .execute("UPDATE ai_providers SET max_tokens = 32000", [])
            .unwrap();
        assert!(call_ai(&state, &messages, "review")
            .await
            .unwrap()
            .is_some());
        // 供应商上限更大时，请求预算必须跟随供应商，而不是继续卡在 8000。
        assert_eq!(
            capture.bodies.lock().unwrap()[1]["max_tokens"],
            json!(32000)
        );
        let _ = std::fs::remove_file(&path);
    }

    fn app(db: Db, transport: Arc<dyn AiTransport>) -> Router {
        Router::new().nest("/api/v1", routes()).with_state(
            AiState::with_transport(db, MASTER_KEY.as_bytes().to_vec(), transport)
                .with_market(Arc::new(UnavailableMarket)),
        )
    }

    async fn request(router: Router, method: &str, uri: &str) -> (StatusCode, Value) {
        let response = router
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn inserted_lesson_keeps_rule_in_rule_column() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("nq-evo-rule-{stamp}.db"));
        let db = fixture(&path, false);
        let conn = db.lock();
        let cfg = write_cfg(&conn);
        let result = insert_lesson(
            &conn,
            &cfg,
            "测试规则",
            "当价格突破前高时入场",
            "entry",
            0.7,
            "manual",
            &json!({}),
            None,
            1,
        );
        let id = result["mantra"]["id"].as_i64().unwrap();
        let (rule, tags): (String, String) = conn
            .query_row(
                "SELECT rule, tags FROM mantras WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(rule, "当价格突破前高时入场");
        assert_eq!(tags, "[]");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn effectiveness_splits_adopted_and_control_and_refuses_conclusions() {
        let path = std::env::temp_dir().join("nq-evo-effectiveness.db");
        let db = fixture(&path, false);
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) =
            request(router, "GET", "/api/v1/evolution/effectiveness?mode=demo").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["adopted"]["trades"], 2);
        assert_eq!(body["control"]["trades"], 1);
        assert_eq!(body["sample_enough"], false);
        assert!(body["conclusion"].as_str().unwrap().contains("样本不足"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn health_refresh_recomputes_counts_from_injected_trades() {
        let path = std::env::temp_dir().join("nq-evo-health.db");
        let db = fixture(&path, false);
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) = request(router, "POST", "/api/v1/evolution/health-refresh").await;
        assert_eq!(status, StatusCode::OK);
        let item = body["health"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == 1)
            .unwrap();
        assert_eq!(item["hits"], 2);
        assert_eq!(item["wins"], 1);
        assert_eq!(item["losses"], 1);
        assert_eq!(item["health"], 0.55, "样本不足 10 笔时用先验分");
        let conn = db.lock();
        let updated: i64 = conn
            .query_row("SELECT updated_at FROM mantras WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(updated > 100);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn review_batch_without_ai_stays_no_change_but_marks_reviewed() {
        let path = std::env::temp_dir().join("nq-evo-batch.db");
        let db = fixture(&path, false);
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) =
            request(router, "POST", "/api/v1/evolution/review-batch?force=true").await;
        assert_eq!(status, StatusCode::OK, "{}", body);
        assert_eq!(body["used_ai"], false);
        assert_eq!(body["skipped"], true, "不足 10 笔必须跳过: {body}");
        assert_eq!(body["change_status"], "NO_CHANGE");
        assert!(body["reason"].as_str().unwrap().contains("3/10"));
        assert!(body["insights"].as_array().unwrap().is_empty());
        let conn = db.lock();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE reviewed = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0, "复盘后全部标记已读");
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM evolution_runs WHERE kind = 'batch_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 0, "低样本跳过不生成复盘记录");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn review_with_ai_creates_lesson_and_missing_trade_is_400() {
        let path = std::env::temp_dir().join("nq-evo-ai.db");
        let db = fixture(&path, true);
        seed_pending_trades(&db, 7);
        let transport = Arc::new(FakeTransport {
            replies: Mutex::new(vec![HttpReply {
                status: 200,
                body: "{\"choices\":[{\"message\":{\"content\":\"{\\\"change_status\\\":\\\"CHANGE\\\",\\\"verdict\\\":\\\"样本显示止盈有效\\\",\\\"score\\\":70,\\\"diagnosis\\\":[\\\"tp 组表现更好\\\"],\\\"lessons\\\":[{\\\"title\\\":\\\"止盈优先\\\",\\\"rule\\\":\\\"当浮盈达到 2R 时先落袋一半\\\",\\\"category\\\":\\\"exit\\\",\\\"confidence\\\":0.7,\\\"evidence\\\":\\\"3 笔样本\\\"}]}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}".to_string(),
            }]),
        });
        let router = app(db.clone(), transport);
        let (status, body) = request(
            router.clone(),
            "POST",
            "/api/v1/evolution/review/1?force=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", body);
        assert_eq!(body["used_ai"], true);
        assert_eq!(body["change_status"], "CHANGE");
        assert_eq!(body["applied"].as_array().unwrap().len(), 1);
        let conn = db.lock();
        let created: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mantras WHERE source = 'batch_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created, 1);
        drop(conn);

        let (status, _) = request(router, "POST", "/api/v1/evolution/review/999?force=true").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn batch_with_two_samples_does_not_create_mantra() {
        let path = std::env::temp_dir().join("nq-evo-low-sample.db");
        let db = fixture(&path, true);
        db.lock()
            .execute("UPDATE trades SET reviewed = 1 WHERE id = 3", [])
            .unwrap();
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(vec![ai_lesson_reply()]),
            }),
        );
        let (status, body) =
            request(router, "POST", "/api/v1/evolution/review-batch?force=true").await;
        assert_eq!(status, StatusCode::OK, "{}", body);
        assert_eq!(body["used_ai"], false, "2 笔样本不得调用 AI: {body}");
        assert_eq!(body["skipped"], true);
        assert_eq!(body["change_status"], "NO_CHANGE");
        assert!(body["reason"].as_str().unwrap().contains("2/10"));
        let conn = db.lock();
        let mantras: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mantras WHERE source = 'batch_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mantras, 0, "低样本不得写入心法");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn batch_with_ten_samples_can_create_mantra() {
        let path = std::env::temp_dir().join("nq-evo-ten-sample.db");
        let db = fixture(&path, true);
        seed_pending_trades(&db, 7);
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(vec![ai_lesson_reply()]),
            }),
        );
        let (status, body) =
            request(router, "POST", "/api/v1/evolution/review-batch?force=true").await;
        assert_eq!(status, StatusCode::OK, "{}", body);
        assert_eq!(body["used_ai"], true);
        assert_eq!(body["change_status"], "CHANGE");
        assert_eq!(body["sample_size"], 10);
        assert_eq!(body["applied"].as_array().unwrap().len(), 1);
        let conn = db.lock();
        let (sample, enabled, visible): (i64, i64, i64) = conn
            .query_row(
                "SELECT CAST(json_extract(evidence, '$.sample_size') AS INTEGER), enabled, visible \
                 FROM mantras WHERE source = 'batch_review' AND superseded_by = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(sample, 10, "心法证据记录 10 笔样本");
        assert_eq!((enabled, visible), (1, 1), "满 10 笔样本的心法保持启用");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cleanup_disables_low_sample_mantras() {
        let path = std::env::temp_dir().join("nq-evo-cleanup-low-sample.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO mantras VALUES(20,'低样本','当量比放大时追多','[]','entry','batch_review',0.7,0.6,0,0,0,1,1,1,0, \
             '{\"sample_size\":2}',200,200,0); \
             INSERT INTO mantras VALUES(21,'足量','当回踩不破时开多','[]','entry','batch_review',0.7,0.6,0,0,0,1,1,1,0, \
             '{\"sample_size\":12}',200,200,0);",
        )
        .unwrap();
        let changed = cleanup_invalid_mantras(&conn);
        assert_eq!(changed, 1, "只禁用低样本条目");
        let (low_enabled, low_visible): (i64, i64) = conn
            .query_row(
                "SELECT enabled, visible FROM mantras WHERE id=20",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((low_enabled, low_visible), (0, 0));
        let high_enabled: i64 = conn
            .query_row("SELECT enabled FROM mantras WHERE id=21", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(high_enabled, 1, "10 笔以上样本的心法保留");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn global_review_requires_samples_then_reports_ledger_facts() {
        let path = std::env::temp_dir().join("nq-evo-global.db");
        let db = fixture(&path, false);
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) =
            request(router.clone(), "POST", "/api/v1/evolution/global-review").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["used_ai"], false);
        assert_eq!(body["change_status"], "NO_CHANGE");
        assert!(body["diagnosis"][0]
            .as_str()
            .unwrap()
            .contains(DETERMINISTIC_PREFIX));
        let conn = db.lock();
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM evolution_runs WHERE kind = 'global_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 1);
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE reviewed = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0, "全局复盘后不能再显示待复盘");
        let note: String = conn
            .query_row("SELECT review_note FROM trades WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(note.contains("全局复盘"), "note={note}");
        let last: i64 = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key = 'evolution.global_review_last'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(last, 3, "手动全局复盘也要前移进度，避免自动复盘重复跑");
        drop(conn);

        let empty_path = std::env::temp_dir().join("nq-evo-global-empty.db");
        let empty = fixture(&empty_path, false);
        empty.lock().execute("DELETE FROM trades", []).unwrap();
        let router = app(
            empty.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) = request(router, "POST", "/api/v1/evolution/global-review").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"].as_str().unwrap().contains("样本不足"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&empty_path);
    }

    #[tokio::test]
    async fn review_batch_rejects_when_evolution_is_disabled() {
        let path = std::env::temp_dir().join("nq-evo-disabled.db");
        let db = fixture(&path, false);
        db.lock()
            .execute(
                "UPDATE app_settings SET value = '{\"enabled\":false}' WHERE key = 'evolution'",
                [],
            )
            .unwrap();
        let router = app(
            db.clone(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let (status, body) =
            request(router, "POST", "/api/v1/evolution/review-batch?force=true").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"].as_str().unwrap().contains("自进化已关闭"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fresh_lesson_merges_within_six_hours_then_replaces_after_the_window() {
        let path = std::env::temp_dir().join("nq-evo-merge-window.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        conn.execute(
            "UPDATE mantras SET title='突破确认', rule='当突破前高并且量比放大时追多', updated_at=?1 WHERE id=1",
            [crate::now()],
        )
        .unwrap();
        let cfg = crate::evolution_api::write_cfg(&conn);
        let item = json!({
            "title": "突破确认",
            "rule": "当突破前高并且量比放大时追多",
            "category": "entry",
            "confidence": 0.9,
            "evidence": "同场景再次验证",
        });
        let merged = upsert_lesson(&conn, &cfg, &item, "test", 3, &json!({}));
        assert_eq!(
            merged["action"], "merged",
            "6 小时内未验证的同场景结论只能合并: {merged}"
        );
        conn.execute(
            "UPDATE mantras SET updated_at=?1 WHERE id=1",
            [crate::now() - 7 * 3600],
        )
        .unwrap();
        let replaced = upsert_lesson(&conn, &cfg, &item, "test", 3, &json!({}));
        assert_eq!(
            replaced["action"], "replaced",
            "过了 6 小时且置信度更高才允许替代: {replaced}"
        );
        let old_id: i64 = replaced["mantra"]["id"].as_i64().unwrap();
        drop(conn);
        let conn = db.lock();
        let superseded: i64 = conn
            .query_row("SELECT superseded_by FROM mantras WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(superseded, old_id);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn evolution_cfg_reads_archive_and_global_review_keys() {
        let path = std::env::temp_dir().join("nq-evo-cfg-wire.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        let defaults = evolution_cfg(&conn);
        assert_eq!(defaults.archive_health_threshold, 0.45, "缺省归档阈值 0.45");
        assert!(defaults.auto_disable_negative, "缺省自动禁用负向心法");
        assert_eq!(
            defaults.global_review_every_trades, 10,
            "缺省每 10 笔全局复盘"
        );
        conn.execute(
            "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
            [r#"{"archive_health_threshold":0.2,"auto_disable_negative":false,"global_review_every_trades":3}"#],
        )
        .unwrap();
        let cfg = evolution_cfg(&conn);
        assert_eq!(cfg.archive_health_threshold, 0.2);
        assert!(!cfg.auto_disable_negative);
        assert_eq!(cfg.global_review_every_trades, 3);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn refresh_health_uses_configured_threshold() {
        let path = std::env::temp_dir().join("nq-evo-health-threshold.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
            [r#"{"min_health_sample":10,"archive_health_threshold":0.6}"#],
        )
        .unwrap();
        let cfg = evolution_cfg(&conn);
        let report = refresh_health(&conn, &cfg);
        assert_eq!(
            report["archived"], 1,
            "健康分 0.5 低于 0.6 阈值应归档: {report}"
        );
        let enabled: i64 = conn
            .query_row("SELECT enabled FROM mantras WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(enabled, 0);

        conn.execute("UPDATE mantras SET enabled = 1 WHERE id = 1", [])
            .unwrap();
        conn.execute(
            "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
            [r#"{"min_health_sample":10,"archive_health_threshold":0.4}"#],
        )
        .unwrap();
        let cfg = evolution_cfg(&conn);
        let report = refresh_health(&conn, &cfg);
        assert_eq!(report["archived"], 0, "阈值 0.4 时健康分 0.5 不归档");
        let enabled: i64 = conn
            .query_row("SELECT enabled FROM mantras WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(enabled, 1);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn auto_disable_negative_false_keeps_mantra_enabled() {
        let path = std::env::temp_dir().join("nq-evo-auto-disable-off.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
            [r#"{"min_health_sample":1,"archive_health_threshold":1.0,"auto_disable_negative":false}"#],
        )
        .unwrap();
        let cfg = evolution_cfg(&conn);
        let report = refresh_health(&conn, &cfg);
        assert_eq!(report["archived"], 0, "关闭自动禁用时只更新健康分");
        let enabled: i64 = conn
            .query_row("SELECT enabled FROM mantras WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(enabled, 1);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn should_run_global_review_respects_interval_and_zero() {
        assert!(!should_run_global_review(100, 0, 0), "间隔 0 等于关闭");
        assert!(!should_run_global_review(100, 0, -5), "负间隔等于关闭");
        assert!(!should_run_global_review(100, 95, 10), "不足间隔不触发");
        assert!(should_run_global_review(100, 90, 10), "恰好达到间隔触发");
        assert!(should_run_global_review(100, 0, 10), "首次累计达到间隔触发");
    }

    #[test]
    fn scheduler_due_respects_interval_and_zero() {
        assert!(!scheduler_due(1000, 5000, 0), "间隔 0 等于关闭");
        assert!(!scheduler_due(1000, 5000, -5), "负间隔等于关闭");
        assert!(scheduler_due(0, 5000, 60), "从未跑过视为到期");
        assert!(scheduler_due(-1, 5000, 60), "非法时间戳视为到期");
        assert!(!scheduler_due(5000, 5000 + 59 * 60, 60), "不足间隔不触发");
        assert!(scheduler_due(5000, 5000 + 60 * 60, 60), "恰好达到间隔触发");
        assert!(scheduler_due(5000, 5000 + 61 * 60, 60), "超过间隔触发");
    }

    #[test]
    fn scheduler_cfg_reads_enabled_and_interval() {
        let path = std::env::temp_dir().join("nq-evo-scheduler-cfg.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        let defaults = evolution_cfg(&conn);
        assert!(!defaults.scheduler_enabled, "定时复盘默认关闭");
        assert_eq!(defaults.scheduler_interval_min, 60, "默认间隔 60 分钟");
        conn.execute(
            "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
            [r#"{"enabled":true,"scheduler_enabled":true,"scheduler_interval_min":15}"#],
        )
        .unwrap();
        let cfg = evolution_cfg(&conn);
        assert!(cfg.scheduler_enabled);
        assert_eq!(cfg.scheduler_interval_min, 15);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn global_review_inner_rejects_insufficient_samples() {
        let path = std::env::temp_dir().join("nq-evo-global-inner-empty.db");
        let db = fixture(&path, false);
        db.lock().execute("DELETE FROM trades", []).unwrap();
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let cfg = {
            let conn = db.lock();
            evolution_cfg(&conn)
        };
        let error = global_review_inner(&state, &cfg).await.unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(error.1["detail"].as_str().unwrap().contains("样本不足"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn auto_review_waits_for_the_structural_sample() {
        let path = std::env::temp_dir().join("nq-evo-auto-wait.db");
        let db = fixture(&path, false);
        seed_pending_trades(&db, 4);
        db.lock()
            .execute(
                "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
                [r#"{"enabled":true,"start_time":"","min_lesson_sample":2,"min_health_sample":10,"min_confidence":0.5}"#],
            )
            .unwrap();
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let body = review_trade_inner(&state, 1, false).await.unwrap();
        assert_eq!(body["skipped"], true, "{body}");
        assert!(
            body["reason"].as_str().unwrap().contains("10"),
            "自动复盘必须等到结构门槛 10 笔: {body}"
        );
        let conn = db.lock();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE reviewed = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 7, "不足 10 笔时不能提前消费样本");
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM evolution_runs WHERE kind = 'batch_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn auto_global_review_runs_after_batch_review_at_interval() {
        let path = std::env::temp_dir().join("nq-evo-global-auto.db");
        let db = fixture(&path, false);
        seed_pending_trades(&db, 7);
        db.lock()
            .execute(
                "UPDATE app_settings SET value = ?1 WHERE key = 'evolution'",
                [r#"{"enabled":true,"start_time":"","min_lesson_sample":2,"min_health_sample":10,"min_confidence":0.5,"global_review_every_trades":5}"#],
            )
            .unwrap();
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            Arc::new(FakeTransport {
                replies: Mutex::new(Vec::new()),
            }),
        );
        let reviewing = Arc::new(Mutex::new(std::collections::HashSet::new()));
        review_trade_and_record(state, reviewing, 1).await;
        let conn = db.lock();
        let last: i64 = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key = 'evolution.global_review_last'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(last, 10, "自动触发后记录已复盘的交易总数");
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM evolution_runs WHERE kind = 'global_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 1, "达到间隔应自动全局复盘");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn purge_is_idempotent_and_keeps_manually_disabled_rows() {
        let path = std::env::temp_dir().join("nq-evo-purge.db");
        let db = fixture(&path, false);
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO mantras VALUES(2,'新规则','当回踩时开多','[]','entry','manual',0.7,0.6,0,0,0,1,1,1,0,'{}',200,200,0); \
             UPDATE mantras SET superseded_by=2 WHERE id=1; \
             INSERT INTO mantras VALUES(3,'手动停用','当趋势反转时离场','[]','exit','manual',0.7,0.4,0,0,0,0,1,1,9,'{}',100,100,0);",
        )
        .unwrap();
        let first = purge_superseded(&conn);
        assert_eq!(
            first,
            vec!["追高".to_string()],
            "只清理被替代且仍启用的条目"
        );
        let second = purge_superseded(&conn);
        assert!(second.is_empty(), "连续两次清理结果一致");
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM mantras WHERE id=3", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1, "手动停用的条目不参与物理删除");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn evolution_available_models_lists_all_added_models() {
        let path = std::env::temp_dir().join("nq-evo-models.db");
        let db = crate::test_support::temp_db(&path, crate::test_support::AI_SCHEMA);
        let conn = db.lock();
        conn.execute(
            "INSERT INTO ai_providers(id, name, protocol, base_url, api_key_enc, model, \
             temperature, max_tokens, reasoning_effort, timeout_sec, json_mode, enabled, \
             priority, role, extra, created_at, updated_at) \
             VALUES(1, 'wb', 'openai_chat', 'https://api.example.com/v1', 'cipher', '', \
             0.2, 1024, 'auto', 5, 0, 1, 1, 'primary', '{}', 0, 0)",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO ai_models(id,provider_id,model,temperature,max_tokens,reasoning_effort,timeout_sec,created_at,updated_at) \
             VALUES(10,1,'flash',0.2,1024,'auto',5,0,0),(11,1,'pro',0.3,2048,'high',9,0,0);",
        )
        .unwrap();
        let models = available_models(&conn);
        assert_eq!(models.len(), 2, "模型接入里的所有模型都必须可选");
        assert_eq!(models[0]["id"], 10);
        assert_eq!(models[0]["provider_id"], 1);
        assert_eq!(models[0]["name"], "wb");
        assert_eq!(models[0]["model"], "flash");
        assert_eq!(models[1]["id"], 11);
        assert_eq!(models[1]["model"], "pro");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }
}
