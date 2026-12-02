//! 系统参数域每小时调参：只对具备明确目标函数的运维参数做有界调整。
//!
//! 不再对仓位姿态、交易节奏、资讯轮询或自进化行为做随机游走；当前只覆盖：
//! - 数据库保留天数：目标数据库体积不超过 512MB；
//! - 告警冷却/摘要间隔：目标 24 小时告警不超过 20 条。
//!
//! 每次变更都写入 tuning_records，changes_json 内含 before/after 与目标指标，
//! 供调参 Dashboard 审计与人工回滚。

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::db::Db;

/// 只允许系统通知/保留参数参与自动调参；交易姿态由代码层固定，不进入任何调参域。
const SYSTEM_GROUPS: &[&str] = &["system"];
/// 数据库体积目标：超过则缩短保留天数，低于 75% 目标则逐步放宽。
const DB_SIZE_TARGET_BYTES: u64 = 512 * 1024 * 1024;
/// 24 小时告警条数目标：超过则拉长冷却，低于 5 条则允许缩短。
const ALERT_COUNT_TARGET: i64 = 20;

struct Objective {
    direction: f64,
    reason: String,
}

pub fn tune_hourly(db: &Db) -> Result<usize, String> {
    let now = crate::now();
    let db_bytes = database_bytes(db);
    let alerts_24h = alert_count_24h(db, now);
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
        let alerts_enabled = object
            .get("alert_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut changes = Map::new();
        for (key, current_value) in object.clone().iter() {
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
            let Some(objective) =
                objective_for(group, key, db_bytes, alerts_24h, alerts_enabled)
            else {
                continue;
            };
            let delta = step.abs().max(1e-6);
            let mut next = (current + objective.direction * delta).clamp(min, max);
            if step > 0.0 {
                next = (next / step).round() * step;
            }
            if (next - current).abs() < 1e-9 {
                continue;
            }
            changes.insert(
                key.clone(),
                json!({
                    "before": current,
                    "after": next,
                    "reason": objective.reason,
                }),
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
    let changes_value = Value::Object(all_changes);
    let changes_json = serde_json::to_string(&changes_value)
        .map_err(|error| format!("序列化调参记录失败: {error}"))?;
    conn.execute(
        "INSERT INTO tuning_records(ts, category, domain, model_name, from_version, to_version, \
         trigger, status, message, reason, changes_json, error, created_at) \
         VALUES(?1, 'system', 'system', '', '', '', 'hourly', 'activated', \
         '系统参数按目标指标调参', '', ?2, '', ?3)",
        rusqlite::params![now, changes_json, now],
    )
    .map_err(|error| format!("写入系统调参记录失败: {error}"))?;
    // 与模型侧对称：系统调参成功也进入实时事件流，排查时不必只看 Dashboard。
    let payload = json!({"trigger": "hourly", "changes": changes_value});
    conn.execute(
        "INSERT INTO engine_events(ts, level, category, message, payload) \
         VALUES(?1, 'info', 'tuning', '系统参数按目标指标调参', ?2)",
        rusqlite::params![now, payload.to_string()],
    )
    .map_err(|error| format!("写入系统调参事件失败: {error}"))?;
    Ok(1)
}

/// 每个参数的目标函数；没有明确目标的参数不参与自动调参。
fn objective_for(
    group: &str,
    key: &str,
    db_bytes: u64,
    alerts_24h: i64,
    alerts_enabled: bool,
) -> Option<Objective> {
    match (group, key) {
        ("system", "event_retention_days")
        | ("system", "signal_retention_days")
        | ("system", "equity_retention_days") => {
            if db_bytes > DB_SIZE_TARGET_BYTES {
                Some(Objective {
                    direction: -1.0,
                    reason: format!(
                        "数据库 {} MB 超过目标 {} MB，缩短保留天数",
                        db_bytes / 1024 / 1024,
                        DB_SIZE_TARGET_BYTES / 1024 / 1024
                    ),
                })
            } else if db_bytes * 4 < DB_SIZE_TARGET_BYTES * 3 {
                Some(Objective {
                    direction: 1.0,
                    reason: format!(
                        "数据库 {} MB 低于目标 75%，放宽保留天数",
                        db_bytes / 1024 / 1024
                    ),
                })
            } else {
                None
            }
        }
        ("system", "alert_cooldown_sec") | ("system", "alert_digest_minutes")
            if alerts_enabled =>
        {
            if alerts_24h > ALERT_COUNT_TARGET {
                Some(Objective {
                    direction: 1.0,
                    reason: format!("24 小时告警 {alerts_24h} 条超过目标 {ALERT_COUNT_TARGET} 条"),
                })
            } else if alerts_24h <= 5 {
                Some(Objective {
                    direction: -1.0,
                    reason: format!("24 小时告警 {alerts_24h} 条低于 5 条，缩短冷却"),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn database_bytes(db: &Db) -> u64 {
    if db.path == ":memory:" {
        return 0;
    }
    let path = Path::new(&db.path);
    let main = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let wal = ["-wal", "-shm"]
        .iter()
        .filter_map(|suffix| std::fs::metadata(format!("{}{suffix}", path.display())).ok())
        .map(|meta| meta.len())
        .sum::<u64>();
    main.saturating_add(wal)
}

fn alert_count_24h(db: &Db, now: i64) -> i64 {
    let Ok(conn) = db.conn.lock() else {
        return 0;
    };
    // 告警目标必须量真实推送记录（alert_logs），不能用 engine_events 的
    // warn/error 日志代替：评分分流拒绝等例行 warn 会把计数永久顶到目标之上。
    conn.query_row(
        "SELECT COUNT(*) FROM alert_logs WHERE ts>=?1 AND ok=1",
        [now - 86_400],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_shape_parameters_are_protected() {
        for key in [
            "max_positions",
            "cycle_interval_sec",
            "max_symbols_per_cycle",
            "scan_concurrency",
        ] {
            assert!(
                crate::param_registry::is_tuning_protected("engine", key),
                "engine.{key} 不应参与自动调参"
            );
        }
        assert!(crate::param_registry::is_tuning_protected(
            "system",
            "api_rate_limit_per_min"
        ));
    }

    #[test]
    fn only_parameters_with_explicit_objectives_are_tuned() {
        assert!(objective_for("system", "event_retention_days", u64::MAX, 0, false).is_some());
        assert!(objective_for("system", "alert_cooldown_sec", 0, 50, true).is_some());
        assert!(objective_for("system", "log_level", 0, 0, true).is_none());
        assert!(objective_for("news", "poll_interval_sec", 0, 0, true).is_none());
        assert!(objective_for("engine", "cycle_interval_sec", 0, 0, true).is_none());
    }

    #[test]
    fn database_objective_moves_in_the_right_direction() {
        let over = objective_for(
            "system",
            "event_retention_days",
            DB_SIZE_TARGET_BYTES + 1,
            0,
            false,
        )
        .expect("超限应缩短");
        assert_eq!(over.direction, -1.0);
        let under = objective_for(
            "system",
            "event_retention_days",
            DB_SIZE_TARGET_BYTES / 2,
            0,
            false,
        )
        .expect("有容量余量应放宽");
        assert_eq!(under.direction, 1.0);
        let within = objective_for(
            "system",
            "event_retention_days",
            DB_SIZE_TARGET_BYTES,
            0,
            false,
        );
        assert!(within.is_none());
    }

    #[test]
    fn alert_objective_stays_quiet_within_range() {
        assert!(objective_for("system", "alert_cooldown_sec", 0, 10, true).is_none());
        assert!(objective_for("system", "alert_cooldown_sec", 0, 0, true).is_some());
        assert!(objective_for("system", "alert_cooldown_sec", 0, 21, true).is_some());
        // 告警默认关闭时不调默认关闭的子系统的参数。
        assert!(objective_for("system", "alert_cooldown_sec", 0, 21, false).is_none());
    }
}
