//! 风险判断职责模型适配：优先使用 ACTIVE 的 risk_judgement 模型；
//! 没有模型或模型失败时保留现有风控闸门，不让交易链路被单点模型卡死。

use std::path::PathBuf;

use nanoquant_model_sdk::{RiskReply, RiskRequest};

use crate::signal_model::risk_client::RiskClient;

pub struct ModelRiskGate {
    client: RiskClient,
    handle: Option<tokio::runtime::Handle>,
}

/// 风险判断来源：明确的 AI 模型优先；未指定时使用职责版本模型。
pub enum RiskGate {
    Role(ModelRiskGate),
    Ai(crate::ai_role_gate::AiRiskGate),
}

impl RiskGate {
    pub fn version(&self) -> &str {
        match self {
            Self::Role(gate) => gate.version(),
            Self::Ai(gate) => gate.version(),
        }
    }

    pub fn review(&self, request: &RiskRequest) -> Result<RiskReply, String> {
        match self {
            Self::Role(gate) => gate.review(request),
            Self::Ai(gate) => gate.review(request),
        }
    }
}

impl ModelRiskGate {
    pub fn from_connection(
        conn: &rusqlite::Connection,
        handle: Option<tokio::runtime::Handle>,
    ) -> Option<Self> {
        let (version, _) = crate::signal_model::registry::active_role(
            conn,
            crate::signal_model::MODEL_ROLE_RISK,
        )
        .ok()
        .flatten()?;
        if !std::path::Path::new(&version.binary_path).is_file() {
            return None;
        }
        let params_json =
            crate::signal_model::role_client::manifest_params_json(&version.manifest_json);
        Some(Self {
            client: RiskClient::new(
                PathBuf::from(version.binary_path),
                version.version,
                params_json,
            ),
            handle,
        })
    }

    pub fn version(&self) -> &str {
        self.client.version()
    }

    pub fn review(&self, request: &RiskRequest) -> Result<RiskReply, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "风险判断模型需要 Tokio 运行时".to_string())?;
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| handle.block_on(self.client.review(request)))
        } else {
            handle.block_on(self.client.review(request))
        }
    }
}