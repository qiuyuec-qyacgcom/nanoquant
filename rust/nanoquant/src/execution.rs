use crate::manage::ManageAction;
use rusqlite::{Connection, OptionalExtension, Transaction};

/// 全局冷却在 `cooldowns` 里的哨兵 symbol，与 runtime 的入口检查共用同一口径。
pub(crate) const GLOBAL_COOLDOWN_SYMBOL: &str = "__global__";

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct DemoFill {
    pub client_order_id: String,
    pub exchange_order_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub reduce_only: bool,
    pub reason: String,
    /// 指定要结算的本地仓位；多腿同 symbol+side 时靠它避免平错腿。
    pub position_id: Option<i64>,
}

pub(crate) fn apply_demo_fill(
    conn: &Connection,
    mode: &str,
    now: i64,
    fee_rate: f64,
    fill: &DemoFill,
) -> Result<(bool, Option<i64>), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let applied = apply_demo_fill_tx(&tx, mode, now, fee_rate, fill)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(applied)
}

pub(crate) fn apply_demo_fill_tx(
    tx: &Transaction<'_>,
    mode: &str,
    now: i64,
    fee_rate: f64,
    fill: &DemoFill,
) -> Result<(bool, Option<i64>), String> {
    if mode != "demo" {
        return Err("模拟成交只能落在 demo 环境".into());
    }
    apply_fill_tx(tx, mode, now, fee_rate, fill)
}

/// 实盘成交结算：订单行已在提交前写好，这里只推进状态并减仓。
pub(crate) fn apply_live_fill_tx(
    tx: &Transaction<'_>,
    mode: &str,
    now: i64,
    fee_rate: f64,
    fill: &DemoFill,
) -> Result<(bool, Option<i64>), String> {
    if mode != "live" {
        return Err("实盘成交只能落在 live 环境".into());
    }
    apply_fill_tx(tx, mode, now, fee_rate, fill)
}

/// 成交结算的共用实现。幂等靠订单状态：已经是 FILLED 的行不再重复减仓。
/// 返回值是本笔新产生的成交 id，供平仓后触发复盘；重复结算返回 None。
fn apply_fill_tx(
    tx: &Transaction<'_>,
    mode: &str,
    now: i64,
    fee_rate: f64,
    fill: &DemoFill,
) -> Result<(bool, Option<i64>), String> {
    if mode.is_empty() || !fill.reduce_only || !fill.price.is_finite() || fill.price <= 0.0 {
        return Err("成交参数无效".into());
    }
    if !fee_rate.is_finite() || !(0.0..=0.01).contains(&fee_rate) {
        return Err("成交手续费率无效".into());
    }
    let existing: Option<String> = tx
        .query_row(
            "SELECT status FROM orders WHERE client_order_id=?1 AND mode=?2",
            (&fill.client_order_id, mode),
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if existing.as_deref() == Some("FILLED") {
        return Ok((false, None));
    }
    let position = if let Some(position_id) = fill.position_id {
        tx.query_row(
            "SELECT id, qty, entry_price, opened_at, COALESCE(peak_price,0), COALESCE(trough_price,0) FROM positions WHERE id=?1 AND mode=?2 AND status='open'",
            (position_id, mode),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                ))
            },
        )
    } else {
        tx.query_row(
            "SELECT id, qty, entry_price, opened_at, COALESCE(peak_price,0), COALESCE(trough_price,0) FROM positions WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' ORDER BY id LIMIT 1",
            (&fill.symbol, if fill.side == "SELL" { "long" } else { "short" }, mode),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                ))
            },
        )
    }
    .map_err(|error| error.to_string())?;
    if !position.1.is_finite() || position.1 <= 0.0 || !fill.qty.is_finite() || fill.qty <= 0.0 {
        return Err("成交数量无效".into());
    }
    // 交易所回报优先，但本地账本只减到 0。多出来的部分说明账本已经漂移，
    // 写负仓位只会让后面的风控算出更大的错，交给对账去修。
    let qty = fill.qty.min(position.1);
    let pnl = (fill.price - position.2) * qty * if fill.side == "SELL" { 1.0 } else { -1.0 };
    let fee = fill.price * qty * fee_rate;
    let entry_fee = position_entry_fee(tx, position.0);
    let entry_fee_share = if position.1 > 0.0 {
        entry_fee * (qty / position.1).clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !pnl.is_finite() || !fee.is_finite() || !entry_fee_share.is_finite() {
        return Err("成交盈亏无效".into());
    }
    let position_side = if fill.side == "SELL" { "long" } else { "short" };
    let position_features = position_features(tx, position.0);
    let features = exit_evidence_features(
        position_side,
        position.2,
        position.4,
        position.5,
        position_features.as_deref(),
        &fill.reason,
    );
    let trade_id = record_trade(
        tx,
        mode,
        &fill.symbol,
        position_side,
        position.2,
        position.3,
        qty,
        fill.price,
        pnl,
        now,
        &fill.reason,
        features.as_deref(),
        fee,
        entry_fee_share,
    )?;
    if existing.is_some() {
        // 提交前已经写过 SUBMITTING 行：这里只推进状态，不能插第二条。
        tx.execute(
            "UPDATE orders SET ts=?1, status='FILLED', price=?2, qty=?3, exchange_order_id=?4 WHERE client_order_id=?5 AND mode=?6",
            (now, fill.price, fill.qty, &fill.exchange_order_id, &fill.client_order_id, mode),
        )
        .map_err(|error| error.to_string())?;
    } else {
        tx.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) VALUES(?1,?2,?3,'MARKET',?4,?5,'FILLED',?6,?7,?8,1,?9,0)",
            (now, &fill.symbol, &fill.side, fill.qty, fill.price, &fill.reason, &fill.client_order_id, &fill.exchange_order_id, mode),
        ).map_err(|error| error.to_string())?;
    }
    write_close(
        tx,
        position.0,
        position.1,
        qty,
        fill.price,
        now,
        &fill.reason,
        pnl,
        fee,
        entry_fee_share,
    )?;
    if let Some(id) = trade_id {
        // 老库没有 trade_id 列时只跳过回填，成交本身已落库。
        let _ = tx.execute(
            "UPDATE positions SET trade_id=?1 WHERE id=?2",
            (id, position.0),
        );
        // 决策溯源：成交继承开仓时的 decision_id，让「信号→订单→持仓→成交」
        // 用同一个 ID 串起来；旧库/测试夹具缺列时忽略。
        let _ = tx.execute(
            "UPDATE trades SET decision_id=(SELECT decision_id FROM positions WHERE id=?1) WHERE id=?2",
            (position.0, id),
        );
    }
    Ok((true, trade_id))
}

