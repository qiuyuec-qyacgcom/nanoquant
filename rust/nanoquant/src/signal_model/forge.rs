//! 隔离构建器：解压版本源码、依赖白名单、release 构建、契约测试与自动激活。
//!
//! 构建在模型版本目录内完成，target 目录独立，避免占用主程序增量构建；
//! 模型源码只允许依赖 SDK、serde、serde_json，禁止 build.rs / git / 自定义 target。

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use nanoquant_model_sdk::{
    FeatureFrame, MarketContext, ModelErrorCode, ModelManifest, ModelWeightsRef, SymbolFeatures,
};

use crate::db::Db;
use crate::signal_model::client::{ModelClient, DEFAULT_TIMEOUT};
use crate::signal_model::gate::GateMetrics;
use crate::signal_model::registry;

/// 上传源码包上限（解压前的 gzip）。
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
/// 构建日志截断长度，避免单条日志撑爆数据库。
pub const BUILD_LOG_LIMIT: usize = 1_000_000;
/// 允许模型依赖的包名；nanoquant-model-sdk 由构建器复制并改写路径。
const ALLOWED_DEPENDENCIES: &[&str] = &["nanoquant-model-sdk", "serde", "serde_json"];

#[derive(Debug, Clone, PartialEq)]
pub struct BuildOutcome {
    pub version_id: i64,
    pub model_name: String,
    pub version: String,
    pub success: bool,
    pub log: String,
}

/// 序列模型契约帧：130 根合成 K 线，确保带权重的候选真正走一遍前向。
pub fn sequence_contract_frame(as_of: i64, interval_ms: i64) -> FeatureFrame {
    let mut frame = contract_frame(as_of);
    let interval = interval_ms.max(60_000);
    let bars: Vec<nanoquant_model_sdk::Bar> = (0..130)
        .map(|index| {
            let close_time = as_of - (129 - index) as i64 * interval;
            nanoquant_model_sdk::Bar {
                open_time: close_time - interval + 1,
                close_time,
                open: 100.0,
                high: 100.2,
                low: 99.8,
                close: 100.0,
                volume: 10.0,
            }
        })
        .collect();
    frame.symbols[0].candles_1h = bars;
    frame
}

/// 回放/构建共用的合成契约帧：空 K 线也必须是合法帧。
pub fn contract_frame(as_of: i64) -> FeatureFrame {
    FeatureFrame {
        footprints: Default::default(),
        extras: Default::default(),
        as_of,
        mode: "replay".into(),
        symbols: vec![SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: vec![],
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
            cross_section_zscore: None,
        }],
        market: MarketContext {
            regime: "unknown".into(),

            btc_return_24h: None,
            universe_size: 1,
            median_spread_bps: None,
        },
    }
}

fn safe_archive_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn copy_dir(source: &Path, target: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target)
        .map_err(|error| format!("创建目录 {} 失败: {error}", target.display()))?;
    let entries = std::fs::read_dir(source)
        .map_err(|error| format!("读取目录 {} 失败: {error}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("读取目录项失败: {error}"))?;
        let path = entry.path();
        if path.file_name().and_then(|name| name.to_str()) == Some("target") {
            continue;
        }
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copy_dir(&path, &destination)?;
        } else {
            std::fs::copy(&path, &destination)
                .map_err(|error| format!("复制 {} 失败: {error}", path.display()))?;
        }
    }
    Ok(())
}

/// 只允许白名单依赖；任何构建脚本、git 依赖或自定义 target 都拒绝。
fn dependency_whitelist(cargo_toml: &str) -> Result<(), String> {
    let mut in_dependencies = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if trimmed.starts_with("[build-dependencies")
                || trimmed.starts_with("[target.")
                || trimmed.starts_with("[patch")
                || trimmed.starts_with("[replace")
            {
                return Err(format!("Cargo.toml 不允许的配置段: {trimmed}"));
            }
            in_dependencies = trimmed == "[dependencies]";
            continue;
        }
        if !in_dependencies || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let key = trimmed
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        if !ALLOWED_DEPENDENCIES.contains(&key) {
            return Err(format!("依赖不在白名单: {key}"));
        }
        if trimmed.contains("git =") || trimmed.contains("branch =") || trimmed.contains("rev =") {
            return Err(format!("依赖 {key} 不允许 git 源"));
        }
    }
    Ok(())
}

/// 把 SDK 依赖统一改写到构建目录内的隔离副本，避免绕过白名单读取仓库源码。
fn rewrite_sdk_dependency(cargo_toml: &str) -> String {
    let mut output = String::new();
    for line in cargo_toml.lines() {
        if line.trim_start().starts_with("nanoquant-model-sdk") {
            output.push_str("nanoquant-model-sdk = { path = \"../nanoquant-model-sdk\" }\n");
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    output
}

/// Web 服务的 systemd PATH 通常不含 rustup/cargo；显式解析 cargo 并补进子进程 PATH。
fn cargo_bin_name() -> &'static str {
    if cfg!(windows) {
        "cargo.exe"
    } else {
        "cargo"
    }
}

fn cargo_candidates() -> Vec<PathBuf> {
    let name = cargo_bin_name();
    let mut candidates = Vec::new();
    // 编译机上的 cargo 路径：如果线上二进制与工具链来自同一台机器，通常可直接复用。
    candidates.push(PathBuf::from(env!("CARGO")));
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        candidates.push(PathBuf::from(home).join("bin").join(name));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin").join(name));
    }
    candidates.push(PathBuf::from("/usr/local/cargo/bin").join(name));
    candidates.push(PathBuf::from("/opt/cargo/bin").join(name));
    candidates.push(PathBuf::from("/opt/rust/bin").join(name));
    candidates.push(PathBuf::from("/usr/local/bin").join(name));
    candidates.push(PathBuf::from("/usr/bin").join(name));
    candidates
}

