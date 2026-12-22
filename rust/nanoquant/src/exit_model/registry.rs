//! Exit model manifest / registry validation.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExitThresholds {
    pub hold: f32,
    pub reduce: f32,
    pub reduce_fraction: f32,
}

impl Default for ExitThresholds {
    fn default() -> Self {
        Self {
            hold: 0.5,
            reduce: 0.5,
            reduce_fraction: 0.5,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UtilityCalibration {
    pub margin_mean: f32,
    pub margin_std: f32,
    pub a: f32,
    pub b: f32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExitManifest {
    pub version: String,
    #[serde(default)]
    pub model_type: String,
    pub feature_schema_hash: String,
    pub label_spec_hash: String,
    pub seq_len: usize,
    pub channels: usize,
    pub weights_file: String,
    pub weights_sha256: String,
    #[serde(default)]
    pub thresholds: ExitThresholds,
    #[serde(default)]
    pub calibration: Option<UtilityCalibration>,
    #[serde(default)]
    pub approved: bool,
}

#[derive(Debug, Clone)]
pub struct ExitRegistry {
    root: PathBuf,
}

impl ExitRegistry {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn model_dir(&self, version: &str) -> PathBuf {
        self.root.join(version)
    }

    pub fn load_manifest(&self, version: &str) -> Result<ExitManifest, String> {
        let path = self.model_dir(version).join("manifest.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("读取 manifest 失败 {}: {error}", path.display()))?;
        serde_json::from_str(&text).map_err(|error| format!("manifest 解析失败: {error}"))
    }

    /// Validate manifest fields and hashes against files in the version directory.
    pub fn verify(&self, version: &str) -> Result<VerifiedExitModel, String> {
        let dir = self.model_dir(version);
        let manifest = self.load_manifest(version)?;
        if manifest.version != version {
            return Err(format!(
                "manifest 版本不一致: 目录 {version} / 文件 {}",
                manifest.version
            ));
        }
        let schema_path = dir.join("feature_schema.json");
        // manifest 哈希按 LF 规范文本计算：部署副本的换行差异（CRLF/LF）不影响校验。
        let schema_text = std::fs::read_to_string(&schema_path)
            .map_err(|error| format!("读取 feature_schema 失败: {error}"))?;
        let schema_hash = sha256_bytes(schema_text.replace("\r\n", "\n").as_bytes());
        if schema_hash != manifest.feature_schema_hash {
            return Err(format!(
                "feature_schema_hash 不一致: manifest {} / file {schema_hash}",
                manifest.feature_schema_hash
            ));
        }
        let weights_path = dir.join(&manifest.weights_file);
        let weights_hash = sha256_file(&weights_path)?;
        if weights_hash != manifest.weights_sha256 {
            return Err(format!(
                "weights_sha256 不一致: manifest {} / file {weights_hash}",
                manifest.weights_sha256
            ));
        }
        let weights_text = std::fs::read_to_string(&weights_path)
            .map_err(|error| format!("读取权重失败 {}: {error}", weights_path.display()))?;
        Ok(VerifiedExitModel {
            manifest,
            weights_text,
            dir,
        })
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedExitModel {
    pub manifest: ExitManifest,
    pub weights_text: String,
    pub dir: PathBuf,
}

impl VerifiedExitModel {
    pub fn weights_path(&self) -> PathBuf {
        self.dir.join(&self.manifest.weights_file)
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("读取文件失败 {}: {error}", path.display()))?;
    Ok(sha256_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_exit_artifacts_match_manifest_hashes() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../models/nq-exit/1.0.0/artifacts");
        let manifest: ExitManifest =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        let lf_hash = |name: &str| {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            sha256_bytes(text.replace("\r\n", "\n").as_bytes())
        };
        assert_eq!(lf_hash("feature_schema.json"), manifest.feature_schema_hash);
        assert_eq!(lf_hash("label_spec.json"), manifest.label_spec_hash);
        assert_eq!(
            sha256_file(&dir.join("weights.json")).unwrap(),
            manifest.weights_sha256
        );
    }

    #[test]
    fn registry_verifies_hashes_and_rejects_mismatch() {
        let base = std::env::temp_dir().join(format!("nq-exit-reg-{}", std::process::id()));
        let dir = base.join("1.0.0");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dir).unwrap();
        let schema = b"{\"schema\":1}";
        let weights = b"{\"w\":[1,2,3]}";
        std::fs::write(dir.join("feature_schema.json"), schema).unwrap();
        std::fs::write(dir.join("weights.json"), weights).unwrap();
        let manifest = ExitManifest {
            version: "1.0.0".into(),
            model_type: String::new(),
            feature_schema_hash: sha256_bytes(schema),
            label_spec_hash: "x".into(),
            seq_len: 120,
            channels: 36,
            weights_file: "weights.json".into(),
            weights_sha256: sha256_bytes(weights),
            thresholds: ExitThresholds::default(),
            calibration: None,
            approved: false,
        };
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let registry = ExitRegistry::new(&base);
        assert!(registry.verify("1.0.0").is_ok());
        std::fs::write(dir.join("weights.json"), b"tampered").unwrap();
        assert!(registry.verify("1.0.0").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
