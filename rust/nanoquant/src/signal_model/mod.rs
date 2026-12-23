//! NQ-Godkiller 信号模型子系统。
//!
//! 宿主的模型资产发现、内置版本注册、健康检查与版本注册表都挂在这个模块下；
//! 模型可复用的公共契约在独立 crate `nanoquant-model-sdk`，具体推理与策略实现
//! 在 `nq-godkiller` crate。

use std::path::{Path, PathBuf};

/// 当前信号模型名称（版本注册、内置激活与准入检查共用）。
pub const MODEL_NAME: &str = nq_godkiller::MODEL_NAME;
/// 当前随仓库发布的默认模型版本。
pub const MODEL_VERSION: &str = nq_godkiller::MODEL_VERSION;

pub mod policy;
pub mod registry;
pub mod universe;

/// NQ-Godkiller 模型目录（包含 `manifest.json`、`strategies/` 与 `model/`）。
///
/// 查找顺序：显式环境变量 → 数据目录安装副本 → 仓库源码路径。
/// 运维可通过 `NQ_GODKILLER_MODEL_DIR` 指定自定义部署目录。
pub fn model_dir_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(path) = std::env::var("NQ_GODKILLER_MODEL_DIR") {
        out.push(PathBuf::from(path));
    }
    if let Ok(path) = std::env::var("NQ_GODKILLER_STRATEGIES") {
        let path = PathBuf::from(path);
        if let Some(parent) = path.parent() {
            out.push(parent.to_path_buf());
        }
    }
    if let Ok(data_dir) = std::env::var("NANOQUANT_DATA_DIR") {
        out.push(
            PathBuf::from(data_dir)
                .join("models")
                .join(MODEL_NAME)
                .join(MODEL_VERSION),
        );
    }
    let relative = [
        PathBuf::from("data/models")
            .join(MODEL_NAME)
            .join(MODEL_VERSION),
        PathBuf::from("rust/models")
            .join(MODEL_NAME)
            .join(MODEL_VERSION),
        PathBuf::from("../models")
            .join(MODEL_NAME)
            .join(MODEL_VERSION),
        PathBuf::from("models").join(MODEL_NAME).join(MODEL_VERSION),
    ];
    out.extend(relative);
    if let Ok(exe) = std::env::current_exe() {
        // 兼容 `rust/nanoquant/target/<profile>/nanoquant` 直接从源码树运行。
        for ancestor in exe.ancestors().skip(1).take(6) {
            let candidate = ancestor
                .join("rust/models")
                .join(MODEL_NAME)
                .join(MODEL_VERSION);
            out.push(candidate);
            let candidate = ancestor.join("models").join(MODEL_NAME).join(MODEL_VERSION);
            out.push(candidate);
        }
    }
    out
}

/// NQ-Godkiller 运行时量化闸门：从激活模型目录的 manifest.json `parameters` 读取
/// （min_confidence / min_analysis_coverage），策略即数据的一部分；
/// 目录缺失或 manifest 损坏时回退模型 crate 内置默认。
pub fn engine_config() -> nq_godkiller::EngineConfig {
    model_dir()
        .map(|dir| nq_godkiller::EngineConfig::from_manifest_file(&dir.join("manifest.json")))
        .unwrap_or_default()
}

/// 首个存在 `strategies/` 的模型目录。
pub fn model_dir() -> Option<PathBuf> {
    model_dir_candidates()
        .into_iter()
        .find(|dir| dir.join("strategies").is_dir())
}

/// 策略 JSON 根目录；显式 `NQ_GODKILLER_STRATEGIES` 优先。
pub fn strategy_root() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("NQ_GODKILLER_STRATEGIES") {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    model_dir()
        .map(|dir| dir.join("strategies"))
        .filter(|path| path.is_dir())
}

/// 神经模型权重路径：显式 `NQ_GODKILLER_NEURAL_MODEL` 优先，否则取模型目录内默认权重。
pub fn neural_model_path(model_dir: &Path) -> PathBuf {
    if let Ok(path) = std::env::var("NQ_GODKILLER_NEURAL_MODEL") {
        return PathBuf::from(path);
    }
    model_dir.join("model").join("nq_godkiller_sor.json")
}

/// 信号模型制品的入场过滤（SOR）：RSI 下限、8 根收益下限、EMA 差下限。
/// 读取制品 \`filter\` 字段；缺失或读取失败返回 None，调用方回退生产基线值。
pub fn neural_entry_filter() -> Option<(f64, f64, f64)> {
    let dir = model_dir()?;
    let text = std::fs::read_to_string(neural_model_path(&dir)).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let filter = value.get("filter")?;
    let rsi = filter.get("1h_rsi_min")?.as_f64()?;
    let ret8 = filter.get("1h_ret8_min")?.as_f64()?;
    let gap = filter.get("1h_ema_gap_min")?.as_f64()?;
    Some((rsi, ret8, gap))
}

