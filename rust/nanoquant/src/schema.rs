use std::collections::HashSet;

use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub created_tables: Vec<String>,
    pub added_columns: Vec<String>,
    pub added_indexes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    tables: Vec<TableSpec>,
}

#[derive(Debug, Deserialize)]
struct TableSpec {
    name: String,
    sql: String,
    columns: Vec<ColumnSpec>,
    indexes: Vec<IndexSpec>,
}

#[derive(Debug, Deserialize)]
struct ColumnSpec {
    name: String,
    #[serde(rename = "type")]
    column_type: String,
    /// 补列时用于还原约束：`NOT NULL` 必须在有默认值时才能加（SQLite 不允许给已有行补无默认的非空列）。
    #[serde(default)]
    notnull: bool,
    #[serde(default, rename = "default")]
    default_value: Option<String>,
    #[cfg(test)]
    #[serde(default)]
    pk: bool,
}

#[derive(Debug, Deserialize)]
struct IndexSpec {
    name: String,
    #[serde(default)]
    unique: bool,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    columns: Vec<IndexColumn>,
}

#[derive(Debug, Deserialize)]
struct IndexColumn {
    name: Option<String>,
}

const SNAPSHOT_JSON: &str = include_str!("schema_baseline.json");

pub fn migrate(conn: &Connection) -> Result<MigrationReport, String> {
    let snapshot: Snapshot =
        serde_json::from_str(SNAPSHOT_JSON).map_err(|e| format!("schema 快照无法解析: {e}"))?;
    let mut report = MigrationReport::default();
    conn.execute_batch("PRAGMA foreign_keys=OFF;")
        .map_err(|e| format!("关闭外键检查失败: {e}"))?;
    // 旧 RSS 资讯模块已移除；旧表与历史数据不再保留。
    conn.execute_batch("DROP TABLE IF EXISTS news_items;")
        .map_err(|e| format!("删除旧资讯表失败: {e}"))?;
    migrate_bps_columns(conn)?;
    if table_exists(conn, "app_settings")? {
        migrate_settings_bps(conn)?;
    }
    let outcome = (|| -> Result<(), String> {
        for table in &snapshot.tables {
            if table_exists(conn, &table.name)? {
                continue;
            }
            let sql = table
                .sql
                .replacen("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS ", 1);
            conn.execute_batch(&sql)
                .map_err(|e| format!("建表 {} 失败: {e}", table.name))?;
            report.created_tables.push(table.name.clone());
        }
        for table in &snapshot.tables {
            if !table_exists(conn, &table.name)? {
                continue;
            }
            let existing = column_names(conn, &table.name)?;
            for column in &table.columns {
                if existing.contains(&column.name) {
                    continue;
                }
                // 有默认值的列按基线补成 NOT NULL DEFAULT：只补 name+type 会让老库的这列可空且无默认，
                // 与新建库行为不一致（漏写时新库报错、老库写进 NULL，之后按非 Option 读会直接失败）。
                let constraint = match (&column.default_value, column.notnull) {
                    (Some(default), true) => format!(" NOT NULL DEFAULT {default}"),
                    (Some(default), false) => format!(" DEFAULT {default}"),
                    // 无默认值的 NOT NULL 列无法给已有行补，SQLite 会拒绝，只能留成可空。
                    (None, _) => String::new(),
                };
                let sql = format!(
                    "ALTER TABLE \"{}\" ADD COLUMN \"{}\" {}{}",
                    table.name, column.name, column.column_type, constraint
                );
                conn.execute_batch(&sql)
                    .map_err(|e| format!("补列 {}.{} 失败: {e}", table.name, column.name))?;
                report
                    .added_columns
                    .push(format!("{}.{}", table.name, column.name));
            }
        }
        for table in &snapshot.tables {
            for index in &table.indexes {
                if index.name.starts_with("sqlite_autoindex_")
                    || index.origin == "u"
                    || index.origin == "pk"
                {
                    continue;
                }
                if index.columns.is_empty()
                    || index.columns.iter().any(|column| column.name.is_none())
                {
                    continue;
                }
                if index_exists(conn, &index.name)? {
                    continue;
                }
                let columns = index
                    .columns
                    .iter()
                    .map(|column| format!("\"{}\"", column.name.as_ref().unwrap()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "CREATE {}INDEX IF NOT EXISTS \"{}\" ON \"{}\" ({})",
                    if index.unique { "UNIQUE " } else { "" },
                    index.name,
                    table.name,
                    columns
                );
                conn.execute_batch(&sql)
                    .map_err(|e| format!("建索引 {} 失败: {e}", index.name))?;
                report.added_indexes.push(index.name.clone());
            }
        }
        backfill_sort_order(conn)?;
        crate::market_store::ensure_time_columns(conn)?;

        ensure_parameter_changes(conn)?;
        ensure_signal_model(conn)?;
        ensure_exit_model(conn)?;
        ensure_position_entry_fee(conn)?;
        ensure_ai_metadata(conn)?;
        ensure_ai_provider_models(conn)?;
        ensure_ai_single_provider(conn)?;
        ensure_position_context(conn)?;
        crate::loss_signature::ensure_tables(conn)?;
        crate::news::ensure_clean_data(conn)?;

        drop_legacy_default_leverage(conn)?;
        drop_legacy_removed_params(conn)?;
        crate::settings_api::cleanup_legacy_keys(conn)?;
        expire_stale_pending_orders(conn)?;
        drop_legacy_removed_schema(conn)?;
        backfill_opened_signals(conn)?;
        Ok(())
    })();
    let _ = conn.execute_batch("PRAGMA foreign_keys=ON;");
    outcome?;
    Ok(report)
}

/// 供应商下的模型快照：模型参数从供应商表迁出，支持一家供应商挂多个模型。
pub(crate) fn ensure_ai_provider_models(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ai_models(\
         id INTEGER PRIMARY KEY, provider_id INTEGER NOT NULL, model VARCHAR(128) NOT NULL, \
         temperature FLOAT NOT NULL DEFAULT 0.2, max_tokens INTEGER NOT NULL DEFAULT 3000, \
         reasoning_effort VARCHAR(16) NOT NULL DEFAULT 'auto', timeout_sec INTEGER NOT NULL DEFAULT 45, \
         created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
         UNIQUE(provider_id, model)); \
         CREATE INDEX IF NOT EXISTS ix_ai_models_provider ON ai_models(provider_id);",
    )
    .map_err(|e| format!("建表 ai_models 失败: {e}"))?;
    // 旧库每个供应商只有一个 model；启动时迁入 ai_models，保持原参数。
    conn.execute(
        "INSERT OR IGNORE INTO ai_models(provider_id, model, temperature, max_tokens, \
         reasoning_effort, timeout_sec, created_at, updated_at) \
         SELECT id, model, temperature, max_tokens, reasoning_effort, timeout_sec, created_at, updated_at \
         FROM ai_providers WHERE TRIM(model) <> ''",
        [],
    )
    .map_err(|e| format!("迁移旧供应商模型失败: {e}"))?;
    Ok(())
}

