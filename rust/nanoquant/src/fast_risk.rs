//! 持仓快速风控：有仓位时每 0.5 秒用公开标记价检查全局/单仓止盈止损。
//!
//! 与 480 秒策略周期解耦：命中即走平仓链路，同时把标记价与浮盈写回持仓，
//! 供权益面板与行情同步。

use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Duration;

use crate::exit_reason::ExitReason;
use crate::runtime::EngineControl;

/// 把最新标记价和浮盈写回持仓。快速风控每 0.5 秒调用一次，
/// 即使未命中风控分支也刷新，权益面板因此与行情同步。
pub(crate) fn apply_position_mark(
    conn: &rusqlite::Connection,
    id: i64,
    mark: f64,
    entry: f64,
    qty: f64,
    direction: f64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE positions SET mark_price=?1, venue_unrealized=?2, venue_ts=?3, \
         peak_price = CASE WHEN side='long' \
           THEN MAX(COALESCE(NULLIF(peak_price,0),?5),?1) \
           ELSE MIN(COALESCE(NULLIF(peak_price,0),?5),?1) END, \
         trough_price = CASE WHEN side='long' \
           THEN MIN(COALESCE(NULLIF(trough_price,0),?5),?1) \
           ELSE MAX(COALESCE(NULLIF(trough_price,0),?5),?1) END \
         WHERE id=?4 AND status='open'",
        (
            mark,
            (mark - entry) * qty * direction,
            crate::now(),
            id,
            entry,
        ),
    )
}

/// 持仓风控专用：有仓位时每 0.5 秒用公开标记价检查全局/单仓止盈止损，
/// 命中后立即走平仓链路，不再等待 480 秒策略周期。
pub(crate) async fn run_fast_risk_task(
    db: crate::db::Db,
    master_key: Vec<u8>,
    mut stop: watch::Receiver<bool>,
) {
    let control = EngineControl::new(db.clone(), master_key);
    let mut closing = std::collections::HashSet::new();
    loop {
        if *stop.borrow() {
            break;
        }
        if let Err(error) = fast_risk_cycle(&db, &control, &mut closing).await {
            tracing::debug!(%error, "快速风控检查失败");
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = stop.changed() => break,
        }
    }
}

/// 开关只在消费点生效：关闭时一律回退旧行为，不采用 AI 值。
pub(crate) fn gate_ai_value<T>(value: Option<T>, enabled: bool) -> Option<T> {
    if enabled {
        value
    } else {
        None
    }
}

/// 快速风控判定输入：9 个量具名化，避免调用点位置参数错位。
pub(crate) struct FastRiskInput<'a> {
    side: &'a str,
    entry: f64,
    mark: f64,
    sl: f64,
    tp: f64,
    leverage: f64,
    invalidation_price: Option<f64>,
    global_stop_pct: f64,
    global_tp_pct: f64,
}

/// 保护价到入场价的距离（价格百分比）。
///
/// 止损看亏损侧（多单在下方、空单在上方），止盈看盈利侧。
/// 价格缺失、落在错误一侧或距离非正时返回 None：视为没有保护价。
fn protection_distance_pct(entry: f64, price: f64, direction: f64, adverse: bool) -> Option<f64> {
    if !(entry.is_finite() && entry > 0.0 && price.is_finite() && price > 0.0) {
        return None;
    }
    let distance = match (adverse, direction > 0.0) {
        (true, true) => entry - price,
        (true, false) => price - entry,
        (false, true) => price - entry,
        (false, false) => entry - price,
    };
    if !(distance.is_finite() && distance > 0.0) {
        return None;
    }
    Some(distance / entry * 100.0)
}