/// 神经制品内建温度（主, 可选 secondary）；读取失败返回 (None, None)。
pub fn neural_artifact_temps() -> (Option<f64>, Option<f64>) {
    let Some(dir) = model_dir() else {
        return (None, None);
    };
    let Ok(text) = std::fs::read_to_string(neural_model_path(&dir)) else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, None);
    };
    let primary = value.get("temperature").and_then(|v| v.as_f64());
    let secondary = value
        .get("secondary")
        .and_then(|s| s.get("temperature"))
        .and_then(|v| v.as_f64());
    (primary, secondary)
}

/// 当前模型版本号：优先读取安装目录的 `manifest.json`，缺失时回退默认版本。
pub fn installed_version(model_dir: &Path) -> String {
    std::fs::read_to_string(model_dir.join("manifest.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .filter(|version| !version.trim().is_empty())
        .unwrap_or_else(|| MODEL_VERSION.to_string())
}

/// 当前启用但尚未完成真实历史数据验证的策略代码（带 unvalidated/category 标签）。
pub fn unvalidated_strategies() -> Vec<String> {
    let Some(root) = strategy_root() else {
        return Vec::new();
    };
    let Ok(registry) = nq_godkiller::StrategyRegistry::load(&root) else {
        return Vec::new();
    };
    registry
        .enabled()
        .filter(|strategy| {
            strategy
                .tags
                .iter()
                .any(|tag| tag == "unvalidated" || tag == "category")
        })
        .map(|strategy| strategy.code.clone())
        .collect()
}

/// 策略加载与核心资产自检；失败原因可直接用于准入检查与状态展示。
pub fn probe_install() -> Result<String, String> {
    let dir = model_dir().ok_or_else(|| {
        format!(
            "未找到 NQ-Godkiller 模型目录（候选: {}）",
            model_dir_candidates()
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let root = strategy_root().ok_or_else(|| "缺少 NQ-Godkiller strategies 目录".to_string())?;
    let registry = nq_godkiller::StrategyRegistry::load(&root)
        .map_err(|error| format!("NQ-Godkiller 策略加载失败: {error}"))?;
    if registry.enabled().next().is_none() {
        return Err("NQ-Godkiller 没有启用中的策略".to_string());
    }
    let unvalidated = unvalidated_strategies();
    let version = installed_version(&dir);
    let neural = neural_model_path(&dir);
    let neural_desc = if neural.is_file() {
        match nq_godkiller::NeuralModel::from_file(&neural) {
            Ok(_) => format!("，神经模型已加载({})", neural.display()),
            Err(error) => format!("，神经模型无效({error})，将仅使用策略模型"),
        }
    } else {
        "，未安装神经模型（仅使用策略模型）".to_string()
    };
    let validation_desc = if unvalidated.is_empty() {
        String::new()
    } else {
        format!("；待真实数据验证策略: {}", unvalidated.join(","))
    };
    Ok(format!(
        "已激活 {} {}，启用策略 {} 条{}{}",
        MODEL_NAME,
        version,
        registry.enabled().count(),
        neural_desc,
        validation_desc
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// 首次启动时登记并激活内置 NQ-Godkiller 版本；已有 active 版本时幂等跳过。
///
/// 这样引擎准入检查与信号审计窗口都能找到模型的激活起点，同时不覆盖
/// 运营手动登记的其它版本。
pub fn ensure_builtin_active(conn: &rusqlite::Connection) -> Result<(), String> {
    if registry::active(conn, MODEL_NAME)?.is_some() {
        return Ok(());
    }
    let dir = model_dir().ok_or_else(|| "未找到 NQ-Godkiller 模型目录".to_string())?;
    let manifest_path = dir.join("manifest.json");
    let manifest_json =
        std::fs::read_to_string(&manifest_path).unwrap_or_else(|_| "{}".to_string());
    let version = installed_version(&dir);
    let source_sha256 = sha256_hex(manifest_json.as_bytes());
    let source_path = dir.to_string_lossy().to_string();
    let id = registry::register_candidate(
        conn,
        MODEL_NAME,
        &version,
        &source_sha256,
        &source_path,
        "builtin",
        &manifest_json,
        "builtin",
    )?;
    registry::activate(conn, MODEL_NAME, id, "builtin")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_godkiller_is_registered_and_probeable() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE engine_events(ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);",
        )
        .unwrap();
        ensure_builtin_active(&conn).unwrap();
        let (version, _) = registry::active(&conn, MODEL_NAME).unwrap().unwrap();
        assert_eq!(version.model_name, MODEL_NAME);
        assert_eq!(version.version, MODEL_VERSION);
        assert!(probe_install().unwrap().contains(MODEL_NAME));
        ensure_builtin_active(&conn).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM model_active", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "重复启动不得插入重复 active 指针");
    }
}