/// AI 供应商单活迁移：旧库可能同时启用多家供应商，统一只保留一家。
/// 优先保留 `ai.provider_id` 指向且仍启用的供应商，否则取优先级最高的一家。
pub(crate) fn ensure_ai_single_provider(conn: &Connection) -> Result<(), String> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM app_settings WHERE key='ai'", [], |row| {
            row.get(0)
        })
        .ok();
    let configured = raw
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value.get("provider_id").and_then(Value::as_i64))
        .unwrap_or(0);
    let selected: Option<i64> = conn
        .query_row(
            "SELECT id FROM ai_providers WHERE enabled<>0 \
             ORDER BY CASE WHEN id=?1 THEN 0 ELSE 1 END, priority ASC, id ASC LIMIT 1",
            [configured],
            |row| row.get(0),
        )
        .ok();
    let Some(selected) = selected else {
        return Ok(());
    };
    conn.execute(
        "UPDATE ai_providers SET enabled=CASE WHEN id=?1 THEN 1 ELSE 0 END",
        [selected],
    )
    .map_err(|error| format!("规范化 AI 供应商单活失败: {error}"))?;
    if configured != selected {
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.provider_id',?1) \
             WHERE key='ai' AND json_valid(value)",
            [selected],
        )
        .map_err(|error| format!("同步当前 AI 供应商失败: {error}"))?;
    }
    Ok(())
}

