//! 实盘下单：参数组装、回执判定、未知结果查询与保护单。
//!
//! 三条硬规矩，和 `submit.rs` 的错误分类保持一致：
//! 1. 写请求超时/连接中断/5xx 一律是**结果未知**，必须查询确认，绝不重发；
//! 2. 只有明确拒单（带 code 的 4xx）才算失败，可以继续下一轮；
//! 3. 保护单结果未知时也绝不回退重发，否则会挂出两套条件单。

#[cfg(test)]
use crate::submit::ReplyClass;
use crate::submit::{BanGate, PreparedRequest};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) const ORDER_PATH: &str = "/fapi/v1/order";
pub(crate) const ALGO_PATH: &str = "/fapi/v1/algoOrder";

/// 交易对的步进与下限。取值来自 `trading_symbols`，缺失时回落到保守默认。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SymbolFilter {
    pub qty_step: f64,
    pub min_qty: f64,
    pub price_tick: f64,
    pub min_notional: f64,
}

impl Default for SymbolFilter {
    fn default() -> Self {
        Self {
            qty_step: 0.001,
            min_qty: 0.001,
            price_tick: 0.01,
            min_notional: 5.0,
        }
    }
}

impl SymbolFilter {
    pub(crate) fn floor_qty(&self, qty: f64) -> f64 {
        floor_to_step(qty, self.qty_step)
    }

    pub(crate) fn ceil_qty(&self, qty: f64) -> f64 {
        ceil_to_step(qty, self.qty_step)
    }

    /// 按步进上取整后的真实最小可下单量。
    ///
    /// 交易所只保证「数量 ≥ min_qty」和「名义额 ≥ min_notional」，
    /// 真实门槛是两者里更严的那个，卡在 min_qty 上常常仍被 -1013 拒。
    pub(crate) fn effective_min_qty(&self, price: f64) -> f64 {
        let min_by_notional = if price.is_finite() && price > 0.0 {
            ceil_to_step(self.min_notional / price, self.qty_step)
        } else {
            0.0
        };
        self.min_qty
            .max(min_by_notional)
            .max(self.qty_step)
            .max(0.0)
    }

    pub(crate) fn effective_min_notional(&self, price: f64) -> f64 {
        round_n(self.effective_min_qty(price) * price, 8)
    }

    pub(crate) fn validate(&self, qty: f64, price: f64) -> Result<(), String> {
        if !qty.is_finite() || qty <= 0.0 {
            return Err("数量为 0".into());
        }
        if qty + 1e-12 < self.min_qty {
            return Err(format!("低于最小数量 {}", self.min_qty));
        }
        let notional = qty * price;
        if notional + 1e-9 < self.min_notional {
            return Err(format!(
                "名义额 {notional:.4} USDT 低于交易所下限 {} USDT",
                self.min_notional
            ));
        }
        Ok(())
    }

    pub(crate) fn format_qty(&self, qty: f64) -> String {
        format_number(qty, decimals_of(self.qty_step))
    }

    pub(crate) fn format_price(&self, price: f64) -> String {
        format_number(price, decimals_of(self.price_tick))
    }
}

fn round_n(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

/// 交易所拒绝的精度问题几乎都来自浮点尾巴：0.1*3 是 0.30000000000000004。
pub(crate) fn floor_to_step(value: f64, step: f64) -> f64 {
    if !value.is_finite() || !step.is_finite() || step <= 0.0 {
        return value;
    }
    let steps = (value / step + 1e-9).floor();
    format_number(steps * step, decimals_of(step))
        .parse()
        .unwrap_or(0.0)
}

pub(crate) fn ceil_to_step(value: f64, step: f64) -> f64 {
    if !value.is_finite() || !step.is_finite() || step <= 0.0 {
        return value;
    }
    let steps = (value / step - 1e-9).ceil();
    format_number(steps * step, decimals_of(step))
        .parse()
        .unwrap_or(0.0)
}

pub(crate) fn decimals_of(step: f64) -> usize {
    if !step.is_finite() || step <= 0.0 {
        return 8;
    }
    let mut scaled = step;
    for digits in 0..=8 {
        if (scaled - scaled.round()).abs() < 1e-9 {
            return digits;
        }
        scaled *= 10.0;
    }
    8
}

fn format_number(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        return "0".into();
    }
    let text = format!("{value:.decimals$}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".into()
    } else {
        trimmed.to_string()
    }
}

