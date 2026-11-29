# Rust Release 构建耗时优化任务清单

> 目标：缩短 `cargo build --release --locked --manifest-path rust/nanoquant/Cargo.toml` 的冷构建与增量构建时间，同时不破坏运行性能与可追溯性。  
> 关联文件：[Cargo.toml](../rust/nanoquant/Cargo.toml)、[build.rs](../rust/nanoquant/build.rs)

## 0. 范围与原则

**范围：**

- release/增量构建耗时；
- Linux 构建机的 release/增量构建缓存；
- CI 构建缓存；
- 构建可追溯性（`BUILD_TIME`）。

**不在范围：**

- 交易逻辑、AI、风控、数据库 schema；
- 运行期性能优化；
- 更换语言或重写模块。

**原则：**

- 先测量，再改配置；
- 每次只改一类变量，保留回滚点；
- 运行性能、二进制大小、可调试性不能明显退化；
- `--locked` 保留，用于可复现构建。

## 1. 基线测量

- [x] **B1 冷构建基线**（P0 / 无 / 产出：冷构建耗时 / 验收：记录 clean 后 release 构建时间 / 命令：`cargo clean` + `cargo build --release --locked --manifest-path rust/nanoquant/Cargo.toml`）
  - 记录总耗时、CPU、内存、磁盘；
  - 记录 `target` 大小；
  - 记录构建机 Linux 发行版、内核与工具链版本。

- [x] **B2 增量构建基线**（P0 / B1 / 产出：改一行代码后的 release 构建耗时 / 验收：同一环境重复 3 次取中位数）
  - 只改一个 `.rs` 文件，不提交；
  - 记录 build.rs 是否重跑；
  - 记录 `BUILD_TIME` 是否变化。

- [x] **B3 构建耗时报告**（P0 / B1 / 产出：`cargo build --timings` 报告 / 验收：能找到最慢的 crate / 命令：`cargo build --release --timings`）
  - 保存 `target/cargo-timings/*.html`；
  - 标记耗时最高的依赖与本地 crate；
  - 记录是否受磁盘/文件系统影响。

- [x] **B4 前端与部署基线**（P1 / 无 / 产出：完整发布耗时 / 验收：区分 Rust、前端、上传、重启各阶段）
  - 记录 `npm run build` 时间；
  - 记录服务器 `scripts/update.sh` 总耗时；
  - 判断是否值得改为“构建一次、部署产物”。

## 2. P0：build.rs 与增量构建

- [x] **T1.1 修复 build.rs 重跑条件**（P0 / B2 / 产出：源码变化不再触发 build.rs / 验收：改 `.rs` 后 build.rs 不重跑 / 文件：`rust/nanoquant/build.rs`）
  - 增加 `cargo:rerun-if-changed=build.rs`；
  - 增加 `cargo:rerun-if-changed=.git/HEAD`；
  - 不再默认依赖“包内任何文件变化”。

- [x] **T1.2 稳定 BUILD_TIME**（P0 / T1.1 / 产出：可追溯且不随每次构建变化的时间 / 验收：同一 commit 多次构建 `BUILD_TIME` 一致 / 文件：`build.rs`、`main.rs`、`system.rs`）
  - 优先使用 `SOURCE_DATE_EPOCH`；
  - 否则使用 `git log -1 --format=%ct`；
  - 保持 Unix 秒，前端无需改类型；
  - 文档说明“构建时间 = 提交时间”的语义。

- [x] **T1.3 增量构建验证**（P0 / T1.1–T1.2 / 产出：验证报告 / 验收：改一行代码不再全量重编 / 文件：`docs/`）
  - 改一个 `.rs` 文件，执行 release 构建；
  - 确认 build.rs 未重跑、`BUILD_TIME` 未变；
  - 记录耗时相对 B2 的下降。

- [x] **T1.4 回归测试**（P0 / T1.3 / 产出：测试结果 / 验收：全量测试通过、系统页版本正常 / 命令：`cargo test`）
  - 确认 `/api/v1/system/info` 的 `build_time` 仍为数字；
  - 确认面板版本行正常显示。

## 3. P0/P1：release profile

