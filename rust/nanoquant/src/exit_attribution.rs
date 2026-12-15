//! 交易所侧平仓归因：先匹配成交与条件单，匹配不到才回退 `venue_sync`。
//!
//! 对账接口只读 `userTrades` / `allOrders`，不写库、不发单。一个仓位可能有多笔
//! 反向成交（部分止盈、分批平仓），归因优先选本地订单 purpose 能对上的那一笔，
//! 其次看交易所订单类型，最后才按「交易所侧已无仓位」记成同步。

use std::collections::BTreeMap;

use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExitAttribution {
    pub reason: String,
    pub exit_price: f64,
    pub evidence: Value,
}

/// 把交易所成交/订单映射成真实退出原因。
///
/// - `opened_at` 是秒；币安成交时间是毫秒。
/// - 只认与仓位方向相反的成交：多仓由 SELL 平，空仓由 BUY 平。
/// - `venue_algo_orders` 是 `/fapi/v1/allAlgoOrders` 的历史保护单。Algo 保护单
///   触发后交易所会新生成一笔 MARKET 单，orderId 与 algoId 不同，只能靠
///   `actualOrderId` 找回原保护单；否则止损会被误记成 `venue_sync`。
/// - 返回 `None` 表示没有可用的反向成交，调用方回退标记价 + `venue_sync`。
pub(crate) fn attribute_exit(
    position_side: &str,
    opened_at: i64,
    venue_trades: &[Value],
    venue_orders: &[Value],
    venue_algo_orders: &[Value],
    local_purposes: &BTreeMap<String, String>,
) -> Option<ExitAttribution> {
    let close_side = match position_side {
        "long" => "SELL",
        "short" => "BUY",
        _ => return None,
    };
    let opened_ms = opened_at.max(0).saturating_mul(1000);
    let mut candidates: Vec<&Value> = venue_trades
        .iter()
        .filter(|trade| {
            trade["side"].as_str() == Some(close_side)
                && number(&trade["price"]) > 0.0
                && number(&trade["qty"]) > 0.0
                && trade_time_ms(trade) >= opened_ms
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|trade| trade_time_ms(trade));

    // ① 本地订单 purpose 最可信：引擎自己发的止损/止盈单，交易所回报的 orderId 能对上。
    //    Algo 保护单触发时成交的是另一笔 MARKET 单，先用 actualOrderId 找回 algoId。
    if let Some(trade) = candidates.iter().rev().find(|trade| {
        let order_id = order_id_of(trade);
        local_purposes.contains_key(&order_id)
            || trade_algo_order(trade, venue_algo_orders)
                .map(|order| local_purposes.contains_key(&id_text(&order["algoId"])))
                .unwrap_or(false)
    }) {
        let order_id = order_id_of(trade);
        let algo = trade_algo_order(trade, venue_algo_orders);
        let reason = local_purposes
            .get(&order_id)
            .or_else(|| algo.and_then(|order| local_purposes.get(&id_text(&order["algoId"]))))
            .cloned()
            .unwrap_or_else(|| "venue_sync".to_string());
        return Some(attribution(trade, &reason, venue_orders, algo, &order_id));
    }

    // ② 交易所订单类型：条件单触发、强平都能直接从 type 判断。
    //    触发单本身可能是 MARKET，必须再查同 symbol 的历史 Algo 单。
    if let Some((trade, reason, algo)) = candidates.iter().rev().find_map(|trade| {
        let order_id = order_id_of(trade);
        let algo = trade_algo_order(trade, venue_algo_orders);
        let reason = venue_orders
            .iter()
            .find(|order| order_id_of(order) == order_id)
            .and_then(|order| map_order_type(order["type"].as_str().unwrap_or("")))
            .map(str::to_string)
            .or_else(|| algo.and_then(algo_order_type));
        reason.map(|reason| (*trade, reason, algo))
    }) {
        let order_id = order_id_of(&trade);
        return Some(attribution(&trade, &reason, venue_orders, algo, &order_id));
    }

    // ③ 有成交但认不出订单：保留成交价，原因回退同步，至少不再用标记价估盈亏。
    let trade = candidates.last().copied()?;
    let order_id = order_id_of(&trade);
    let algo = trade_algo_order(&trade, venue_algo_orders);
    Some(attribution(
        &trade,
        "venue_sync",
        venue_orders,
        algo,
        &order_id,
    ))
}

/// 只用历史 Algo 保护单归因。
///
/// 成交查询失败或查不到反向成交时，交易所已成交的保护单仍能给出真实原因与成交价；
/// 否则只能按标记价记 `venue_sync`，盈亏会被标记价带偏（线上 30 笔 venue_sync 平均亏 31% ROI）。
pub(crate) fn attribute_exit_from_algo_orders(
    position_side: &str,
    opened_at: i64,
    venue_algo_orders: &[Value],
    local_purposes: &BTreeMap<String, String>,
) -> Option<ExitAttribution> {
    let close_side = match position_side {
        "long" => "SELL",
        "short" => "BUY",
        _ => return None,
    };
    let opened_ms = opened_at.max(0).saturating_mul(1_000);
    let mut candidates: Vec<(&Value, f64, &'static str)> = venue_algo_orders
        .iter()
        .filter_map(|order| {
            let status = order["algoStatus"]
                .as_str()
                .or_else(|| order["status"].as_str())
                .unwrap_or("");
            if !status.eq_ignore_ascii_case("FILLED") {
                return None;
            }
            let side = order["side"].as_str().unwrap_or("");
            let close_position = order["closePosition"]
                .as_bool()
                .or_else(|| order["closePosition"].as_str().map(|value| value == "true"))
                .unwrap_or(false);
            if side != close_side && !close_position {
                return None;
            }
            if algo_time_ms(order) < opened_ms.saturating_sub(60_000) {
                return None;
            }
            // 成交价优先用 avgPrice；交易所不回 avgPrice 时退化成触发价，
            // 也比按当前标记价补记准得多（标记价可能已经离场很久）。
            let avg = number(&order["avgPrice"]);
            if avg > 0.0 {
                return Some((order, avg, "algo_order"));
            }
            let trigger = number(&order["triggerPrice"]);
            if trigger > 0.0 {
                return Some((order, trigger, "algo_trigger"));
            }
            None
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|(order, _, _)| algo_time_ms(order));
    let (order, price, price_source) = candidates.last().copied()?;
    let algo_id = id_text(&order["algoId"]);
    let reason = local_purposes
        .get(&algo_id)
        .cloned()
        .or_else(|| algo_order_type(order))
        .unwrap_or_else(|| "venue_sync".to_string());
    Some(ExitAttribution {
        reason,
        exit_price: price,
        evidence: json!({
            "algo_order": compact_algo_order(order),
            "price_source": price_source,
        }),
    })
}

fn attribution(
    trade: &Value,
    reason: &str,
    venue_orders: &[Value],
    algo_order: Option<&Value>,
    order_id: &str,
) -> ExitAttribution {
    let order = venue_orders
        .iter()
        .find(|order| order_id_of(order) == order_id)
        .map(compact_order);
    let algo_order = algo_order.map(compact_algo_order);
    ExitAttribution {
        reason: reason.to_string(),
        exit_price: number(&trade["price"]),
        evidence: json!({
            "trade": compact_trade(trade),
            "order": order,
            "algo_order": algo_order,
            "price_source": "trade",
        }),
    }
}

fn compact_trade(trade: &Value) -> Value {
    json!({
        "orderId": order_id_of(trade),
        "side": trade["side"],
        "price": trade["price"],
        "qty": trade["qty"],
        "time": trade_time_ms(trade),
        "realizedPnl": trade["realizedPnl"],
    })
}

fn compact_order(order: &Value) -> Value {
    json!({
        "orderId": order_id_of(order),
        "type": order["type"],
        "status": order["status"],
        "side": order["side"],
        "stopPrice": order["stopPrice"],
        "avgPrice": order["avgPrice"],
        "executedQty": order["executedQty"],
        "time": order["time"],
    })
}

fn compact_algo_order(order: &Value) -> Value {
    json!({
        "algoId": id_text(&order["algoId"]),
        "actualOrderId": id_text(&order["actualOrderId"]),
        "type": order["orderType"].as_str().or_else(|| order["type"].as_str()).unwrap_or(""),
        "status": order["algoStatus"].as_str().or_else(|| order["status"].as_str()).unwrap_or(""),
        "side": order["side"],
        "triggerPrice": order["triggerPrice"],
        "avgPrice": order["avgPrice"],
        "executedQty": order["executedQty"],
        "closePosition": order["closePosition"],
        "createTime": order["createTime"].as_i64().or_else(|| order["time"].as_i64()),
    })
}

/// Algo 单的时间：优先触发/更新时间，其次创建时间。
fn algo_time_ms(order: &Value) -> i64 {
    order["updateTime"]
        .as_i64()
        .or_else(|| order["triggerTime"].as_i64())
        .or_else(|| order["createTime"].as_i64())
        .or_else(|| order["time"].as_i64())
        .unwrap_or(0)
}

/// 触发保护单后成交单的 orderId 会换成 `actualOrderId`，只能靠它找回原 Algo 单。
fn trade_algo_order<'a>(trade: &Value, venue_algo_orders: &'a [Value]) -> Option<&'a Value> {
    let trade_id = order_id_of(trade);
    if trade_id.is_empty() {
        return None;
    }
    venue_algo_orders.iter().find(|order| {
        let actual = id_text(&order["actualOrderId"]);
        let algo = id_text(&order["algoId"]);
        (!actual.is_empty() && actual != "0" && actual == trade_id)
            || (!algo.is_empty() && algo == trade_id)
    })
}

fn algo_order_type(order: &Value) -> Option<String> {
    order["orderType"]
        .as_str()
        .or_else(|| order["type"].as_str())
        .and_then(map_order_type)
        .map(str::to_string)
}

fn map_order_type(order_type: &str) -> Option<&'static str> {
    match order_type.to_ascii_uppercase().as_str() {
        "STOP" | "STOP_MARKET" | "TRAILING_STOP_MARKET" => Some("stop_loss"),
        "TAKE_PROFIT" | "TAKE_PROFIT_MARKET" => Some("take_profit"),
        "LIQUIDATION" | "ADL" => Some("liquidation"),
        _ => None,
    }
}

