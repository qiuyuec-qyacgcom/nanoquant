use crate::manage::ManageAction;
use rusqlite::{Connection, OptionalExtension, Transaction};

/// 全局冷却在 `cooldowns` 里的哨兵 symbol，与 runtime 的入口检查共用同一口径。
pub(crate) const GLOBAL_COOLDOWN_SYMBOL: &str = "__global__";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DemoFill {
    pub client_order_id: String,
    pub exchange_order_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub reduce_only: bool,
    pub reason: String,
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
    let position = tx
        .query_row(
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

/// 决策时写入的 features（含心法与经验注入 ID）。旧库/测试库可能没有该列。
fn position_features(tx: &Transaction<'_>, position_id: i64) -> Option<String> {
    tx.query_row(
        "SELECT features FROM positions WHERE id=?1",
        [position_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

fn column_exists(tx: &Transaction<'_>, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = tx.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let mut found = false;
    for name in rows.flatten() {
        if name == column {
            found = true;
            break;
        }
    }
    found
}

/// 开仓时预扣的手续费。旧库/测试夹具没有该列时按 0 处理；
/// 读取失败同样按 0，不能因为缺列让整笔平仓失败。
fn position_entry_fee(tx: &Transaction<'_>, position_id: i64) -> f64 {
    if !column_exists(tx, "positions", "entry_fee") {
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
    if column_exists(tx, "positions", "ai_action") {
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
    if !column_exists(tx, "positions", "strategy_type") {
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
        register_symbol_cooldown(tx, position_id, now, pnl - fee - entry_fee)?;
        // 连亏与全局冷却必须在平仓落账时就更新：交易所保护单触发、手动平仓
        // 都不经过主周期事务，靠主周期扫描「最近 2 秒」会永远漏掉这些亏损。
        register_global_loss_halt(tx, now, pnl - fee - entry_fee)?;
        // 策略级奖罚：窗口止损过多或近期平均亏损时只锁该策略，不影响其他策略。
        register_strategy_cooldown(tx, position_id, now)?;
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
    let regime = if column_exists(tx, "positions", "regime") {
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

fn table_exists(tx: &Transaction<'_>, name: &str) -> bool {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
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
    if !table_exists(tx, "cooldowns") || !table_exists(tx, "trades") {
        return Ok(());
    }
    // 旧库可能还没有 strategy_type 列：没有归因维度就跳过策略级奖罚。
    if !column_exists(tx, "positions", "strategy_type") {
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
    let key = format!(
        "{}{strategy_type}",
        crate::strategy_scoreboard::COOLDOWN_PREFIX
    );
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
    let state_ready = table_exists(tx, "engine_state");
    let cooldown_ready = table_exists(tx, "cooldowns");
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
        ManageAction::Close { reason } => (position_qty, "close", reason.clone()),
        ManageAction::Hold | ManageAction::MoveToBreakeven { .. } => return None,
    };
    if !qty.is_finite() || qty <= 0.0 || qty > position_qty {
        return None;
    }
    Some(DemoFill {
        client_order_id: format!("demo-{cycle_id}-{symbol}-{purpose}"),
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE orders(id INTEGER PRIMARY KEY,ts INTEGER,symbol TEXT,side TEXT,order_type TEXT,qty REAL,price REAL,status TEXT,purpose TEXT,client_order_id TEXT,exchange_order_id TEXT,reduce_only INTEGER,mode TEXT,latency_ms INTEGER NOT NULL); CREATE TABLE positions(id INTEGER PRIMARY KEY,symbol TEXT,side TEXT,qty REAL,entry_price REAL,mark_price REAL,leverage REAL,margin REAL,sl_price REAL,tp_price REAL,peak_price REAL,trough_price REAL,initial_sl_price REAL,signal_score REAL,opened_at INTEGER,closed_at INTEGER,exit_price REAL,exit_reason TEXT,realized_pnl REAL,fees REAL,status TEXT,mode TEXT,venue_unrealized REAL,venue_ts INTEGER,partial_taken_at INTEGER,ai_confidence REAL DEFAULT 0,ai_reason TEXT DEFAULT ''); INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,status,mode,opened_at) VALUES(1,'BTCUSDT','long',0.25,100000,98500,'open','demo',1);") .unwrap();
        conn
    }

    #[test]
    fn closing_fill_satisfies_production_trades_schema() {
        let conn = db();
        conn.execute_batch(
            "UPDATE positions SET leverage=5, signal_score=0.4, ai_confidence=0.6, ai_reason='test' WHERE id=1;
             CREATE TABLE trades(
               id INTEGER PRIMARY KEY, symbol TEXT NOT NULL, side TEXT NOT NULL, qty REAL NOT NULL,
               entry_price REAL NOT NULL, exit_price REAL NOT NULL, leverage REAL NOT NULL,
               notional REAL NOT NULL, pnl REAL NOT NULL, pnl_pct REAL NOT NULL, roi_pct REAL NOT NULL,
               fees REAL NOT NULL, opened_at INTEGER NOT NULL, closed_at INTEGER NOT NULL,
               hold_seconds INTEGER NOT NULL, exit_reason TEXT NOT NULL, ai_confidence REAL NOT NULL DEFAULT 0,
               ai_reason TEXT NOT NULL, signal_score REAL NOT NULL, slippage_bps REAL NOT NULL,
               mode TEXT NOT NULL, reviewed BOOLEAN NOT NULL, review_note TEXT NOT NULL,
               features JSON, ai_tuning_set_id INTEGER
             );",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("生产 schema 下平仓必须能写入成交");
        let (leverage, fees, pnl_pct, roi_pct, ai_reason): (f64, f64, f64, f64, String) = conn
            .query_row(
                "SELECT leverage,fees,pnl_pct,roi_pct,ai_reason FROM trades WHERE id=?1",
                [trade_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(leverage, 5.0);
        assert!((fees - 98_500.0 * 0.25 * 0.0005).abs() < 1e-9);
        assert!(pnl_pct < 0.0);
        assert!((roi_pct - pnl_pct * 5.0).abs() < 1e-9);
        assert_eq!(ai_reason, "test");
    }

    #[test]
    fn closing_fill_carries_decision_id_into_trade() {
        // 成交继承开仓时的 decision_id，读模型才能从订单一路追到盈亏。
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        let _ = conn.execute(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
            [],
        );
        conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,decision_id) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0,0,95,0,'demo','open',0,'demo:BTCUSDT:1:long');",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "nq-decision-close".into(),
            exchange_order_id: "e1".into(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price: 110.0,
            reduce_only: true,
            reason: "take_profit".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 10, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let stored: Option<String> = conn
            .query_row(
                "SELECT decision_id FROM trades WHERE id=?1",
                [trade_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored.as_deref(),
            Some("demo:BTCUSDT:1:long"),
            "成交必须继承开仓决策 ID"
        );
    }

    #[test]

    fn closing_fill_provides_latency_ms_for_strict_schemas() {
        // 夹具的 orders.latency_ms 是 NOT NULL 且没有默认值：漏列会让整轮平仓失败
        let conn = db();
        let fill = DemoFill {
            client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        assert!(apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap().0);
        let latency: i64 = conn
            .query_row("SELECT latency_ms FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(latency, 0);
    }

    #[test]
    fn close_fill_is_reduce_only_at_mark_price() {
        let action = ManageAction::Close {
            reason: "stop_loss".into(),
        };
        let fill =
            demo_fill_for_manage("cycle-42", "BTCUSDT", "long", 0.25, 98_500.0, &action).unwrap();
        assert_eq!(fill.client_order_id, "demo-cycle-42-BTCUSDT-close");
        assert_eq!(fill.side, "SELL");
        assert_eq!(fill.qty, 0.25);
        assert_eq!(fill.price, 98_500.0);
        assert!(fill.reduce_only);
    }

    #[test]
    fn partial_profit_uses_reverse_side_and_requested_qty() {
        let action = ManageAction::PartialTakeProfit { qty: 0.1 };
        let fill =
            demo_fill_for_manage("cycle-42", "ETHUSDT", "short", 0.5, 2_500.0, &action).unwrap();
        assert_eq!(fill.side, "BUY");
        assert_eq!(fill.qty, 0.1);
        assert_eq!(fill.reason, "partial_take_profit");
    }

    #[test]
    fn protection_only_action_does_not_create_fill() {
        let action = ManageAction::MoveToBreakeven { new_sl: 100.04 };
        assert!(demo_fill_for_manage("cycle-42", "BTCUSDT", "long", 1.0, 101.0, &action).is_none());
    }

    #[test]
    fn fill_is_idempotent_and_reduces_position_atomically() {
        let conn = db();
        let fill = DemoFill {
            client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        assert!(apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap().0);
        assert!(!apply_demo_fill(&conn, "demo", 43, 0.0005, &fill).unwrap().0);
        let status: String = conn
            .query_row("SELECT status FROM positions WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(status, "closed");
        assert_eq!(orders, 1);
        let (closed_at, exit_reason, realized, fees): (i64, String, f64, f64) = conn
            .query_row(
                "SELECT closed_at, exit_reason, realized_pnl, fees FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(closed_at, 42);
        assert_eq!(exit_reason, "stop_loss");
        assert!((fees - 98500.0 * 0.25 * 0.0005).abs() < 1e-9);
        assert!(
            (realized - (-375.0 - fees)).abs() < 1e-9,
            "平仓盈亏要扣手续费"
        );
    }

    #[test]
    fn closing_fill_copies_entry_snapshot_into_the_trade_record() {
        let conn = db();
        conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN features TEXT; \
             ALTER TABLE positions ADD COLUMN trade_id INTEGER DEFAULT 0; \
             CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
             exit_price REAL, pnl REAL, opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, \
             exit_reason TEXT, mode TEXT, features TEXT); \
             UPDATE positions SET features='{\"note\":\"keep\",\"ai_review\":{\"reviewed\":true,\"action\":\"open_long\",\"reason\":\"test\"}}' WHERE id=1;",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓成功要返回成交 id，供平仓后复盘使用");
        let (features, position_trade_id): (String, i64) = conn
            .query_row(
                "SELECT features, trade_id FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(position_trade_id, trade_id, "仓位要指向本次成交");
        let trade_features: String = conn
            .query_row(
                "SELECT features FROM trades WHERE id=?1",
                [trade_id],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&trade_features).unwrap();
        assert_eq!(
            parsed["entry_snapshot"]["note"],
            serde_json::json!("keep"),
            "开仓现场快照必须随成交记录落库"
        );
        assert_eq!(
            parsed["entry_snapshot"]["ai_review"]["reviewed"],
            serde_json::json!(true),
            "开仓 AI 复核结论必须随成交记录落库，复盘时才能追溯: {trade_features}"
        );
        assert!(
            features.contains("note"),
            "仓位开仓现场快照本身不能被平仓证据覆盖"
        );
        assert!(
            trade_features.contains("\"ai_review\"")
                && trade_features.contains("\"reviewed\":true"),
            "开仓 AI 复核结论必须随成交记录落库，复盘时才能追溯: {trade_features}"
        );
    }

    fn seed_quality_position(conn: &Connection, side: &str, entry: f64, peak: f64, trough: f64) {
        let _ = conn.execute(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
            [],
        );
        conn.execute_batch(&format!(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,trough_price,opened_at,closed_at,exit_price,\
             exit_reason,realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,\
             initial_sl_price,partial_taken_at,mode,status,trade_id,features) \
             VALUES('BTCUSDT','{side}',1,{entry},{entry},0,0,5,20,95,110,{peak},{trough},1,0,0,'',0,0,\
             0,'',0,0,95,0,'demo','open',0,'{{\"rsi_1h\":55}}');"
        ))
        .unwrap();
    }

    fn closed_trade_features(conn: &Connection, price: f64, reason: &str) -> serde_json::Value {
        let fill = DemoFill {
            client_order_id: format!("quality-{reason}"),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price,
            reduce_only: true,
            reason: reason.into(),
        };
        let trade_id = apply_demo_fill(conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let raw: String = conn
            .query_row(
                "SELECT features FROM trades WHERE id=?1",
                [trade_id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn close_writes_exit_quality_features() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        seed_quality_position(&conn, "long", 100.0, 110.0, 95.0);
        let features = closed_trade_features(&conn, 105.0, "stop_loss");
        assert!(
            (features["mfe_pct"].as_f64().unwrap() - 10.0).abs() < 1e-9,
            "多头 MFE 应按最高价减开仓价计算: {features}"
        );
        assert!(
            (features["mae_pct"].as_f64().unwrap() - 5.0).abs() < 1e-9,
            "多头 MAE 应按开仓价减最低价计算: {features}"
        );
        assert_eq!(features["exit_cause"].as_str(), Some("hard_stop"));
        assert_eq!(features["exit_reason_source"].as_str(), Some("fill_reason"));
        assert_eq!(
            features["entry_snapshot"]["rsi_1h"].as_f64(),
            Some(55.0),
            "开仓现场快照必须随成交归档: {features}"
        );
        assert_eq!(features["rsi_1h"].as_f64(), Some(55.0));
    }

    #[test]
    fn manual_close_writes_exit_evidence() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        seed_quality_position(&conn, "long", 100.0, 110.0, 95.0);
        let db = crate::db::Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        close_position(&db, 1, 105.0, "manual", false).unwrap();
        let raw: String = {
            let conn = db.conn.lock().unwrap();
            conn.query_row(
                "SELECT features FROM trades ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let features: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            (features["mfe_pct"].as_f64().unwrap() - 10.0).abs() < 1e-9,
            "手动平仓也要按峰值写 MFE: {features}"
        );
        assert!(
            (features["mae_pct"].as_f64().unwrap() - 5.0).abs() < 1e-9,
            "手动平仓也要按谷值写 MAE: {features}"
        );
        assert_eq!(features["exit_cause"].as_str(), Some("manual"));
        assert_eq!(features["exit_reason_source"].as_str(), Some("fill_reason"));
        assert_eq!(
            features["entry_snapshot"]["rsi_1h"].as_f64(),
            Some(55.0),
            "开仓现场快照必须随手动平仓归档: {features}"
        );
        assert_eq!(features["rsi_1h"].as_f64(), Some(55.0));
    }

    #[test]
    fn short_close_swaps_mfe_and_mae_directions() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        seed_quality_position(&conn, "short", 100.0, 108.0, 94.0);
        let fill = DemoFill {
            client_order_id: "quality-short".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "BUY".into(),
            qty: 1.0,
            price: 96.0,
            reduce_only: true,
            reason: "take_profit".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let raw: String = conn
            .query_row(
                "SELECT features FROM trades WHERE id=?1",
                [trade_id],
                |row| row.get(0),
            )
            .unwrap();
        let features: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            (features["mfe_pct"].as_f64().unwrap() - 6.0).abs() < 1e-9,
            "空头 MFE 应按开仓价减最低价计算: {features}"
        );
        assert!(
            (features["mae_pct"].as_f64().unwrap() - 8.0).abs() < 1e-9,
            "空头 MAE 应按最高价减开仓价计算: {features}"
        );
        assert_eq!(features["exit_cause"].as_str(), Some("momentum_tp"));
    }

    fn production_trades_table(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE trades(
               id INTEGER PRIMARY KEY, symbol TEXT NOT NULL, side TEXT NOT NULL, qty REAL NOT NULL,
               entry_price REAL NOT NULL, exit_price REAL NOT NULL, leverage REAL NOT NULL,
               notional REAL NOT NULL, pnl REAL NOT NULL, pnl_pct REAL NOT NULL, roi_pct REAL NOT NULL,
               fees REAL NOT NULL, opened_at INTEGER NOT NULL, closed_at INTEGER NOT NULL,
               hold_seconds INTEGER NOT NULL, exit_reason TEXT NOT NULL, ai_confidence REAL NOT NULL DEFAULT 0,
               ai_reason TEXT NOT NULL, signal_score REAL NOT NULL, slippage_bps REAL NOT NULL,
               mode TEXT NOT NULL, reviewed BOOLEAN NOT NULL, review_note TEXT NOT NULL,
               features JSON, ai_tuning_set_id INTEGER
             );",
        )
        .unwrap();
    }

    fn entry_fee_column(conn: &Connection, fee: f64) {
        conn.execute_batch(&format!(
            "ALTER TABLE positions ADD COLUMN entry_fee REAL NOT NULL DEFAULT 0; \
             UPDATE positions SET entry_fee={fee}, fees={fee} WHERE id=1;"
        ))
        .unwrap();
    }

    #[test]
    fn closing_trade_inherits_ai_metadata_and_keeps_exit_reason_separate() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        let _ = conn.execute(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
            [],
        );
        conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,ai_action,ai_scale,ai_reviewed,ai_provider,ai_model,\
             ai_prompt_profile,ai_latency_ms,entry_fee) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0.8,'AI 同意',0.7,0,95,0,\
             'demo','open',0,'open_long',0.7,1,'deepseek','deepseek-chat','full',1200,0.01);",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-ai-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price: 110.0,
            reduce_only: true,
            reason: "take_profit".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let (action, scale, reviewed, provider, model, profile, latency, ai_reason, exit_reason): (
            String,
            f64,
            i64,
            String,
            String,
            String,
            i64,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT ai_action,ai_scale,ai_reviewed,ai_provider,ai_model,ai_prompt_profile,\
                 ai_latency_ms,ai_reason,exit_reason FROM trades WHERE id=?1",
                [trade_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(action, "open_long");
        assert!((scale - 0.7).abs() < 1e-9);
        assert_eq!(reviewed, 1);
        assert_eq!(provider, "deepseek");
        assert_eq!(model, "deepseek-chat");
        assert_eq!(profile, "full");
        assert_eq!(latency, 1200);
        assert_eq!(ai_reason, "AI 同意", "ai_reason 只能用开仓 AI 结论");
        assert_eq!(exit_reason, "take_profit", "退出原因留在 exit_reason");
    }

    #[test]
    fn closing_trade_inherits_strategy_context() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        let _ = conn.execute(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
            [],
        );
        conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,regime,sub_regime,strategy_type,regime_metrics) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0.7,0,95,0,\
             'demo','open',0,'range','volatile_range','nq_qxqy','{\"adx\":18.5,\"touch_count\":4}');",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-strategy-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price: 101.0,
            reduce_only: true,
            reason: "take_profit".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let (regime, sub_regime, strategy_type, metrics): (String, String, String, String) = conn
            .query_row(
                "SELECT regime,sub_regime,strategy_type,regime_metrics FROM trades WHERE id=?1",
                [trade_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(regime, "range");
        assert_eq!(sub_regime, "volatile_range");
        assert_eq!(strategy_type, "nq_qxqy");
        assert!(metrics.contains("\"adx\":18.5"));
    }

    #[test]
    fn empty_ai_reason_is_not_replaced_by_exit_reason() {
        // 未复核或旧数据没有 AI 理由时保持为空，不能把 stop_loss 写成 ai_reason。
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        let _ = conn.execute(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
            [],
        );
        conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0.7,0,95,0,\
             'demo','open',0);",
        )
        .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-no-ai-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price: 95.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let (ai_reason, exit_reason, ai_reviewed): (String, String, i64) = conn
            .query_row(
                "SELECT ai_reason,exit_reason,ai_reviewed FROM trades WHERE id=?1",
                [trade_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(ai_reason.is_empty(), "退出原因不得冒充 AI 理由");
        assert_eq!(exit_reason, "stop_loss");
        assert_eq!(ai_reviewed, 0, "未复核必须如实标记");
    }

    #[test]
    fn closing_fill_charges_entry_and_exit_fee_in_net_pnl() {
        // 开仓费必须进入净盈亏：只扣平仓费会让统计偏乐观。
        let conn = db();
        production_trades_table(&conn);
        entry_fee_column(&conn, 1.0);
        let fill = DemoFill {
            client_order_id: "demo-fee-close".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
            .unwrap()
            .1
            .expect("平仓应写入成交");
        let gross = (98_500.0 - 100_000.0) * 0.25;
        let exit_fee = 98_500.0 * 0.25 * 0.0005;
        let expected = gross - 1.0 - exit_fee;
        let (realized, fees): (f64, f64) = conn
            .query_row(
                "SELECT realized_pnl, fees FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(
            (realized - expected).abs() < 1e-9,
            "仓位净盈亏必须扣开仓费与平仓费: {realized} vs {expected}"
        );
        assert!(
            (fees - (1.0 + exit_fee)).abs() < 1e-9,
            "仓位费用累计应为开仓费 + 平仓费: {fees}"
        );
        let (trade_pnl, trade_fees): (f64, f64) = conn
            .query_row(
                "SELECT pnl, fees FROM trades WHERE id=?1",
                [trade_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!((trade_pnl - expected).abs() < 1e-9, "成交净盈亏口径一致");
        assert!(
            (trade_fees - (1.0 + exit_fee)).abs() < 1e-9,
            "成交费用口径一致"
        );
    }

    #[test]
    fn strategy_cooldown_locks_strategy_after_stop_loss_streak() {
        // 策略级保护：窗口内止损达到上限时只冷却该策略，其他策略不受影响。
        let conn = db();
        production_trades_table(&conn);
        conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN strategy_type TEXT DEFAULT ''; \
             UPDATE positions SET strategy_type='trend' WHERE id=1; \
             ALTER TABLE positions ADD COLUMN regime TEXT DEFAULT ''; \
             ALTER TABLE positions ADD COLUMN sub_regime TEXT DEFAULT ''; \
             ALTER TABLE positions ADD COLUMN regime_metrics TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN strategy_type TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN regime TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN sub_regime TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN regime_metrics TEXT DEFAULT ''; \
             CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY,until_ts INTEGER,reason TEXT,kind TEXT);",
        )
        .unwrap();
        let now = crate::now();
        {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO trades(symbol,side,qty,entry_price,exit_price,leverage,notional,pnl,\
                     pnl_pct,roi_pct,fees,opened_at,closed_at,hold_seconds,exit_reason,ai_reason,\
                     signal_score,slippage_bps,mode,reviewed,review_note,strategy_type) \
                     VALUES('BTCUSDT','long',1,100000,99000,5,100,-1,-1,-5,0,?1,?2,1,'stop_loss','',\
                     0.5,0,'demo',0,'','trend')",
                )
                .unwrap();
            for (index, closed_at) in [now - 120, now - 60].into_iter().enumerate() {
                stmt.execute(rusqlite::params![now - 600 + index as i64, closed_at])
                    .unwrap();
            }
        }
        let fill = DemoFill {
            client_order_id: "demo-strategy-cooldown".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.25,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        apply_demo_fill(&conn, "demo", now, 0.0005, &fill).unwrap();
        let (until, reason, kind): (i64, String, String) = conn
            .query_row(
                "SELECT until_ts,reason,kind FROM cooldowns WHERE symbol='strategy:trend'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("窗口内第 3 次止损应写入策略冷却");
        assert_eq!(kind, "strategy");
        assert!(until > now, "冷却应覆盖未来时间");
        assert!(reason.contains("止损"), "冷却原因应写明止损次数: {reason}");
        let other: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cooldowns WHERE kind='strategy' AND symbol!='strategy:trend'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(other, 0, "其他策略不应被连带冷却");
    }

    #[test]
    fn partial_close_prorates_entry_fee_and_accumulates_exit_fees() {
        // 部分平仓只能分摊开仓费，不能把整笔开仓费一次性扣掉。
        let conn = db();
        production_trades_table(&conn);
        entry_fee_column(&conn, 2.0);
        conn.execute("UPDATE positions SET qty=2 WHERE id=1", [])
            .unwrap();
        let fill = DemoFill {
            client_order_id: "demo-partial-fee".into(),
            exchange_order_id: String::new(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 1.0,
            price: 98_500.0,
            reduce_only: true,
            reason: "partial_take_profit".into(),
        };
        apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap();
        let gross = (98_500.0 - 100_000.0) * 1.0;
        let exit_fee = 98_500.0 * 1.0 * 0.0005;
        let (qty, realized, fees, entry_fee): (f64, f64, f64, f64) = conn
            .query_row(
                "SELECT qty, realized_pnl, fees, entry_fee FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!((qty - 1.0).abs() < 1e-9);
        assert!(
            (realized - (gross - 1.0 - exit_fee)).abs() < 1e-9,
            "部分平仓只分摊一半开仓费: {realized}"
        );
        assert!(
            (fees - (2.0 + exit_fee)).abs() < 1e-9,
            "累计费用保留完整开仓费并叠加平仓费: {fees}"
        );
        assert!((entry_fee - 2.0).abs() < 1e-9, "开仓费原值不能被子仓位抹掉");
    }

    #[test]
    fn venue_sync_close_uses_supplied_reason_and_charges_fees() {
        let conn = db();
        production_trades_table(&conn);
        entry_fee_column(&conn, 0.5);
        let tx = conn.unchecked_transaction().unwrap();
        let closed = close_venue_position_tx(
            &tx,
            "demo",
            42,
            0.0005,
            "BTCUSDT",
            "long",
            98_500.0,
            "stop_loss",
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(closed);
        let (exit_reason, realized): (String, f64) = conn
            .query_row(
                "SELECT exit_reason, realized_pnl FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(exit_reason, "stop_loss", "归因结果不能被写死成 venue_sync");
        let gross = (98_500.0 - 100_000.0) * 0.25;
        let exit_fee = 98_500.0 * 0.25 * 0.0005;
        assert!(
            (realized - (gross - 0.5 - exit_fee)).abs() < 1e-9,
            "对账平仓同样要扣开仓费与平仓费: {realized}"
        );
    }

    #[test]
    fn venue_close_updates_consecutive_losses_and_global_cooldown() {
        // 交易所侧止损触发不经过主周期事务，连亏计数必须在这里落库。
        let conn = db();
        production_trades_table(&conn);
        conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER); \
             CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY,until_ts INTEGER,reason TEXT,kind TEXT); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER); \
             INSERT INTO app_settings VALUES('risk','{\"consecutive_loss_limit\":2,\"cooldown_minutes\":7}',0); \
             INSERT INTO engine_state VALUES('consecutive_losses','1',0);",
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let closed = close_venue_position_tx(
            &tx,
            "demo",
            42,
            0.0005,
            "BTCUSDT",
            "long",
            98_500.0,
            "stop_loss",
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(closed);
        let state: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='consecutive_losses'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "2", "亏损平仓必须累加连亏计数");
        let halt: i64 = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='loss_halt_until'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(halt, 42 + 7 * 60, "达到上限必须写入冷静期");
        let kind: String = conn
            .query_row(
                "SELECT kind FROM cooldowns WHERE symbol=?1",
                [GLOBAL_COOLDOWN_SYMBOL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kind, "global", "亏损平仓必须写全局冷却");
    }

    #[test]
    fn live_settlement_advances_the_reserved_order_and_clamps_overfill() {
        let conn = db();
        conn.execute("UPDATE positions SET mode='live' WHERE id=1", [])
            .unwrap();
        conn.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(1,'BTCUSDT','SELL','MARKET',0.25,0,'SUBMITTING','stop_loss','nq-1','',1,'live',0)",
            [],
        )
        .unwrap();
        // 交易所回报 0.4，本地只有 0.25：账本减到 0，不能写成负仓位。
        let fill = DemoFill {
            client_order_id: "nq-1".into(),
            exchange_order_id: "9001".into(),
            symbol: "BTCUSDT".into(),
            side: "SELL".into(),
            qty: 0.4,
            price: 98_500.0,
            reduce_only: true,
            reason: "stop_loss".into(),
        };
        let tx = conn.unchecked_transaction().unwrap();
        assert!(
            apply_live_fill_tx(&tx, "live", 42, 0.0005, &fill)
                .unwrap()
                .0
        );
        tx.commit().unwrap();
        let (status, qty): (String, f64) = conn
            .query_row("SELECT status, qty FROM positions WHERE id=1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(status, "closed");
        assert_eq!(qty, 0.0);
        let (count, order_qty, exchange_id, order_status): (i64, f64, String, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(qty), MAX(exchange_order_id), MAX(status) FROM orders",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(count, 1, "预留行必须被推进，而不是再插一条");
        assert_eq!(order_qty, 0.4, "订单记录交易所的真实成交量");
        assert_eq!(exchange_id, "9001");
        assert_eq!(order_status, "FILLED");

        // 同一笔再结算一次：状态已是 FILLED，不能再减仓。
        let tx = conn.unchecked_transaction().unwrap();
        assert!(
            !apply_live_fill_tx(&tx, "live", 43, 0.0005, &fill)
                .unwrap()
                .0
        );
        tx.commit().unwrap();
        let (realized, fees): (f64, f64) = conn
            .query_row(
                "SELECT realized_pnl, fees FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(
            (fees - 98_500.0 * 0.25 * 0.0005).abs() < 1e-9,
            "费用只计一次"
        );
        assert!(realized < 0.0);
    }
}