fn find_cargo_bin() -> Option<PathBuf> {
    let name = cargo_bin_name();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    cargo_candidates().into_iter().find(|path| path.is_file())
}

/// 把 cargo 所在目录放到 PATH 最前，保证 cargo 能找到同目录的 rustc。
fn prepend_path(dir: &Path) -> std::ffi::OsString {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).unwrap_or_else(|_| dir.as_os_str().to_os_string())
}

/// 同步执行解压与 cargo build；调用方应放在 blocking 线程里。
pub fn build_version(db: &Db, models_root: &Path, version_id: i64) -> Result<BuildOutcome, String> {
    let version = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        registry::get(&conn, version_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("版本 {version_id} 不存在"))?
    };
    if version.status != registry::STATUS_CANDIDATE && version.status != registry::STATUS_FAILED {
        return Err(format!(
            "版本 {version_id} 状态为 {}，只允许构建 candidate 或 failed",
            version.status
        ));
    }
    let version_dir = models_root.join(&version.model_name).join(&version.version);
    let canonical_root = models_root
        .canonicalize()
        .map_err(|error| format!("模型目录不可用: {error}"))?;
    let source = Path::new(&version.source_path)
        .canonicalize()
        .map_err(|error| format!("源码包不存在: {error}"))?;
    if !source.starts_with(&canonical_root) {
        return Err("源码包路径越界".into());
    }
    let size = std::fs::metadata(&source)
        .map_err(|error| format!("读取源码包失败: {error}"))?
        .len();
    if size as usize > MAX_SOURCE_BYTES {
        return Err(format!("源码包过大: {size} 字节"));
    }
    let src_dir = version_dir.join("src");
    if src_dir.exists() {
        std::fs::remove_dir_all(&src_dir)
            .map_err(|error| format!("清理旧源码目录失败: {error}"))?;
    }
    std::fs::create_dir_all(&src_dir).map_err(|error| format!("创建源码目录失败: {error}"))?;
    let file = std::fs::File::open(&source).map_err(|error| format!("打开源码包失败: {error}"))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("源码包不是合法 tar.gz: {error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("源码包条目损坏: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("源码包路径非法: {error}"))?
            .to_path_buf();
        if !safe_archive_path(&path) {
            return Err(format!("源码包包含非法路径: {}", path.display()));
        }
        let target = src_dir.join(&path);
        if !target.starts_with(&src_dir) {
            return Err("源码包解压路径越界".into());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建解压目录失败: {error}"))?;
        }
        entry
            .unpack(&target)
            .map_err(|error| format!("解压 {} 失败: {error}", path.display()))?;
    }
    let manifest_path = src_dir.join("manifest.json");
    let manifest: ModelManifest = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path)
            .map_err(|error| format!("缺少 manifest.json: {error}"))?,
    )
    .map_err(|error| format!("manifest.json 非法: {error}"))?;
    manifest
        .validate()
        .map_err(|error| format!("manifest 校验失败: {error}"))?;
    if manifest.model_name != version.model_name || manifest.version != version.version {
        return Err("manifest 与登记版本不一致".into());
    }
    let cargo_path = src_dir.join("Cargo.toml");
    let cargo_text = std::fs::read_to_string(&cargo_path)
        .map_err(|error| format!("缺少 Cargo.toml: {error}"))?;
    dependency_whitelist(&cargo_text)?;
    std::fs::write(&cargo_path, rewrite_sdk_dependency(&cargo_text))
        .map_err(|error| format!("改写 Cargo.toml 失败: {error}"))?;

    let sdk_source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nanoquant-model-sdk");
    let sdk_target = version_dir.join("nanoquant-model-sdk");
    if sdk_target.exists() {
        std::fs::remove_dir_all(&sdk_target)
            .map_err(|error| format!("清理 SDK 副本失败: {error}"))?;
    }
    copy_dir(&sdk_source, &sdk_target)?;

    let target_dir = version_dir.join("target");
    // 线上 systemd 常把 Rust 装在 data/.cargo；优先复用这种与模型目录同级的本地工具链。
    let local_cargo = models_root
        .parent()
        .map(|data| data.join(".cargo/bin").join(cargo_bin_name()))
        .filter(|path| path.is_file());
    let Some(cargo) = find_cargo_bin().or(local_cargo) else {
        let log = format!(
            "未找到 cargo：已检查 {} 和 PATH。请在服务运行用户下安装 Rust，或在模型目录同级创建 data/.cargo 并安装工具链（RUSTUP_HOME=data/.rustup）。",
            cargo_candidates()
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        {
            let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
            registry::set_build_log(&conn, version_id, &log)?;
            registry::mark_failed(&conn, version_id, "构建失败")?;
        }
        return Ok(BuildOutcome {
            version_id,
            model_name: version.model_name,
            version: version.version,
            success: false,
            log,
        });
    };
    let mut command = Command::new(&cargo);
    if let Some(dir) = cargo.parent() {
        command.env("PATH", prepend_path(dir));
        // rustup 默认布局是 ~/.cargo + ~/.rustup；cargo 的上级目录名能帮助
        // 自动补 CARGO_HOME/RUSTUP_HOME，避免 systemd 忘记注入环境变量。
        if std::env::var_os("CARGO_HOME").is_none() {
            if let Some(cargo_home) = dir.parent() {
                let name = cargo_home
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default();
                if name == ".cargo" || name == "cargo" {
                    command.env("CARGO_HOME", cargo_home);
                    if std::env::var_os("RUSTUP_HOME").is_none() {
                        if let Some(parent) = cargo_home.parent() {
                            for rustup in [parent.join(".rustup"), parent.join("rustup")] {
                                if rustup.is_dir() {
                                    command.env("RUSTUP_HOME", rustup);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let output = command
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&cargo_path)
        .arg("--target-dir")
        .arg(&target_dir)
        .env("RUSTFLAGS", "-C debuginfo=0")
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_BUILD_JOBS", "2")
        .output()
        .map_err(|error| format!("执行 cargo build 失败: {error}"))?;
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    if log.len() > BUILD_LOG_LIMIT {
        log.truncate(BUILD_LOG_LIMIT);
    }
    {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        registry::set_build_log(&conn, version_id, &log)?;
        if !output.status.success() {
            registry::mark_failed(&conn, version_id, "构建失败")?;
        }
    }
    if !output.status.success() {
        return Ok(BuildOutcome {
            version_id,
            model_name: version.model_name,
            version: version.version,
            success: false,
            log,
        });
    }
    let binary_name = if cfg!(windows) {
        "nq-signal-model.exe"
    } else {
        "nq-signal-model"
    };
    let built = target_dir.join("release").join(binary_name);
    if !built.is_file() {
        {
            let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
            registry::mark_failed(&conn, version_id, "构建产物缺失")?;
        }
        return Ok(BuildOutcome {
            version_id,
            model_name: version.model_name,
            version: version.version,
            success: false,
            log: format!("{log}\n构建产物缺失: {}", built.display()),
        });
    }
    let binary = PathBuf::from(&version.binary_path);
    if let Some(parent) = binary.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建二进制目录失败: {error}"))?;
    }
    std::fs::copy(&built, &binary).map_err(|error| format!("复制模型二进制失败: {error}"))?;
    Ok(BuildOutcome {
        version_id,
        model_name: version.model_name,
        version: version.version,
        success: true,
        log,
    })
}

/// 契约测试：正常帧必须返回合法批次，未来 bar 必须返回结构化 InvalidFrame。
pub async fn contract_check(
    binary: &Path,
    model_version: &str,
    weights_path: Option<&Path>,
) -> Result<(), String> {
    let interval_ms = match weights_path {
        Some(path) => {
            nq_qxqy::weights::Weights::load(path)
                .map_err(|error| format!("契约权重加载失败: {error}"))?
                .interval_ms
        }
        None => 3_600_000,
    };
    let mut client = ModelClient::spawn(
        binary,
        model_version,
        DEFAULT_TIMEOUT,
        None,
        weights_path.map(Path::to_path_buf),
        crate::signal_model::client::plugins_beside(binary),
        None,
    )
    .map_err(|error| error.to_string())?;
    let frame = if weights_path.is_some() {
        sequence_contract_frame(crate::now_millis(), interval_ms)
    } else {
        contract_frame(crate::now_millis())
    };
    let batch = client
        .evaluate(&frame)
        .await
        .map_err(|error| format!("正常帧契约失败: {error}"))?;
    batch
        .validate(frame.as_of, model_version)
        .map_err(|error| format!("输出契约失败: {error}"))?;

    let mut bad = contract_frame(frame.as_of);

    bad.symbols[0].candles_1h.push(nanoquant_model_sdk::Bar {
        open_time: frame.as_of + 1,
        close_time: frame.as_of + 3_600_000,
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close: 100.0,
        volume: 1.0,
    });
    match client.evaluate(&bad).await {
        Err(error) if error.code == ModelErrorCode::InvalidFrame => {}
        other => {
            client.shutdown().await;
            return Err(format!("未来 bar 未被拒绝: {other:?}"));
        }
    }
    client.shutdown().await;
    Ok(())
}

/// 版本号 patch + 1；非 semver 输入回退到 1.0.1。
pub fn next_patch_version(version: &str) -> String {
    let mut parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect();
    while parts.len() < 3 {
        parts.push(0);
    }
    parts[2] = parts[2].saturating_add(1);
    format!("{}.{}.{}", parts[0], parts[1], parts[2])
}

fn append_dir<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    root: &Path,
    dir: &Path,
    manifest_text: &str,
    model_version: &str,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| format!("读取模板目录 {} 失败: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("读取模板目录项失败: {error}"))?;
        let path = entry.path();
        if path.file_name().and_then(|name| name.to_str()) == Some("target") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|error| format!("模板路径越界: {error}"))?;
        if path.is_dir() {
            append_dir(builder, root, &path, manifest_text, model_version)?;
            continue;
        }
        let data = if relative == Path::new("manifest.json") {
            manifest_text.as_bytes().to_vec()
        } else if relative == Path::new("src/lib.rs") {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("读取模板源码失败: {error}"))?;
            rewrite_model_version(&text, model_version).into_bytes()
        } else {
            std::fs::read(&path).map_err(|error| format!("读取模板文件失败: {error}"))?
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, relative, data.as_slice())
            .map_err(|error| format!("写入源码包失败: {error}"))?;
    }
    Ok(())
}

/// 把模板里的 MODEL_VERSION 常量改写为目标版本，不依赖模板的具体版本号。
fn rewrite_model_version(text: &str, model_version: &str) -> String {
    text.lines()
        .map(|line| {
            if line
                .trim_start()
                .starts_with("pub const MODEL_VERSION: &str =")
            {
                format!("pub const MODEL_VERSION: &str = \"nq-qxqy-{model_version}\";")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn package_source(dir: &Path, manifest_text: &str, model_version: &str) -> Result<Vec<u8>, String> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        append_dir(&mut builder, dir, dir, manifest_text, model_version)?;
        builder
            .finish()
            .map_err(|error| format!("完成源码包失败: {error}"))?;
    }
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(&tar_bytes)
        .map_err(|error| format!("压缩源码包失败: {error}"))?;
    encoder
        .finish()
        .map_err(|error| format!("完成压缩源码包失败: {error}"))
}

/// 方向模型退役闸门：族目录下存在 `RETIRED.json` 且 `direction_disabled=true` 时，
/// 拒绝生成/激活任何新候选，避免退役结论被后续训练流程绕过。
///
/// 只拦截「注册新候选」；不修改 active 版本、不改引擎参数、不写线上库。
pub fn ensure_family_active(models_root: &Path) -> Result<(), String> {
    let marker = models_root.join("nq-qxqy").join("RETIRED.json");
    if !marker.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&marker)
        .map_err(|error| format!("读取退役标记失败: {error}"))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("退役标记非法: {error}"))?;
    let disabled = value
        .get("direction_disabled")
        .and_then(|item| item.as_bool())
        .unwrap_or(false);
    if !disabled {
        return Ok(());
    }
    let reason = value
        .get("verdict")
        .and_then(|item| item.as_str())
        .unwrap_or("edge-validation");
    Err(format!(
        "方向模型已按 {reason} 退役，禁止生成/激活新候选（标记文件 {}）",
        marker.display()
    ))
}

/// 基于在线学习生成候选参数：样本不足或无有效变化时不生成版本；
/// 回测门禁不通过时登记 failed 并保留原 active 版本。
pub async fn generate_and_activate(
    db: Db,
    models_root: PathBuf,
    trigger: String,
    mode: String,
) -> Result<BuildOutcome, String> {
    ensure_family_active(&models_root)?;
    let (active, baseline_params, samples) = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        let active = registry::active(&conn, "nq-qxqy")?
            .map(|(version, _)| version)
            .ok_or_else(|| "没有 active 模型版本，无法生成新版本".to_string())?;
        let manifest: ModelManifest = serde_json::from_str(&active.manifest_json)
            .map_err(|error| format!("active manifest 非法: {error}"))?;
        if manifest.weights.is_some() {
            return Err("active 版本为加权序列模型，heuristic 自动进化已禁用".into());
        }
        let baseline = if manifest.parameters.is_empty() {
            nq_qxqy::meta::MetaParams::default().to_map()
        } else {
            nq_qxqy::meta::MetaParams::from_map(&manifest.parameters).to_map()
        };
        let samples = crate::signal_model::learn::load_samples(&conn, &mode, 200);
        (active, baseline, samples)
    };
    let Some(proposal) = crate::signal_model::learn::learn_params(&baseline_params, &samples)
    else {
        record_evolution_event(
            &db,
            "info",
            "模型进化跳过：样本不足或无有效参数变化",
            serde_json::json!({"mode": mode, "samples": samples.len()}),
        );
        return Err("样本不足或无有效参数变化，不生成空版本".into());
    };

    let next_version = next_patch_version(&active.version);
    let template = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../models/nq-qxqy/1.0.0");
    let mut manifest: ModelManifest = serde_json::from_str(&active.manifest_json)
        .map_err(|error| format!("active manifest 非法: {error}"))?;
    manifest.version = next_version.clone();
    manifest.sdk_version = nanoquant_model_sdk::SDK_VERSION.to_string();
    manifest.parameters = proposal.params.clone();
    let manifest_text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("序列化生成 manifest 失败: {error}"))?;

    let decision = run_candidate_gate(
        &db,
        &mode,
        &baseline_params,
        &proposal.params,
        None,
        None,
        &[],
        None,
    )
    .await;
    match decision {
        GateDecision::Skip(reason) => {
            record_evolution_event(
                &db,
                "info",
                "模型进化跳过",
                serde_json::json!({
                    "mode": mode,
                    "samples": samples.len(),
                    "changes": proposal.changes,
                    "reason": reason,
                }),
            );
            Err(reason)
        }
        GateDecision::Rejected(reason) => {
            let (source_path, binary_path, source_sha256) =
                materialize_source(&template, &manifest_text, &next_version, &models_root)?;
            let id = register_candidate_version(
                &db,
                &next_version,
                &source_sha256,
                &source_path,
                &binary_path,
                &manifest_text,
                &trigger,
            )?;
            {
                let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
                registry::mark_failed(&conn, id, &format!("回测门禁未通过: {reason}"))?;
            }
            record_evolution_event(
                &db,
                "warn",
                "模型进化未通过回测门禁",
                serde_json::json!({
                    "id": id,
                    "version": next_version,
                    "trigger": trigger,
                    "mode": mode,
                    "samples": samples.len(),
                    "changes": proposal.changes,
                    "reason": reason,
                }),
            );
            Ok(BuildOutcome {
                version_id: id,
                model_name: "nq-qxqy".into(),
                version: next_version,
                success: false,
                log: format!("回测门禁未通过: {reason}"),
            })
        }
        GateDecision::Pass(baseline_metrics, candidate_metrics) => {
            let (source_path, binary_path, source_sha256) =
                materialize_source(&template, &manifest_text, &next_version, &models_root)?;
            let id = register_candidate_version(
                &db,
                &next_version,
                &source_sha256,
                &source_path,
                &binary_path,
                &manifest_text,
                &trigger,
            )?;
            let build_db = db.clone();
            let build_root = models_root.clone();
            let outcome =
                tokio::task::spawn_blocking(move || build_version(&build_db, &build_root, id))
                    .await
                    .map_err(|error| format!("生成版本构建任务异常: {error}"))??;
            if !outcome.success {
                return Ok(outcome);
            }
            let version = {
                let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
                registry::get(&conn, id)?.ok_or_else(|| format!("生成版本 {id} 不存在"))?
            };
            let full_version = format!("{}-{}", version.model_name, version.version);
            contract_check(Path::new(&version.binary_path), &full_version, None).await?;
            {
                let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
                registry::activate(&conn, crate::signal_model::MODEL_NAME, id, &trigger)?;
                let _ = conn.execute(
                    "INSERT INTO engine_events(ts, level, category, message, payload) \
                     VALUES(?1, 'info', 'signal_model', '模型自主进化并激活', ?2)",
                    rusqlite::params![
                        crate::now(),
                        serde_json::json!({
                            "id": id,
                            "version": version.version,
                            "trigger": trigger,
                            "mode": mode,
                            "samples": samples.len(),
                            "changes": proposal.changes,
                            "baseline": gate_metrics_json(&baseline_metrics),
                            "candidate": gate_metrics_json(&candidate_metrics),
                        })
                        .to_string()
                    ],
                );
            }
            Ok(outcome)
        }
    }
}

/// 用离线训练出的 `weights.json` 生成候选版本，跑 90 天门禁后激活。
pub async fn activate_trained_candidate(
    db: Db,
    models_root: PathBuf,
    weights_path: PathBuf,
    symbols: Vec<String>,
    timeframe: String,
    trigger: String,
    mode: String,
) -> Result<BuildOutcome, String> {
    ensure_family_active(&models_root)?;
    let weights_bytes =
        std::fs::read(&weights_path).map_err(|error| format!("读取候选权重失败: {error}"))?;
    let weights = nq_qxqy::weights::Weights::load(&weights_path)
        .map_err(|error| format!("候选权重非法: {error}"))?;
    let weight_sha = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&weights_bytes))
    };
    let template = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../models/nq-qxqy/1.0.0");
    let (active_manifest_text, active_version, baseline_params, baseline_weights) = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        crate::schema::ensure_signal_model(&conn)
            .map_err(|error| format!("补齐模型注册表失败: {error}"))?;
        let active = registry::active(&conn, "nq-qxqy")?.map(|(version, _)| version);
        match active {
            Some(active) => {
                let manifest: ModelManifest = serde_json::from_str(&active.manifest_json)
                    .map_err(|error| format!("active manifest 非法: {error}"))?;
                let baseline = if manifest.parameters.is_empty() {
                    nq_qxqy::meta::MetaParams::default().to_map()
                } else {
                    nq_qxqy::meta::MetaParams::from_map(&manifest.parameters).to_map()
                };
                let baseline_weights = manifest.weights.as_ref().map(|reference| {
                    Path::new(&active.binary_path)
                        .parent()
                        .map(|directory| directory.join(&reference.file))
                        .unwrap_or_else(|| PathBuf::from(&reference.file))
                });
                (
                    active.manifest_json,
                    active.version,
                    baseline,
                    baseline_weights,
                )
            }
            None => {
                // 数据训练库可能没有模型版本；以内置模板 1.0.0 作为基线引导首个候选。
                let manifest_text = std::fs::read_to_string(template.join("manifest.json"))
                    .map_err(|error| format!("读取内置 manifest 失败: {error}"))?;
                let manifest: ModelManifest = serde_json::from_str(&manifest_text)
                    .map_err(|error| format!("内置 manifest 非法: {error}"))?;
                (
                    manifest_text,
                    manifest.version,
                    nq_qxqy::meta::MetaParams::default().to_map(),
                    None,
                )
            }
        }
    };
    let next_version = next_patch_version(&active_version);
    let mut manifest: ModelManifest = serde_json::from_str(&active_manifest_text)
        .map_err(|error| format!("active manifest 非法: {error}"))?;
    manifest.version = next_version.clone();
    manifest.sdk_version = nanoquant_model_sdk::SDK_VERSION.to_string();
    manifest.parameters = baseline_params.clone();
    manifest.weights = Some(ModelWeightsRef {
        file: "weights.json".into(),
        sha256: weight_sha,
        format: weights.format.clone(),
    });
    manifest
        .validate()
        .map_err(|error| format!("候选 manifest 非法: {error}"))?;
    let manifest_text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("序列化候选 manifest 失败: {error}"))?;
    let (source_path, binary_path, source_sha256) =
        materialize_source(&template, &manifest_text, &next_version, &models_root)?;
    let version_dir = Path::new(&binary_path)
        .parent()
        .ok_or_else(|| "候选二进制路径没有父目录".to_string())?
        .to_path_buf();
    let version_weights = version_dir.join("weights.json");
    std::fs::copy(&weights_path, &version_weights)
        .map_err(|error| format!("复制候选权重失败: {error}"))?;
    // 声明式插件声明随权重一并进入版本目录（约定文件名 plugins.json）。
    if let Some(source) = crate::backtest::strategy::plugins_beside(&weights_path) {
        std::fs::copy(&source, version_dir.join("plugins.json"))
            .map_err(|error| format!("复制候选插件声明失败: {error}"))?;
    }
    let id = register_candidate_version(
        &db,
        &next_version,
        &source_sha256,
        &source_path,
        &binary_path,
        &manifest_text,
        &trigger,
    )?;
    let build_db = db.clone();
    let build_root = models_root.clone();
    let outcome = tokio::task::spawn_blocking(move || build_version(&build_db, &build_root, id))
        .await
        .map_err(|error| format!("候选构建任务异常: {error}"))??;
    if !outcome.success {
        return Ok(outcome);
    }
    let full_version = format!("nq-qxqy-{next_version}");
    contract_check(
        Path::new(&binary_path),
        &full_version,
        Some(&version_weights),
    )
    .await?;
    let decision = run_candidate_gate(
        &db,
        &mode,
        &baseline_params,
        &baseline_params,
        baseline_weights.as_deref(),
        Some(&version_weights),
        &symbols,
        Some(&timeframe),
    )
    .await;
    match decision {
        GateDecision::Pass(baseline_metrics, candidate_metrics) => {
            let metrics = serde_json::json!({
                "baseline": gate_metrics_json(&baseline_metrics),
                "candidate": gate_metrics_json(&candidate_metrics),
            });
            {
                let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
                registry::activate(&conn, crate::signal_model::MODEL_NAME, id, &trigger)?;
                let _ = conn.execute(
                    "UPDATE model_versions SET metrics_json=?1 WHERE id=?2",
                    rusqlite::params![metrics.to_string(), id],
                );
            }
            record_evolution_event(
                &db,
                "info",
                "序列模型候选通过门禁并激活",
                serde_json::json!({
                    "id": id,
                    "version": next_version,
                    "trigger": trigger,
                    "mode": mode,
                    "weights": version_weights.display().to_string(),
                    "baseline": metrics["baseline"],
                    "candidate": metrics["candidate"],
                }),
            );
            Ok(BuildOutcome {
                version_id: id,
                model_name: "nq-qxqy".into(),
                version: next_version,
                success: true,
                log: "候选通过门禁并激活".into(),
            })
        }
        GateDecision::Rejected(reason) => {
            if let Ok(conn) = db.conn.lock() {
                let _ = registry::mark_failed(&conn, id, &format!("回测门禁未通过: {reason}"));
            }
            record_evolution_event(
                &db,
                "warn",
                "序列模型候选未通过回测门禁",
                serde_json::json!({
                    "id": id,
                    "version": next_version,
                    "reason": reason,
                }),
            );
            Ok(BuildOutcome {
                version_id: id,
                model_name: "nq-qxqy".into(),
                version: next_version,
                success: false,
                log: format!("回测门禁未通过: {reason}"),
            })
        }
        GateDecision::Skip(reason) => {
            if let Ok(conn) = db.conn.lock() {
                let _ = registry::mark_failed(&conn, id, &format!("门禁跳过: {reason}"));
            }
            Err(reason)
        }
    }
}