pub(crate) fn ensure_parameter_changes(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS parameter_changes(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, group_name TEXT NOT NULL, key TEXT NOT NULL, \
         old_value TEXT, new_value TEXT NOT NULL, reason TEXT NOT NULL, \
         decision_id INTEGER NOT NULL DEFAULT 0, mode TEXT NOT NULL, source TEXT NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_parameter_changes_ts ON parameter_changes(ts);",
    )
    .map_err(|e| format!("建表 parameter_changes 失败: {e}"))
}

/// NQ-Godkiller 数据面：全市场 universe 快照。旧库没有这张表，
/// 由这里保证幂等创建，避免升级后扫描写快照失败。
pub(crate) fn ensure_signal_model(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS universe_snapshots(\
         id INTEGER PRIMARY KEY, as_of INTEGER NOT NULL, mode TEXT NOT NULL, symbol TEXT NOT NULL, \
         trading INTEGER NOT NULL, listing_age_days INTEGER, quote_volume_24h REAL, \
         spread_pct REAL, depth_usd REAL, admitted INTEGER NOT NULL, \
         reject_reasons TEXT NOT NULL DEFAULT '[]', UNIQUE(as_of, mode, symbol)); \
         CREATE INDEX IF NOT EXISTS ix_universe_snapshots_symbol_ts ON universe_snapshots(symbol, as_of); \
         CREATE INDEX IF NOT EXISTS ix_universe_snapshots_ts ON universe_snapshots(as_of); \
         CREATE TABLE IF NOT EXISTS feature_frames(\
         id INTEGER PRIMARY KEY, as_of INTEGER NOT NULL, mode TEXT NOT NULL, frame_hash TEXT NOT NULL, \
         market TEXT NOT NULL, symbol_count INTEGER NOT NULL, \
         dropped_future_bars INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, \
         UNIQUE(as_of, mode)); \
         CREATE INDEX IF NOT EXISTS ix_feature_frames_as_of ON feature_frames(as_of); \
         CREATE TABLE IF NOT EXISTS feature_snapshots(\
         id INTEGER PRIMARY KEY, as_of INTEGER NOT NULL, mode TEXT NOT NULL, symbol TEXT NOT NULL, \
         candles_1h INTEGER NOT NULL, candles_4h INTEGER NOT NULL, candles_1d INTEGER NOT NULL, \
         features TEXT NOT NULL, frame_hash TEXT NOT NULL, created_at INTEGER NOT NULL, \
         UNIQUE(as_of, mode, symbol)); \
         CREATE INDEX IF NOT EXISTS ix_feature_snapshots_symbol_ts ON feature_snapshots(symbol, as_of); \
         CREATE TABLE IF NOT EXISTS model_versions(\
         id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, version TEXT NOT NULL, \
         source_sha256 TEXT NOT NULL, source_path TEXT NOT NULL, binary_path TEXT NOT NULL, \
         manifest_json TEXT NOT NULL, status TEXT NOT NULL, created_at INTEGER NOT NULL, \
         activated_at INTEGER, retired_at INTEGER, rollback_reason TEXT, \
         build_log TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL, \
         metrics_json TEXT NOT NULL DEFAULT '{}', UNIQUE(model_name, version)); \
         CREATE INDEX IF NOT EXISTS ix_model_versions_name_status ON model_versions(model_name, status); \
         CREATE INDEX IF NOT EXISTS ix_model_versions_status ON model_versions(status); \
         CREATE TABLE IF NOT EXISTS model_active(\
         model_name TEXT PRIMARY KEY, version_id INTEGER NOT NULL, \
         previous_version_id INTEGER, updated_at INTEGER NOT NULL); \
",
    )
    .map_err(|e| format!("建表 signal_model 数据面失败: {e}"))?;

    Ok(())
}

