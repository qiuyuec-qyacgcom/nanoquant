//! 执行优化职责模型客户端：一次决策一个短生命周期进程。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nanoquant_model_sdk::{ExecutionReply, ExecutionRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const DEFAULT_EXECUTION_TIMEOUT: Duration = Duration::from_secs(3);

pub struct ExecutionClient {
    binary: PathBuf,
    pub version: String,
    timeout: Duration,
}

impl ExecutionClient {
    pub fn new(binary: impl Into<PathBuf>, version: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            version: version.into(),
            timeout: DEFAULT_EXECUTION_TIMEOUT,
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub async fn decide(&self, request: &ExecutionRequest) -> Result<ExecutionReply, String> {
        if !self.binary.is_file() {
            return Err(format!("执行优化模型不存在: {}", self.binary.display()));
        }
        let run = async {
            let mut child = Command::new(&self.binary)
                .arg("--serve")
                .env("NQ_MODEL_ROLE", "execution_optimization")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("启动执行优化模型失败: {error}"))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "执行优化模型缺少 stdin".to_string())?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "执行优化模型缺少 stdout".to_string())?;
            let payload = serde_json::to_vec(request)
                .map_err(|error| format!("序列化执行请求失败: {error}"))?;
            if payload.len() > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err("执行请求帧过大".to_string());
            }
            stdin
                .write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .map_err(|error| format!("写入执行请求长度失败: {error}"))?;
            stdin
                .write_all(&payload)
                .await
                .map_err(|error| format!("写入执行请求失败: {error}"))?;
            stdin
                .flush()
                .await
                .map_err(|error| format!("刷新执行请求失败: {error}"))?;
            let mut length = [0u8; 4];
            stdout
                .read_exact(&mut length)
                .await
                .map_err(|error| format!("读取执行回复长度失败: {error}"))?;
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 || length > nanoquant_model_sdk::protocol::MAX_FRAME_BYTES {
                return Err(format!("执行回复长度非法: {length}"));
            }
            let mut body = vec![0u8; length];
            stdout
                .read_exact(&mut body)
                .await
                .map_err(|error| format!("读取执行回复失败: {error}"))?;
            let reply: ExecutionReply = serde_json::from_slice(&body)
                .map_err(|error| format!("执行回复 JSON 非法: {error}"))?;
            let _ = child.kill().await;
            Ok(reply)
        };
        tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| "执行优化模型超时".to_string())?
    }
}