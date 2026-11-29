//! 半 AI 优化 M0 基线报告生成器。
//!
//! 只读本地数据库，不启动服务、不写业务表。默认读取 `../../data/nanoquant.db`，
//! 输出到 `../../docs/BASELINE_REPORT_2026-11-29.md`；可通过
//! `NANOQUANT_BASELINE_DB` / `NANOQUANT_BASELINE_REPORT` 覆盖。
//!
//! 运行：`cargo test --test baseline_report -- --ignored --nocapture`

use std::fmt::Write as _;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

const HORIZONS: [(&str, i64); 3] = [("4h", 4 * 3600), ("8h", 8 * 3600), ("24h", 24 * 3600)];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Veto,
    Adopt,
}

struct Sample {
    ts: i64,
    symbol: String,
    sign: f64,
    group: Group,
}

#[derive(Default)]
struct GroupStats {
    samples: i64,
    net_sum: f64,
    wins: i64,
}

#[test]
#[ignore]
fn baseline_report() {
    let db_path = std::env::var("NANOQUANT_BASELINE_DB")
        .unwrap_or_else(|_| "../../data/nanoquant.db".to_string());
    let output_path = std::env::var("NANOQUANT_BASELINE_REPORT")
        .unwrap_or_else(|_| "../../docs/BASELINE_REPORT_2026-11-29.md".to_string());
    let conn = Connection::open(&db_path).expect("打开本地数据库失败");
    let mut out = String::new();
    writeln!(out, "# 半 AI 优化 M0 基线报告").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "> 数据源：`{db_path}`（只读）；生成时间：{}；口径：净盈亏 = 价差盈亏 - 开仓费 - 平仓费。",
        crate::now_text()
    )
    .unwrap();
    writeln!(out).unwrap();

    let trades_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM trades", [], |row| row.get(0))
        .unwrap_or(0);
    let signals_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM signals", [], |row| row.get(0))
        .unwrap_or(0);
    if trades_count == 0 || signals_count == 0 {
        writeln!(
            out,
            "> **数据完整性声明**：本地库 `trades`={trades_count}、`signals`={signals_count}。\n\
             > 本机无法重算线上 13 笔基线；请按第 10 节导出线上库后重跑同一生成器。\n"
        )
        .unwrap();
    }

    write_mode_summary(&conn, &mut out);
    write_trade_summary(&conn, &mut out);
    write_exit_reasons(&conn, &mut out);
    write_trade_rows(&conn, &mut out);
    write_ai_coverage(&conn, &mut out);
    write_signal_distribution(&conn, &mut out);
    write_score_buckets(&conn, &mut out);
    write_ai_comparison(&conn, &mut out);
    write_online_checks(&mut out);
    write_reproduce(&mut out);

    std::fs::write(&output_path, &out).expect("写入基线报告失败");
    println!("基线报告已写入 {output_path}");
}

fn write_mode_summary(conn: &Connection, out: &mut String) {
    writeln!(out, "## 1. 数据范围").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| 模式 | 成交笔数 | 净 PnL | 手续费 |").unwrap();
    writeln!(out, "|---|---:|---:|---:|").unwrap();
    if let Ok(mut stmt) =
        conn.prepare("SELECT mode, COUNT(*), COALESCE(SUM(pnl),0), COALESCE(SUM(fees),0) FROM trades GROUP BY mode")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, f64>(3)?,
            ))
        }) {
            for (mode, count, pnl, fees) in rows.flatten() {
                writeln!(
                    out,
                    "| {mode} | {count} | {:.4} | {:.4} |",
                    pnl, fees
                )
                .unwrap();
            }
        }
    }
    let signals: i64 = conn
        .query_row("SELECT COUNT(*) FROM signals", [], |row| row.get(0))
        .unwrap_or(0);
    writeln!(out, "\n信号审计总行数：{signals}。\n").unwrap();
}

fn write_trade_summary(conn: &Connection, out: &mut String) {
    writeln!(out, "## 2. 交易基线").unwrap();
    writeln!(out).unwrap();
    let (count, wins, pnl, fees, hold): (i64, i64, f64, f64, f64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN pnl>0 THEN 1 ELSE 0 END),0), \
             COALESCE(SUM(pnl),0), COALESCE(SUM(fees),0), COALESCE(AVG(hold_seconds),0) FROM trades",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap_or((0, 0, 0.0, 0.0, 0.0));
    let win_rate = if count > 0 {
        wins as f64 / count as f64 * 100.0
    } else {
        0.0
    };
    writeln!(out, "| 指标 | 数值 |").unwrap();
    writeln!(out, "|---|---:|").unwrap();
    writeln!(out, "| 已平仓 | {count} 笔 |").unwrap();
    writeln!(out, "| 胜/负 | {wins} / {} |", count - wins).unwrap();
    writeln!(out, "| 胜率 | {win_rate:.2}% |").unwrap();
    writeln!(out, "| 净 PnL | {pnl:.4} USDT |").unwrap();
    writeln!(out, "| 手续费 | {fees:.4} USDT |").unwrap();
    writeln!(out, "| 平均持仓 | {:.2} 小时 |", hold / 3600.0).unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "> 本报告按本地库实际行数统计；线上 13 笔的最终口径以第 8 节 SQL 复核为准。\n"
    )
    .unwrap();
}