/// NQ-Exit decision audit table + indexes (doc section 9.5).
pub(crate) fn ensure_exit_model(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS exit_model_decisions(\
         id INTEGER PRIMARY KEY, decision_id TEXT NOT NULL UNIQUE, ts_ms INTEGER NOT NULL, \
         mode TEXT NOT NULL, position_id INTEGER NOT NULL, symbol TEXT NOT NULL, side TEXT NOT NULL, \
         model_version TEXT NOT NULL, feature_schema_hash TEXT NOT NULL, \
         price REAL NOT NULL DEFAULT 0, qty REAL NOT NULL DEFAULT 0, r_multiple REAL NOT NULL DEFAULT 0, \
         p_hold REAL NOT NULL DEFAULT 0, p_reduce REAL NOT NULL DEFAULT 0, p_close REAL NOT NULL DEFAULT 0, \
         expected_return_pct TEXT NOT NULL DEFAULT '{}', \
         return_q10 REAL NOT NULL DEFAULT 0, return_q50 REAL NOT NULL DEFAULT 0, return_q90 REAL NOT NULL DEFAULT 0, \
         mae_q90 REAL NOT NULL DEFAULT 0, tail_risk REAL NOT NULL DEFAULT 0, \
         adverse_hazard_30 REAL NOT NULL DEFAULT 0, adverse_hazard_60 REAL NOT NULL DEFAULT 0, \
         consensus REAL NOT NULL DEFAULT 0, dispersion REAL NOT NULL DEFAULT 0, \
         expert_weights TEXT NOT NULL DEFAULT '{}', meta_confidence REAL NOT NULL DEFAULT 0, \
         action TEXT NOT NULL, reduce_fraction REAL NOT NULL DEFAULT 0, \
         thresholds_json TEXT NOT NULL DEFAULT '{}', inputs_hash TEXT NOT NULL DEFAULT '', \
         inputs_json TEXT NOT NULL DEFAULT '', latency_ms REAL NOT NULL DEFAULT 0, \
         execution_status TEXT NOT NULL DEFAULT 'recorded', order_id TEXT NOT NULL DEFAULT '', \
         error TEXT NOT NULL DEFAULT ''); \
         CREATE INDEX IF NOT EXISTS ix_exit_model_decisions_ts ON exit_model_decisions(ts_ms); \
         CREATE INDEX IF NOT EXISTS ix_exit_model_decisions_symbol_ts ON exit_model_decisions(symbol, ts_ms); \
         CREATE INDEX IF NOT EXISTS ix_exit_model_decisions_version_ts ON exit_model_decisions(model_version, ts_ms); \
         CREATE INDEX IF NOT EXISTS ix_exit_model_decisions_action ON exit_model_decisions(action);",
    )
    .map_err(|e| format!("建表 exit_model_decisions 失败: {e}"))
}

/// 旧库的 bps 列统一迁移为百分比列；存在旧列时换算并改名，避免混用单位。
fn migrate_bps_columns(conn: &Connection) -> Result<(), String> {
    const COLUMNS: &[(&str, &str, &str, bool)] = &[
        (
            "positions",
            "entry_slippage_bps",
            "entry_slippage_pct",
            true,
        ),
        ("trades", "slippage_bps", "slippage_pct", true),
        ("trades", "friction_bps", "friction_pct", true),
        ("trades", "venue_sl_gap_bps", "venue_sl_gap_pct", true),
        ("market_metrics", "spread_bps", "spread_pct", true),
        (
            "exit_model_decisions",
            "expected_return_bps",
            "expected_return_pct",
            false,
        ),
    ];
    for (table, old, new, scale) in COLUMNS {
        if !table_exists(conn, table)? || !column_exists(conn, table, old)? {
            continue;
        }
        if !column_exists(conn, table, new)? {
            conn.execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {old} TO {new}"))
                .map_err(|e| format!("迁移列 {table}.{old} 失败: {e}"))?;
            if *scale {
                conn.execute_batch(&format!("UPDATE {table} SET {new} = {new} / 100.0"))
                    .map_err(|e| format!("换算列 {table}.{new} 失败: {e}"))?;
            }
        } else {
            if *scale {
                conn.execute_batch(&format!(
                    "UPDATE {table} SET {new} = {old} / 100.0 \
                     WHERE {new} = 0 AND {old} IS NOT NULL AND {old} <> 0"
                ))
            } else {
                conn.execute_batch(&format!(
                    "UPDATE {table} SET {new} = {old} \
                     WHERE {new} = '{{}}' AND {old} IS NOT NULL AND {old} <> '{{}}'"
                ))
            }
            .map_err(|e| format!("复制列 {table}.{old} 失败: {e}"))?;
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {old}"))
                .map_err(|e| format!("删除旧列 {table}.{old} 失败: {e}"))?;
        }
    }
    Ok(())
}

