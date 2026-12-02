//! 账户余额刷新：用户数据流事件触发 + 低频 REST 兜底。
//!
//! `ACCOUNT_UPDATE` 到达后标记 dirty，本任务立即用 REST 校准一次权益/可用；
//! 没有用户流时保留 3 秒轮询，避免可用余额变化影响开仓。

use tokio::sync::watch;
use tokio::time::Duration;

use crate::runtime::EngineControl;

pub(crate) async fn run_account_balance_task(
    db: crate::db::Db,
    master_key: Vec<u8>,
    mut stop: watch::Receiver<bool>,
) {
    let control = EngineControl::new(db.clone(), master_key);
    let mut last_warn = 0_i64;
    let mut last_rest = 0_i64;
    loop {
        if *stop.borrow() {
            break;
        }
        let now = crate::now();
        let dirty = crate::user_stream::is_account_dirty();
        let fallback_sec = if crate::user_stream::env_matches(true) {
            60
        } else {
            3
        };
        if dirty || now.saturating_sub(last_rest) >= fallback_sec {
            match control.refresh_account_live().await {
                Ok(()) => {
                    crate::user_stream::clear_account_dirty();
                    last_rest = crate::now();
                }
                Err(error) => {
                    if now - last_warn >= 60 {
                        tracing::warn!(%error, "账户余额刷新失败");
                        last_warn = now;
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stop.changed() => break,
        }
    }
}
