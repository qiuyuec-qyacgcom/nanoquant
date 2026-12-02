//! 三类 AI 职责（AI 复核 / 风险判断 / 执行优化）的模型选择。
//!
//! 信号生成仍走 `model_role_active` 的版本化模型；其余三职责允许直接选择
//! `ai_models` 里的 LLM 模型。未选择时保持原有回退链。

use serde_json::{json, Value};

use crate::signal_model::{
    MODEL_ROLE_AI_REVIEW, MODEL_ROLE_EXECUTION, MODEL_ROLE_RISK,
};

pub const AI_ROLE_MODELS: &[&str] = &[MODEL_ROLE_AI_REVIEW, MODEL_ROLE_RISK, MODEL_ROLE_EXECUTION];

#[derive(Debug, Clone, PartialEq)]
pub struct RoleModelRow {
    pub role: String,
    pub provider_id: i64,
    pub model_id: i64,
    pub model: String,
    pub provider_name: String,
    pub updated_at: i64,
}

impl RoleModelRow {
    pub fn json(&self) -> Value {
        json!({
            "role": self.role,
            "provider_id": self.provider_id,
            "model_id": self.model_id,
            "model": self.model,
            "provider_name": self.provider_name,
            "updated_at": self.updated_at,
        })
    }
}

pub fn valid_role(role: &str) -> bool {
    AI_ROLE_MODELS.contains(&role)
}

fn row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<RoleModelRow> {
    Ok(RoleModelRow {
        role: row.get(0)?,
        provider_id: row.get(1)?,
        model_id: row.get(2)?,
        model: row.get(3)?,
        provider_name: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

pub fn load(conn: &rusqlite::Connection, role: &str) -> Option<RoleModelRow> {
    conn.query_row(
        "SELECT r.role, r.provider_id, r.model_id, m.model, p.name, r.updated_at \
         FROM ai_role_models r \
         JOIN ai_models m ON m.id = r.model_id AND m.provider_id = r.provider_id \
         JOIN ai_providers p ON p.id = r.provider_id \
         WHERE r.role = ?1",
        [role],
        row_from_query,
    )
    .ok()
}

pub fn list(conn: &rusqlite::Connection) -> Vec<RoleModelRow> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT r.role, r.provider_id, r.model_id, m.model, p.name, r.updated_at \
         FROM ai_role_models r \
         JOIN ai_models m ON m.id = r.model_id AND m.provider_id = r.provider_id \
         JOIN ai_providers p ON p.id = r.provider_id \
         ORDER BY r.role ASC",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], row_from_query)
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// `model_id <= 0` 表示恢复自动回退（删除该职责的指定模型）。
pub fn set(
    conn: &rusqlite::Connection,
    role: &str,
    model_id: i64,
) -> Result<Option<RoleModelRow>, String> {
    if !valid_role(role) {
        return Err("职责非法".to_string());
    }
    if model_id <= 0 {
        conn.execute("DELETE FROM ai_role_models WHERE role = ?1", [role])
            .map_err(|error| error.to_string())?;
        return Ok(None);
    }
    let target: (i64, String, String) = conn
        .query_row(
            "SELECT m.provider_id, m.model, p.name \
             FROM ai_models m JOIN ai_providers p ON p.id = m.provider_id \
             WHERE m.id = ?1",
            [model_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| "模型不存在".to_string())?;
    let now = crate::now();
    conn.execute(
        "INSERT INTO ai_role_models(role, provider_id, model_id, model, updated_at) \
         VALUES(?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(role) DO UPDATE SET provider_id=excluded.provider_id, \
         model_id=excluded.model_id, model=excluded.model, updated_at=excluded.updated_at",
        (role, target.0, model_id, &target.1, now),
    )
    .map_err(|error| error.to_string())?;
    Ok(Some(RoleModelRow {
        role: role.to_string(),
        provider_id: target.0,
        model_id,
        model: target.1,
        provider_name: target.2,
        updated_at: now,
    }))
}