fn migrate_settings_bps(conn: &Connection) -> Result<(), String> {
    let rows: Vec<(String, String)> = {
        let mut statement = conn
            .prepare("SELECT key, value FROM app_settings")
            .map_err(|e| format!("读取 app_settings 失败: {e}"))?;
        let mapped = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("读取 app_settings 失败: {e}"))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取 app_settings 失败: {e}"))?
    };
    for (key, text) in rows {
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if convert_bps_json(&mut value) {
            conn.execute(
                "UPDATE app_settings SET value=?1 WHERE key=?2",
                params![value.to_string(), key],
            )
            .map_err(|e| format!("迁移设置 {key} 失败: {e}"))?;
        }
    }
    Ok(())
}

fn convert_bps_json(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let old = std::mem::take(map);
            let mut changed = false;
            for (key, mut item) in old {
                let bps_key = key.contains("bps")
                    || key.ends_with("_bp")
                    || key.eq_ignore_ascii_case("spread_max");
                let new_key = if key == "spread_max" {
                    "spread_max_pct".to_string()
                } else if key.contains("bps") {
                    key.replace("bps", "pct")
                } else if key.ends_with("_bp") {
                    key.clone().replace("_bp", "_pct")
                } else {
                    key.clone()
                };
                if bps_key {
                    if let Some(number) = item.as_f64() {
                        item = Value::from(number / 100.0);
                    }
                    if new_key != key {
                        changed = true;
                    }
                } else if convert_bps_json(&mut item) {
                    changed = true;
                }
                map.insert(new_key, item);
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                if convert_bps_json(item) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

/// 区间/策略上下文：signals、positions、trades 三张表统一列名，
/// 成交时从持仓继承，复盘与面板不再靠 features 猜。
fn ensure_position_context(conn: &Connection) -> Result<(), String> {
    const COLUMNS: &[(&str, &str)] = &[
        ("regime", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("sub_regime", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("strategy_type", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("regime_metrics", "JSON"),
    ];
    for table in ["signals", "positions", "trades"] {
        for (column, definition) in COLUMNS {
            if !column_exists(conn, table, column)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))
                .map_err(|e| format!("补列 {table}.{column} 失败: {e}"))?;
            }
        }
    }
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    Ok(column_names(conn, table)?.contains(column))
}

/// 开仓手续费单独一列：部分平仓按比例分摊，累计 `fees` 无法反推原始开仓费。
fn ensure_position_entry_fee(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "positions", "entry_fee")? {
        conn.execute_batch("ALTER TABLE positions ADD COLUMN entry_fee REAL NOT NULL DEFAULT 0;")
            .map_err(|e| format!("补列 positions.entry_fee 失败: {e}"))?;
    }
    Ok(())
}

/// 开仓 AI 复核结论独立成列：交易表要能直接按 reviewed/action/scale
/// 归因，不能再从退出原因或 features JSON 里猜。`trades.reviewed` 仍是复盘状态，
/// 与 AI 是否复核无关，所以新列叫 `ai_reviewed`。
fn ensure_ai_metadata(conn: &Connection) -> Result<(), String> {
    const COLUMNS: &[(&str, &str)] = &[
        ("ai_action", "TEXT NOT NULL DEFAULT ''"),
        ("ai_scale", "REAL NOT NULL DEFAULT 0"),
        ("ai_reviewed", "BOOLEAN NOT NULL DEFAULT 0"),
        ("ai_provider", "TEXT NOT NULL DEFAULT ''"),
        ("ai_model", "TEXT NOT NULL DEFAULT ''"),
        ("ai_prompt_profile", "TEXT NOT NULL DEFAULT ''"),
        ("ai_latency_ms", "INTEGER NOT NULL DEFAULT 0"),
    ];
    for table in ["positions", "trades"] {
        for (column, definition) in COLUMNS {
            if !column_exists(conn, table, column)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))
                .map_err(|e| format!("补列 {table}.{column} 失败: {e}"))?;
            }
        }
    }
    Ok(())
}

