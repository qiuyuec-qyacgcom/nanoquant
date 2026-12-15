//! P4 影子回测：用本地缓存的 15m K 线重演当日全部候选（含被门禁/AI 拒绝的），
//! 回答「若放行会怎样」。只读、只报告，绝不写回参数。

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;

const HORIZON_HOURS: i64 = 24;
const LEVERAGES: [f64; 5] = [5.0, 8.0, 10.0, 12.0, 16.0];
/// §12.5 标定档位：一次回放同时产出三档 SL，分别落库，避免重复拉 K 线。
const STOP_TIERS: [f64; 3] = [1.6, 1.8, 2.0];

/// 汇总统一口径：只取 sl2.00 止损档 + 8x 杠杆，并按信号去重，
/// 避免把同一信号在 3 档止损 × 5 档杠杆下的 15 条记录当成 15 笔独立交易。
const CANONICAL_LEVERAGE: f64 = 8.0;
const CANONICAL_PARAMS_LIKE: &str = "%\\_sl2.00";

/// 影子回测方法版本。窗口对齐与秒/毫秒单位修复后从 2 开始；
/// 证据统计只使用当前版本，避免旧错误记录继续污染 lift。
pub(crate) const SHADOW_METHOD_VERSION: i64 = 2;

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/shadow/summary", get(summary))
        .route("/shadow/records", get(records))
}

pub(crate) fn ensure_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS shadow_records(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_date TEXT NOT NULL, \
         symbol TEXT NOT NULL, direction TEXT NOT NULL, source TEXT NOT NULL, \
         gate_hits TEXT NOT NULL DEFAULT '[]', leverage REAL NOT NULL, \
         horizon_bars INTEGER NOT NULL, outcome TEXT NOT NULL, roi REAL NOT NULL, \
         atr_pct REAL NOT NULL, tp_pct REAL NOT NULL, sl_pct REAL NOT NULL, \
         params_hash TEXT NOT NULL DEFAULT '', method_version INTEGER NOT NULL DEFAULT 2); \
         CREATE INDEX IF NOT EXISTS ix_shadow_records_date ON shadow_records(trade_date); \
         CREATE INDEX IF NOT EXISTS ix_shadow_records_ts ON shadow_records(ts);",
    )
    .map_err(|error| format!("建表 shadow_records 失败: {error}"))?;
    let has_version = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(shadow_records)")
            .map_err(|error| error.to_string())?;
        let found = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .any(|name| name == "method_version");
        found
    };
    if !has_version {
        // 旧库历史记录统一标记为 1，新写入记录使用 2；证据统计会过滤掉 1。
        conn.execute(
            "ALTER TABLE shadow_records ADD COLUMN method_version INTEGER NOT NULL DEFAULT 1",
            [],
        )
        .map_err(|error| format!("给 shadow_records 补 method_version 失败: {error}"))?;
    }
    // 早期部署可能把列加成可空列；NULL 视为旧方法记录，避免读取时类型错误。
    conn.execute(
        "UPDATE shadow_records SET method_version=1 WHERE method_version IS NULL",
        [],
    )
    .map_err(|error| format!("回填 shadow_records.method_version 失败: {error}"))?;
    Ok(())
}

/// 本地日界（秒）。偏移来自 `engine.timezone_offset`，与引擎交易时段、日亏锚点同口径。
fn day_start(now: i64, offset_sec: i64) -> i64 {
    let local = now + offset_sec;
    (local / 86_400) * 86_400 - offset_sec
}

/// `engine.timezone_offset`（小时）→ 秒；缺失时按项目默认 +8。
///
/// 必须在取主连接锁之前调用：`db.setting()` 自己会加锁，持锁时调用会死锁。
fn timezone_offset_seconds(db: &Db) -> i64 {
    db.setting("engine")
        .ok()
        .flatten()
        .and_then(|value| value["timezone_offset"].as_i64())
        .unwrap_or(8)
        .clamp(-12, 14)
        * 3_600
}

