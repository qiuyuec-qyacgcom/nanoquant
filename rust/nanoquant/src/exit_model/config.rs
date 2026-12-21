//! NQ-Exit runtime configuration (`exit_model` settings group).

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitMode {
    Rules,
    Shadow,
    Model,
}

impl ExitMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "rules" => Some(Self::Rules),
            "shadow" => Some(Self::Shadow),
            "model" => Some(Self::Model),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Shadow => "shadow",
            Self::Model => "model",
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value
            .get("mode")
            .and_then(Value::as_str)
            .and_then(Self::parse)
            .unwrap_or(Self::Rules)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExitModelConfig {
    pub mode: ExitMode,
    pub version: String,
    pub reduce_fraction: f64,
    pub eval_hz: f64,
    pub seq_len: usize,
    pub interval: String,
    pub warmup_bars: usize,
    pub block_new_entries_on_unavailable: bool,
}

impl Default for ExitModelConfig {
    fn default() -> Self {
        Self {
            mode: ExitMode::Rules,
            version: "1.0.0".to_string(),
            reduce_fraction: 0.5,
            eval_hz: 1.0,
            seq_len: 120,
            interval: "1m".to_string(),
            warmup_bars: 120,
            block_new_entries_on_unavailable: true,
        }
    }
}

impl ExitModelConfig {
    pub fn from_value(value: &Value) -> Self {
        let defaults = Self::default();
        Self {
            mode: ExitMode::from_value(value),
            version: value["version"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(&defaults.version)
                .to_string(),
            reduce_fraction: value["reduce_fraction"]
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0 && *v < 1.0)
                .unwrap_or(defaults.reduce_fraction),
            eval_hz: value["eval_hz"]
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(defaults.eval_hz),
            seq_len: value["seq_len"]
                .as_u64()
                .map(|v| v as usize)
                .unwrap_or(defaults.seq_len),
            interval: value["interval"]
                .as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or(&defaults.interval)
                .to_string(),
            warmup_bars: value["warmup_bars"]
                .as_u64()
                .map(|v| v as usize)
                .unwrap_or(defaults.warmup_bars),
            block_new_entries_on_unavailable: value["block_new_entries_on_unavailable"]
                .as_bool()
                .unwrap_or(defaults.block_new_entries_on_unavailable),
        }
    }

    pub fn load(conn: &rusqlite::Connection) -> Self {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='exit_model'",
                [],
                |row| row.get(0),
            )
            .ok();
        let value = raw
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null);
        Self::from_value(&value)
    }

    pub fn is_model(&self) -> bool {
        self.mode == ExitMode::Model
    }

    pub fn is_shadow(&self) -> bool {
        self.mode == ExitMode::Shadow
    }

    pub fn eval_interval_ms(&self) -> i64 {
        ((1000.0 / self.eval_hz.max(0.01)).round() as i64).max(1)
    }
}

pub fn validate(value: &Value) -> Result<(), String> {
    if let Some(mode) = value.get("mode") {
        let mode = mode
            .as_str()
            .ok_or_else(|| "exit_model.mode 必须是字符串".to_string())?;
        if ExitMode::parse(mode).is_none() {
            return Err("exit_model.mode 只能是 rules / shadow / model".to_string());
        }
    }
    if let Some(version) = value.get("version") {
        if !version.is_string() || version.as_str().is_some_and(|v| v.trim().is_empty()) {
            return Err("exit_model.version 必须是非空字符串".to_string());
        }
    }
    if let Some(value) = value.get("reduce_fraction") {
        let ok = value
            .as_f64()
            .is_some_and(|v| v.is_finite() && v > 0.0 && v < 1.0);
        if !ok {
            return Err("exit_model.reduce_fraction 必须在 (0,1) 之间".to_string());
        }
    }
    if let Some(value) = value.get("seq_len") {
        if value.as_f64() != Some(120.0) {
            return Err("exit_model.seq_len 必须为 120（当前模型契约）".to_string());
        }
    }
    if let Some(value) = value.get("interval") {
        let interval = value
            .as_str()
            .ok_or_else(|| "exit_model.interval 必须是字符串".to_string())?;
        if !matches!(interval, "1m" | "5m" | "15m" | "1h") {
            return Err("exit_model.interval 只能是 1m/5m/15m/1h".to_string());
        }
    }
    if let Some(value) = value.get("warmup_bars") {
        let ok = value
            .as_f64()
            .is_some_and(|v| v.is_finite() && v.fract() == 0.0 && (120.0..=480.0).contains(&v));
        if !ok {
            return Err("exit_model.warmup_bars 必须在 120..=480".to_string());
        }
    }
    if let Some(value) = value.get("eval_hz") {
        let ok = value
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.1..=10.0).contains(&v));
        if !ok {
            return Err("exit_model.eval_hz 必须在 0.1..=10".to_string());
        }
    }
    if let Some(value) = value.get("block_new_entries_on_unavailable") {
        if !value.is_boolean() {
            return Err("exit_model.block_new_entries_on_unavailable 必须是布尔值".to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_parsing_and_defaults() {
        let cfg = ExitModelConfig::from_value(&json!({"mode": "model", "reduce_fraction": 0.25}));
        assert_eq!(cfg.mode, ExitMode::Model);
        assert_eq!(cfg.reduce_fraction, 0.25);
        assert!(cfg.is_model());
        assert_eq!(
            ExitModelConfig::from_value(&json!({})).mode,
            ExitMode::Rules
        );
        assert!(validate(&json!({"mode": "bogus"})).is_err());
        assert!(validate(&json!({"mode": "shadow", "reduce_fraction": 0.5})).is_ok());
        assert!(validate(&json!({"seq_len": 60})).is_err());
        assert!(validate(&json!({"interval": "3m"})).is_err());
        assert!(validate(&json!({"warmup_bars": 60})).is_err());
        assert!(validate(&json!({"eval_hz": 0.0})).is_err());
        assert!(validate(
            &json!({"seq_len": 120, "interval": "1m", "warmup_bars": 180, "eval_hz": 1.0})
        )
        .is_ok());
    }
}
