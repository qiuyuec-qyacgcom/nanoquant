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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RuleKind {
    AtrPctMin,
    EdgeBpsMin,
    ChaseDistanceMin,
    TrendAgreementMin,
    SpreadBpsMax,
    VolumeShockMin,
    VolRatioMin,
}

pub(crate) const RULE_KINDS: &[RuleKind] = &[
    RuleKind::AtrPctMin,
    RuleKind::EdgeBpsMin,
    RuleKind::ChaseDistanceMin,
    RuleKind::TrendAgreementMin,
    RuleKind::SpreadBpsMax,
    RuleKind::VolumeShockMin,
    RuleKind::VolRatioMin,
];

impl RuleKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AtrPctMin => "atr_pct_min",
            Self::EdgeBpsMin => "edge_bps_min",
            Self::ChaseDistanceMin => "chase_distance_min",
            Self::TrendAgreementMin => "trend_agreement_min",
            Self::SpreadBpsMax => "spread_bps_max",
            Self::VolumeShockMin => "volume_shock_min",
            Self::VolRatioMin => "vol_ratio_min",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        RULE_KINDS
            .iter()
            .copied()
            .find(|kind| kind.as_str() == text.trim())
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::AtrPctMin => "入场波动不足（止盈不可达）",
            Self::EdgeBpsMin => "信号边际过薄",
            Self::ChaseDistanceMin => "追价（贴区间不利端）",
            Self::TrendAgreementMin => "逆势进场",
            Self::SpreadBpsMax => "流动性差",
            Self::VolumeShockMin => "缩量进场",
            Self::VolRatioMin => "量能不足",
        }
    }

    /// 命中方向：`Above` 表示实际值高于阈值即命中；`Below` 反之。
    pub(crate) fn above(self) -> bool {
        matches!(
            self,
            Self::EdgeBpsMin
                | Self::ChaseDistanceMin
                | Self::TrendAgreementMin
                | Self::VolumeShockMin
                | Self::VolRatioMin
        )
    }

    pub(crate) fn op(self) -> &'static str {
        if self.above() {
            ">"
        } else {
            "<"
        }
    }

    pub(crate) fn hits(self, value: f64, threshold: f64) -> bool {
        if !value.is_finite() || !threshold.is_finite() {
            return false;
        }
        if self.above() {
            value > threshold
        } else {
            value < threshold
        }
    }

    pub(crate) fn override_key(self) -> &'static str {
        match self {
            Self::AtrPctMin => "atr_pct_min",
            Self::EdgeBpsMin => "expected_edge_bps_max",
            Self::ChaseDistanceMin => "chase_distance_pct_max",
            Self::TrendAgreementMin => "trend_consistency_max",
            Self::SpreadBpsMax => "spread_bps_min",
            Self::VolumeShockMin => "volume_impact_max",
            Self::VolRatioMin => "vol_ratio_max",
        }
    }

    pub(crate) fn toggle_key(self) -> &'static str {
        match self {
            Self::AtrPctMin => "check_atr_pct",
            Self::EdgeBpsMin => "check_expected_edge",
            Self::ChaseDistanceMin => "check_chase_distance",
            Self::TrendAgreementMin => "check_trend_consistency",
            Self::SpreadBpsMax => "check_spread",
            Self::VolumeShockMin => "check_volume_impact",
            Self::VolRatioMin => "check_vol_ratio",
        }
    }

    /// 判据可读取的字段名别名：第一个是门禁同源字段，其余兼容 AI 归因输出。
    pub(crate) fn input_keys(self) -> &'static [&'static str] {
        match self {
            Self::AtrPctMin => &["atr_pct"],
            Self::EdgeBpsMin => &["expected_edge_bps", "edge_bps"],
            Self::ChaseDistanceMin => &["chase_distance_pct", "chase_distance"],
            Self::TrendAgreementMin => &["trend_consistency", "trend_agreement"],
            Self::SpreadBpsMax => &["spread_bps"],
            Self::VolumeShockMin => &["volume_impact", "volume_shock"],
            Self::VolRatioMin => &["vol_ratio"],
        }
    }

    pub(crate) fn default_threshold(self) -> f64 {
        match self {
            Self::AtrPctMin => 1.47,
            Self::EdgeBpsMin => 56.0,
            Self::ChaseDistanceMin => 0.73,
            Self::TrendAgreementMin => 0.42,
            Self::SpreadBpsMax => 6.36,
            Self::VolumeShockMin => 0.72,
            Self::VolRatioMin => 1.02,
        }
    }

    pub(crate) fn unit(self) -> &'static str {
        match self {
            Self::AtrPctMin | Self::ChaseDistanceMin => "pct",
            Self::EdgeBpsMin | Self::SpreadBpsMax => "bps",
            Self::TrendAgreementMin
            | Self::VolumeShockMin
            | Self::VolRatioMin => "ratio",
        }
    }

    pub(crate) fn category(self) -> &'static str {
        match self {
            Self::AtrPctMin => "volatility",
            Self::EdgeBpsMin => "edge",
            Self::ChaseDistanceMin => "position",
            Self::TrendAgreementMin => "trend",
            Self::SpreadBpsMax => "liquidity",
            Self::VolumeShockMin | Self::VolRatioMin => "volume",
        }
    }

    pub(crate) fn value_from_map(self, values: &BTreeMap<String, f64>) -> Option<f64> {
        self.input_keys()
            .iter()
            .find_map(|key| values.get(*key).copied())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LossSignature {
    pub id: i64,
    pub code: String,
    pub name: String,
    pub category: String,
    pub rule_kind: RuleKind,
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
    let rule_raw: String = row.get(4)?;
    let rule_kind = RuleKind::parse(&rule_raw).unwrap_or(RuleKind::AtrPctMin);
    let evidence_raw: String = row.get(8)?;
    Ok(LossSignature {
        id: row.get(0)?,
        code: row.get(1)?,
        name: row.get(2)?,
        category: row.get(3)?,
        rule_kind,
        threshold: row.get(5)?,
        unit: row.get(6)?,
        description: row.get(7)?,
        evidence: serde_json::from_str(&evidence_raw).unwrap_or(Value::Null),
        status: row.get(9)?,
        enabled: row.get::<_, i64>(10)? != 0,
        version: row.get(11)?,
        source: row.get(12)?,
    })
}

const SIGNATURE_COLUMNS: &str = "id,code,name,category,rule_kind,threshold,unit,description,\
     evidence_json,status,enabled,version,source";

pub(crate) fn ensure_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS loss_signatures(\
         id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, name TEXT NOT NULL, \
         category TEXT NOT NULL, rule_kind TEXT NOT NULL, threshold REAL NOT NULL, \
         unit TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '', \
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
         rule_kind TEXT NOT NULL, threshold REAL NOT NULL, source_observation_ids TEXT NOT NULL DEFAULT '[]', \
         sample_n INTEGER NOT NULL DEFAULT 0, loss_rate REAL NOT NULL DEFAULT 0, \
         status TEXT NOT NULL DEFAULT 'pending', reviewed_at INTEGER, reviewer TEXT NOT NULL DEFAULT '', \
         note TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_loss_signature_candidates_status ON loss_signature_candidates(status, ts);",
    )
    .map_err(|error| format!("建表 loss_signatures 失败: {error}"))?;
    seed(conn)
}

