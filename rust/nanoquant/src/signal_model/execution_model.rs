//! 执行优化职责模型适配：ACTIVE 模型优先，失败时回退现有 RL/默认执行。

use std::path::PathBuf;

use nanoquant_model_sdk::{ExecutionReply, ExecutionRequest};

use crate::signal_model::execution_client::ExecutionClient;

pub struct ModelExecutionGate {
    client: ExecutionClient,
    handle: Option<tokio::runtime::Handle>,
}

/// 执行优化来源：明确的 AI 模型优先；未指定时使用职责版本模型。
pub enum ExecutionGate {
    Role(ModelExecutionGate),
    Ai(crate::ai_role_gate::AiExecutionGate),
}

impl ExecutionGate {
    pub fn version(&self) -> &str {
        match self {
            Self::Role(gate) => gate.version(),
            Self::Ai(gate) => gate.version(),
        }
    }

    pub fn decide(&self, request: &ExecutionRequest) -> Result<ExecutionReply, String> {
        match self {
            Self::Role(gate) => gate.decide(request),
            Self::Ai(gate) => gate.decide(request),
        }
    }
}

impl ModelExecutionGate {
    pub fn from_connection(
        conn: &rusqlite::Connection,
        handle: Option<tokio::runtime::Handle>,
    ) -> Option<Self> {
        let (version, _) = crate::signal_model::registry::active_role(
            conn,
            crate::signal_model::MODEL_ROLE_EXECUTION,
        )
        .ok()
        .flatten()?;
        if !std::path::Path::new(&version.binary_path).is_file() {
            return None;
        }
        let params_json =
            crate::signal_model::role_client::manifest_params_json(&version.manifest_json);
        Some(Self {
            client: ExecutionClient::new(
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

    pub fn decide(&self, request: &ExecutionRequest) -> Result<ExecutionReply, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "执行优化模型需要 Tokio 运行时".to_string())?;
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| handle.block_on(self.client.decide(request)))
        } else {
            handle.block_on(self.client.decide(request))
        }
    }
}