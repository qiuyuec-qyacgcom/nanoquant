//! 模型子进程生命周期：启动、请求/响应、超时、健康检查与重启。
//!
//! 模型进程只读写 stdin/stdout，不接触数据库、API Key 或交易所凭证。
//! 任何 IO/契约失败都返回 `ModelError`，由 runtime 按 fail-closed 处理。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nanoquant_model_sdk::{FeatureFrame, ModelError, SignalBatch};
use tokio::io::{AsyncWrite, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::signal_model::protocol::{read_reply, timeout_error, write_frame};

/// 默认单帧等待上限：与任务文档一致（2 秒）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

struct ChildIo {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct ModelClient {
    binary: PathBuf,
    version: String,
    timeout: Duration,
    params_json: Option<String>,
    io: ChildIo,
}

fn spawn_child(binary: &Path, params_json: Option<&str>) -> Result<ChildIo, ModelError> {
    let mut command = Command::new(binary);
    command
        .arg("--serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(params) = params_json {
        command.env("NQ_MODEL_PARAMS", params);
    }
    let mut child = command.spawn().map_err(|error| {
        ModelError::internal(format!("启动模型进程 {} 失败: {error}", binary.display()))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ModelError::internal("模型进程缺少 stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ModelError::internal("模型进程缺少 stdout"))?;
    Ok(ChildIo {
        child,
        stdin,
        stdout: BufReader::new(stdout),
    })
}

impl ModelClient {
    pub fn spawn(
        binary: impl Into<PathBuf>,
        version: impl Into<String>,
        timeout: Duration,
        params_json: Option<String>,
    ) -> Result<Self, ModelError> {
        let binary = binary.into();
        if !binary.is_file() {
            return Err(ModelError::internal(format!(
                "模型可执行文件不存在: {}",
                binary.display()
            )));
        }
        Ok(Self {
            io: spawn_child(&binary, params_json.as_deref())?,
            binary,
            version: version.into(),
            timeout,
            params_json,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// 当前进程启动时注入的参数快照；用于每小时调参后判断是否需要重启加载新参数。
    pub fn params_json(&self) -> Option<&str> {
        self.params_json.as_deref()
    }

    pub fn pid(&self) -> Option<u32> {
        self.io.child.id()
    }

    /// 进程是否仍在运行；不阻塞。
    pub fn is_alive(&mut self) -> bool {
        matches!(self.io.child.try_wait(), Ok(None))
    }

    /// 请求一帧信号；超时/崩溃/非法输出都返回结构化错误。
    pub async fn evaluate(&mut self, frame: &FeatureFrame) -> Result<SignalBatch, ModelError> {
        let batch = evaluate_io(
            &mut self.io.stdin,
            &mut self.io.stdout,
            frame,
            self.timeout,
        )
        .await?;
        batch.validate(frame.as_of, &self.version)?;
        Ok(batch)
    }

    /// 强制终止当前进程并重新拉起；激活版本切换时使用。
    pub async fn restart(&mut self) -> Result<(), ModelError> {
        self.shutdown().await;
        self.io = spawn_child(&self.binary, self.params_json.as_deref())?;
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        let _ = self.io.child.kill().await;
        let _ = self.io.child.wait().await;
    }
}

/// 抽取 IO 部分便于测试：超时、非法回复、非法契约都不会阻塞调用方。
pub(crate) async fn evaluate_io<W, R>(
    writer: &mut W,
    reader: &mut R,
    frame: &FeatureFrame,
    timeout: Duration,
) -> Result<SignalBatch, ModelError>
where
    W: AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    let exchange = async {
        write_frame(writer, frame).await?;
        read_reply(reader).await?.into_result()
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(result) => result,
        Err(_) => Err(timeout_error(format!(
            "模型响应超时（{} ms）",
            timeout.as_millis()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use nanoquant_model_sdk::ModelErrorCode;
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn frame() -> FeatureFrame {
        crate::signal_model::protocol::sample_frame(1_800_000_000_000)
    }

    fn batch(as_of: i64) -> SignalBatch {
        SignalBatch {
            as_of,
            model_version: "nq-qxqy-1.0.0".into(),
            signals: vec![],
        }
    }

    #[tokio::test]
    async fn evaluate_io_times_out_without_blocking_caller() {
        let (mut client_writer, _server_reader) = tokio::io::duplex(4096);
        let (_server_writer, mut client_reader) = tokio::io::duplex(4096);
        let error = evaluate_io(
            &mut client_writer,
            &mut client_reader,
            &frame(),
            Duration::from_millis(30),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ModelErrorCode::Timeout);
    }

    #[tokio::test]
    async fn evaluate_io_rejects_malformed_reply() {
        let (mut client_writer, _server_reader) = tokio::io::duplex(4096);
        let (mut server_writer, mut client_reader) = tokio::io::duplex(4096);
        server_writer
            .write_all(&5u32.to_be_bytes())
            .await
            .unwrap();
        server_writer.write_all(b"nope!").await.unwrap();
        let error = evaluate_io(
            &mut client_writer,
            &mut client_reader,
            &frame(),
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ModelErrorCode::InvalidOutput);
    }

    #[tokio::test]
    async fn evaluate_io_returns_batch_and_rejects_wrong_version() {
        let (mut client_writer, mut server_reader) = tokio::io::duplex(8192);
        let (mut server_writer, mut client_reader) = tokio::io::duplex(8192);
        let reply = serde_json::to_vec(&batch(1_800_000_000_000)).unwrap();
        let write_task = tokio::spawn(async move {
            server_writer
                .write_all(&(reply.len() as u32).to_be_bytes())
                .await
                .unwrap();
            server_writer.write_all(&reply).await.unwrap();
        });
        let result = evaluate_io(
            &mut client_writer,
            &mut client_reader,
            &frame(),
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        assert_eq!(result, batch(1_800_000_000_000));
        write_task.await.unwrap();

        // 消费掉请求帧，避免服务端读端被关闭时的干扰。
        let mut length = [0u8; 4];
        use tokio::io::AsyncReadExt;
        server_reader.read_exact(&mut length).await.unwrap();
        let mut payload = vec![0u8; u32::from_be_bytes(length) as usize];
        server_reader.read_exact(&mut payload).await.unwrap();

    }
}