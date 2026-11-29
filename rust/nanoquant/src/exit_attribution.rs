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
/// - 返回 `None` 表示没有可用的反向成交，调用方回退标记价 + `venue_sync`。
pub(crate) fn attribute_exit(
    position_side: &str,
    opened_at: i64,
    venue_trades: &[Value],
    venue_orders: &[Value],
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
    if let Some(trade) = candidates.iter().rev().find(|trade| {
        let order_id = order_id_of(trade);
        local_purposes.contains_key(&order_id)
    }) {
        let order_id = order_id_of(trade);
        let reason = local_purposes
            .get(&order_id)
            .cloned()
            .unwrap_or_else(|| "venue_sync".to_string());
        return Some(attribution(trade, &reason, venue_orders, &order_id));
    }

    // ② 交易所订单类型：条件单触发、强平都能直接从 type 判断。
    if let Some((trade, reason)) = candidates.iter().rev().find_map(|trade| {
        let order_id = order_id_of(trade);
        let reason = venue_orders
            .iter()
            .find(|order| order_id_of(order) == order_id)
            .and_then(|order| map_order_type(order["type"].as_str().unwrap_or("")))
            .map(str::to_string);
        reason.map(|reason| (*trade, reason))
    }) {
        let order_id = order_id_of(trade);
        return Some(attribution(trade, &reason, venue_orders, &order_id));
    }

    // ③ 有成交但认不出订单：保留成交价，原因回退同步，至少不再用标记价估盈亏。
    let trade = candidates.last().copied()?;
    let order_id = order_id_of(&trade);
    Some(attribution(&trade, "venue_sync", venue_orders, &order_id))
}

fn attribution(
    trade: &Value,
    reason: &str,
    venue_orders: &[Value],
    order_id: &str,
) -> ExitAttribution {
    let order = venue_orders
        .iter()
        .find(|order| order_id_of(order) == order_id)
        .map(compact_order);
    ExitAttribution {
        reason: reason.to_string(),
        exit_price: number(&trade["price"]),
        evidence: json!({
            "trade": compact_trade(trade),
            "order": order,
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
        .find_map(|key| {
            value[*key]
                .as_i64()
                .map(|id| id.to_string())
                .or_else(|| value[*key].as_str().map(str::to_string))
        })
        .unwrap_or_default()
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
        let exit = attribute_exit("long", 1_000, &trades, &orders, &BTreeMap::new()).unwrap();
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
        let exit = attribute_exit("short", 1_000, &trades, &orders, &BTreeMap::new()).unwrap();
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
        let exit = attribute_exit("long", 1_000, &trades, &orders, &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "liquidation");
    }

    #[test]
    fn unmatched_fill_falls_back_to_venue_sync() {
        let trades = vec![json!({
            "orderId": 15, "side": "SELL", "price": "97", "qty": "1", "time": 2_000_000
        })];
        let exit = attribute_exit("long", 1_000, &trades, &[], &BTreeMap::new()).unwrap();
        assert_eq!(exit.reason, "venue_sync");
        assert!((exit.exit_price - 97.0).abs() < 1e-9);
    }

    #[test]
    fn opposite_side_and_before_open_are_ignored() {
        let trades = vec![
            json!({"orderId": 16, "side": "BUY", "price": "100", "qty": "1", "time": 2_000_000}),
            json!({"orderId": 17, "side": "SELL", "price": "95", "qty": "1", "time": 500_000}),
        ];
        assert!(attribute_exit("long", 1_000, &trades, &[], &BTreeMap::new()).is_none());
    }

    #[test]
    fn latest_matching_fill_is_used() {
        let trades = vec![
            json!({"orderId": 18, "side": "SELL", "price": "98", "qty": "1", "time": 2_000_000}),
            json!({"orderId": 19, "side": "SELL", "price": "96", "qty": "1", "time": 3_000_000}),
        ];
        let exit = attribute_exit("long", 1_000, &trades, &[], &BTreeMap::new()).unwrap();
        assert!((exit.exit_price - 96.0).abs() < 1e-9);
    }
}
