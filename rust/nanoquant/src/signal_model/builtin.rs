//! 内置模型 bootstrap：部署后首次启动自动注册并激活 `data/models/nq-qxqy/1.0.0`。
//!
//! `scripts/update.sh` 会把 v1 源包、manifest 与可执行文件放到该目录；
//! 这里只做注册与激活，不参与构建。模型缺失时保持无 active，runtime 按 fail-closed 处理。

use std::path::Path;

use nanoquant_model_sdk::ModelManifest;
use rusqlite::params;

use crate::db::Db;
use crate::signal_model::registry;

pub fn ensure_builtin_active(db: &Db, data_dir: &Path) -> Result<(), String> {
    let version_dir = data_dir
        .join("models")
        .join(crate::signal_model::MODEL_NAME)
        .join(registry::BUILTIN_VERSION);
    let manifest_path = version_dir.join("manifest.json");
    let binary = version_dir.join("nq-signal-model");
    if !manifest_path.is_file() || !binary.is_file() {
        tracing::warn!(
            manifest = %manifest_path.display(),
            binary = %binary.display(),
            "内置信号模型文件缺失；引擎会 fail-closed，需重新运行 scripts/install.sh"
        );
        if let Ok(conn) = db.conn.lock() {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts, level, category, message, payload) \
                 VALUES(?1, 'warn', 'signal_model', '内置模型文件缺失', ?2)",
                params![
                    crate::now(),
                    serde_json::json!({
                        "manifest": manifest_path.display().to_string(),
                        "binary": binary.display().to_string(),
                    })
                    .to_string()
                ],
            );
        }
        return Ok(());
    }
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("读取内置模型 manifest 失败: {error}"))?;
    let manifest: ModelManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("内置模型 manifest 非法: {error}"))?;
    manifest
        .validate()
        .map_err(|error| format!("内置模型 manifest 校验失败: {error}"))?;
    let source = version_dir.join("source.tar.gz");
    let source_sha256 = if source.is_file() {
        use sha2::Digest;
        let bytes = std::fs::read(&source).map_err(|error| format!("读取源码包失败: {error}"))?;
        hex::encode(sha2::Sha256::digest(&bytes))
    } else {
        "builtin".to_string()
    };
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    if let Some((active, _)) = registry::active(&conn, crate::signal_model::MODEL_NAME)? {
        // 旧库内置基底版本的 manifest 可能仍停留在旧 SDK 协议号；部署更新已重建二进制，
        // 仅同步内置版本的 sdk_version，保留权重演进等其他字段。
        if active.version == registry::BUILTIN_VERSION {
            if let Ok(mut active_manifest) =
                serde_json::from_str::<ModelManifest>(&active.manifest_json)
            {
                if active_manifest.sdk_version != manifest.sdk_version {
                    active_manifest.sdk_version = manifest.sdk_version.clone();
                    if active_manifest.validate().is_ok() {
                        if let Ok(synced_text) = serde_json::to_string(&active_manifest) {
                            let _ = conn.execute(
                                "UPDATE model_versions SET manifest_json=?1 WHERE id=?2",
                                params![synced_text, active.id],
                            );
                        }
                    }
                }
            }
        }
        return Ok(());
    }
    let id = registry::register_candidate(
        &conn,
        crate::signal_model::MODEL_NAME,
        &manifest.version,
        &source_sha256,
        &source.to_string_lossy(),
        &binary.to_string_lossy(),
        &manifest_text,
        "builtin",
    )?;
    registry::activate(&conn, crate::signal_model::MODEL_NAME, id, "builtin")?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts, level, category, message, payload) \
         VALUES(?1, 'info', 'signal_model', '内置模型已自动激活', ?2)",
        params![
            crate::now(),
            serde_json::json!({
                "id": id,
                "version": manifest.version,
                "source_sha256": source_sha256,
            })
            .to_string()
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_builtin_files_is_a_noop() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        let db = Db {
            path: ":memory:".into(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        let dir = std::env::temp_dir().join(format!("nq-builtin-empty-{}", std::process::id()));
        ensure_builtin_active(&db, &dir).unwrap();
        let conn = db.conn.lock().unwrap();
        assert!(registry::active(&conn, "nq-qxqy").unwrap().is_none());
    }

    #[test]
    fn legacy_builtin_manifest_sdk_version_is_migrated() {
        let source_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../models/nq-qxqy/1.0.0/manifest.json");
        if !source_manifest.is_file() {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("nq-builtin-migrate-{}", std::process::id()));
        let version_dir = root.join("models").join("nq-qxqy").join("1.0.0");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::copy(&source_manifest, version_dir.join("manifest.json")).unwrap();
        let binary = version_dir.join("nq-signal-model");
        std::fs::write(&binary, b"").unwrap();
        let old_manifest = {
            let text = std::fs::read_to_string(&source_manifest).unwrap();
            let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
            value["sdk_version"] = serde_json::json!("1.1.0");
            value.to_string()
        };
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        let id = registry::register_candidate(
            &conn,
            "nq-qxqy",
            "1.0.0",
            "old-source",
            version_dir.join("source.tar.gz").to_string_lossy().as_ref(),
            binary.to_string_lossy().as_ref(),
            &old_manifest,
            "builtin",
        )
        .unwrap();
        registry::activate(&conn, "nq-qxqy", id, "builtin").unwrap();
        let db = Db {
            path: ":memory:".into(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        ensure_builtin_active(&db, &root).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let (active, _) = registry::active(&conn, "nq-qxqy").unwrap().unwrap();
            let manifest: ModelManifest =
                serde_json::from_str(&active.manifest_json).unwrap();
            assert_eq!(manifest.sdk_version, nanoquant_model_sdk::SDK_VERSION);
            assert_eq!(
                manifest.weights.map(|weights| weights.file),
                Some("weights.json".to_string())
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deployed_builtin_registers_and_activates() {
        // 部署目录里 manifest 与可执行文件齐全时，启动应自动注册并激活 1.0.0，且不重复注册。
        let deployed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/models/nq-qxqy/1.0.0/manifest.json");
        if !deployed.is_file() {
            return; // 未部署时跳过
        }
        let root = std::env::temp_dir().join(format!("nq-builtin-deployed-{}", std::process::id()));
        let version_dir = root.join("models").join("nq-qxqy").join("1.0.0");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::copy(&deployed, version_dir.join("manifest.json")).unwrap();
        let binary = version_dir.join("nq-signal-model");
        std::fs::write(&binary, b"").unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        let db = Db {
            path: ":memory:".into(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        ensure_builtin_active(&db, &root).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let (version, _) = registry::active(&conn, "nq-qxqy")
                .unwrap()
                .expect("部署后应已激活");
            assert_eq!(version.version, "1.0.0");
            assert_eq!(version.binary_path, binary.to_string_lossy());
            let manifest: ModelManifest = serde_json::from_str(&version.manifest_json).unwrap();
            assert_eq!(
                manifest.weights.as_ref().map(|weights| weights.file.as_str()),
                Some("weights.json")
            );
        }
        ensure_builtin_active(&db, &root).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(registry::list(&conn, Some("nq-qxqy")).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