/// 一笔准备发出的订单。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OrderSpec {
    pub symbol: String,
    /// 交易所方向：平多 SELL，平空 BUY。
    pub side: String,
    pub qty: f64,
    pub reduce_only: bool,
    pub position_side: String,
    pub dual_side: bool,
    pub purpose: String,
    pub client_order_id: String,
    /// "MARKET" 或 "LIMIT"。
    pub order_type: String,
    /// 限价单价格；市价单为 None。
    pub price: Option<f64>,
    /// 只做 Maker：LIMIT + GTX，无法立即成交就被交易所拒掉。
    pub post_only: bool,
}

impl OrderSpec {
    pub(crate) fn params(
        &self,
        filter: &SymbolFilter,
        recv_window_ms: i64,
    ) -> Vec<(String, String)> {
        let price = self.price.map(|price| filter.format_price(price));
        let mut params = crate::sign::order_params_typed(
            &self.symbol,
            &self.side,
            &self.position_side,
            &filter.format_qty(self.qty),
            &self.client_order_id,
            self.dual_side,
            self.reduce_only,
            &self.order_type,
            price.as_deref(),
            self.post_only,
        );
        params.push(("recvWindow".into(), recv_window_ms.to_string()));
        params
    }
}

/// 开仓前的准入。只有通过这里的数量才允许真正发到交易所。
pub(crate) fn admit_qty(
    qty: f64,
    price: f64,
    filter: &SymbolFilter,
    notional_buffer: f64,
) -> Result<f64, String> {
    if !price.is_finite() || price <= 0.0 {
        return Err("标记价无效，拒绝下单".into());
    }
    if !qty.is_finite() || qty <= 0.0 {
        return Err("下单数量无效".into());
    }
    let qty = filter.floor_qty(qty);
    let min_qty = filter.effective_min_qty(price);
    if qty <= 0.0 || qty + 1e-12 < min_qty {
        return Err(format!("数量 {qty} 低于交易所最小可下单量 {min_qty}"));
    }
    let buffer = notional_buffer.max(1.0);
    let need = filter.effective_min_notional(price) * buffer;
    let notional = qty * price;
    if need > 0.0 && notional + 1e-9 < need {
        return Err(format!("名义价值 {notional:.4} 低于交易所下限 {need:.4}"));
    }
    filter.validate(qty, price)?;
    Ok(qty)
}

/// 交易所对一次写请求的结论。

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reply {
    Filled {
        order_id: String,
        executed_qty: f64,
        avg_price: f64,
    },
    /// 已受理但还没成交（限价单）或成交量为 0。
    Accepted {
        order_id: String,
        status: String,
    },
    Rejected {
        code: i64,
        message: String,
    },
    /// -2013：按 clientOrderId 查不到。它**不代表**订单没提交。
    NotFound,
    Unknown,
}

impl Reply {
    #[cfg(test)]
    pub(crate) fn class(&self) -> ReplyClass {
        match self {
            Reply::Filled { .. } => ReplyClass::Filled,
            Reply::Accepted { status, .. } if status.eq_ignore_ascii_case("PARTIALLY_FILLED") => {
                ReplyClass::PartiallyFilled
            }
            Reply::Accepted { .. } => ReplyClass::Accepted,
            Reply::Rejected { .. } => ReplyClass::Rejected,
            Reply::NotFound => ReplyClass::NotFound,
            Reply::Unknown => ReplyClass::Unknown,
        }
    }

    pub(crate) fn status_text(&self) -> String {
        match self {
            Reply::Filled { .. } => "FILLED".into(),
            Reply::Accepted { status, .. } => {
                if status.is_empty() {
                    "NEW".into()
                } else {
                    status.clone()
                }
            }
            Reply::Rejected { .. } => "REJECTED".into(),
            Reply::NotFound => "NOT_FOUND".into(),
            Reply::Unknown => "UNKNOWN".into(),
        }
    }
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        .filter(|parsed| parsed.is_finite())
        .unwrap_or(0.0)
}

