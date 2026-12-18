//! 权重安装与回滚：门禁通过后把候选权重装进 active 版本目录，并同步 manifest 与注册表。
//!
//! 权重不原地覆盖：每次安装写一个新文件（`weights-<sha8>.json`），manifest 指向它；
//! 回滚只是把 manifest 指回上一份。版本目录里的 `weights_history.json` 记录顺序。

use std::path::{Path, PathBuf};

use nanoquant_model_sdk::{ModelManifest, ModelWeightsRef};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::signal_model::registry::ModelVersion;

/// 版本目录里保留的权重份数（含当前）。
const HISTORY_KEEP: usize = 5;

/// 一份权重的引用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightsRef {
    pub file: String,
    pub sha256: String,
    pub format: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub file: String,
    pub sha256: String,
    pub format: String,
    pub at_ms: i64,
    /// `baseline`（安装前的当前权重）、`install` 或 `rollback`。
    pub action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub entries: Vec<HistoryEntry>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

fn version_dir(version: &ModelVersion) -> Result<PathBuf, String> {
    Path::new(&version.binary_path)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "模型路径没有父目录".to_string())
}

fn manifest_of(version: &ModelVersion) -> Result<ModelManifest, String> {
    serde_json::from_str(&version.manifest_json).map_err(|error| format!("active manifest 非法: {error}"))
}

fn current_ref(manifest: &ModelManifest) -> Option<WeightsRef> {
    manifest.weights.as_ref().map(|weights| WeightsRef {
        file: weights.file.clone(),
        sha256: weights.sha256.clone(),
        format: weights.format.clone(),
    })
}