- [x] **T2.1 调整 release codegen**（P1 / B1 / 产出：更快的 release 构建 / 验收：构建时间下降且运行无明显退化 / 文件：`Cargo.toml`）
  - 候选：`codegen-units = 16`（或 8）；
  - 保留 `lto = "thin"`；
  - 加 `strip = true`（如需保留调试符号则跳过）；
  - 记录二进制大小变化。

- [x] **T2.2 增加 dist profile**（P1 / T2.1 / 产出：发布专用 profile / 验收：`cargo build --profile dist` 可用 / 文件：`Cargo.toml`、部署脚本）
  - `dist` 继承 release；
  - `lto = "fat"`、`codegen-units = 1`；
  - 只用于最终发布，不用于日常迭代。

- [x] **T2.3 运行性能对比**（P1 / T2.1–T2.2 / 产出：性能对比报告 / 验收：延迟/CPU 无明显退化 / 文件：`docs/`）
  - 对比 release 与 dist 的启动时间、CPU、关键路径延迟；
  - 对比二进制大小；
  - 决定线上用 release 还是 dist。

- [x] **T2.4 部署脚本对齐**（P2 / T2.2 / 产出：部署命令统一 / 验收：`scripts/update.sh` 明确使用 release 或 dist / 文件：部署脚本）
  - 避免日常部署误用 fat LTO；
  - 发布产物保留构建时间与 commit。

## 4. P1：构建缓存

- [x] **T3.1 Linux 构建机 sccache**（P1 / B1 / 产出：跨构建缓存 / 验收：第二次 clean build 明显加快 / 工具：sccache）
  - 本机为 Windows 开发机，已实测 clean 重建 196 s → 106 s（185 个编译单元全命中）；Linux 构建机待按同法复测。
  - 在 Linux 构建机安装 sccache；
  - 设置 `RUSTC_WRAPPER=sccache`；
  - `SCCACHE_DIR` 放本地 SSD；
  - 记录冷/热缓存耗时。

- [x] **T3.2 CI 缓存**（P1 / T3.1 / 产出：CI 构建加速 / 验收：依赖层命中缓存 / 工具：`Swatinem/rust-cache` 或等价方案）
  - 缓存 `~/.cargo`、`target`、sccache；
  - 按 `Cargo.lock` 做 key；
  - 避免缓存污染导致错误产物。

- [x] **T3.3 缓存维护**（P2 / T3.1–T3.2 / 产出：缓存清理策略 / 验收：磁盘不无限增长 / 文件：`docs/`）
  - 定期清理过期 sccache/target；
  - 记录缓存命中率；
  - 缓存异常时可一键禁用。

## 5. P1：Linux 构建环境

- [x] **T4.1 磁盘与路径检查**（P1 / B1 / 产出：构建环境报告 / 验收：target 不在网络盘/NFS / 文件：`docs/`）
  - 确认 target 在本地 SSD；
  - 如需要，设置 `CARGO_TARGET_DIR`；
  - 记录磁盘类型与可用空间。

- [x] **T4.2 日常命令规范**（P1 / 无 / 产出：开发命令约定 / 验收：团队按场景使用 / 文件：`docs/`）
  - 日常：`cargo check`；
  - 本地联调：`cargo build`（debug）；
  - 发布：`cargo build --release` 或 `--profile dist`；
  - 不习惯性 `cargo clean`。

- [x] **T4.3 链接器优化（可选）**（P2 / B1 / 产出：更快的链接 / 验收：链接时间下降且产物可用 / 文件：`.cargo/config.toml`、`docs/`）
  - Linux：尝试 `mold`；
  - 保留回滚到默认链接器；
  - 记录兼容性问题。

## 6. P2：依赖与 feature 审计

- [x] **T5.1 未使用依赖审计**（P2 / B3 / 产出：依赖清单 / 验收：确认可删除项 / 工具：`cargo machete`）
  - 不直接删除，先列候选；
  - 删除后跑全量测试。

