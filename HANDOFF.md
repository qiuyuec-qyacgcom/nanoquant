# 交接文档：nanoquant 回测性能优化（本轮完成）

> 最后更新：本轮优化会话结束时。工作树干净（仅本文件未跟踪），HEAD `268560d`，本地领先 origin 6 个提交（未推送）。

## 1. 一句话现状

20 标的 × 1h 固定窗口回测从 51.4s（275 天）降到 **2.04-2.22s（约 25×）**，90 天从 10.9s 降到 **0.79s**；逐笔结果与 JSON 输出始终逐字节一致（129 笔 / equity 0.0988，90 天 15 笔 / 73.5306）。

## 2. 环境

| 项 | 值 |
|---|---|
| 仓库 | `f:\nanoquant`，main 分支 |
| cargo | `C:\Users\Administrator\.cargo\bin\cargo.exe`（不在 PATH） |
| 主 crate | `f:\nanoquant\rust\nanoquant` |
| 策略库 crate | `f:\nanoquant\rust\nanoquant-signals` |
| 模型 crate | `f:\nanoquant\rust\models\nq-qxqy\1.0.0` |
| SDK crate | `f:\nanoquant\rust\nanoquant-model-sdk` |
| Python | `f:\nanoquant-training\miniconda\python.exe` |
| 基准库 | `F:\nq-bench\bench.db` |
| 注意 | C 盘几乎已满（约 20MB），跑测试时设置 `TMP=F:\nq-bench\tmp`、`TEMP=F:\nq-bench\tmp`，否则 `weights_install` 测试会因 `os error 112` 失败 |

## 3. 本轮新增提交

| 提交 | 内容 |
|---|---|
| `8c53e60` | `[perf] evaluate 改为顺序表驱动，后处理乘数提到循环外`（清理临时插桩，回退 clone 版 market_context） |
| `a042f55` | `[perf] 回测跳过逐信号 market_context 审计快照：275 天 3.3s → 2.45s`（新增 `StrategyInput::emit_market_context`，runtime 默认 true，回测 false） |
| `7a99f81` | `[perf] 模型与策略复用指标计算，回测跳过无用的多周期拷贝`（见下） |
| `268560d` | `[perf] 并行任务动态调度、信号批加大与去重零克隆`（见下） |

`7a99f81` 要点：
- 模型 8 因子共享一次 `closes`、`atr_pct`、`adx`、`donchian`、`interval`、`momentum`；`evaluate_symbol_with_params` 让 regime 与因子共享同一份指标；
- `MetaParams::factor` 默认参数从线性扫描改为 OnceLock HashMap；
- `classify_regime_bars` 仅在 `atr_1h <= 5 && adx < 15` 时计算 hurst；
- SDK `Bar::validate` 展开循环校验；`Context::build` 不再每标的复制 closes；
- `window_4h` / `window_1d` 返回借用切片；纯参数模型回测（`model_weights_path == None`）不再拷贝/校验 4h/1d K 线；
- 策略 `evaluate` 的 `EnsembleConfig::cfg` 由线性查找改为按 `StrategyKind::slot` O(1) 访问；
- `StrategyInput` 新增 `closing: Vec<f64>`，9 个用收盘价的策略不再各自 `closes()`；
- `composite_factor` 延迟到阈值通过后才构造特征 JSON；`volatility_breakout` 复用窗口均值；`trend_pullback` 4h 指标只算一次；`bb_width_percentile` 不再复制收盘价数组；`correlation_with_btc` 去掉中间数组。

`268560d` 要点：
- `parallel_map` 改为原子下标动态领取任务，结果按下标回填，输出顺序不变，消除静态分块尾延迟；
- 引擎 `SIGNAL_BATCH` 64 → 256；
- 新增 `entry_strategies::dedup_by_family_owned`，回测 `finish_round` 去重与 `max_by` 不再克隆胜出信号。

## 4. 性能对比（同一时段 A/B 对照，噪声 ±10%）

| 阶段 | 90 天 | 275 天 |
|---|---|---|
| 起始 | 10.9s | 51.4s |
| `1a49097` | 1.25s | 3.475s |
| `a042f55` | 0.87s | 2.45s |
| `268560d`（当前 HEAD） | **0.79s** | **2.04-2.22s** |

轮内相对 `a042f55` 的 A/B：`268560d` 约快 18-22%（同机 2.80s → 2.1-2.2s）。

上轮插桩参考（`a042f55` 时点）：load≈235ms、prep 墙钟≈1.62s（CPU：模型 9.15s / 策略 evaluate 6.48s / 其余 2.22s）、finish≈310ms、引擎及其他≈474ms、启动≈50-100ms、JSON 序列化与输出≈1ms。本轮未重新插桩细分。

## 5. 验证结果（最终 HEAD）

```powershell
# 275 天：129 笔 / equity 0.0988；90 天：15 笔 / equity 73.5306
# 输出与优化前参考 JSON 逐字节一致；stderr 为空
```

- `cargo test --bin nanoquant --no-fail-fast`：1168 passed / 2 ignored（需把 TMP/TEMP 指向 F 盘）
- `cargo clippy --all-targets -- -D warnings`（nanoquant）：零警告
- 其它 crate：signals 65 passed、sdk 20 passed、model 78 passed、exec-core 15 passed
- 已知既有静态告警（非本轮引入）：signals crate `tests.rs` 2 处 `needless_borrow`；model crate 6 处既有 clippy warning（`evidence.rs`、`lib.rs`）

## 6. 纪律与坑（沿用）

1. 回测命令必须带 `ops`；不要执行裸 `nanoquant --help/--version`（会进服务模式）。
2. 禁止 `cargo fmt --all`；只手工对齐改动行。
3. 主 crate clippy `-D warnings` 必须零警告。
4. 浮点运算顺序不能动；任何合并先比对 275/90 天 JSON 是否逐字节一致。
5. 测量噪声大，结论前至少同机 A/B 2-3 次。
6. 临时插桩提交前必须清干净并 grep 复核。
7. 测试临时目录改到 F 盘（C 盘空间不足）。

## 7. 可选的后续方向（收益递减）

- 串行段：`finish_round`（校准 JSON、闸门）≈0.3s、引擎逐 bar ≈0.47s、SQLite 加载 ≈0.23s；
- prepare 剩余 CPU：模型因子/指标算法、策略内部重复指标（adx/ema/bollinger）、`score_calibration::calibrate` 的逐信号 JSON；
- 若要继续，先临时插桩确认当前 CPU 归属再做单点优化。
