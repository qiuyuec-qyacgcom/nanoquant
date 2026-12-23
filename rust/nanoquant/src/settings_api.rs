//! 配置组读写。16 个组的默认值与取值范围对齐 `default_settings.json` 与 `param_registry`。
//!
//! 未知组返回 404，不静默建组：前端拼错组名时若返回空对象，
//! 用户会以为配置丢了再存一次，把别的组覆盖掉。
//! 审计只记真正变化的字段，字段名含 secret/password/token/api_key/_enc 的值一律写成 "***"。

use std::collections::BTreeMap;
use std::sync::OnceLock;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::db::Db;

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/settings", get(read_all))
        .route("/settings/audit", get(audit))
        .route("/settings/catalog", get(catalog))
        .route("/settings/parameter-changes", get(parameter_changes))
        .route(
            "/settings/parameter-changes/{id}/rollback",
            post(rollback_parameter_change),
        )
        .route("/settings/{group}", get(read_group).put(write_group))
        .route("/settings/{group}/reset", post(reset_group))
        .route("/system/system-settings", get(system_settings))
}

pub(crate) const GROUPS: [&str; 15] = [
    "engine",
    "risk",
    "strategy",
    "rl_exec",
    "symbol_scan",
    "ai",
    "data",
    "news",
    "evolution",
    "backup",
    "security",
    "system",
    "public",
    "loss_signature",
    "exit_model",
];

async fn read_all(State(db): State<Db>) -> Json<Value> {
    let conn = db.lock();
    let mut groups = Map::new();
    let mut defaults = Map::new();
    for name in GROUPS {
        let mut value = group_value(&conn, name);
        let mut fallback = defaults_of(name);
        if name == "news" {
            let configured = stored(&conn, "news")["api_key_enc"]
                .as_str()
                .is_some_and(|value| !value.is_empty());
            if let Some(map) = value.as_object_mut() {
                map.remove("api_key_enc");
                map.insert("api_key_configured".into(), json!(configured));
            }
            if let Some(map) = fallback.as_object_mut() {
                map.remove("api_key_enc");
            }
        }
        groups.insert(name.to_string(), value);
        defaults.insert(name.to_string(), fallback);
    }
    let risk_warnings = groups
        .get("risk")
        .map(|value| risk_warnings(&conn, value))
        .unwrap_or_default();
    json!({ "groups": groups, "defaults": defaults, "risk_warnings": risk_warnings }).into()
}

async fn catalog() -> Json<Value> {
    Json(crate::param_registry::catalog())
}

#[derive(Deserialize)]
struct LimitQuery {
    #[serde(default)]
    limit: Option<i64>,
}

async fn parameter_changes(State(db): State<Db>, Query(query): Query<LimitQuery>) -> Json<Value> {
    let conn = db.lock();
    let _ = crate::schema::ensure_parameter_changes(&conn);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let mut stmt = conn
        .prepare(
            "SELECT id,ts,group_name,key,old_value,new_value,reason,decision_id,mode,source \
             FROM parameter_changes ORDER BY ts DESC,id DESC LIMIT ?1",
        )
        .expect("prepare parameter_changes");
    let rows = stmt
        .query_map([limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
            ))
        })
        .expect("query parameter_changes")
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let changes = rows
        .iter()
        .map(|row| (row.0, row.1, row.8.clone()))
        .collect::<Vec<_>>();
    let effects = effects_for_changes(&conn, &changes);
    let items = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.0,
                "ts": row.1,
                "group": row.2,
                "key": row.3,
                "old_value": row.4,
                "new_value": row.5,
                "reason": row.6,
                "decision_id": row.7,
                "mode": row.8,
                "source": row.9,
                "effect": effects.get(&row.0).cloned().unwrap_or_else(|| json!({"trades": 0, "pnl": 0.0, "note": EFFECT_NOTE})),
            })
        })
        .collect::<Vec<_>>();
    json!({ "items": items }).into()
}

/// 调参效果只是时间窗参考值，不构成因果结论。
const EFFECT_NOTE: &str = "仅供参考，不控制行情与其他变更";

/// 一次查询算出多条调参记录各自之后的首批成交，避免逐行查库。
pub(crate) fn effects_for_changes(
    conn: &rusqlite::Connection,
    changes: &[(i64, i64, String)],
) -> std::collections::HashMap<i64, Value> {
    let mut effects = std::collections::HashMap::new();
    let Some(earliest) = changes.iter().map(|(_, ts, _)| *ts).min() else {
        return effects;
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT mode, closed_at, pnl FROM trades WHERE closed_at >= ?1 ORDER BY closed_at ASC",
    ) else {
        return effects;
    };
    let trades = statement
        .query_map([earliest], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })
        .map(|rows| rows.filter_map(Result::ok).collect::<Vec<_>>())
        .unwrap_or_default();
    for (id, ts, mode) in changes {
        let mode = normalized_mode(mode);
        let mut count = 0;
        let mut pnl = 0.0_f64;
        for (trade_mode, closed_at, value) in &trades {
            if count == 5 {
                break;
            }
            if *closed_at < *ts || normalized_mode(trade_mode) != mode {
                continue;
            }
            count += 1;
            pnl += value;
        }
        effects.insert(
            *id,
            json!({
                "trades": count,
                "pnl": (pnl * 10_000.0).round() / 10_000.0,
                "note": EFFECT_NOTE,
            }),
        );
    }
    effects
}

fn normalized_mode(mode: &str) -> String {
    match mode {
        "paper" | "" => "demo".to_string(),
        other => other.to_string(),
    }
}

async fn rollback_parameter_change(
    State(db): State<Db>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let conn = db.lock();
    rollback_param_change(&conn, id)
        .map_err(|detail| (StatusCode::BAD_REQUEST, json!({ "detail": detail }).into()))?;
    Ok(json!({ "ok": true }).into())
}