struct Candidate {
    symbol: String,
    direction: String,
    source: String,
    gate_hits: String,
    entry: f64,
    atr_pct: f64,

    ts: i64,
}

fn load_candidates(conn: &Connection, start: i64, end: i64) -> Result<Vec<Candidate>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT symbol, direction, decision, reject_reason, features, ts FROM signals \
             WHERE ts>=?1 AND ts<?2 AND direction IN ('long','short') ORDER BY ts ASC",
        )
        .map_err(|error| format!("读取候选失败: {error}"))?;
    let rows = stmt
        .query_map(params![start, end], |row| {
            let symbol: String = row.get(0)?;
            let direction: String = row.get(1)?;
            let decision: String = row.get(2)?;
            let reject_reason: String = row.get(3)?;
            let features: Option<String> = row.get(4)?;
            let ts: i64 = row.get(5)?;
            Ok((symbol, direction, decision, reject_reason, features, ts))
        })
        .map_err(|error| format!("读取候选失败: {error}"))?;
    let mut out = Vec::new();
    for row in rows {
        let (symbol, direction, decision, reject_reason, features, ts) =
            row.map_err(|error| error.to_string())?;
        let features: Value = features
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        let Some(entry) = features.get("mark_price").and_then(Value::as_f64) else {
            continue;
        };
        let atr_pct = features
            .get("atr_pct")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if !entry.is_finite() || entry <= 0.0 || atr_pct <= 0.0 {
            continue;
        }

        let source = if decision == "opened" {
            "candidate"
        } else if reject_reason.starts_with("败率特征门禁拒") {
            "gate_rejected"
        } else if reject_reason.starts_with("空单逆势")
            || reject_reason.starts_with("RiskOn 强趋势")
            || reject_reason.starts_with("RiskOff 强趋势")
        {
            "trend_veto"
        } else {
            "ai_rejected"
        };
        let gate_hits = features
            .get("gate_hits")
            .cloned()
            .map(|value| value.to_string())
            .unwrap_or_else(|| "[]".to_string());
        out.push(Candidate {
            symbol,
            direction,
            source: source.to_string(),
            gate_hits,
            entry,
            atr_pct,

            ts,
        });
    }
    Ok(out)
}

fn replay(
    candidate: &Candidate,
    candles: &[crate::providers::CandleSnapshot],
    leverage: f64,
    take_profit_mult: f64,
    stop_pct: f64,
    entry_price: f64,
    horizon_bars: usize,
) -> Option<(String, f64, f64, f64)> {
    let dir = if candidate.direction == "long" {
        1.0
    } else {
        -1.0
    };
    let tp_pct = (take_profit_mult.max(0.1) * candidate.atr_pct).clamp(0.1, 50.0);
    let tp = entry_price * (1.0 + dir * tp_pct / 100.0);
    let sl = entry_price * (1.0 - dir * stop_pct / 100.0);
    // signals.ts 是秒，market_candles.close_time 是毫秒，必须先统一单位。
    let signal_ms = candidate.ts.saturating_mul(1000);
    let window: Vec<_> = candles
        .iter()
        .filter(|bar| bar.close_time > signal_ms)
        .take(horizon_bars)
        .collect();
    if window.is_empty() {
        return None;
    }
    let mut mae = 0.0_f64;
    let mut mfe = 0.0_f64;
    for bar in &window {
        let favorable = if dir > 0.0 {
            (bar.high - entry_price) / entry_price * 100.0
        } else {
            (entry_price - bar.low) / entry_price * 100.0
        };
        let adverse = if dir > 0.0 {
            (entry_price - bar.low) / entry_price * 100.0
        } else {
            (bar.high - entry_price) / entry_price * 100.0
        };
        mfe = mfe.max(favorable);
        mae = mae.max(adverse);
        let hit_sl = if dir > 0.0 {
            bar.low <= sl
        } else {
            bar.high >= sl
        };
        let hit_tp = if dir > 0.0 {
            bar.high >= tp
        } else {
            bar.low <= tp
        };
        // 同一根 bar 同时触及 TP/SL 时无法从 OHLC 判断先后；记为 ambiguous，
        // 不参与胜率/败率统计，避免旧的“一律按止损”造成系统性高估亏损。
        if hit_sl && hit_tp {
            return Some(("ambiguous".to_string(), 0.0, mae, mfe));
        }
        if hit_sl {
            return Some(("loss".to_string(), -stop_pct * leverage, mae, mfe));
        }
        if hit_tp {
            return Some(("win".to_string(), tp_pct * leverage, mae, mfe));
        }
    }
    let last = window.last()?;
    let price_pct = (last.close - entry_price) / entry_price * 100.0 * dir;
    Some(("timeout".to_string(), price_pct * leverage, mae, mfe))
}