/// 快速风控裁决：AI 失效价 → 保护价（ATR 口径，止损/止盈）→ 资金兜底。
/// 返回 None 表示继续持仓。
///
/// 止损与止盈都先看保护价：保护价是开仓时按 ATR% 写入的真实边界（交易所侧还有同价保护单），
/// 资金阈值（`global_stop_loss_pct` / `global_take_profit_pct`，保证金 ROI 百分比）
/// 只在没有保护价时兜底。两者混用会让资金线抢在保护价前面触发，把仓位在噪声里扫掉。
fn fast_risk_reason(input: &FastRiskInput<'_>) -> Option<ExitReason> {
    // 价格非法时直接放行，避免除零或 NaN 比较导致误平仓。
    if !input.entry.is_finite()
        || input.entry <= 0.0
        || !input.mark.is_finite()
        || input.mark <= 0.0
    {
        return None;
    }
    // 非 "long" 一律按空单处理（沿用旧行为）。
    let direction = if input.side == "long" { 1.0 } else { -1.0 };

    // ① AI 失效价：AI 的否决意见，保持最高优先级。
    if let Some(ip) = input
        .invalidation_price
        .filter(|v| *v > 0.0 && v.is_finite())
    {
        if (direction > 0.0 && input.mark <= ip) || (direction < 0.0 && input.mark >= ip) {
            return Some(ExitReason::Invalidation);
        }
    }

    // ② 止损边界：优先 ATR 保护价（开仓时按 ATR% 写入，不随杠杆收缩）。
    //
    //    资金止损只在没有保护价时兜底，不能抢在保护价前面：
    //    `global_stop_loss_pct` 是保证金 ROI 百分比，折成价格波动只有 阈值/杠杆 这么远
    //    （13x 杠杆下 15% ROI 只等于 1.15% 价格波动），比 ATR 止损近得多。
    //    资金线一旦先触发，仓位会在噪声里被扫掉（线上 46 笔 global_stop_loss 胜率 0%），
    //    ATR 止损形同虚设。
    let leverage = input.leverage.max(1.0);
    let adverse_pct = (input.entry - input.mark) * direction / input.entry * 100.0;
    let favorable_pct = (input.mark - input.entry) * direction / input.entry * 100.0;
    match protection_distance_pct(input.entry, input.sl, direction, true) {
        Some(distance) => {
            if adverse_pct >= distance {
                return Some(ExitReason::StopLoss);
            }
        }
        None => {
            if input.global_stop_pct > 0.0 && adverse_pct * leverage >= input.global_stop_pct {
                return Some(ExitReason::GlobalStopLoss);
            }
        }
    }

    // ③ 止盈边界：同样优先保护价。止损放宽后若资金止盈仍按 ROI 提前收手，
    //    盈亏比会被压垮（止盈近于止损时必亏），所以两侧口径必须一致。
    match protection_distance_pct(input.entry, input.tp, direction, false) {
        Some(distance) => {
            if favorable_pct >= distance {
                return Some(ExitReason::TakeProfit);
            }
        }
        None => {
            if input.global_tp_pct > 0.0 && favorable_pct * leverage >= input.global_tp_pct {
                return Some(ExitReason::GlobalTakeProfit);
            }
        }
    }

    None
}

/// 趋势/突破族：ATR 止损通常比 15% 资金止损更远，需要用更宽的资金止损倍数。
///
/// 只有在仓位没有保护价时这个倍数才起作用（有保护价时边界就是保护价本身，
/// 见 `fast_risk_reason`），所以它不会放松 ATR 口径的真实止损。
fn trend_like_strategy(strategy_type: &str) -> bool {
    matches!(
        strategy_type,
        "trend"
            | "tsmom"
            | "trend_pullback"
            | "breakout"
            | "volatility_breakout"
            | "nq_godkiller"
            | "composite_factor"
    )
}

fn effective_global_stop(strategy_type: &str, base: f64, mult: f64) -> f64 {
    if trend_like_strategy(strategy_type) {
        base * mult
    } else {
        base
    }
}

/// 风险参数取值：库里存的值优先（必须是数字），否则回落默认值。
///
/// 缺键、类型不对或整组读不到时不能回落 0：`global_stop_loss_pct` / `global_take_profit_pct`
/// 用 `> 0.0` 当开关，回落 0 等于把全局资金止损/止盈整条关掉，而循环仍照常跑、面板仍显示存活。
fn risk_number(stored: Option<&Value>, defaults: &Value, key: &str) -> f64 {
    stored
        .and_then(|value| value.get(key))
        .and_then(Value::as_f64)
        .or_else(|| defaults.get(key).and_then(Value::as_f64))
        .unwrap_or(0.0)
}

