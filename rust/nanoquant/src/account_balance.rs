//! 账户余额刷新：每 3 秒从交易所账户接口刷新钱包/可用/权益，写入 `engine_state`。

use tokio::sync::watch;
use tokio::time::Duration;

use crate::runtime::EngineControl;

/// 账户面板专用：每 3 秒从交易所账户接口刷新钱包/可用/权益。
pub(crate) async fn run_account_balance_task(
    db: crate::db::Db,
    master_key: Vec<u8>,
    mut stop: watch::Receiver<bool>,
) {
    let control = EngineControl::new(db.clone(), master_key);
    let mut last_warn = 0_i64;
    loop {
        if *stop.borrow() {
            break;
        }
        if let Err(error) = control.refresh_account_live().await {
            let now = crate::now();
            if now - last_warn >= 60 {
                tracing::warn!(%error, "账户余额刷新失败");
                last_warn = now;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = stop.changed() => break,
        }
    }
}