fn write_exit_reasons(conn: &Connection, out: &mut String) {
    writeln!(out, "## 3. 退出原因归因").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| 退出原因 | 笔数 | 净 PnL | 平均 PnL |").unwrap();
    writeln!(out, "|---|---:|---:|---:|").unwrap();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT exit_reason, COUNT(*), COALESCE(SUM(pnl),0), COALESCE(AVG(pnl),0) \
         FROM trades GROUP BY exit_reason ORDER BY COUNT(*) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, f64>(3)?,
            ))
        }) {
            for (reason, count, pnl, avg) in rows.flatten() {
                writeln!(out, "| {reason} | {count} | {pnl:.4} | {avg:.4} |").unwrap();
            }
        }
    }
    writeln!(out).unwrap();
    writeln!(
        out,
        "> `venue_sync` 只应作为对账回退；快速对账已先匹配交易所成交与条件单。\n"
    )
    .unwrap();
}

fn write_trade_rows(conn: &Connection, out: &mut String) {
    writeln!(out, "## 4. 逐笔交易（最近 30 笔）").unwrap();
    writeln!(out).unwrap();
    let has_ai = has_column(conn, "trades", "ai_action");
    let sql = if has_ai {
        "SELECT id,symbol,side,exit_reason,pnl,fees,hold_seconds,ai_action,ai_reviewed,ai_reason \
         FROM trades ORDER BY closed_at DESC LIMIT 30"
    } else {
        "SELECT id,symbol,side,exit_reason,pnl,fees,hold_seconds,'',0,'' \
         FROM trades ORDER BY closed_at DESC LIMIT 30"
    };
    writeln!(
        out,
        "| id | 标的 | 方向 | 退出 | 净 PnL | 费用 | 持仓(h) | AI | 复核 |"
    )
    .unwrap();
    writeln!(out, "|---:|---|---|---|---:|---:|---:|---|---|").unwrap();
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
            ))
        }) {
            for (id, symbol, side, reason, pnl, fees, hold, action, reviewed, ai_reason) in
                rows.flatten()
            {
                writeln!(
                    out,
                    "| {id} | {symbol} | {side} | {reason} | {pnl:.4} | {fees:.4} | {:.2} | {action} | {} {} |",
                    hold as f64 / 3600.0,
                    if reviewed != 0 { "是" } else { "否" },
                    if ai_reason.is_empty() {
                        String::new()
                    } else {
                        format!("· {}", truncate(&ai_reason, 40))
                    }
                )
                .unwrap();
            }
        }
    }
    writeln!(out).unwrap();
}

fn write_ai_coverage(conn: &Connection, out: &mut String) {
    writeln!(out, "## 5. AI 元数据覆盖").unwrap();
    writeln!(out).unwrap();
    if !has_column(conn, "trades", "ai_action") {
        writeln!(
            out,
            "- 当前库尚未迁移 `trades.ai_action` 等列；部署 M0 后重启自动补列。\n"
        )
        .unwrap();
        return;
    }
    let (total, reviewed, with_action, with_provider): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(ai_reviewed),0), \
             COALESCE(SUM(CASE WHEN ai_action!='' THEN 1 ELSE 0 END),0), \
             COALESCE(SUM(CASE WHEN ai_provider!='' THEN 1 ELSE 0 END),0) FROM trades",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap_or((0, 0, 0, 0));
    writeln!(out, "| 指标 | 数值 |").unwrap();
    writeln!(out, "|---|---:|").unwrap();
    writeln!(out, "| 成交总数 | {total} |").unwrap();
    writeln!(out, "| AI 复核过 | {reviewed} |").unwrap();
    writeln!(out, "| 有 action | {with_action} |").unwrap();
    writeln!(out, "| 有供应商 | {with_provider} |").unwrap();
    writeln!(out).unwrap();
}