/// 判定一次回执。`method` 只用于区分读写，写请求才把不可读正文当未知。
pub(crate) fn classify_reply(method: &str, status: u16, body: &str) -> Reply {
    // 429/418 是限频/IP 封禁，不是「未知」：必须让调用方停开仓并退避，
    // 否则继续重试只会把封禁续期。
    if status == 429 || status == 418 {
        return Reply::Rejected {
            code: status as i64,
            message: format!("HTTP {status} 限频"),
        };
    }
    // 5xx/429/3xx 与「2xx 但正文不可读」都由 `interpret` 判成结果未知，
    // 这里复用同一套分类，避免两处规则漂移。
    if crate::submit::interpret(method, status, body).uncertain {
        return Reply::Unknown;
    }
    let Some(parsed) = serde_json::from_str::<Value>(body).ok() else {
        return Reply::Unknown;
    };
    if (200..300).contains(&status) {
        let order_id = ["orderId", "algoId"]
            .iter()
            .find_map(|key| {
                parsed[*key]
                    .as_i64()
                    .map(|id| id.to_string())
                    .or_else(|| parsed[*key].as_str().map(str::to_string))
            })
            .unwrap_or_default();
        let status_text = parsed["status"]
            .as_str()
            .or_else(|| parsed["algoStatus"].as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        let executed_qty = number(&parsed["executedQty"]);
        let avg_price = number(&parsed["avgPrice"]);
        if status_text == "FILLED"
            || (matches!(
                status_text.as_str(),
                "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH"
            ) && executed_qty > 0.0)
        {
            return Reply::Filled {
                order_id,
                executed_qty,
                avg_price,
            };
        }
        return Reply::Accepted {
            order_id,
            status: status_text,
        };
    }
    let code = parsed["code"].as_i64().unwrap_or(-1);
    if code == -2013 {
        return Reply::NotFound;
    }
    Reply::Rejected {
        code,
        message: parsed["msg"].as_str().unwrap_or("").to_string(),
    }
}

pub(crate) fn client_order_id(prefix: &str, tag: &str, index: usize) -> String {
    let tag: String = tag
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    format!("{prefix}{}{:02}{tag}", crate::now_millis(), index % 100)
}

#[derive(Debug, Clone)]
pub(crate) struct GatewayReply {
    pub status: u16,
    pub body: String,
    pub transport_failed: bool,
}

pub(crate) type GatewayFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = GatewayReply> + Send + 'a>>;

/// 交易所出口。测试用假实现替换，业务代码只依赖这个接口。
pub(crate) trait Gateway: Send + Sync {
    fn send<'a>(&'a self, request: &'a PreparedRequest) -> GatewayFuture<'a>;
}

pub(crate) struct HttpGateway {
    transport: crate::submit::Transport,
}

impl HttpGateway {
    pub(crate) fn new() -> Self {
        Self {
            // 跨周期复用连接池：否则每 15 秒都要重新 TCP/TLS 握手，尾延迟不可控。
            transport: crate::submit::Transport::shared(),
        }
    }
}

impl Default for HttpGateway {
    fn default() -> Self {
        Self::new()
    }
}

impl Gateway for HttpGateway {
    fn send<'a>(&'a self, request: &'a PreparedRequest) -> GatewayFuture<'a> {
        Box::pin(async move {
            match self.transport.send_raw(request).await {
                Ok((status, body)) => GatewayReply {
                    status,
                    body,
                    transport_failed: false,
                },
                Err(()) => GatewayReply {
                    status: 0,
                    body: String::new(),
                    transport_failed: true,
                },
            }
        })
    }
}

pub(crate) async fn submit(gateway: &dyn Gateway, request: &PreparedRequest) -> Reply {
    let reply = gateway.send(request).await;
    if reply.transport_failed {
        return Reply::Unknown;
    }
    classify_reply(&request.method, reply.status, &reply.body)
}

pub(crate) fn query_params(
    symbol: &str,
    client_order_id: &str,
    recv_window_ms: i64,
) -> Vec<(String, String)> {
    vec![
        ("symbol".to_string(), symbol.to_string()),
        ("origClientOrderId".to_string(), client_order_id.to_string()),
        ("recvWindow".to_string(), recv_window_ms.to_string()),
    ]
}

pub(crate) const USER_TRADES_PATH: &str = "/fapi/v1/userTrades";
pub(crate) const ALL_ORDERS_PATH: &str = "/fapi/v1/allOrders";
/// 历史保护单（Algo 条件单）。2025-12 起 STOP/TAKE_PROFIT 只走 Algo 接口，
/// `allOrders` 不再返回它们，触发后的成交单也不会带上 algoId。
pub(crate) const ALL_ALGO_ORDERS_PATH: &str = "/fapi/v1/allAlgoOrders";

/// 只读查询交易所成交。用于对账归因：先看真实成交，再决定退出原因。
pub(crate) async fn query_user_trades(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    api_key: &str,
    secret: &str,
    symbol: &str,
    start_ms: i64,
    recv_window_ms: i64,
) -> Result<Vec<Value>, String> {
    let params = vec![
        ("symbol".to_string(), symbol.to_string()),
        ("startTime".to_string(), start_ms.max(0).to_string()),
        ("limit".to_string(), "100".to_string()),
        ("recvWindow".to_string(), recv_window_ms.to_string()),
    ];
    query_signed_list(
        gate,
        gateway,
        base,
        "GET",
        USER_TRADES_PATH,
        api_key,
        secret,
        params,
    )
    .await
}

/// 只读查询交易所历史订单（含条件单类型）。成交认不出订单时用它补 type。
pub(crate) async fn query_all_orders(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    api_key: &str,
    secret: &str,
    symbol: &str,
    start_ms: i64,
    recv_window_ms: i64,
) -> Result<Vec<Value>, String> {
    let params = vec![
        ("symbol".to_string(), symbol.to_string()),
        ("startTime".to_string(), start_ms.max(0).to_string()),
        ("limit".to_string(), "100".to_string()),
        ("recvWindow".to_string(), recv_window_ms.to_string()),
    ];
    query_signed_list(
        gate,
        gateway,
        base,
        "GET",
        ALL_ORDERS_PATH,
        api_key,
        secret,
        params,
    )
    .await
}

/// 只读查询历史保护单。触发后的成交单用 `actualOrderId` 指回这里，
/// 归因靠它把 MARKET 成交还原成 stop_loss / take_profit。
pub(crate) async fn query_all_algo_orders(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    api_key: &str,
    secret: &str,
    symbol: &str,
    start_ms: i64,
    recv_window_ms: i64,
) -> Result<Vec<Value>, String> {
    let params = vec![
        ("symbol".to_string(), symbol.to_string()),
        ("startTime".to_string(), start_ms.max(0).to_string()),
        ("limit".to_string(), "100".to_string()),
        ("recvWindow".to_string(), recv_window_ms.to_string()),
    ];
    let request = prepare(
        gate,
        base,
        "GET",
        ALL_ALGO_ORDERS_PATH,
        &params,
        api_key,
        secret,
    )
    .await?;
    let reply = gateway.send(&request).await;
    if reply.transport_failed {
        return Err(format!("{ALL_ALGO_ORDERS_PATH} 请求失败"));
    }
    if !(200..300).contains(&reply.status) {
        return Err(format!("{ALL_ALGO_ORDERS_PATH} 返回 HTTP {}", reply.status));
    }
    let value = serde_json::from_str::<Value>(&reply.body)
        .map_err(|error| format!("{ALL_ALGO_ORDERS_PATH} 回包不可读: {error}"))?;
    Ok(value
        .as_array()
        .cloned()
        .or_else(|| value["orders"].as_array().cloned())
        .or_else(|| value["data"].as_array().cloned())
        .unwrap_or_default())
}

async fn query_signed_list(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    method: &str,
    path: &str,
    api_key: &str,
    secret: &str,
    params: Vec<(String, String)>,
) -> Result<Vec<Value>, String> {
    let request = prepare(gate, base, method, path, &params, api_key, secret).await?;
    let reply = gateway.send(&request).await;
    if reply.transport_failed {
        return Err(format!("{path} 请求失败"));
    }
    if !(200..300).contains(&reply.status) {
        return Err(format!("{path} 返回 HTTP {}", reply.status));
    }
    serde_json::from_str::<Vec<Value>>(&reply.body)
        .map_err(|error| format!("{path} 回包不是数组: {error}"))
}

/// 一道保护腿：优先 Algo 接口，只有明确拒绝才回落到老接口。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProtectionLeg {
    pub kind: String,
    pub algo_params: Vec<(String, String)>,
    pub legacy_params: Vec<(String, String)>,
}

