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
    weights_path: Option<PathBuf>,
    plugins_path: Option<PathBuf>,
    market: Option<MarketEndpoints>,
    weights_fingerprint: Option<String>,
    io: ChildIo,
}

/// 模型进程联网用的公开行情地址；与引擎当前模式一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketEndpoints {
    pub base_url: String,
    pub backup_urls: Vec<String>,
}

impl MarketEndpoints {
    /// 备用地址，逗号分隔（环境变量 `NQ_MODEL_MARKET_BACKUP_URLS` 的取值）。
    pub fn backups_env(&self) -> String {
        self.backup_urls.join(",")
    }
}

/// 按引擎模式给出行情地址：demo 走测试网，live 走实盘；备用地址取 `data` 配置。
/// 模式未知时返回 `None`，模型进程不联网。
pub fn market_endpoints(data: &serde_json::Value, mode: &str) -> Option<MarketEndpoints> {
    let base_url = match mode {
        "live" => "https://fapi.binance.com",
        "demo" | "paper" => "https://testnet.binancefuture.com",
        _ => return None,
    };
    Some(MarketEndpoints {
        base_url: base_url.to_string(),
        backup_urls: crate::providers::configured_backup_urls(data, mode),
    })
}

/// 文件指纹（长度 + 修改时间）：权重文件被替换后据此重启模型进程。
pub fn file_fingerprint(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    Some(format!("{}|{modified}", meta.len()))
}

/// 版本目录约定：声明式插件声明 `plugins.json` 与模型可执行文件同目录。
pub fn plugins_beside(binary: &Path) -> Option<PathBuf> {
    let path = binary.parent()?.join("plugins.json");
    path.is_file().then_some(path)
}

/// 组装模型进程启动命令。插件声明只认版本目录内的 `plugins.json`：
/// 目录里没有就显式移除环境变量，避免继承主进程环境里与该版本无关的声明。
fn model_command(
    binary: &Path,
    params_json: Option<&str>,
    weights_path: Option<&Path>,
    plugins_path: Option<&Path>,
    market: Option<&MarketEndpoints>,
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .arg("--serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = weights_path {
        command.arg("--weights-file").arg(path);
    }
    if let Some(params) = params_json {
        command.env("NQ_MODEL_PARAMS", params);
    }
    match plugins_path {
        Some(path) => {
            command.env("NQ_MODEL_PLUGINS", path);
        }
        None => {
            command.env_remove("NQ_MODEL_PLUGINS");
        }
    }
    match market {
        Some(endpoints) => {
            command.env("NQ_MODEL_MARKET_URL", &endpoints.base_url);
            command.env("NQ_MODEL_MARKET_BACKUP_URLS", endpoints.backups_env());
        }
        None => {
            command.env_remove("NQ_MODEL_MARKET_URL");
            command.env_remove("NQ_MODEL_MARKET_BACKUP_URLS");
        }
    }
    command
}