/// 锁内阶段：只读取候选与所需 K 线，不在持锁期间做回放计算。
struct PreparedCandidate {
    candidate: Candidate,
    candles: Vec<crate::providers::CandleSnapshot>,
    timeframe: String,
    take_profit_mult: f64,
    horizon_bars: usize,
}

/// 锁外阶段产出的待写入记录。
struct ShadowRow {
    ts: i64,
    symbol: String,
    direction: String,
    source: String,
    gate_hits: String,
    leverage: f64,
    horizon_bars: i64,
    outcome: String,
    roi: f64,
    atr_pct: f64,
    tp_pct: f64,
    sl_pct: f64,
    params_hash: String,
}

fn prepare_for_date(
    conn: &Connection,
    start: i64,
    end: i64,
) -> Result<Vec<PreparedCandidate>, String> {
    let strategy: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='strategy'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let take_profit_mult = strategy
        .get("take_profit_atr_mult")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.0);
    // 回放路径必须与 ATR 的 K 线周期一致：1h ATR 不能套 15m 路径。
    let timeframe = strategy
        .get("timeframe")
        .and_then(Value::as_str)
        .unwrap_or("15m")
        .to_string();
    let interval_ms = crate::history::interval_ms(&timeframe).unwrap_or(900_000);
    let horizon_bars = ((HORIZON_HOURS * 3600 * 1000) / interval_ms).clamp(1, 288) as usize;

    let candidates = load_candidates(conn, start, end)?;
    let mut prepared = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let signal_ms = candidate.ts.saturating_mul(1000);
        let candles = match crate::market_store::load_candles_after(
            conn,
            &candidate.symbol,
            &timeframe,
            signal_ms,
            horizon_bars,
        ) {
            Ok(candles) => candles,
            Err(_) => continue,
        };
        prepared.push(PreparedCandidate {
            candidate,
            candles,
            timeframe: timeframe.clone(),
            take_profit_mult,
            horizon_bars,
        });
    }
    Ok(prepared)
}

fn compute_rows(prepared: &[PreparedCandidate]) -> Vec<ShadowRow> {
    let mut rows = Vec::new();
    for item in prepared {
        let candidate = &item.candidate;
        for stop_mult in STOP_TIERS {
            let stop_pct = (stop_mult * candidate.atr_pct).clamp(0.5, 8.0);
            for leverage in LEVERAGES {
                let Some((outcome, roi, _mae, _mfe)) = replay(
                    candidate,
                    &item.candles,
                    leverage,
                    item.take_profit_mult,
                    stop_pct,
                    candidate.entry,
                    item.horizon_bars,
                ) else {
                    continue;
                };
                let tp_pct = (item.take_profit_mult * candidate.atr_pct).clamp(0.1, 50.0);
                rows.push(ShadowRow {
                    ts: candidate.ts,
                    symbol: candidate.symbol.clone(),
                    direction: candidate.direction.clone(),
                    source: candidate.source.clone(),
                    gate_hits: candidate.gate_hits.clone(),
                    leverage,
                    horizon_bars: item.horizon_bars as i64,
                    outcome,
                    roi,
                    atr_pct: candidate.atr_pct,
                    tp_pct,
                    sl_pct: stop_pct,
                    params_hash: format!(
                        "{}_tp{:.2}_sl{:.2}",
                        item.timeframe, item.take_profit_mult, stop_mult
                    ),
                });
            }
        }
    }
    rows
}

