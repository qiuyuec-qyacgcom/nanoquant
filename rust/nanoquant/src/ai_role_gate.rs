//! 三类 AI 职责的 LLM 适配：AI 复核之外的「风险判断」「执行优化」。
//!
//! 指定模型时使用该模型做一次结构化判断；未指定或调用失败时由运行时回退
//! 到原职责版本模型 / 内置风控 / RL 默认执行，不阻塞交易链路。

use nanoquant_model_sdk::{ExecutionReply, ExecutionRequest, RiskReply, RiskRequest};
use serde_json::Value;

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::{provider_chain_for_model, AiState};

pub struct AiRiskGate {
    state: AiState,
    model: String,
    handle: Option<tokio::runtime::Handle>,
}

impl AiRiskGate {
    pub fn new(state: AiState, model: String, handle: Option<tokio::runtime::Handle>) -> Self {
        Self {
            state,
            model,
            handle,
        }
    }

    pub fn version(&self) -> &str {
        &self.model
    }

    pub fn review(&self, request: &RiskRequest) -> Result<RiskReply, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "AI 风险判断需要 Tokio 运行时".to_string())?;
        let state = self.state.clone();
        let model = self.model.clone();
        let request = request.clone();
        let run = move || handle.block_on(review_risk(state, model, request));
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(run)
        } else {
            run()
        }
    }
}

pub struct AiExecutionGate {
    state: AiState,
    model: String,
    handle: Option<tokio::runtime::Handle>,
}

impl AiExecutionGate {
    pub fn new(state: AiState, model: String, handle: Option<tokio::runtime::Handle>) -> Self {
        Self {
            state,
            model,
            handle,
        }
    }

    pub fn version(&self) -> &str {
        &self.model
    }

    pub fn decide(&self, request: &ExecutionRequest) -> Result<ExecutionReply, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "AI 执行优化需要 Tokio 运行时".to_string())?;
        let state = self.state.clone();
        let model = self.model.clone();
        let request = request.clone();
        let run = move || handle.block_on(optimize_execution(state, model, request));
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(run)
        } else {
            run()
        }
    }
}

async fn review_risk(
    state: AiState,
    model: String,
    request: RiskRequest,
) -> Result<RiskReply, String> {
    let system = "你是合约开仓前的独立风险判断。只根据用户给出的 JSON 判断是否允许开仓。\
必须只输出 JSON：{\"action\":\"approve|reject\",\"scale\":0.1-1.0,\"reason\":\"中文一句话\"}。\
不得修改方向、数量、杠杆、止损止盈；scale 只能缩小仓位。\
信息不足、止损缺失、可用余额不足或风险不可量化时必须 reject。";
    let payload = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    let value = call_role_json(&state, &model, "risk_judgement", system, &payload, 640).await?;
    parse_risk_reply(&value)
}

async fn optimize_execution(
    state: AiState,
    model: String,
    request: ExecutionRequest,
) -> Result<ExecutionReply, String> {
    let system = "你是合约执行优化职责。只决定下单方式，不得改变方向、数量、杠杆。\
必须只输出 JSON：{\"action\":\"market|limit|wait|split\",\"price\":数字(可选),\"parts\":2-3(可选),\"wait_ms\":毫秒(可选),\"reason\":\"中文一句话\"}。\
盘口点差大、深度不足时优先 limit 或 wait；拆分最多 3 笔。";
    let payload = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    let value = call_role_json(
        &state,
        &model,
        "execution_optimization",
        system,
        &payload,
        640,
    )
    .await?;
    parse_execution_reply(&value)
}