fn materialize_source(
    template: &Path,
    manifest_text: &str,
    version: &str,
    models_root: &Path,
) -> Result<(PathBuf, PathBuf, String), String> {
    let source_bytes = package_source(template, manifest_text, version)?;
    let version_dir = models_root.join("nq-qxqy").join(version);
    std::fs::create_dir_all(&version_dir)
        .map_err(|error| format!("创建生成版本目录失败: {error}"))?;
    let source_path = version_dir.join("source.tar.gz");
    std::fs::write(&source_path, &source_bytes)
        .map_err(|error| format!("写入生成源码包失败: {error}"))?;
    let binary_path = version_dir.join(if cfg!(windows) {
        "nq-signal-model.exe"
    } else {
        "nq-signal-model"
    });
    let source_sha256 = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&source_bytes))
    };
    Ok((source_path, binary_path, source_sha256))
}

fn register_candidate_version(
    db: &Db,
    version: &str,
    source_sha256: &str,
    source_path: &Path,
    binary_path: &Path,
    manifest_text: &str,
    trigger: &str,
) -> Result<i64, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    registry::register_candidate(
        &conn,
        "nq-qxqy",
        version,
        source_sha256,
        &source_path.to_string_lossy(),
        &binary_path.to_string_lossy(),
        manifest_text,
        trigger,
    )
}