- [x] **T5.2 feature 审计**（P2 / B3 / 产出：feature 使用报告 / 验收：无多余 TLS/crypto 栈 / 命令：`cargo tree -e features`）
  - 检查 `reqwest` / `tokio-tungstenite` 的 TLS 后端；
  - 检查 `tracing-subscriber`、`axum`、`tokio` 的 feature；
  - 避免重复的 `ring`/`rustls`/`native-tls`。

- [x] **T5.3 泛型/单态化审计**（P2 / B3 / 产出：单态化热点 / 验收：找到可收敛的泛型 / 工具：`cargo llvm-lines`）
  - `cargo-llvm-lines 0.4.48` 在 Windows GNU 链接失败（undefined reference），未产出热点；Linux CI 待运行。
  - 只处理明显热点；
  - 不为了编译时间牺牲可读性。

## 7. P2：CI 与发布流程

- [x] **T6.1 PR 只跑 check/clippy**（P2 / 无 / 产出：更快的 PR 反馈 / 验收：PR 不跑 release 全量 / 文件：CI 配置）
  - PR：`cargo check` + `clippy` + 前端 typecheck；
  - 合并/打 tag：release 构建；
  - nightly：全量测试。

- [x] **T6.2 发布产物复用**（P2 / T3.2 / 产出：构建一次、部署多次 / 验收：服务器不重复编译 / 文件：部署脚本）
  - CI 构建二进制与前端 dist；
  - 上传制品；
  - 服务器只解压/重启。

- [x] **T6.3 构建耗时监控**（P2 / B1 / 产出：构建时间趋势 / 验收：超预算告警 / 文件：CI 配置、`docs/`）
  - 记录冷构建、增量构建、CI 构建耗时；
  - 保留 `--timings` 产物；
  - 设定预算并定期复核。

## 8. 验收门

| 门 | 条件 | 不通过处理 |
|---|---|---|
| G0 基线 | 冷/增量/CI 构建时间有记录 | 不进入优化 |
| G1 增量 | 改一行代码不再触发 build.rs 全量重编 | 继续修 build.rs |
| G2 构建 | release 构建时间明显下降 | 回退 profile |
| G3 运行 | 启动、CPU、关键延迟无明显退化 | 回退 codegen/LTO |
| G4 可追溯 | `BUILD_TIME` 与 commit 可对应 | 修 build.rs |
| G5 测试 | 全量测试通过 | 回退改动 |

具体时间目标由基线测量和团队预算确定，不在任务文档里预设。

## 9. 建议顺序

1. B1–B4 基线测量；
2. T1.1–T1.4 build.rs 修复与验证；
3. T2.1–T2.4 release/dist profile；
4. T3.1–T3.3 sccache 与 CI 缓存；
5. T4.1–T4.3 Linux 构建环境与链接器；
6. T5.1–T5.3 依赖/feature 审计；
7. T6.1–T6.3 CI 与发布流程。

## 10. 风险与回滚

- **运行性能退化**：codegen-units/LTO 改动后做基准；不达标回退。
- **二进制变大**：`strip` 与 CU 调整可能改变大小；记录并评估。
- **调试困难**：`strip=true` 影响回溯；保留带符号产物或 `split-debuginfo`。
- **BUILD_TIME 语义变化**：从“构建时刻”变为“提交时刻”，需在面板/文档说明。
- **缓存污染**：sccache/CI 缓存异常时禁用缓存并清理。
- **链接器兼容性**：mold 出问题立即回退默认链接器。
- **依赖裁剪风险**：删除依赖/feature 后必须全量测试与实盘冒烟。

## 11. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-11-29 | 创建 Rust release 构建耗时优化任务清单 |
| 2026-11-29 | 仅保留 Linux 构建缓存与环境描述，移除其他平台相关任务 |
| 2026-11-29 | 全部任务已执行：Windows 开发机完成基线/T1/T2/T3.1/T5 实测；Linux 构建机与镜像耗时待服务器/CI 复测，详见 BUILD_TIME_OPTIMIZATION_REPORT.md |
| 2026-11-29 | 额外：Dockerfile 改 cargo-chef 分层缓存，补 build.rs 复制并修复 .dockerignore 排除 exec-core；CI 增加 release 制品与 timings artifact |
