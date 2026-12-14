//! 回测运行记录存储。结果以 JSON 保存，避免再次迁移列。

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub fn ensure(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS backtest_runs(\
         id TEXT PRIMARY KEY, status TEXT NOT NULL, config_json TEXT NOT NULL, \
         data_hash TEXT NOT NULL, model_version TEXT NOT NULL, created_at INTEGER NOT NULL, \
         finished_at INTEGER, result_json TEXT NOT NULL DEFAULT '{}', \
         error TEXT NOT NULL DEFAULT ''); \
         CREATE INDEX IF NOT EXISTS ix_backtest_runs_created ON backtest_runs(created_at DESC);",
    )
    .map_err(|error| format!("建表 backtest_runs 失败: {error}"))
}

pub fn insert_running(
    conn: &Connection,
    id: &str,
    config_json: &str,
    data_hash: &str,
    model_version: &str,
) -> Result<(), String> {
    ensure(conn)?;
    conn.execute(
        "INSERT INTO backtest_runs(id,status,config_json,data_hash,model_version,created_at) \
         VALUES(?1,'running',?2,?3,?4,?5)",
        params![id, config_json, data_hash, model_version, crate::now()],
    )
    .map_err(|error| format!("写入回测运行失败: {error}"))?;
    Ok(())
}

pub fn finish(conn: &Connection, id: &str, result_json: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE backtest_runs SET status='finished', finished_at=?1, result_json=?2, error='' WHERE id=?3",
        params![crate::now(), result_json, id],
    )
    .map_err(|error| format!("更新回测结果失败: {error}"))?;
    Ok(())
}

pub fn fail(conn: &Connection, id: &str, error: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE backtest_runs SET status='failed', finished_at=?1, error=?2 WHERE id=?3",
        params![crate::now(), error, id],
    )
    .map_err(|error| format!("记录回测失败: {error}"))?;
    Ok(())
}

pub fn list(conn: &Connection, limit: usize) -> Result<Vec<Value>, String> {
    ensure(conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT id,status,created_at,finished_at,data_hash,model_version,result_json,error \
             FROM backtest_runs ORDER BY created_at DESC, id DESC LIMIT ?1",
        )
        .map_err(|error| format!("准备回测列表失败: {error}"))?;
    let rows = stmt
        .query_map([limit.clamp(1, 200) as i64], |row| {
            let result: String = row.get(6)?;
            let metrics = serde_json::from_str::<Value>(&result)
                .ok()
                .and_then(|value| {
                    value
                        .get("metrics")
                        .or_else(|| value.get("result").and_then(|nested| nested.get("metrics")))
                        .cloned()
                })
                .unwrap_or(Value::Null);
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "status": row.get::<_, String>(1)?,
                "created_at": row.get::<_, i64>(2)?,
                "finished_at": row.get::<_, Option<i64>>(3)?,
                "data_hash": row.get::<_, String>(4)?,
                "model_version": row.get::<_, String>(5)?,
                "metrics": metrics,
                "error": row.get::<_, String>(7)?,
            }))
        })
        .map_err(|error| format!("查询回测列表失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取回测列表失败: {error}"))
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Value>, String> {
    ensure(conn)?;
    let row = conn
        .query_row(
            "SELECT id,status,created_at,finished_at,data_hash,model_version,config_json,result_json,error \
             FROM backtest_runs WHERE id=?1",
            [id],
            |row| {
                let result: String = row.get(7)?;
                let result = serde_json::from_str::<Value>(&result).unwrap_or(Value::Null);
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "status": row.get::<_, String>(1)?,
                    "created_at": row.get::<_, i64>(2)?,
                    "finished_at": row.get::<_, Option<i64>>(3)?,
                    "data_hash": row.get::<_, String>(4)?,
                    "model_version": row.get::<_, String>(5)?,
                    "config": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap_or(Value::Null),
                    "result": result,
                    "error": row.get::<_, String>(8)?,
                }))
            },
        )
        .optional()
        .map_err(|error| format!("读取回测运行失败: {error}"))?;
    Ok(row)
}