fn load_history(dir: &Path) -> History {
    std::fs::read_to_string(dir.join("weights_history.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_history(dir: &Path, history: &History) -> Result<(), String> {
    let text = serde_json::to_string_pretty(history).map_err(|error| format!("序列化权重历史失败: {error}"))?;
    std::fs::write(dir.join("weights_history.json"), text).map_err(|error| format!("写权重历史失败: {error}"))
}

/// 把 manifest 指向 `next`，同步注册表、manifest 文件与历史，并清理多余的旧权重文件。
fn apply(
    conn: &rusqlite::Connection,
    version: &ModelVersion,
    dir: &Path,
    mut manifest: ModelManifest,
    next: &WeightsRef,
    mut history: History,
    now_ms: i64,
    action: &str,
) -> Result<serde_json::Value, String> {
    manifest.weights = Some(ModelWeightsRef {
        file: next.file.clone(),
        sha256: next.sha256.clone(),
        format: next.format.clone(),
    });
    // 旧库中的 manifest 可能记录的是历史 SDK 协议号；权重安装会重写 manifest，同步到当前版本。
    manifest.sdk_version = nanoquant_model_sdk::SDK_VERSION.to_string();
    manifest
        .validate()
        .map_err(|error| format!("manifest 校验失败: {}", error.message))?;
    let manifest_text =
        serde_json::to_string_pretty(&manifest).map_err(|error| format!("序列化 manifest 失败: {error}"))?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启权重安装事务失败: {error}"))?;
    tx.execute(
        "UPDATE model_versions SET manifest_json=?1 WHERE id=?2",
        params![manifest_text, version.id],
    )
    .map_err(|error| format!("更新注册表 manifest 失败: {error}"))?;
    tx.execute(
        "INSERT INTO engine_events(ts, level, category, message, payload) \
         VALUES(?1, 'info', 'signal_model', ?2, ?3)",
        params![
            crate::now(),
            format!("权重{}：{}", if action == "rollback" { "已回滚" } else { "已替换" }, next.file),
            serde_json::json!({"version_id": version.id, "action": action, "weights": next}).to_string()
        ],
    )
    .map_err(|error| format!("记录权重事件失败: {error}"))?;
    tx.commit().map_err(|error| format!("提交权重安装事务失败: {error}"))?;
    std::fs::write(dir.join("manifest.json"), &manifest_text)
        .map_err(|error| format!("写 manifest.json 失败: {error}"))?;

    let mut dropped: Vec<String> = Vec::new();
    if history.entries.len() > HISTORY_KEEP {
        let extra = history.entries.len() - HISTORY_KEEP;
        dropped = history.entries.drain(..extra).map(|entry| entry.file).collect();
    }
    for file in dropped {
        if file != next.file {
            let _ = std::fs::remove_file(dir.join(&file));
        }
    }
    save_history(dir, &history)?;
    Ok(serde_json::json!({
        "changed": true,
        "action": action,
        "version_id": version.id,
        "weights": next,
        "at_ms": now_ms,
        "history": history.entries,
    }))
}

/// 把候选权重装进 active 版本。`dry_run` 只校验并返回计划，不写任何文件。
pub fn install(
    conn: &rusqlite::Connection,
    version: &ModelVersion,
    candidate: &Path,
    now_ms: i64,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    let dir = version_dir(version)?;
    let manifest = manifest_of(version)?;
    let previous = current_ref(&manifest);
    let bytes = std::fs::read(candidate).map_err(|error| format!("读取候选权重失败: {error}"))?;
    let text = String::from_utf8(bytes.clone()).map_err(|error| format!("候选权重不是 UTF-8: {error}"))?;
    if text.contains("nq-xs-rank-v1") {
        return Err("nq-xs-rank-v1 权重不支持 TCN 权重安装/回滚".to_string());
    }
    let weights = nq_qxqy::weights::Weights::from_json(&text)
        .map_err(|error| format!("候选权重非法: {}", error.message))?;
    if weights
        .evidence
        .as_ref()
        .is_some_and(|evidence| evidence.names.iter().any(|name| name.starts_with("custom.")))
        && !dir.join("plugins.json").is_file()
    {
        return Err("候选权重含 custom.* 证据，版本目录缺少 plugins.json".to_string());
    }
    let sha = sha256_hex(&bytes);
    let next = WeightsRef {
        file: format!("weights-{}.json", &sha[..8]),
        sha256: sha,
        format: weights.format.clone(),
    };
    let mut history = load_history(&dir);
    if let Some(previous) = &previous {
        if history.entries.last().map(|entry| entry.file.as_str()) != Some(previous.file.as_str()) {
            history.entries.push(HistoryEntry {
                file: previous.file.clone(),
                sha256: previous.sha256.clone(),
                format: previous.format.clone(),
                at_ms: now_ms,
                action: "baseline".to_string(),
            });
        }
    }
    if dry_run {
        return Ok(serde_json::json!({
            "changed": false,
            "dry_run": true,
            "previous": previous,
            "weights": next,
        }));
    }
    let target = dir.join(&next.file);
    if !target.is_file() {
        std::fs::write(&target, &bytes).map_err(|error| format!("写入新权重失败: {error}"))?;
    }
    history.entries.push(HistoryEntry {
        file: next.file.clone(),
        sha256: next.sha256.clone(),
        format: next.format.clone(),
        at_ms: now_ms,
        action: "install".to_string(),
    });
    apply(conn, version, &dir, manifest, &next, history, now_ms, "install")
}

/// 回滚到上一份权重（manifest 指回历史里的前一份）。
pub fn rollback(
    conn: &rusqlite::Connection,
    version: &ModelVersion,
    now_ms: i64,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    let dir = version_dir(version)?;
    let manifest = manifest_of(version)?;
    let current = current_ref(&manifest).ok_or_else(|| "active 版本没有权重引用".to_string())?;
    let mut history = load_history(&dir);
    let previous = history
        .entries
        .iter()
        .rev()
        .find(|entry| entry.file != current.file)
        .cloned()
        .ok_or_else(|| "没有可回滚的上一份权重".to_string())?;
    if !dir.join(&previous.file).is_file() {
        return Err(format!("上一份权重文件缺失: {}", previous.file));
    }
    let next = WeightsRef {
        file: previous.file.clone(),
        sha256: previous.sha256.clone(),
        format: previous.format.clone(),
    };
    if dry_run {
        return Ok(serde_json::json!({
            "changed": false,
            "dry_run": true,
            "current": current,
            "weights": next,
        }));
    }
    history.entries.push(HistoryEntry {
        file: next.file.clone(),
        sha256: next.sha256.clone(),
        format: next.format.clone(),
        at_ms: now_ms,
        action: "rollback".to_string(),
    });
    apply(conn, version, &dir, manifest, &next, history, now_ms, "rollback")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal_model::registry;

    /// 临时版本目录 + 已激活的 1.0.0；部署权重不在时返回 `None`。
    fn fixture(tag: &str) -> Option<(rusqlite::Connection, ModelVersion, PathBuf)> {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../data/models/nq-qxqy/1.0.0/weights.json"),
        )
        .ok()?;
        let dir = std::env::temp_dir().join(format!("nq-weights-install-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("weights.json"), &bytes).unwrap();
        let binary = dir.join("nq-signal-model");
        std::fs::write(&binary, b"").unwrap();
        let manifest = ModelManifest {
            model_name: "nq-qxqy".to_string(),
            role: "signal_generation".to_string(),
            version: "1.0.0".to_string(),
            sdk_version: nanoquant_model_sdk::SDK_VERSION.to_string(),
            description: "test".to_string(),
            entrypoint: "nq-signal-model".to_string(),
            dependencies: vec!["nanoquant-model-sdk".to_string()],
            parameters: Default::default(),
            weights: Some(ModelWeightsRef {
                file: "weights.json".to_string(),
                sha256: sha256_hex(&bytes),
                format: "nq-seq-tcn-v1".to_string(),
            }),
        };
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS engine_events(id INTEGER PRIMARY KEY, ts INTEGER, \
             level TEXT, category TEXT, message TEXT, payload TEXT)",
        )
        .unwrap();
        let id = registry::register_candidate(
            &conn,
            "nq-qxqy",
            "1.0.0",
            "src",
            "source.tar.gz",
            &binary.to_string_lossy(),
            &serde_json::to_string(&manifest).unwrap(),
            "test",
        )
        .unwrap();
        registry::activate(&conn, "nq-qxqy", id, "test").unwrap();
        let version = registry::get(&conn, id).unwrap().unwrap();
        Some((conn, version, dir))
    }

    fn manifest_file(conn: &rusqlite::Connection, id: i64) -> String {
        let row: String = conn
            .query_row(
                "SELECT manifest_json FROM model_versions WHERE id=?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        let manifest: ModelManifest = serde_json::from_str(&row).unwrap();
        manifest.weights.unwrap().file
    }

    #[test]
    fn install_writes_new_file_and_rollback_restores_previous() {
        let Some((conn, version, dir)) = fixture("swap") else {
            return; // 未部署时跳过
        };
        let candidate = dir.join("candidate.json");
        std::fs::copy(dir.join("weights.json"), &candidate).unwrap();

        let plan = install(&conn, &version, &candidate, 1_000, true).unwrap();
        assert_eq!(plan["changed"], false);
        assert!(!dir.join(plan["weights"]["file"].as_str().unwrap()).exists());

        let done = install(&conn, &version, &candidate, 2_000, false).unwrap();
        let file = done["weights"]["file"].as_str().unwrap().to_string();
        assert!(file.starts_with("weights-") && dir.join(&file).is_file());
        assert_eq!(manifest_file(&conn, version.id), file);
        assert_eq!(done["history"].as_array().unwrap().len(), 2);

        let version = registry::get(&conn, version.id).unwrap().unwrap();
        let back = rollback(&conn, &version, 3_000, false).unwrap();
        assert_eq!(back["weights"]["file"], "weights.json");
        assert_eq!(manifest_file(&conn, version.id), "weights.json");
        assert!(dir.join(&file).is_file(), "回滚后新文件仍留在历史里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_candidate_and_missing_history_are_rejected() {
        let Some((conn, version, dir)) = fixture("reject") else {
            return; // 未部署时跳过
        };
        let candidate = dir.join("bad.json");
        std::fs::write(&candidate, b"{\"format\":\"nope\"}").unwrap();
        let error = install(&conn, &version, &candidate, 1_000, false).unwrap_err();
        assert!(error.contains("候选权重非法"), "{error}");
        let error = rollback(&conn, &version, 1_000, false).unwrap_err();
        assert!(error.contains("没有可回滚"), "{error}");
        assert_eq!(manifest_file(&conn, version.id), "weights.json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