/// 已整链删除的旧表与孤儿列：旧库升级时直接清理，避免备份/查询引用不存在的表。
fn drop_legacy_removed_schema(conn: &Connection) -> Result<(), String> {
    for table in [
        "mantras",
        "decision_journal",
        "experiences",
        "tuning_records",
        "model_role_active",
        "ai_role_models",
        // 全局策略页已移除；文本策略不再注入 AI 复核。
        "strategy_profiles",
    ] {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {table};"))
            .map_err(|error| format!("删除旧表 {table} 失败: {error}"))?;
    }
    let _ = conn.execute_batch("DROP INDEX IF EXISTS ix_trades_ai_tuning_set_id;");
    // 旧全局策略的「最近应用」状态一并清掉，避免面板或备份继续引用。
    let _ = conn.execute("DELETE FROM engine_state WHERE key='strategy_applied'", []);
    for (table, column) in [
        ("signals", "ai_confidence"),
        ("trades", "ai_confidence"),
        ("positions", "ai_confidence"),
        ("trades", "mantra_ids"),
        ("trades", "ai_tuning_set_id"),
        ("model_versions", "role"),
        // 止损只认 risk.stop_distance_atr_mult，标的表里的旧列已无读取方。
        ("trading_symbols", "sl_atr_mult"),
    ] {
        if table_exists(conn, table)? && column_exists(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column};"))
                .map_err(|error| format!("删除孤儿列 {table}.{column} 失败: {error}"))?;
        }
    }
    Ok(())
}

/// 非终态订单超过 7 天视为过期：引擎崩溃、模式切换或演示盘遗留的挂单残留
/// 不再把「订单账本 pending」计数撑大，避免误判为存在未决订单。
fn expire_stale_pending_orders(conn: &Connection) -> Result<(), String> {
    let cutoff = crate::now() - 7 * 24 * 3600;
    let changed = conn
        .execute(
            "UPDATE orders SET status='EXPIRED' \
             WHERE status NOT IN ('FILLED','REJECTED','CANCELED','EXPIRED') AND ts < ?1",
            [cutoff],
        )
        .map_err(|e| format!("清理过期订单失败: {e}"))?;
    if changed > 0 {
        tracing::info!(changed, "已将超过 7 天的非终态订单标记为 EXPIRED");
    }
    Ok(())
}

/// 杠杆改由「AI 在全局上下限内给值」，老库里的 default_leverage 必须清掉：
/// 留着会被 group_value 合并回读路径，页面继续显示一个已不生效的旧值。
fn drop_legacy_default_leverage(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE app_settings SET value = json_remove(value, '$.default_leverage') \
         WHERE key = 'risk' AND json_valid(value) AND json_type(value, '$.default_leverage') IS NOT NULL",
        [],
    )
    .map_err(|e| format!("清理 default_leverage 失败: {e}"))?;
    Ok(())
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .map_err(|e| format!("查询表 {name} 失败: {e}"))
}

fn index_exists(conn: &Connection, name: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .map_err(|e| format!("查询索引 {name} 失败: {e}"))
}

fn column_names(conn: &Connection, table: &str) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .map_err(|e| format!("读取 {table} 列失败: {e}"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("读取 {table} 列失败: {e}"))?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|e| format!("读取 {table} 列失败: {e}"))?;
    Ok(names)
}

fn backfill_sort_order(conn: &Connection) -> Result<(), String> {
    if !table_exists(conn, "trading_symbols")? {
        return Ok(());
    }
    let existing = column_names(conn, "trading_symbols")?;
    if !existing.contains("sort_order") || !existing.contains("created_at") {
        return Ok(());
    }
    let rows: Vec<(String, i64)> = {
        let mut stmt = conn
            .prepare(
                "SELECT symbol, COALESCE(sort_order, 0) FROM trading_symbols ORDER BY created_at ASC, symbol ASC",
            )
            .map_err(|e| format!("读取标的顺序失败: {e}"))?;
        let mapped = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| format!("读取标的顺序失败: {e}"))?;
        let collected = mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取标的顺序失败: {e}"))?;
        collected
    };
    let mut next = rows.iter().map(|(_, order)| *order).max().unwrap_or(0);
    for (symbol, order) in rows {
        if order != 0 {
            continue;
        }
        next += 1;
        conn.execute(
            "UPDATE trading_symbols SET sort_order=?1 WHERE symbol=?2",
            params![next, symbol],
        )
        .map_err(|e| format!("回填 {symbol} 顺序失败: {e}"))?;
    }
    Ok(())
}