/// 风控预算只读告警：按最大杠杆与 1% ATR 估算，不拒单。
fn risk_warnings(conn: &rusqlite::Connection, data: &Value) -> Vec<Value> {
    let margin = data["margin_pct"].as_f64().unwrap_or(100.0);
    let leverage = data["max_leverage"].as_f64().unwrap_or(0.0);
    let stop_mult = data["stop_distance_atr_mult"].as_f64().unwrap_or(0.0);
    let daily_limit = data["daily_loss_limit_pct"].as_f64().unwrap_or(0.0);
    // 最大持仓数与保证金比例是联合风险预算：只按单仓估算会低估最坏情况。
    let max_positions = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='engine'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.get("max_positions").and_then(Value::as_i64))
        .unwrap_or(2)
        .clamp(1, 10) as f64;
    let stop_pct = stop_mult * 1.0;
    let per_trade = crate::risk::per_trade_equity_risk_pct(margin, leverage, stop_pct);
    let worst_case = per_trade * max_positions;
    if daily_limit <= 0.0 || worst_case <= daily_limit {
        return Vec::new();
    }
    vec![json!({
        "code": "equity_risk_budget",
        "per_trade_pct": per_trade,
        "worst_case_pct": worst_case,
        "daily_limit_pct": daily_limit,
        "message": format!(
            "按保证金 {margin:.0}%、最大杠杆 {leverage:.0}x、1% ATR、最多 {max_positions:.0} 仓估算：最坏权益风险 {worst_case:.2}%，超过日亏上限 {daily_limit:.2}%。建议下调保证金比例、杠杆上限或最大持仓数。"
        ),
    })]
}

async fn read_group(
    State(db): State<Db>,
    Path(group): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !GROUPS.contains(&group.as_str()) {
        return Err(unknown(&group));
    }
    let conn = db.lock();
    let data = group_value(&conn, &group);
    let warnings = if group == "risk" {
        risk_warnings(&conn, &data)
    } else {
        Vec::new()
    };
    Ok(json!({ "group": group, "data": data, "warnings": warnings }).into())
}

#[derive(Deserialize)]
struct PatchBody {
    #[serde(default)]
    patch: Map<String, Value>,
}

async fn write_group(
    State(db): State<Db>,
    Path(group): Path<String>,
    Json(body): Json<PatchBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !GROUPS.contains(&group.as_str()) {
        return Err(unknown(&group));
    }
    let conn = db.lock();
    if group == "engine" {
        if let Some(mode) = body.patch.get("mode").and_then(|v| v.as_str()) {
            let current = group_value(&conn, "engine")
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("demo")
                .to_string();
            if normalize_mode(mode) != normalize_mode(&current) {
                return Err((StatusCode::BAD_REQUEST, json!({ "detail": "切换交易环境请使用「交易环境」开关（实盘需要输入确认短语 LIVE）" }).into()));
            }
        }
    }
    let before = group_value(&conn, &group);
    // 以「已过滤的当前值」为基线叠加 patch：不会把已下线字段或运行开关
    // （如 engine.reverse_entry）重新带回配置，也不会在审计里产生空→默认的噪音。
    let mut candidate = before.clone();
    deep_merge(&mut candidate, &Value::Object(body.patch.clone()));
    drop_removed_keys(&group, &mut candidate);

    if let Err(detail) = validate(&group, &candidate) {
        return Err((StatusCode::BAD_REQUEST, json!({ "detail": detail }).into()));
    }
    if let Err(detail) = validate_cross_group(&conn, &group, &candidate) {
        return Err((StatusCode::BAD_REQUEST, json!({ "detail": detail }).into()));
    }
    let response = save_group(&conn, &group, &candidate, &before)?;
    Ok(response)
}

async fn reset_group(
    State(db): State<Db>,
    Path(group): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !GROUPS.contains(&group.as_str()) {
        return Err(unknown(&group));
    }
    let conn = db.lock();
    let before = group_value(&conn, &group);
    let mut candidate = defaults_of(&group);
    if group == "security" {
        let current = stored(&conn, "security");
        if let Some(target) = candidate.as_object_mut() {
            for key in [
                "username",
                "password_hash",
                "token_version",
                "password_is_default",
            ] {
                if let Some(value) = current.get(key) {
                    target.insert(key.to_string(), value.clone());
                }
            }
        }
    }
    if let Err(detail) = validate(&group, &candidate) {
        return Err((StatusCode::BAD_REQUEST, json!({ "detail": detail }).into()));
    }
    if let Err(detail) = validate_cross_group(&conn, &group, &candidate) {
        return Err((StatusCode::BAD_REQUEST, json!({ "detail": detail }).into()));
    }
    let response = save_group(&conn, &group, &candidate, &before)?;
    Ok(response)
}

#[derive(Deserialize)]
struct AuditQuery {
    #[serde(default)]
    group: String,
    #[serde(default = "default_audit_limit")]
    limit: i64,
}

fn default_audit_limit() -> i64 {
    50
}

async fn audit(State(db): State<Db>, Query(q): Query<AuditQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 200);
    let conn = db.lock();
    let actor = current_username(&conn);
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, user, group_name, changes, ip FROM settings_audit \
             WHERE (?1 = '' OR group_name = ?1) ORDER BY ts DESC, id DESC LIMIT ?2",
        )
        .expect("prepare audit");
    let items = stmt
        .query_map((q.group.as_str(), limit), |r| {
            let changes: String = r.get::<_, String>(4).unwrap_or_default();
            let user: String = r.get::<_, String>(2).unwrap_or_default();
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "user": if user.trim().is_empty() { actor.clone() } else { user },
                "group": r.get::<_, String>(3)?,
                "changes": serde_json::from_str::<Value>(&changes).unwrap_or(json!({})),
                "ip": r.get::<_, String>(5)?,
            }))
        })
        .expect("query audit")
        .collect::<Result<Vec<_>, _>>()
        .expect("audit rows");
    json!({ "items": items }).into()
}

async fn system_settings(State(db): State<Db>) -> Json<Value> {
    let conn = db.lock();
    json!({ "data": group_value(&conn, "system") }).into()
}