async fn fast_risk_cycle(
    db: &crate::db::Db,
    control: &EngineControl,
    closing: &mut std::collections::HashSet<i64>,
) -> Result<(), String> {
    let (rows, global_stop, global_tp, trend_stop_mult, ai_cfg) = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        let ai_cfg = crate::ai_client::read_ai_config_conn(&conn);
        let mode: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| "demo".to_string());
        if mode != "live" {
            return Ok(());
        }
        let risk = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='risk'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let risk_defaults = crate::settings_api::defaults_of("risk");
        let global_stop = risk_number(risk.as_ref(), &risk_defaults, "global_stop_loss_pct");
        let global_tp = risk_number(risk.as_ref(), &risk_defaults, "global_take_profit_pct");
        // 趋势/突破族需要更宽的资金止损，否则 ATR 止损还没走到就被 15% ROI 扫掉。
        let trend_stop_mult =
            risk_number(risk.as_ref(), &risk_defaults, "trend_global_stop_mult").clamp(1.0, 4.0);
        let mut stmt = conn
            .prepare(
"SELECT id,symbol,side,entry_price,sl_price,tp_price,leverage,qty,invalidation_price,COALESCE(strategy_type,'') \
                 FROM positions WHERE mode='live' AND status='open' AND qty > 0",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                    row.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                    row.get::<_, Option<f64>>(8)?,
                    row.get::<_, String>(9)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        (rows, global_stop, global_tp, trend_stop_mult, ai_cfg)
    };
    if rows.is_empty() {
        return Ok(());
    }
    let data = db.setting("data").ok().flatten().unwrap_or(Value::Null);
    let base = data
        .get("live_base_url")
        .and_then(Value::as_str)
        .unwrap_or("https://fapi.binance.com")
        .trim_end_matches('/')
        .to_string();
    let provider =
        crate::providers::BinanceProvider::public(base).map_err(|error| format!("{error:?}"))?;
    for (id, symbol, side, entry, sl, tp, leverage, qty, invalidation_price, strategy_type) in rows
    {
        if closing.contains(&id) {
            continue;
        }
        // 优先读引擎行情 WS 的 markPrice 缓存，未就绪时 provider 内部回退 REST。
        let Ok(mark) = provider.public_mark_price(&symbol).await else {
            continue;
        };
        if !mark.is_finite() || mark <= 0.0 || entry <= 0.0 {
            continue;
        }
        let direction = if side == "long" { 1.0 } else { -1.0 };

        if let Ok(conn) = db.conn.lock() {
            let _ = apply_position_mark(&conn, id, mark, entry, qty, direction);
        }
        let stop_pct = effective_global_stop(&strategy_type, global_stop, trend_stop_mult);
        let reason = fast_risk_reason(&FastRiskInput {
            side: &side,
            entry,
            mark,
            sl,
            tp,
            leverage,
            invalidation_price: gate_ai_value(invalidation_price, ai_cfg.use_invalidation_price),
            global_stop_pct: stop_pct,
            global_tp_pct: global_tp,
        });
        let Some(reason) = reason else {
            continue;
        };
        closing.insert(id);
        if let Err(error) = control.close_position(id, reason.as_str()).await {
            tracing::debug!(error = ?error, symbol = %symbol, reason = reason.as_str(), "快速风控平仓失败");
        }
        closing.remove(&id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trend_family_uses_wider_global_stop() {
        assert_eq!(effective_global_stop("breakout", 15.0, 2.0), 30.0);
        assert_eq!(effective_global_stop("trend", 15.0, 2.0), 30.0);
        assert_eq!(effective_global_stop("composite_factor", 15.0, 2.0), 30.0);
        assert_eq!(effective_global_stop("mean_reversion", 15.0, 2.0), 15.0);
    }

    #[test]
    fn missing_or_corrupt_risk_never_silently_disables_protection() {
        let defaults = crate::settings_api::defaults_of("risk");
        // 整组读不到、缺键、类型不对：都必须回落到默认保护值，而不是 0（0 = 关闭）。
        assert_eq!(
            risk_number(None, &defaults, "global_stop_loss_pct"),
            defaults["global_stop_loss_pct"].as_f64().unwrap()
        );
        assert_eq!(
            risk_number(
                Some(&serde_json::json!({})),
                &defaults,
                "global_take_profit_pct"
            ),
            defaults["global_take_profit_pct"].as_f64().unwrap()
        );
        assert_eq!(
            risk_number(
                Some(&serde_json::json!({"global_stop_loss_pct": "abc"})),
                &defaults,
                "global_stop_loss_pct"
            ),
            defaults["global_stop_loss_pct"].as_f64().unwrap()
        );
        // 显式写入的值仍然生效，包括操作员主动填 0 关闭。
        assert_eq!(
            risk_number(
                Some(&serde_json::json!({"global_stop_loss_pct": 12.5})),
                &defaults,
                "global_stop_loss_pct"
            ),
            12.5
        );
        assert_eq!(
            risk_number(
                Some(&serde_json::json!({"global_stop_loss_pct": 0.0})),
                &defaults,
                "global_stop_loss_pct"
            ),
            0.0
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn risk_input<'a>(
        side: &'a str,
        entry: f64,
        mark: f64,
        sl: f64,
        tp: f64,
        leverage: f64,
        invalidation_price: Option<f64>,
        global_stop_pct: f64,
        global_tp_pct: f64,
    ) -> FastRiskInput<'a> {
        FastRiskInput {
            side,
            entry,
            mark,
            sl,
            tp,
            leverage,
            invalidation_price,
            global_stop_pct,
            global_tp_pct,
        }
    }

    #[test]
    fn invalidation_price_triggers_fast_close() {
        // 快速风控需在 AI 失效价被触及时立即返回 invalidation：
        // 多单标记价跌到失效价、空单标记价涨到失效价即视为失效。
        // 全局止损阈值需高于杠杆放大后的浮亏（-4% × 5 = -20%），
        // 否则会先命中 global_stop_loss，无法验证失效价分支。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                96.0,
                95.0,
                110.0,
                5.0,
                Some(97.0),
                30.0,
                15.0
            )),
            Some(ExitReason::Invalidation)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short",
                100.0,
                104.0,
                105.0,
                90.0,
                5.0,
                Some(103.0),
                30.0,
                15.0
            )),
            Some(ExitReason::Invalidation)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                99.0,
                95.0,
                110.0,
                5.0,
                Some(97.0),
                30.0,
                15.0
            )),
            None
        );
    }

    #[test]
    fn fast_risk_ignores_invalidation_when_switch_off() {
        // 开关关闭时消费点把 invalidation_price 置空，失效价不再触发平仓。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                96.0,
                95.0,
                110.0,
                5.0,
                gate_ai_value(Some(97.0), false),
                30.0,
                15.0,
            )),
            None
        );
        // 开关打开时与旧行为一致。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                96.0,
                95.0,
                110.0,
                5.0,
                gate_ai_value(Some(97.0), true),
                30.0,
                15.0,
            )),
            Some(ExitReason::Invalidation)
        );
    }

    #[test]
    fn invalidation_has_highest_priority() {
        // 失效价是 AI 的否决意见，优先级最高：
        // 即便同时满足 ROI 兜底，也应返回 invalidation。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                90.0,
                0.0,
                0.0,
                5.0,
                Some(95.0),
                10.0,
                0.0
            )),
            Some(ExitReason::Invalidation)
        );
    }

    #[test]
    fn atr_stop_precedes_roi_budget() {
        // sl=95、entry=100、lev=9：mark=94 同时跌破 ATR 保护价并越过 ROI 止损线，
        // 必须先返回 stop_loss，否则 ATR 保护价永远轮不到触发。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 94.0, 95.0, 0.0, 9.0, None, 10.0, 0.0
            )),
            Some(ExitReason::StopLoss)
        );
    }

    #[test]
    fn roi_stop_still_triggers() {
        // 无 ATR 保护价（sl=0）时，资金止损仍按保证金收益率平仓。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 95.0, 0.0, 0.0, 2.0, None, 10.0, 0.0
            )),
            Some(ExitReason::GlobalStopLoss)
        );
    }

    #[test]
    fn roi_stop_never_preempts_atr_protection() {
        // 线上口径缺陷：15% ROI 在 13x 杠杆下只等于 1.15% 价格波动，
        // 比 ATR 保护价（98，距入场 2%）近得多。资金线抢在保护价前面触发，
        // 仓位会在噪声里被扫掉（线上 46 笔 global_stop_loss 胜率 0%）。
        // 1.5% 的不利波动已经越过 ROI 线，但还没到保护价：必须继续持仓。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 98.5, 98.0, 0.0, 13.0, None, 15.0, 0.0
            )),
            None
        );
        // 空单同样成立：保护价在 102（上方 2%），涨到 101.5 不得平仓。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short", 100.0, 101.5, 102.0, 0.0, 13.0, None, 15.0, 0.0
            )),
            None
        );
        // 到保护价才平仓，且原因记成 stop_loss（交易所侧同价保护单才是真实触发者）。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 98.0, 98.0, 0.0, 13.0, None, 15.0, 0.0
            )),
            Some(ExitReason::StopLoss)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short", 100.0, 102.0, 102.0, 0.0, 13.0, None, 15.0, 0.0
            )),
            Some(ExitReason::StopLoss)
        );
    }

    #[test]
    fn roi_take_profit_never_preempts_atr_take_profit() {
        // 止盈必须与止损同口径：30% ROI 在 13x 杠杆下只等于 2.3% 价格波动，
        // 比 ATR 止盈价（105，距入场 5%）近，提前收手会把盈亏比压垮。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 104.0, 0.0, 105.0, 13.0, None, 0.0, 30.0
            )),
            None
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short", 100.0, 96.0, 0.0, 95.0, 13.0, None, 0.0, 30.0
            )),
            None
        );
        // 到保护价才止盈，原因记成 take_profit。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 105.0, 0.0, 105.0, 13.0, None, 0.0, 30.0
            )),
            Some(ExitReason::TakeProfit)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short", 100.0, 95.0, 0.0, 95.0, 13.0, None, 0.0, 30.0
            )),
            Some(ExitReason::TakeProfit)
        );
    }

    #[test]
    fn protection_price_wins_over_roi_budget_on_both_sides() {
        // 保护价存在时，资金线完全不参与判定：止损与止盈都只看保护价。
        let sl = 97.0;
        let tp = 104.0;
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 96.0, sl, tp, 13.0, None, 15.0, 30.0
            )),
            Some(ExitReason::StopLoss)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 104.0, sl, tp, 13.0, None, 15.0, 30.0
            )),
            Some(ExitReason::TakeProfit)
        );
    }

    #[test]
    fn protection_price_on_wrong_side_is_ignored() {
        // 保护价落在错误一侧（多单止损价在入场价上方）时按“没有保护价”处理，
        // 不能把它当成止损边界，也不能让距离变成负数。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 95.0, 102.0, 0.0, 2.0, None, 10.0, 0.0
            )),
            Some(ExitReason::GlobalStopLoss)
        );
    }

    #[test]
    fn roi_take_profit_still_triggers() {
        // 资金止盈同样按保证金收益率触发，不等 ATR 止盈价。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long", 100.0, 110.0, 0.0, 0.0, 2.0, None, 0.0, 15.0
            )),
            Some(ExitReason::GlobalTakeProfit)
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "short", 100.0, 90.0, 0.0, 0.0, 2.0, None, 0.0, 15.0
            )),
            Some(ExitReason::GlobalTakeProfit)
        );
    }

    #[test]
    fn fast_risk_reason_ignores_invalid_prices() {
        // entry/mark 非法时不得触发任何平仓，避免除零或脏数据误杀持仓。
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                0.0,
                96.0,
                95.0,
                110.0,
                5.0,
                Some(97.0),
                10.0,
                15.0
            )),
            None
        );
        assert_eq!(
            fast_risk_reason(&risk_input(
                "long",
                100.0,
                0.0,
                95.0,
                110.0,
                5.0,
                Some(97.0),
                10.0,
                15.0
            )),
            None
        );
    }

    #[test]
    fn fast_mark_tracks_peak_and_trough() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE positions(id INTEGER PRIMARY KEY, side TEXT, entry_price REAL, \
             mark_price REAL, peak_price REAL, trough_price REAL, venue_unrealized REAL, \
             venue_ts INTEGER, status TEXT); \
             INSERT INTO positions(id,side,entry_price,peak_price,trough_price,status) \
             VALUES(1,'long',100,0,0,'open'); \
             INSERT INTO positions(id,side,entry_price,peak_price,trough_price,status) \
             VALUES(2,'short',100,0,0,'open');",
        )
        .unwrap();

        apply_position_mark(&conn, 1, 110.0, 100.0, 1.0, 1.0).unwrap();
        apply_position_mark(&conn, 1, 90.0, 100.0, 1.0, 1.0).unwrap();
        let long: (f64, f64, f64) = conn
            .query_row(
                "SELECT mark_price, peak_price, trough_price FROM positions WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(long, (90.0, 110.0, 90.0), "多单上涨刷新峰值、下跌刷新谷值");

        apply_position_mark(&conn, 2, 90.0, 100.0, 1.0, -1.0).unwrap();
        apply_position_mark(&conn, 2, 110.0, 100.0, 1.0, -1.0).unwrap();
        let short: (f64, f64, f64) = conn
            .query_row(
                "SELECT mark_price, peak_price, trough_price FROM positions WHERE id=2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            short,
            (110.0, 90.0, 110.0),
            "空单低点刷新峰值、高点刷新谷值"
        );
    }

    #[test]
    fn fast_risk_reason_ignores_negative_and_nonfinite_invalidation() {
        // 失效价仅在有限正数时才参与判定。
        for ip in [-1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                fast_risk_reason(&risk_input(
                    "long",
                    100.0,
                    99.0,
                    0.0,
                    0.0,
                    5.0,
                    Some(ip),
                    0.0,
                    0.0
                )),
                None
            );
        }
    }
}