/// 已退役的参数必须从存量库清掉：否则参数页会把它们落到「其他参数」继续展示。
fn drop_legacy_removed_params(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE app_settings SET value = json_remove(value, '$.sl_atr_mult', '$.tp_atr_mult', \
         '$.min_risk_reward', '$.atr_stop_mult', '$.breakeven_at_r', '$.stale_min_r') \
         WHERE key='strategy' AND json_valid(value)",
        [],
    )
    .map_err(|e| format!("清理已退役 strategy 参数失败: {e}"))?;
    conn.execute(
        "UPDATE app_settings SET value = json_remove(value, '$.review_timeout_sec', \
         '$.decision_schema_version') WHERE key='ai' AND json_valid(value)",
        [],
    )
    .map_err(|e| format!("清理已退役 ai 参数失败: {e}"))?;
    // 点差参数已退役：旧键直接清理，不再迁移到 max_spread_pct。
    conn.execute(
        "UPDATE app_settings SET value = json_remove(value, '$.spread_pct_max') \
         WHERE key='strategy' AND json_valid(value)",
        [],
    )
    .map_err(|e| format!("清理旧点差参数失败: {e}"))?;
    conn.execute(
        "UPDATE app_settings SET value = json_remove(value, '$.risk_per_trade_pct') \
         WHERE key='risk' AND json_valid(value)",
        [],
    )
    .map_err(|e| format!("清理已退役 risk 参数失败: {e}"))?;
    Ok(())
}