async fn call_role_json(
    state: &AiState,
    model: &str,
    purpose: &str,
    system: &str,
    payload: &Value,
    max_tokens: i64,
) -> Result<Value, String> {
    let (cfg, chain) = provider_chain_for_model(state, model);
    if chain.is_empty() {
        return Err(format!("模型 {model} 没有可用供应商"));
    }
    let user = serde_json::to_string(payload).map_err(|error| error.to_string())?;
    let messages = vec![
        ChatMessage::new("system", system),
        ChatMessage::new("user", &user),
    ];
    let mut call = ChatCall::new(&messages, purpose);
    call.temperature = Some(0.0);
    call.max_tokens = Some(max_tokens);
    // 不同 OpenAI 兼容服务的 response_format 支持不一致；用纯文本 + extract_json 更稳。
    call.json_mode = Some(false);
    call.retries = 0;
    let outcome = ai_client::chat_with_fallback(
        state.transport.as_ref(),
        &state.db,
        &chain,
        call,
        &cfg,
    )
    .await;
    if !outcome.ok {
        return Err(if outcome.error.is_empty() {
            "AI 职责调用失败".to_string()
        } else {
            outcome.error
        });
    }
    ai_client::extract_json(&outcome.text)
        .map(Value::Object)
        .map_err(|error| format!("职责模型输出不是 JSON: {error}"))
}

fn parse_risk_reply(value: &Value) -> Result<RiskReply, String> {
    let object = value.as_object().ok_or_else(|| "风险判断返回不是对象".to_string())?;
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let action = match action.as_str() {
        "approve" | "allow" | "pass" | "ok" => "approve",
        "reject" | "deny" | "veto" | "block" => "reject",
        _ => return Err("风险判断 action 非法".to_string()),
    };
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("AI 风险判断")
        .to_string();
    let scale = object
        .get("scale")
        .and_then(Value::as_f64)
        .map(|scale| scale.clamp(0.1, 1.0));
    Ok(RiskReply {
        action: action.to_string(),
        reason,
        scale,
    })
}

fn parse_execution_reply(value: &Value) -> Result<ExecutionReply, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "执行优化返回不是对象".to_string())?;
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let action = match action.as_str() {
        "market" | "default" => "market",
        "limit" | "post_only" | "maker" => "limit",
        "wait" => "wait",
        "split" => "split",
        _ => return Err("执行优化 action 非法".to_string()),
    };
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("AI 执行优化")
        .to_string();
    let price = object
        .get("price")
        .and_then(Value::as_f64)
        .filter(|price| price.is_finite() && *price > 0.0);
    let parts = object
        .get("parts")
        .and_then(Value::as_u64)
        .map(|parts| (parts as u8).clamp(2, 3));
    let wait_ms = object
        .get("wait_ms")
        .and_then(Value::as_u64)
        .map(|wait| wait.min(u32::MAX as u64) as u32);
    Ok(ExecutionReply {
        action: action.to_string(),
        reason,
        price,
        parts,
        wait_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn risk_reply_parses_approve_reject_and_clamps_scale() {
        let approve = parse_risk_reply(&json!({"action": "approve", "scale": 0.32, "reason": "结构尚可"})).unwrap();
        assert_eq!(approve.action, "approve");
        assert_eq!(approve.scale, Some(0.32));
        let reject = parse_risk_reply(&json!({"action": "veto", "reason": "止损缺失"})).unwrap();
        assert_eq!(reject.action, "reject");
        assert_eq!(reject.scale, None);
        let clamped = parse_risk_reply(&json!({"action": "approve", "scale": 9.0})).unwrap();
        assert_eq!(clamped.scale, Some(1.0));
        assert!(parse_risk_reply(&json!({"action": "hold"})).is_err());
        assert!(parse_risk_reply(&json!({"reason": "x"})).is_err());
    }

    #[test]
    fn execution_reply_normalizes_actions() {
        let market = parse_execution_reply(&json!({"action": "default", "reason": "点差正常"})).unwrap();
        assert_eq!(market.action, "market");
        let limit = parse_execution_reply(&json!({"action": "post_only", "price": 1.23, "reason": "做 maker"})).unwrap();
        assert_eq!(limit.action, "limit");
        assert_eq!(limit.price, Some(1.23));
        let split = parse_execution_reply(&json!({"action": "split", "parts": 9, "reason": "深度不足"})).unwrap();
        assert_eq!(split.action, "split");
        assert_eq!(split.parts, Some(3));
        assert!(parse_execution_reply(&json!({"action": "cancel"})).is_err());
    }
}