pub(crate) enum GateDecision {
    Pass(GateMetrics, GateMetrics),
    Skip(String),
    Rejected(String),
}

pub(crate) async fn run_candidate_gate(
    db: &Db,
    mode: &str,
    baseline: &std::collections::BTreeMap<String, f64>,
    candidate: &std::collections::BTreeMap<String, f64>,
    baseline_weights: Option<&Path>,
    candidate_weights: Option<&Path>,
    symbols: &[String],
    timeframe_override: Option<&str>,
) -> GateDecision {
    let (dataset, baseline_cfg, candidate_cfg) = {
        let Ok(conn) = db.conn.lock() else {
            return GateDecision::Skip("数据库锁不可用".into());
        };
        let all_symbols = if symbols.is_empty() {
            gate_symbols(&conn, mode)
        } else {
            symbols.to_vec()
        };
        let timeframe = match timeframe_override {
            Some(value) => value.to_string(),
            None => conn
                .query_row(
                    "SELECT value FROM app_settings WHERE key='strategy'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|value| value["timeframe"].as_str().map(str::to_string))
                .unwrap_or_else(|| "4h".into()),
        };
        // 单个标的缺 K 线不应让整轮小时调参永久跳过；先过滤无数据的标的。
        let missing = all_symbols.len();
        let symbols = filter_symbols_with_candles(&conn, all_symbols, &timeframe);
        let missing = missing.saturating_sub(symbols.len());
        if symbols.len() < 5 {
            return GateDecision::Skip(format!(
                "有效历史标的不足 5 个（{} 个缺少 {} K 线），跳过进化",
                missing, timeframe
            ));
        }
        let end = crate::now_millis();
        // 与训练窗口隔离：候选只在最近 90 天样本外窗口对比。
        let start = end.saturating_sub(90 * 86_400_000);
        let dataset =
            match crate::backtest::api::load_dataset(&conn, &symbols, &timeframe, start, end) {
                Ok(mut dataset) => {
                    crate::backtest::api::attach_context(&mut dataset, db);
                    dataset
                }
                Err(error) => return GateDecision::Skip(format!("回测数据不可用: {error}")),
            };
        let horizon_bars = candidate_weights
            .and_then(|path| nq_qxqy::weights::Weights::load(path).ok())
            .map(|weights| {
                nq_qxqy::timeframe::scale_horizon_bars(
                    weights.label.horizon_bars,
                    weights.interval_ms,
                )
                .max(1) as usize
            })
            .unwrap_or(0);
        let take_profit_rr = if candidate_weights.is_some() {
            1.0
        } else {
            0.0
        };
        let baseline_cfg = crate::backtest::RunConfig {
            symbols,
            start_ts: start,
            end_ts: end,
            timeframe,
            model_params: baseline.clone(),
            model_weights_path: baseline_weights.map(|path| path.to_string_lossy().to_string()),
            max_hold_bars: horizon_bars,
            take_profit_rr,
            ..crate::backtest::RunConfig::default()
        };
        let mut candidate_cfg = baseline_cfg.clone();
        candidate_cfg.model_params = candidate.clone();
        candidate_cfg.model_weights_path =
            candidate_weights.map(|path| path.to_string_lossy().to_string());
        (dataset, baseline_cfg, candidate_cfg)
    };
    let result = tokio::task::spawn_blocking(move || {
        let baseline_result = crate::backtest::engine::run(&dataset, &baseline_cfg)?;
        let candidate_result = crate::backtest::engine::run(&dataset, &candidate_cfg)?;
        Ok::<_, String>((
            GateMetrics::from_result(&baseline_result),
            GateMetrics::from_result(&candidate_result),
        ))
    })
    .await;
    let (baseline_metrics, candidate_metrics) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return GateDecision::Skip(format!("回测门禁运行失败: {error}")),
        Err(error) => return GateDecision::Skip(format!("回测门禁任务异常: {error}")),
    };
    if baseline_metrics.trades < 10 {
        return GateDecision::Skip(format!(
            "基线交易数 {} 不足 10 笔，跳过进化",
            baseline_metrics.trades
        ));
    }
    match crate::signal_model::gate::gate(&baseline_metrics, &candidate_metrics) {
        Ok(()) => GateDecision::Pass(baseline_metrics, candidate_metrics),
        Err(reason) => GateDecision::Rejected(reason),
    }
}

