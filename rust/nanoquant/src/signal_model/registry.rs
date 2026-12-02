//! 模型版本注册表：版本状态机（candidate -> active -> retired/failed）与原子 active 指针。
//!
//! 所有切换都在调用方提供的 SQLite 连接上以事务完成；`model_active` 是唯一权威指针，
//! 进程重启后直接读表即可恢复，不依赖内存状态。

use rusqlite::{params, Connection, OptionalExtension};

/// 版本状态常量，与库内字符串一一对应。
pub const STATUS_CANDIDATE: &str = "candidate";
pub const STATUS_ACTIVE: &str = "active";
pub const STATUS_RETIRED: &str = "retired";
pub const STATUS_FAILED: &str = "failed";

/// 内置基底版本：install.sh 会安装该版本目录，删除会连带清掉二进制与 manifest。
pub const BUILTIN_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, PartialEq)]
pub struct ModelVersion {
    pub id: i64,
    pub model_name: String,
    pub role: String,
    pub version: String,
    pub source_sha256: String,
    pub source_path: String,
    pub binary_path: String,
    pub manifest_json: String,
    pub status: String,
    pub created_at: i64,
    pub activated_at: Option<i64>,
    pub retired_at: Option<i64>,
    pub rollback_reason: Option<String>,
    pub build_log: String,
    pub trigger: String,
    pub metrics_json: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activation {
    pub model_name: String,
    pub version_id: i64,
    pub previous_version_id: Option<i64>,
    pub retired_version_id: Option<i64>,
}

fn row_to_version(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelVersion> {
    Ok(ModelVersion {
        id: row.get(0)?,
        model_name: row.get(1)?,
        // 兼容早期迁移留下的 NULL/空 role，避免状态页和 runtime 因脏数据整体失败。
        role: row
            .get::<_, Option<String>>(2)?
            .filter(|role| !role.trim().is_empty())
            .unwrap_or_else(|| crate::signal_model::MODEL_ROLE_SIGNAL.to_string()),
        version: row.get(3)?,
        source_sha256: row.get(4)?,
        source_path: row.get(5)?,
        binary_path: row.get(6)?,
        manifest_json: row.get(7)?,
        status: row.get(8)?,
        created_at: row.get(9)?,
        activated_at: row.get(10)?,
        retired_at: row.get(11)?,
        rollback_reason: row.get(12)?,
        build_log: row.get(13)?,
        trigger: row.get(14)?,
        metrics_json: row.get(15)?,
    })
}

const VERSION_COLUMNS: &str =
    "id, model_name, role, version, source_sha256, source_path, binary_path, manifest_json, status, \
     created_at, activated_at, retired_at, rollback_reason, build_log, trigger, metrics_json";

/// 登记候选版本；同名 candidate/failed 允许覆盖源码并重置为 candidate，active/retired 不覆盖。
pub fn register_candidate(
    conn: &Connection,
    model_name: &str,
    version: &str,
    source_sha256: &str,
    source_path: &str,
    binary_path: &str,
    manifest_json: &str,
    trigger: &str,
) -> Result<i64, String> {
    register_candidate_role(
        conn,
        model_name,
        crate::signal_model::MODEL_ROLE_SIGNAL,
        version,
        source_sha256,
        source_path,
        binary_path,
        manifest_json,
        trigger,
    )
}

pub fn register_candidate_role(
    conn: &Connection,
    model_name: &str,
    role: &str,
    version: &str,
    source_sha256: &str,
    source_path: &str,
    binary_path: &str,
    manifest_json: &str,
    trigger: &str,
) -> Result<i64, String> {
    if let Some((id, status)) = conn
        .query_row(
            "SELECT id, status FROM model_versions WHERE model_name=?1 AND version=?2",
            params![model_name, version],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| format!("查询模型版本失败: {error}"))?
    {
        if status == STATUS_CANDIDATE || status == STATUS_FAILED {
            conn.execute(
                "UPDATE model_versions SET role=?1, source_sha256=?2, source_path=?3, binary_path=?4, \
                 manifest_json=?5, status=?6, build_log='', trigger=?7, metrics_json='{}' \
                 WHERE id=?8",
                params![
                    role,
                    source_sha256,
                    source_path,
                    binary_path,
                    manifest_json,
                    STATUS_CANDIDATE,
                    trigger,
                    id
                ],
            )
            .map_err(|error| format!("更新候选版本失败: {error}"))?;
        }
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO model_versions(model_name, role, version, source_sha256, source_path, \
         binary_path, manifest_json, status, created_at, build_log, trigger, metrics_json) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, '{}')",
        params![
            model_name,
            role,
            version,
            source_sha256,
            source_path,
            binary_path,
            manifest_json,
            STATUS_CANDIDATE,
            crate::now(),
            trigger
        ],
    )
    .map_err(|error| format!("登记模型版本失败: {error}"))?;
    Ok(conn.last_insert_rowid())
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<ModelVersion>, String> {
    conn.query_row(
        &format!("SELECT {VERSION_COLUMNS} FROM model_versions WHERE id=?1"),
        params![id],
        row_to_version,
    )
    .optional()
    .map_err(|error| format!("读取模型版本失败: {error}"))
}

pub fn list(conn: &Connection, model_name: Option<&str>) -> Result<Vec<ModelVersion>, String> {
    let (sql, param): (String, Option<&str>) = match model_name {
        Some(name) => (
            format!(
                "SELECT {VERSION_COLUMNS} FROM model_versions WHERE model_name=?1 \
                 ORDER BY created_at DESC, id DESC"
            ),
            Some(name),
        ),
        None => (
            format!("SELECT {VERSION_COLUMNS} FROM model_versions ORDER BY created_at DESC, id DESC"),
            None,
        ),
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("准备版本列表查询失败: {error}"))?;
    let rows = match param {
        Some(name) => stmt.query_map(params![name], row_to_version),
        None => stmt.query_map([], row_to_version),
    }
    .map_err(|error| format!("查询版本列表失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取版本列表失败: {error}"))
}

/// 原地更新 active 版本的 manifest（仅参数快照通道使用，不改变版本号与二进制）。
pub fn update_manifest(
    conn: &Connection,
    version_id: i64,
    manifest_json: &str,
) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE model_versions SET manifest_json=?1 WHERE id=?2 AND status=?3",
            params![manifest_json, version_id, STATUS_ACTIVE],
        )
        .map_err(|error| format!("更新模型参数快照失败: {error}"))?;
    if changed != 1 {
        return Err(format!("版本 {version_id} 不是 active，无法更新参数快照"));
    }
    Ok(())
}