/// 历史修复：旧版本实盘成交后没有把信号审计从 pending 改成 opened。
///
/// 只回填能明确匹配到已成交开仓单的记录，真实挂单未成交的 pending 保持不动。
pub(crate) fn backfill_opened_signals(conn: &Connection) -> Result<(), String> {
    if !table_exists(conn, "signals")? || !table_exists(conn, "orders")? {
        return Ok(());
    }
    conn.execute(
        "UPDATE signals SET decision='opened' \
         WHERE decision='pending' AND mode='live' AND EXISTS ( \
           SELECT 1 FROM orders o \
           WHERE o.mode=signals.mode AND o.symbol=signals.symbol \
             AND o.purpose='entry' AND o.status='FILLED' \
             AND o.ts BETWEEN signals.ts - 60 AND signals.ts + 1800 \
         )",
        [],
    )
    .map_err(|e| format!("回填已开仓信号失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_drops_retired_spread_keys() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('strategy','{\"spread_pct_max\":0.06,\"max_spread_pct\":0.08,\"ema_fast\":9}',0)",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert!(value.get("spread_pct_max").is_none(), "旧键必须被删除");
        assert_eq!(value["max_spread_pct"], 0.08, "恢复后的参数不能被迁移删除");
        assert_eq!(value["ema_fast"], 9, "恢复后的参数不能被迁移删除");
    }

    #[test]
    fn migrate_adds_invalidation_price_to_positions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT);")
            .unwrap();
        migrate(&conn).unwrap();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info('positions')")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(columns.contains(&"invalidation_price".to_string()));
    }

    #[test]
    fn migrate_restores_not_null_and_default_for_added_columns() {
        let conn = Connection::open_in_memory().unwrap();
        // 老库：positions 缺 regime（基线里是 NOT NULL DEFAULT 'unknown'），且已有数据。
        conn.execute_batch(
            "CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT NOT NULL); \
             INSERT INTO positions(id, symbol) VALUES (1, 'BTCUSDT');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let (notnull, default_value): (bool, Option<String>) = conn
            .query_row(
                "SELECT \"notnull\", \"dflt_value\" FROM pragma_table_info('positions') \
                 WHERE name='regime'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(
            notnull,
            "补列必须带上 NOT NULL：只补类型会让老库这列可空且无默认，与新建库行为不一致"
        );
        assert_eq!(default_value.as_deref(), Some("'unknown'"));
        let regime: String = conn
            .query_row("SELECT regime FROM positions WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(regime, "unknown", "已有行必须按默认值回填");
    }

    #[test]

    fn migrate_backfills_legacy_trading_symbols_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE trading_symbols (symbol VARCHAR(32) NOT NULL PRIMARY KEY, \
             sl_atr_mult FLOAT NOT NULL);",
        )
        .unwrap();
        let report = migrate(&conn).unwrap();
        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info('trading_symbols')")
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(columns.contains(&"name".to_string()));
        assert!(columns.contains(&"sort_order".to_string()));
        assert!(
            !columns.contains(&"sl_atr_mult".to_string()),
            "旧库的 sl_atr_mult 列必须被删除"
        );
        assert!(report
            .added_columns
            .iter()
            .any(|item| item == "trading_symbols.name"));
        let index_exists: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='ix_trading_symbols_sort_order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_exists, 1);
    }

    #[test]
    fn schema_parity_with_baseline_snapshot() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let snapshot: Snapshot = serde_json::from_str(SNAPSHOT_JSON).unwrap();
        for table in &snapshot.tables {
            let actual: Vec<(String, String, bool, Option<String>, bool)> = {
                let mut stmt = conn
                    .prepare(&format!("PRAGMA table_info(\"{}\")", table.name))
                    .unwrap();
                stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? != 0,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)? != 0,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
            };
            assert_eq!(
                actual.len(),
                table.columns.len(),
                "{} 列数不一致",
                table.name
            );
            for (column, spec) in actual.iter().zip(table.columns.iter()) {
                assert_eq!(column.0, spec.name, "{} 列名不一致", table.name);
                assert_eq!(
                    column.1, spec.column_type,
                    "{}.{} 类型不一致",
                    table.name, spec.name
                );
                assert_eq!(
                    column.2, spec.notnull,
                    "{}.{} NOT NULL 不一致",
                    table.name, spec.name
                );
                assert_eq!(
                    column.3, spec.default_value,
                    "{}.{} 默认值不一致",
                    table.name, spec.name
                );
                assert_eq!(column.4, spec.pk, "{}.{} 主键不一致", table.name, spec.name);
            }
            let expected: std::collections::HashSet<String> = table
                .indexes
                .iter()
                .filter(|index| {
                    !index.name.starts_with("sqlite_autoindex_")
                        && index.origin != "u"
                        && index.origin != "pk"
                })
                .map(|index| index.name.clone())
                .collect();
            let actual_indexes: std::collections::HashSet<String> = {
                let mut stmt = conn
                    .prepare(&format!("PRAGMA index_list(\"{}\")", table.name))
                    .unwrap();
                stmt.query_map([], |row| row.get::<_, String>(1))
                    .unwrap()
                    .collect::<Result<Vec<String>, _>>()
                    .unwrap()
            }
            .into_iter()
            .filter(|name| !name.starts_with("sqlite_autoindex_"))
            .collect();
            assert_eq!(actual_indexes, expected, "{} 索引集合不一致", table.name);
        }
    }

    #[test]
    fn ensure_signal_model_is_idempotent_without_legacy_role_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_versions(id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, \
             version TEXT NOT NULL, status TEXT NOT NULL); \
             INSERT INTO model_versions(id, model_name, version, status) \
             VALUES(1, 'nq-godkiller', '1.0.0', 'active');",
        )
        .unwrap();
        ensure_signal_model(&conn).unwrap();
        ensure_signal_model(&conn).unwrap();
    }

    #[test]
    fn migrate_adds_event_time_columns_to_legacy_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL); \
             CREATE TABLE market_flow(symbol TEXT NOT NULL, interval TEXT NOT NULL, \
             close_time INTEGER NOT NULL, taker_buy_volume REAL NOT NULL, taker_sell_volume REAL NOT NULL); \
             CREATE TABLE funding_history(symbol TEXT NOT NULL, ts INTEGER NOT NULL, rate REAL NOT NULL); \
             CREATE TABLE open_interest_history(symbol TEXT NOT NULL, ts INTEGER NOT NULL, \
             value REAL NOT NULL, change_pct REAL NOT NULL);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        for table in [
            "market_candles",
            "market_metrics",
            "market_flow",
            "funding_history",
            "open_interest_history",
            "signals",
        ] {
            for column in ["source_ts", "received_at", "available_at"] {
                assert!(
                    crate::db::column_exists(&conn, table, column),
                    "{table}.{column} 迁移后应存在"
                );
            }
        }
        let second = migrate(&conn).unwrap();
        assert!(second.added_columns.is_empty(), "迁移必须幂等");
    }
}