fn persist_rows(conn: &Connection, rows: &[ShadowRow], trade_date: &str) -> Result<usize, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    for row in rows {
        tx.execute(
            "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,leverage,\
             horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                row.ts,
                trade_date,
                row.symbol,
                row.direction,
                row.source,
                row.gate_hits,
                row.leverage,
                row.horizon_bars,
                row.outcome,
                row.roi,
                row.atr_pct,
                row.tp_pct,
                row.sl_pct,
                row.params_hash,
                SHADOW_METHOD_VERSION,
            ],
        )
        .map_err(|error| format!("写入影子回测失败: {error}"))?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(rows.len())
}

/// 每日一次：重演昨日全部候选。失败只返回错误，不影响交易。
/// K 线读取在锁内完成；回放计算移到锁外，避免长时间占用全局数据库锁。
pub fn maybe_run_daily(db: &Db) -> Result<usize, String> {
    let offset_sec = timezone_offset_seconds(db);
    let (prepared, trade_date) = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        ensure_table(&conn)?;
        let now = crate::now();
        let today = day_start(now, offset_sec);
        let trade_date = format!("{}", today);
        let last: Option<String> = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='shadow.last_date'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if last.as_deref() == Some(trade_date.as_str()) {
            return Ok(0);
        }
        (prepare_for_date(&conn, today - 86_400, today)?, trade_date)
    };
    let rows = compute_rows(&prepared);
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    // 计算期间可能已有另一轮完成，二次检查避免同一天重复写入。
    let last: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='shadow.last_date'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if last.as_deref() == Some(trade_date.as_str()) {
        return Ok(0);
    }
    let written = persist_rows(&conn, &rows, &trade_date)?;
    let _ = crate::loss_signature::refresh_evidence_from_shadow(&conn);
    let _ = conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES('shadow.last_date',?1,?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        params![trade_date, crate::now()],
    );
    Ok(written)
}

#[derive(Deserialize)]
struct SummaryQuery {
    #[serde(default)]
    days: Option<i64>,
}

