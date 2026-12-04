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
    })
}

const SIGNATURE_COLUMNS: &str = "id,code,name,category,rule_kind,operator,threshold,unit,description,\
     evidence_json,status,enabled,version,source";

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
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition};"))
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
         source TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_loss_signatures_status ON loss_signatures(status, enabled); \
         CREATE TABLE IF NOT EXISTS loss_signature_hits(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_id INTEGER, symbol TEXT NOT NULL, \
         direction TEXT NOT NULL, phase TEXT NOT NULL, code TEXT NOT NULL, \
         actual_value REAL NOT NULL, threshold REAL NOT NULL, created_at INTEGER NOT NULL); \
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
    ensure_column(conn, "loss_signatures", "operator", "TEXT NOT NULL DEFAULT 'gt'")?;
    ensure_column(
        conn,
        "loss_signature_candidates",
        "operator",
        "TEXT NOT NULL DEFAULT 'gt'",
    )?;
    migrate_legacy_feature_keys(conn)?;
    seed(conn)?;
    migrate_seed_rows_v2(conn)?;
    remove_seed_s7_v3(conn)
}

/// 种子只是初始库数据，后续新增/删除特征不需要改代码。
fn seed_rows() -> [(&'static str, &'static str, &'static str, &'static str, &'static str, &'static str, f64, f64, f64, i64, &'static str); 6] {
    [
        ("S1", "入场波动不足", "atr_pct", OPERATOR_LT, "volatility", "pct", 1.47, 83.3, 38.8, 72, "ATR 低于 1.47% 的低波动样本历史亏损率 83.3%；阈值需按当前 ATR 周期重标"),
        ("S2", "信号边际过薄", "expected_edge_bps", OPERATOR_LT, "edge", "bps", 56.0, 67.4, 22.9, 86, "expected_edge_bps 不高于 56 的样本亏损率 67.4%"),
        ("S3", "追价（贴区间不利端）", "chase_distance_pct", OPERATOR_LT, "position", "pct", 0.73, 58.6, 14.1, 70, "离 24h 不利端距离不高于 0.73% 的追价样本；待生产口径重新标定"),
        ("S4", "逆势进场", "trend_consistency", OPERATOR_LT, "trend", "ratio", 0.42, 57.8, 13.3, 83, "近 12 根 bar 同向占比不高于 0.42 的逆势样本亏损率 57.8%"),
        ("S5", "流动性差", "spread_bps", OPERATOR_GT, "liquidity", "bps", 6.36, 52.9, 8.3, 70, "spread_bps 不低于 6.36；三种 TP/SL 结构下复算为负提升，转 active 前必须重标"),
        ("S6", "缩量进场", "volume_impact", OPERATOR_LT, "volume", "ratio", 0.72, 51.0, 6.5, 104, "入场 bar 量能冲击不高于 0.72 的缩量样本亏损率 51.0%"),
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
    for (code, _name, feature_key, operator, _category, _unit, threshold, _loss, _lift, _n, description) in
        seed_rows()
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
    for (code, name, feature_key, operator, category, unit, threshold, loss_rate, lift_pp, n, description) in seed_rows() {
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

pub(crate) fn evaluate_library_values(
    signatures: &[LossSignature],
    overrides: &LossSignatureOverride,
    values: &BTreeMap<String, f64>,
) -> Vec<LossSignatureHit> {
    let mut hits = Vec::new();
    for signature in signatures {
        if signature.status != "active" || !signature.enabled {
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
    hits: &[LossSignatureHit],
) -> Result<(), String> {
    if hits.is_empty() {
        return Ok(());
    }
    let now = crate::now();
    for hit in hits {
        conn.execute(
            "INSERT INTO loss_signature_hits(ts,trade_id,symbol,direction,phase,code,\
             actual_value,threshold,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?1)",
            params![
                now,
                trade_id,
                symbol,
                direction,
                phase,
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
        .query_row("SELECT value FROM app_settings WHERE key='loss_signature'", [], |row| {
            row.get(0)
        })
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
        let trade: Option<(String, String, f64, String, String, i64)> = conn
            .query_row(
                "SELECT symbol,side,pnl,exit_reason,features,closed_at FROM trades WHERE id=?1",
                [trade_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        row.get(5)?,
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
        "entry": entry_values,
        "library": library,
        "instruction": "只提取最多 3 个可量化特征，优先复用 library 已有的 feature_key 和 entry 中存在的字段；输出 JSON: {\"features\":[{\"key\":\"<特征键>\",\"value\":1.2,\"operator\":\"gt|lt\",\"note\":\"一句话\"}],\"summary\":\"中文结论\",\"existing\":[\"库内命中的条目 code\"]}。不得提出无法从 entry 计算的指标；不得建议放宽风控、加杠杆或修改止损。",
    });
    let measurable: HashSet<String> = match context.get("entry").and_then(Value::as_object) {
        Some(entry) => entry.keys().cloned().collect(),
        None => HashSet::new(),
    };
    let start = std::time::Instant::now();
    let ai = ai_observe(state, &context).await;
    let latency = start.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let (features, summary, ai_matched, model, error) = match ai {
        Ok(value) => (value.0, value.1, value.2, value.3, String::new()),
        Err(error) => (BTreeMap::new(), String::new(), Vec::new(), String::new(), error),
    };
    // AI 可能返回同义键或无法回测的键；只保留 entry 里可计算、或库内已经使用的特征键。
    let features: BTreeMap<String, (f64, String, String)> = features
        .into_iter()
        .filter(|(key, _)| measurable.contains(key) || active.iter().any(|s| s.feature_key == *key))
        .collect();
    let ai_values: Value = features
        .iter()
        .map(|(key, (value, note, operator))| {
            json!({"key": key, "value": value, "operator": operator, "note": note})
        })
        .collect::<Vec<_>>()
        .into();
    let feature_values: BTreeMap<String, f64> = features
        .iter()
        .map(|(key, (value, _, _))| (key.clone(), *value))
        .collect();
    let engine_hits = evaluate_library_values(
        &active,
        &LossSignatureOverride::default(),
        &feature_values,
    );
    let engine_codes: Vec<String> = engine_hits.iter().map(|hit| hit.code.clone()).collect();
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
        conn.query_row("SELECT value FROM app_settings WHERE key='evolution'", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|cfg| cfg.get("model_id").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "auto".to_string())
    };
    let (cfg, chain) = provider_chain_for_model(state, &selected);
    if chain.is_empty() {
        return Err("未配置可用的 AI 模型".to_string());
    }
    let messages = vec![
        ChatMessage::new("system", "你是交易亏损归因助手。只输出 JSON，不生成规则、不建议放宽风控。"),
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
            let note = item.get("note").and_then(Value::as_str).unwrap_or("").to_string();
            let operator = item
                .get("operator")
                .and_then(Value::as_str)
                .and_then(normalize_operator)
                .unwrap_or(OPERATOR_GT)
                .to_string();
            features.insert(key.to_string(), (value, note, operator));
        }
    }
    let summary = data.get("summary").and_then(Value::as_str).unwrap_or("").to_string();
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
        if active
            .iter()
            .any(|signature| signature.feature_key == *key)
        {
            continue;
        }
        let existing: Option<(i64, String, i64, String)> = conn
            .query_row(
                "SELECT id,code,sample_n,status FROM loss_signature_candidates \
                 WHERE rule_kind=?1 AND status IN ('watching','pending') ORDER BY id LIMIT 1",
                [key.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let now = crate::now();
        if let Some((id, _code, sample_n, _status)) = existing {
            let sample_n = sample_n.saturating_add(1);
            let next_status = if sample_n >= config.min_evidence_n {
                "pending"
            } else {
                "watching"
            };
            let note = if next_status == "pending" {
                format!("累计 {sample_n} 条亏损样本，达到最少证据门槛，待人工确认")
            } else {
                format!("观察中：累计 {sample_n}/{} 条亏损样本", config.min_evidence_n)
            };
            conn.execute(
                "UPDATE loss_signature_candidates SET sample_n=?1, threshold=?2, operator=?3, \
                 source_observation_ids=json_insert(COALESCE(source_observation_ids,'[]'),'$[#]',?4), \
                 status=?5, note=?6 WHERE id=?7",
                params![sample_n, value, operator, observation_id, next_status, note, id],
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
        let initial_status = if config.min_evidence_n <= 1 { "pending" } else { "watching" };
        let initial_note = if initial_status == "pending" {
            "达到最少证据门槛，待人工确认"
        } else {
            "观察中：首条亏损样本，等待重复出现"
        };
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

/// 影子回测每日刷新：用 `shadow_records.gate_hits` 计算命中组与未命中组的
/// 样本外亏损率差；只写 evidence_json/stale 提示，不自动改状态或阈值。
pub(crate) fn refresh_evidence_from_shadow(conn: &Connection) -> Result<(), String> {
    let signatures = load_active(conn)?;
    for signature in signatures {
        let pattern = format!("%\"code\":\"{}\"%", signature.code);
        let (hit_n, hit_losses): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(outcome='loss'),0) FROM shadow_records \
                 WHERE gate_hits LIKE ?1",
                [&pattern],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((0, 0));
        let (other_n, other_losses): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(outcome='loss'),0) FROM shadow_records \
                 WHERE gate_hits NOT LIKE ?1",
                [&pattern],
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
                    "updated_at": crate::now(),
                }),
            );
            object.insert(
                "stale".to_string(),
                json!(other_n >= 20 && lift < 3.0),
            );
        }
        conn.execute(
            "UPDATE loss_signatures SET evidence_json=?1, updated_at=?2 WHERE id=?3",
            params![evidence.to_string(), crate::now(), signature.id],
        )
        .map_err(|error| format!("刷新败率签名证据失败: {error}"))?;
    }
    Ok(())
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
        }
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
        let hits = evaluate_library_values(
            &signatures,
            &LossSignatureOverride::default(),
            &values(),
        );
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
        assert!(evaluate_library_values(
            &[below],
            &LossSignatureOverride::default(),
            &sample
        )
        .is_empty());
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
        let hits = evaluate_library_values(
            &signatures,
            &LossSignatureOverride::default(),
            &extreme,
        );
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
            all.iter().all(|row| row.status == "pending" && !row.enabled),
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
        let samples: Vec<Value> = serde_json::from_str(include_str!(
            "../tests/fixtures/opened_samples.json"
        ))
        .unwrap();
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
            let hits = evaluate_library_values(
                &signatures,
                &LossSignatureOverride::default(),
                &values,
            );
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
        let mut features = BTreeMap::new();
        features.insert(
            "novel_metric".to_string(),
            (80.0, "边缘不足".to_string(), OPERATOR_GT.to_string()),
        );
        let config = ObservationConfig {
            enabled: true,
            daily_budget: 20,
            min_evidence_n: 2,
            cooldown_hours: 24,
        };
        seed_candidates(&conn, 1, &features, &active, config).unwrap();
        let (code, sample_n, status): (String, i64, String) = conn
            .query_row(
                "SELECT code,sample_n,status FROM loss_signature_candidates LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(code, "S7");
        assert_eq!(sample_n, 1);
        assert_eq!(status, "watching", "首条证据只能进入观察区，不能直接待审");

        seed_candidates(&conn, 2, &features, &active, config).unwrap();
        let (sample_n, status, ids, note): (i64, String, String, String) = conn
            .query_row(
                "SELECT sample_n,status,source_observation_ids,note \
                 FROM loss_signature_candidates LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(sample_n, 2);
        assert_eq!(status, "pending", "证据累积也不能自动激活");
        let ids: Value = serde_json::from_str(&ids).unwrap();
        assert_eq!(ids, json!([1, 2]));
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
    fn shadow_refresh_updates_evidence_without_changing_status() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        crate::shadow_backtest::ensure_table(&conn).unwrap();
        conn.execute(
            "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(1,'2026-12-01','BTCUSDT','long','test','[{\"code\":\"S1\"}]',\
             3.0,8,'loss',-2.0,1.0,3.0,1.5)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(2,'2026-12-01','BTCUSDT','long','test','[]',\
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
        record_hits(&conn, None, "BTCUSDT", "long", "gate", &hits).unwrap();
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
}
