//! AI 复核职责模型客户端：与信号模型共用长度前缀 JSON 帧协议。
//!
//! 进程由 `RoleClient` 长驻复用；manifest 参数通过 `NQ_MODEL_PARAMS` 注入。
//! AI 复核在交易计划中按 `review_concurrency` 并行发起，因此使用多进程池，
//! 避免单进程 stdin/stdout 锁把并发复核串行化。模型进程不接触数据库、
//! API Key 或交易所凭证。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nanoquant_model_sdk::{ReviewReply, ReviewRequest};

use crate::signal_model::role_client::RoleClient;

/// 单次复核默认上限；模型本地执行，超时按 AI 复核失败处理。
pub const DEFAULT_REVIEW_TIMEOUT: Duration = Duration::from_secs(10);
/// 复核进程池大小，与默认 `ai.review_concurrency=8` 对齐。
pub const DEFAULT_REVIEW_POOL_SIZE: usize = 8;

pub struct ReviewClient {
    clients: Vec<RoleClient>,
    next: AtomicUsize,
}

impl ReviewClient {
    pub fn new(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        params_json: Option<String>,
    ) -> Self {
        Self::with_pool_size(binary, version, params_json, DEFAULT_REVIEW_POOL_SIZE)
    }

    pub fn with_pool_size(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        params_json: Option<String>,
        pool_size: usize,
    ) -> Self {
        let binary = binary.into();
        let version = version.into();
        let clients = (0..pool_size.max(1))
            .map(|_| {
                RoleClient::new(
                    binary.clone(),
                    crate::signal_model::MODEL_ROLE_AI_REVIEW,
                    version.clone(),
                    params_json.clone(),
                    DEFAULT_REVIEW_TIMEOUT,
                )
            })
            .collect();
        Self {
            clients,
            next: AtomicUsize::new(0),
        }
    }

    pub fn version(&self) -> &str {
        self.clients
            .first()
            .map(RoleClient::version)
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn pool_size(&self) -> usize {
        self.clients.len()
    }

    pub async fn review(&self, request: &ReviewRequest) -> Result<ReviewReply, String> {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        self.clients[index].request(request, "AI 复核").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_pool_builds_configured_number_of_clients() {
        let client = ReviewClient::new("missing-model", "1.0.0", None);
        assert_eq!(client.pool_size(), DEFAULT_REVIEW_POOL_SIZE);
        let single = ReviewClient::with_pool_size("missing-model", "1.0.0", None, 0);
        assert_eq!(single.pool_size(), 1);
    }
}