#[cfg(test)]
pub(crate) fn protection_legs(
    symbol: &str,
    position_side: &str,
    sl_price: f64,
    tp_price: f64,
    filter: &SymbolFilter,
    recv_window_ms: i64,
    index: usize,
) -> Vec<ProtectionLeg> {
    protection_legs_mode(
        symbol,
        position_side,
        sl_price,
        tp_price,
        filter,
        recv_window_ms,
        index,
        false,
    )
}

pub(crate) fn protection_legs_mode(
    symbol: &str,
    position_side: &str,
    sl_price: f64,
    tp_price: f64,
    filter: &SymbolFilter,
    recv_window_ms: i64,
    index: usize,
    dual_side: bool,
) -> Vec<ProtectionLeg> {
    let close_side = if position_side == "long" {
        "SELL"
    } else {
        "BUY"
    };
    let mut legs = Vec::new();
    let mut push = |kind: &str, price: f64, tag: &str| {
        if !price.is_finite() || price <= 0.0 {
            return;
        }
        let price = filter.format_price(price);
        let algo_id = client_order_id("np", tag, index);
        let legacy_id = client_order_id("np", tag, index + 1);
        // 顺序与 legacy 内核（已退役） `_place_protection` 一致：单向不带 positionSide，
        // 双向才追加在签名字段末尾（recvWindow 由签名器另加）。
        let mut algo_params = vec![
            ("algoType".into(), "CONDITIONAL".into()),
            ("symbol".into(), symbol.into()),
            ("side".into(), close_side.into()),
            ("type".into(), kind.into()),
            ("triggerPrice".into(), price.clone()),
            ("closePosition".into(), "true".into()),
            ("workingType".into(), "MARK_PRICE".into()),
            ("priceProtect".into(), "TRUE".into()),
            ("clientAlgoId".into(), algo_id),
        ];
        let mut legacy_params = vec![
            ("symbol".into(), symbol.into()),
            ("side".into(), close_side.into()),
            ("type".into(), kind.into()),
            ("stopPrice".into(), price),
            ("closePosition".into(), "true".into()),
            ("workingType".into(), "MARK_PRICE".into()),
            ("priceProtect".into(), "TRUE".into()),
            ("newClientOrderId".into(), legacy_id),
        ];
        if dual_side {
            let venue_side = if position_side == "long" {
                "LONG"
            } else {
                "SHORT"
            };
            algo_params.push(("positionSide".into(), venue_side.into()));
            legacy_params.push(("positionSide".into(), venue_side.into()));
        }
        algo_params.push(("recvWindow".into(), recv_window_ms.to_string()));
        legacy_params.push(("recvWindow".into(), recv_window_ms.to_string()));
        legs.push(ProtectionLeg {
            kind: kind.to_string(),
            algo_params,
            legacy_params,
        });
    };
    push("STOP_MARKET", sl_price, "sl");
    push("TAKE_PROFIT_MARKET", tp_price, "tp");
    legs
}