/// 读取 active 版本与 `model_active.previous_version_id`。
pub fn active(conn: &Connection, model_name: &str) -> Result<Option<(ModelVersion, Option<i64>)>, String> {
    let pointer: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT version_id, previous_version_id FROM model_active WHERE model_name=?1",
            params![model_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取 active 指针失败: {error}"))?;
    let Some((version_id, previous)) = pointer else {
        return Ok(None);
    };
    let version = get(conn, version_id)?
        .ok_or_else(|| format!("active 指针指向不存在的版本 {version_id}"))?;
    Ok(Some((version, previous)))
}

/// 读取某个职责的 active 版本。
pub fn active_role(
    conn: &Connection,
    role: &str,
) -> Result<Option<(ModelVersion, Option<i64>)>, String> {
    let pointer: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT version_id, previous_version_id FROM model_role_active WHERE role=?1",
            params![role],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取职责 active 指针失败: {error}"))?;
    let Some((version_id, previous)) = pointer else {
        return Ok(None);
    };
    let version = get(conn, version_id)?
        .ok_or_else(|| format!("职责 {role} 的 active 指针指向不存在的版本 {version_id}"))?;
    Ok(Some((version, previous)))
}

/// 原子切换某个职责的 active；信号职责同步旧 model_active 指针。
pub fn activate_role(
    conn: &Connection,
    role: &str,
    version_id: i64,
    trigger: &str,
) -> Result<Activation, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启职责激活事务失败: {error}"))?;
    let (model_name, version_role, status): (String, String, String) = tx
        .query_row(
            "SELECT model_name, role, status FROM model_versions WHERE id=?1",
            params![version_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("读取待激活职责版本失败: {error}"))?
        .ok_or_else(|| format!("版本 {version_id} 不存在"))?;
    if version_role != role {
        return Err(format!("版本 {version_id} 的职责是 {version_role}，不能激活到 {role}"));
    }
    let current: Option<i64> = tx
        .query_row(
            "SELECT version_id FROM model_role_active WHERE role=?1",
            params![role],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取当前职责 active 失败: {error}"))?;
    if status == STATUS_ACTIVE && current == Some(version_id) {
        let previous: Option<i64> = tx
            .query_row(
                "SELECT previous_version_id FROM model_role_active WHERE role=?1",
                params![role],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("读取职责 previous 指针失败: {error}"))?;
        return Ok(Activation {
            model_name,
            version_id,
            previous_version_id: previous,
            retired_version_id: None,
        });
    }
    if status != STATUS_CANDIDATE && status != STATUS_ACTIVE {
        return Err(format!("版本 {version_id} 状态为 {status}，不能激活"));
    }
    let now = crate::now();
    let retired_version_id = current.filter(|id| *id != version_id);
    if let Some(old) = retired_version_id {
        tx.execute(
            "UPDATE model_versions SET status=?1, retired_at=?2 WHERE id=?3 AND status=?4",
            params![STATUS_RETIRED, now, old, STATUS_ACTIVE],
        )
        .map_err(|error| format!("退役旧职责 active 失败: {error}"))?;
    }
    let changed = tx
        .execute(
            "UPDATE model_versions SET status=?1, activated_at=?2 WHERE id=?3 AND status IN (?4, ?5)",
            params![STATUS_ACTIVE, now, version_id, STATUS_CANDIDATE, STATUS_ACTIVE],
        )
        .map_err(|error| format!("激活职责版本失败: {error}"))?;
    if changed != 1 {
        return Err(format!("版本 {version_id} 状态已变化，激活失败"));
    }
    tx.execute(
        "INSERT INTO model_role_active(role, version_id, previous_version_id, updated_at) \
         VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(role) DO UPDATE SET \
           previous_version_id = CASE WHEN model_role_active.version_id != excluded.version_id \
                                      THEN model_role_active.version_id ELSE model_role_active.previous_version_id END, \
           version_id = excluded.version_id, updated_at = excluded.updated_at",
        params![role, version_id, current, now],
    )
    .map_err(|error| format!("更新职责 active 指针失败: {error}"))?;
    if role == crate::signal_model::MODEL_ROLE_SIGNAL {
        tx.execute(
            "INSERT INTO model_active(model_name, version_id, previous_version_id, updated_at) \
             VALUES(?1, ?2, ?3, ?4) \
             ON CONFLICT(model_name) DO UPDATE SET \
               previous_version_id = CASE WHEN model_active.version_id != excluded.version_id \
                                          THEN model_active.version_id ELSE model_active.previous_version_id END, \
               version_id = excluded.version_id, updated_at = excluded.updated_at",
            params![model_name, version_id, current, now],
        )
        .map_err(|error| format!("同步信号 model_active 失败: {error}"))?;
    }
    write_event(&tx, "info", "模型版本已激活", serde_json::json!({
        "model_name": model_name,
        "role": role,
        "version_id": version_id,
        "previous_version_id": current,
        "trigger": trigger,
    }));
    tx.commit()
        .map_err(|error| format!("提交职责激活事务失败: {error}"))?;
    Ok(Activation {
        model_name,
        version_id,
        previous_version_id: current,
        retired_version_id,
    })
}

/// 回滚某个职责到上一版本。
pub fn rollback_role(
    conn: &Connection,
    role: &str,
    reason: &str,
    trigger: &str,
) -> Result<Activation, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启职责回滚事务失败: {error}"))?;
    let (current, previous): (Option<i64>, Option<i64>) = tx
        .query_row(
            "SELECT version_id, previous_version_id FROM model_role_active WHERE role=?1",
            params![role],
            |row| Ok((Some(row.get(0)?), row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取职责回滚指针失败: {error}"))?
        .unwrap_or((None, None));
    let current = current.ok_or_else(|| "当前职责没有 active 版本，无法回滚".to_string())?;
    let previous = previous.ok_or_else(|| "没有上一版本可回滚".to_string())?;
    if previous == current {
        return Err("上一版本与当前 active 相同，无法回滚".into());
    }
    let (model_name, target_status): (String, String) = tx
        .query_row(
            "SELECT model_name, status FROM model_versions WHERE id=?1",
            params![previous],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取职责上一版本失败: {error}"))?
        .ok_or_else(|| format!("上一版本 {previous} 不存在"))?;
    if target_status == STATUS_FAILED {
        return Err(format!("上一版本 {previous} 已失败，不能回滚"));
    }
    let now = crate::now();
    tx.execute(
        "UPDATE model_versions SET status=?1, retired_at=?2, rollback_reason=?3 WHERE id=?4",
        params![STATUS_RETIRED, now, reason, current],
    )
    .map_err(|error| format!("标记当前职责版本退役失败: {error}"))?;
    let changed = tx
        .execute(
            "UPDATE model_versions SET status=?1, activated_at=?2 WHERE id=?3 AND status IN (?4, ?5)",
            params![STATUS_ACTIVE, now, previous, STATUS_RETIRED, STATUS_ACTIVE],
        )
        .map_err(|error| format!("恢复职责上一版本失败: {error}"))?;
    if changed != 1 {
        return Err(format!("上一版本 {previous} 状态异常，回滚失败"));
    }
    tx.execute(
        "UPDATE model_role_active SET version_id=?1, previous_version_id=?2, updated_at=?3 \
         WHERE role=?4",
        params![previous, current, now, role],
    )
    .map_err(|error| format!("更新职责回滚指针失败: {error}"))?;
    if role == crate::signal_model::MODEL_ROLE_SIGNAL {
        tx.execute(
            "UPDATE model_active SET version_id=?1, previous_version_id=?2, updated_at=?3 \
             WHERE model_name=?4",
            params![previous, current, now, model_name],
        )
        .map_err(|error| format!("同步信号 model_active 回滚失败: {error}"))?;
    }
    write_event(&tx, "warn", "模型版本已回滚", serde_json::json!({
        "model_name": model_name,
        "role": role,
        "from_version_id": current,
        "to_version_id": previous,
        "reason": reason,
        "trigger": trigger,
    }));
    tx.commit()
        .map_err(|error| format!("提交职责回滚事务失败: {error}"))?;
    Ok(Activation {
        model_name,
        version_id: previous,
        previous_version_id: Some(current),
        retired_version_id: Some(current),
    })
}

/// 原子切换 active：旧 active 退役，新候选转正；任何一步失败整体回滚。
pub fn activate(
    conn: &Connection,
    model_name: &str,
    version_id: i64,
    trigger: &str,
) -> Result<Activation, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启激活事务失败: {error}"))?;
    let status: String = tx
        .query_row(
            "SELECT status FROM model_versions WHERE id=?1 AND model_name=?2",
            params![version_id, model_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取待激活版本失败: {error}"))?
        .ok_or_else(|| format!("版本 {version_id} 不存在或不属于 {model_name}"))?;
    let current: Option<i64> = tx
        .query_row(
            "SELECT version_id FROM model_active WHERE model_name=?1",
            params![model_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取当前 active 失败: {error}"))?;

    // 重复激活同一 active 版本是幂等操作，不写退役。
    if status == STATUS_ACTIVE && current == Some(version_id) {
        let previous: Option<i64> = tx
            .query_row(
                "SELECT previous_version_id FROM model_active WHERE model_name=?1",
                params![model_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("读取 previous 指针失败: {error}"))?;
        return Ok(Activation {
            model_name: model_name.to_string(),
            version_id,
            previous_version_id: previous,
            retired_version_id: None,
        });
    }
    if status != STATUS_CANDIDATE && status != STATUS_ACTIVE {
        return Err(format!("版本 {version_id} 状态为 {status}，不能激活"));
    }

    let now = crate::now();
    let retired_version_id = current.filter(|id| *id != version_id);
    if let Some(old) = retired_version_id {
        tx.execute(
            "UPDATE model_versions SET status=?1, retired_at=?2 WHERE id=?3 AND status=?4",
            params![STATUS_RETIRED, now, old, STATUS_ACTIVE],
        )
        .map_err(|error| format!("退役旧 active 失败: {error}"))?;
    }
    let changed = tx
        .execute(
            "UPDATE model_versions SET status=?1, activated_at=?2 WHERE id=?3 AND status IN (?4, ?5)",
            params![
                STATUS_ACTIVE,
                now,
                version_id,
                STATUS_CANDIDATE,
                STATUS_ACTIVE
            ],
        )
        .map_err(|error| format!("激活新版本失败: {error}"))?;
    if changed != 1 {
        return Err(format!("版本 {version_id} 状态已变化，激活失败"));
    }
    tx.execute(
        "INSERT INTO model_active(model_name, version_id, previous_version_id, updated_at) \
         VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(model_name) DO UPDATE SET \
           previous_version_id = CASE WHEN model_active.version_id != excluded.version_id \
                                      THEN model_active.version_id ELSE model_active.previous_version_id END, \
           version_id = excluded.version_id, updated_at = excluded.updated_at",
        params![model_name, version_id, current, now],
    )
    .map_err(|error| format!("更新 active 指针失败: {error}"))?;
    write_event(&tx, "info", "模型版本已激活", serde_json::json!({
        "model_name": model_name,
        "version_id": version_id,
        "previous_version_id": current,
        "trigger": trigger,
    }));
    tx.commit()
        .map_err(|error| format!("提交激活事务失败: {error}"))?;
    Ok(Activation {
        model_name: model_name.to_string(),
        version_id,
        previous_version_id: current,
        retired_version_id,
    })
}

/// 回滚到 `model_active.previous_version_id`；当前 active 标记为 retired 并记录原因。
pub fn rollback(
    conn: &Connection,
    model_name: &str,
    reason: &str,
    trigger: &str,
) -> Result<Activation, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启回滚事务失败: {error}"))?;
    let (current, previous): (Option<i64>, Option<i64>) = tx
        .query_row(
            "SELECT version_id, previous_version_id FROM model_active WHERE model_name=?1",
            params![model_name],
            |row| Ok((Some(row.get(0)?), row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取回滚指针失败: {error}"))?
        .unwrap_or((None, None));
    let current = current.ok_or_else(|| "当前没有 active 版本，无法回滚".to_string())?;
    let previous = previous.ok_or_else(|| "没有上一版本可回滚".to_string())?;
    if previous == current {
        return Err("上一版本与当前 active 相同，无法回滚".into());
    }
    let now = crate::now();
    let target_status: String = tx
        .query_row(
            "SELECT status FROM model_versions WHERE id=?1 AND model_name=?2",
            params![previous, model_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取上一版本失败: {error}"))?
        .ok_or_else(|| format!("上一版本 {previous} 不存在"))?;
    if target_status == STATUS_FAILED {
        return Err(format!("上一版本 {previous} 已失败，不能回滚"));
    }
    tx.execute(
        "UPDATE model_versions SET status=?1, retired_at=?2, rollback_reason=?3 WHERE id=?4",
        params![STATUS_RETIRED, now, reason, current],
    )
    .map_err(|error| format!("标记当前版本退役失败: {error}"))?;
    let changed = tx
        .execute(
            "UPDATE model_versions SET status=?1, activated_at=?2 WHERE id=?3 AND status IN (?4, ?5)",
            params![STATUS_ACTIVE, now, previous, STATUS_RETIRED, STATUS_ACTIVE],
        )
        .map_err(|error| format!("恢复上一版本失败: {error}"))?;
    if changed != 1 {
        return Err(format!("上一版本 {previous} 状态异常，回滚失败"));
    }
    tx.execute(
        "UPDATE model_active SET version_id=?1, previous_version_id=?2, updated_at=?3 \
         WHERE model_name=?4",
        params![previous, current, now, model_name],
    )
    .map_err(|error| format!("更新回滚指针失败: {error}"))?;
    write_event(&tx, "warn", "模型版本已回滚", serde_json::json!({
        "model_name": model_name,
        "from_version_id": current,
        "to_version_id": previous,
        "reason": reason,
        "trigger": trigger,
    }));
    tx.commit()
        .map_err(|error| format!("提交回滚事务失败: {error}"))?;
    Ok(Activation {
        model_name: model_name.to_string(),
        version_id: previous,
        previous_version_id: Some(current),
        retired_version_id: Some(current),
    })
}

/// 构建失败/契约失败：只改状态，不触碰 active 指针。
pub fn mark_failed(conn: &Connection, version_id: i64, reason: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE model_versions SET status=?1, rollback_reason=?2 WHERE id=?3 AND status=?4",
        params![STATUS_FAILED, reason, version_id, STATUS_CANDIDATE],
    )
    .map_err(|error| format!("标记版本失败失败: {error}"))?;
    Ok(())
}

pub fn set_build_log(conn: &Connection, version_id: i64, log: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE model_versions SET build_log=?1 WHERE id=?2",
        params![log, version_id],
    )
    .map_err(|error| format!("写入构建日志失败: {error}"))?;
    Ok(())
}

pub fn set_metrics(
    conn: &Connection,
    version_id: i64,
    metrics: &serde_json::Value,
) -> Result<(), String> {
    conn.execute(
        "UPDATE model_versions SET metrics_json=?1 WHERE id=?2",
        params![metrics.to_string(), version_id],
    )
    .map_err(|error| format!("写入版本指标失败: {error}"))?;
    Ok(())
}

/// 删除非 active/previous 的版本，并清理版本目录；active 与回滚目标禁止删除。
pub fn delete(
    conn: &Connection,
    model_name: &str,
    version_id: i64,
    models_root: &std::path::Path,
) -> Result<(), String> {
    let version = get(conn, version_id)?
        .ok_or_else(|| format!("版本 {version_id} 不存在"))?;
    if version.model_name != model_name {
        return Err(format!("版本 {version_id} 不属于 {model_name}"));
    }
    if version.version == BUILTIN_VERSION {
        return Err(format!(
            "内置基底 {BUILTIN_VERSION} 不允许删除；目录丢失请重新运行 scripts/install.sh"
        ));
    }
    let (active_id, previous_id) = active(conn, model_name)?
        .map(|(current, previous)| (Some(current.id), previous))
        .unwrap_or((None, None));
    if active_id == Some(version_id) || previous_id == Some(version_id) {
        return Err("active 或上一版本不能删除".to_string());
    }
    let role_active: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT version_id, previous_version_id FROM model_role_active WHERE role=?1",
            params![version.role],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读取职责 active 失败: {error}"))?;
    if role_active.is_some_and(|(current, previous)| {
        current == version_id || previous == Some(version_id)
    }) {
        return Err("职责 active 或上一版本不能删除".to_string());
    }
    if !matches!(
        version.status.as_str(),
        STATUS_CANDIDATE | STATUS_FAILED | STATUS_RETIRED
    ) {
        return Err(format!(
            "版本 {version_id} 状态为 {}，不能删除",
            version.status
        ));
    }
    if version.version.is_empty()
        || version.version.contains('/')
        || version.version.contains('\\')
        || version.version.contains("..")
    {
        return Err("版本号包含路径字符，拒绝删除".to_string());
    }
    let base = models_root.join(model_name);
    let dir = base.join(&version.version);
    // 参数快照版本可能复用同一份源码/二进制目录；目录仍被其他版本引用时只删记录，
    // 避免删除一个 retired 版本把当前 active 版本的可执行文件一并清掉。
    let shared_files: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM model_versions WHERE model_name=?1 AND id!=?2 \
             AND (binary_path=?3 OR source_path=?4)",
            params![
                model_name,
                version_id,
                version.binary_path,
                version.source_path
            ],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if shared_files == 0 && dir != base && dir.starts_with(&base) && dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|error| format!("删除版本目录失败: {error}"))?;
    }
    conn.execute(
        "DELETE FROM model_versions WHERE id=?1 AND model_name=?2",
        params![version_id, model_name],
    )
    .map_err(|error| format!("删除版本记录失败: {error}"))?;
    write_event(
        conn,
        "info",
        "模型版本已删除",
        serde_json::json!({
            "model_name": model_name,
            "version_id": version_id,
            "version": version.version,
        }),
    );
    Ok(())
}

fn write_event(conn: &Connection, level: &str, message: &str, payload: serde_json::Value) {
    let _ = conn.execute(
        "INSERT INTO engine_events(ts, level, category, message, payload) \
         VALUES(?1, ?2, 'signal_model', ?3, ?4)",
        params![crate::now(), level, message, payload.to_string()],
    );
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE engine_events(ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);",
        )
        .unwrap();
        conn
    }

    fn register(conn: &Connection, version: &str) -> i64 {
        register_candidate(
            conn,
            "nq-qxqy",
            version,
            "sha",
            "data/models/nq-qxqy/1.0.0/source.tar.gz",
            "data/models/nq-qxqy/1.0.0/nq-signal-model",
            "{}",
            "manual",
        )
        .unwrap()
    }

    #[test]
    fn update_manifest_updates_only_active_parameter_snapshot() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        activate(&conn, "nq-qxqy", first, "manual").unwrap();
        let snapshot = "{\"parameters\":{\"entry_threshold\":0.47}}";
        update_manifest(&conn, first, snapshot).unwrap();
        let version = get(&conn, first).unwrap().unwrap();
        assert_eq!(version.manifest_json, snapshot);
        assert_eq!(version.version, "1.0.0", "参数快照不改变版本号");

        let second = register(&conn, "1.0.1");
        assert!(
            update_manifest(&conn, second, snapshot).is_err(),
            "非 active 版本不允许原地更新参数"
        );
    }

    #[test]
    fn activation_retires_previous_and_keeps_pointer() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        let second = register(&conn, "1.0.1");
        let activation = activate(&conn, "nq-qxqy", first, "manual").unwrap();
        assert_eq!(activation.previous_version_id, None);
        assert_eq!(active(&conn, "nq-qxqy").unwrap().unwrap().0.id, first);

        let activation = activate(&conn, "nq-qxqy", second, "event").unwrap();
        assert_eq!(activation.retired_version_id, Some(first));
        assert_eq!(activation.previous_version_id, Some(first));
        let (active_version, previous) = active(&conn, "nq-qxqy").unwrap().unwrap();
        assert_eq!(active_version.id, second);
        assert_eq!(previous, Some(first));
        assert_eq!(get(&conn, first).unwrap().unwrap().status, STATUS_RETIRED);

        // 重复激活同一版本幂等，不把 previous 改坏。
        let again = activate(&conn, "nq-qxqy", second, "manual").unwrap();
        assert_eq!(again.retired_version_id, None);
        assert_eq!(active(&conn, "nq-qxqy").unwrap().unwrap().1, Some(first));
    }

    #[test]
    fn rollback_restores_previous_and_marks_reason() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        let second = register(&conn, "1.0.1");
        activate(&conn, "nq-qxqy", first, "manual").unwrap();
        activate(&conn, "nq-qxqy", second, "event").unwrap();

        let rolled = rollback(&conn, "nq-qxqy", "契约失败", "auto").unwrap();
        assert_eq!(rolled.version_id, first);
        let (active_version, previous) = active(&conn, "nq-qxqy").unwrap().unwrap();
        assert_eq!(active_version.id, first);
        assert_eq!(previous, Some(second));
        let failed = get(&conn, second).unwrap().unwrap();
        assert_eq!(failed.status, STATUS_RETIRED);
        assert_eq!(failed.rollback_reason.as_deref(), Some("契约失败"));
    }

    #[test]
    fn failed_candidate_cannot_be_activated_and_duplicate_registration_is_idempotent() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        assert_eq!(register(&conn, "1.0.0"), first);
        mark_failed(&conn, first, "构建失败").unwrap();
        assert_eq!(
            activate(&conn, "nq-qxqy", first, "manual").unwrap_err(),
            format!("版本 {first} 状态为 failed，不能激活")
        );
        assert!(active(&conn, "nq-qxqy").unwrap().is_none());
    }

    #[test]
    fn rollback_without_previous_is_rejected() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        activate(&conn, "nq-qxqy", first, "manual").unwrap();
        assert_eq!(
            rollback(&conn, "nq-qxqy", "no-op", "manual").unwrap_err(),
            "没有上一版本可回滚"
        );
    }

    #[test]
    fn delete_protects_active_and_previous_but_removes_candidate() {
        let conn = setup();
        let first = register(&conn, "1.0.0");
        let second = register(&conn, "1.0.1");
        let third = register(&conn, "1.0.2");
        activate(&conn, "nq-qxqy", first, "manual").unwrap();
        activate(&conn, "nq-qxqy", second, "manual").unwrap();
        let root = std::env::temp_dir().join("nq-model-delete-test");
        assert!(delete(&conn, "nq-qxqy", second, &root).is_err());
        assert!(delete(&conn, "nq-qxqy", first, &root).is_err());
        delete(&conn, "nq-qxqy", third, &root).unwrap();
        assert!(get(&conn, third).unwrap().is_none());
    }

    #[test]
    fn delete_refuses_builtin_base_version() {
        let conn = setup();
        let builtin = register(&conn, "1.0.0");
        let root = std::env::temp_dir().join("nq-model-delete-builtin-test");
        assert!(delete(&conn, "nq-qxqy", builtin, &root).is_err());
        assert!(get(&conn, builtin).unwrap().is_some());
    }

    #[test]
    fn null_role_is_read_as_signal_generation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_versions(id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, \
             role TEXT, version TEXT NOT NULL, source_sha256 TEXT NOT NULL, \
             source_path TEXT NOT NULL, binary_path TEXT NOT NULL, manifest_json TEXT NOT NULL, \
             status TEXT NOT NULL, created_at INTEGER NOT NULL, activated_at INTEGER, \
             retired_at INTEGER, rollback_reason TEXT, build_log TEXT NOT NULL DEFAULT '', \
             trigger TEXT NOT NULL, metrics_json TEXT NOT NULL DEFAULT '{}'); \
             INSERT INTO model_versions(id, model_name, role, version, source_sha256, \
             source_path, binary_path, manifest_json, status, created_at, trigger) \
             VALUES(1, 'nq-qxqy', NULL, '1.0.0', 'sha', 'src', 'bin', '{}', 'active', 1, 'builtin');",
        )
        .unwrap();
        let version = get(&conn, 1).unwrap().expect("版本应存在");
        assert_eq!(version.role, "signal_generation");
    }
}