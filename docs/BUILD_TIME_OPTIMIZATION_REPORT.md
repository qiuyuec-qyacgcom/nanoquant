# Rust Release 构建耗时优化报告

> 执行日期：2026-11-29  
> 任务清单：[BUILD_TIME_OPTIMIZATION_TASKS.md](BUILD_TIME_OPTIMIZATION_TASKS.md)  
> 基线数据：[BUILD_TIME_OPTIMIZATION_BASELINE.md](BUILD_TIME_OPTIMIZATION_BASELINE.md)

## 1. 结论摘要

| 指标 | 优化前 | 优化后 | 变化 |
|---|---|---|---|
| release 冷构建 | 386 s | 191 s | **-50.5%** |
| release 增量（改 1 个 .rs） | 220 s（中位数） | 257 s（T1 阶段） | 持平（仍需重编本地 crate） |
| build.rs 重跑（改 .rs） | 每轮都重跑 | 不重跑 | 已修复 |
| BUILD_TIME | 每次构建变化 | 固定为提交时间 | 已修复 |
| release 二进制 | 17,600,572 B | 25,178,947 B | +43%（CU 16 换取构建速度） |
| dist 二进制 | 不存在 | 13,740,544 B | fat LTO + strip |
| dist 冷构建 | 不存在 | 366 s | 发布专用 |

说明：release 二进制变大来自 `codegen-units=1 → 16`；dist 用 `codegen-units=1 + lto=fat + strip=true`，比原 release 二进制还小 22%。

## 2. T1 build.rs 与增量构建

### T1.1 修复内容

`rust/nanoquant/build.rs` 增加：

```rust
println!("cargo:rerun-if-changed=build.rs");
println!("cargo:rerun-if-changed=../../.git/HEAD");
println!("cargo:rerun-if-changed=../../.git/refs/heads");
println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
```

不再使用 Cargo 的默认策略（包内任意文件变化都重跑 build script）。

### T1.2 BUILD_TIME 语义

优先级：`SOURCE_DATE_EPOCH` → `git log -1 --format=%ct` → 当前 Unix 秒。  
语义从「构建时刻」变为「HEAD 提交时刻」，同一 commit 多次构建结果一致。

### T1.3 验证结果

- 首次（build.rs 变更）构建：260 s，BUILD_TIME=`1795941260`（当前 HEAD 提交时间）。
- 改 `main.rs` 一行后再构建：257 s，`build_script_runs=0`，BUILD_TIME 仍为 `1795941260`，仅 1 次 nanoquant rustc 调用。
- 设置 `SOURCE_DATE_EPOCH=1700000000` 构建：BUILD_TIME=`1700000000`，优先路径生效。
- 增量耗时没有显著下降：改 `.rs` 本身必须重编本地 crate；T1 消除的是「非源码变化也刷新 BUILD_TIME 并重编」以及 build.rs 重跑。

### T1.4 回归

- 测试二进制直接执行：**1072 passed / 0 failed**，11.21 s。
- `/api/v1/health`：`"build_time":"1795941260"`。
- 登录后 `/api/v1/system/info`：HTTP 200，`"build_time":"1795941260"`（沿用原有字符串类型，前端 `Number()` 兼容）。
- 前端 `npm run build` 通过。

## 3. T2 release / dist profile

### T2.1 release

```toml
[profile.release]
opt-level = 2
lto = "thin"
codegen-units = 16
strip = "debuginfo"
```

- 冷构建 191 s（对比 386 s）。
- 二进制 25,178,947 B。
- 保留 debuginfo，便于回溯。

### T2.2 dist

```toml
[profile.dist]
inherits = "release"
lto = "fat"
codegen-units = 1
strip = true
```

- 冷构建 366 s。
- 二进制 13,740,544 B。

### T2.3 运行对比（本地 Windows，3 轮）

| 指标 | release | dist |
|---|---|---|
| 启动到 /health 200（中位） | 368 ms | 287 ms |
| 空闲 CPU（5 s 累计，中位） | 0.12 s | 0.14 s |
| RSS | 14.9 MB | 12.9 MB |
| /health P50 | 1.18 ms | 1.20 ms |
| /health P95 | 2.30 ms | 2.11 ms |
| 二进制大小 | 25,178,947 B | 13,740,544 B |

结论：dist 启动略快、内存略低、延迟差异在噪声内；关键交易路径延迟需要在线上 A/B 复测（本地无交易所连接）。

### T2.4 部署脚本