fn unknown(group: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        json!({ "detail": format!("未知配置组 {group}") }).into(),
    )
}

fn group_value(conn: &rusqlite::Connection, name: &str) -> Value {
    let defaults = defaults_of(name);
    let mut merged = defaults.clone();
    deep_merge(&mut merged, &migrate(name, &stored(conn, name)));
    // 只返回当前默认配置里存在的顶层键：旧版本遗留的字段（已删除功能、
    // 旧心法/经验库/自动调参参数等）不能继续出现在参数页，也不能被再次保存。
    // 动态映射字段（如 strategy.loss_signature.overrides）位于已存在的对象内部，
    // 不在顶层裁剪范围内。
    if let (Some(object), Some(allowed)) = (merged.as_object_mut(), defaults.as_object()) {
        object.retain(|key, _| allowed.contains_key(key));
    }
    merged
}

/// 清理 app_settings 里已不在当前默认配置中的顶层键。
/// 幂等：每次启动都可执行；只做顶层删除，保留 `strategy.loss_signature.overrides` 等嵌套动态映射。
/// `engine.reverse_entry` 是活的运行开关，虽然不在默认配置里也明确保留。
pub(crate) fn cleanup_legacy_keys(conn: &rusqlite::Connection) -> Result<(), String> {
    for group in GROUPS {
        let raw = stored(conn, group);
        let Some(object) = raw.as_object() else {
            continue;
        };
        let defaults = defaults_of(group);
        let Some(allowed) = defaults.as_object() else {
            continue;
        };
        let mut cleaned = object.clone();
        let before = cleaned.len();
        cleaned.retain(|key, _| {
            allowed.contains_key(key) || (group == "engine" && key == "reverse_entry")
        });
        if cleaned.len() != before {
            conn.execute(
                "UPDATE app_settings SET value=?1, updated_at=?2 WHERE key=?3",
                rusqlite::params![Value::Object(cleaned).to_string(), crate::now(), group],
            )
            .map_err(|error| format!("清理 {group} 旧参数失败: {error}"))?;
        }
    }
    // 换池滞后已移除：清掉旧库遗留的轮换状态，以及 last_result 里的待确认字段。
    conn.execute(
        "DELETE FROM engine_state WHERE key IN \
         ('symbol_scan.candidate_streak','symbol_scan.removed_until','symbol_scan.added_at')",
        [],
    )
    .map_err(|error| format!("清理换池滞后状态失败: {error}"))?;
    conn.execute(
        "UPDATE engine_state SET value=json_remove(value,'$.pending_confirm') \
         WHERE key='symbol_scan.last_result' AND json_valid(value)",
        [],
    )
    .map_err(|error| format!("清理换池待确认结果失败: {error}"))?;
    // 旧版本遗留的整个分组行（已删除功能的参数组）整体删除：
    // `ai_tuning`=旧自动调参、`journal`=旧交易日志。schema_version 是活元数据，保留。
    conn.execute(
        "DELETE FROM app_settings WHERE key IN ('ai_tuning','journal')",
        [],
    )
    .map_err(|error| format!("清理旧设置分组失败: {error}"))?;
    // 条件市价全量回退：把历史迁移留下的 stop_market 恢复为普通市价；
    // entry_trigger_* 已从默认配置移除，cleanup 会顺带清掉旧库残留键。
    let restored = conn
        .query_row(
            "SELECT 1 FROM engine_state WHERE key='migration.market_entry_restore_v1'",
            [],
            |_| Ok(()),
        )
        .ok()
        .is_some();
    if !restored {
        let now = crate::now();
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.order_type','market'), updated_at=?1 \
             WHERE key='engine' AND json_extract(value,'$.order_type')='stop_market'",
            [now],
        )
        .map_err(|error| format!("回退普通市价下单类型失败: {error}"))?;
        conn.execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
             VALUES('migration.market_entry_restore_v1','done',?1)",
            [now],
        )
        .map_err(|error| format!("写入普通市价回退标记失败: {error}"))?;
    }
    // 胜率报告：TP2.5×ATR / SL2.0×ATR 在完整样本中期望更高。
    // 仅把仍是旧默认值的配置迁移到新默认，用户自定义值保持不变。
    let tuned = conn
        .query_row(
            "SELECT 1 FROM engine_state WHERE key='migration.expectancy_tp_sl_v1'",
            [],
            |_| Ok(()),
        )
        .ok()
        .is_some();
    if !tuned {
        let now = crate::now();
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.take_profit_atr_mult',2.5), updated_at=?1 \
             WHERE key='strategy' AND json_extract(value,'$.take_profit_atr_mult')=2.0",
            [now],
        )
        .map_err(|error| format!("迁移止盈倍数失败: {error}"))?;
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.stop_distance_atr_mult',2.0), updated_at=?1 \
             WHERE key='risk' AND json_extract(value,'$.stop_distance_atr_mult')=1.8",
            [now],
        )
        .map_err(|error| format!("迁移止损倍数失败: {error}"))?;
        conn.execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
             VALUES('migration.expectancy_tp_sl_v1','done',?1)",
            [now],
        )
        .map_err(|error| format!("写入止盈止损迁移标记失败: {error}"))?;
    }
    Ok(())
}

fn stored(conn: &rusqlite::Connection, name: &str) -> Value {
    conn.query_row(
        "SELECT value FROM app_settings WHERE key = ?1",
        [name],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|s| serde_json::from_str(&s).ok())
    .filter(|v: &Value| v.is_object())
    .unwrap_or(Value::Null)
}