/// 一条保护腿的结果。`unknown` 为真时必须记下来，下一轮不能再挂一遍。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LegOutcome {
    pub failure: Option<String>,
    pub unknown: bool,
    pub exchange_order_id: String,
}

impl LegOutcome {
    fn ok(order_id: String) -> Self {
        Self {
            failure: None,
            unknown: false,
            exchange_order_id: order_id,
        }
    }

    fn unknown(reason: String) -> Self {
        Self {
            failure: Some(reason),
            unknown: true,
            exchange_order_id: String::new(),
        }
    }

    fn failed(reason: String) -> Self {
        Self {
            failure: Some(reason),
            unknown: false,
            exchange_order_id: String::new(),
        }
    }
}

/// 准备一条保护腿的请求（签名等本地工作），网络发送由调用方调度。
pub(crate) async fn prepare_protection_leg(
    gate: &mut BanGate,
    base: &str,
    api_key: &str,
    secret: &str,
    leg: &ProtectionLeg,
) -> Result<PreparedRequest, String> {
    prepare(
        gate,
        base,
        "POST",
        ALGO_PATH,
        &leg.algo_params,
        api_key,
        secret,
    )
    .await
    .map_err(|error| format!("{}: {error}", leg.kind))
}

/// 处理保护腿的交易所回包；必要时回落旧版条件单。
pub(crate) async fn finish_protection_leg(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    api_key: &str,
    secret: &str,
    leg: &ProtectionLeg,
    raw: GatewayReply,
) -> LegOutcome {
    if raw.transport_failed {
        return LegOutcome::unknown(format!("{}: 结果未知，已阻止重发", leg.kind));
    }
    crate::exchange_time::note_response(base, raw.status, &raw.body).await;
    let reply = classify_reply("POST", raw.status, &raw.body);
    if let Reply::Rejected {
        code: -1003,
        message,
    } = &reply
    {
        gate.observe(message, crate::now_millis());
    }
    match reply {
        Reply::Filled { order_id, .. } | Reply::Accepted { order_id, .. } => {
            LegOutcome::ok(order_id)
        }
        Reply::Rejected { code, .. } => {
            // 只有明确拒绝才回落；未知结果回落等于挂第二套保护单。
            if !crate::submit::protection_plan("POST", raw.status, &raw.body).fallback {
                return LegOutcome::failed(format!("{}: 交易所拒绝 {code}", leg.kind));
            }
            let legacy = match prepare(
                gate,
                base,
                "POST",
                ORDER_PATH,
                &leg.legacy_params,
                api_key,
                secret,
            )
            .await
            {
                Ok(request) => request,
                Err(error) => return LegOutcome::failed(format!("{}: {error}", leg.kind)),
            };
            match submit(gateway, &legacy).await {
                Reply::Filled { order_id, .. } | Reply::Accepted { order_id, .. } => {
                    LegOutcome::ok(order_id)
                }
                Reply::Rejected { code, message } => {
                    LegOutcome::failed(format!("{}: 回落失败 {code} {message}", leg.kind))
                }
                _ => LegOutcome::unknown(format!("{}: 回落结果未知，已阻止重发", leg.kind)),
            }
        }
        Reply::Unknown => LegOutcome::unknown(format!("{}: 结果未知，已阻止重发", leg.kind)),
        Reply::NotFound => LegOutcome::unknown(format!("{}: 交易所查不到该保护单", leg.kind)),
    }
}

