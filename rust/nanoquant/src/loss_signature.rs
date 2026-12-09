//! 败率特征库：结构化判据、硬门禁执行、平仓后归因观察与候选队列。
//!
//! 特征条目全部存库，新增/删除/停用由人工操作；开仓前引擎只执行
//! `status=active AND enabled=1` 的条目，命中即拒绝且不调用 AI。

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::{provider_chain_for_model, AiState};

pub(crate) const SEED_SOURCE: &str = "docs/REJECTED_LOSS_FORENSICS.md";

/// 判据只有两种比较方向；具体特征键、阈值完全由库数据决定。
pub(crate) const OPERATOR_GT: &str = "gt";
pub(crate) const OPERATOR_LT: &str = "lt";

pub(crate) fn operator_op(operator: &str) -> &'static str {
    if operator == OPERATOR_LT {
        "<"
    } else {
        ">"
    }
}

pub(crate) fn operator_hits(operator: &str, value: f64, threshold: f64) -> bool {
    if !value.is_finite() || !threshold.is_finite() {
        return false;
    }
    if operator == OPERATOR_LT {
        value < threshold
    } else {
        value > threshold
    }
}

pub(crate) fn normalize_operator(text: &str) -> Option<&'static str> {
    match text.trim().to_ascii_lowercase().as_str() {
        "gt" | ">" | "above" | "min" | "gte" => Some(OPERATOR_GT),
        "lt" | "<" | "below" | "max" | "lte" => Some(OPERATOR_LT),
        _ => None,
    }
}

/// 候选晋升为 pending 前的最小独立观测数。
/// 3 条样本不足以支撑一个会硬拒单的规则；即使配置写得更低，也按此下限执行。
pub(crate) const MIN_CANDIDATE_SAMPLES: i64 = 10;

/// 不适合作为入场判据的字段：结果泄漏、出场信息、未归一化的价格/数量。
const ENTRY_FEATURE_BLACKLIST: &[&str] = &[
    "qty",
    "entry_price",
    "mark_price",
    "notional",
    "notional_usdt",
    "leverage",
    "margin",
    "fees",
    "fee",
    "slippage_bps",
    "adverse_slippage_bps",
    "entry_mark_deviation_bps",
    "mark_entry_deviation_bps",
    "unrealized",
    "venue_unrealized",
    "exit_reason",
    "exit_entry_price_gap_usdt",
    "hold_seconds",
    "closed_at",
    "roi_pct",
    "pnl",
    "pnl_pct",
    "direction_short",
    "direction_long",
    "mae_pct",
    "mfe_pct",
];

/// 只允许入场时可得、且不直接暴露结果的字段进入候选/门禁。
pub(crate) fn entry_feature_allowed(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    if ENTRY_FEATURE_BLACKLIST.contains(&key.as_str()) {
        return false;
    }
    if key.starts_with("exit_")
        || key.starts_with("direction_")
        || key.starts_with("roi")
        || key.starts_with("pnl")
        || key.starts_with("closed")
        || key.starts_with("hold_")
        || key.starts_with("notional")
        || key.starts_with("mae_")
        || key.starts_with("mfe_")
    {
        return false;
    }
    if key.ends_with("_price") || key.ends_with("_qty") {
        return false;
    }
    true
}

/// 已知特征的亏损方向。AI 偶尔把 `chase_distance_pct` 的语义理解反：
/// 该值越大表示离 24h 不利端越远（入场位置越好），亏损侧必须用 `<`。
fn loss_operator_for(feature_key: &str, proposed: &str) -> String {
    match feature_key.trim().to_ascii_lowercase().as_str() {
        "chase_distance_pct" | "trend_consistency" | "expected_edge_bps" | "volume_impact" => {
            OPERATOR_LT.to_string()
        }
        "spread_bps" => OPERATOR_GT.to_string(),
        _ => proposed.to_string(),
    }
}

/// 候选方向是否与已知特征的亏损语义一致；未知特征不限制。
fn loss_direction_is_valid(feature_key: &str, operator: &str) -> bool {
    match feature_key.trim().to_ascii_lowercase().as_str() {
        "chase_distance_pct" | "trend_consistency" | "expected_edge_bps" | "volume_impact" => {
            operator == OPERATOR_LT
        }
        "spread_bps" => operator == OPERATOR_GT,
        _ => true,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LossSignature {
    pub id: i64,
    pub code: String,
    pub name: String,
    pub category: String,
    /// 任意特征键；执行时从候选 features 中按该键取值。
    pub feature_key: String,
    /// `gt`：实际值 > 阈值命中；`lt`：实际值 < 阈值命中。
    pub operator: String,
    pub threshold: f64,
    pub unit: String,
    pub description: String,
    pub evidence: Value,
    pub status: String,
    pub enabled: bool,
    pub version: i64,
    pub source: String,
    /// 空 = 多空都适用；`long`/`short` = 仅该方向。
    pub scope_side: String,
    /// 空 = 所有 regime 都适用；否则只在匹配的 regime 生效。
    pub scope_regime: String,
    /// 空 = 所有标的都适用；否则仅匹配该 symbol。
    pub scope_symbol: String,
    /// 空 = 所有周期都适用；否则仅匹配该策略周期（1h/4h 等）。
    pub scope_timeframe: String,
}

impl LossSignature {
    pub(crate) fn applies_to(
        &self,
        side: &str,
        regime: &str,
        symbol: &str,
        timeframe: &str,
    ) -> bool {
        let side_ok =
            self.scope_side.trim().is_empty() || self.scope_side.eq_ignore_ascii_case(side.trim());
        let regime_ok = self.scope_regime.trim().is_empty()
            || self.scope_regime.eq_ignore_ascii_case(regime.trim());
        let symbol_ok = self.scope_symbol.trim().is_empty()
            || self.scope_symbol.eq_ignore_ascii_case(symbol.trim());
        let timeframe_ok = self.scope_timeframe.trim().is_empty()
            || self.scope_timeframe.eq_ignore_ascii_case(timeframe.trim());
        side_ok && regime_ok && symbol_ok && timeframe_ok
    }
}

fn row_to_signature(row: &rusqlite::Row<'_>) -> rusqlite::Result<LossSignature> {
    let evidence_raw: String = row.get(9)?;
    let operator: String = row.get(5)?;
    Ok(LossSignature {
        id: row.get(0)?,
        code: row.get(1)?,
        name: row.get(2)?,
        category: row.get(3)?,
        feature_key: row.get(4)?,
        operator: normalize_operator(&operator)
            .unwrap_or(OPERATOR_GT)
            .to_string(),
        threshold: row.get(6)?,
        unit: row.get(7)?,
        description: row.get(8)?,
        evidence: serde_json::from_str(&evidence_raw).unwrap_or(Value::Null),
        status: row.get(10)?,
        enabled: row.get::<_, i64>(11)? != 0,
        version: row.get(12)?,
        source: row.get(13)?,
        scope_side: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
        scope_regime: row.get::<_, Option<String>>(15)?.unwrap_or_default(),
        scope_symbol: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
        scope_timeframe: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
    })
}

const SIGNATURE_COLUMNS: &str = "id,code,name,category,rule_kind,operator,threshold,unit,description,\
     evidence_json,status,enabled,version,source,scope_side,scope_regime,scope_symbol,scope_timeframe";

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| format!("读取 {table} 表结构失败: {error}"))?;
    let exists = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| format!("读取 {table} 表结构失败: {error}"))?
        .filter_map(Result::ok)
        .any(|name| name == column);
    drop(stmt);
    if !exists {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition};"
        ))
        .map_err(|error| format!("给 {table} 补列 {column} 失败: {error}"))?;
    }
    Ok(())
}

/// 旧库把「特征键+方向」编码进 rule_kind（如 atr_pct_min）；升级时拆成
/// feature_key + operator。仅做一次历史数据迁移，不参与运行时判据。
fn migrate_legacy_feature_keys(conn: &Connection) -> Result<(), String> {
    for (old, feature_key, operator) in [
        ("atr_pct_min", "atr_pct", OPERATOR_LT),
        ("edge_bps_min", "expected_edge_bps", OPERATOR_GT),
        ("chase_distance_min", "chase_distance_pct", OPERATOR_GT),
        ("trend_agreement_min", "trend_consistency", OPERATOR_GT),
        ("spread_bps_max", "spread_bps", OPERATOR_LT),
        ("volume_shock_min", "volume_impact", OPERATOR_GT),
        ("vol_ratio_min", "vol_ratio", OPERATOR_GT),
    ] {
        conn.execute(
            "UPDATE loss_signatures SET rule_kind=?1, operator=?2 WHERE rule_kind=?3",
            params![feature_key, operator, old],
        )
        .map_err(|error| format!("迁移败率特征键 {old} 失败: {error}"))?;
        conn.execute(
            "UPDATE loss_signature_candidates SET rule_kind=?1, operator=?2 WHERE rule_kind=?3",
            params![feature_key, operator, old],
        )
        .map_err(|error| format!("迁移败率候选键 {old} 失败: {error}"))?;
    }
    Ok(())
}

