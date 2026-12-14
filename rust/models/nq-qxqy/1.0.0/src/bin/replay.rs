//! 模型回放入口：stdin 读一个 JSON `FeatureFrame`，stdout 输出 `SignalBatch`。
//!
//! 与线上模型进程共用 `evaluate_frame`，用于离线回放一致性验证。

use std::io::{self, Read};
use std::process::ExitCode;

use nanoquant_model_sdk::FeatureFrame;
use nq_qxqy::evaluate_frame;

fn main() -> ExitCode {
    let mut input = String::new();
    if let Err(error) = io::stdin().read_to_string(&mut input) {
        eprintln!("读取回放帧失败: {error}");
        return ExitCode::FAILURE;
    }
    let frame: FeatureFrame = match serde_json::from_str(&input) {
        Ok(frame) => frame,
        Err(error) => {
            eprintln!("回放帧非法: {error}");
            return ExitCode::FAILURE;
        }
    };
    match evaluate_frame(&frame) {
        Ok(batch) => match serde_json::to_string(&batch) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("输出序列化失败: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("模型评估失败: {error}");
            ExitCode::FAILURE
        }
    }
}
