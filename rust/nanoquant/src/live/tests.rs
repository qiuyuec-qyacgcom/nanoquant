use super::*;
use crate::submit::build_request;
use std::sync::Mutex;

#[test]
fn hedge_protection_params_keep_the_position_direction() {
    let filter = SymbolFilter {
        qty_step: 0.001,
        min_qty: 0.001,
        price_tick: 0.01,
        min_notional: 5.0,
    };
    for (position, expected, close_side) in [("long", "LONG", "SELL"), ("short", "SHORT", "BUY")] {
        let legs = protection_legs_mode("BTCUSDT", position, 95.0, 110.0, &filter, 5000, 0, true);
        assert_eq!(legs.len(), 2);
        for leg in legs {
            for params in [&leg.algo_params, &leg.legacy_params] {
                assert!(params
                    .iter()
                    .any(|(key, value)| key == "positionSide" && value == expected));
                assert!(params
                    .iter()
                    .any(|(key, value)| key == "side" && value == close_side));
                assert!(params
                    .iter()
                    .any(|(key, value)| key == "closePosition" && value == "true"));
            }
        }
    }
}

#[test]
fn single_side_order_parameters_distinguish_entry_and_close() {
    let entry =
        crate::sign::order_params("BTCUSDT", "BUY", "long", "0.25", "nq-entry", false, false);
    assert!(!entry.iter().any(|(key, _)| key == "positionSide"));
    assert!(!entry.iter().any(|(key, _)| key == "reduceOnly"));
    let close =
        crate::sign::order_params("BTCUSDT", "SELL", "long", "0.25", "nq-close", false, true);
    assert!(!close.iter().any(|(key, _)| key == "positionSide"));
    assert!(close
        .iter()
        .any(|(key, value)| key == "reduceOnly" && value == "true"));
}

#[test]
fn hedge_order_parameters_use_position_side_and_never_reduce_only() {
    for (side, position_side, closing) in [
        ("BUY", "long", false),
        ("SELL", "long", true),
        ("SELL", "short", false),
        ("BUY", "short", true),
    ] {
        let params = crate::sign::order_params(
            "BTCUSDT",
            side,
            position_side,
            "0.25",
            "nq-hedge",
            true,
            closing,
        );
        let expected = if position_side == "long" {
            "LONG"
        } else {
            "SHORT"
        };
        assert!(params
            .iter()
            .any(|(key, value)| key == "positionSide" && value == expected));
        assert!(!params.iter().any(|(key, _)| key == "reduceOnly"));
    }
}

/// 按脚本回包的假出口，同时记录发出去的请求。
struct FakeGateway {
    replies: Mutex<Vec<GatewayReply>>,
    sent: Mutex<Vec<String>>,
}

