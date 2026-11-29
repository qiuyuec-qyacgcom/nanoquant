use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // 可复现构建优先使用 SOURCE_DATE_EPOCH；否则取当前 Unix 秒。
    // 面板用这个时间核对线上二进制是否为本轮构建产物。
    let build_time = std::env::var("SOURCE_DATE_EPOCH").unwrap_or_else(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string())
    });
    println!("cargo:rustc-env=BUILD_TIME={build_time}");
}