pub(crate) fn gate_symbols(conn: &rusqlite::Connection, mode: &str) -> Vec<String> {
    let mut symbols = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT symbol FROM universe_snapshots WHERE mode=?1 AND admitted=1 \
         AND as_of=(SELECT MAX(as_of) FROM universe_snapshots WHERE mode=?1) \
         ORDER BY symbol LIMIT 30",
    ) {
        if let Ok(rows) = stmt.query_map([mode], |row| row.get::<_, String>(0)) {
            symbols.extend(rows.flatten());
        }
    }
    if symbols.is_empty() {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT symbol FROM trades WHERE closed_at>0 AND mode=?1 \
             ORDER BY symbol LIMIT 30",
        ) {
            if let Ok(rows) = stmt.query_map([mode], |row| row.get::<_, String>(0)) {
                symbols.extend(rows.flatten());
            }
        }
    }
    symbols.sort();
    symbols.dedup();
    symbols
}

pub(crate) fn filter_symbols_with_candles(
    conn: &rusqlite::Connection,
    symbols: Vec<String>,
    timeframe: &str,
) -> Vec<String> {
    symbols
        .into_iter()
        .filter(|symbol| {
            crate::market_store::load_candles(conn, symbol, timeframe, 1)
                .map(|candles| !candles.is_empty())
                .unwrap_or(false)
        })
        .collect()
}

