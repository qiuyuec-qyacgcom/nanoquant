//! AI 复核职责模型客户端：一次请求一个短生命周期进程，使用与信号模型相同的
//! 4 字节长度前缀 + JSON 帧协议；模型进程不接触数据库、API Key 或交易所凭证。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nanoquant_model_sdk::{ReviewReply, ReviewRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// 单次复核默认上限；模型本地执行，超时按 AI 复核失败处理。
pub const DEFAULT_REVIEW_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ReviewClient {
    binary: PathBuf,
    pub version: String,
    timeout: Duration,
}

impl ReviewClient {
    pub fn new(binary: impl Into<PathBuf>, version: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            version: version.into(),
            timeout: DEFAULT_REVIEW_TIMEOUT,
        }
    }

    pub async fn review(&self, request: &ReviewRequest) -> Result<ReviewReply, String> {
        if !self.binary.is_file() {
            return Err(format!("AI 复核模型不存在: {}", self.binary.display()));
        }
        let run = async {
            let mut child = Command::new(&self.binary)
                .arg("--serve")
                .env("NQ_MODEL_ROLE", "ai_review")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("启动 AI 复核模型失败: {error}"))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "AI 复核模型缺少 stdin".to_string())?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "AI 复核模型缺少 stdout".to_string())?;
            let payload = serde_json::to_vec(request)
                .map_err(|error| format!("序列化复核请求失败: {error}"))?;
            if payload.len() > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err("复核请求帧过大".to_string());
            }
            stdin
                .write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .map_err(|error| format!("写入复核请求长度失败: {error}"))?;
            stdin
                .write_all(&payload)
                .await
                .map_err(|error| format!("写入复核请求失败: {error}"))?;
            stdin
                .flush()
                .await
                .map_err(|error| format!("刷新复核请求失败: {error}"))?;
            let mut length = [0u8; 4];
            stdout
                .read_exact(&mut length)
                .await
                .map_err(|error| format!("读取复核回复长度失败: {error}"))?;
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 || length > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err(format!("复核回复长度非法: {length}"));
            }
            let mut body = vec![0u8; length];
            stdout
                .read_exact(&mut body)
                .await
                .map_err(|error| format!("读取复核回复失败: {error}"))?;
            let reply: ReviewReply = serde_json::from_slice(&body)
                .map_err(|error| format!("复核回复 JSON 非法: {error}"))?;
            let _ = child.kill().await;
            Ok(reply)
        };
        tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| "AI 复核模型超时".to_string())?
    }
}