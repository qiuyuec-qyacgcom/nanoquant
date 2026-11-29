use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // 只在这些输入变化时重跑；避免改任意 .rs 都刷新 BUILD_TIME 触发全 crate 重编。
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    // 可复现构建优先使用 SOURCE_DATE_EPOCH；否则取 HEAD 提交时间。
    // 面板用这个时间核对线上二进制对应哪个提交，而非哪一次构建。
    let build_time = source_date_epoch()
        .or_else(git_commit_time)
        .unwrap_or_else(now_unix);
    println!("cargo:rustc-env=BUILD_TIME={build_time}");
}

fn source_date_epoch() -> Option<u64> {
    std::env::var("SOURCE_DATE_EPOCH").ok()?.trim().parse().ok()
}

fn git_commit_time() -> Option<u64> {
    let output = Command::new("git")
        .args(["log", "-1", "--format=%ct"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}
