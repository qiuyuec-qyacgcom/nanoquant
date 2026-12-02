//! 将 `ai_review` 职责模型适配到现有 `AiReviewer` 同步接口。

use std::path::PathBuf;

use crate::review::{AiLatency, AiReviewer, EntryProposal, ReviewAction, ReviewDecision};
use crate::signal_model::review_client::ReviewClient;

pub struct ModelAiReviewer {
    client: ReviewClient,
    handle: Option<tokio::runtime::Handle>,
}

impl ModelAiReviewer {
    pub fn new(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        params_json: Option<String>,
        handle: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            client: ReviewClient::new(binary, version, params_json),
            handle,
        }
    }
}

impl AiReviewer for ModelAiReviewer {
    fn review(&self, proposal: &EntryProposal) -> Result<ReviewDecision, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "AI 复核模型需要 Tokio 运行时".to_string())?;
        let request = nanoquant_model_sdk::ReviewRequest {
            symbol: proposal.symbol.clone(),
            side: proposal.side.clone(),
            quant_side: proposal.quant_side.clone(),
            quant_score: proposal.quant_score,
            leverage: proposal.leverage,
            margin_pct: proposal.margin_pct,
            stop_price: proposal.stop_price,
            take_profit: proposal.take_profit,
            mark_price: proposal.mark_price,
            strategy_type: proposal.strategy_type.clone(),
            regime: proposal.regime.clone(),
            sub_regime: proposal.sub_regime.clone(),
            range_low: proposal.range_low,
            range_high: proposal.range_high,
            breakout_risk: proposal.breakout_risk,
            lower_distance: proposal.lower_distance,
            upper_distance: proposal.upper_distance,
        };
        let client = &self.client;
        let reply = if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| handle.block_on(client.review(&request)))?
        } else {
            handle.block_on(client.review(&request))?
        };
        let action = match reply.action.as_str() {
            "agree" | "allow" => ReviewAction::Agree,
            "hold" => ReviewAction::Hold,
            "reject" | "veto" => ReviewAction::Reject,
            other => return Err(format!("AI 复核模型返回非法 action: {other}")),
        };
        Ok(ReviewDecision {
            action,
            reason: reply.reason,
            confidence: reply.confidence.clamp(0.0, 1.0),
            invalidation_price: reply.invalidation_price,
            valid_bars: reply.valid_bars,
            data_quality: reply.data_quality,
            rr_target: reply.rr_target,
            entry_price: reply.entry_price,
            invalidation_text: reply.invalidation_text,
            risk_text: reply.risk_text,
            scale: reply.scale.map(|value| value.clamp(0.0, 1.0)),
            latency: AiLatency::default(),
            prompt_profile: Some("role_model".into()),
            provider: Some("model".into()),
            model: Some(client.version().to_string()),
        })
    }
}