fn record_evolution_event(db: &Db, level: &str, message: &str, payload: serde_json::Value) {
    record_tuning_event(
        db,
        crate::signal_model::MODEL_ROLE_SIGNAL,
        crate::signal_model::MODEL_NAME,
        level,
        message,
        payload,
    );
}

pub(crate) fn record_tuning_event(
    db: &Db,
    domain: &str,
    _model_name: &str,
    level: &str,
    message: &str,
    payload: serde_json::Value,
) {
    if let Ok(conn) = db.conn.lock() {
        let category = if domain == "system" {
            "system"
        } else {
            "model"
        };
        let now = crate::now();
        // 恢复实时事件流：调参结果同时进入 engine_events，后台事件列表立即可见。
        let event_level = match level {
            "error" => "error",
            "warn" => "warn",
            _ => "info",
        };
        let event_category = if category == "system" {
            "tuning"
        } else {
            "signal_model"
        };
        let _ = conn.execute(
            "INSERT INTO engine_events(ts, level, category, message, payload) VALUES(?1,?2,?3,?4,?5)",
            rusqlite::params![now, event_level, event_category, message, payload.to_string()],
        );
    }
}

pub(crate) fn gate_metrics_json(metrics: &GateMetrics) -> serde_json::Value {
    serde_json::json!({
        "trades": metrics.trades,
        "total_return_pct": metrics.total_return_pct,
        "max_drawdown_pct": metrics.max_drawdown_pct,
        "sharpe": metrics.sharpe,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_whitelist_accepts_sdk_and_rejects_unknown() {
        let allowed = "[package]\nname=\"x\"\n[dependencies]\nserde = \"1\"\nserde_json = \"1\"\nnanoquant-model-sdk = { path = \"../../../nanoquant-model-sdk\" }\n";
        assert!(dependency_whitelist(allowed).is_ok());
        let unknown = "[dependencies]\nrand = \"0.9\"\n";
        assert!(dependency_whitelist(unknown).is_err());
        let build_script = "[build-dependencies]\ncc = \"1\"\n";
        assert!(dependency_whitelist(build_script).is_err());
        let git_dep = "[dependencies]\nserde = { git = \"https://evil\" }\n";
        assert!(dependency_whitelist(git_dep).is_err());
    }

    #[test]
    fn sdk_path_is_rewritten_to_isolated_copy() {
        let text =
            "[dependencies]\nnanoquant-model-sdk = { path = \"../../../nanoquant-model-sdk\" }\n";
        let rewritten = rewrite_sdk_dependency(text);
        assert!(rewritten.contains("path = \"../nanoquant-model-sdk\""));
        assert!(!rewritten.contains("../../../nanoquant-model-sdk"));
    }

    #[test]
    fn archive_paths_must_be_relative() {
        assert!(safe_archive_path(Path::new("src/lib.rs")));
        assert!(!safe_archive_path(Path::new("../evil")));
        assert!(!safe_archive_path(Path::new("/etc/passwd")));
    }

    #[test]
    fn retired_family_blocks_new_candidates() {
        let root = std::env::temp_dir().join(format!("nq-retire-{}", crate::now_millis()));
        let family = root.join("nq-qxqy");
        std::fs::create_dir_all(&family).expect("创建临时目录");
        assert!(ensure_family_active(&root).is_ok(), "无标记时应放行");
        std::fs::write(
            family.join("RETIRED.json"),
            r#"{"direction_disabled":true,"verdict":"edge-validation-failed"}"#,
        )
        .expect("写标记");
        let error = ensure_family_active(&root).expect_err("有标记时必须拒绝");
        assert!(error.contains("退役"), "{error}");
        std::fs::write(family.join("RETIRED.json"), r#"{"direction_disabled":false}"#)
            .expect("写标记");
        assert!(ensure_family_active(&root).is_ok(), "显式关闭闸门时放行");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    #[ignore = "需要先构建 data/models/nq-qxqy/1.0.0/nq-signal-model"]
    async fn contract_check_accepts_built_binary() {
        let name = if cfg!(windows) {
            "nq-signal-model.exe"
        } else {
            "nq-signal-model"
        };
        let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/models/nq-qxqy/1.0.0")
            .join(name);
        contract_check(&binary, "nq-qxqy-1.0.0", None)
            .await
            .unwrap();
    }

    #[test]
    fn cargo_binary_is_resolvable_for_background_builds() {
        let cargo = find_cargo_bin().expect("后台构建必须能解析 cargo");
        assert!(cargo.is_file());
        assert!(!prepend_path(cargo.parent().unwrap()).is_empty());
    }

    #[test]
    fn next_patch_version_bumps_only_patch() {
        assert_eq!(next_patch_version("1.0.0"), "1.0.1");
        assert_eq!(next_patch_version("2.3.9"), "2.3.10");
        assert_eq!(next_patch_version("bad"), "0.0.1");
    }

    #[test]
    fn model_version_is_rewritten_regardless_of_template_version() {
        let text = "//! demo\npub const MODEL_VERSION: &str = \"nq-qxqy-1.0.0\";\n";
        assert_eq!(
            rewrite_model_version(text, "1.1.7"),
            "//! demo\npub const MODEL_VERSION: &str = \"nq-qxqy-1.1.7\";"
        );
    }

    #[tokio::test]
    #[ignore = "端到端构建演练，耗时较长；需本机 Rust 工具链"]
    async fn build_contract_activate_roundtrip() {
        use std::sync::{Arc, Mutex};

        let root = std::env::temp_dir().join(format!("nq-forge-drill-{}", std::process::id()));
        let source_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../models/nq-qxqy/1.0.0");
        let version_dir = root.join("nq-qxqy").join("1.0.0");
        std::fs::create_dir_all(&version_dir).unwrap();
        let manifest_text = std::fs::read_to_string(source_dir.join("manifest.json")).unwrap();
        let source = version_dir.join("source.tar.gz");
        std::fs::write(
            &source,
            package_source(&source_dir, &manifest_text, "1.0.0").unwrap(),
        )
        .unwrap();
        let binary = version_dir.join(if cfg!(windows) {
            "nq-signal-model.exe"
        } else {
            "nq-signal-model"
        });
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE engine_events(ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);",
        )
        .unwrap();
        let db = Db {
            path: ":memory:".into(),
            conn: Arc::new(Mutex::new(conn)),
        };
        let id = {
            let conn = db.conn.lock().unwrap();
            registry::register_candidate(
                &conn,
                "nq-qxqy",
                "1.0.0",
                "drill",
                &source.to_string_lossy(),
                &binary.to_string_lossy(),
                &manifest_text,
                "drill",
            )
            .unwrap()
        };
        let outcome = build_version(&db, &root, id).unwrap();
        assert!(outcome.success, "构建失败:\n{}", outcome.log);
        let version = {
            let conn = db.conn.lock().unwrap();
            registry::get(&conn, id).unwrap().unwrap()
        };
        contract_check(Path::new(&version.binary_path), "nq-qxqy-1.0.0", None)
            .await
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            registry::activate(&conn, "nq-qxqy", id, "drill").unwrap();
            assert!(registry::active(&conn, "nq-qxqy").unwrap().is_some());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn contract_frame_is_valid() {
        let frame = contract_frame(1_800_000_000_000);
        assert!(frame.validate().is_ok());
        assert!(frame.symbols[0].candles_1h.is_empty());
    }

    #[test]
    fn sequence_contract_frame_is_valid_and_has_history() {
        let frame = sequence_contract_frame(1_800_000_000_000, 14_400_000);
        assert!(frame.validate().is_ok());
        assert_eq!(frame.symbols[0].candles_1h.len(), 130);
        assert!(frame.symbols[0]
            .candles_1h
            .iter()
            .all(|bar| bar.close_time <= frame.as_of));
    }

    #[test]
    fn filter_symbols_with_candles_skips_missing_data() {
        let path = std::env::temp_dir().join("nq-forge-filter-symbols.db");
        let sql = format!(
            "{}\n{}",
            crate::test_support::AI_SCHEMA,
            crate::market_store::CREATE_TABLE
        );
        let db = crate::test_support::temp_db(&path, &sql);
        let conn = db.lock();
        conn.execute(
            "INSERT INTO market_candles(symbol, interval, close_time, open, high, low, close, volume) \
             VALUES('GOODUSDT', '1h', 1, 1, 1, 1, 1, 1)",
            [],
        )
        .unwrap();
        let filtered = filter_symbols_with_candles(
            &conn,
            vec!["GOODUSDT".to_string(), "MISSINGUSDT".to_string()],
            "1h",
        );
        assert_eq!(filtered, vec!["GOODUSDT".to_string()]);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }
}