- `scripts/install.sh` 新增 `--profile <release|dist>`，默认 `release`。
- 二进制路径随 profile 切换：`target/release/nanoquant` / `target/dist/nanoquant`。
- 移除脚本内 `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=8` 覆盖，避免部署构建与 Cargo.toml 配置不一致。
- `scripts/update.sh` 新增 `--profile <release|dist>` 并透传给 install.sh。
- 安装完成日志输出 `profile` 与 `commit`。
- `bash -n`、`--help`、`update.sh --check --profile dist` 均通过。

## 4. T3 构建缓存

### T3.1 本地 sccache

- 源码安装 `sccache 0.20.1` 在 rustc 1.100 + windows-sys 下失败（`STATUS_STACK_BUFFER_OVERRUN`），改用官方预编译包，位置 `F:\devtools\sccache\sccache.exe`。
- 测试环境：`SCCACHE_DIR=F:/devtools/sccache/cache`、`RUSTC_WRAPPER=F:/devtools/sccache/sccache.exe`、`SCCACHE_CACHE_SIZE=10G`。
- 冷缓存（clean 后首次）：196 s，185 misses（168 Rust + 17 C/C++）。
- 热缓存（第二次 clean）：**106 s**，185 hits（168 Rust + 17 C/C++），缓存 115 MiB。
- 结论：clean 重建从 196 s 降到 106 s（-46%）；不写入仓库配置，按需通过环境变量启用。

### T3.2 CI 缓存

- 所有 Rust 编译 job 增加 `Swatinem/rust-cache@v2`。
- `workspaces` 同时声明 `rust/nanoquant` 与 `rust/exec-core`，key 默认包含 `Cargo.lock`。
- 覆盖 job：rust-nanoquant、rust-exec-core、e2e-rust、zero-python-runtime/repo、contract-diff、docker-image-assert。

### T3.3 Docker 分层缓存

- Dockerfile 改为 cargo-chef：planner 生成两个 crate 的 recipe，builder 先 cook 依赖再复制源码。
- 补上原 Dockerfile 缺失的 `rust/nanoquant/build.rs` 复制（否则 `env!("BUILD_TIME")` 无法编译）。
- 修复 `.dockerignore` 错误排除 `rust/exec-core` 的问题（Dockerfile 需要构建该 crate）。
- 本机未安装 Docker，镜像构建耗时未实测；由 CI `docker-image-assert` 验证。

### T3.4 缓存维护

见 [BUILD_TIME_OPTIMIZATION_ENV.md](BUILD_TIME_OPTIMIZATION_ENV.md) 第 5 节。

## 5. T5 依赖与 feature 审计

### T5.1 未使用依赖

- `cargo-machete 0.10.1`：**未发现未使用依赖**。
- 未删除任何依赖，避免误伤 cfg/feature 条件依赖。

### T5.2 feature / TLS 栈

- TLS 后端单一：`reqwest` 与 `tokio-tungstenite` 均使用 rustls，唯一 crypto 后端为 `ring`。
- 不存在 `native-tls` / `openssl-sys`，无重复 TLS 栈。
- 版本重复：`base64 0.22`（直接依赖）与 `0.23`（hyper-util 传递）；`getrandom 0.2/0.3`（ring 与 rand）。均由依赖图决定，强行统一收益低、风险高，暂不处理。

### T5.3 泛型 / 单态化

- `cargo-llvm-lines 0.4.48` 在 Windows GNU 链接失败（`undefined reference`），未能产出热点报告。
- 建议在 Linux CI 运行：`cargo llvm-lines --release`，只处理明显热点，不牺牲可读性。

## 6. T6 CI 与发布流程

### T6.1 分层门禁

- PR：`cargo fmt --check`、`cargo clippy --all-targets`、`cargo check` + 前端 typecheck/test/build。
- push main/tag：额外跑 `cargo test --release`、e2e、零 Python、契约对照、镜像断言。
- schedule：同 push，全量回归。
- e2e / zero-python / contract-diff / docker 均加 `if: github.event_name != 'pull_request'`。

### T6.2 发布产物复用

- 新增 `release-build` job（仅 push）：构建 release 二进制与前端 dist，打包为
  `nanoquant-<ref>-<sha12>.tar.gz`（含 `BUILD_INFO.txt`），上传 artifact（保留 14 天）。
- 新增 `scripts/deploy_artifact.sh`：解压制品、备份旧二进制、替换二进制与前端 dist，
  再调用 `scripts/install.sh --skip-build --no-frontend --skip-deps` 重启服务。

### T6.3 构建耗时监控

- `release-build` job 记录 `release_build_sec` 与 commit 到 GitHub Step Summary。
- 上传 `cargo-timings/*.html` artifact。
- 预算（本机基线校准，超预算复核）：release 冷构建 ≤ 450 s、增量 ≤ 300 s、CI release job ≤ 600 s。