/// 影子回测汇总：canonical 口径（sl2.00 + 8x），同一信号只保留一条，
/// 输出 TP/超时/止损三率；ambiguous 从比率分母剔除，但保留条数供审计。
fn summary_items(conn: &Connection, cutoff: i64, offset_sec: i64) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            "WITH canonical AS ( \
                 SELECT sr.params_hash, sr.source, sr.ts, sr.outcome, sr.roi \
                 FROM shadow_records sr \
                 JOIN ( \
                     SELECT MIN(id) AS id FROM shadow_records \
                     WHERE ts>=?1 AND method_version>=?2 AND leverage=?3 \
                       AND params_hash LIKE ?4 ESCAPE '\\' \
                     GROUP BY symbol, direction, ts \
                 ) picked ON picked.id = sr.id \
             ) \
             SELECT params_hash, ?3 AS leverage, source, \
                 CASE WHEN ((ts + ?5) % 86400) / 3600 >= 12 \
                       AND ((ts + ?5) % 86400) / 3600 < 18 \
                      THEN '12-18' ELSE 'other' END AS session, \
                 COUNT(*) AS samples, \
                 COALESCE(SUM(outcome='win'), 0) AS wins, \
                 COALESCE(SUM(outcome='timeout'), 0) AS timeouts, \
                 COALESCE(SUM(outcome='loss'), 0) AS losses, \
                 COALESCE(SUM(outcome='ambiguous'), 0) AS ambiguous, \
                 COALESCE(AVG(CASE WHEN outcome <> 'ambiguous' THEN roi END), 0.0) AS avg_roi \
             FROM canonical \
             GROUP BY params_hash, source, session \
             ORDER BY params_hash, source, session",
        )
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                cutoff,
                SHADOW_METHOD_VERSION,
                CANONICAL_LEVERAGE,
                CANONICAL_PARAMS_LIKE,
                offset_sec
            ],
            |row| {
                let samples: i64 = row.get(4)?;
                let wins: i64 = row.get(5)?;
                let timeouts: i64 = row.get(6)?;
                let losses: i64 = row.get(7)?;
                let ambiguous: i64 = row.get(8)?;
                let resolved = (samples - ambiguous).max(0);
                let rate = |count: i64| {
                    if resolved > 0 {
                        count as f64 / resolved as f64 * 100.0
                    } else {
                        0.0
                    }
                };
                Ok(json!({
                    "params": row.get::<_, String>(0)?,
                    "leverage": row.get::<_, f64>(1)?,
                    "source": row.get::<_, String>(2)?,
                    "session": row.get::<_, String>(3)?,
                    "samples": samples,
                    "resolved": resolved,
                    "wins": wins,
                    "timeouts": timeouts,
                    "losses": losses,
                    "ambiguous": ambiguous,
                    "win_rate_pct": rate(wins),
                    "timeout_pct": rate(timeouts),
                    "loss_pct": rate(losses),
                    "ambiguous_pct": if samples > 0 {
                        ambiguous as f64 / samples as f64 * 100.0
                    } else {
                        0.0
                    },
                    "avg_roi": row.get::<_, f64>(9)?,
                }))
            },
        )
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// canonical 口径全部记录数、最早与最新信号时间；用于页面标出数据实际覆盖范围。
fn freshness_stats(conn: &Connection) -> Result<(i64, i64, i64), String> {
    conn.query_row(
        "WITH canonical AS ( \
             SELECT sr.ts FROM shadow_records sr \
             JOIN ( \
                 SELECT MIN(id) AS id FROM shadow_records \
                 WHERE method_version>=?1 AND leverage=?2 \
                   AND params_hash LIKE ?3 ESCAPE '\\' \
                 GROUP BY symbol, direction, ts \
             ) picked ON picked.id = sr.id \
         ) \
         SELECT COUNT(*), COALESCE(MIN(ts),0), COALESCE(MAX(ts),0) FROM canonical",
        rusqlite::params![
            SHADOW_METHOD_VERSION,
            CANONICAL_LEVERAGE,
            CANONICAL_PARAMS_LIKE
        ],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .map_err(|error| error.to_string())
}

async fn summary(State(db): State<Db>, Query(query): Query<SummaryQuery>) -> Json<Value> {
    let days = query.days.unwrap_or(7).clamp(1, 90);
    let offset_sec = timezone_offset_seconds(&db);
    let cutoff = day_start(crate::now(), offset_sec) - days * 86_400;
    let conn = db.lock();
    let items = match summary_items(&conn, cutoff, offset_sec) {
        Ok(items) => items,
        Err(_) => return Json(json!({"error": "影子回测汇总查询失败"})),
    };
    let candidate_symbols: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT symbol) FROM signals WHERE ts>=?1 AND direction IN ('long','short')",
            [cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let covered_symbols: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT symbol) FROM shadow_records \
             WHERE ts>=?1 AND method_version>=?2 AND leverage=?3 \
               AND params_hash LIKE ?4 ESCAPE '\\'",
            rusqlite::params![
                cutoff,
                SHADOW_METHOD_VERSION,
                CANONICAL_LEVERAGE,
                CANONICAL_PARAMS_LIKE
            ],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let (records, earliest_ts, latest_ts) = freshness_stats(&conn).unwrap_or((0, 0, 0));
    Json(json!({
        "days": days,
        "coverage": {
            "candidate_symbols": candidate_symbols,
            "covered_symbols": covered_symbols,
            "note": "canonical：sl2.00 + 8x（固定标定口径，与实盘当前参数不同），按 symbol+direction+ts 去重；仅本地策略周期缓存覆盖的标的参与重演，缺失缓存的标的自动跳过",
        },
        "freshness": {
            "records": records,
            "earliest_ts": earliest_ts,
            "latest_ts": latest_ts,
        },
        "items": items,
    }))
}

