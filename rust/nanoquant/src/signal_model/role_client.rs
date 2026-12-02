//! 职责模型长驻客户端：AI 复核、风险判断、执行优化共用一个进程生命周期实现。
//!
//! 进程只在首次请求时启动，后续请求复用 stdin/stdout；版本或参数变化由调用方
//! 重建客户端。帧协议与信号模型完全一致（4 字节长度前缀 + JSON），失败按职责
//! 回退内置实现，不影响交易主链路。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::signal_model::protocol::read_json_frame;
use crate::signal_model::protocol::write_json_frame;

struct ChildIo {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct RoleClient {
    binary: PathBuf,
    role: &'static str,
    version: String,
    params_json: Option<String>,
    timeout: Duration,
    io: tokio::sync::Mutex<Option<ChildIo>>,
}

impl RoleClient {
    pub fn new(
        binary: impl Into<PathBuf>,
        role: &'static str,
        version: impl Into<String>,
        params_json: Option<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            binary: binary.into(),
            role,
            version: version.into(),
            params_json,
            timeout,
            io: tokio::sync::Mutex::new(None),
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    fn spawn_child(&self) -> Result<ChildIo, String> {
        if !self.binary.is_file() {
            return Err(format!(
                "{}模型不存在: {}",
                role_label(self.role),
                self.binary.display()
            ));
        }
        let mut command = Command::new(&self.binary);
        command
            .arg("--serve")
            .env("NQ_MODEL_ROLE", self.role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(params) = &self.params_json {
            command.env("NQ_MODEL_PARAMS", params);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动{}模型失败: {error}", role_label(self.role)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{}模型缺少 stdin", role_label(self.role)))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{}模型缺少 stdout", role_label(self.role)))?;
        Ok(ChildIo {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    /// 请求一帧并等待回复；进程退出或帧损坏后清空实例，下次调用自动重启。
    pub async fn request<T, R>(&self, request: &T, what: &str) -> Result<R, String>
    where
        T: Serialize,
        R: DeserializeOwned,
    {
        let mut guard = self.io.lock().await;
        if guard.is_none() {
            *guard = Some(self.spawn_child()?);
        }
        let exchange = {
            let io = guard
                .as_mut()
                .ok_or_else(|| format!("{}模型客户端不可用", role_label(self.role)))?;
            let timeout = self.timeout;
            let role = self.role;
            async move {
                if matches!(io.child.try_wait(), Ok(Some(_))) {
                    return Err(format!("{}模型进程已退出", role_label(role)));
                }
                let run = async {
                    write_json_frame(&mut io.stdin, request, what)
                        .await
                        .map_err(|error| error.to_string())?;
                    let value: Value = read_json_frame(&mut io.stdout, &format!("{what}回复"))
                        .await
                        .map_err(|error| error.to_string())?;
                    if let Some(code) = value.get("code").and_then(Value::as_str) {
                        let message = value
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("模型返回结构化错误");
                        return Err(format!("{what}失败: {message} ({code})"));
                    }
                    serde_json::from_value::<R>(value)
                        .map_err(|error| format!("{what}回复 JSON 非法: {error}"))
                };
                match tokio::time::timeout(timeout, run).await {
                    Ok(result) => result,
                    Err(_) => Err(format!("{what}超时（{} ms）", timeout.as_millis())),
                }
            }
        };
        let result = exchange.await;
        if result.is_err() {
            if let Some(mut io) = guard.take() {
                let _ = io.child.start_kill();
            }
        }
        result
    }
}

fn role_label(role: &str) -> &'static str {
    match role {
        crate::signal_model::MODEL_ROLE_AI_REVIEW => "AI 复核",
        crate::signal_model::MODEL_ROLE_RISK => "风险判断",
        crate::signal_model::MODEL_ROLE_EXECUTION => "执行优化",
        _ => "职责",
    }
}

/// 从 active manifest 提取可注入模型进程的参数 JSON；空参数不设置环境变量。
pub fn manifest_params_json(manifest_json: &str) -> Option<String> {
    serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(manifest_json)
        .ok()
        .filter(|manifest| !manifest.parameters.is_empty())
        .and_then(|manifest| serde_json::to_string(&manifest.parameters).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_params_are_forwarded_only_when_non_empty() {
        let empty = r#"{"model_name":"nq-qxqy","version":"1.0.0","sdk_version":"1.1.0","description":"x","entrypoint":"x","dependencies":[],"parameters":{}}"#;
        assert!(manifest_params_json(empty).is_none());
        let full = r#"{"model_name":"nq-qxqy","version":"1.0.0","sdk_version":"1.1.0","description":"x","entrypoint":"x","dependencies":[],"parameters":{"a":1.5}}"#;
        assert_eq!(manifest_params_json(full).as_deref(), Some(r#"{"a":1.5}"#));
    }

    #[test]
    fn missing_binary_is_reported_before_spawn() {
        let dir = std::env::temp_dir().join("nq-role-client-missing-binary");
        let client = RoleClient::new(
            dir.join("nope"),
            crate::signal_model::MODEL_ROLE_AI_REVIEW,
            "1.0.0",
            None,
            Duration::from_secs(1),
        );
        let error = match client.spawn_child() {
            Err(error) => error,
            Ok(_) => panic!("缺失二进制不应启动成功"),
        };
        assert!(error.contains("AI 复核模型不存在"), "{error}");
    }
}