/// 7 条种子来自 1209 条被拒样本取证；`INSERT OR IGNORE` 保证幂等。
pub(crate) fn seed(conn: &Connection) -> Result<(), String> {
    let now = crate::now();
    let seeds: [(RuleKind, &str, f64, f64, f64, i64, &str); 7] = [
        (RuleKind::AtrPctMin, "S1", 1.47, 83.3, 38.8, 72, "ATR 不高于 1.47% 的子样本，TP距/ATR 为 1.88 倍、触TP 仅 10%、触SL 50%"),
        (RuleKind::EdgeBpsMin, "S2", 56.0, 67.4, 22.9, 86, "expected_edge_bps 高于 56 的样本边际过薄"),
        (RuleKind::ChaseDistanceMin, "S3", 0.73, 58.6, 14.1, 70, "离 24h 不利端距离超过 0.73% 的追价样本"),
        (RuleKind::TrendAgreementMin, "S4", 0.42, 57.8, 13.3, 83, "近 12 根 bar 同向占比高于 0.42 的逆势样本"),
        (RuleKind::SpreadBpsMax, "S5", 6.36, 52.9, 8.3, 70, "spread_bps 低于 6.36 的流动性差样本"),
        (RuleKind::VolumeShockMin, "S6", 0.72, 51.0, 6.5, 104, "入场 bar 量与前 20 根中位量之比高于 0.72 的缩量样本"),
        (RuleKind::VolRatioMin, "S7", 1.02, 49.3, 4.8, 71, "审计自带 vol_ratio 高于 1.02 的量能不足样本"),
    ];
    for (kind, code, threshold, loss_rate, lift_pp, n, description) in seeds {
        let evidence = json!({
            "n": n,
            "loss_rate": loss_rate,
            "lift_pp": lift_pp,
            "updated_at": now,
        });
        conn.execute(
            "INSERT OR IGNORE INTO loss_signatures(code,name,category,rule_kind,threshold,unit,\
             description,evidence_json,status,enabled,version,source,created_at,updated_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'active',1,1,?9,?10,?10)",
            params![
                code,
                kind.title(),
                kind.category(),
                kind.as_str(),
                threshold,
                kind.unit(),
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
    thresholds: HashMap<RuleKind, f64>,
    disabled: HashSet<RuleKind>,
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
        for kind in RULE_KINDS {
            if let Some(value) = raw
                .get(kind.override_key())
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
            {
                config.thresholds.insert(*kind, value);
            }
            let disabled = match raw.get(kind.toggle_key()) {
                Some(Value::Bool(value)) => !*value,
                Some(Value::Number(number)) => number.as_f64().is_some_and(|v| v == 0.0),
                _ => false,
            };
            if disabled {
                config.disabled.insert(*kind);
            }
        }
        config
    }

    /// 覆盖层只允许放宽：Above 取更大阈值，Below 取更小阈值；不允许收紧。
    pub(crate) fn effective_threshold(&self, signature: &LossSignature) -> Option<f64> {
        if !self.enabled || self.disabled.contains(&signature.rule_kind) {
            return None;
        }
        let Some(value) = self.thresholds.get(&signature.rule_kind).copied() else {
            return Some(signature.threshold);
        };
        Some(if signature.rule_kind.above() {
            value.max(signature.threshold)
        } else {
            value.min(signature.threshold)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LossSignatureInput {
    pub atr_pct: f64,
    pub expected_edge_bps: Option<f64>,
    pub chase_distance_pct: f64,
    pub trend_consistency: f64,
    pub spread_bps: f64,
    pub volume_impact: f64,
    pub vol_ratio: f64,
}

impl LossSignatureInput {
    pub(crate) fn value_for(self, kind: RuleKind) -> Option<f64> {
        match kind {
            RuleKind::AtrPctMin => Some(self.atr_pct),
            RuleKind::EdgeBpsMin => self.expected_edge_bps,
            RuleKind::ChaseDistanceMin => Some(self.chase_distance_pct),
            RuleKind::TrendAgreementMin => Some(self.trend_consistency),
            RuleKind::SpreadBpsMax => Some(self.spread_bps),
            RuleKind::VolumeShockMin => Some(self.volume_impact),
            RuleKind::VolRatioMin => Some(self.vol_ratio),
        }
    }

    pub(crate) fn from_value_map(values: &BTreeMap<String, f64>) -> Self {
        let mut input = Self {
            atr_pct: 0.0,
            expected_edge_bps: None,
            chase_distance_pct: 0.0,
            trend_consistency: 0.0,
            spread_bps: 0.0,
            volume_impact: 0.0,
            vol_ratio: 0.0,
        };
        for kind in RULE_KINDS {
            let Some(value) = kind.value_from_map(values) else {
                continue;
            };
            match kind {
                RuleKind::AtrPctMin => input.atr_pct = value,
                RuleKind::EdgeBpsMin => input.expected_edge_bps = Some(value),
                RuleKind::ChaseDistanceMin => input.chase_distance_pct = value,
                RuleKind::TrendAgreementMin => input.trend_consistency = value,
                RuleKind::SpreadBpsMax => input.spread_bps = value,
                RuleKind::VolumeShockMin => input.volume_impact = value,
                RuleKind::VolRatioMin => input.vol_ratio = value,
            }
        }
        input
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LossSignatureHit {
    pub code: String,
    pub name: String,
    pub rule_kind: RuleKind,
    pub value: f64,
    pub threshold: f64,
}

impl LossSignatureHit {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "name": self.name,
            "rule_kind": self.rule_kind.as_str(),
            "value": self.value,
            "threshold": self.threshold,
            "op": self.rule_kind.op(),
        })
    }

    pub(crate) fn describe(&self) -> String {
        format!(
            "{} {}（{} {} {:.4}，阈值 {:.4}）",
            self.code,
            self.name,
            self.rule_kind.as_str(),
            self.rule_kind.op(),
            self.value,
            self.threshold
        )
    }
}

pub(crate) fn evaluate_library(
    signatures: &[LossSignature],
    overrides: &LossSignatureOverride,
    input: LossSignatureInput,
) -> Vec<LossSignatureHit> {
    let mut hits = Vec::new();
    for signature in signatures {
        if signature.status != "active" || !signature.enabled {
            continue;
        }
        let Some(threshold) = overrides.effective_threshold(signature) else {
            continue;
        };
        let Some(value) = input.value_for(signature.rule_kind) else {
            continue;
        };
        if signature.rule_kind.hits(value, threshold) {
            hits.push(LossSignatureHit {
                code: signature.code.clone(),
                name: signature.name.clone(),
                rule_kind: signature.rule_kind,
                value,
                threshold,
            });
        }
    }
    hits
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
        let Some(value) = signature.rule_kind.value_from_map(values) else {
            continue;
        };
        if signature.rule_kind.hits(value, threshold) {
            hits.push(LossSignatureHit {
                code: signature.code.clone(),
                name: signature.name.clone(),
                rule_kind: signature.rule_kind,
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

fn parse_entry_features(features: &Value) -> BTreeMap<String, f64> {
    let source = features
        .get("entry_snapshot")
        .filter(|value| value.is_object())
        .unwrap_or(features);
    let mut out = BTreeMap::new();
    if let Some(object) = source.as_object() {
        for (key, value) in object {
            if let Some(number) = value.as_f64().filter(|number| number.is_finite()) {
                out.insert(key.clone(), number);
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
                "rule_kind": signature.rule_kind.as_str(),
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
        "instruction": "只提取可量化特征，输出 JSON: {\"features\":[{\"key\":\"atr_pct\",\"value\":1.2,\"note\":\"一句话\"}],\"summary\":\"中文结论\",\"existing\":[\"S1\"]}。不得建议放宽风控、加杠杆或修改止损。",
    });
    let start = std::time::Instant::now();
    let ai = ai_observe(state, &context).await;
    let latency = start.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let (features, summary, ai_matched, model, error) = match ai {
        Ok(value) => (value.0, value.1, value.2, value.3, String::new()),
        Err(error) => (BTreeMap::new(), String::new(), Vec::new(), String::new(), error),
    };
    let ai_values: Value = features
        .iter()
        .map(|(key, (value, note))| json!({"key": key, "value": value, "note": note}))
        .collect::<Vec<_>>()
        .into();
    let feature_values: BTreeMap<String, f64> = features
        .iter()
        .map(|(key, (value, _))| (key.clone(), *value))
        .collect();
    let engine_hits = evaluate_library_values(
        &active,
        &LossSignatureOverride::default(),
        &feature_values,
    );
    let engine_codes: Vec<String> = engine_hits.iter().map(|hit| hit.code.clone()).collect();
    let mut engine_set: HashSet<String> = engine_codes.iter().cloned().collect();
    let ai_set: HashSet<String> = ai_matched.iter().cloned().collect();
    let disagreement = engine_set != ai_set;
    let known_new = RULE_KINDS.iter().any(|kind| {
        kind.value_from_map(&feature_values).is_some()
            && !active.iter().any(|signature| signature.rule_kind == *kind)
    });
    let verdict = if !engine_set.is_empty() {
        "same"
    } else if known_new || features.keys().any(|key| {
        !RULE_KINDS
            .iter()
            .any(|kind| kind.input_keys().contains(&key.as_str()))
    }) {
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
        BTreeMap<String, (f64, String)>,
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
            features.insert(key.to_string(), (value, note));
        }
    }
    let summary = data.get("summary").and_then(Value::as_str).unwrap_or("").to_string();
    let existing = json_keys(&json!(data.get("existing").cloned().unwrap_or(Value::Null)));
    Ok((features, summary, existing, outcome.model))
}

fn seed_candidates(
    conn: &Connection,
    observation_id: i64,
    features: &BTreeMap<String, (f64, String)>,
    active: &[LossSignature],
    config: ObservationConfig,
) -> Result<(), String> {
    let values: BTreeMap<String, f64> = features
        .iter()
        .map(|(key, (value, _))| (key.clone(), *value))
        .collect();
    for kind in RULE_KINDS {
        if active.iter().any(|signature| signature.rule_kind == *kind) {
            continue;
        }
        let Some(value) = kind.value_from_map(&values) else {
            continue;
        };
        let existing: Option<(i64, String, i64)> = conn
            .query_row(
                "SELECT id,code,sample_n FROM loss_signature_candidates \
                 WHERE rule_kind=?1 AND status='pending' ORDER BY id LIMIT 1",
                [kind.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let now = crate::now();
        if let Some((id, _code, sample_n)) = existing {
            let sample_n = sample_n.saturating_add(1);
            if sample_n >= config.min_evidence_n {
                conn.execute(
                    "UPDATE loss_signature_candidates SET sample_n=?1, threshold=?2, \
                     source_observation_ids=json_insert(COALESCE(source_observation_ids,'[]'),'$[#]',?3), \
                     note=?4 WHERE id=?5",
                    params![
                        sample_n,
                        value,
                        observation_id,
                        format!("累计 {sample_n} 条亏损样本，达到最少证据门槛，待人工确认"),
                        id
                    ],
                )
                .map_err(|error| error.to_string())?;
            } else {
                conn.execute(
                    "UPDATE loss_signature_candidates SET sample_n=?1, threshold=?2, \
                     source_observation_ids=json_insert(COALESCE(source_observation_ids,'[]'),'$[#]',?3) \
                     WHERE id=?4",
                    params![sample_n, value, observation_id, id],
                )
                .map_err(|error| error.to_string())?;
            }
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
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,threshold,\
             source_observation_ids,sample_n,loss_rate,status,note,created_at) \
             VALUES(?1,?2,?3,?4,?5,json_array(?6),1,100.0,'pending',?7,?1)",
            params![
                now,
                format!("S{next}"),
                kind.title(),
                kind.as_str(),
                value,
                observation_id,
                if config.min_evidence_n <= 1 {
                    "达到最少证据门槛，待人工确认"
                } else {
                    "AI 归因提取的新特征，待人工确认并积累证据"
                }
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

    fn input() -> LossSignatureInput {
        LossSignatureInput {
            atr_pct: 2.0,
            expected_edge_bps: Some(20.0),
            chase_distance_pct: 0.2,
            trend_consistency: 0.2,
            spread_bps: 10.0,
            volume_impact: 0.5,
            vol_ratio: 0.9,
        }
    }

    fn signature(code: &str, kind: RuleKind, threshold: f64) -> LossSignature {
        LossSignature {
            id: 1,
            code: code.to_string(),
            name: kind.title().to_string(),
            category: kind.category().to_string(),
            rule_kind: kind,
            threshold,
            unit: kind.unit().to_string(),
            description: String::new(),
            evidence: json!({}),
            status: "active".to_string(),
            enabled: true,
            version: 1,
            source: SEED_SOURCE.to_string(),
        }
    }

    #[test]
    fn clean_candidate_passes_all_seeded_signatures() {
        let signatures: Vec<_> = RULE_KINDS
            .iter()
            .map(|kind| signature("S1", *kind, kind.default_threshold()))
            .collect();
        assert!(evaluate_library(
            &signatures,
            &LossSignatureOverride::default(),
            input()
        )
        .is_empty());
    }

    #[test]
    fn each_rule_kind_hits_in_its_documented_direction() {
        let low_atr = LossSignatureInput {
            atr_pct: 1.0,
            ..input()
        };
        assert!(!evaluate_library(
            &[signature("S1", RuleKind::AtrPctMin, 1.47)],
            &LossSignatureOverride::default(),
            low_atr
        )
        .is_empty());
        let chase = LossSignatureInput {
            chase_distance_pct: 1.0,
            ..input()
        };
        assert!(!evaluate_library(
            &[signature("S3", RuleKind::ChaseDistanceMin, 0.73)],
            &LossSignatureOverride::default(),
            chase
        )
        .is_empty());
        let spread = LossSignatureInput {
            spread_bps: 2.0,
            ..input()
        };
        assert!(!evaluate_library(
            &[signature("S5", RuleKind::SpreadBpsMax, 6.36)],
            &LossSignatureOverride::default(),
            spread
        )
        .is_empty());
    }

    #[test]
    fn override_can_only_loosen_or_disable() {
        let atr = signature("S1", RuleKind::AtrPctMin, 1.47);
        let mut override_cfg = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"atr_pct_min": 0.5}
        }));
        let value = override_cfg.effective_threshold(&atr).unwrap();
        assert_eq!(value, 0.5, "ATR 下限阈值降低属于放宽，应允许");
        override_cfg = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"atr_pct_min": 2.0}
        }));
        assert_eq!(
            override_cfg.effective_threshold(&atr).unwrap(),
            1.47,
            "ATR 下限阈值提高属于收紧，必须回退到库值"
        );
        override_cfg = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"check_atr_pct": false}
        }));
        assert!(override_cfg.effective_threshold(&atr).is_none());
        override_cfg = LossSignatureOverride::from_strategy(&json!({
            "loss_signature": {"enabled": false}
        }));
        assert!(override_cfg.effective_threshold(&atr).is_none());
    }

    #[test]
    fn master_switch_disables_gate() {
        let mut config = LossSignatureOverride::from_strategy(&json!({}));
        config.enabled = false;
        let sig = signature("S1", RuleKind::AtrPctMin, 1.47);
        let item = LossSignatureInput {
            atr_pct: 0.0,
            ..input()
        };
        assert!(evaluate_library(&[sig], &config, item).is_empty());
    }

    #[test]
    fn all_seven_rules_can_fire_together() {
        let signatures: Vec<_> = RULE_KINDS
            .iter()
            .map(|kind| signature("S1", *kind, kind.default_threshold()))
            .collect();
        let item = LossSignatureInput {
            atr_pct: 0.5,
            expected_edge_bps: Some(80.0),
            chase_distance_pct: 1.0,
            trend_consistency: 0.8,
            spread_bps: 2.0,
            volume_impact: 1.2,
            vol_ratio: 1.5,
        };
        let hits = evaluate_library(&signatures, &LossSignatureOverride::default(), item);
        assert_eq!(hits.len(), 7);
    }

    #[test]
    fn input_map_accepts_ai_aliases() {
        let mut values = BTreeMap::new();
        values.insert("edge_bps".to_string(), 80.0);
        values.insert("volume_shock".to_string(), 1.2);
        values.insert("trend_agreement".to_string(), 0.8);
        let input = LossSignatureInput::from_value_map(&values);
        assert_eq!(input.expected_edge_bps, Some(80.0));
        assert_eq!(input.volume_impact, 1.2);
        assert_eq!(input.trend_consistency, 0.8);
    }

    #[test]
    fn seed_rows_match_forensics_and_are_active() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let all = load_all(&conn).unwrap();
        assert_eq!(all.len(), 7);
        assert!(all.iter().all(|row| row.status == "active" && row.enabled));
        let s1 = all.iter().find(|row| row.code == "S1").unwrap();
        assert_eq!(s1.rule_kind, RuleKind::AtrPctMin);
        assert_eq!(s1.threshold, 1.47);
        assert_eq!(s1.evidence["n"], 72);
        assert_eq!(s1.evidence["loss_rate"], 83.3);
        assert_eq!(s1.evidence["lift_pp"], 38.8);
        let s7 = all.iter().find(|row| row.code == "S7").unwrap();
        assert_eq!(s7.threshold, 1.02);
        assert_eq!(s7.evidence["n"], 71);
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
        let active = vec![signature("S1", RuleKind::AtrPctMin, 1.47)];
        let mut features = BTreeMap::new();
        features.insert("edge_bps".to_string(), (80.0, "边缘不足".to_string()));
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
        assert_eq!(code, "S8");
        assert_eq!(sample_n, 1);
        assert_eq!(status, "pending");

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
                .any(|row| row.code == "S8"),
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
        let hits = evaluate_library(
            &[signature("S1", RuleKind::AtrPctMin, 1.47)],
            &LossSignatureOverride::default(),
            LossSignatureInput {
                atr_pct: 1.0,
                ..input()
            },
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