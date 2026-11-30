//! 隔离构建器：解压版本源码、依赖白名单、release 构建、契约测试与自动激活。
//!
//! 构建在模型版本目录内完成，target 目录独立，避免占用主程序增量构建；
//! 模型源码只允许依赖 SDK、serde、serde_json，禁止 build.rs / git / 自定义 target。

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use nanoquant_model_sdk::{FeatureFrame, MarketContext, ModelErrorCode, ModelManifest, SymbolFeatures};

use crate::db::Db;
use crate::signal_model::client::{ModelClient, DEFAULT_TIMEOUT};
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

/// 回放/构建共用的合成契约帧：空 K 线也必须是合法帧。
pub fn contract_frame(as_of: i64) -> FeatureFrame {
    FeatureFrame {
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
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
        }],
        market: MarketContext {
            regime: "unknown".into(),
            regime_confidence: 0.0,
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
        if trimmed.contains("git =") || trimmed.contains("branch =") || trimmed.contains("rev =")
        {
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

/// 同步执行解压与 cargo build；调用方应放在 blocking 线程里。
pub fn build_version(
    db: &Db,
    models_root: &Path,
    version_id: i64,
) -> Result<BuildOutcome, String> {
    let version = {
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        registry::get(&conn, version_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("版本 {version_id} 不存在"))?
    };
    if version.status != registry::STATUS_CANDIDATE {
        return Err(format!(
            "版本 {version_id} 状态为 {}，只允许构建 candidate",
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
    std::fs::create_dir_all(&src_dir)
        .map_err(|error| format!("创建源码目录失败: {error}"))?;
    let file = std::fs::File::open(&source)
        .map_err(|error| format!("打开源码包失败: {error}"))?;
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
    let output = Command::new("cargo")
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
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建二进制目录失败: {error}"))?;
    }
    std::fs::copy(&built, &binary)
        .map_err(|error| format!("复制模型二进制失败: {error}"))?;
    Ok(BuildOutcome {
        version_id,
        model_name: version.model_name,
        version: version.version,
        success: true,
        log,
    })
}

/// 契约测试：正常帧必须返回合法批次，未来 bar 必须返回结构化 InvalidFrame。
pub async fn contract_check(binary: &Path, model_version: &str) -> Result<(), String> {
    let mut client =
        ModelClient::spawn(binary, model_version, DEFAULT_TIMEOUT).map_err(|error| error.to_string())?;
    let frame = contract_frame(crate::now_millis());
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
        let text = "[dependencies]\nnanoquant-model-sdk = { path = \"../../../nanoquant-model-sdk\" }\n";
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
    fn contract_frame_is_valid() {
        let frame = contract_frame(1_800_000_000_000);
        assert!(frame.validate().is_ok());
        assert!(frame.symbols[0].candles_1h.is_empty());
    }
}