/// 用持仓峰值/谷值换算 MFE/MAE 百分比。缺峰值或谷值时返回 0，不能用
/// 开仓价硬凑，否则会把「没有观测」写成「零波动」。
fn exit_quality_pcts(side: &str, entry: f64, peak: f64, trough: f64) -> (f64, f64) {
    if entry <= 0.0 || !entry.is_finite() || peak <= 0.0 || trough <= 0.0 {
        return (0.0, 0.0);
    }
    let (mfe, mae) = if side == "short" {
        (
            (entry - trough) / entry * 100.0,
            (peak - entry) / entry * 100.0,
        )
    } else {
        (
            (peak - entry) / entry * 100.0,
            (entry - trough) / entry * 100.0,
        )
    };
    if !mfe.is_finite() || !mae.is_finite() {
        return (0.0, 0.0);
    }
    (mfe.max(0.0), mae.max(0.0))
}

/// 把成交回报的 reason 归一到离场机制标签。未识别的非空原因原样保留，
/// 便于后续补映射时仍能看到真实来源。
fn exit_cause_for_reason(reason: &str) -> String {
    match reason.trim() {
        "stop_loss" | "global_stop_loss" | "sl" => "hard_stop".to_string(),
        "take_profit" | "global_take_profit" | "roi_target" | "tp" => "momentum_tp".to_string(),
        "trailing" | "trailing_stop" | "trailing_stop_lock_profit" => "trailing_stop".to_string(),
        "invalidation" => "ai_close".to_string(),
        "model_exit" | "model_reduce" => "model_exit".to_string(),
        "partial" | "scale_out" => "scale_out".to_string(),
        "time" | "time_stop" => "time_stop".to_string(),
        "breakeven" => "breakeven".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => String::new(),
    }
}

fn round_pct(value: f64) -> f64 {
    (value * 10000.0).round() / 10000.0
}

/// 把开仓现场快照与离场证据合并成一个 JSON 对象。开仓快照单独克隆进
/// `entry_snapshot`，这样后续即使其它字段被覆盖，也能追溯决策现场。
fn merge_exit_quality_features(
    raw: Option<&str>,
    (mfe_pct, mae_pct): (f64, f64),
    reason: &str,
) -> Option<String> {
    let original = raw
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let entry_snapshot = original.clone();
    let mut merged = original;
    let object = merged.as_object_mut()?;
    object.insert("mfe_pct".into(), serde_json::json!(round_pct(mfe_pct)));
    object.insert("mae_pct".into(), serde_json::json!(round_pct(mae_pct)));
    object.insert(
        "exit_cause".into(),
        serde_json::json!(exit_cause_for_reason(reason)),
    );
    object.insert(
        "exit_reason_source".into(),
        serde_json::json!("fill_reason"),
    );
    object.insert("entry_snapshot".into(), entry_snapshot);
    serde_json::to_string(&merged).ok()
}

/// 平仓时统一生成的离场证据：由开仓现场快照、峰谷价与离场原因拼装。
/// 成交、手动平仓、对账补记都必须走这里，避免三处口径漂移。
fn exit_evidence_features(
    side: &str,
    entry: f64,
    peak: f64,
    trough: f64,
    features: Option<&str>,
    reason: &str,
) -> Option<String> {
    merge_exit_quality_features(
        features,
        exit_quality_pcts(side, entry, peak, trough),
        reason,
    )
}