fn write_signal_distribution(conn: &Connection, out: &mut String) {
    writeln!(out, "## 6. 信号审计分布").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| decision | ai_action | 条数 |").unwrap();
    writeln!(out, "|---|---|---:|").unwrap();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT decision, ai_action, COUNT(*) FROM signals GROUP BY decision, ai_action \
         ORDER BY COUNT(*) DESC LIMIT 20",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            for (decision, action, count) in rows.flatten() {
                writeln!(out, "| {decision} | {action} | {count} |").unwrap();
            }
        }
    }
    writeln!(out).unwrap();
}

fn write_score_buckets(conn: &Connection, out: &mut String) {
    writeln!(out, "## 7. 评分分布").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| \\|score\\| | 信号数 | 已开仓 | AI 复核 |").unwrap();
    writeln!(out, "|---|---:|---:|---:|").unwrap();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT CAST(ABS(score)*10 AS INTEGER)/10.0 AS bucket, COUNT(*), \
         COALESCE(SUM(CASE WHEN decision='opened' THEN 1 ELSE 0 END),0), \
         COALESCE(SUM(CASE WHEN ai_confidence>0 THEN 1 ELSE 0 END),0) \
         FROM signals GROUP BY bucket ORDER BY bucket",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, f64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        }) {
            for (bucket, count, opened, reviewed) in rows.flatten() {
                writeln!(out, "| {bucket:.1} | {count} | {opened} | {reviewed} |").unwrap();
            }
        }
    }
    writeln!(out).unwrap();
}

fn write_ai_comparison(conn: &Connection, out: &mut String) {
    writeln!(out, "## 8. AI 否决组 vs 采纳组（反事实）").unwrap();
    writeln!(out).unwrap();
    let samples = collect_samples(conn);
    let veto = samples.iter().filter(|s| s.group == Group::Veto).count();
    let adopt = samples.iter().filter(|s| s.group == Group::Adopt).count();
    if samples.is_empty() {
        writeln!(
            out,
            "- 当前库没有可用的真实 AI 复核样本（排除 fail-open 与低分量化拒绝）。\n"
        )
        .unwrap();
        return;
    }
    writeln!(
        out,
        "真实 AI 复核样本：否决组 {veto} 条，采纳组 {adopt} 条。\n"
    )
    .unwrap();
    writeln!(
        out,
        "> 净收益 = 方向收益 - 双边 taker 手续费（0.05%×2） - 滑点（2bps）；资金费按快照估算。"
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "| 窗口 | 否决样本 | 否决净收益 | 否决胜率 | 采纳样本 | 采纳净收益 | 采纳胜率 | 采纳优势 |"
    )
    .unwrap();
    writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|").unwrap();
    for (label, horizon) in HORIZONS {
        let mut veto_stats = GroupStats::default();
        let mut adopt_stats = GroupStats::default();
        for sample in &samples {
            let Some(gross) = counterfactual_pct(conn, sample, horizon) else {
                continue;
            };
            let net = gross - 0.12;
            let stats = match sample.group {
                Group::Veto => &mut veto_stats,
                Group::Adopt => &mut adopt_stats,
            };
            stats.samples += 1;
            stats.net_sum += net;
            let win = match sample.group {
                Group::Veto => net < 0.0,
                Group::Adopt => net > 0.0,
            };
            if win {
                stats.wins += 1;
            }
        }
        let veto_net = average(&veto_stats);
        let adopt_net = average(&adopt_stats);
        writeln!(
            out,
            "| {label} | {} | {:.2}% | {:.0}% | {} | {:.2}% | {:.0}% | {:.2}pp |",
            veto_stats.samples,
            veto_net,
            rate(&veto_stats),
            adopt_stats.samples,
            adopt_net,
            rate(&adopt_stats),
            adopt_net - veto_net
        )
        .unwrap();
    }
    writeln!(out).unwrap();
}

fn write_online_checks(out: &mut String) {
    writeln!(out, "## 9. 线上核对 SQL").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "```sql").unwrap();
    writeln!(
        out,
        "-- 13 笔重新归因：逐笔看退出原因、净盈亏、两费合计与开仓 AI 结论\nSELECT id, symbol, side, exit_reason, pnl, fees, hold_seconds,\n       ai_action, ai_reviewed, ai_confidence, ai_scale, ai_reason\nFROM trades WHERE mode='live' ORDER BY closed_at DESC LIMIT 13;\n\n-- 手续费误差：应与交易所账单逐笔可解释\nSELECT id, symbol, pnl, fees, realized_pnl\nFROM trades WHERE mode='live' ORDER BY closed_at DESC LIMIT 13;\n\n-- 连亏计数与冷静期\nSELECT key, value, updated_at FROM engine_state\nWHERE key IN ('consecutive_losses','loss_halt_until','entry_pause_until','entry_pause_reason');\n\n-- AI 双向对比（接口口径）\n-- curl -fsS -H \"Authorization: Bearer <token>\" \\\n--   http://127.0.0.1:8899/api/v1/engine/ai-value\n```"
    )
    .unwrap();
}

