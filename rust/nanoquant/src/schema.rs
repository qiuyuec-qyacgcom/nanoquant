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
    // 建表/补列只用 name+type；这三列只有基线比对测试要读，正式构建不编译。
    #[cfg(test)]
    #[serde(default)]
    notnull: bool,
    #[cfg(test)]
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
                let sql = format!(
                    "ALTER TABLE \"{}\" ADD COLUMN \"{}\" {}",
                    table.name, column.name, column.column_type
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

        ensure_parameter_changes(conn)?;
        ensure_ai_tuning(conn)?;
        ensure_signal_model(conn)?;
        ensure_position_entry_fee(conn)?;
        ensure_ai_metadata(conn)?;
        ensure_ai_provider_models(conn)?;
        ensure_ai_single_provider(conn)?;
        ensure_position_context(conn)?;
        normalize_ai_tuning_interval(conn)?;
        normalize_take_profit_config(conn)?;
        drop_legacy_default_leverage(conn)?;
        drop_legacy_removed_params(conn)?;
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
         CREATE INDEX IF NOT EXISTS ix_ai_models_provider ON ai_models(provider_id); \
         CREATE TABLE IF NOT EXISTS ai_role_models(\
         role TEXT PRIMARY KEY, provider_id INTEGER NOT NULL, model_id INTEGER NOT NULL, \
         model TEXT NOT NULL, updated_at INTEGER NOT NULL);",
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
        .query_row(
            "SELECT value FROM app_settings WHERE key='ai'",
            [],
            |row| row.get(0),
        )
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

pub(crate) fn ensure_ai_tuning(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ai_tuning_sets(\
         id INTEGER PRIMARY KEY, name TEXT NOT NULL, regime TEXT NOT NULL, timeframe TEXT NOT NULL, \
         version INTEGER NOT NULL, params TEXT NOT NULL, status TEXT NOT NULL, source TEXT NOT NULL, \
         evidence TEXT NOT NULL DEFAULT '{}', parent_id INTEGER, created_at INTEGER NOT NULL, activated_at INTEGER); \
         CREATE UNIQUE INDEX IF NOT EXISTS ix_ai_tuning_sets_active_regime ON ai_tuning_sets(regime) WHERE status='active'; \
         CREATE INDEX IF NOT EXISTS ix_ai_tuning_sets_regime_status ON ai_tuning_sets(regime,status); \
         CREATE TABLE IF NOT EXISTS ai_tuning_activations(\
         id INTEGER PRIMARY KEY, set_id INTEGER NOT NULL, regime TEXT NOT NULL, previous_set_id INTEGER, \
         ts INTEGER NOT NULL, trigger TEXT NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_ai_tuning_activations_ts ON ai_tuning_activations(ts); \
         CREATE INDEX IF NOT EXISTS ix_ai_tuning_activations_set_id ON ai_tuning_activations(set_id);",
    )
    .map_err(|e| format!("建表 ai_tuning_sets 失败: {e}"))?;
    if !column_exists(conn, "parameter_changes", "set_id")? {
        conn.execute_batch("ALTER TABLE parameter_changes ADD COLUMN set_id INTEGER;")
            .map_err(|e| format!("补列 parameter_changes.set_id 失败: {e}"))?;
    }
    if !column_exists(conn, "parameter_changes", "regime")? {
        conn.execute_batch("ALTER TABLE parameter_changes ADD COLUMN regime TEXT;")
            .map_err(|e| format!("补列 parameter_changes.regime 失败: {e}"))?;
    }
    if !column_exists(conn, "trades", "ai_tuning_set_id")? {
        conn.execute_batch("ALTER TABLE trades ADD COLUMN ai_tuning_set_id INTEGER;")
            .map_err(|e| format!("补列 trades.ai_tuning_set_id 失败: {e}"))?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS ix_parameter_changes_set_id ON parameter_changes(set_id); \
         CREATE INDEX IF NOT EXISTS ix_trades_ai_tuning_set_id ON trades(ai_tuning_set_id);",
    )
    .map_err(|e| format!("建索引 ai_tuning 关联列失败: {e}"))?;
    Ok(())
}

/// NQ-QXQY 数据面：全市场 universe 快照。旧库没有这张表，
/// 由这里保证幂等创建，避免升级后扫描写快照失败。
pub(crate) fn ensure_signal_model(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS universe_snapshots(\
         id INTEGER PRIMARY KEY, as_of INTEGER NOT NULL, mode TEXT NOT NULL, symbol TEXT NOT NULL, \
         trading INTEGER NOT NULL, listing_age_days INTEGER, quote_volume_24h REAL, \
         spread_bps REAL, depth_usd REAL, admitted INTEGER NOT NULL, \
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
         id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, role TEXT NOT NULL DEFAULT 'signal_generation', version TEXT NOT NULL, \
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
         CREATE TABLE IF NOT EXISTS model_role_active(\
         role TEXT PRIMARY KEY, version_id INTEGER NOT NULL, \
         previous_version_id INTEGER, updated_at INTEGER NOT NULL); \
         CREATE TABLE IF NOT EXISTS tuning_records(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, \
         category TEXT NOT NULL DEFAULT 'model', domain TEXT NOT NULL, \
         model_name TEXT NOT NULL DEFAULT '', from_version TEXT NOT NULL DEFAULT '', \
         to_version TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL, status TEXT NOT NULL, \
         message TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', \
         changes_json TEXT NOT NULL DEFAULT '{}', \
         error TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS ix_tuning_records_ts ON tuning_records(ts); \
         CREATE INDEX IF NOT EXISTS ix_tuning_records_domain ON tuning_records(domain, ts);",
    )
    .map_err(|e| format!("建表 signal_model 数据面失败: {e}"))?;
    if !column_exists(conn, "model_versions", "role")? {
        conn.execute_batch(
            "ALTER TABLE model_versions ADD COLUMN role TEXT NOT NULL DEFAULT 'signal_generation'",
        )
        .map_err(|e| format!("补列 model_versions.role 失败: {e}"))?;
    }
    // 旧库可能已有 role 列但列本身允许 NULL（早期迁移遗留）；不补默认值会让
    // registry::row_to_version 在读取 active 模型时直接报 Invalid column type Null。
    conn.execute(
        "UPDATE model_versions SET role='signal_generation' \
         WHERE role IS NULL OR TRIM(role)=''",
        [],
    )
    .map_err(|e| format!("回填 model_versions.role 失败: {e}"))?;
    if !column_exists(conn, "tuning_records", "category")? {
        conn.execute_batch(
            "ALTER TABLE tuning_records ADD COLUMN category TEXT NOT NULL DEFAULT 'model'",
        )
        .map_err(|e| format!("补列 tuning_records.category 失败: {e}"))?;
    }
    if !column_exists(conn, "tuning_records", "message")? {
        conn.execute_batch(
            "ALTER TABLE tuning_records ADD COLUMN message TEXT NOT NULL DEFAULT ''",
        )
        .map_err(|e| format!("补列 tuning_records.message 失败: {e}"))?;
    }
    conn.execute_batch(
        "INSERT OR IGNORE INTO model_role_active(role, version_id, previous_version_id, updated_at) \
         SELECT COALESCE(v.role, 'signal_generation'), a.version_id, a.previous_version_id, a.updated_at \
         FROM model_active a JOIN model_versions v ON v.id = a.version_id;",
    )
    .map_err(|e| format!("迁移 model_role_active 失败: {e}"))?;
    Ok(())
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

/// 开仓 AI 复核结论独立成列：交易表要能直接按 reviewed/action/confidence/scale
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

/// 存量库的调参间隔 0 表示「每轮复核都可调参」，A 期解耦后语义变为独立任务间隔，
/// 统一归一为新默认 3600 秒。旧版本曾把 0 写成 86400；仅首次升级时把 86400
/// 改回 3600，之后用户显式设置的 86400 保持不变。
pub(crate) fn normalize_ai_tuning_interval(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE app_settings SET value = json_set(value, '$.param_tuning_min_interval_sec', 3600) \
         WHERE key='ai' AND json_valid(value) \
         AND COALESCE(json_extract(value, '$.param_tuning_min_interval_sec'), 0) = 0",
        [],
    )
    .map_err(|e| format!("迁移 ai.param_tuning_min_interval_sec 失败: {e}"))?;
    let migrated_once = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='migration.param_tuning_interval_v2'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok();
    if migrated_once.is_none() {
        conn.execute(
            "UPDATE app_settings SET value = json_set(value, '$.param_tuning_min_interval_sec', 3600) \
             WHERE key='ai' AND json_valid(value) \
             AND json_extract(value, '$.param_tuning_min_interval_sec') = 86400",
            [],
        )
        .map_err(|e| format!("迁移旧 86400 调参间隔失败: {e}"))?;
        conn.execute(
            "INSERT INTO engine_state(key,value,updated_at) \
             VALUES('migration.param_tuning_interval_v2','1',?1) \
             ON CONFLICT(key) DO UPDATE SET value='1', updated_at=excluded.updated_at",
            [crate::now()],
        )
        .map_err(|e| format!("写入调参间隔迁移标记失败: {e}"))?;
    }
    Ok(())
}

/// 历史线上配置曾被写成「全局止盈 0 + roi_table=[[4320,0]]」，等于所有止盈
/// 都不触发；只对这对已知坏组合回填 20% 保证金止盈，避免覆盖用户主动配置。
fn normalize_take_profit_config(conn: &Connection) -> Result<(), String> {
    let risk_raw: Option<String> = conn
        .query_row("SELECT value FROM app_settings WHERE key='risk'", [], |r| r.get(0))
        .ok();
    let strategy_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='strategy'",
            [],
            |r| r.get(0),
        )
        .ok();
    let Some(risk_raw) = risk_raw else {
        return Ok(());
    };
    let Ok(mut risk) = serde_json::from_str::<serde_json::Value>(&risk_raw) else {
        return Ok(());
    };
    let broken_tp = risk["global_take_profit_pct"].as_f64().unwrap_or(0.0) <= 0.0;
    let broken_roi = strategy_raw
        .as_ref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .map(|strategy| strategy["roi_table"] == serde_json::json!([[4320, 0]]))
        .unwrap_or(false);
    if !(broken_tp && broken_roi) {
        return Ok(());
    }
    if let Some(object) = risk.as_object_mut() {
        object.insert(
            "global_take_profit_pct".to_string(),
            serde_json::json!(20.0),
        );
    }
    conn.execute(
        "UPDATE app_settings SET value=?1 WHERE key='risk'",
        [risk.to_string()],
    )
    .map_err(|e| format!("修复止盈配置失败: {e}"))?;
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
         '$.min_risk_reward', '$.atr_stop_mult') \
         WHERE key='strategy' AND json_valid(value)",
        [],
    )
    .map_err(|e| format!("清理已退役 strategy 参数失败: {e}"))?;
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
fn backfill_opened_signals(conn: &Connection) -> Result<(), String> {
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

    fn table_count(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn migrate_on_empty_database_creates_all_tables() {
        let conn = Connection::open_in_memory().unwrap();
        let report = migrate(&conn).unwrap();
        assert_eq!(report.created_tables.len(), 29);
        // 基线表 + 迁移期内部表；模型与职责模型选择表一并计数。
        assert_eq!(table_count(&conn), 37);
    }

    #[test]
    fn migrate_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let second = migrate(&conn).unwrap();
        assert!(second.created_tables.is_empty());
        assert!(second.added_columns.is_empty());
        assert!(second.added_indexes.is_empty());
        assert_eq!(table_count(&conn), 37);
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
    fn normalize_ai_tuning_interval_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('ai','{\"allow_param_tuning\":true,\"param_tuning_min_interval_sec\":0}',0)",
            [],
        )
        .unwrap();
        normalize_ai_tuning_interval(&conn).unwrap();
        normalize_ai_tuning_interval(&conn).unwrap();
        let raw: String = conn
            .query_row("SELECT value FROM app_settings WHERE key='ai'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let ai: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(ai["param_tuning_min_interval_sec"], 3600);
    }

    #[test]
    fn migrate_normalize_ai_tuning_interval_keeps_nonzero_and_fills_missing() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let write_ai = |value: &str| {
            conn.execute(
                "INSERT OR REPLACE INTO app_settings(key,value,updated_at) VALUES('ai',?1,0)",
                [value],
            )
            .unwrap();
        };
        let read_ai = || -> serde_json::Value {
            let raw: String = conn
                .query_row("SELECT value FROM app_settings WHERE key='ai'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };

        write_ai("{\"allow_param_tuning\":true,\"param_tuning_min_interval_sec\":0}");
        migrate(&conn).unwrap();
        let zero = read_ai();
        assert_eq!(zero["param_tuning_min_interval_sec"], 3600);
        assert_eq!(zero["allow_param_tuning"], true);

        write_ai("{\"allow_param_tuning\":true,\"param_tuning_min_interval_sec\":3600}");
        migrate(&conn).unwrap();
        assert_eq!(read_ai()["param_tuning_min_interval_sec"], 3600);

        write_ai("{\"allow_param_tuning\":false}");
        migrate(&conn).unwrap();
        let missing = read_ai();
        assert_eq!(missing["param_tuning_min_interval_sec"], 3600);
        assert_eq!(missing["allow_param_tuning"], false);
    }

    #[test]
    fn legacy_86400_interval_is_normalized_once_then_respects_user_value() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "DELETE FROM engine_state WHERE key='migration.param_tuning_interval_v2'",
            [],
        )
        .unwrap();
        let write_ai = |value: &str| {
            conn.execute(
                "INSERT OR REPLACE INTO app_settings(key,value,updated_at) VALUES('ai',?1,0)",
                [value],
            )
            .unwrap();
        };
        let read_interval = || -> i64 {
            let raw: String = conn
                .query_row("SELECT value FROM app_settings WHERE key='ai'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let ai: serde_json::Value = serde_json::from_str(&raw).unwrap();
            ai["param_tuning_min_interval_sec"].as_i64().unwrap()
        };
        write_ai("{\"allow_param_tuning\":true,\"param_tuning_min_interval_sec\":86400}");
        migrate(&conn).unwrap();
        assert_eq!(read_interval(), 3600, "旧迁移值应一次性归一为 3600");
        write_ai("{\"allow_param_tuning\":true,\"param_tuning_min_interval_sec\":86400}");
        migrate(&conn).unwrap();
        assert_eq!(read_interval(), 86400, "用户显式设置的 86400 应保留");
    }

    #[test]
    fn migrate_drops_legacy_default_leverage_but_keeps_the_bounds() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('risk','{\"min_leverage\":1,\"max_leverage\":100,\"default_leverage\":20}',0)",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='risk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let risk: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            risk.get("default_leverage").is_none(),
            "旧默认杠杆必须被清掉"
        );
        assert_eq!(risk["min_leverage"], 1);
        assert_eq!(risk["max_leverage"], 100);
    }

    #[test]
    fn migrate_drops_retired_strategy_and_risk_params() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER); \
             INSERT INTO app_settings VALUES('strategy','{\"timeframe\":\"1h\",\"sl_atr_mult\":1.2,\"tp_atr_mult\":2.0,\"min_risk_reward\":2.0,\"atr_stop_mult\":1.3}',0); \
             INSERT INTO app_settings VALUES('risk','{\"margin_pct\":50,\"risk_per_trade_pct\":2.0}',0);",
        )
        .unwrap();
        drop_legacy_removed_params(&conn).unwrap();
        let strategy: String = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let risk: String = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='risk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for removed in [
            "sl_atr_mult",
            "tp_atr_mult",
            "min_risk_reward",
            "atr_stop_mult",
        ] {
            assert!(!strategy.contains(removed), "strategy 仍残留 {removed}");
        }
        assert!(
            !risk.contains("risk_per_trade_pct"),
            "risk 仍残留 risk_per_trade_pct"
        );
        assert!(strategy.contains("timeframe"));
        assert!(risk.contains("margin_pct"));
    }

    #[test]
    fn migrate_backfills_filled_live_entries_to_opened() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "DELETE FROM signals; DELETE FROM orders; \
             INSERT INTO signals(ts,mode,symbol,direction,score,features,ai_action,ai_confidence,ai_reason,decision,reject_reason,repeats) \
             VALUES(1000,'live','BTCUSDT','long',0.5,'{}','open_long',0.6,'','pending','',1); \
             INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(1005,'BTCUSDT','BUY','MARKET',1,100,'FILLED','entry','entry-1','',0,'live',0); \
             INSERT INTO signals(ts,mode,symbol,direction,score,features,ai_action,ai_confidence,ai_reason,decision,reject_reason,repeats) \
             VALUES(2000,'live','ETHUSDT','short',0.4,'{}','open_short',0.5,'','pending','',1); \
             INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(2005,'ETHUSDT','SELL','MARKET',1,100,'NEW','entry','entry-2','',0,'live',0);",
        )
        .unwrap();
        backfill_opened_signals(&conn).unwrap();
        let btc: String = conn
            .query_row(
                "SELECT decision FROM signals WHERE symbol='BTCUSDT'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let eth: String = conn
            .query_row(
                "SELECT decision FROM signals WHERE symbol='ETHUSDT'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(btc, "opened");
        assert_eq!(eth, "pending", "未成交的挂单不能误标为已开仓");
    }

    #[test]
    fn migrate_backfills_legacy_trading_symbols_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE trading_symbols (symbol VARCHAR(32) NOT NULL PRIMARY KEY);",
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
    fn ensure_signal_model_backfills_legacy_null_roles() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_versions(id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, \
             role TEXT, version TEXT NOT NULL, status TEXT NOT NULL); \
             INSERT INTO model_versions(id, model_name, role, version, status) \
             VALUES(1, 'nq-qxqy', NULL, '1.0.0', 'active');",
        )
        .unwrap();
        ensure_signal_model(&conn).unwrap();
        let role: Option<String> = conn
            .query_row("SELECT role FROM model_versions WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(role.as_deref(), Some("signal_generation"));
    }
}
