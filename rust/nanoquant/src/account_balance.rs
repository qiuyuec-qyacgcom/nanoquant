//! 账户余额刷新：用户数据流事件触发 + 3 秒 REST 兜底。
//!
//! `ACCOUNT_UPDATE` 到达后标记 dirty，本任务立即用 REST 校准一次权益/可用；
//! 用户流的增量事件不能保证权益随标记价实时变化，因此无论是否连上用户流，
//! 都保留 3 秒 REST 轮询，保证 `/engine/status` 的账户快照始终新鲜。

use tokio::sync::watch;
use tokio::time::Duration;

use crate::runtime::EngineControl;

/// 账户 REST 兜底间隔：权益/可用余额必须实时，不能等用户流事件。
const REFRESH_SEC: i64 = 3;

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
        if dirty || now.saturating_sub(last_rest) >= REFRESH_SEC {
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