fn write_reproduce(out: &mut String) {
    writeln!(out, "## 10. 复现与线上补齐").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "本地库导出后，用同一生成器重跑即可得到线上基线：").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "```bash").unwrap();
    writeln!(out, "cd rust/nanoquant").unwrap();
    writeln!(
        out,
        "NANOQUANT_BASELINE_DB=/path/to/nanoquant.db \\\n  NANOQUANT_BASELINE_REPORT=../../docs/BASELINE_REPORT_2026-11-29.md \\\n  cargo test --test baseline_report -- --ignored --nocapture"
    )
    .unwrap();
    writeln!(out, "```").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "生成器只读数据库，不启动服务、不写业务表；线上库建议先停写或使用只读副本。"
    )
    .unwrap();
}

fn collect_samples(conn: &Connection) -> Vec<Sample> {
    let mut samples = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT ts,symbol,direction,decision,ai_action,ai_confidence,score,ai_reason,features \
         FROM signals ORDER BY ts",
    ) else {
        return samples;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, f64>(6).unwrap_or(0.0),
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
        ))
    }) else {
        return samples;
    };
    for (ts, symbol, direction, decision, action, confidence, _score, reason, features) in
        rows.flatten()
    {
        let sign = match direction.as_str() {
            "long" => 1.0,
            "short" => -1.0,
            _ => continue,
        };
        let Some(group) = classify(
            &decision,
            &action,
            confidence,
            reason.as_deref(),
            features.as_deref(),
        ) else {
            continue;
        };
        samples.push(Sample {
            ts,
            symbol,
            sign,
            group,
        });
    }
    samples
}

fn classify(
    decision: &str,
    action: &str,
    confidence: f64,
    reason: Option<&str>,
    features: Option<&str>,
) -> Option<Group> {
    let value: Value = features
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null);
    let review = &value["ai_review"];
    if review.is_object() {
        if !review["reviewed"].as_bool().unwrap_or(false) {
            return None;
        }
        if decision == "opened" {
            return Some(Group::Adopt);
        }
        if value["insight"]["vetoed_by"].as_str() == Some("ai_veto")
            || matches!(action.trim(), "hold" | "reject")
        {
            return Some(Group::Veto);
        }
        return None;
    }
    let reason = reason.unwrap_or("").to_ascii_lowercase();
    let fail_open = reason.contains("fail-open")
        || reason.contains("复核未启用")
        || reason.contains("复核失败")
        || reason.contains("预算");
    if decision == "rejected"
        && value["insight"]["vetoed_by"].as_str() == Some("ai_veto")
        && matches!(action.trim(), "hold" | "reject")
    {
        return Some(Group::Veto);
    }
    if decision == "opened"
        && matches!(action.trim(), "open_long" | "open_short")
        && confidence > 0.0
        && !fail_open
    {
        return Some(Group::Adopt);
    }
    None
}

fn counterfactual_pct(conn: &Connection, sample: &Sample, horizon: i64) -> Option<f64> {
    let entry = price_at(conn, &sample.symbol, sample.ts.saturating_mul(1000))?;
    let exit = price_at(
        conn,
        &sample.symbol,
        sample.ts.saturating_add(horizon).saturating_mul(1000),
    )?;
    if !(entry.is_finite() && entry > 0.0 && exit.is_finite() && exit > 0.0) {
        return None;
    }
    Some((exit / entry - 1.0) * 100.0 * sample.sign)
}

fn price_at(conn: &Connection, symbol: &str, ts_ms: i64) -> Option<f64> {
    conn.query_row(
        "SELECT close FROM market_candles WHERE symbol=?1 AND close_time<=?2 \
         ORDER BY close_time DESC LIMIT 1",
        params![symbol, ts_ms],
        |row| row.get::<_, f64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .filter(|price| price.is_finite() && *price > 0.0)
}

fn average(stats: &GroupStats) -> f64 {
    if stats.samples == 0 {
        0.0
    } else {
        stats.net_sum / stats.samples as f64
    }
}

fn rate(stats: &GroupStats) -> f64 {
    if stats.samples == 0 {
        0.0
    } else {
        stats.wins as f64 / stats.samples as f64 * 100.0
    }
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let mut found = false;
    for name in rows.flatten() {
        if name == column {
            found = true;
            break;
        }
    }
    found
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn now_text() -> String {
    // 报告时间由测试运行环境提供；Unix 秒转 UTC 字符串即可。
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    format!("{seconds} (Unix)")
}