impl FakeGateway {
    fn new(replies: Vec<(u16, &str)>) -> Self {
        Self {
            replies: Mutex::new(
                replies
                    .into_iter()
                    .map(|(status, body)| GatewayReply {
                        status,
                        body: body.to_string(),
                        transport_failed: false,
                    })
                    .collect(),
            ),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn timeout() -> Self {
        Self {
            replies: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl Gateway for FakeGateway {
    fn send<'a>(&'a self, request: &'a PreparedRequest) -> GatewayFuture<'a> {
        self.sent.lock().unwrap().push(request.url.clone());
        let mut replies = self.replies.lock().unwrap();
        let reply = if replies.is_empty() {
            GatewayReply {
                status: 0,
                body: String::new(),
                transport_failed: true,
            }
        } else {
            replies.remove(0)
        };
        Box::pin(async move { reply })
    }
}

fn spec() -> OrderSpec {
    OrderSpec {
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        reduce_only: true,
        position_side: "long".into(),
        dual_side: false,
        purpose: "stop_loss".into(),
        client_order_id: "nq42".into(),
        order_type: "MARKET".into(),
        price: None,
        post_only: false,
    }
}

fn request() -> PreparedRequest {
    build_request(
        "POST",
        "https://a.example",
        ORDER_PATH,
        &spec().params(&SymbolFilter::default(), 5_000),
        "key",
        "secret",
        1_700_000_000_000,
        5_000,
    )
}

#[test]
fn quantities_are_floored_to_the_exchange_step() {
    let filter = SymbolFilter {
        qty_step: 0.001,
        min_qty: 0.001,
        price_tick: 0.1,
        min_notional: 5.0,
    };
    assert_eq!(filter.floor_qty(0.30000000000000004), 0.3);
    assert_eq!(filter.format_qty(0.3), "0.3");
    assert_eq!(filter.floor_qty(0.0009), 0.0);
    assert_eq!(filter.format_price(50_000.04), "50000");
    assert_eq!(filter.format_price(50_000.16), "50000.2");
}

#[test]
fn admission_rejects_qty_below_the_exchange_floor_and_min_notional() {
    let filter = SymbolFilter {
        qty_step: 0.001,
        min_qty: 0.01,
        price_tick: 0.1,
        min_notional: 5.0,
    };
    assert!(
        admit_qty(0.005, 50_000.0, &filter, 1.05).is_err(),
        "低于最小量"
    );
    assert!(
        admit_qty(0.01, 100.0, &filter, 1.05).is_err(),
        "名义价值不足"
    );
    assert_eq!(admit_qty(0.02, 50_000.0, &filter, 1.05).unwrap(), 0.02);
}

#[test]
fn a_zero_executed_order_is_accepted_not_filled() {
    let reply = classify_reply(
        "POST",
        200,
        r#"{"orderId":7,"status":"NEW","executedQty":"0","avgPrice":"0"}"#,
    );
    assert_eq!(
        reply,
        Reply::Accepted {
            order_id: "7".into(),
            status: "NEW".into()
        },
        "挂了未成不能写成本地已成交的仓位"
    );
}

#[test]
fn a_filled_order_carries_quantity_and_average_price() {
    let reply = classify_reply(
        "POST",
        200,
        r#"{"orderId":9,"status":"FILLED","executedQty":"0.25","avgPrice":"49850.5"}"#,
    );
    assert_eq!(
        reply,
        Reply::Filled {
            order_id: "9".into(),
            executed_qty: 0.25,
            avg_price: 49_850.5
        }
    );
}

#[test]
fn an_explicit_rejection_is_not_unknown() {
    let reply = classify_reply(
        "POST",
        400,
        r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
    );
    assert_eq!(
        reply,
        Reply::Rejected {
            code: -2019,
            message: "Margin is insufficient.".into()
        }
    );
}

#[test]
fn unreadable_bodies_and_5xx_are_unknown() {
    assert_eq!(
        classify_reply("POST", 200, "gateway timeout"),
        Reply::Unknown
    );
    assert_eq!(classify_reply("POST", 502, ""), Reply::Unknown);
    assert_eq!(
        classify_reply("POST", 429, ""),
        Reply::Rejected {
            code: 429,
            message: "HTTP 429 限频".into()
        },
        "429 必须让调用方暂停开仓，不能当成未知结果"
    );
    assert_eq!(
        classify_reply("POST", 418, ""),
        Reply::Rejected {
            code: 418,
            message: "HTTP 418 限频".into()
        }
    );
    assert_eq!(classify_reply("POST", 302, ""), Reply::Unknown);
}

#[test]
fn a_missing_order_is_reported_as_not_found() {
    let reply = classify_reply(
        "GET",
        400,
        r#"{"code":-2013,"msg":"Order does not exist."}"#,
    );
    assert_eq!(reply, Reply::NotFound, "-2013 只说明查不到，不代表没提交");
}

#[test]
fn reply_class_covers_all_business_outcomes() {
    assert_eq!(
        classify_reply(
            "POST",
            200,
            r#"{"orderId":1,"status":"FILLED","executedQty":"1","avgPrice":"100"}"#,
        )
        .class(),
        ReplyClass::Filled
    );
    assert_eq!(
        classify_reply(
            "POST",
            200,
            r#"{"orderId":2,"status":"PARTIALLY_FILLED","executedQty":"0.5","avgPrice":"100"}"#,
        )
        .class(),
        ReplyClass::PartiallyFilled
    );
    assert_eq!(
        classify_reply("POST", 200, r#"{"orderId":3,"status":"NEW"}"#).class(),
        ReplyClass::Accepted
    );
    assert_eq!(
        classify_reply("POST", 400, r#"{"code":-2019,"msg":"margin"}"#).class(),
        ReplyClass::Rejected
    );
    assert_eq!(
        classify_reply("GET", 400, r#"{"code":-2013}"#).class(),
        ReplyClass::NotFound
    );
    assert_eq!(classify_reply("POST", 500, "").class(), ReplyClass::Unknown);
}

#[tokio::test]
async fn a_transport_timeout_is_unknown_and_never_retried_here() {
    let gateway = FakeGateway::timeout();
    let reply = submit(&gateway, &request()).await;
    assert_eq!(reply, Reply::Unknown);
    assert_eq!(
        gateway.sent_count(),
        1,
        "只发一次，重发交给调用方的查询流程"
    );
}

#[tokio::test]
async fn a_rejected_write_is_reported_with_its_code() {
    let gateway = FakeGateway::new(vec![(
        400,
        r#"{"code":-1111,"msg":"Precision is over the maximum."}"#,
    )]);
    let reply = submit(&gateway, &request()).await;
    assert_eq!(
        reply,
        Reply::Rejected {
            code: -1111,
            message: "Precision is over the maximum.".into()
        }
    );
}

#[test]
fn algo_status_is_parsed_as_the_order_status() {
    let reply = classify_reply("POST", 200, r#"{"algoId":9,"algoStatus":"NEW"}"#);
    assert_eq!(
        reply,
        Reply::Accepted {
            order_id: "9".into(),
            status: "NEW".into()
        }
    );
}

#[test]
fn protection_legs_skip_zero_take_profit() {
    // 趋势仓开仓不再预置止盈价：只挂止损腿，不能造出 0 价止盈单。
    let legs = protection_legs(
        "BTCUSDT",
        "long",
        49_000.0,
        0.0,
        &SymbolFilter::default(),
        5_000,
        1,
    );
    assert_eq!(legs.len(), 1);
    assert_eq!(legs[0].kind, "STOP_MARKET");
}

#[test]
fn protection_legs_quote_the_close_side_and_skip_empty_prices() {
    let filter = SymbolFilter::default();
    let legs = protection_legs("BTCUSDT", "long", 49_000.0, 52_000.0, &filter, 5_000, 1);
    assert_eq!(legs.len(), 2);
    assert_eq!(legs[0].kind, "STOP_MARKET");
    // 参数顺序就是签名顺序：错一位签名就对不上，条件单会被拒，仓位等于裸奔。
    let keys: Vec<&str> = legs[0]
        .algo_params
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            "algoType",
            "symbol",
            "side",
            "type",
            "triggerPrice",
            "closePosition",
            "workingType",
            "priceProtect",
            "clientAlgoId",
            "recvWindow"
        ],
        "保护单参数顺序必须与 legacy 内核一致"
    );
    let side = legs[0]
        .algo_params
        .iter()
        .find(|(key, _)| key == "side")
        .map(|(_, value)| value.as_str());
    assert_eq!(side, Some("SELL"), "平多必须用 SELL");
    assert!(legs[0]
        .algo_params
        .iter()
        .any(|(key, value)| key == "closePosition" && value == "true"));
    let short = protection_legs("BTCUSDT", "short", 1.0, 1.0, &filter, 5_000, 1);
    let side = short[0]
        .algo_params
        .iter()
        .find(|(key, _)| key == "side")
        .map(|(_, value)| value.as_str());
    assert_eq!(side, Some("BUY"), "平空必须用 BUY");

    let none = protection_legs("BTCUSDT", "long", 0.0, 0.0, &filter, 5_000, 1);
    assert!(none.is_empty(), "没有保护价就不该挂条件单");
}

#[tokio::test]
async fn a_rejected_algo_leg_falls_back_to_the_legacy_order_endpoint() {
    let gateway = FakeGateway::new(vec![
        (400, r#"{"code":-4120,"msg":"use algo"}"#),
        (200, r#"{"orderId":11,"status":"NEW"}"#),
    ]);
    let mut gate = BanGate::new();
    let legs = protection_legs(
        "BTCUSDT",
        "long",
        49_000.0,
        52_000.0,
        &SymbolFilter::default(),
        5_000,
        1,
    );
    let failure = place_protection_leg(
        &mut gate,
        &gateway,
        "https://a.example",
        "key",
        "secret",
        &legs[0],
    )
    .await;
    assert!(
        failure.failure.is_none(),
        "明确拒绝可以回落，回落成功就算挂上"
    );
    assert_eq!(failure.exchange_order_id, "11");
    let sent = gateway.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains(ALGO_PATH));
    assert!(sent[1].contains(ORDER_PATH));
}

#[tokio::test]
async fn an_unknown_protection_result_never_falls_back() {
    let gateway = FakeGateway::timeout();
    let mut gate = BanGate::new();
    let legs = protection_legs(
        "BTCUSDT",
        "long",
        49_000.0,
        52_000.0,
        &SymbolFilter::default(),
        5_000,
        1,
    );
    let failure = place_protection_leg(
        &mut gate,
        &gateway,
        "https://a.example",
        "key",
        "secret",
        &legs[0],
    )
    .await;
    assert!(failure.unknown, "未知结果必须标记，下一轮不能再挂");
    assert!(failure.failure.unwrap().contains("未知"));
    assert_eq!(gateway.sent_count(), 1, "未知结果回落等于挂第二套保护单");
}

#[tokio::test]
async fn a_rejected_protection_leg_is_reported_as_failure() {
    let gateway = FakeGateway::new(vec![(
        400,
        r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
    )]);
    let mut gate = BanGate::new();
    let legs = protection_legs(
        "BTCUSDT",
        "long",
        49_000.0,
        52_000.0,
        &SymbolFilter::default(),
        5_000,
        1,
    );
    let failure = place_protection_leg(
        &mut gate,
        &gateway,
        "https://a.example",
        "key",
        "secret",
        &legs[0],
    )
    .await;
    assert!(
        failure.failure.unwrap().contains("-2019"),
        "拒单必须上报给调用方"
    );
    assert!(!failure.unknown, "明确拒单可以安全重试，不算未知");
}
