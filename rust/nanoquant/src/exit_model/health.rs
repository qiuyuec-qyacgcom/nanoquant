//! Exit health checks: freshness, latency, error rate, coverage.

use serde_json::{json, Value};

#[derive(Debug, Clone, Default)]
pub struct ExitHealth {
    pub model_loaded: bool,
    pub schema_ok: bool,
    pub last_market_ts_ms: i64,
    pub last_latency_ms: f64,
    pub consecutive_errors: u32,
    pub decisions: u64,
    pub errors: u64,
    pub open_positions: usize,
    pub monitored_positions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthLevel {
    Ok,
    Warn,
    Error,
}

impl HealthLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

pub const DEFAULT_STALE_MS: i64 = 90_000;
pub const DEFAULT_LATENCY_BUDGET_MS: f64 = 10.0;

impl ExitHealth {
    pub fn level(&self, now_ms: i64, stale_ms: i64, latency_budget_ms: f64) -> HealthLevel {
        if !self.model_loaded || !self.schema_ok {
            return HealthLevel::Error;
        }
        if self.consecutive_errors >= 5 {
            return HealthLevel::Error;
        }
        // 行情新鲜度只在有持仓需要盯盘时才有意义：无持仓待机（tick 尚未产生
        // 行情时间戳，或上次盯盘早已结束）是正常状态，不算数据过期；
        // 否则重启后没有持仓时会一直误报 error。
        if self.open_positions > 0
            && (self.last_market_ts_ms <= 0
                || now_ms.saturating_sub(self.last_market_ts_ms) > stale_ms)
        {
            return HealthLevel::Error;
        }
        if self.last_latency_ms > latency_budget_ms * 5.0 {
            return HealthLevel::Error;
        }
        if self.last_latency_ms > latency_budget_ms
            || self.consecutive_errors > 0
            || (self.open_positions > 0 && self.monitored_positions < self.open_positions)
        {
            return HealthLevel::Warn;
        }
        HealthLevel::Ok
    }

    pub fn to_json(&self, now_ms: i64, stale_ms: i64, latency_budget_ms: f64) -> Value {
        json!({
            "level": self.level(now_ms, stale_ms, latency_budget_ms).as_str(),
            "model_loaded": self.model_loaded,
            "schema_ok": self.schema_ok,
            "data_age_ms": if self.last_market_ts_ms <= 0 {
                Value::Null
            } else {
                json!(now_ms.saturating_sub(self.last_market_ts_ms))
            },
            "last_latency_ms": self.last_latency_ms,
            "consecutive_errors": self.consecutive_errors,
            "decisions": self.decisions,
            "errors": self.errors,
            "open_positions": self.open_positions,
            "monitored_positions": self.monitored_positions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_levels_cover_failure_modes() {
        let now = 1_000_000;
        let mut h = ExitHealth {
            model_loaded: true,
            schema_ok: true,
            last_market_ts_ms: now - 1000,
            last_latency_ms: 2.0,
            ..Default::default()
        };
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Ok
        );
        h.last_market_ts_ms = now - 200_000;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Ok
        );
        h.open_positions = 1;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Error
        );
        // 无持仓待机：行情时间戳缺失/过期都不算错误
        h.open_positions = 0;
        h.last_market_ts_ms = 0;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Ok
        );
        h.open_positions = 1;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Error
        );
        h.last_market_ts_ms = now;
        h.last_latency_ms = 50.0;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Warn
        );
        h.schema_ok = false;
        assert_eq!(
            h.level(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS),
            HealthLevel::Error
        );
    }

    #[test]
    fn data_age_is_null_without_market_ts() {
        let now = 1_000_000;
        let h = ExitHealth {
            model_loaded: true,
            schema_ok: true,
            ..Default::default()
        };
        let value = h.to_json(now, DEFAULT_STALE_MS, DEFAULT_LATENCY_BUDGET_MS);
        assert_eq!(value["level"], "ok");
        assert!(value["data_age_ms"].is_null());
    }
}