fn migrate(name: &str, raw: &Value) -> Value {
    let mut out = raw.as_object().cloned().unwrap_or_default();
    match name {
        "engine" => {
            if out.get("mode").and_then(|v| v.as_str()) == Some("paper") {
                out.insert("mode".to_string(), json!("demo"));
            }
        }
        "strategy" => {
            if matches!(
                out.get("timeframe").and_then(|v| v.as_str()),
                Some("1m" | "3m" | "5m")
            ) {
                out.insert("timeframe".to_string(), json!("15m"));
            }
            out.remove("mode");
            out.remove("max_hold_minutes");
            out.remove("max_hold_minutes_chop");
            out.remove("ai_review_flat");
            out.remove("ai_review_enabled");
            out.remove("ai_review_max_per_cycle");
            out.remove("leverage_min");
            out.remove("leverage_max");
            out.remove("htf_timeframe");
            out.remove("mr_window");
            out.remove("mr_z_entry");
            out.remove("mr_min_risk_reward");
            out.remove("mr_block_in_trend");
            out.remove("mr_trend_gap_pct");
            out.remove("weight_trend");
            out.remove("weight_momentum");
            out.remove("weight_volume");
            out.remove("weight_funding");
            out.remove("weight_oi");
            out.remove("adx_filter");
            out.remove("adx_min");
            out.remove("mr_exhaustion_confirm");
        }
        "risk" => {
            out.remove("htf_enabled");
            out.remove("htf_trend_pct");
        }
        "system" => {
            out.remove("timezone_offset");
            // 历史键清理：这些键随 legacy 内核退役后已无任何代码读取，
            // 但老库的 app_settings.system 里可能还留着，不剔除会原样透到参数页。
            out.remove("exec_mode");
            out.remove("exec_socket");
            out.remove("exec_sample_pct");
            out.remove("exec_timeout_ms");
            out.remove("exec_place_protection");
            out.remove("exec_ledger_authoritative");
        }
        "ai" => {
            out.remove("max_position_leverage");
            // 决策模式与多席位议会已彻底移除；清掉旧库残留字段，避免参数页/API 再出现。
            out.remove("mode");
            out.remove("personas");
            // 费用/月度预算已移除；老库残留键不再透出或参与运行时。
            out.remove("monthly_budget_usd");
        }
        _ => {}
    }
    Value::Object(out)
}

fn normalize_mode(mode: &str) -> &str {
    if mode == "live" {
        "live"
    } else {
        "demo"
    }
}

fn deep_merge(base: &mut Value, patch: &Value) {
    let Some(patch) = patch.as_object() else {
        return;
    };
    let Some(base) = base.as_object_mut() else {
        return;
    };
    for (key, value) in patch {
        if value.is_object() && base.get(key).is_some_and(|v| v.is_object()) {
            deep_merge(base.get_mut(key).unwrap(), value);
        } else {
            base.insert(key.clone(), value.clone());
        }
    }
}

/// 已下线的配置项：老客户端再次提交也不能把它写回库。
fn drop_removed_keys(group: &str, value: &mut Value) {
    if group == "strategy" {
        if let Some(object) = value.as_object_mut() {
            for key in [
                "weight_trend",
                "weight_momentum",
                "weight_volume",
                "weight_funding",
                "weight_oi",
                "adx_filter",
                "adx_min",
                "mr_window",
                "mr_z_entry",
                "mr_min_risk_reward",
                "mr_block_in_trend",
                "mr_trend_gap_pct",
                "rsi_adaptive",
                "adx_period",
            ] {
                object.remove(key);
            }
        }
    }
    if group == "risk" {
        if let Some(object) = value.as_object_mut() {
            for key in [
                "default_leverage",
                "trend_global_stop_mult",
                "local_leverage_base",
                "local_leverage_score_weight",
                "atr_leverage_enabled",
                "atr_leverage_buffer_pct",
                "atr_leverage_min",
                "atr_leverage_max",
                "max_daily_entries",
                "global_stop_loss_pct",
                "global_take_profit_pct",
                "adl_reduce_score_pct",
                "adl_reduce_ratio",
                "adl_reduce_cooldown_minutes",
                "liquidation_risk_enabled",
                "liquidation_cascade_min_usd",
                "liquidation_cascade_volume_ratio",
                "liquidation_cascade_ratio",
                "liquidation_cascade_slippage_mult",
                "liquidation_cascade_reduce_ratio",
                "liquidation_cascade_cooldown_minutes",
                "liquidation_cascade_oi_drop_pct",
                "liquidation_cascade_price_move_pct",
                "settlement_avoid_minutes",
                "max_drawdown_pct",
                "consecutive_loss_limit",
                "cooldown_minutes",
                "range_cooldown_minutes",
                "strategy_stop_loss_limit",
                "strategy_stop_loss_window_minutes",
                "strategy_low_profit_min_trades",
                "strategy_low_profit_threshold",
                "strategy_cooldown_minutes",
                "min_equity_usdt",
                "tradfi_entry_enabled",
                "auto_protect_external",
                "min_notional_buffer",
                "fee_rate_taker",
                "fee_rate_maker",
                "max_order_rtt_ms",
            ] {
                object.remove(key);
            }
        }
    }
    if group == "ai" {
        if let Some(object) = value.as_object_mut() {
            object.remove("require_agreement");
            object.remove("veto_only");
            object.remove("allow_ai_override");
            object.remove("monthly_budget_usd");
        }
    }
    if group == "evolution" {
        if let Some(object) = value.as_object_mut() {
            object.remove("batch_review_size");
        }
    }
}

/// 当前审计操作者：单管理员系统直接取 security.username，缺失时回退 admin。
pub(crate) fn current_username(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT value FROM app_settings WHERE key='security'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .and_then(|value| {
        value
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .map(|name| name.trim().to_string())
    .filter(|name| !name.is_empty())
    .unwrap_or_else(|| "admin".to_string())
}

/// 写入配置组、记录审计差异并生成响应体。
fn save_group(
    conn: &rusqlite::Connection,
    group: &str,
    candidate: &Value,
    before: &Value,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let payload = serde_json::to_string(candidate).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES(?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (group, &payload, crate::now()),
    )
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "detail": error.to_string() }).into(),
        )
    })?;
    let changes = diff(
        group,
        before.as_object().unwrap_or(&Map::new()),
        candidate.as_object().unwrap_or(&Map::new()),
    );
    if !changes.is_empty() {
        let blob = serde_json::to_string(&changes).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "INSERT INTO settings_audit(ts, user, group_name, changes, ip) VALUES(?1, ?2, ?3, ?4, '')",
            (crate::now(), current_username(conn), group, &blob),
        )
        .ok();
    }
    let warnings = if group == "risk" {
        risk_warnings(conn, candidate)
    } else {
        Vec::new()
    };
    Ok(json!({
        "ok": true,
        "group": group,
        "data": candidate,
        "changed": changes.keys().cloned().collect::<Vec<_>>(),
        "warnings": warnings,
    })
    .into())
}

