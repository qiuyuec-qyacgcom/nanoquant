//! 风险判断职责模型客户端：与信号/AI 复核模型共用长度前缀 JSON 帧协议。
//!
//! 长驻进程 + `NQ_MODEL_PARAMS` 参数注入，避免每候选重复 spawn。

use std::path::PathBuf;
use std::time::Duration;

use nanoquant_model_sdk::{RiskReply, RiskRequest};

use crate::signal_model::role_client::RoleClient;

/// 风险判断发生在同步交易计划线程里，单次超时限制为 2 秒；失败立即回退内置风控。
pub const DEFAULT_RISK_TIMEOUT: Duration = Duration::from_secs(2);

pub struct RiskClient {
    inner: RoleClient,
}

impl RiskClient {
    pub fn new(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        params_json: Option<String>,
    ) -> Self {
        Self {
            inner: RoleClient::new(
                binary,
                crate::signal_model::MODEL_ROLE_RISK,
                version,
                params_json,
                DEFAULT_RISK_TIMEOUT,
            ),
        }
    }

    pub fn version(&self) -> &str {
        self.inner.version()
    }

    pub async fn review(&self, request: &RiskRequest) -> Result<RiskReply, String> {
        self.inner.request(request, "风险判断").await
    }

}