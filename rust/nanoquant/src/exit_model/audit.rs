//! Persistence for `exit_model_decisions` audit table.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct ExitDecisionRecord {
    pub decision_id: String,
    pub ts_ms: i64,
    pub mode: String,
    pub position_id: i64,
    pub symbol: String,
    pub side: String,
    pub model_version: String,
    pub feature_schema_hash: String,
    pub price: f64,
    pub qty: f64,
    pub r_multiple: f64,
    pub p_hold: f32,
    pub p_reduce: f32,
    pub p_close: f32,
    pub expected_return_bps: Value,
    pub return_q10: f64,
    pub return_q50: f64,
    pub return_q90: f64,
    pub mae_q90: f32,
    pub tail_risk: f32,
    pub adverse_hazard_30: f32,
    pub adverse_hazard_60: f32,
    pub consensus: f32,
    pub dispersion: f32,
    pub expert_weights: Value,
    pub meta_confidence: f32,
    pub action: String,
    pub reduce_fraction: f64,
    pub thresholds_json: Value,
    pub inputs_hash: String,
    pub inputs_json: String,
    pub latency_ms: f64,
}

impl ExitDecisionRecord {
    pub fn new(
        decision_id: impl Into<String>,
        ts_ms: i64,
        mode: impl Into<String>,
        position_id: i64,
        symbol: impl Into<String>,
        side: impl Into<String>,
        model_version: impl Into<String>,
        feature_schema_hash: impl Into<String>,
    ) -> Self {
        Self {
            decision_id: decision_id.into(),
            ts_ms,
            mode: mode.into(),
            position_id,
            symbol: symbol.into(),
            side: side.into(),
            model_version: model_version.into(),
            feature_schema_hash: feature_schema_hash.into(),
            price: 0.0,
            qty: 0.0,
            r_multiple: 0.0,
            p_hold: 0.0,
            p_reduce: 0.0,
            p_close: 0.0,
            expected_return_bps: serde_json::json!({}),
            return_q10: 0.0,
            return_q50: 0.0,
            return_q90: 0.0,
            mae_q90: 0.0,
            tail_risk: 0.0,
            adverse_hazard_30: 0.0,
            adverse_hazard_60: 0.0,
            consensus: 0.0,
            dispersion: 0.0,
            expert_weights: serde_json::json!({}),
            meta_confidence: 0.0,
            action: "hold".into(),
            reduce_fraction: 0.0,
            thresholds_json: serde_json::json!({}),
            inputs_hash: String::new(),
            inputs_json: String::new(),
            latency_ms: 0.0,
        }
    }
}

pub fn insert_decision(conn: &Connection, r: &ExitDecisionRecord) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO exit_model_decisions(\
         decision_id, ts_ms, mode, position_id, symbol, side, model_version, feature_schema_hash, \
         price, qty, r_multiple, p_hold, p_reduce, p_close, expected_return_bps, \
         return_q10, return_q50, return_q90, mae_q90, tail_risk, adverse_hazard_30, adverse_hazard_60, \
         consensus, dispersion, expert_weights, meta_confidence, action, reduce_fraction, \
         thresholds_json, inputs_hash, inputs_json, latency_ms, execution_status, order_id, error) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,\
                ?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,'recorded','','')",
        params![
            r.decision_id,
            r.ts_ms,
            r.mode,
            r.position_id,
            r.symbol,
            r.side,
            r.model_version,
            r.feature_schema_hash,
            r.price,
            r.qty,
            r.r_multiple,
            r.p_hold as f64,
            r.p_reduce as f64,
            r.p_close as f64,
            r.expected_return_bps.to_string(),
            r.return_q10,
            r.return_q50,
            r.return_q90,
            r.mae_q90 as f64,
            r.tail_risk as f64,
            r.adverse_hazard_30 as f64,
            r.adverse_hazard_60 as f64,
            r.consensus as f64,
            r.dispersion as f64,
            r.expert_weights.to_string(),
            r.meta_confidence as f64,
            r.action,
            r.reduce_fraction,
            r.thresholds_json.to_string(),
            r.inputs_hash,
            r.inputs_json,
            r.latency_ms,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

pub fn update_execution(
    conn: &Connection,
    decision_id: &str,
    status: &str,
    order_id: &str,
    error: &str,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE exit_model_decisions SET execution_status=?1, order_id=?2, error=?3 \
         WHERE decision_id=?4",
        params![status, order_id, error, decision_id],
    )
    .map_err(|e| e.to_string())
}

/// Reject duplicate / stale decisions: returns true when the decision_id was not seen before
/// and the position is still open with qty > 0.
pub fn decision_is_executable(
    conn: &Connection,
    decision_id: &str,
    position_id: i64,
) -> Result<bool, String> {
    let seen: Option<i64> = conn
        .query_row(
            "SELECT id FROM exit_model_decisions WHERE decision_id=?1",
            [decision_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if seen.is_some() {
        return Ok(false);
    }
    let qty: Option<f64> = conn
        .query_row(
            "SELECT qty FROM positions WHERE id=?1 AND status='open'",
            [position_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(qty.is_some_and(|q| q.is_finite() && q > 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        conn
    }

    #[test]
    fn audit_roundtrip_and_idempotency() {
        let conn = mem();
        conn.execute(
            "INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id) \
             VALUES(1,'BTCUSDT','long',2.0,100,100,0,0,1,0,0,0,0,0,0,0,'',0,0,'',0,0,0,0,'demo','open',0)",
            [],
        )
        .unwrap();
        let mut rec = ExitDecisionRecord::new(
            "dec-1",
            1000,
            "demo",
            1,
            "BTCUSDT",
            "long",
            "1.0.0",
            "hash",
        );
        rec.action = "reduce".into();
        rec.reduce_fraction = 0.5;
        let id = insert_decision(&conn, &rec).unwrap();
        assert!(id > 0);
        assert!(!decision_is_executable(&conn, "dec-1", 1).unwrap());
        assert!(decision_is_executable(&conn, "dec-2", 1).unwrap());
        update_execution(&conn, "dec-1", "filled", "ord-1", "").unwrap();
        let (status, order): (String, String) = conn
            .query_row(
                "SELECT execution_status, order_id FROM exit_model_decisions WHERE decision_id='dec-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), order.as_str()), ("filled", "ord-1"));
    }
}