/// 挂一条保护腿。`failure` 为空表示挂上了。
pub(crate) async fn place_protection_leg(
    gate: &mut BanGate,
    gateway: &dyn Gateway,
    base: &str,
    api_key: &str,
    secret: &str,
    leg: &ProtectionLeg,
) -> LegOutcome {
    let request = match prepare_protection_leg(gate, base, api_key, secret, leg).await {
        Ok(request) => request,
        Err(error) => return LegOutcome::failed(error),
    };
    let raw = gateway.send(&request).await;
    finish_protection_leg(gate, gateway, base, api_key, secret, leg, raw).await
}

async fn prepare(
    gate: &mut BanGate,
    base: &str,
    method: &str,
    path: &str,
    params: &[(String, String)],
    api_key: &str,
    secret: &str,
) -> Result<PreparedRequest, String> {
    let now = crate::now_millis();
    let timestamp = crate::exchange_time::signed_timestamp(base).await;
    crate::submit::prepare(
        gate, now, method, base, path, params, api_key, secret, timestamp, 5_000,
    )
}

/// 从 `trading_symbols` 读取步进与下限。缺字段时用保守默认值。
pub(crate) fn load_filters(
    conn: &rusqlite::Connection,
    symbols: &[String],
) -> BTreeMap<String, SymbolFilter> {
    let mut filters = BTreeMap::new();
    if symbols.is_empty() {
        return filters;
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT symbol, tick_sz, min_sz, min_notional FROM trading_symbols WHERE enabled != 0",
    ) else {
        return filters;
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<f64>>(3)?,
        ))
    });
    let Ok(rows) = rows else {
        return filters;
    };
    for row in rows.flatten() {
        let (symbol, tick, min_sz, min_notional) = row;
        if !symbols.iter().any(|item| item == &symbol) {
            continue;
        }
        let default = SymbolFilter::default();
        let filter = SymbolFilter {
            qty_step: min_sz
                .as_deref()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| *value > 0.0)
                .unwrap_or(default.qty_step),
            min_qty: min_sz
                .as_deref()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| *value > 0.0)
                .unwrap_or(default.min_qty),
            price_tick: tick
                .as_deref()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| *value > 0.0)
                .unwrap_or(default.price_tick),
            min_notional: min_notional
                .filter(|value| *value > 0.0)
                .unwrap_or(default.min_notional),
        };
        filters.insert(symbol, filter);
    }
    filters
}

#[cfg(test)]
mod tests;