pub(crate) fn ensure_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS loss_signatures(\
         id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, name TEXT NOT NULL, \
         category TEXT NOT NULL, rule_kind TEXT NOT NULL, operator TEXT NOT NULL DEFAULT 'gt', \
         threshold REAL NOT NULL, unit TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '', \
         evidence_json TEXT NOT NULL DEFAULT '{}', status TEXT NOT NULL DEFAULT 'active', \
         enabled INTEGER NOT NULL DEFAULT 1, version INTEGER NOT NULL DEFAULT 1, \
         source TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
         scope_side TEXT NOT NULL DEFAULT '', scope_regime TEXT NOT NULL DEFAULT '', \
         scope_symbol TEXT NOT NULL DEFAULT '', scope_timeframe TEXT NOT NULL DEFAULT ''); \
         CREATE INDEX IF NOT EXISTS ix_loss_signatures_status ON loss_signatures(status, enabled); \
         CREATE TABLE IF NOT EXISTS loss_signature_hits(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_id INTEGER, symbol TEXT NOT NULL, \
         direction TEXT NOT NULL, phase TEXT NOT NULL, code TEXT NOT NULL, \
         actual_value REAL NOT NULL, threshold REAL NOT NULL, created_at INTEGER NOT NULL, \
         decision_id TEXT NOT NULL DEFAULT ''); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_hits_ts ON loss_signature_hits(ts); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_hits_code ON loss_signature_hits(code, ts); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_hits_symbol ON loss_signature_hits(symbol, ts); \
         CREATE TABLE IF NOT EXISTS loss_signature_observations(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_id INTEGER NOT NULL, symbol TEXT NOT NULL, \
         direction TEXT NOT NULL, exit_reason TEXT NOT NULL DEFAULT '', roi_pct REAL NOT NULL DEFAULT 0, \
         features_json TEXT NOT NULL DEFAULT '[]', engine_matched TEXT NOT NULL DEFAULT '[]', \
         ai_matched TEXT NOT NULL DEFAULT '[]', verdict TEXT NOT NULL DEFAULT 'unknown', \
         ai_reason TEXT NOT NULL DEFAULT '', ai_model TEXT NOT NULL DEFAULT '', \
         ai_latency_ms INTEGER NOT NULL DEFAULT 0, ai_disagreement INTEGER NOT NULL DEFAULT 0, \
         created_at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_observations_ts ON loss_signature_observations(ts); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_observations_trade ON loss_signature_observations(trade_id); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_observations_verdict ON loss_signature_observations(verdict, ts); \
         CREATE TABLE IF NOT EXISTS loss_signature_candidates(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, code TEXT NOT NULL, name TEXT NOT NULL, \
         rule_kind TEXT NOT NULL, operator TEXT NOT NULL DEFAULT 'gt', threshold REAL NOT NULL, \
         source_observation_ids TEXT NOT NULL DEFAULT '[]', \
         sample_n INTEGER NOT NULL DEFAULT 0, loss_rate REAL NOT NULL DEFAULT 0, \
         status TEXT NOT NULL DEFAULT 'watching', reviewed_at INTEGER, reviewer TEXT NOT NULL DEFAULT '', \
         note TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_candidates_status ON loss_signature_candidates(status, ts);",
    )
    .map_err(|error| format!("建表 loss_signatures 失败: {error}"))?;
    ensure_column(
        conn,
        "loss_signatures",
        "operator",
        "TEXT NOT NULL DEFAULT 'gt'",
    )?;
    ensure_column(
        conn,
        "loss_signatures",
        "scope_side",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        conn,
        "loss_signatures",
        "scope_regime",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        conn,
        "loss_signatures",
        "scope_symbol",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        conn,
        "loss_signatures",
        "scope_timeframe",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        conn,
        "loss_signature_candidates",
        "operator",
        "TEXT NOT NULL DEFAULT 'gt'",
    )?;
    ensure_column(
        conn,
        "loss_signature_hits",
        "decision_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // 历史库里这些新列可能是可空列（早期部署或手工加列），统一回填空串，
    // 避免读取时把 NULL 当 String 触发 Invalid column type Null。
    // 注意：decision_id 不回填。旧库的去重索引可能是不带 WHERE 的唯一索引，
    // 把多行 NULL 改成空串会触发唯一约束；读取侧用 COALESCE 兼容即可。
    conn.execute_batch(
        "UPDATE loss_signatures SET scope_side='' WHERE scope_side IS NULL; \
         UPDATE loss_signatures SET scope_regime='' WHERE scope_regime IS NULL; \
         UPDATE loss_signatures SET scope_symbol='' WHERE scope_symbol IS NULL; \
         UPDATE loss_signatures SET scope_timeframe='' WHERE scope_timeframe IS NULL;",
    )
    .map_err(|error| format!("回填败率特征库空值失败: {error}"))?;
    // 同一决策/阶段/条目只记一次命中，避免同一根 K 线被多轮扫描重复计数。
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_loss_signature_hits_decision \
         ON loss_signature_hits(decision_id, code, phase) WHERE decision_id != '';",
    )
    .map_err(|error| format!("建败率命中去重索引失败: {error}"))?;
    migrate_legacy_feature_keys(conn)?;
    seed(conn)?;
    migrate_seed_rows_v2(conn)?;
    remove_seed_s7_v3(conn)?;
    cleanup_leaky_candidates_v1(conn)?;
    cleanup_invalid_candidates_v2(conn)
}

/// 种子只是初始库数据，后续新增/删除特征不需要改代码。
fn seed_rows() -> [(
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    f64,
    f64,
    f64,
    i64,
    &'static str,
); 6] {
    [
        (
            "S1",
            "入场波动不足",
            "atr_pct",
            OPERATOR_LT,
            "volatility",
            "pct",
            1.47,
            83.3,
            38.8,
            72,
            "ATR 低于 1.47% 的低波动样本历史亏损率 83.3%；阈值需按当前 ATR 周期重标",
        ),
        (
            "S2",
            "信号边际过薄",
            "expected_edge_bps",
            OPERATOR_LT,
            "edge",
            "bps",
            56.0,
            67.4,
            22.9,
            86,
            "expected_edge_bps 不高于 56 的样本亏损率 67.4%",
        ),
        (
            "S3",
            "追价（贴区间不利端）",
            "chase_distance_pct",
            OPERATOR_LT,
            "position",
            "pct",
            0.73,
            58.6,
            14.1,
            70,
            "离 24h 不利端距离不高于 0.73% 的追价样本；待生产口径重新标定",
        ),
        (
            "S4",
            "逆势进场",
            "trend_consistency",
            OPERATOR_LT,
            "trend",
            "ratio",
            0.42,
            57.8,
            13.3,
            83,
            "近 12 根 bar 同向占比不高于 0.42 的逆势样本亏损率 57.8%",
        ),
        (
            "S5",
            "流动性差",
            "spread_bps",
            OPERATOR_GT,
            "liquidity",
            "bps",
            6.36,
            52.9,
            8.3,
            70,
            "spread_bps 不低于 6.36；三种 TP/SL 结构下复算为负提升，转 active 前必须重标",
        ),
        (
            "S6",
            "缩量进场",
            "volume_impact",
            OPERATOR_LT,
            "volume",
            "ratio",
            0.72,
            51.0,
            6.5,
            104,
            "入场 bar 量能冲击不高于 0.72 的缩量样本亏损率 51.0%",
        ),
    ]
}

/// 一次性把历史种子升级到修正后的方向；升级后降级为 pending，等待影子回测标定。
/// 只处理 `source=SEED_SOURCE` 的种子行，不触碰人工新增条目。marker 保证不会覆盖后续人工激活。
fn migrate_seed_rows_v2(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
    )
    .map_err(|error| format!("准备种子迁移状态表失败: {error}"))?;
    let done = conn
        .query_row(
            "SELECT 1 FROM engine_state WHERE key='migration.loss_signature_directions_v2'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .is_some();
    if done {
        return Ok(());
    }
    let now = crate::now();
    for (
        code,
        _name,
        feature_key,
        operator,
        _category,
        _unit,
        threshold,
        _loss,
        _lift,
        _n,
        description,
    ) in seed_rows()
    {
        conn.execute(
            "UPDATE loss_signatures SET rule_kind=?1, operator=?2, threshold=?3, description=?4, \
             status='pending', enabled=0, updated_at=?5 WHERE code=?6 AND source=?7",
            params![
                feature_key,
                operator,
                threshold,
                description,
                now,
                code,
                SEED_SOURCE
            ],
        )
        .map_err(|error| format!("迁移败率种子 {code} 失败: {error}"))?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
         VALUES('migration.loss_signature_directions_v2','done',?1)",
        [now],
    )
    .map_err(|error| format!("写入败率种子迁移标记失败: {error}"))?;
    Ok(())
}

/// S7（vol_ratio）在三种 TP/SL 结构下均无有效信号，永久移除种子行；
/// 人工新增的其它 vol_ratio 条目不受影响。
fn remove_seed_s7_v3(conn: &Connection) -> Result<(), String> {
    let done = conn
        .query_row(
            "SELECT 1 FROM engine_state WHERE key='migration.loss_signature_remove_s7_v3'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .is_some();
    if done {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM loss_signatures WHERE code='S7' AND source=?1",
        [SEED_SOURCE],
    )
    .map_err(|error| format!("删除 S7 种子失败: {error}"))?;
    conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
         VALUES('migration.loss_signature_remove_s7_v3','done',?1)",
        [crate::now()],
    )
    .map_err(|error| format!("写入 S7 删除标记失败: {error}"))?;
    Ok(())
}