fn order_id_of(value: &Value) -> String {
    ["orderId", "algoId"]
        .iter()
        .map(|key| id_text(&value[*key]))
        .find(|id| !id.is_empty())
        .unwrap_or_default()
}

fn id_text(value: &Value) -> String {
    if let Some(id) = value.as_i64() {
        id.to_string()
    } else if let Some(id) = value.as_u64() {
        id.to_string()
    } else {
        value.as_str().map(str::to_string).unwrap_or_default()
    }
}

fn trade_time_ms(trade: &Value) -> i64 {
    trade["time"]
        .as_i64()
        .or_else(|| trade["time"].as_str().and_then(|text| text.parse().ok()))
        .unwrap_or(0)
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        .filter(|parsed| parsed.is_finite())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn purposes(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(id, purpose)| (id.to_string(), purpose.to_string()))
            .collect()
    }

    #[test]
    fn stop_market_fill_maps_to_stop_loss() {
        let trades = vec![json!({
            "orderId": 11, "side": "SELL", "price": "95.5", "qty": "1", "time": 2_000_000
        })];
        let orders = vec![json!({
            "orderId": 11, "type": "STOP_MARKET", "status": "FILLED", "side": "SELL"
        })];
        let exit = attribute_exit("long", 1_000, &trades, &orders, &[], &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "stop_loss");
        assert!((exit.exit_price - 95.5).abs() < 1e-9);
        assert_eq!(exit.evidence["order"]["type"], "STOP_MARKET");
    }

    #[test]
    fn take_profit_market_fill_maps_to_take_profit() {
        let trades = vec![json!({
            "orderId": 12, "side": "BUY", "price": "105", "qty": "1", "time": 2_000_000
        })];
        let orders = vec![json!({
            "orderId": 12, "type": "TAKE_PROFIT_MARKET", "status": "FILLED", "side": "BUY"
        })];
        let exit = attribute_exit("short", 1_000, &trades, &orders, &[], &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "take_profit");
    }

    #[test]
    fn local_purpose_wins_over_exchange_order_type() {
        let trades = vec![json!({
            "orderId": 13, "side": "SELL", "price": "99", "qty": "0.5", "time": 2_000_000
        })];
        let orders = vec![json!({
            "orderId": 13, "type": "MARKET", "status": "FILLED", "side": "SELL"
        })];
        let exit = attribute_exit(
            "long",
            1_000,
            &trades,
            &orders,
            &[],
            &purposes(&[("13", "partial_take_profit")]),
        )
        .unwrap();
        assert_eq!(exit.reason, "partial_take_profit");
    }

    #[test]
    fn liquidation_maps_to_liquidation() {
        let trades = vec![json!({
            "orderId": 14, "side": "SELL", "price": "90", "qty": "1", "time": 2_000_000
        })];
        let orders = vec![json!({
            "orderId": 14, "type": "LIQUIDATION", "status": "FILLED", "side": "SELL"
        })];
        let exit = attribute_exit("long", 1_000, &trades, &orders, &[], &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "liquidation");
    }

    #[test]
    fn unmatched_fill_falls_back_to_venue_sync() {
        let trades = vec![json!({
            "orderId": 15, "side": "SELL", "price": "97", "qty": "1", "time": 2_000_000
        })];
        let exit = attribute_exit("long", 1_000, &trades, &[], &[], &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "venue_sync");
        assert!((exit.exit_price - 97.0).abs() < 1e-9);
    }

    #[test]
    fn opposite_side_and_before_open_are_ignored() {
        let trades = vec![
            json!({"orderId": 16, "side": "BUY", "price": "100", "qty": "1", "time": 2_000_000}),
            json!({"orderId": 17, "side": "SELL", "price": "95", "qty": "1", "time": 500_000}),
        ];
        assert!(attribute_exit("long", 1_000, &trades, &[], &[], &BTreeMap::new()).is_none());
    }

    #[test]
    fn latest_matching_fill_is_used() {
        let trades = vec![
            json!({"orderId": 18, "side": "SELL", "price": "98", "qty": "1", "time": 2_000_000}),
            json!({"orderId": 19, "side": "SELL", "price": "96", "qty": "1", "time": 3_000_000}),
        ];
        let exit = attribute_exit("long", 1_000, &trades, &[], &[], &BTreeMap::new()).unwrap();
        assert!((exit.exit_price - 96.0).abs() < 1e-9);
    }

    #[test]
    fn algo_trigger_fill_matches_actual_order_id() {
        // 保护单 algoId 是 4000；触发后交易所生成 orderId=777 的 MARKET 单。
        let trades = vec![json!({
            "orderId": 777, "side": "SELL", "price": "95", "qty": "1", "time": 2_000_000
        })];
        let orders = vec![json!({
            "orderId": 777, "type": "MARKET", "status": "FILLED", "side": "SELL"
        })];
        let algos = vec![json!({
            "algoId": 4000, "actualOrderId": 777, "orderType": "STOP_MARKET",
            "algoStatus": "FINISHED", "side": "SELL", "closePosition": true
        })];
        let exit =
            attribute_exit("long", 1_000, &trades, &orders, &algos, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "stop_loss");
        assert_eq!(exit.evidence["algo_order"]["algoId"], "4000");
        assert_eq!(exit.evidence["algo_order"]["actualOrderId"], "777");
    }

    #[test]
    fn local_algo_purpose_wins_when_actual_order_id_matches() {
        let trades = vec![json!({
            "orderId": 888, "side": "BUY", "price": "105", "qty": "1", "time": 2_000_000
        })];
        let algos = vec![json!({
            "algoId": 5000, "actualOrderId": 888, "orderType": "STOP_MARKET"
        })];
        let exit = attribute_exit(
            "short",
            1_000,
            &trades,
            &[],
            &algos,
            &purposes(&[("5000", "take_profit")]),
        )
        .unwrap();
        assert_eq!(
            exit.reason, "take_profit",
            "本地 purpose 必须优先于交易所类型"
        );
    }

    #[test]
    fn unknown_market_fill_keeps_algo_evidence() {
        let trades = vec![json!({
            "orderId": 999, "side": "SELL", "price": "97", "qty": "1", "time": 2_000_000
        })];
        let algos = vec![json!({"algoId": 6000, "actualOrderId": "999"})];
        let exit = attribute_exit("long", 1_000, &trades, &[], &algos, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "venue_sync");
        assert_eq!(exit.evidence["algo_order"]["algoId"], "6000");
    }

    #[test]
    fn filled_algo_order_recovers_stop_reason_without_trades() {
        // 成交查询失败时，已成交的保护单仍要给出真实原因与成交价，
        // 不能一律按标记价记 venue_sync（线上那批平均亏 31% ROI）。
        let algos = vec![json!({
            "algoId": 7000,
            "orderType": "STOP_MARKET",
            "algoStatus": "FILLED",
            "side": "SELL",
            "avgPrice": "95.5",
            "executedQty": "1",
            "createTime": 1_500_000,
            "updateTime": 2_000_000
        })];
        let exit =
            attribute_exit_from_algo_orders("long", 1_000, &algos, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "stop_loss");
        assert!((exit.exit_price - 95.5).abs() < 1e-9);
        assert_eq!(exit.evidence["price_source"], "algo_order");
    }

    #[test]
    fn algo_only_attribution_ignores_unfilled_and_wrong_side_orders() {
        let algos = vec![
            json!({
                "algoId": 8000, "orderType": "STOP_MARKET", "algoStatus": "NEW", "side": "SELL",
                "avgPrice": "95.5", "createTime": 2_000_000
            }),
            json!({
                "algoId": 8001, "orderType": "TAKE_PROFIT_MARKET", "algoStatus": "FILLED", "side": "BUY",
                "avgPrice": "110", "createTime": 2_000_000
            }),
        ];
        assert!(attribute_exit_from_algo_orders("long", 1_000, &algos, &BTreeMap::new()).is_none());
        let exit =
            attribute_exit_from_algo_orders("short", 1_000, &algos, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "take_profit");
        assert!((exit.exit_price - 110.0).abs() < 1e-9);
    }

    #[test]
    fn local_purpose_wins_in_algo_only_attribution() {
        let algos = vec![json!({
            "algoId": 9000,
            "orderType": "STOP_MARKET",
            "algoStatus": "FILLED",
            "side": "SELL",
            "avgPrice": "95",
            "updateTime": 2_000_000
        })];
        let exit = attribute_exit_from_algo_orders(
            "long",
            1_000,
            &algos,
            &purposes(&[("9000", "stop_loss")]),
        )
        .unwrap();
        assert_eq!(exit.reason, "stop_loss");
    }

    #[test]
    fn algo_only_attribution_falls_back_to_trigger_price() {
        // 交易所不回 avgPrice 时用触发价：比按当前标记价补记准得多
        // （标记价可能已经离场很久，线上那批 venue_sync 平均亏 31% ROI）。
        let algos = vec![json!({
            "algoId": 9100,
            "orderType": "STOP_MARKET",
            "algoStatus": "FILLED",
            "side": "SELL",
            "triggerPrice": "94.5",
            "updateTime": 2_000_000
        })];
        let exit =
            attribute_exit_from_algo_orders("long", 1_000, &algos, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "stop_loss");
        assert!((exit.exit_price - 94.5).abs() < 1e-9);
        assert_eq!(exit.evidence["price_source"], "algo_trigger");
    }
}
