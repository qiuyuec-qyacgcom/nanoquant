# Rust Release 构建耗时基线（B1–B4）

> 测量日期：2026-11-29  
> 关联任务：[BUILD_TIME_OPTIMIZATION_TASKS.md](BUILD_TIME_OPTIMIZATION_TASKS.md)  
> 命令基线：`cargo build --release --locked --manifest-path rust/nanoquant/Cargo.toml`

## 1. 构建环境

| 项 | 值 |
|---|---|
| 构建机 | Windows 10 Enterprise，x86_64-pc-windows-gnu |
| Rust | rustc 1.100.0 / cargo 1.100.0 |
| CPU | 16 逻辑核 |
| 内存 | 32 GB（测量时可用 7.2 GB） |
| 磁盘 | F: SSD，可用 211 GB |
| 包管理器 target | `rust/nanoquant/target`（本机 SSD，非网络盘） |
| sccache | 未安装 |
| 杀毒实时扫描 | 未对 target/cargo/rustup 目录做排除（见 T4.1） |
| Git HEAD | `4d77a34`，提交时间 2026-11-29 16:34:20 +0800 |

## 2. B1 冷构建基线

| 指标 | 值 |
|---|---|
| `cargo clean` 耗时 | 8 s（清理 10,574 个文件 / 9.3 GiB） |
| 冷构建耗时 | **386 s（6m25s）** |
| 构建后 target 大小 | 454 MB |
| 二进制大小 | 17,600,572 B（16.79 MiB） |
| 二进制 BUILD_TIME | 1795942062 |

说明：首次误在仓库根执行 `cargo clean`（无 Cargo.toml，未生效），随后按 `--manifest-path` 重新 clean，上表为真正的冷构建。

## 3. B2 增量构建基线

改动方式：向 `rust/nanoquant/src/main.rs` 追加一行注释，构建完成后还原；每轮只改一个 `.rs` 文件、不提交。

| 轮次 | 耗时 | build.rs 是否重跑 | BUILD_TIME |
|---|---|---|---|
| RUN1 | 214 s | 是（`Running ...\build_script_build`） | 较 B1 变化 |
| RUN2 | 220 s | 是 | 逐轮变化 |
| RUN3 | 233 s | 是 | 1795942876（与 B1 的 1795942062 不同） |
| 中位数 | **220 s** | 是 | 不稳定 |

- 增量构建只重编本地 crate `nanoquant`（`Running rustc --crate-name nanoquant` 仅 1 次），依赖全部 Fresh。
- `build.rs` 没有 `rerun-if-changed`，Cargo 采用默认策略：包内任意文件变化都重跑 build script。
- `build.rs` 用 `SystemTime::now()` 生成 `BUILD_TIME`，因此每次重跑都会改变产物，即使源码语义未变。

## 4. B3 cargo timings

### 4.1 冷构建（clean 后）

| 指标 | 值 |
|---|---|
| wall time | 344 s |
| 并行编译单元累计 CPU | 850.1 s |
| 单元数（duration > 0） | 222 |

| 排名 | 编译单元 | 耗时 |
|---|---|---|
| 1 | `nanoquant` bin | 265.80 s |
| 2 | `libsqlite3-sys` build-script(run) | 66.51 s |
| 3 | `windows-sys` | 23.73 s |
| 4 | `regex-automata` | 21.12 s |
| 5 | `tokio` | 20.77 s |
| 6 | `rustls` | 18.98 s |
| 7 | `ring` build-script(run) | 15.83 s |
| 8 | `zerocopy` | 15.05 s |
| 9 | `regex-syntax` | 15.03 s |
| 10 | `syn`（两份） | 14.55 s / 14.05 s |
| 11 | `reqwest` | 12.12 s |
| 12 | `tracing-subscriber` | 10.88 s |
| 13 | `axum` | 9.65 s |
| 14 | `futures-util` | 8.80 s |

报告：`rust/nanoquant/target/cargo-timings/cargo-timing.html`（每次构建会覆盖，需归档请复制）。

### 4.2 增量构建

| 指标 | 值 |
|---|---|
| wall time | 255 s |
| 唯一重编单元 | `nanoquant` bin，254.51 s |

结论：增量耗时几乎全部来自本地 crate 的单次重编 + thin LTO 链接；依赖层已全部命中。

## 5. B4 前端与部署基线

| 阶段 | 本地实测 |
|---|---|
| `npm run build` | **10 s**（vite 报 8.51 s） |
| 前端 dist 大小 | 2.4 MB |
| `scripts/update.sh` 总耗时 | 无法在 Windows 本地实测；脚本阶段为 git pull → 备份 → `scripts/install.sh`（Rust release 构建 + 前端构建 + exec-core + 重启健康检查） |

`scripts/install.sh` 在 Linux 上会设置 `CARGO_BUILD_JOBS=CPU 数`、`CARGO_PROFILE_RELEASE_CODEGEN_UNITS=8`（内存 ≥4 GB），与本地裸命令的 `codegen-units=1` 不同，线上构建预计快于本地冷构建，需在服务器复测。

## 6. 基线结论

1. 冷构建 386 s、增量 220 s，增量几乎没有依赖重编，瓶颈是 84k 行单 crate 在 `codegen-units=1 + lto=thin` 下的编译与链接。
2. `build.rs` 每轮增量都重跑并刷新 `BUILD_TIME`，是「无源码变化也会重编」的来源，需要 T1 修复。
3. 最慢依赖是 bundled SQLite 的 `libsqlite3-sys`（66.5 s）与 `windows-sys`（23.7 s），属于冷构建成本。
4. 前端构建仅 10 s，不是主要瓶颈；部署总耗时主要在 Rust 构建与重启。
5. 本机未安装 sccache、未做杀毒排除，缓存与 I/O 仍有优化空间。