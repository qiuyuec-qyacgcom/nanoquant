//! `nq-signal-model` 进程入口：`--serve` 后从 stdin 读 `FeatureFrame`，
//! 向 stdout 写 `SignalBatch` 或结构化 `ModelError`。
//!
//! 进程不读取数据库、环境密钥或交易所凭证；生命周期由主服务管理。

use std::io;

use nanoquant_model_sdk::protocol::{read_frame, write_frame};
use nanoquant_model_sdk::FeatureFrame;
use nq_qxqy::evaluate_frame;

fn main() {
    if !std::env::args().any(|argument| argument == "--serve") {
        eprintln!("用法: nq-signal-model --serve");
        std::process::exit(2);
    }
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    loop {
        let frame: FeatureFrame = match read_frame(&mut input) {
            Ok(frame) => frame,
            Err(error) => {
                // 输入结束或损坏：回写结构化错误后退出，由主服务决定重启/回滚。
                let _ = write_frame(&mut output, &error);
                break;
            }
        };
        match evaluate_frame(&frame) {
            Ok(batch) => {
                if write_frame(&mut output, &batch).is_err() {
                    break;
                }
            }
            Err(error) => {
                if write_frame(&mut output, &error).is_err() {
                    break;
                }
            }
        }
    }
}