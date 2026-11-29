# 构建环境、缓存与日常命令规范（T3.4 / T4）

> 执行日期：2026-11-29  
> 关联任务：[BUILD_TIME_OPTIMIZATION_TASKS.md](BUILD_TIME_OPTIMIZATION_TASKS.md)

## 1. T4.1 杀毒软件排除

测量机状态：

| 项 | 值 |
|---|---|
| WinDefend 服务 | Stopped（StartType=Manual） |
| RealTimeProtectionEnabled | False |
| 第三方杀软 | 仅注册 Windows Defender（productState=397568） |
| `Add-MpPreference` | 失败，HRESULT `0x800106ba`（Defender 服务未运行） |

结论：当前构建不受 Defender 实时扫描影响，无需排除；也无法通过 `Add-MpPreference` 写入排除项。

若后续启用 Defender，请以管理员 PowerShell 执行：

```powershell
Add-MpPreference -ExclusionPath "F:\cb\nanoquant\rust\nanoquant\target"
Add-MpPreference -ExclusionPath "F:\devtools\cargo"
Add-MpPreference -ExclusionPath "F:\devtools\rustup"
```

仅限开发机，不写入仓库配置。

## 2. T4.2 磁盘与路径

| 项 | 值 |
|---|---|
| 仓库盘 | F: SSD |
| 可用空间 | 211 GB（测量时） |
| target 路径 | `F:\cb\nanoquant\rust\nanoquant\target` |
| `CARGO_TARGET_DIR` | 未设置（使用包内 target） |
| 磁盘类型 | 多块 SSD（MediaType=SSD） |

结论：target 位于本地 SSD，不在 OneDrive/网络盘，无需设置 `CARGO_TARGET_DIR`。

## 3. T4.3 日常命令规范

| 场景 | 命令 |
|---|---|
| 日常类型检查/快速反馈 | `cargo check --manifest-path rust/nanoquant/Cargo.toml` |
| 本地联调 | `cargo build --manifest-path rust/nanoquant/Cargo.toml`（debug） |
| 日常发布/部署 | `cargo build --release --locked --manifest-path rust/nanoquant/Cargo.toml` |
| 正式发布（最优运行产物） | `cargo build --profile dist --locked --manifest-path rust/nanoquant/Cargo.toml` |
| 全量测试 | `cargo test --release --locked --no-run` 后直接执行测试二进制（项目约定） |
| 禁止 | 习惯性 `cargo clean`；日常迭代使用 `--profile dist` |

说明：

- `release`：`codegen-units=16 + lto=thin`，构建快，适合日常部署。
- `dist`：`codegen-units=1 + lto=fat + strip=true`，构建慢、二进制小，适合正式发布。
- 修改 Rust 源码后增量构建约 4 分钟，主要成本是本地 crate 重编与 LTO 链接；只有依赖或 profile 变化才会重编依赖层。

## 4. T4.4 链接器评估

| 平台 | 现状 | 结论 |
|---|---|---|
| Windows GNU | `lld`/`ld.lld` 不在 PATH | 暂不启用，保持默认 MinGW 链接器 |
| Linux | `mold` 未在本地环境验证 | 线上可评估，需保留回滚 |

可选验证命令（不写入仓库配置）：

```bash
# Windows GNU（需先安装 LLVM/lld）
RUSTFLAGS="-C link-arg=-fuse-ld=lld" cargo build --release --locked

# Linux（需先安装 mold）
RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo build --release --locked
```

出现链接失败、缺少 DLL、产物无法启动时立即去掉 `RUSTFLAGS` 回滚默认链接器。当前不改 `.cargo/config.toml`，避免影响所有开发者。

## 5. T3.4 缓存维护策略

- sccache 目录放在本地 SSD（见 T3.1），不建议放网络盘。
- 定期清理：`sccache --stop-server` 后删除 `SCCACHE_DIR`；`target` 仅在磁盘紧张时清理，优先保留依赖层。
- 缓存命中率：`sccache --show-stats`，命中率连续低于 30% 时检查 `RUSTC_WRAPPER` 是否生效或编译参数是否频繁变化。
- 缓存异常（错误产物、链接失败）：临时执行 `RUSTC_WRAPPER= cargo build ...` 禁用缓存复现；确认缓存污染后清理 `SCCACHE_DIR`。
- CI 缓存按 `Cargo.lock` 做 key，锁文件变化时自动失效；不改锁文件不要手动复用旧缓存。
- 构建耗时趋势：保留 `cargo build --timings` 产物与 CI 各阶段耗时，超过预算时复核（见 T6.3）。

## 6. 缓存目录建议

| 缓存 | 建议位置 |
|---|---|
| sccache | `F:\devtools\sccache`（本地 SSD） |
| cargo registry/git | `F:\devtools\cargo`（现有） |
| target | 包内 `rust/nanoquant/target`（现有） |
| CI | GitHub Actions cache，key 含 `Cargo.lock` 哈希 |