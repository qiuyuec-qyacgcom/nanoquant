//! GA 定时任务：按固定 24 小时周期在进程内运行离线遗传算法调参。
//!
//! 复用 `ai_tuning.ga_enabled` 作为唯一开关：关闭时静默跳过，不写候选。
//! 结果只落 `source='ga'` 候选，由证据门决定能否激活，与交易引擎完全解耦。
//! 周期与启动延迟写死在代码里，不新增配置项。

use std::time::Duration;

use tokio::sync::watch;

use crate::db::Db;

/// 启动后先等 10 分钟：等服务把行情与历史数据接管完毕，避免启动瞬间抢占历史接口。
const STARTUP_DELAY_SEC: u64 = 600;
/// 固定 24 小时一轮。
const INTERVAL_SEC: u64 = 86_400;

// 保持显式 Future 签名：调用方直接把返回值交给 tokio::spawn，行为等价于 async fn。
#[allow(clippy::manual_async_fn)]
pub(crate) fn spawn_ga_task(
    db: Db,
    mut stop: watch::Receiver<bool>,
) -> impl std::future::Future<Output = ()> {
    async move {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(STARTUP_DELAY_SEC)) => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
        }
        loop {
            if *stop.borrow() {
                break;
            }
            // 重启后若刚跑过，先补足剩余间隔，避免每次重启都重复消耗历史接口。
            let wait = seconds_until_due(&db);
            if wait > 0 {
                if !sleep_or_stop(&mut stop, wait).await {
                    break;
                }
                continue;
            }
            let path = db.path.clone();
            // GA 内部会自建异步运行时并阻塞当前线程，放在阻塞线程池里跑。
            let outcome =
                tokio::task::spawn_blocking(move || crate::cli::run_ga_scheduled(&path)).await;
            log_outcome(outcome);
            if !sleep_or_stop(&mut stop, INTERVAL_SEC).await {
                break;
            }
        }
    }
}

/// 距离下一次 GA 还需等待的秒数；从未跑过或已过周期返回 0。
fn seconds_until_due(db: &Db) -> u64 {
    let last = {
        let conn = db.lock();
        conn.query_row(
            "SELECT MAX(created_at) FROM ai_tuning_sets WHERE source='ga'",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
    };
    let Some(last) = last else {
        return 0;
    };
    let elapsed = (crate::now() - last).max(0) as u64;
    INTERVAL_SEC.saturating_sub(elapsed)
}

/// 睡满 `secs` 或收到停止信号；返回 false 表示应立即退出。
async fn sleep_or_stop(stop: &mut watch::Receiver<bool>, secs: u64) -> bool {
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(secs)) => true,
        changed = stop.changed() => !(changed.is_err() || *stop.borrow()),
    }
}

fn log_outcome(outcome: Result<Result<serde_json::Value, String>, tokio::task::JoinError>) {
    use serde_json::Value;
    match outcome {
        Ok(Ok(value)) => {
            if value
                .get("skipped")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                tracing::info!(
                    detail = value["detail"].as_str().unwrap_or(""),
                    "GA 定时任务已跳过"
                );
                return;
            }
            let result = &value["result"];
            tracing::info!(
                exit_code = value["exit_code"].as_i64().unwrap_or(-1),
                candidate_id = result["candidate_id"].as_i64().unwrap_or(0),
                detail = result["detail"].as_str().unwrap_or(""),
                "GA 定时任务完成"
            );
        }
        Ok(Err(error)) => tracing::warn!(error = %error, "GA 定时任务失败"),
        Err(error) => tracing::warn!(error = %error, "GA 定时任务线程异常"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn db_with_ga(created_at: Option<i64>) -> Db {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ai_tuning_sets(id INTEGER PRIMARY KEY, source TEXT NOT NULL, created_at INTEGER NOT NULL);",
        )
        .unwrap();
        if let Some(ts) = created_at {
            conn.execute(
                "INSERT INTO ai_tuning_sets(source,created_at) VALUES('ga',?1)",
                [ts],
            )
            .unwrap();
        }
        Db {
            path: ":memory:".to_string(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        }
    }

    #[test]
    fn never_run_ga_is_due_immediately() {
        assert_eq!(seconds_until_due(&db_with_ga(None)), 0);
    }

    #[test]
    fn recent_ga_waits_for_the_rest_of_the_interval() {
        let db = db_with_ga(Some(crate::now() - 3_600));
        let wait = seconds_until_due(&db) as i64;
        assert!(
            (wait - (INTERVAL_SEC as i64 - 3_600)).abs() <= 5,
            "wait={wait}"
        );
    }

    #[test]
    fn ga_past_the_interval_is_due_now() {
        let db = db_with_ga(Some(crate::now() - INTERVAL_SEC as i64 - 600));
        assert_eq!(seconds_until_due(&db), 0);
    }
}