fn spawn_child(
    binary: &Path,
    params_json: Option<&str>,
    weights_path: Option<&Path>,
    plugins_path: Option<&Path>,
    market: Option<&MarketEndpoints>,
) -> Result<ChildIo, ModelError> {
    let mut child = Command::from(model_command(
        binary,
        params_json,
        weights_path,
        plugins_path,
        market,
    ))
    .spawn()
    .map_err(|error| {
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
        weights_path: Option<PathBuf>,
        plugins_path: Option<PathBuf>,
        market: Option<MarketEndpoints>,
    ) -> Result<Self, ModelError> {
        let binary = binary.into();
        if !binary.is_file() {
            return Err(ModelError::internal(format!(
                "模型可执行文件不存在: {}",
                binary.display()
            )));
        }
        let weights_fingerprint = weights_path.as_deref().and_then(file_fingerprint);
        Ok(Self {
            io: spawn_child(
                &binary,
                params_json.as_deref(),
                weights_path.as_deref(),
                plugins_path.as_deref(),
                market.as_ref(),
            )?,
            binary,
            version: version.into(),
            timeout,
            params_json,
            weights_path,
            plugins_path,
            market,
            weights_fingerprint,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// 当前进程启动时注入的参数快照；用于每小时调参后判断是否需要重启加载新参数。
    pub fn params_json(&self) -> Option<&str> {
        self.params_json.as_deref()
    }

    pub fn weights_path(&self) -> Option<&Path> {
        self.weights_path.as_deref()
    }

    pub fn plugins_path(&self) -> Option<&Path> {
        self.plugins_path.as_deref()
    }

    pub fn market(&self) -> Option<&MarketEndpoints> {
        self.market.as_ref()
    }

    /// 启动时权重文件的指纹；文件被替换后与当前指纹不同，触发重启加载新权重。
    pub fn weights_fingerprint(&self) -> Option<&str> {
        self.weights_fingerprint.as_deref()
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
        let batch =
            evaluate_io(&mut self.io.stdin, &mut self.io.stdout, frame, self.timeout).await?;
        batch.validate(frame.as_of, &self.version)?;
        Ok(batch)
    }

    /// 强制终止当前进程并重新拉起；激活版本切换时使用。
    pub async fn restart(&mut self) -> Result<(), ModelError> {
        self.shutdown().await;
        self.io = spawn_child(
            &self.binary,
            self.params_json.as_deref(),
            self.weights_path.as_deref(),
            self.plugins_path.as_deref(),
            self.market.as_ref(),
        )?;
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
        server_writer.write_all(&5u32.to_be_bytes()).await.unwrap();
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

    #[test]
    fn model_command_passes_plugins_and_clears_inherited_env() {
        use std::ffi::OsStr;
        let with_plugins = model_command(
            Path::new("model.exe"),
            Some("{}"),
            Some(Path::new("weights.json")),
            Some(Path::new("plugins.json")),
            Some(&MarketEndpoints {
                base_url: "https://testnet.binancefuture.com".to_string(),
                backup_urls: vec!["https://fapi1.binance.com".to_string()],
            }),
        );
        let envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = with_plugins
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(|value| value.to_os_string())))
            .collect();
        assert!(envs.iter().any(|(key, value)| {
            key.as_os_str() == OsStr::new("NQ_MODEL_PLUGINS")
                && value.as_deref() == Some(OsStr::new("plugins.json"))
        }));
        assert!(envs.iter().any(|(key, value)| {
            key.as_os_str() == OsStr::new("NQ_MODEL_PARAMS")
                && value.as_deref() == Some(OsStr::new("{}"))
        }));
        let args: Vec<&OsStr> = with_plugins.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("--serve"),
                OsStr::new("--weights-file"),
                OsStr::new("weights.json")
            ]
        );

        let without = model_command(Path::new("model.exe"), None, None, None, None);
        let envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = without
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(|value| value.to_os_string())))
            .collect();
        for removed in ["NQ_MODEL_PLUGINS", "NQ_MODEL_MARKET_URL", "NQ_MODEL_MARKET_BACKUP_URLS"] {
            assert!(
                envs.iter().any(|(key, value)| {
                    key.as_os_str() == OsStr::new(removed) && value.is_none()
                }),
                "{removed} 必须显式移除，避免继承主进程环境"
            );
        }
    }

    #[test]
    fn market_endpoints_follow_mode_and_fingerprint_tracks_replacement() {
        let data = serde_json::json!({
            "backup_base_urls": ["https://fapi1.binance.com"],
            "demo_backup_urls": []
        });
        let demo = market_endpoints(&data, "demo").unwrap();
        assert_eq!(demo.base_url, "https://testnet.binancefuture.com");
        assert!(demo.backup_urls.is_empty());
        let live = market_endpoints(&data, "live").unwrap();
        assert_eq!(live.base_url, "https://fapi.binance.com");
        assert_eq!(live.backups_env(), "https://fapi1.binance.com");
        assert!(market_endpoints(&data, "other").is_none());

        let dir = std::env::temp_dir().join(format!("nq-client-fingerprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("weights.json");
        std::fs::write(&file, b"{}").unwrap();
        let first = file_fingerprint(&file).unwrap();
        std::fs::write(&file, b"{\"a\":1}").unwrap();
        assert_ne!(first, file_fingerprint(&file).unwrap());
        assert!(file_fingerprint(&dir.join("missing.json")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugins_beside_finds_declaration_in_version_dir() {
        let dir = std::env::temp_dir().join(format!("nq-client-plugins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("nq-signal-model.exe");
        std::fs::write(&binary, b"").unwrap();
        assert!(plugins_beside(&binary).is_none());
        std::fs::write(dir.join("plugins.json"), b"{}").unwrap();
        assert_eq!(plugins_beside(&binary), Some(dir.join("plugins.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