#[derive(Deserialize)]
struct RecordsQuery {
    #[serde(default)]
    limit: Option<i64>,
}

async fn records(State(db): State<Db>, Query(query): Query<RecordsQuery>) -> Json<Value> {
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let conn = db.lock();
    let mut stmt = match conn.prepare(
        "WITH canonical AS ( \
             SELECT sr.* FROM shadow_records sr \
             JOIN ( \
                 SELECT MIN(id) AS id FROM shadow_records \
                 WHERE method_version>=?2 AND leverage=?3 \
                   AND params_hash LIKE ?4 ESCAPE '\\' \
                 GROUP BY symbol, direction, ts \
             ) picked ON picked.id = sr.id \
         ) \
         SELECT ts,trade_date,symbol,direction,source,gate_hits,leverage,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version \
         FROM canonical ORDER BY ts DESC, id DESC LIMIT ?1",
    ) {
        Ok(stmt) => stmt,
        Err(error) => return Json(json!({"error": error.to_string()})),
    };
    let rows = stmt
        .query_map(
            rusqlite::params![
                limit,
                SHADOW_METHOD_VERSION,
                CANONICAL_LEVERAGE,
                CANONICAL_PARAMS_LIKE
            ],
            |row| {
            Ok(json!({
                "ts": row.get::<_, i64>(0)?,
                "trade_date": row.get::<_, String>(1)?,
                "symbol": row.get::<_, String>(2)?,
                "direction": row.get::<_, String>(3)?,
                "source": row.get::<_, String>(4)?,
                "gate_hits": serde_json::from_str::<Value>(&row.get::<_, String>(5)?).unwrap_or(Value::Null),
                "leverage": row.get::<_, f64>(6)?,
                "outcome": row.get::<_, String>(7)?,
                "roi": row.get::<_, f64>(8)?,
                "atr_pct": row.get::<_, f64>(9)?,
                "tp_pct": row.get::<_, f64>(10)?,
                "sl_pct": row.get::<_, f64>(11)?,
                "params": row.get::<_, String>(12)?,
                "method_version": row.get::<_, i64>(13)?,
            }))
        })
        .ok();
    let items: Vec<Value> = rows
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    Json(json!({"items": items}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::CandleSnapshot;

    fn candidate(direction: &str) -> Candidate {
        Candidate {
            symbol: "BTCUSDT".into(),
            direction: direction.into(),
            source: "candidate".into(),
            gate_hits: "[]".into(),
            entry: 100.0,
            atr_pct: 1.0,
            ts: 1,
        }
    }

    fn bar(high: f64, low: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time: 2_000,
            open: 100.0,
            high,
            low,
            close: 100.0,
            volume: 1.0,
        }
    }

    #[test]
    fn same_bar_tp_and_sl_is_ambiguous_for_long() {
        let candles = vec![bar(103.0, 97.0)];
        let (outcome, roi, _, _) =
            replay(&candidate("long"), &candles, 8.0, 2.0, 1.0, 100.0, 8).unwrap();
        assert_eq!(outcome, "ambiguous");
        assert_eq!(roi, 0.0);
    }

    #[test]
    fn same_bar_tp_and_sl_is_ambiguous_for_short() {
        let candles = vec![bar(103.0, 97.0)];
        let (outcome, _, _, _) =
            replay(&candidate("short"), &candles, 8.0, 2.0, 1.0, 100.0, 8).unwrap();
        assert_eq!(outcome, "ambiguous");
    }

    #[test]
    fn only_tp_in_bar_is_win() {
        let candles = vec![bar(103.0, 99.5)];
        let (outcome, _, _, _) =
            replay(&candidate("long"), &candles, 8.0, 2.0, 1.0, 100.0, 8).unwrap();
        assert_eq!(outcome, "win");
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_record(
        conn: &Connection,
        id: i64,
        symbol: &str,
        direction: &str,
        ts: i64,
        leverage: f64,
        params_hash: &str,
        outcome: &str,
        roi: f64,
    ) {
        conn.execute(
            "INSERT INTO shadow_records(id,ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
             VALUES(?1,?2,'2026-12-05',?3,?4,'candidate','[]',?5,24,?6,?7,1.0,2.5,2.0,?8,2)",
            params![
                id,
                ts,
                symbol,
                direction,
                leverage,
                outcome,
                roi,
                params_hash
            ],
        )
        .unwrap();
    }

    #[test]
    fn summary_uses_canonical_dedup_and_three_rates() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_table(&conn).unwrap();
        // 同一信号：重复写入只保留 MIN(id)，非 canonical 止损/杠杆不参与汇总。
        insert_record(
            &conn,
            1,
            "AAAUSDT",
            "long",
            0,
            8.0,
            "1h_tp2.50_sl2.00",
            "win",
            10.0,
        );
        insert_record(
            &conn,
            2,
            "AAAUSDT",
            "long",
            0,
            8.0,
            "1h_tp2.50_sl2.00",
            "win",
            99.0,
        );
        insert_record(
            &conn,
            3,
            "AAAUSDT",
            "long",
            0,
            16.0,
            "1h_tp2.50_sl2.00",
            "loss",
            -99.0,
        );
        insert_record(
            &conn,
            4,
            "AAAUSDT",
            "long",
            0,
            8.0,
            "1h_tp2.50_sl1.60",
            "loss",
            -99.0,
        );
        insert_record(
            &conn,
            5,
            "BBBUSDT",
            "short",
            1,
            8.0,
            "1h_tp2.50_sl2.00",
            "timeout",
            2.0,
        );
        insert_record(
            &conn,
            6,
            "CCCUSDT",
            "short",
            2,
            8.0,
            "1h_tp2.50_sl2.00",
            "loss",
            -5.0,
        );
        insert_record(
            &conn,
            7,
            "DDDUSDT",
            "long",
            3,
            8.0,
            "1h_tp2.50_sl2.00",
            "ambiguous",
            0.0,
        );

        let items = summary_items(&conn, 0, 8 * 3_600).unwrap();
        assert_eq!(items.len(), 1, "同一 source/session 应聚合成一行");
        let row = &items[0];
        assert_eq!(row["samples"], 4);
        assert_eq!(row["resolved"], 3, "ambiguous 必须从比率分母剔除");
        assert_eq!(row["wins"], 1);
        assert_eq!(row["timeouts"], 1);
        assert_eq!(row["losses"], 1);
        assert_eq!(row["ambiguous"], 1);
        assert!((row["win_rate_pct"].as_f64().unwrap() - 33.333).abs() < 0.01);
        assert!((row["timeout_pct"].as_f64().unwrap() - 33.333).abs() < 0.01);
        assert!((row["loss_pct"].as_f64().unwrap() - 33.333).abs() < 0.01);
        assert!((row["ambiguous_pct"].as_f64().unwrap() - 25.0).abs() < 0.01);
        assert!((row["avg_roi"].as_f64().unwrap() - 2.333).abs() < 0.01);
    }

    #[test]
    fn freshness_stats_reports_canonical_span() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_table(&conn).unwrap();
        insert_record(&conn, 1, "AAAUSDT", "long", 100, 8.0, "1h_tp2.50_sl2.00", "win", 10.0);
        insert_record(&conn, 2, "AAAUSDT", "long", 100, 8.0, "1h_tp2.50_sl2.00", "win", 10.0);
        insert_record(&conn, 3, "BBBUSDT", "short", 200, 8.0, "1h_tp2.50_sl2.00", "loss", -5.0);
        insert_record(&conn, 4, "CCCUSDT", "short", 300, 16.0, "1h_tp2.50_sl2.00", "loss", -5.0);
        insert_record(&conn, 5, "DDDUSDT", "long", 400, 8.0, "1h_tp2.50_sl1.60", "loss", -5.0);
        assert_eq!(freshness_stats(&conn).unwrap(), (2, 100, 200));
    }
}