/// 决策时写入的持仓 features。旧库/测试库可能没有该列。
fn position_features(tx: &Transaction<'_>, position_id: i64) -> Option<String> {
    tx.query_row(
        "SELECT features FROM positions WHERE id=?1",
        [position_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

/// 开仓时预扣的手续费。旧库/测试夹具没有该列时按 0 处理；
/// 读取失败同样按 0，不能因为缺列让整笔平仓失败。
fn position_entry_fee(tx: &Transaction<'_>, position_id: i64) -> f64 {
    if !crate::db::column_exists(tx, "positions", "entry_fee") {
        return 0.0;
    }
    tx.query_row(
        "SELECT COALESCE(entry_fee,0) FROM positions WHERE id=?1",
        [position_id],
        |row| row.get::<_, f64>(0),
    )
    .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
struct PositionAiMeta {
    leverage: f64,
    signal_score: f64,

    reason: String,
    action: String,
    scale: f64,
    reviewed: bool,
    provider: String,
    model: String,
    prompt_profile: String,
    latency_ms: i64,
}

impl Default for PositionAiMeta {
    fn default() -> Self {
        Self {
            leverage: 1.0,
            signal_score: 0.0,

            reason: String::new(),
            action: String::new(),
            scale: 0.0,
            reviewed: false,
            provider: String::new(),
            model: String::new(),
            prompt_profile: String::new(),
            latency_ms: 0,
        }
    }
}

/// 成交继承开仓时的 AI 结论。旧库/测试夹具没有 AI 专列时回退到旧字段，
/// 但 `ai_reason` 为空就保持为空——绝不能用退出原因冒充 AI 理由。
fn position_ai_meta(
    tx: &Transaction<'_>,
    symbol: &str,
    position_side: &str,
    mode: &str,
) -> PositionAiMeta {
    if crate::db::column_exists(tx, "positions", "ai_action") {
        let row = tx
            .query_row(
                "SELECT COALESCE(leverage,1.0), COALESCE(signal_score,0.0), \
                 COALESCE(ai_reason,''), COALESCE(ai_action,''), COALESCE(ai_scale,0), COALESCE(ai_reviewed,0), \
                 COALESCE(ai_provider,''), COALESCE(ai_model,''), COALESCE(ai_prompt_profile,''), \
                 COALESCE(ai_latency_ms,0) \
                 FROM positions WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' ORDER BY id LIMIT 1",
                (symbol, position_side, mode),
                |row| {
                    Ok(PositionAiMeta {
                        leverage: row.get(0)?,
                        signal_score: row.get(1)?,
                        reason: row.get(2)?,
                        action: row.get(3)?,
                        scale: row.get(4)?,
                        reviewed: row.get::<_, i64>(5)? != 0,
                        provider: row.get(6)?,
                        model: row.get(7)?,
                        prompt_profile: row.get(8)?,
                        latency_ms: row.get(9)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten();
        if let Some(meta) = row {
            return meta;
        }
    }
    tx.query_row(
        "SELECT COALESCE(leverage,1.0), COALESCE(signal_score,0.0), \
         COALESCE(ai_reason,'') \
         FROM positions WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' \
         ORDER BY id LIMIT 1",
        (symbol, position_side, mode),
        |row| {
            Ok(PositionAiMeta {
                leverage: row.get(0)?,
                signal_score: row.get(1)?,
                reason: row.get(2)?,
                ..PositionAiMeta::default()
            })
        },
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// 补记一笔已发生的平仓：写成交表、改仓位，不写委托。
///
/// 交易所侧条件单成交时我们没发过任何请求，凭空插一条订单行只会让
/// 订单流水与交易所对不上；成交表才是这笔盈亏的归属。
#[derive(Debug, Clone)]
struct PositionContext {
    regime: String,
    sub_regime: String,
    strategy_type: String,
    metrics: Option<String>,
}

impl Default for PositionContext {
    fn default() -> Self {
        Self {
            regime: "unknown".to_string(),
            sub_regime: "unknown".to_string(),
            strategy_type: "unknown".to_string(),
            metrics: None,
        }
    }
}

fn position_context(
    tx: &Transaction<'_>,
    symbol: &str,
    position_side: &str,
    mode: &str,
) -> PositionContext {
    if !crate::db::column_exists(tx, "positions", "strategy_type") {
        return PositionContext::default();
    }
    tx.query_row(
        "SELECT COALESCE(regime,'unknown'), COALESCE(sub_regime,'unknown'), \
         COALESCE(strategy_type,'unknown'), regime_metrics \
         FROM positions WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' \
         ORDER BY id LIMIT 1",
        (symbol, position_side, mode),
        |row| {
            Ok(PositionContext {
                regime: row.get(0)?,
                sub_regime: row.get(1)?,
                strategy_type: row.get(2)?,
                metrics: row.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// NQ-Godkiller 反馈 JSONL 追加写入；单文件超过 16MB 后轮转为 `.1`，避免无限增长。
pub(crate) fn append_feedback_json<T: serde::Serialize>(
    path: &str,
    value: &T,
) -> std::io::Result<()> {
    const MAX_FEEDBACK_FILE_BYTES: u64 = 16 * 1024 * 1024;
    if let Some(parent) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= MAX_FEEDBACK_FILE_BYTES {
            let rotated = format!("{path}.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(path, &rotated);
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    use std::io::Write;
    let line = serde_json::to_string(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    writeln!(file, "{line}")
}

#[allow(clippy::too_many_arguments)]
fn record_trade(
    tx: &Transaction<'_>,
    mode: &str,
    symbol: &str,
    position_side: &str,
    entry_price: f64,
    opened_at: i64,
    qty: f64,
    exit_price: f64,
    pnl: f64,
    now: i64,
    reason: &str,
    features: Option<&str>,
    fee: f64,
    entry_fee: f64,
) -> Result<Option<i64>, String> {
    let total_fees = fee + entry_fee;
    let net_pnl = pnl - total_fees;
    if !total_fees.is_finite() || !net_pnl.is_finite() {
        return Err("成交费用无效".into());
    }
    let trades_table: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trades')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !trades_table {
        return Ok(None);
    }
    let columns = {
        let mut stmt = tx
            .prepare("PRAGMA table_info(trades)")
            .map_err(|e| e.to_string())?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| e.to_string())?;
        names
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let complete = [
        "symbol",
        "side",
        "qty",
        "entry_price",
        "exit_price",
        "pnl",
        "opened_at",
        "closed_at",
        "hold_seconds",
        "exit_reason",
        "mode",
    ]
    .iter()
    .all(|column| columns.iter().any(|name| name == column));
    if !complete {
        return Ok(None);
    }
    let full = [
        "leverage",
        "notional",
        "pnl_pct",
        "roi_pct",
        "fees",
        "ai_reason",
        "signal_score",
        "slippage_bps",
        "reviewed",
        "review_note",
        "features",
    ]
    .iter()
    .all(|column| columns.iter().any(|name| name == column));
    if full {
        let ai = position_ai_meta(tx, symbol, position_side, mode);
        let leverage = if ai.leverage.is_finite() && ai.leverage > 0.0 {
            ai.leverage
        } else {
            1.0
        };
        let notional = qty * entry_price;
        let pnl_pct = if notional.is_finite() && notional > 0.0 {
            net_pnl / notional * 100.0
        } else {
            0.0
        };
        let roi_pct = pnl_pct * leverage;
        let ai_reason = ai.reason.clone();
        let entry_slippage_bps = features
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| {
                value
                    .get("entry_slippage_bps")
                    .and_then(serde_json::Value::as_f64)
            })
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        let friction_bps = if notional.is_finite() && notional > 0.0 {
            total_fees / notional * 10_000.0 + entry_slippage_bps
        } else {
            0.0
        };
        let venue_sl_gap_bps = if reason.contains("stop")
            && entry_price.is_finite()
            && entry_price > 0.0
            && exit_price.is_finite()
        {
            tx.query_row(
                "SELECT COALESCE(sl_price,0) FROM positions \
                 WHERE symbol=?1 AND side=?2 AND mode=?3 ORDER BY id DESC LIMIT 1",
                (symbol, position_side, mode),
                |row| row.get::<_, f64>(0),
            )
            .ok()
            .filter(|sl| sl.is_finite() && *sl > 0.0)
            .map(|sl| (exit_price - sl).abs() / entry_price * 10_000.0)
            .unwrap_or(0.0)
        } else {
            0.0
        };
        let funding_paid = 0.0_f64;
        let ai_gate = features
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| value.get("ai_gate").cloned())
            .map(|value| value.to_string())
            .unwrap_or_default();
        tx.execute(
            "INSERT INTO trades(symbol,side,qty,entry_price,exit_price,leverage,notional,pnl,pnl_pct,roi_pct,fees,opened_at,closed_at,hold_seconds,exit_reason,ai_reason,signal_score,slippage_bps,mode,reviewed,review_note,features) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,0,'',?20)",
            rusqlite::params![
                symbol,
                position_side,
                qty,
                entry_price,
                exit_price,
                leverage,
                notional,
                net_pnl,
                pnl_pct,
                roi_pct,
                total_fees,
                opened_at,
                now,
                now.saturating_sub(opened_at),
                reason,
                ai_reason,
                ai.signal_score,
                0.0_f64,
                mode,
                features,
            ],
        )
        .map_err(|error| error.to_string())?;
        let trade_id = tx.last_insert_rowid();
        let friction_full = [
            "friction_bps",
            "venue_sl_gap_bps",
            "funding_paid",
            "ai_gate",
        ]
        .iter()
        .all(|column| columns.iter().any(|name| name == column));
        if friction_full {
            let _ = tx.execute(
                "UPDATE trades SET friction_bps=?1, venue_sl_gap_bps=?2, funding_paid=?3, ai_gate=?4 WHERE id=?5",
                (friction_bps, venue_sl_gap_bps, funding_paid, &ai_gate, trade_id),
            );
        }
        let ai_full = [
            "ai_action",
            "ai_scale",
            "ai_reviewed",
            "ai_provider",
            "ai_model",
            "ai_prompt_profile",
            "ai_latency_ms",
        ]
        .iter()
        .all(|column| columns.iter().any(|name| name == column));
        if ai_full {
            let _ = tx.execute(
                "UPDATE trades SET ai_action=?1, ai_scale=?2, ai_reviewed=?3, ai_provider=?4, \
                 ai_model=?5, ai_prompt_profile=?6, ai_latency_ms=?7 WHERE id=?8",
                (
                    &ai.action,
                    ai.scale,
                    i64::from(ai.reviewed),
                    &ai.provider,
                    &ai.model,
                    &ai.prompt_profile,
                    ai.latency_ms,
                    trade_id,
                ),
            );
        }
        let ctx = position_context(tx, symbol, position_side, mode);
        let ctx_full = ["regime", "sub_regime", "strategy_type", "regime_metrics"]
            .iter()
            .all(|column| columns.iter().any(|name| name == column));
        if ctx_full {
            let _ = tx.execute(
                "UPDATE trades SET regime=?1, sub_regime=?2, strategy_type=?3, regime_metrics=?4 \
                 WHERE id=?5",
                (
                    &ctx.regime,
                    &ctx.sub_regime,
                    &ctx.strategy_type,
                    ctx.metrics.as_deref(),
                    trade_id,
                ),
            );
        }
        return Ok(Some(trade_id));
    }
    tx.execute(
        "INSERT INTO trades(symbol,side,qty,entry_price,exit_price,pnl,opened_at,closed_at,hold_seconds,exit_reason,mode) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        (
            symbol,
            position_side,
            qty,
            entry_price,
            exit_price,
            net_pnl,
            opened_at,
            now,
            now.saturating_sub(opened_at),
            reason,
            mode,
        ),
    )
    .map_err(|error| error.to_string())?;
    let trade_id = tx.last_insert_rowid();
    if let Some(features) = features.filter(|_| columns.iter().any(|name| name == "features")) {
        tx.execute(
            "UPDATE trades SET features=?1 WHERE id=?2",
            (features, trade_id),
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(Some(trade_id))
}

fn write_close(
    tx: &Transaction<'_>,
    position_id: i64,
    qty_before: f64,
    qty_closed: f64,
    exit_price: f64,
    now: i64,
    reason: &str,
    pnl: f64,
    fee: f64,
    entry_fee: f64,
) -> Result<(), String> {
    let remaining = qty_before - qty_closed;
    if remaining <= 1e-12 {
        tx.execute(
            "UPDATE positions SET qty=0,status='closed',mark_price=?1,closed_at=?2,exit_price=?1,exit_reason=?3,\
             realized_pnl=COALESCE(realized_pnl,0)+?4,fees=COALESCE(fees,0)+?5 WHERE id=?6",
            (exit_price, now, reason, pnl - fee - entry_fee, fee, position_id),
        )
        .map_err(|e| e.to_string())?;
        record_nq_close_feedback(
            tx,
            position_id,
            qty_before,
            exit_price,
            pnl - fee - entry_fee,
            now,
            reason,
        );
        register_symbol_cooldown(tx, position_id, now, pnl - fee - entry_fee)?;
        // 连亏与全局冷却必须在平仓落账时就更新：交易所保护单触发、手动平仓
        // 都不经过主周期事务，靠主周期扫描「最近 2 秒」会永远漏掉这些亏损。
        register_global_loss_halt(tx, now, pnl - fee - entry_fee)?;
        // 策略级奖罚：窗口止损过多或近期平均亏损时只锁该策略，不影响其他策略。
        register_strategy_cooldown(tx, position_id, now)?;
        // 手动平仓：记录时间戳，下一轮不得复用同一根已收盘 K 线的旧信号重开。
        if reason == "manual" && crate::db::table_exists(tx, "engine_state") {
            let meta: Option<(String, String)> = tx
                .query_row(
                    "SELECT symbol,mode FROM positions WHERE id=?1",
                    [position_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((symbol, mode)) = meta {
                let key = format!("manual_exit_ts.{mode}.{symbol}");
                let _ = tx.execute(
                    "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,?3) \
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                    (
                        &key,
                        now.saturating_mul(1000).to_string(),
                        now,
                    ),
                );
            }
        }
    } else {
        tx.execute(
            "UPDATE positions SET qty=?1,mark_price=?2,partial_taken_at=?3,\
             realized_pnl=COALESCE(realized_pnl,0)+?4,fees=COALESCE(fees,0)+?5 WHERE id=?6",
            (
                remaining,
                exit_price,
                now,
                pnl - fee - entry_fee,
                fee,
                position_id,
            ),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn record_nq_close_feedback(
    tx: &Transaction<'_>,
    position_id: i64,
    qty_before: f64,
    exit_price: f64,
    pnl: f64,
    now: i64,
    reason: &str,
) {
    let Ok((symbol, side, entry_price, features)) = tx.query_row(
        "SELECT symbol,side,entry_price,COALESCE(features,'') FROM positions WHERE id=?1",
        [position_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    ) else {
        return;
    };
    let direction = nq_godkiller::Direction::parse(&side).unwrap_or(nq_godkiller::Direction::Flat);
    let value: serde_json::Value =
        serde_json::from_str(&features).unwrap_or(serde_json::Value::Null);
    let mut contributors: Vec<String> = value
        .pointer("/journal_snapshot/factor_scores")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get(0)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    if contributors.is_empty() {
        if let Some(name) = value
            .get("strategy_type")
            .and_then(serde_json::Value::as_str)
        {
            contributors.push(name.to_string());
        }
    }
    let signal_id = value
        .get("decision_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{symbol}-{now}"));
    let pnl_bps = if entry_price > 0.0 && qty_before > 0.0 {
        pnl / (entry_price * qty_before) * 10_000.0
    } else {
        0.0
    };
    let trade = nq_godkiller::ClosedTrade {
        signal_id,
        symbol,
        direction,
        entry_price,
        exit_price,
        pnl_bps,
        closed_at: now.saturating_mul(1000),
        contributors,
        market_snapshot: value,
        note: reason.to_string(),
    };
    let path = std::env::var("NQ_GODKILLER_CLOSE_FEEDBACK_FILE")
        .unwrap_or_else(|_| "data/research/nq-godkiller-closes.jsonl".into());
    let _ = append_feedback_json(&path, &trade);
}

fn register_symbol_cooldown(
    tx: &Transaction<'_>,
    position_id: i64,
    now: i64,
    trade_pnl: f64,
) -> Result<(), String> {
    let present: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cooldowns')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !present {
        return Ok(());
    }
    let (symbol, side): (String, String) = tx
        .query_row(
            "SELECT symbol,side FROM positions WHERE id=?1",
            [position_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let risk = crate::settings_api::group_value_public(tx, "risk");
    let base_minutes = risk["symbol_cooldown_minutes"]
        .as_i64()
        .unwrap_or(0)
        .clamp(0, 1440);
    // 震荡市止损后更容易被二次扫，使用更长的标的冷却。
    let regime = if crate::db::column_exists(tx, "positions", "regime") {
        tx.query_row(
            "SELECT COALESCE(regime,'') FROM positions WHERE id=?1",
            [position_id],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default()
    } else {
        String::new()
    };
    let range_minutes = risk["range_cooldown_minutes"]
        .as_i64()
        .unwrap_or(15)
        .clamp(0, 1440);
    let minutes = if regime.eq_ignore_ascii_case("range") {
        base_minutes.max(range_minutes)
    } else {
        base_minutes
    };
    // 该笔净盈亏口径：分批平仓时不能用 positions.realized_pnl 的累计值判断。
    if trade_pnl >= 0.0 {
        tx.execute(
            "DELETE FROM cooldowns WHERE symbol=?1 AND kind='symbol'",
            [&symbol],
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if minutes > 0 {
        tx.execute("INSERT INTO cooldowns(symbol,until_ts,reason,kind) VALUES(?1,?2,?3,'symbol') ON CONFLICT(symbol) DO UPDATE SET until_ts=excluded.until_ts,reason=excluded.reason,kind=excluded.kind WHERE cooldowns.until_ts<excluded.until_ts", (&symbol, now.saturating_add(minutes * 60), format!("本笔亏损 {trade_pnl:.4} USDT"))).map_err(|e| e.to_string())?;
        // 同标的同方向失败记忆：最近两笔该组合均亏损 → 该组合进入冷却。
        let consecutive_losses: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM (SELECT pnl FROM trades \
                 WHERE symbol=?1 AND side=?2 AND closed_at>=?3 \
                 ORDER BY closed_at DESC LIMIT 2) WHERE pnl<0",
                (&symbol, &side, now.saturating_sub(86_400)),
                |r| r.get(0),
            )
            .unwrap_or(0);
        if consecutive_losses >= 2 {
            let key = format!("{symbol}:{side}");
            tx.execute(
                "INSERT INTO cooldowns(symbol,until_ts,reason,kind) VALUES(?1,?2,?3,'symbol_side') \
                 ON CONFLICT(symbol) DO UPDATE SET until_ts=excluded.until_ts,reason=excluded.reason,kind=excluded.kind \
                 WHERE cooldowns.until_ts<excluded.until_ts",
                (
                    &key,
                    now.saturating_add(minutes * 60),
                    format!("{symbol} {side} 同向连续亏损 {consecutive_losses} 次"),
                ),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// 策略级冷却（Freqtrade Protections 风格）：窗口内止损过多或近期平均盈利
/// 为负时，只锁该策略的新开仓，不影响其他策略与已有仓位。
///
/// 必须在成交落库之后调用：本笔已经写进 `trades`，统计口径包含本笔。
fn register_strategy_cooldown(
    tx: &Transaction<'_>,
    position_id: i64,
    now: i64,
) -> Result<(), String> {
    if !crate::db::table_exists(tx, "cooldowns") || !crate::db::table_exists(tx, "trades") {
        return Ok(());
    }
    // 旧库可能还没有 strategy_type 列：没有归因维度就跳过策略级奖罚。
    if !crate::db::column_exists(tx, "positions", "strategy_type") {
        return Ok(());
    }
    let (strategy_type, mode): (String, String) = tx
        .query_row(
            "SELECT COALESCE(strategy_type,''), mode FROM positions WHERE id=?1",
            [position_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    if strategy_type.trim().is_empty() {
        return Ok(());
    }
    let risk = crate::settings_api::group_value_public(tx, "risk");
    let cooldown_minutes = risk["strategy_cooldown_minutes"]
        .as_i64()
        .unwrap_or(30)
        .clamp(0, 1440);
    if cooldown_minutes <= 0 {
        return Ok(());
    }
    let stop_limit = risk["strategy_stop_loss_limit"]
        .as_i64()
        .unwrap_or(3)
        .clamp(0, 100);
    let stop_window = risk["strategy_stop_loss_window_minutes"]
        .as_i64()
        .unwrap_or(120)
        .clamp(1, 1440);
    let low_min = risk["strategy_low_profit_min_trades"]
        .as_i64()
        .unwrap_or(8)
        .clamp(0, 100);
    let low_threshold = risk["strategy_low_profit_threshold"]
        .as_f64()
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let mut trigger = None;
    if stop_limit > 0 {
        let stops: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM trades WHERE strategy_type=?1 AND mode=?2 \
                 AND closed_at>=?3 AND exit_reason IN ('stop_loss','global_stop_loss')",
                (&strategy_type, &mode, now.saturating_sub(stop_window * 60)),
                |row| row.get(0),
            )
            .unwrap_or(0);
        if stops >= stop_limit {
            trigger = Some(format!(
                "策略 {strategy_type} {stop_window} 分钟内止损 {stops} 次"
            ));
        }
    }
    if trigger.is_none() && low_min > 0 {
        let (count, avg): (i64, f64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(AVG(pnl),0) FROM (\
                 SELECT pnl FROM trades WHERE strategy_type=?1 AND mode=?2 \
                 ORDER BY closed_at DESC LIMIT ?3)",
                (&strategy_type, &mode, low_min),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((0, 0.0));
        if count >= low_min && avg <= low_threshold {
            trigger = Some(format!(
                "策略 {strategy_type} 最近 {count} 笔平均 {avg:.4} USDT"
            ));
        }
    }
    let Some(reason) = trigger else {
        return Ok(());
    };
    let key = format!("{}{strategy_type}", "strategy:");
    tx.execute(
        "INSERT INTO cooldowns(symbol,until_ts,reason,kind) VALUES(?1,?2,?3,'strategy') \
         ON CONFLICT(symbol) DO UPDATE SET until_ts=excluded.until_ts,reason=excluded.reason,kind=excluded.kind \
         WHERE cooldowns.until_ts<excluded.until_ts",
        (&key, now.saturating_add(cooldown_minutes * 60), reason),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 连亏计数、冷静期与全局冷却：在平仓落账的同一事务里更新。
///
/// 不能依赖主周期回扫 `closed_at >= now - 2s`：交易所保护单触发走 15 秒对账
/// 平仓、手动平仓走 EngineControl，都落在主周期事务之外，回扫永远看不到，
/// 连亏熔断因此不会触发。
fn register_global_loss_halt(tx: &Transaction<'_>, now: i64, trade_pnl: f64) -> Result<(), String> {
    let state_ready = crate::db::table_exists(tx, "engine_state");
    let cooldown_ready = crate::db::table_exists(tx, "cooldowns");
    if !state_ready && !cooldown_ready {
        return Ok(());
    }
    let risk = crate::settings_api::group_value_public(tx, "risk");
    let limit = risk["consecutive_loss_limit"].as_i64().unwrap_or(0);
    let cooldown_seconds = risk["cooldown_minutes"]
        .as_i64()
        .unwrap_or(0)
        .clamp(0, 1440)
        * 60;
    if state_ready {
        let mut consecutive: i64 = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key='consecutive_losses'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if trade_pnl < 0.0 {
            consecutive = consecutive.saturating_add(1);
        } else {
            consecutive = 0;
            tx.execute("DELETE FROM engine_state WHERE key='loss_halt_until'", [])
                .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO engine_state(key,value,updated_at) VALUES('consecutive_losses',?1,?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            (consecutive.to_string(), now),
        )
        .map_err(|e| e.to_string())?;
        if trade_pnl < 0.0 && limit > 0 && consecutive >= limit && cooldown_seconds > 0 {
            tx.execute(
                "INSERT INTO engine_state(key,value,updated_at) VALUES('loss_halt_until',?1,?2) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                ((now + cooldown_seconds).to_string(), now),
            )
            .map_err(|e| e.to_string())?;
            // 冷却只在连亏达到 consecutive_loss_limit 的熔断点触发；
            // 单笔亏损只走单标的冷却，不能因为一笔亏损冻结所有标的。
            if cooldown_ready {
                tx.execute(
                    "INSERT INTO cooldowns(symbol,until_ts,reason,kind) VALUES(?1,?2,?3,'global') \
                     ON CONFLICT(symbol) DO UPDATE SET until_ts=excluded.until_ts,reason=excluded.reason,kind=excluded.kind \
                     WHERE cooldowns.until_ts<excluded.until_ts",
                    (
                        GLOBAL_COOLDOWN_SYMBOL,
                        now.saturating_add(cooldown_seconds),
                        format!(
                            "全局冷却: 连亏 {consecutive} 笔达到上限 {limit}，本笔亏损 {trade_pnl:.4} USDT"
                        ),
                    ),
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// 交易所侧已经没有这个仓位（保护单被触发、手动平掉）：本地补记平仓。
///
/// 不能只把 `status` 改成 closed —— 那样成交表和复盘都会漏掉这笔。
/// 出场价优先用交易所成交价，拿不到时退回标记价，与 legacy 内核（已退役） 的
/// `_venue_exit_price or mark_price` 语义一致。
pub(crate) fn close_position(
    db: &crate::db::Db,
    position_id: i64,
    exit_price: f64,
    reason: &str,
    live: bool,
) -> Result<(), String> {
    if !exit_price.is_finite() || exit_price <= 0.0 {
        return Err("平仓价无效".into());
    }
    let mut conn = db.conn.lock().map_err(|_| "数据库忙".to_string())?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let position = tx
        .query_row(
            "SELECT mode, symbol, side, qty, entry_price, opened_at, \
             COALESCE(peak_price,0), COALESCE(trough_price,0) FROM positions \
             WHERE id=?1 AND status='open'",
            [position_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((mode, symbol, side, qty, entry, opened_at, peak, trough)) = position else {
        return Err("仓位不存在或已关闭".into());
    };
    if (mode == "live") != live || !matches!(side.as_str(), "long" | "short") {
        return Err("仓位环境或方向无效".into());
    }
    if !qty.is_finite() || qty <= 0.0 || !entry.is_finite() || entry <= 0.0 {
        return Err("仓位数量或开仓价无效".into());
    }
    let direction = if side == "long" { 1.0 } else { -1.0 };
    let pnl = (exit_price - entry) * qty * direction;
    let risk = tx
        .query_row(
            "SELECT value FROM app_settings WHERE key='risk'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let fee_rate = risk
        .as_ref()
        .and_then(|risk| risk["fee_rate_taker"].as_f64())
        .filter(|rate| rate.is_finite() && (0.0..=0.01).contains(rate))
        .unwrap_or(0.0005);
    let fee = exit_price * qty * fee_rate;
    let entry_fee = position_entry_fee(&tx, position_id);
    if !pnl.is_finite() || !fee.is_finite() || !entry_fee.is_finite() {
        return Err("平仓盈亏或手续费无效".into());
    }
    let features = exit_evidence_features(
        &side,
        entry,
        peak,
        trough,
        position_features(&tx, position_id).as_deref(),
        reason,
    );
    let _ = record_trade(
        &tx,
        &mode,
        &symbol,
        &side,
        entry,
        opened_at,
        qty,
        exit_price,
        pnl,
        crate::now(),
        reason,
        features.as_deref(),
        fee,
        entry_fee,
    )?;
    write_close(
        &tx,
        position_id,
        qty,
        qty,
        exit_price,
        crate::now(),
        reason,
        pnl,
        fee,
        entry_fee,
    )?;
    tx.commit().map_err(|error| error.to_string())
}

/// Partial close for NQ-Exit REDUCE (reduce-only). Mirrors `close_position` with a qty slice.
pub(crate) fn reduce_position(
    db: &crate::db::Db,
    position_id: i64,
    close_qty: f64,
    exit_price: f64,
    reason: &str,
    live: bool,
) -> Result<(), String> {
    if !exit_price.is_finite() || exit_price <= 0.0 || !close_qty.is_finite() || close_qty <= 0.0 {
        return Err("减仓价或数量无效".into());
    }
    let mut conn = db.conn.lock().map_err(|_| "数据库忙".to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let position = tx
        .query_row(
            "SELECT mode, symbol, side, qty, entry_price, opened_at, \
             COALESCE(peak_price,0), COALESCE(trough_price,0) FROM positions \
             WHERE id=?1 AND status='open'",
            [position_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((mode, symbol, side, qty, entry, opened_at, peak, trough)) = position else {
        return Err("仓位不存在或已关闭".into());
    };
    if (mode == "live") != live || !matches!(side.as_str(), "long" | "short") {
        return Err("仓位环境或方向无效".into());
    }
    if !qty.is_finite() || qty <= 0.0 || !entry.is_finite() || entry <= 0.0 {
        return Err("仓位数量或开仓价无效".into());
    }
    let qty_closed = close_qty.min(qty);
    let direction = if side == "long" { 1.0 } else { -1.0 };
    let pnl = (exit_price - entry) * qty_closed * direction;
    let risk = crate::settings_api::group_value_public(&tx, "risk");
    let fee_rate = risk["fee_rate_taker"]
        .as_f64()
        .filter(|rate| rate.is_finite() && (0.0..=0.01).contains(rate))
        .unwrap_or(0.0005);
    let fee = exit_price * qty_closed * fee_rate;
    let entry_fee_total = position_entry_fee(&tx, position_id);
    let entry_fee = entry_fee_total * (qty_closed / qty).clamp(0.0, 1.0);
    if !pnl.is_finite() || !fee.is_finite() || !entry_fee.is_finite() {
        return Err("减仓盈亏或手续费无效".into());
    }
    let features = exit_evidence_features(
        &side,
        entry,
        peak,
        trough,
        position_features(&tx, position_id).as_deref(),
        reason,
    );
    let _ = record_trade(
        &tx,
        &mode,
        &symbol,
        &side,
        entry,
        opened_at,
        qty_closed,
        exit_price,
        pnl,
        crate::now(),
        reason,
        features.as_deref(),
        fee,
        entry_fee,
    )?;
    write_close(
        &tx,
        position_id,
        qty,
        qty_closed,
        exit_price,
        crate::now(),
        reason,
        pnl,
        fee,
        entry_fee,
    )?;
    tx.commit().map_err(|e| e.to_string())
}

pub(crate) fn close_venue_position_tx(
    tx: &Transaction<'_>,
    mode: &str,
    now: i64,
    fee_rate: f64,
    symbol: &str,
    position_side: &str,
    exit_price: f64,
    reason: &str,
) -> Result<bool, String> {
    let reason = if reason.trim().is_empty() {
        "venue_sync"
    } else {
        reason.trim()
    };
    if !matches!(position_side, "long" | "short") {
        return Err("仓位方向无效".into());
    }
    if !exit_price.is_finite() || exit_price <= 0.0 {
        return Err("对账出场价无效".into());
    }
    if !fee_rate.is_finite() || !(0.0..=0.01).contains(&fee_rate) {
        return Err("成交手续费率无效".into());
    }
    let position = tx
        .query_row(
            "SELECT id, qty, entry_price, opened_at, \
             COALESCE(peak_price,0), COALESCE(trough_price,0) FROM positions \
             WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' ORDER BY id LIMIT 1",
            (symbol, position_side, mode),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((id, qty, entry, opened_at, peak, trough)) = position else {
        return Ok(false);
    };
    if !qty.is_finite() || qty <= 0.0 || !entry.is_finite() || entry <= 0.0 {
        return Err("对账仓位数量或开仓价无效".into());
    }
    let direction = if position_side == "long" { 1.0 } else { -1.0 };
    let pnl = (exit_price - entry) * qty * direction;
    let fee = exit_price * qty * fee_rate;
    let entry_fee = position_entry_fee(tx, id);
    if !pnl.is_finite() || !fee.is_finite() || !entry_fee.is_finite() {
        return Err("对账盈亏无效".into());
    }
    let features = exit_evidence_features(
        position_side,
        entry,
        peak,
        trough,
        position_features(tx, id).as_deref(),
        reason,
    );
    let trade_id = record_trade(
        tx,
        mode,
        symbol,
        position_side,
        entry,
        opened_at,
        qty,
        exit_price,
        pnl,
        now,
        reason,
        features.as_deref(),
        fee,
        entry_fee,
    )?;
    write_close(
        tx, id, qty, qty, exit_price, now, reason, pnl, fee, entry_fee,
    )?;
    if let Some(trade_id) = trade_id {
        let _ = tx.execute(
            "UPDATE positions SET trade_id=?1 WHERE id=?2",
            (trade_id, id),
        );
    }
    Ok(true)
}

pub(crate) fn demo_fill_for_manage(
    cycle_id: &str,
    symbol: &str,
    position_side: &str,
    position_qty: f64,
    mark_price: f64,
    position_id: Option<i64>,
    action: &ManageAction,
) -> Option<DemoFill> {
    if cycle_id.is_empty()
        || symbol.is_empty()
        || !matches!(position_side, "long" | "short")
        || !position_qty.is_finite()
        || position_qty <= 0.0
        || !mark_price.is_finite()
        || mark_price <= 0.0
    {
        return None;
    }
    let (qty, purpose, reason) = match action {
        ManageAction::PartialTakeProfit { qty } => (
            *qty,
            "partial-tp",
            crate::exit_reason::ExitReason::PartialTakeProfit
                .as_str()
                .to_string(),
        ),
        ManageAction::AdlReduce { qty } => (
            *qty,
            "adl-reduce",
            crate::exit_reason::ExitReason::AdlReduce
                .as_str()
                .to_string(),
        ),
        ManageAction::LiquidationReduce { qty } => (
            *qty,
            "liquidation-reduce",
            crate::exit_reason::ExitReason::LiquidationReduce
                .as_str()
                .to_string(),
        ),
        ManageAction::ModelReduce { qty } => (
            *qty,
            "partial-tp",
            crate::exit_reason::ExitReason::ModelReduce
                .as_str()
                .to_string(),
        ),
        ManageAction::Close { reason } => (position_qty, "close", reason.clone()),
        ManageAction::Hold | ManageAction::MoveToBreakeven { .. } => return None,
    };
    if !qty.is_finite() || qty <= 0.0 || qty > position_qty {
        return None;
    }
    // 多腿同 symbol+side 时，用仓位 id 区分订单，避免第二条腿被当成重复结算。
    let leg_suffix = position_id.map_or_else(String::new, |id| format!("-{id}"));
    Some(DemoFill {
        client_order_id: format!("demo-{cycle_id}-{symbol}-{purpose}{leg_suffix}"),
        exchange_order_id: String::new(),
        symbol: symbol.to_string(),
        side: if position_side == "long" {
            "SELL"
        } else {
            "BUY"
        }
        .to_string(),
        qty,
        price: mark_price,
        reduce_only: true,
        reason,
        position_id,
    })
}

#[cfg(test)]
mod tests;