pub(crate) fn seed(conn: &Connection) -> Result<(), String> {
    let now = crate::now();
    for (
        code,
        name,
        feature_key,
        operator,
        category,
        unit,
        threshold,
        loss_rate,
        lift_pp,
        n,
        description,
    ) in seed_rows()
    {
        let evidence = json!({
            "n": n,
            "loss_rate": loss_rate,
            "lift_pp": lift_pp,
            "updated_at": now,
        });
        conn.execute(
            "INSERT OR IGNORE INTO loss_signatures(code,name,category,rule_kind,operator,threshold,unit,\
             description,evidence_json,status,enabled,version,source,created_at,updated_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending',0,1,?10,?11,?11)",
            params![
                code,
                name,
                category,
                feature_key,
                operator,
                threshold,
                unit,
                description,
                evidence.to_string(),
                SEED_SOURCE,
                now,
            ],
        )
        .map_err(|error| format!("写入败率特征种子 {code} 失败: {error}"))?;
    }
    Ok(())
}

/// 一次性清理历史候选里的结果泄漏/未归一化键，避免 AI 早期产物继续污染待审队列。
fn cleanup_leaky_candidates_v1(conn: &Connection) -> Result<(), String> {
    let done = conn
        .query_row(
            "SELECT 1 FROM engine_state WHERE key='migration.loss_signature_candidates_cleanup_v1'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .is_some();
    if done {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, rule_kind FROM loss_signature_candidates \
             WHERE status IN ('watching','pending')",
        )
        .map_err(|error| error.to_string())?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);
    let now = crate::now();
    for (id, key) in rows {
        if entry_feature_allowed(&key) {
            continue;
        }
        conn.execute(
            "UPDATE loss_signature_candidates SET status='rejected', reviewed_at=?1, \
             reviewer='system', note='自动清理：非入场特征/结果泄漏' WHERE id=?2 \
             AND status IN ('watching','pending')",
            params![now, id],
        )
        .map_err(|error| format!("清理泄漏候选 {id} 失败: {error}"))?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
         VALUES('migration.loss_signature_candidates_cleanup_v1','done',?1)",
        [now],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// v2：清理新增的结果泄漏键（mae/mfe），以及方向与已知亏损语义相反的候选。
/// AI 曾把 `chase_distance_pct` 的语义理解反，留下 `gt` 候选；这类规则
/// 即使累计到 20 条也只会得到反向结论，必须在进入待审前拦掉。
fn cleanup_invalid_candidates_v2(conn: &Connection) -> Result<(), String> {
    const KEY: &str = "migration.loss_signature_candidates_cleanup_v2";
    let done = conn
        .query_row("SELECT 1 FROM engine_state WHERE key=?1", [KEY], |_| Ok(()))
        .optional()
        .map_err(|error| error.to_string())?
        .is_some();
    if done {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, rule_kind, operator FROM loss_signature_candidates \
             WHERE status IN ('watching','pending')",
        )
        .map_err(|error| error.to_string())?;
    let rows: Vec<(i64, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);
    let now = crate::now();
    for (id, key, operator) in rows {
        let allowed = entry_feature_allowed(&key);
        let direction_ok = loss_direction_is_valid(&key, &operator);
        if allowed && direction_ok {
            continue;
        }
        let note = if !allowed {
            "自动清理：非入场特征/结果泄漏"
        } else {
            "自动清理：特征方向与亏损语义相反"
        };
        conn.execute(
            "UPDATE loss_signature_candidates SET status='rejected', reviewed_at=?1, \
             reviewer='system', note=?2 WHERE id=?3 AND status IN ('watching','pending')",
            params![now, note, id],
        )
        .map_err(|error| format!("清理无效候选 {id} 失败: {error}"))?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES(?1,'done',?2)",
        params![KEY, now],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) fn load_active(conn: &Connection) -> Result<Vec<LossSignature>, String> {
    load_where(conn, "status='active' AND enabled=1")
}
pub(crate) fn load_all(conn: &Connection) -> Result<Vec<LossSignature>, String> {
    load_where(conn, "1=1")
}

pub(crate) fn load_by_id(conn: &Connection, id: i64) -> Result<Option<LossSignature>, String> {
    conn.query_row(
        &format!("SELECT {SIGNATURE_COLUMNS} FROM loss_signatures WHERE id=?1"),
        [id],
        row_to_signature,
    )
    .optional()
    .map_err(|error| format!("读取败率特征失败: {error}"))
}

fn load_where(conn: &Connection, filter: &str) -> Result<Vec<LossSignature>, String> {
    let sql = format!("SELECT {SIGNATURE_COLUMNS} FROM loss_signatures WHERE {filter} ORDER BY id");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("读取败率特征库失败: {error}"))?;
    let rows = stmt
        .query_map([], row_to_signature)
        .map_err(|error| format!("读取败率特征库失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取败率特征库失败: {error}"))
}

#[derive(Debug, Clone)]
pub(crate) struct LossSignatureOverride {
    pub enabled: bool,
    thresholds: HashMap<String, f64>,
    disabled: HashSet<String>,
}

impl Default for LossSignatureOverride {
    fn default() -> Self {
        Self {
            enabled: true,
            thresholds: HashMap::new(),
            disabled: HashSet::new(),
        }
    }
}

impl LossSignatureOverride {
    /// 覆盖层按 code 动态读取：
    /// `{"enabled":true,"overrides":{"S1":{"threshold":1.2,"enabled":false}}}`
    /// 支持简写 `{"S1":1.2}`。未出现的条目直接使用库值。
    pub(crate) fn from_strategy(strategy: &Value) -> Self {
        let raw = &strategy["loss_signature"];
        let enabled = match raw.get("enabled") {
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(true),
            _ => true,
        };
        let mut config = Self {
            enabled,
            ..Self::default()
        };
        if let Some(items) = raw.get("overrides").and_then(Value::as_object) {
            for (code, entry) in items {
                match entry {
                    Value::Number(number) => {
                        if let Some(value) = number.as_f64().filter(|value| value.is_finite()) {
                            config.thresholds.insert(code.clone(), value);
                        }
                    }
                    Value::Object(object) => {
                        if let Some(value) = object
                            .get("threshold")
                            .and_then(Value::as_f64)
                            .filter(|value| value.is_finite())
                        {
                            config.thresholds.insert(code.clone(), value);
                        }
                        let disabled = match object.get("enabled") {
                            Some(Value::Bool(value)) => !*value,
                            Some(Value::Number(number)) => {
                                number.as_f64().is_some_and(|v| v == 0.0)
                            }
                            _ => false,
                        };
                        if disabled {
                            config.disabled.insert(code.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        config
    }

    /// 覆盖层只允许放宽：gt 取更大阈值，lt 取更小阈值；不允许收紧。
    pub(crate) fn effective_threshold(&self, signature: &LossSignature) -> Option<f64> {
        if !self.enabled || self.disabled.contains(&signature.code) {
            return None;
        }
        let Some(value) = self.thresholds.get(&signature.code).copied() else {
            return Some(signature.threshold);
        };
        Some(if signature.operator == OPERATOR_LT {
            value.min(signature.threshold)
        } else {
            value.max(signature.threshold)
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LossSignatureHit {
    pub code: String,
    pub name: String,
    pub feature_key: String,
    pub operator: String,
    pub value: f64,
    pub threshold: f64,
}

impl LossSignatureHit {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "name": self.name,
            "feature_key": self.feature_key,
            "operator": self.operator,
            "value": self.value,
            "threshold": self.threshold,
            "op": operator_op(&self.operator),
        })
    }

    pub(crate) fn describe(&self) -> String {
        format!(
            "{} {}（{} {} {:.4}，阈值 {:.4}）",
            self.code,
            self.name,
            self.feature_key,
            operator_op(&self.operator),
            self.value,
            self.threshold
        )
    }
}

/// 测试用便捷入口：不做 scope 过滤，等价于四维范围都为空。
#[cfg(test)]
pub(crate) fn evaluate_library_values(
    signatures: &[LossSignature],
    overrides: &LossSignatureOverride,
    values: &BTreeMap<String, f64>,
) -> Vec<LossSignatureHit> {
    evaluate_library_values_scoped(signatures, overrides, values, "", "", "", "")
}

pub(crate) fn evaluate_library_values_scoped(
    signatures: &[LossSignature],
    overrides: &LossSignatureOverride,
    values: &BTreeMap<String, f64>,
    side: &str,
    regime: &str,
    symbol: &str,
    timeframe: &str,
) -> Vec<LossSignatureHit> {
    let mut hits = Vec::new();
    for signature in signatures {
        if signature.status != "active" || !signature.enabled {
            continue;
        }
        if !signature.applies_to(side, regime, symbol, timeframe) {
            continue;
        }
        let Some(threshold) = overrides.effective_threshold(signature) else {
            continue;
        };
        let Some(value) = values.get(&signature.feature_key).copied() else {
            continue;
        };
        if operator_hits(&signature.operator, value, threshold) {
            hits.push(LossSignatureHit {
                code: signature.code.clone(),
                name: signature.name.clone(),
                feature_key: signature.feature_key.clone(),
                operator: signature.operator.clone(),
                value,
                threshold,
            });
        }
    }
    hits
}

pub(crate) fn record_hits(
    conn: &Connection,
    trade_id: Option<i64>,
    symbol: &str,
    direction: &str,
    phase: &str,
    decision_id: &str,
    hits: &[LossSignatureHit],
) -> Result<(), String> {
    if hits.is_empty() {
        return Ok(());
    }
    let now = crate::now();
    for hit in hits {
        conn.execute(
            "INSERT OR IGNORE INTO loss_signature_hits(\
             ts,trade_id,symbol,direction,phase,decision_id,code,actual_value,threshold,created_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?1)",
            params![
                now,
                trade_id,
                symbol,
                direction,
                phase,
                decision_id,
                hit.code,
                hit.value,
                hit.threshold
            ],
        )
        .map_err(|error| format!("写入败率命中流水失败: {error}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ObservationConfig {
    pub enabled: bool,
    pub daily_budget: i64,
    pub min_evidence_n: i64,
    pub cooldown_hours: i64,
}

impl Default for ObservationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            daily_budget: 20,
            min_evidence_n: 3,
            cooldown_hours: 24,
        }
    }
}

pub(crate) fn observation_config(conn: &Connection) -> ObservationConfig {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='loss_signature'",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let raw: Value = value
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let bool_of = |key: &str, fallback: bool| match raw.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(fallback),
        _ => fallback,
    };
    let int_of = |key: &str, fallback: i64| {
        raw.get(key)
            .and_then(Value::as_i64)
            .unwrap_or(fallback)
            .clamp(0, 10_000)
    };
    ObservationConfig {
        enabled: bool_of("observe_enabled", true),
        daily_budget: int_of("observe_daily_budget", 20),
        min_evidence_n: int_of("observe_min_evidence_n", 3),
        cooldown_hours: int_of("observe_cooldown_hours", 24),
    }
}

fn day_start(now: i64) -> i64 {
    let local = now + 8 * 3600;
    (local / 86_400) * 86_400 - 8 * 3600
}

pub(crate) fn parse_entry_features(features: &Value) -> BTreeMap<String, f64> {
    let source = features
        .get("entry_snapshot")
        .filter(|value| value.is_object())
        .unwrap_or(features);
    let mut out = BTreeMap::new();
    for container in [features, source] {
        let Some(object) = container.as_object() else {
            continue;
        };
        for (key, value) in object {
            if let Some(number) = value.as_f64().filter(|number| number.is_finite()) {
                out.insert(key.clone(), number);
            }
        }
        // 模型评分/边际等字段在 journal_snapshot 里，也必须能作为可回测特征。
        if let Some(snapshot) = object.get("journal_snapshot").and_then(Value::as_object) {
            for (key, value) in snapshot {
                if let Some(number) = value.as_f64().filter(|number| number.is_finite()) {
                    out.insert(key.clone(), number);
                }
            }
        }
    }
    out
}

fn json_keys(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 平仓后归因观察：AI 只提取特征，引擎用库内 active 签名比对。
/// 失败只记录，不影响复盘、持仓管理与记账。
pub(crate) async fn observe_loss(state: &AiState, trade_id: i64) -> Result<(), String> {
    let (trade, config, active) = {
        let conn = state.db.lock();
        if ensure_tables(&conn).is_err() {
            return Ok(());
        }
        let config = observation_config(&conn);
        if !config.enabled {
            return Ok(());
        }
        let trade: Option<(String, String, f64, String, String, i64, String)> = conn
            .query_row(
                "SELECT symbol,side,pnl,exit_reason,features,closed_at,COALESCE(regime,'unknown') \
                 FROM trades WHERE id=?1",
                [trade_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(trade) = trade else {
            return Ok(());
        };
        if trade.2 > 0.0 {
            return Ok(());
        }
        let direction = if trade.1 == "short" { "short" } else { "long" };
        let now = crate::now();
        if config.cooldown_hours > 0 {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM loss_signature_observations \
                     WHERE symbol=?1 AND direction=?2 AND ts>=?3)",
                    params![trade.0, direction, now - config.cooldown_hours * 3600],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if exists {
                return Ok(());
            }
        }
        let today_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM loss_signature_observations WHERE ts>=?1",
                [day_start(now)],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if config.daily_budget > 0 && today_count >= config.daily_budget {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'info','evolution','败率归因预算耗尽，已跳过',?2)",
                params![
                    now,
                    json!({"trade_id": trade_id, "budget": config.daily_budget}).to_string()
                ],
            );
            return Ok(());
        }
        let active = load_active(&conn)?;
        (trade, config, active)
    };
    let entry_values = match serde_json::from_str::<Value>(&trade.4) {
        Ok(value) => parse_entry_features(&value),
        Err(_) => BTreeMap::new(),
    };
    let library: Vec<Value> = active
        .iter()
        .map(|signature| {
            json!({
                "code": signature.code,
                "name": signature.name,
                "feature_key": signature.feature_key,
                "operator": signature.operator,
                "threshold": signature.threshold,
            })
        })
        .collect();
    let context = json!({
        "symbol": trade.0,
        "direction": trade.1,
        "exit_reason": trade.3,
        "roi_pct": trade.2,
        "entry": &entry_values,
        "library": library,
        "instruction": "只提取最多 3 个可量化特征，优先复用 library 已有的 feature_key 和 entry 中存在的字段；输出 JSON: {\"features\":[{\"key\":\"<特征键>\",\"value\":1.2,\"operator\":\"gt|lt\",\"note\":\"一句话\"}],\"summary\":\"中文结论\",\"existing\":[\"库内命中的条目 code\"]}。不得提出无法从 entry 计算的指标；不得使用 roi/pnl/exit_/entry_price/mark_price/qty/mae/mfe 等结果或未归一化字段；不得建议放宽风控、加杠杆或修改止损。注意：chase_distance_pct 越大表示离 24h 不利端越远、入场位置越好，亏损方向必须用 lt 而不是 gt；trend_consistency 越低越逆势，亏损方向也用 lt。",
    });
    let measurable: HashSet<String> = match context.get("entry").and_then(Value::as_object) {
        Some(entry) => entry.keys().cloned().collect(),
        None => HashSet::new(),
    };
    let start = std::time::Instant::now();
    let ai = ai_observe(state, &context).await;
    let latency = start.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let (features, summary, _ai_reported, model, error) = match ai {
        Ok(value) => (value.0, value.1, value.2, value.3, String::new()),
        Err(error) => (
            BTreeMap::new(),
            String::new(),
            Vec::new(),
            String::new(),
            error,
        ),
    };
    // AI 可能返回同义键、结果泄漏键或无法回测的键；
    // 只保留入场时可得、已归一化的键，并且必须能在 entry 中计算或已被库使用。
    let features: BTreeMap<String, (f64, String, String)> = features
        .into_iter()
        .filter(|(key, _)| {
            entry_feature_allowed(key)
                && (measurable.contains(key) || active.iter().any(|s| s.feature_key == *key))
        })
        .map(|(key, (value, note, operator))| {
            let operator = loss_operator_for(&key, &operator);
            (key, (value, note, operator))
        })
        .collect();
    let ai_values: Value = features
        .iter()
        .map(|(key, (value, note, operator))| {
            json!({"key": key, "value": value, "operator": operator, "note": note})
        })
        .collect::<Vec<_>>()
        .into();
    // 库内比对必须用完整入场快照，不能只用 AI 提取出来的子集；
    // 否则 AI 漏提一个键，库内命中就会被漏判。
    let engine_hits = evaluate_library_values_scoped(
        &active,
        &LossSignatureOverride::default(),
        &entry_values,
        &trade.1,
        &trade.6,
        &trade.0,
        "",
    );
    let engine_codes: Vec<String> = engine_hits.iter().map(|hit| hit.code.clone()).collect();
    // AI 侧一致性必须用 AI 自己提取的数值重新比对库条目；
    // 直接信任模型自报的 existing 列表会把它没提到的命中漏掉。
    let ai_feature_values: BTreeMap<String, f64> = features
        .iter()
        .map(|(key, (value, _, _))| (key.clone(), *value))
        .collect();
    let ai_hits = evaluate_library_values_scoped(
        &active,
        &LossSignatureOverride::default(),
        &ai_feature_values,
        &trade.1,
        &trade.6,
        &trade.0,
        "",
    );
    let ai_matched: Vec<String> = ai_hits.iter().map(|hit| hit.code.clone()).collect();
    let engine_set: HashSet<String> = engine_codes.iter().cloned().collect();
    let ai_set: HashSet<String> = ai_matched.iter().cloned().collect();
    let disagreement = engine_set != ai_set;
    let known_new = features
        .keys()
        .any(|key| !active.iter().any(|signature| signature.feature_key == *key));
    let verdict = if !engine_set.is_empty() {
        "same"
    } else if known_new {
        "new"
    } else {
        "unknown"
    };

    let conn = state.db.lock();
    let observation_id = {
        conn.execute(
            "INSERT INTO loss_signature_observations(ts,trade_id,symbol,direction,exit_reason,\
             roi_pct,features_json,engine_matched,ai_matched,verdict,ai_reason,ai_model,\
             ai_latency_ms,ai_disagreement,created_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?1)",
            params![
                crate::now(),
                trade_id,
                trade.0,
                trade.1,
                trade.3,
                trade.2,
                ai_values.to_string(),
                serde_json::to_string(&engine_set.iter().cloned().collect::<Vec<_>>())
                    .unwrap_or_else(|_| "[]".to_string()),
                serde_json::to_string(&ai_matched).unwrap_or_else(|_| "[]".to_string()),
                verdict,
                summary,
                model,
                latency,
                i64::from(disagreement),
            ],
        )
        .map_err(|error| format!("写入败率归因观察失败: {error}"))?;
        conn.last_insert_rowid()
    };
    if verdict == "new" {
        seed_candidates(&conn, observation_id, &features, &active, config)?;
    }
    if !error.is_empty() {
        let _ = conn.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) \
             VALUES(?1,'warn','evolution','败率归因 AI 不可用，已记录 unknown',?2)",
            params![
                crate::now(),
                json!({"trade_id": trade_id, "observation_id": observation_id, "error": error})
                    .to_string()
            ],
        );
    }

    Ok(())
}

async fn ai_observe(
    state: &AiState,
    context: &Value,
) -> Result<
    (
        BTreeMap<String, (f64, String, String)>,
        String,
        Vec<String>,
        String,
    ),
    String,
> {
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
        return Err("未配置可用的 AI 模型".to_string());
    }
    let messages = vec![
        ChatMessage::new(
            "system",
            "你是交易亏损归因助手。只输出 JSON，不生成规则、不建议放宽风控。",
        ),
        ChatMessage::new("user", &context.to_string()),
    ];
    let mut call = ChatCall::new(&messages, "loss_signature_observe");
    call.temperature = Some(0.2);
    call.max_tokens = Some(2000);
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return Err(outcome.error);
    }
    let data = ai_client::extract_json(&outcome.text)?;
    let mut features = BTreeMap::new();
    if let Some(items) = data.get("features").and_then(Value::as_array) {
        for item in items {
            if features.len() >= 3 {
                break;
            }
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            let Some(value) = item.get("value").and_then(Value::as_f64) else {
                continue;
            };
            if !value.is_finite() {
                continue;
            }
            let note = item
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let operator = item
                .get("operator")
                .and_then(Value::as_str)
                .and_then(normalize_operator)
                .unwrap_or(OPERATOR_GT)
                .to_string();
            features.insert(key.to_string(), (value, note, operator));
        }
    }
    let summary = data
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let existing = json_keys(&json!(data.get("existing").cloned().unwrap_or(Value::Null)));
    Ok((features, summary, existing, outcome.model))
}

fn seed_candidates(
    conn: &Connection,
    observation_id: i64,
    features: &BTreeMap<String, (f64, String, String)>,
    active: &[LossSignature],
    config: ObservationConfig,
) -> Result<(), String> {
    for (key, (value, _, operator)) in features {
        if !entry_feature_allowed(key) {
            continue;
        }
        if active.iter().any(|signature| signature.feature_key == *key) {
            continue;
        }
        let existing: Option<(i64, String, i64, String, f64, String)> = conn
            .query_row(
                "SELECT id,code,sample_n,status,threshold,operator FROM loss_signature_candidates \
                 WHERE rule_kind=?1 AND operator=?2 AND status IN ('watching','pending') \
                 ORDER BY id LIMIT 1",
                params![key.as_str(), operator.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let now = crate::now();
        let min_samples = config.min_evidence_n.max(MIN_CANDIDATE_SAMPLES);
        if let Some((id, _code, sample_n, _status, threshold, fixed_operator)) = existing {
            // 候选假设一旦建立，阈值/方向就固定；后续观察必须命中同一假设才计数，
            // 不能每条新样本都把阈值改掉。
            if !operator_hits(&fixed_operator, *value, threshold) {
                continue;
            }
            let sample_n = sample_n.saturating_add(1);
            // 6 条时先做一次 lift 早停：命中组亏率不比对照组高 3pp 的假设
            // 继续等 10 条只会浪费观察名额。
            if sample_n >= 6 && sample_n < min_samples {
                let stats =
                    candidate_control_stats(conn, key.as_str(), fixed_operator.as_str(), threshold);
                let control_n = stats["control_n"].as_i64().unwrap_or(0);
                let lift = stats["lift_pp"].as_f64().unwrap_or(0.0);
                if control_n >= 10 && lift < 3.0 {
                    conn.execute(
                        "UPDATE loss_signature_candidates SET sample_n=?1, \
                         source_observation_ids=json_insert(COALESCE(source_observation_ids,'[]'),'$[#]',?2), \
                         status='rejected', reviewed_at=?3, reviewer='system', \
                         note=?4 WHERE id=?5",
                        params![
                            sample_n,
                            observation_id,
                            crate::now(),
                            format!("早停：{sample_n} 条样本提升 {lift:.1}pp < 3pp"),
                            id
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                    continue;
                }
            }
            let next_status = if sample_n >= min_samples {
                "pending"
            } else {
                "watching"
            };
            let note = if next_status == "pending" {
                format!("累计 {sample_n} 条一致亏损样本，达到最少证据门槛，待人工确认")
            } else {
                format!("观察中：累计 {sample_n}/{min_samples} 条一致亏损样本")
            };
            conn.execute(
                "UPDATE loss_signature_candidates SET sample_n=?1, \
                 source_observation_ids=json_insert(COALESCE(source_observation_ids,'[]'),'$[#]',?2), \
                 status=?3, note=?4 WHERE id=?5",
                params![sample_n, observation_id, next_status, note, id],
            )
            .map_err(|error| error.to_string())?;
            continue;
        }
        let next: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(CAST(SUBSTR(code,2) AS INTEGER)),7)+1 FROM \
                 (SELECT code FROM loss_signatures UNION ALL SELECT code FROM loss_signature_candidates)",
                [],
                |row| row.get(0),
            )
            .unwrap_or(8);
        let initial_status = "watching";
        let initial_note = format!("观察中：首条亏损样本，需累计 {min_samples} 条一致样本");
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
             source_observation_ids,sample_n,loss_rate,status,note,created_at) \
             VALUES(?1,?2,?3,?4,?5,?6,json_array(?7),1,0.0,?8,?9,?1)",
            params![
                now,
                format!("S{next}"),
                key,
                key,
                operator,
                value,
                observation_id,
                initial_status,
                initial_note
            ],
        )
        .map_err(|error| format!("写入败率候选失败: {error}"))?;
    }
    Ok(())
}

/// 同一信号在影子里会按 3 档 SL × 5 档杠杆重复写入；证据统计必须先按
/// (symbol, direction, ts) 去重。优先取 sl2.00，再取杠杆最接近 8 的记录，
/// 避免同一信号被重复计数十几次。
fn canonical_shadow_cte() -> &'static str {
    "WITH canonical AS (SELECT symbol,direction,ts,source,gate_hits,outcome, \
     ROW_NUMBER() OVER (PARTITION BY symbol,direction,ts \
       ORDER BY CASE WHEN params_hash LIKE '%sl2.00' THEN 0 ELSE 1 END, \
                ABS(leverage - 8.0), id) AS rn \
     FROM shadow_records WHERE method_version>=?2) "
}

/// 某条败率特征的 canonical 影子命中样本数与亏损数。
pub(crate) fn shadow_signature_stats(conn: &Connection, code: &str) -> (i64, i64) {
    let pattern = format!("%\"code\":\"{}\"%", code);
    let sql = format!(
        "{cte}SELECT COUNT(*), COALESCE(SUM(outcome='loss'),0) FROM canonical \
         WHERE rn=1 AND source='gate_rejected' AND outcome IN ('win','loss') \
           AND gate_hits LIKE ?1",
        cte = canonical_shadow_cte()
    );
    conn.query_row(
        &sql,
        params![pattern, crate::shadow_backtest::SHADOW_METHOD_VERSION],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap_or((0, 0))
}

/// 影子回测每日刷新：用 `shadow_records.gate_hits` 计算命中组与未命中组的
/// 样本外亏损率差；写 evidence_json。只有证据有效且 lift 不足的 active 规则
/// 会自动降级为 stale，不自动改阈值。
pub(crate) fn refresh_evidence_from_shadow(conn: &Connection) -> Result<(), String> {
    // 暂停/待审条目也要刷新证据，否则无法重新评估是否值得启用；
    // 只排除已删除的 retired。
    let signatures = load_where(conn, "status != 'retired'")?;
    for signature in signatures {
        let (hit_n, hit_losses) = shadow_signature_stats(conn, &signature.code);
        let pattern = format!("%\"code\":\"{}\"%", signature.code);
        let control_sql = format!(
            "{cte}SELECT COUNT(*), COALESCE(SUM(outcome='loss'),0) FROM canonical \
             WHERE rn=1 AND source IN ('candidate','ai_rejected') \
               AND outcome IN ('win','loss') AND gate_hits NOT LIKE ?1",
            cte = canonical_shadow_cte()
        );
        let (other_n, other_losses): (i64, i64) = conn
            .query_row(
                &control_sql,
                params![&pattern, crate::shadow_backtest::SHADOW_METHOD_VERSION],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((0, 0));
        if hit_n == 0 {
            continue;
        }
        let hit_rate = hit_losses as f64 / hit_n as f64 * 100.0;
        let other_rate = if other_n > 0 {
            other_losses as f64 / other_n as f64 * 100.0
        } else {
            0.0
        };
        let lift = hit_rate - other_rate;
        // 影子证据必须非退化：命中/对照组样本足够，且对照组不是几乎全亏/全赢。
        // 退化数据不据此判断 lift；但 active 规则若已积累足够样本仍退化，会自动停用。
        let valid = hit_n >= 20 && other_n >= 50 && (5.0..=95.0).contains(&other_rate);
        let degenerate = hit_n >= 20 && other_n >= 50 && !(5.0..=95.0).contains(&other_rate);
        let stale = valid && other_n >= 20 && lift < 3.0;
        let mut evidence = signature.evidence.clone();
        if let Some(object) = evidence.as_object_mut() {
            object.insert(
                "shadow".to_string(),
                json!({
                    "n": hit_n,
                    "loss_rate": round2(hit_rate),
                    "control_n": other_n,
                    "control_loss_rate": round2(other_rate),
                    "lift_pp": round2(lift),
                    "valid": valid,
                    "degenerate": degenerate,
                    "stale": stale,
                    "updated_at": crate::now(),
                }),
            );
            object.insert("stale".to_string(), json!(stale));
        }
        let auto_stale = signature.status == "active" && ((valid && stale) || degenerate);
        conn.execute(
            "UPDATE loss_signatures SET evidence_json=?1, updated_at=?2, \
             status=CASE WHEN ?3 THEN 'stale' ELSE status END, \
             enabled=CASE WHEN ?3 THEN 0 ELSE enabled END WHERE id=?4",
            params![evidence.to_string(), crate::now(), auto_stale, signature.id],
        )
        .map_err(|error| format!("刷新败率签名证据失败: {error}"))?;
        if auto_stale {
            let message = if degenerate {
                "败率特征影子证据退化（对照组接近全亏/全赢），已自动降级为 stale"
            } else {
                "败率特征影子证据失效（lift 不足），已自动降级为 stale"
            };
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'warn','evolution',?2,?3)",
                params![
                    crate::now(),
                    message,
                    json!({
                        "code": signature.code,
                        "n": hit_n,
                        "loss_rate": round2(hit_rate),
                        "control_n": other_n,
                        "control_loss_rate": round2(other_rate),
                        "lift_pp": round2(lift),
                    })
                    .to_string()
                ],
            );
        } else if !valid && signature.status == "active" {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'warn','evolution','败率特征影子样本不足，暂不参与有效性判断',?2)",
                params![
                    crate::now(),
                    json!({
                        "code": signature.code,
                        "n": hit_n,
                        "control_n": other_n,
                        "control_loss_rate": round2(other_rate),
                    })
                    .to_string()
                ],
            );
        }
    }
    Ok(())
}

/// 候选假设在近 30 天全部交易上的命中组/对照组亏损率。
/// 由候选列表 API 与早停逻辑共用，保证展示与判定口径一致。
pub(crate) fn candidate_control_stats(
    conn: &Connection,
    feature_key: &str,
    operator: &str,
    threshold: f64,
) -> Value {
    let empty = json!({
        "match_n": 0,
        "match_loss_rate": null,
        "control_n": 0,
        "control_loss_rate": null,
        "lift_pp": null,
    });
    let cutoff = crate::now() - 30 * 86_400;
    let mut stmt = match conn
        .prepare("SELECT pnl, features FROM trades WHERE closed_at>=?1 AND features IS NOT NULL")
    {
        Ok(stmt) => stmt,
        Err(_) => return empty,
    };
    let rows = match stmt.query_map([cutoff], |row| {
        Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(rows) => rows,
        Err(_) => return empty,
    };
    let mut match_n = 0i64;
    let mut match_loss = 0i64;
    let mut control_n = 0i64;
    let mut control_loss = 0i64;
    for (pnl, raw) in rows.flatten() {
        let value: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let features = parse_entry_features(&value);
        let hit = features
            .get(feature_key)
            .copied()
            .is_some_and(|value| operator_hits(operator, value, threshold));
        if hit {
            match_n += 1;
            if pnl <= 0.0 {
                match_loss += 1;
            }
        } else {
            control_n += 1;
            if pnl <= 0.0 {
                control_loss += 1;
            }
        }
    }
    let rate = |hits: i64, n: i64| {
        (n > 0).then(|| (hits as f64 / n as f64 * 100.0 * 100.0).round() / 100.0)
    };
    let match_rate = rate(match_loss, match_n);
    let control_rate = rate(control_loss, control_n);
    let lift_pp = match (match_rate, control_rate) {
        (Some(a), Some(b)) => Some(((a - b) * 100.0).round() / 100.0),
        _ => None,
    };
    json!({
        "match_n": match_n,
        "match_loss_rate": match_rate,
        "control_n": control_n,
        "control_loss_rate": control_rate,
        "lift_pp": lift_pp,
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> BTreeMap<String, f64> {
        BTreeMap::from([
            ("atr_pct".to_string(), 2.0),
            ("expected_edge_bps".to_string(), 88.2),
            ("chase_distance_pct".to_string(), 5.0),
            ("trend_consistency".to_string(), 0.8),
            ("spread_bps".to_string(), 2.0),
            ("volume_impact".to_string(), 1.5),
            ("vol_ratio".to_string(), 0.9),
        ])
    }

    fn signature(code: &str, feature_key: &str, operator: &str, threshold: f64) -> LossSignature {
        LossSignature {
            id: 1,
            code: code.to_string(),
            name: feature_key.to_string(),
            category: "test".to_string(),
            feature_key: feature_key.to_string(),
            operator: operator.to_string(),
            threshold,
            unit: String::new(),
            description: String::new(),
            evidence: json!({}),
            status: "active".to_string(),
            enabled: true,
            version: 1,
            source: SEED_SOURCE.to_string(),
            scope_side: String::new(),
            scope_regime: String::new(),
            scope_symbol: String::new(),
            scope_timeframe: String::new(),
        }
    }

    #[test]
    fn null_scope_columns_read_as_empty() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT 1,'S1','n','c','atr_pct','gt',1.0,'','','{}','active',1,1,'',\
                 NULL,NULL,NULL,NULL",
            )
            .unwrap();
        let rule = stmt.query_row([], row_to_signature).unwrap();
        assert_eq!(rule.scope_side, "");
        assert_eq!(rule.scope_regime, "");
        assert_eq!(rule.scope_symbol, "");
        assert_eq!(rule.scope_timeframe, "");
    }

    #[test]
    fn ensure_tables_backfills_null_scope_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE loss_signatures(\
             id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, name TEXT NOT NULL, \
             category TEXT NOT NULL, rule_kind TEXT NOT NULL, operator TEXT NOT NULL DEFAULT 'gt', \
             threshold REAL NOT NULL, unit TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '', \
             evidence_json TEXT NOT NULL DEFAULT '{}', status TEXT NOT NULL DEFAULT 'active', \
             enabled INTEGER NOT NULL DEFAULT 1, version INTEGER NOT NULL DEFAULT 1, \
             source TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
             scope_side TEXT, scope_regime TEXT, scope_symbol TEXT, scope_timeframe TEXT); \
             INSERT INTO loss_signatures(id,code,name,category,rule_kind,threshold,created_at,updated_at,\
             scope_side,scope_regime,scope_symbol,scope_timeframe) \
             VALUES(999,'SX','x','c','atr_pct',1.0,0,0,NULL,NULL,NULL,NULL);",
        )
        .unwrap();
        ensure_tables(&conn).unwrap();
        let scopes: (String, String, String, String) = conn
            .query_row(
                "SELECT scope_side,scope_regime,scope_symbol,scope_timeframe \
                 FROM loss_signatures WHERE id=999",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            scopes,
            (String::new(), String::new(), String::new(), String::new())
        );
        let loaded = load_all(&conn).unwrap();
        assert_eq!(
            loaded
                .iter()
                .find(|rule| rule.code == "SX")
                .unwrap()
                .scope_side,
            ""
        );
    }

    #[test]
    fn ensure_tables_tolerates_legacy_decision_index_with_null_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE loss_signature_hits(\
             id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_id INTEGER, symbol TEXT NOT NULL, \
             direction TEXT NOT NULL, phase TEXT NOT NULL, code TEXT NOT NULL, \
             actual_value REAL NOT NULL, threshold REAL NOT NULL, created_at INTEGER NOT NULL, \
             decision_id TEXT); \
             CREATE UNIQUE INDEX ux_loss_signature_hits_decision \
             ON loss_signature_hits(decision_id, code, phase); \
             INSERT INTO loss_signature_hits(ts,symbol,direction,phase,code,actual_value,threshold,created_at,decision_id) \
             VALUES(1,'BTCUSDT','long','gate','S1',1.0,0.0,1,NULL), \
                   (2,'BTCUSDT','long','gate','S1',1.0,0.0,2,NULL);",
        )
        .unwrap();
        // 旧库的去重索引不带 WHERE，多行 decision_id=NULL 不能回填成空串。
        ensure_tables(&conn).unwrap();
        let (null_count, empty_id): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MIN(decision_id),'') FROM loss_signature_hits",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(null_count, 2, "历史命中记录不能被回填丢弃");
        assert_eq!(empty_id, "", "读取侧应把 NULL 当空串");
    }

    #[test]
    fn side_scoped_rule_only_fires_for_matching_side() {
        let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
        rule.scope_side = "long".to_string();
        let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
        assert_eq!(
            evaluate_library_values_scoped(
                &[rule.clone()],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "",
                "",
                ""
            )
            .len(),
            1
        );
        assert!(
            evaluate_library_values_scoped(
                &[rule],
                &LossSignatureOverride::default(),
                &sample,
                "short",
                "",
                "",
                ""
            )
            .is_empty(),
            "long-only 规则不得在 short 上命中"
        );
    }

    #[test]
    fn regime_scoped_rule_only_fires_for_matching_regime() {
        let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
        rule.scope_regime = "range".to_string();
        let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
        assert_eq!(
            evaluate_library_values_scoped(
                &[rule.clone()],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "range",
                "",
                ""
            )
            .len(),
            1
        );
        assert!(
            evaluate_library_values_scoped(
                &[rule],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "trend",
                "",
                ""
            )
            .is_empty(),
            "range-only 规则不得在 trend 上命中"
        );
    }

    #[test]
    fn symbol_and_timeframe_scoped_rule_only_fires_in_scope() {
        let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
        rule.scope_symbol = "BTCUSDT".to_string();
        rule.scope_timeframe = "1h".to_string();
        let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
        assert_eq!(
            evaluate_library_values_scoped(
                &[rule.clone()],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "",
                "BTCUSDT",
                "1h"
            )
            .len(),
            1
        );
        assert!(
            evaluate_library_values_scoped(
                &[rule.clone()],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "",
                "ETHUSDT",
                "1h"
            )
            .is_empty(),
            "BTCUSDT-only 规则不得在 ETHUSDT 上命中"
        );
        assert!(
            evaluate_library_values_scoped(
                &[rule],
                &LossSignatureOverride::default(),
                &sample,
                "long",
                "",
                "BTCUSDT",
                "4h"
            )
            .is_empty(),
            "1h-only 规则不得在 4h 上命中"
        );
    }

    #[test]
    fn seeded_library_accepts_clean_candidate() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let signatures: Vec<_> = load_all(&conn)
            .unwrap()
            .into_iter()
            .map(|mut row| {
                row.status = "active".to_string();
                row.enabled = true;
                row
            })
            .collect();
        let hits =
            evaluate_library_values(&signatures, &LossSignatureOverride::default(), &values());
        assert!(
            hits.is_empty(),
            "{:?}",
            hits.iter()
                .map(|hit| (
                    &hit.code,
                    &hit.feature_key,
                    &hit.operator,
                    hit.value,
                    hit.threshold
                ))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn any_feature_key_and_direction_can_be_evaluated() {
        let mut sample = BTreeMap::new();
        sample.insert("custom_metric".to_string(), 12.0);
        let above = signature("X1", "custom_metric", OPERATOR_GT, 10.0);
        assert_eq!(
            evaluate_library_values(&[above], &LossSignatureOverride::default(), &sample).len(),
            1
        );
        let below = signature("X2", "custom_metric", OPERATOR_LT, 10.0);
        assert!(
            evaluate_library_values(&[below], &LossSignatureOverride::default(), &sample)
                .is_empty()
        );
        sample.insert("custom_metric".to_string(), 8.0);
        assert_eq!(
            evaluate_library_values(
                &[signature("X2", "custom_metric", OPERATOR_LT, 10.0)],
                &LossSignatureOverride::default(),
                &sample
            )
            .len(),
            1
        );
    }

    #[test]
    fn override_by_code_can_only_loosen_or_disable() {
        let atr = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
        let mut config = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"overrides": {"S1": 0.5}}
        }));
        assert_eq!(
            config.effective_threshold(&atr),
            Some(0.5),
            "lt 阈值降低属于放宽，应允许"
        );
        config = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"overrides": {"S1": 2.0}}
        }));
        assert_eq!(
            config.effective_threshold(&atr),
            Some(1.47),
            "lt 阈值提高属于收紧，必须回退到库值"
        );
        let spread = signature("S5", "spread_bps", OPERATOR_LT, 6.36);
        config = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"overrides": {"S5": 5.0}}
        }));
        assert_eq!(
            config.effective_threshold(&spread),
            Some(5.0),
            "lt 阈值降低属于放宽，应允许"
        );
        config = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"overrides": {"S1": {"enabled": false}}}
        }));
        assert!(config.effective_threshold(&atr).is_none());
        config = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"enabled": false}
        }));
        assert!(config.effective_threshold(&atr).is_none());
    }

    #[test]
    fn all_seeded_rules_fire_with_extreme_values() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let signatures: Vec<_> = load_all(&conn)
            .unwrap()
            .into_iter()
            .map(|mut row| {
                row.status = "active".to_string();
                row.enabled = true;
                row
            })
            .collect();
        let extreme = BTreeMap::from([
            ("atr_pct".to_string(), 0.5),
            ("expected_edge_bps".to_string(), 30.0),
            ("chase_distance_pct".to_string(), 0.3),
            ("trend_consistency".to_string(), 0.1),
            ("spread_bps".to_string(), 20.0),
            ("volume_impact".to_string(), 0.3),
            ("vol_ratio".to_string(), 1.5),
        ]);
        let hits =
            evaluate_library_values(&signatures, &LossSignatureOverride::default(), &extreme);
        let codes: HashSet<String> = hits.iter().map(|hit| hit.code.clone()).collect();
        for code in ["S1", "S2", "S3", "S4", "S5", "S6"] {
            assert!(codes.contains(code), "种子 {code} 应被命中");
        }
    }

    #[test]
    fn seed_rows_match_forensics_and_are_pending() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let all = load_all(&conn).unwrap();
        assert_eq!(all.len(), 6);
        assert!(
            all.iter()
                .all(|row| row.status == "pending" && !row.enabled),
            "标定完成前种子不得自动生效"
        );
        let s1 = all.iter().find(|row| row.code == "S1").unwrap();
        assert_eq!(s1.feature_key, "atr_pct");
        assert_eq!(s1.operator, OPERATOR_LT);
        assert_eq!(s1.threshold, 1.47);
        assert_eq!(s1.evidence["n"], 72);
        assert_eq!(s1.evidence["loss_rate"], 83.3);
        assert_eq!(s1.evidence["lift_pp"], 38.8);
        let s5 = all.iter().find(|row| row.code == "S5").unwrap();
        assert_eq!(s5.feature_key, "spread_bps");
        assert_eq!(s5.operator, OPERATOR_GT, "点差高才应命中");
        for (code, operator) in [
            ("S2", OPERATOR_LT),
            ("S3", OPERATOR_LT),
            ("S4", OPERATOR_LT),
            ("S6", OPERATOR_LT),
        ] {
            assert_eq!(
                all.iter().find(|row| row.code == code).unwrap().operator,
                operator,
                "{code} 方向必须与取证口径一致"
            );
        }
        assert!(
            !all.iter().any(|row| row.code == "S7"),
            "vol_ratio 在该总体无有效信号，S7 种子必须移除"
        );
    }

    #[test]
    fn historical_opened_medians_are_not_blocked_by_corrected_rules() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        // 全部修正后的种子（S7 已移除）不得命中历史好仓中位数。
        let signatures: Vec<_> = load_all(&conn)
            .unwrap()
            .into_iter()
            .map(|mut row| {
                row.status = "active".to_string();
                row.enabled = true;
                row
            })
            .collect();
        let opened_medians = BTreeMap::from([
            ("atr_pct".to_string(), 2.32),
            ("expected_edge_bps".to_string(), 88.2),
            ("chase_distance_pct".to_string(), 5.0),
            ("trend_consistency".to_string(), 0.8),
            ("spread_bps".to_string(), 2.37),
            ("volume_impact".to_string(), 1.5),
            ("vol_ratio".to_string(), 3.41),
        ]);
        let hits = evaluate_library_values(
            &signatures,
            &LossSignatureOverride::default(),
            &opened_medians,
        );
        assert!(
            hits.is_empty(),
            "历史开仓样本中位数不得被修正后的门禁命中: {:?}",
            hits.iter().map(|hit| &hit.code).collect::<Vec<_>>()
        );
    }

    #[test]
    fn historical_opened_samples_match_recorded_hits() {
        let samples: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/opened_samples.json")).unwrap();
        assert_eq!(samples.len(), 22, "回归夹具必须是 22 条真实 opened 样本");
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let signatures: Vec<_> = load_all(&conn)
            .unwrap()
            .into_iter()
            .map(|mut row| {
                row.status = "active".to_string();
                row.enabled = true;
                row
            })
            .collect();
        for (index, sample) in samples.iter().enumerate() {
            let values: BTreeMap<String, f64> = sample["values"]
                .as_object()
                .unwrap()
                .iter()
                .filter_map(|(key, value)| value.as_f64().map(|value| (key.clone(), value)))
                .collect();
            let hits =
                evaluate_library_values(&signatures, &LossSignatureOverride::default(), &values);
            let mut actual: Vec<&str> = hits.iter().map(|hit| hit.code.as_str()).collect();
            actual.sort_unstable();
            let mut expected: Vec<&str> = sample["expected"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            expected.sort_unstable();
            assert_eq!(
                actual, expected,
                "第 {index} 条真实 opened 样本命中集合发生变化: {values:?}"
            );
        }
    }

    #[test]
    fn candidate_rows_never_enter_active_gate_until_approved() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,threshold,\
             source_observation_ids,sample_n,loss_rate,status,note,created_at) \
             VALUES(1,'S8','新特征','spread_bps_max',3.0,'[1]',1,100.0,'pending','',1)",
            [],
        )
        .unwrap();
        let active = load_active(&conn).unwrap();
        assert!(
            !active.iter().any(|row| row.code == "S8"),
            "candidate 绝不能自动进入 active 硬门禁"
        );
    }

    #[test]
    fn candidates_accumulate_evidence_but_stay_pending() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let active = vec![signature("S1", "atr_pct", OPERATOR_GT, 1.47)];
        let config = ObservationConfig {
            enabled: true,
            daily_budget: 20,
            // 配置低于硬下限时，仍应等到 MIN_CANDIDATE_SAMPLES 条一致样本。
            min_evidence_n: 2,
            cooldown_hours: 24,
        };
        for index in 0..MIN_CANDIDATE_SAMPLES {
            let mut features = BTreeMap::new();
            features.insert(
                "novel_metric".to_string(),
                (
                    80.0 + index as f64,
                    "边缘不足".to_string(),
                    OPERATOR_GT.to_string(),
                ),
            );
            seed_candidates(&conn, index + 1, &features, &active, config).unwrap();
            let (sample_n, status): (i64, String) = conn
                .query_row(
                    "SELECT sample_n,status FROM loss_signature_candidates LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(sample_n, index + 1);
            if index + 1 < MIN_CANDIDATE_SAMPLES {
                assert_eq!(status, "watching", "未到硬下限前只能观察");
            } else {
                assert_eq!(status, "pending", "达到硬下限后才进入待审");
            }
        }
        let (code, ids, note): (String, String, String) = conn
            .query_row(
                "SELECT code,source_observation_ids,note \
                 FROM loss_signature_candidates LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(code, "S7");
        let ids: Value = serde_json::from_str(&ids).unwrap();
        assert_eq!(
            ids.as_array().unwrap().len(),
            MIN_CANDIDATE_SAMPLES as usize
        );
        assert!(note.contains("达到最少证据门槛"));
        assert!(
            !load_active(&conn)
                .unwrap()
                .iter()
                .any(|row| row.code == "S7"),
            "候选必须人工批准后才能进入硬门禁"
        );
    }

    #[test]
    fn leaky_feature_keys_are_rejected() {
        for key in [
            "roi_pct",
            "exit_reason_venue_sync",
            "exit_entry_price_gap_usdt",
            "entry_price",
            "mark_price",
            "qty",
            "notional_usdt",
            "direction_short",
            "adverse_slippage_bps",
            "mae_pct",
            "mfe_pct",
        ] {
            assert!(!entry_feature_allowed(key), "{key} 不应作为入场判据");
        }
        for key in [
            "atr_pct",
            "expected_edge_bps",
            "trend_consistency",
            "chase_distance_pct",
            "spread_bps",
            "vol_ratio",
            "range_pos_24h",
        ] {
            assert!(entry_feature_allowed(key), "{key} 应允许");
        }
    }

    #[test]
    fn cleanup_rejects_leaky_candidates() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        conn.execute(
            "DELETE FROM engine_state WHERE key='migration.loss_signature_candidates_cleanup_v1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
             sample_n,status,note,created_at) \
             VALUES(1,'S90','roi','roi_pct','gt',1,1,'watching','',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
             sample_n,status,note,created_at) \
             VALUES(1,'S91','novel','novel_metric','gt',1,1,'watching','',1)",
            [],
        )
        .unwrap();
        cleanup_leaky_candidates_v1(&conn).unwrap();
        let roi_status: String = conn
            .query_row(
                "SELECT status FROM loss_signature_candidates WHERE code='S90'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let novel_status: String = conn
            .query_row(
                "SELECT status FROM loss_signature_candidates WHERE code='S91'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(roi_status, "rejected");
        assert_eq!(novel_status, "watching");
    }

    #[test]
    fn known_feature_loss_directions_are_forced() {
        assert_eq!(
            loss_operator_for("chase_distance_pct", OPERATOR_GT),
            OPERATOR_LT
        );
        assert_eq!(
            loss_operator_for("trend_consistency", OPERATOR_GT),
            OPERATOR_LT
        );
        assert_eq!(
            loss_operator_for("expected_edge_bps", OPERATOR_GT),
            OPERATOR_LT
        );
        assert_eq!(loss_operator_for("spread_bps", OPERATOR_LT), OPERATOR_GT);
        assert!(!loss_direction_is_valid("chase_distance_pct", OPERATOR_GT));
        assert!(loss_direction_is_valid("chase_distance_pct", OPERATOR_LT));
        assert!(loss_direction_is_valid("vol_ratio", OPERATOR_GT));
    }

    #[test]
    fn cleanup_v2_rejects_leaky_and_inverted_candidates() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        conn.execute(
            "DELETE FROM engine_state WHERE key='migration.loss_signature_candidates_cleanup_v2'",
            [],
        )
        .unwrap();
        for (code, key, operator) in [
            ("S92", "mae_pct", OPERATOR_GT),
            ("S93", "chase_distance_pct", OPERATOR_GT),
            ("S94", "chase_distance_pct", OPERATOR_LT),
        ] {
            conn.execute(
                "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
                 sample_n,status,note,created_at) \
                 VALUES(1,?1,?2,?3,?4,1,1,'watching','',1)",
                params![code, key, key, operator],
            )
            .unwrap();
        }
        cleanup_invalid_candidates_v2(&conn).unwrap();
        let status = |code: &str| -> String {
            conn.query_row(
                "SELECT status FROM loss_signature_candidates WHERE code=?1",
                [code],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(status("S92"), "rejected", "mae/mfe 属于结果泄漏");
        assert_eq!(status("S93"), "rejected", "chase_distance 的 gt 是反向规则");
        assert_eq!(status("S94"), "watching");
    }

    #[test]
    fn shadow_refresh_updates_evidence_without_changing_status() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        crate::shadow_backtest::ensure_table(&conn).unwrap();
        conn.execute(
            "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
             3.0,8,'loss',-2.0,1.0,3.0,1.5)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(2,'2026-12-01','BTCUSDT','long','candidate','[]',\
             3.0,8,'win',2.0,1.0,3.0,1.5)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE loss_signatures SET status='active', enabled=1 WHERE code='S1'",
            [],
        )
        .unwrap();
        refresh_evidence_from_shadow(&conn).unwrap();
        let all = load_all(&conn).unwrap();
        let s1 = all.iter().find(|row| row.code == "S1").unwrap();
        assert_eq!(s1.evidence["shadow"]["n"], 1);
        assert_eq!(s1.evidence["shadow"]["control_n"], 1);
        assert_eq!(s1.evidence["shadow"]["loss_rate"], 100.0);
        assert_eq!(s1.evidence["shadow"]["lift_pp"], 100.0);
        assert_eq!(s1.evidence["stale"], false);
        assert_eq!(s1.status, "active", "刷新证据不得自动改状态");
    }

    #[test]
    fn degenerate_shadow_evidence_auto_pauses_active_gate() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        crate::shadow_backtest::ensure_table(&conn).unwrap();
        conn.execute(
            "UPDATE loss_signatures SET status='active', enabled=1 WHERE code='S1'",
            [],
        )
        .unwrap();
        for ts in 1..=20 {
            conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(?1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
                 8.0,8,'loss',-2.0,1.0,3.0,1.5,'1h_tp2.50_sl2.00',2)",
                [ts],
            )
            .unwrap();
        }
        for ts in 100..150 {
            conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(?1,'2026-12-01','BTCUSDT','long','candidate','[]',\
                 8.0,8,'loss',-2.0,1.0,3.0,1.5,'1h_tp2.50_sl2.00',2)",
                [ts],
            )
            .unwrap();
        }
        refresh_evidence_from_shadow(&conn).unwrap();
        let (status, enabled): (String, i64) = conn
            .query_row(
                "SELECT status,enabled FROM loss_signatures WHERE code='S1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "stale", "退化证据必须自动停用 active 规则");
        assert_eq!(enabled, 0);
    }

    #[test]
    fn shadow_evidence_dedups_one_signal_across_parameters() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        crate::shadow_backtest::ensure_table(&conn).unwrap();
        for (leverage, stop, outcome) in [
            (5.0, "1.60", "loss"),
            (8.0, "1.60", "win"),
            (8.0, "2.00", "win"),
        ] {
            conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
                 ?1,8,?2,0.0,1.0,3.0,1.5,?3,2)",
                params![leverage, outcome, format!("1h_tp2.50_sl{stop}")],
            )
            .unwrap();
        }
        let (n, losses) = shadow_signature_stats(&conn, "S1");
        assert_eq!(n, 1, "同一信号只能计一次");
        assert_eq!(losses, 0, "canonical 应优先 sl2.00 + 8x 的 win");
    }

    #[test]
    fn gate_hits_are_written_with_phase_and_values() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
        let hits = evaluate_library_values(
            &[signature("S1", "atr_pct", OPERATOR_LT, 1.47)],
            &LossSignatureOverride::default(),
            &sample,
        );
        assert_eq!(hits.len(), 1);
        record_hits(
            &conn,
            None,
            "BTCUSDT",
            "long",
            "gate",
            "test-decision",
            &hits,
        )
        .unwrap();
        let (code, phase, value, threshold): (String, String, f64, f64) = conn
            .query_row(
                "SELECT code,phase,actual_value,threshold FROM loss_signature_hits LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(code, "S1");
        assert_eq!(phase, "gate");
        assert_eq!(value, 1.0);
        assert_eq!(threshold, 1.47);
    }

    #[test]
    fn repeated_hits_for_same_decision_are_ignored() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
        let hits = evaluate_library_values(
            &[signature("S1", "atr_pct", OPERATOR_LT, 1.47)],
            &LossSignatureOverride::default(),
            &sample,
        );
        record_hits(&conn, None, "BTCUSDT", "long", "gate", "d1", &hits).unwrap();
        record_hits(&conn, None, "BTCUSDT", "long", "gate", "d1", &hits).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM loss_signature_hits", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "同一 decision_id 只应记一次");
        record_hits(&conn, None, "BTCUSDT", "long", "gate", "d2", &hits).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM loss_signature_hits", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2, "不同 decision_id 应分别计数");
    }
}
