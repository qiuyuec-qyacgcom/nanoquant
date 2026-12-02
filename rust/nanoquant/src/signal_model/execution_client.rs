//! 执行优化职责模型客户端：与信号/复核/风险模型共用长度前缀 JSON 帧协议。
//!
//! 长驻进程 + `NQ_MODEL_PARAMS` 参数注入，避免每候选重复 spawn。

use std::path::PathBuf;
use std::time::Duration;

use nanoquant_model_sdk::{ExecutionReply, ExecutionRequest};

use crate::signal_model::role_client::RoleClient;

/// 执行优化发生在同步交易计划线程里，单次超时限制为 1 秒；失败立即回退内置执行。
pub const DEFAULT_EXECUTION_TIMEOUT: Duration = Duration::from_secs(1);

pub struct ExecutionClient {
    inner: RoleClient,
}

impl ExecutionClient {
    pub fn new(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        params_json: Option<String>,
    ) -> Self {
        Self {
            inner: RoleClient::new(
                binary,
                crate::signal_model::MODEL_ROLE_EXECUTION,
                version,
                params_json,
                DEFAULT_EXECUTION_TIMEOUT,
            ),
        }
    }

    pub fn version(&self) -> &str {
        self.inner.version()
    }

    pub async fn decide(&self, request: &ExecutionRequest) -> Result<ExecutionReply, String> {
        self.inner.request(request, "执行优化").await
    }

}