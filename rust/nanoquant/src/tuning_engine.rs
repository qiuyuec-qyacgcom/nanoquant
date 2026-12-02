//! 系统参数域每小时调参：对 engine / news / system / evolution 中
//! 已注册数值边界、且未被保护的非敏感字段做有界小步探索。
//!
//! 系统域没有模型进程，也不生成模型版本；变更直接写 app_settings，
//! 并把 before/after 写入 tuning_records 供独立调参 Dashboard 审计。

use serde_json::{json, Map, Value};

use crate::db::Db;

const SYSTEM_GROUPS: &[&str] = &["engine", "news", "system", "evolution"];

pub fn tune_hourly(db: &Db) -> Result<usize, String> {
    let now = crate::now();
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let mut all_changes = Map::new();
    for group in SYSTEM_GROUPS {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key=?1",
                [group],
                |row| row.get(0),
            )
            .ok();
        let Some(raw) = raw else { continue };
        let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(object) = value.as_object_mut() else {
            continue;
        };
        let mut changes = Map::new();
        for (index, (key, current_value)) in object.clone().iter().enumerate() {
            if crate::param_registry::is_tuning_protected(group, key) {
                continue;
            }
            let Some((min, max, step)) = crate::param_registry::tuning_range(group, key) else {
                continue;
            };
            let Some(current) = current_value.as_f64() else {
                continue;
            };
            if !current.is_finite() || !min.is_finite() || !max.is_finite() {
                continue;
            }
            let span = (max - min).abs();
            let delta = (span * 0.01).max(step.abs()).max(1e-6);
            let direction = if (now as usize + index) % 2 == 0 { 1.0 } else { -1.0 };
            let mut next = (current + direction * delta).clamp(min, max);
            if step > 0.0 {
                next = (next / step).round() * step;
            }
            if (next - current).abs() < 1e-9 {
                next = (current + direction * delta).clamp(min, max);
            }
            if (next - current).abs() < 1e-9 {
                continue;
            }
            changes.insert(
                key.clone(),
                json!({"before": current, "after": next}),
            );
            object.insert(key.clone(), json!(next));
        }
        if changes.is_empty() {
            continue;
        }
        let text = serde_json::to_string(&value)
            .map_err(|error| format!("序列化系统参数失败: {error}"))?;
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key=?2",
            rusqlite::params![text, group],
        )
        .map_err(|error| format!("写入系统参数 {group} 失败: {error}"))?;
        all_changes.insert(group.to_string(), Value::Object(changes));
    }
    if all_changes.is_empty() {
        return Ok(0);
    }
    let changes_json = serde_json::to_string(&Value::Object(all_changes))
        .map_err(|error| format!("序列化调参记录失败: {error}"))?;
    conn.execute(
        "INSERT INTO tuning_records(ts, domain, model_name, from_version, to_version, \
         trigger, status, reason, changes_json, error, created_at) \
         VALUES(?1, 'system', '', '', '', 'hourly', 'activated', '系统参数每小时探索', ?2, '', ?3)",
        rusqlite::params![now, changes_json, now],
    )
    .map_err(|error| format!("写入系统调参记录失败: {error}"))?;
    Ok(1)
}