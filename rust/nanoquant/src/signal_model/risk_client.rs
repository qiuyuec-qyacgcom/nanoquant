//! 风险判断职责模型客户端：与信号/AI 复核模型共用长度前缀 JSON 帧协议。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nanoquant_model_sdk::{RiskReply, RiskRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const DEFAULT_RISK_TIMEOUT: Duration = Duration::from_secs(5);

pub struct RiskClient {
    binary: PathBuf,
    pub version: String,
    timeout: Duration,
}

impl RiskClient {
    pub fn new(binary: impl Into<PathBuf>, version: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            version: version.into(),
            timeout: DEFAULT_RISK_TIMEOUT,
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub async fn review(&self, request: &RiskRequest) -> Result<RiskReply, String> {
        if !self.binary.is_file() {
            return Err(format!("风险判断模型不存在: {}", self.binary.display()));
        }
        let run = async {
            let mut child = Command::new(&self.binary)
                .arg("--serve")
                .env("NQ_MODEL_ROLE", "risk_judgement")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("启动风险判断模型失败: {error}"))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "风险判断模型缺少 stdin".to_string())?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "风险判断模型缺少 stdout".to_string())?;
            let payload = serde_json::to_vec(request)
                .map_err(|error| format!("序列化风险请求失败: {error}"))?;
            if payload.len() > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err("风险请求帧过大".to_string());
            }
            stdin
                .write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .map_err(|error| format!("写入风险请求长度失败: {error}"))?;
            stdin
                .write_all(&payload)
                .await
                .map_err(|error| format!("写入风险请求失败: {error}"))?;
            stdin
                .flush()
                .await
                .map_err(|error| format!("刷新风险请求失败: {error}"))?;
            let mut length = [0u8; 4];
            stdout
                .read_exact(&mut length)
                .await
                .map_err(|error| format!("读取风险回复长度失败: {error}"))?;
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 || length > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err(format!("风险回复长度非法: {length}"));
            }
            let mut body = vec![0u8; length];
            stdout
                .read_exact(&mut body)
                .await
                .map_err(|error| format!("读取风险回复失败: {error}"))?;
            let reply: RiskReply = serde_json::from_slice(&body)
                .map_err(|error| format!("风险回复 JSON 非法: {error}"))?;
            let _ = child.kill().await;
            Ok(reply)
        };
        tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| "风险判断模型超时".to_string())?
    }
}