/// 只记变化的字段。命中注册表敏感词的值写成 "***"，审计日志不能变成泄密源。
fn diff(
    group: &str,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> BTreeMap<String, Value> {
    let mut changes = BTreeMap::new();
    for (key, new) in after {
        let old = before.get(key).cloned().unwrap_or(Value::Null);
        if &old == new {
            continue;
        }
        changes.insert(
            key.clone(),
            json!({ "from": mask(group, key, &old), "to": mask(group, key, new) }),
        );
    }
    changes
}

fn mask(group: &str, key: &str, value: &Value) -> Value {
    if crate::param_registry::is_sensitive(group, key) {
        json!("***")
    } else {
        value.clone()
    }
}

static DEFAULTS: OnceLock<Value> = OnceLock::new();

fn all_defaults() -> &'static Value {
    DEFAULTS.get_or_init(|| {
        serde_json::from_str(crate::config::DEFAULT_SETTINGS_JSON).unwrap_or_else(|_| json!({}))
    })
}

pub(crate) fn defaults_of(name: &str) -> Value {
    all_defaults()
        .get(name)
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn validate(group: &str, value: &Value) -> Result<(), String> {
    // 字段缺失沿用默认值；字段存在却不是数字时必须拒绝：
    // 否则 "max_leverage":"3" 也能通过校验，运行期 as_f64 拿不到值会回落默认上限，
    // 风控参数被静默放宽，用户却以为已经收紧。
    // 范围来自注册表，避免这里和 AI 目录各维护一份边界。
    let Some(object) = value.as_object() else {
        return Ok(());
    };

    for (key, candidate) in object {
        let Some(meta) = crate::param_registry::find(group, key) else {
            continue;
        };
        if candidate.is_null() {
            continue;
        }
        let actual = crate::param_registry::kind_of(candidate);
        if actual != meta.kind {
            return Err(format!("{key}: 类型应为 {}", meta.kind));
        }

        let (Some(low), Some(high)) = (meta.min, meta.max) else {
            continue;
        };
        match candidate {
            Value::Number(number) => match number.as_f64() {
                Some(number) if number.is_finite() && (low..=high).contains(&number) => {}
                _ => return Err(format!("{key}: 超出取值范围")),
            },
            _ => return Err(format!("{key}: 必须是数字")),
        }
    }
    if group == "exit_model" {
        crate::exit_model::config::validate(value)?;
    }
    Ok(())
}

/// 跨组校验：指标周期不能超过引擎实际 K 线窗口，换池扫描的 K 线数必须大于 ATR 周期。
///
/// 这些组合不会让进程崩溃，但会让信号内核或换池扫描静默地完全不出结果，
/// 必须挡在保存前，而不是在内核里悄悄收缩窗口改变策略数值。
pub(crate) fn validate_indicator_windows(strategy: &Value, data: &Value) -> Result<(), String> {
    let available = crate::providers::SNAPSHOT_KLINE_LIMIT.saturating_sub(1);
    let (_, ema_slow) = crate::param_registry::ema_periods(strategy);
    if ema_slow > available {
        return Err(format!(
            "ema_slow={ema_slow} 超过引擎可用 K 线窗口 {available}，信号内核会完全不出信号"
        ));
    }

    let atr_period = crate::param_registry::strategy_int(strategy, "atr_period").unwrap_or(14);
    let kline_limit = data["kline_limit"].as_f64().unwrap_or(200.0);
    if !kline_limit.is_finite() || kline_limit < 20.0 {
        return Err(format!(
            "kline_limit={kline_limit} 低于换池扫描所需的最小 K 线数 20"
        ));
    }
    let kline_limit = kline_limit as usize;
    if kline_limit <= atr_period {
        return Err(format!(
            "kline_limit={kline_limit} 必须大于 atr_period={atr_period}，否则换池扫描拿不到 ATR，所有标的会被判为数据无效"
        ));
    }
    Ok(())
}

fn validate_cross_group(
    conn: &rusqlite::Connection,
    group: &str,
    candidate: &Value,
) -> Result<(), String> {
    match group {
        "strategy" => validate_indicator_windows(candidate, &group_value(conn, "data")),
        "data" => validate_indicator_windows(&group_value(conn, "strategy"), candidate),
        _ => Ok(()),
    }
}

/// 供AI 调参物化时读取合并了默认值的完整配置快照。
pub(crate) fn group_value_public(conn: &rusqlite::Connection, name: &str) -> Value {
    group_value(conn, name)
}

pub(crate) fn rollback_param_change(conn: &rusqlite::Connection, id: i64) -> Result<(), String> {
    let _ = crate::schema::ensure_parameter_changes(conn);
    let (group, key, old_text, mode): (String, String, Option<String>, String) = conn
        .query_row(
            "SELECT group_name, key, old_value, mode FROM parameter_changes WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| format!("调参记录不存在: {error}"))?;
    let mut candidate = group_value(conn, &group);
    let current;
    {
        let object = candidate
            .as_object_mut()
            .ok_or_else(|| format!("{group} 配置不是对象"))?;
        current = object.get(&key).cloned().unwrap_or(Value::Null);
        match old_text {
            Some(text) => {
                let value: Value = serde_json::from_str(&text)
                    .map_err(|error| format!("旧值无法解析: {error}"))?;
                object.insert(key.clone(), value);
            }
            None => {
                object.remove(&key);
            }
        }
    }
    validate(&group, &candidate)?;
    let payload = serde_json::to_string(&candidate).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES(?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (&group, &payload, crate::now()),
    )
    .map_err(|error| error.to_string())?;
    let restored = candidate.get(&key).cloned().unwrap_or(Value::Null);
    let _ = conn.execute(
        "INSERT INTO parameter_changes(ts, group_name, key, old_value, new_value, reason, decision_id, mode, source) \
         VALUES(?1, ?2, ?3, ?4, ?5, '回滚 AI 调参', 0, ?6, 'rollback')",
        (
            crate::now(),
            &group,
            &key,
            serde_json::to_string(&current).unwrap_or_default(),
            serde_json::to_string(&restored).unwrap_or_default(),
            &mode,
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn fixture(path: &std::path::Path) -> Db {
        let _ = std::fs::remove_file(path);
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE settings_audit(id INTEGER PRIMARY KEY, ts INTEGER, user TEXT, group_name TEXT, changes TEXT, ip TEXT); \
             INSERT INTO app_settings VALUES('risk','{\"max_leverage\":50}',0); \
             INSERT INTO app_settings VALUES('engine','{\"mode\":\"paper\"}',0); \
             INSERT INTO settings_audit VALUES(1,100,'admin','risk','{\"max_leverage\":{\"from\":20,\"to\":50}}',''); \
             INSERT INTO settings_audit VALUES(2,200,'admin','engine','{\"mode\":{\"from\":\"demo\",\"to\":\"live\"}}','');",
        )
        .unwrap();
        drop(conn);
        Db::open(path.to_str().unwrap()).unwrap()
    }

    async fn put_settings(app: Router, group: &str, patch: &str) -> (StatusCode, Value) {
        crate::test_support::request_json(
            app,
            axum::http::Method::PUT,
            &format!("/api/v1/settings/{group}"),
            Some(format!("{{\"patch\":{patch}}}")),
        )
        .await
    }

    fn test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO app_settings(key,value,updated_at) VALUES('strategy','{\"entry_threshold\":0.3}',0)",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn validate_accepts_every_registered_bound() {
        for &(group, key, min, max, _) in crate::param_registry::RANGES {
            let mut lo = Map::new();
            lo.insert(key.to_string(), json!(min));
            assert!(
                validate(group, &Value::Object(lo)).is_ok(),
                "{group}.{key} 下界"
            );
            let mut hi = Map::new();
            hi.insert(key.to_string(), json!(max));
            assert!(
                validate(group, &Value::Object(hi)).is_ok(),
                "{group}.{key} 上界"
            );
        }
    }

    #[test]
    fn risk_warning_flags_worst_case_over_daily_limit() {
        let conn = test_conn();
        let risk = group_value(&conn, "risk");
        let warnings = risk_warnings(&conn, &risk);
        assert!(
            warnings
                .iter()
                .any(|warning| warning["code"] == "equity_risk_budget"),
            "默认保证金比例 × 最大杠杆 × 1% ATR × 最大持仓数应超过日亏上限"
        );
    }

    #[test]
    fn cleanup_removes_dead_keys_but_keeps_reverse_entry() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO app_settings(key,value,updated_at) \
             VALUES('engine','{\"reverse_entry\":true,\"mode\":\"live\",\"legacy_dead\":1}',0)",
            [],
        )
        .unwrap();
        for key in ["ai_tuning", "journal", "schema_version"] {
            conn.execute(
                "INSERT INTO app_settings(key,value,updated_at) VALUES(?1,'{}',0)",
                [key],
            )
            .unwrap();
        }
        for key in [
            "symbol_scan.candidate_streak",
            "symbol_scan.removed_until",
            "symbol_scan.added_at",
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES(?1,'{}',0)",
                [key],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
             VALUES('symbol_scan.last_result','{\"pending_confirm\":[{\"symbol\":\"AAA\"}],\"relaxed\":false}',0)",
            [],
        )
        .unwrap();
        cleanup_legacy_keys(&conn).unwrap();
        let strategy: Value = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT value FROM app_settings WHERE key='strategy'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert!(strategy.get("entry_threshold").is_none());
        let engine: Value = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT value FROM app_settings WHERE key='engine'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(engine["reverse_entry"], json!(true), "活的运行开关必须保留");
        assert!(engine.get("legacy_dead").is_none());
        assert_eq!(engine["mode"], json!("live"));
        let leftover_state: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM engine_state WHERE key IN \
                 ('symbol_scan.candidate_streak','symbol_scan.removed_until','symbol_scan.added_at')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leftover_state, 0, "换池滞后状态必须清理");
        let last: Value = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT value FROM engine_state WHERE key='symbol_scan.last_result'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert!(last.get("pending_confirm").is_none());
        assert_eq!(last["relaxed"], json!(false));
        for key in ["ai_tuning", "journal"] {
            let leftover: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM app_settings WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(leftover, 0, "旧设置分组 {key} 必须整行清理");
        }
        let schema_version: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM app_settings WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(schema_version, 1, "schema_version 是活元数据，必须保留");
    }

    #[test]
    fn restore_migration_switches_conditional_entries_back_to_market() {
        let conn = test_conn();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('engine','{\"order_type\":\"stop_market\"}',0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('strategy','{\"entry_trigger_mode\":\"structure_stop\"}',0)",
            [],
        )
        .unwrap();
        // test_conn 里的 schema::migrate 已经跑过一次回退并写入标记；
        // 删掉标记，模拟「升级前仍是条件市价」的旧库。
        conn.execute(
            "DELETE FROM engine_state WHERE key='migration.market_entry_restore_v1'",
            [],
        )
        .unwrap();
        cleanup_legacy_keys(&conn).unwrap();
        let read = |key: &str| -> Value {
            serde_json::from_str(
                &conn
                    .query_row(
                        "SELECT value FROM app_settings WHERE key=?1",
                        [key],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(read("engine")["order_type"], json!("market"));
        assert!(
            read("strategy").get("entry_trigger_mode").is_none(),
            "条件市价入场残留键必须被清理"
        );

        // 标记写入后幂等：再次启动不能因为默认值 market 而反复改写。
        cleanup_legacy_keys(&conn).unwrap();
        let marker: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='migration.market_entry_restore_v1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, "done");
    }

    #[test]
    fn stored_obsolete_top_level_keys_are_hidden_from_settings_reads() {
        let conn = test_conn();
        // test_conn 里 strategy 只存了已删除的 entry_threshold。
        let value = group_value(&conn, "strategy");
        assert!(
            value.get("entry_threshold").is_none(),
            "已删除字段不得出现在参数页/设置读取结果"
        );
        assert!(
            value.get("timeframe").is_some(),
            "当前默认字段必须正常合并返回"
        );
    }

    #[test]
    fn sensitive_mask_uses_the_same_registry() {
        assert_eq!(
            mask("system", "alert_webhook_url", &json!("https://x")),
            json!("***")
        );
        assert_eq!(mask("strategy", "ema_fast", &json!(9)), json!(9));
    }

    #[test]

    fn effects_are_computed_per_change_window() {
        let conn = test_conn();
        conn.execute_batch(
            "INSERT INTO trades(symbol,side,qty,entry_price,exit_price,leverage,notional,pnl,pnl_pct,roi_pct,fees,opened_at,closed_at,hold_seconds,exit_reason,ai_reason,signal_score,slippage_pct,mode,reviewed,review_note) VALUES
               ('BTCUSDT','LONG',1,1,1,1,1,10,0,0,0,0,150,0,'tp','',0,0,'demo',0,''),
               ('BTCUSDT','LONG',1,1,1,1,1,-5,0,0,0,0,250,0,'sl','',0,0,'demo',0,''),
               ('BTCUSDT','LONG',1,1,1,1,1,7,0,0,0,0,350,0,'tp','',0,0,'demo',0,''),
               ('BTCUSDT','LONG',1,1,1,1,1,99,0,0,0,0,150,0,'tp','',0,0,'live',0,'');
             INSERT INTO parameter_changes(ts,group_name,key,old_value,new_value,reason,decision_id,mode,source)
               VALUES(100,'strategy','entry_threshold','0.3','0.35','a',1,'demo','ai'),
                     (200,'strategy','ema_fast','9','12','b',2,'demo','ai'),
                     (300,'strategy','ema_fast','12','8','c',3,'demo','ai');",
        )
        .unwrap();
        let changes = vec![
            (1, 100, "demo".to_string()),
            (2, 200, "demo".to_string()),
            (3, 300, "demo".to_string()),
        ];
        let effects = effects_for_changes(&conn, &changes);
        assert_eq!(effects[&1]["trades"], 3);
        assert_eq!(effects[&1]["pnl"], 12.0);
        assert_eq!(effects[&2]["trades"], 2);
        assert_eq!(effects[&3]["trades"], 1);
        assert_eq!(effects[&1]["note"], EFFECT_NOTE);
    }

    #[test]
    fn rollback_restores_the_previous_value() {
        let conn = test_conn();
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.entry_threshold',0.5) WHERE key='strategy'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parameter_changes(ts, group_name, key, old_value, new_value, reason, decision_id, mode, source) \
             VALUES(1,'strategy','entry_threshold','0.3','0.5','测试',1,'demo','manual')",
            [],
        )
        .unwrap();
        let id: i64 = conn
            .query_row(
                "SELECT id FROM parameter_changes ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        rollback_param_change(&conn, id).unwrap();
        let stored: String = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(parsed["entry_threshold"], 0.3);
    }

    #[tokio::test]
    async fn catalog_route_returns_hidden_and_writable_fields() {
        let path = std::env::temp_dir().join("nq-settings-catalog.db");
        let db = fixture(&path);
        let app = Router::new().nest("/api/v1", routes()).with_state(db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/catalog")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert_eq!(
            body["groups"]["strategy"]["meta"]["range_entry_edge"]["visible"],
            json!(true),
            "{body}"
        );
        assert!(
            !body["groups"]["strategy"]["hidden"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "range_entry_edge"),
            "{body}"
        );
        assert!(!body.to_string().contains("api_key"));
    }

    #[tokio::test]
    async fn unknown_group_is_not_found_and_audit_is_newest_first() {
        let path = std::env::temp_dir().join("nq-settings-read.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let app = Router::new().nest("/api/v1", routes()).with_state(db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/audit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["items"][0]["group"], "engine", "新的在前");
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn legacy_default_leverage_patch_is_dropped() {
        let path = std::env::temp_dir().join("nq-settings-drop-leverage.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"patch":{"default_leverage":20,"min_leverage":2}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert!(
            body["data"].get("default_leverage").is_none(),
            "已下线的默认杠杆不能被旧客户端写回"
        );
        assert_eq!(body["data"]["min_leverage"], 2);
        let stored: String = db
            .lock()
            .query_row("SELECT value FROM app_settings WHERE key='risk'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let risk: Value = serde_json::from_str(&stored).unwrap();
        assert!(risk.get("default_leverage").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn patch_merges_defaults_and_masks_secrets_in_the_audit() {
        let path = std::env::temp_dir().join("nq-settings-write.db");
        let db = fixture(&path);
        let app = Router::new().nest("/api/v1", routes()).with_state(db);
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"patch":{"max_leverage":80,"live_api_secret_enc":"super-secret"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["data"]["max_leverage"], 80);
        assert_eq!(body["data"]["min_leverage"], 1, "未改的字段应保留默认值");
        let changed = body["changed"].as_array().unwrap();
        assert!(changed.iter().any(|v| v == "live_api_secret_enc"));

        let conn = rusqlite::Connection::open(&path).unwrap();
        let audit: String = conn
            .query_row(
                "SELECT changes FROM settings_audit ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(audit.contains("***"), "密钥字段必须脱敏");
        assert!(!audit.contains("super-secret"), "明文密钥不能进审计");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn legacy_paper_mode_reads_back_as_demo() {
        let path = std::env::temp_dir().join("nq-settings-legacy.db");
        let db = fixture(&path);
        let app = Router::new().nest("/api/v1", routes()).with_state(db);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/engine")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["data"]["mode"], "demo", "旧库 paper 应迁移为 demo");
        assert_eq!(
            body["data"]["max_symbols_per_cycle"], 12,
            "缺字段回退默认值"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn saving_ema_period_is_persisted() {
        let path = std::env::temp_dir().join("nq-settings-ema-window.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let (status, body) = put_settings(app, "strategy", r#"{"ema_slow":200}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["ema_slow"], 200, "恢复的参数应可写回: {body}");
        let raw: String = db
            .lock()
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let stored: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored["ema_slow"], 200, "恢复的参数应落库: {stored}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn atr_period_validates_kline_limit() {
        let path = std::env::temp_dir().join("nq-settings-scan-window.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let (status, body) = put_settings(app.clone(), "strategy", r#"{"atr_period":50}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["atr_period"], 50, "{body}");
        let (status, body) = put_settings(app.clone(), "data", r#"{"kline_limit":20}"#).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "kline_limit 必须大于 atr_period: {body}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn out_of_range_leverage_is_rejected_and_value_stays() {
        let path = std::env::temp_dir().join("nq-settings-range.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"patch":{"max_leverage":150}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = crate::test_support::response_json(response).await;
        assert!(
            body["detail"].as_str().unwrap().contains("超出取值范围"),
            "{body}"
        );
        let stored: String = db
            .lock()
            .query_row("SELECT value FROM app_settings WHERE key='risk'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            stored.contains("\"max_leverage\":50"),
            "非法值整体拒绝，库内不变: {stored}"
        );
        assert!(!stored.contains("150"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_valid_write_is_visible_immediately_and_audited() {
        let path = std::env::temp_dir().join("nq-settings-hot.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"patch":{"max_leverage":80}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/risk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["data"]["max_leverage"], 80, "写入后立即生效");
        let (ts, user, changes): (i64, String, String) = db
            .lock()
            .query_row(
                "SELECT ts, user, changes FROM settings_audit ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(ts > 0, "审计必须带时间");
        assert_eq!(user, "admin", "审计必须记录当前管理员而非空字符串");
        assert!(
            changes.contains("50") && changes.contains("80"),
            "审计记录旧值与新值: {changes}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn every_default_group_is_exposed_by_the_settings_api() {
        let defaults = all_defaults().as_object().unwrap();
        for group in defaults.keys() {
            assert!(
                GROUPS.contains(&group.as_str()),
                "{group} 在 default_settings.json 中但未加入 GROUPS，接口会 404"
            );
        }
    }

    #[test]
    fn defaults_cover_every_group_and_risk_leverage_is_present() {
        assert_eq!(
            GROUPS.len(),
            all_defaults().as_object().unwrap().len(),
            "GROUPS 必须与 default_settings.json 的组数一致"
        );
        for group in GROUPS {
            let value = defaults_of(group);
            assert!(
                value.as_object().is_some_and(|object| !object.is_empty()),
                "{group} 必须有可见默认值"
            );
        }
        let strategy = defaults_of("strategy");
        assert!(strategy.get("ai_review_enabled").is_none());
        assert!(strategy.get("leverage_min").is_none());
        let risk = defaults_of("risk");
        assert_eq!(risk["min_leverage"], 1);
        assert_eq!(risk["max_leverage"], 100);
        assert!(
            risk.get("default_leverage").is_none(),
            "杠杆改由 AI 在上下限内给出，不再有默认杠杆"
        );
    }

    #[tokio::test]
    async fn reset_strategy_writes_defaults_and_security_keeps_credentials() {
        let path = std::env::temp_dir().join("nq-settings-reset.db");
        let db = fixture(&path);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO app_settings VALUES('strategy','{\"mode\":\"trend\"}',0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO app_settings VALUES('security','{\"username\":\"root\",\"password_hash\":\"hash\",\"token_version\":7,\"password_is_default\":true}',0)",
                [],
            )
            .unwrap();
        }
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/settings/strategy/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert!(body["data"].get("mode").is_none());
        assert_eq!(body["data"]["timeframe"], "4h");

        let stored: String = db
            .lock()
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !stored.contains("\"fusion\""),
            "重置不应再写回旧策略 mode: {stored}"
        );
        assert!(
            !stored.contains("\"mr_z_entry\""),
            "重置后不应残留已下线的均值回归字段: {stored}"
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/settings/security/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["data"]["username"], "root");
        assert_eq!(body["data"]["password_hash"], "hash");
        assert_eq!(body["data"]["token_version"], 7);
        assert_eq!(body["data"]["session_ttl_hours"], 12);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn non_numeric_risk_value_is_rejected_instead_of_silently_falling_back() {
        let path = std::env::temp_dir().join("nq-settings-type.db");
        let db = fixture(&path);
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"patch":{"max_leverage":"3"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "字符串形式的风控参数不能绕过数值校验"
        );
        let stored: String = db
            .lock()
            .query_row("SELECT value FROM app_settings WHERE key='risk'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            stored.contains("\"max_leverage\":50"),
            "非法类型整体拒绝，库内保持原值: {stored}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_failed_settings_write_returns_500_instead_of_panicking() {
        let path = std::env::temp_dir().join("nq-settings-write-fail.db");
        let db = fixture(&path);
        db.lock()
            .execute_batch(
                "CREATE TRIGGER reject_settings BEFORE UPDATE ON app_settings \
                 BEGIN SELECT RAISE(ABORT, 'write rejected'); END;",
            )
            .unwrap();
        let app = Router::new().nest("/api/v1", routes()).with_state(db);
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings/risk")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"patch":{"max_leverage":80}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "落库失败必须返回 500，不能用 expect 把请求打成 panic"
        );
        let _ = std::fs::remove_file(&path);
    }
}
