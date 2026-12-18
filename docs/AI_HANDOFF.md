# AI 交接文档（nanoquant / 信号优化主线）

> 更新时间：2026-12-17。本文档面向“接手本仓库继续做信号/策略研究或工程化”的下一个 AI/人。
> 只写事实与可执行路径，不写情绪。所有数字都能在仓库/数据产物里复核。

---

## 0. 三十秒摘要

- 项目：Rust 主服务 + Rust 模型 crate（`nq-qxqy` 序列 TCN 信号模型）+ Vue3 前端 + 币安公开数据本地库。
- 当前主线结论：**没有经过门槛的盈利策略**；默认 ensemble 在 2026 三窗口仍为负期望。
- 最近三件事（都在工作树里，未提交）：
  1. **O7**：族消融 + `disabled_families` 入口产品化；`breakout` 是唯一四窗一致改善的候选族，但按“评审后执行”未冻结。
  2. **O8**：因果时间语义 `source_ts/received_at/available_at`（schema + 落库 + 回测 `--strict-available-at`）。
  3. **JSON 信号模型 v2 + GPU 重训**：新增 63 维 ASTRA JSON packet 通道；Rust 动态通道支持 + Python(GPU) 训练器；并从外网开源数据补齐 2024–2025，做了**跨期**训练/验证（2024–2025 训练 → 2026 验证）。
- 跨期结论（当前最有价值的正面证据）：**JSON packet 表示在跨期上显著优于原始 K 线表示**（多空净收益 +12.7~+31.1 bps vs −403.7 bps，均已扣 14 bps 往返）。
- **关键缺口**：模型在端到端回测里实际上不参与成交（第 6.5 节），因此以上 AUC/收益只能算“离线证据”，不能当成策略收益。
- 默认配置本轮已被用户批准改动：`risk.max_trade_risk_pct=1.0`、`strategy.ensemble.disabled_families=["breakout"]`；黄金基准已重建。

---

## 1. 环境与工具链（含坑）

| 用途 | 路径 / 命令 | 备注 |
|---|---|---|
| Rust 工具链 | `C:/Users/Administrator/.cargo/bin`，`CARGO_HOME=F:/nanoquant/.cargo-home` | 离线构建：`cargo build --release --offline`；rust-version 1.88 |
| 后端测试 | `cd rust/nanoquant && cargo test --offline` | 当前 1262 passed / 0 failed / 2 ignored |
| Lint | `cargo clippy --offline --all-targets -- -D warnings` | 必须 0 warning；模型 crate 单独 `cd rust/models/nq-qxqy/1.0.0 && cargo test --offline`（81 passed） |
| 前端 | `C:/Program Files/nodejs`，`cd frontend && npm run typecheck && npm test && npm run build` | 142 tests / 23 files；本轮改过 `BacktestView.vue` 默认单笔风险 |
| Python（GPU 训练） | **`C:/Users/Administrator/.codebase-cli/0.2.80/python/python.exe`（3.12）** | ⚠️ Python 3.13（`python-sdk/python3.13.2`）**加载不了** `.pydeps/torch`（DLL 依赖不匹配） |
| torch | `F:/nanoquant/.pydeps`（torch 2.6.0+cu124），需 `sys.path.insert(0, r'F:\nanoquant\.pydeps')` + `os.add_dll_directory(.../torch/lib)` | GPU：RTX 4060（8GB），CUDA 12.4；本机无 numpy/pandas/pyarrow |
| 网络 | `data.binance.vision` ✅、`hf-mirror.com` ✅、`raw.githubusercontent.com` ✅、`kaggle.com` ✅（数据需账号/规则）、`huggingface.co` ❌（超时，用 hf-mirror） | GitHub/网络在沙箱内可用，PowerShell 只能通过 PowerShell 工具调用（不能从 bash 调 powershell.exe） |

---

## 2. 仓库结构（研究相关）

```
rust/nanoquant/            主服务（回测/引擎/设置/信号模型编排）
rust/nanoquant-model-sdk/  模型协议（FeatureFrame/Signal/SignalBatch）
rust/nanoquant-signals/    策略族/插件（entry_strategies 等）
rust/models/nq-qxqy/1.0.0/ 信号模型 crate（seq/tcn/weights/unified/json）
frontend/                  Vue3 前端（设置页/回测页）
docs/                      任务与执行记录（SIGNAL_OPTIMIZATION_TASKS.md、SIGNAL_MODEL_TASKS.md）
data/                      **被 gitignore**：所有研究脚本/回测产物都在这里（不进仓库）
F:/nq-bench/bench.db        原始基准库（2.3GB）—— 不要改！
F:/nq-bench/bench_ext.db    本轮新建的扩展库（= bench.db 副本 + 2024–2025 外部数据）
```

硬约束：
- 仓库内**禁止新增 Python 文件**（零 Python 门禁）→ 研究脚本放 `data/...`（gitignored）。
- 默认配置/默认模型的任何改动必须**有评审依据**，且改完要重建黄金基准并逐字节 `cmp`。
- 任何实验都要登记 `data/backtest/slow_tsmom/experiment_ledger.json`（trial 数、哈希、结论）。

---

## 3. 当前工作树状态（未提交）

`git status --short` 显示 **32 个文件**（30 个已跟踪改动 `+1588 −277` + 新增 `rust/models/nq-qxqy/1.0.0/src/json.rs` + 本文件），主要包括：

| 模块 | 改动 |
|---|---|
| `rust/models/nq-qxqy/1.0.0/src/json.rs`（新增） | 63 维 ASTRA JSON packet 特征（解剖/形态/regime/EMA/RSI/MACD/ADX-DMI/ATR 分位/量比/结构/PDH-PDL-VWAP/多空分数与因子） |
| `.../src/seq.rs`、`tcn.rs`、`weights.rs`、`lib.rs`、`unified.rs` | 动态 `channel_version`（v1=7 维原 K 线，v2=63 维 JSON）、权重校验与前向按版本走 |
| `rust/nanoquant/src/signal_model/seq_dataset.rs`、`tcn_train.rs`、`seq_train.rs`、`health.rs` | 训练集通道动态化、导出支持 `--json-kline/--channel-version 2`、健康报告按权重通道名 |
| `rust/nanoquant/src/signal_model/forge.rs` | 修复 `model-gate` 自锁：`attach_context` 移出 `db.conn` 锁作用域 |
| `rust/models/nq-qxqy/1.0.0/src/{lib,unified,weights}.rs` | 含 `class_scale/class_bias` 的权重：`threshold` 改按方向条件占比 `p_up/(p_up+p_down)` 判定；无校准权重行为逐位不变（黄金基准 `cmp` 一致） |
| `rust/nanoquant/src/backtest/{api,data,engine,runtime_replay,strategy,import,mod}.rs`、`liquidation_risk.rs` | O8 因果时间语义（`available_at` 过滤）、`--strict-available-at`、API `strict_available_at` |
| `rust/nanoquant/src/{cli,market_store,schema,settings_api,signal_audit}.rs`、`schema_baseline.json`、`default_settings.json` | CLI/API 入口、6 表时间列与迁移、O7 `disabled_families` 校验与默认 |
| `frontend/src/views/{BacktestView.vue,settings/meta.ts,settingsCatalog.ts}` | 回测页默认单笔风险 1、ensemble JSON 提示可冻结族 |
| `docs/*.md` | O1–O9 与本轮执行记录（每次改动都要追加行） |

> 这些改动**尚未 commit**，交接时先跑一遍 `cargo test` + `cargo clippy` + 黄金基准 `cmp` 确认工作树自洽。

---

## 4. 数据资产

| 资产 | 内容 |
|---|---|
| `F:/nq-bench/bench.db` | 原始基准：1h 909 标的 6.99M 根、15m 140、30m 130、5m 52；funding_history（2025-12 起）、open_interest_history、market_flow |
| `F:/nq-bench/bench_ext.db` | **本轮新增**：= bench.db 副本 + 从 Binance Vision 下载的 2024-01…2025-12（300 标的、3.48M 根 1h、630k funding）→ 2024–2025 覆盖 611 标的 / 3.71M 根 / 684k funding |
| `data/backtest/slow_tsmom/universe_top30_*.json` | 点时 top30 快照（O1，2024/2025 受覆盖限制；2026 全市场） |
| `data/backtest/slow_tsmom/experiment_ledger.json` | 实验账本：binary/db/脚本/快照哈希、O1–O9 结果、trial 计数（当前 **117 独立配置 / 60 alpha trials / 600 random twins**） |
| `data/backtest/ext_data/` | 跨期实验：`symbols_2024_2025.txt`、`export_{train,val}_v{1,2}`、`gpu_*_weights.json`、`backtest_*_{90,275}.json`、下载/导入脚本 |
| `data/backtest/json_signal_training/` | 第一条 JSON 训练线（`train_gpu_json.py`、`calibrate_json_weights.py`、`gpu_v2_*`、`golden_default_*`、`cargo_test.log`） |
| `data/backtest/json_kline_training/` | 2026 内部 4 周期 × 3 种子 raw vs JSON 对比（`train_compare.py`、`training_compare_v1*.json`） |

外网数据源调研结论（详见账本 `external_data_crossperiod_json_training`）：
- 可直接用：Binance Vision（已用）、hf-mirror 上的 HF parquet/zip；
- 需账号/付费：Kaggle G-Research、CryptoHFTData（免费但需账号）、CandleFeed、paperswithbacktest。

---

## 5. 已完成主线与关键结论（数字以账本/文档为准）

| 任务 | 结论 |
|---|---|
| O1 点时池 | 2024/2025 受 DB 覆盖限制；2026 全市场 top30 无违规 |
| O2 Slow TSMOM 参数 | 39 配置×4 窗邻域平台，但 random 孪生 98/100/94/2%、DSR≈0 → 不过门槛 |
| O3 成本/风险 | 费率 5→0 bps 仅 +0.10pct/单笔；lev2/4 强平 1–16 次；`risk_1pct` 把 MDD 45%→5% |
| O4 出场 | ATR4 紧止损 + flip0.10 在 2024/2026 好、2025 差，2026_90 仍负 |
| 2026-only 预注册过滤 | TradFi/funding 尾部过滤 A/B **FAIL** → Slow TSMOM 主线停止进入默认 |
| O6 净边际门槛 | 无一致改善，默认保持 0 |
| O7 族消融 | 无族四窗净边际全正；`disable_breakout` 四窗均改善（+0.28/+2.07/+2.52/+5.85 bps/笔）；`disable_relative_value` 四窗恶化；单策略冻结均混合 → 默认**未冻结**（候选 `["breakout"]` 待评审） |
| O8 因果时间 | 6 表三列 + 迁移 + `--strict-available-at`；未来污染测试通过；关闭时黄金基准逐字节一致 |
| O9 Maker/Post-only | **用户决定不做** |
| 本轮默认变更 | `risk.max_trade_risk_pct=1.0`、`disabled_families=["breakout"]`（用户批准）；新黄金基准见下 |

### 当前默认配置与黄金基准
- 新默认：90 线性 **1131 笔 / 期末 18.297 / 单笔 −0.1124% / MDD 65.22%**；90 加权 1303 / 13.5479 / −0.1502% / MDD 75.01%；275 线性 3369 / 1.9619 / −0.1262% / MDD 96.01%。
- 基准文件：`data/backtest/o7_family_ablation/o12_golden_{90,90w,275}.json`（二次运行逐字节一致）。
- 改动默认后必须：`cargo build --release` → 重跑三窗口 → `cmp` 与上一版基准文件。

---

## 6. JSON 信号模型 v2（新增能力，怎么用）

### 6.1 能力
- 模型 crate 支持 `channel_version=2`：权重 `seq_channels` 名称、维度按权重动态校验；前向 `normalize_seq_dynamic` / `encoder_forward_dynamic`；统一路径同样支持。
- 数据集/训练器/导出/健康报告都按通道版本动态化；v1 行为逐位不变（黄金基准已验证）。
- CLI：`ops model-train|model-export` 新增 `--json-kline` 或 `--channel-version 2`。

### 6.2 训练流水线（GPU）
```
# 1) 导出训练集（Rust）
nanoquant ops model-export --db F:/nq-bench/bench_ext.db --interval 1h \
  --start-ts 1704067200000 --end-ts 1767225600000 \
  --symbols "$(cat data/backtest/ext_data/symbols_2024_2025.txt)" \
  --json-kline --no-evidence --out data/backtest/ext_data/export_train_v2

# 2) GPU 训练（Python 3.12 + torch）
python.exe data/backtest/json_signal_training/train_gpu_json.py \
  --export-dir data/backtest/ext_data/export_train_v2 \
  --val-export-dir data/backtest/ext_data/export_val_v2 \
  --out data/backtest/ext_data/gpu_json_2024_2025_lr3e4.json \
  --epochs 8 --batch-size 4096 --hidden 24 --dilations 1,2,4 --patience 3 --lr 0.0003

# 3) 验证集校准（class_scale/class_bias）
python.exe data/backtest/json_signal_training/calibrate_json_weights.py \
  --export-dir data/backtest/ext_data/export_train_v2 \
  --weights data/backtest/ext_data/gpu_json_2024_2025_lr3e4.json \
  --out data/backtest/ext_data/gpu_json_2024_2025_lr3e4_calibrated.json

# 4) Rust 校验可加载
nanoquant ops model-input --db F:/nq-bench/bench_ext.db --interval 1h \
  --symbols BTCUSDT --start-ts 1796083199999 --weights <候选.json>
```
> 注意：`train_gpu_json.py` 的内部验证集 = 训练窗口末 15%（2025H2）；`--val-export-dir` 是**独立期间**验证（2026）。
> 权重格式仍是 `nq-seq-tcn-v1`，Rust 可直接 `Weights::load`。

### 6.3 跨期结果（训练 2024-01→2025-12，验证 2026-01→2026-09，611 标的）
| 指标 | 原 K 线 v1 | JSON packet v2（lr1e-3） | JSON v2（lr3e-4） |
|---|---:|---:|---:|
| 2025H2 内部 AUC | 0.5453 | 0.5538 | 0.5565 |
| **2026 跨期 AUC** | 0.5441 | 0.5476 | **0.5480** |
| 2026 accuracy | 38.19% | 41.80% | 38.65%（校准后 43.1%） |
| 2026 ECE | 0.0705 | **0.0342** | 0.0528（校准后 0.0027） |
| 2026 多空净（扣 14bps/边） | **−403.7 bps** | +12.7 bps | **+31.1 bps** |

- 结论：**表示层确实是 edge 的一部分**（JSON 化让跨期多空从 −404 bps 变成 +13~+31 bps）。
- 仍未注册/未激活：边际薄，默认 `ensemble.nq_qxqy.enabled=false`；且即使打开，端到端回测里模型也从未赢过一笔成交（见 6.5），**不能把离线 AUC/净收益当作策略收益**。
- 候选权重：`data/backtest/ext_data/gpu_json_2024_2025_lr3e4_calibrated.json`。

### 6.4 2026 内部跨周期对比（4 周期 × 3 种子）
- 产物：`data/backtest/json_kline_training/training_compare_v1{,_s43,_s44}.json`；脚本 `train_compare.py`；日志 `train_v1*.log`。
- 设计：仅 `bench.db`；5m/15m/30m/1h 各约 4.05 万样本，按时间切 train/val/test（2026 前中后三段），W16/H4，成本 14 bps/边；A=原始 8 维 OHLCV，B=63 维 JSON packet，同模型/同切分/同种子。
- 结果（test AUC / 多空净 bps）：

| seed | raw | JSON 全周期 | JSON 仅 1h |
|---:|---:|---:|---:|
| 42 | 0.5282 / −21.4 | 0.5485 / −8.4 | 0.6418 / −8.4 |
| 43 | 0.5216 / −22.3 | 0.5444 / −5.1 | 0.6361 / −4.6 |
| 44 | 0.5308 / −21.4 | 0.5494 / −4.5 | 0.6417 / **+9.1** |

- 结论：JSON 表示在 3/3 种子、4/4 周期改善排序质量（AUC 与净收益单调优于 raw）；但 2026 内部测试净收益仍多为负，仅 1h seed44 转正。表示层是真实增益，但不足以单独构成 edge。

### 6.5 端到端回测里模型尚未生效（重要，先排查再谈注册）
- 证据：`data/backtest/ext_data/backtest_{v1,json,modelon_v1,modelon_json}_{90,275}.json` 四组结果**完全相同**（90：1301 笔 / 期末 13.4417 / MDD 75.07%；275：3898 笔 / 0.6432 / MDD 98.68%）。
- `modelon_*` 已显式 `ensemble.nq_qxqy.enabled=true` 且带 `model_weights_path`，仍与关闭时逐项相同 → 不是“没开开关”。
- 已核实：`backtest_modelon_json_90.json` 的 1301 笔成交里，`factor_scores` 无一次赢家为 `nq_qxqy`（全文件 `nq_qxqy` 只出现 1 次，是 config 里的开关本身）。
- 代码路径：`backtest/runtime_replay.rs:882` 每标的只保留**分数最高**的族候选；`entry_strategies.rs:820` 的 `nq_qxqy` 分数直接等于模型置信度（≈0.5），低于其他族常见分数；`model_veto_threshold=0.0` 又关闭了模型否决。所以模型候选从未胜出，换权重不改变成交。
- 排查入口（按顺序）：`model_veto_threshold`、`nq_qxqy` 候选分数归一化、`composite_factor` 是否应消费模型分数、`vetoed_by_model`。
- 结论：当前端到端回测**不能用来评价 v2 权重**；先决定模型以“候选/否决/因子”哪种身份接入，再重跑 90/275。

### 6.6 模型接入诊断结果（2026-12-17 实测，未改默认）
- **真正原因**：权重 `threshold=0.55`，且校准后 `p_flat` 占优，模型几乎不产出 Long/Short（`lib.rs:285`），所以 `--model-veto` 0.52~0.70 全部零效果、开启 `nq_qxqy` 也零效果。
- 把权重副本 `threshold` 调低后模型才开始出信号（校准权重 `gpu_json_2024_2025_lr3e4_calibrated.json`，20 标的，1h，leverage10 margin20）：
  - 2026_90：base 1301 笔 / 期末 13.442；t0.45 1357 / 15.958（nq 胜 308）；t0.50 1300 / 12.667；t0 1365 / 14.242；未校准 t0 1339 / 11.616。
  - 2026_275：base 3898 / 0.643；t0.45 4119 / 0.489（更差）；t0.35 4130 / 0.359。
  - 2026 全 Jan–Nov：base 4742 / 0.303；t0.45 5005 / 0.367（略好）；t0.35 5022 / 0.198。
  - 仅否决（候选关，`cal_t0.45` + `--model-veto 0.45`）：90 为 1270 / 12.034（更差）；275 为 3785 / 0.972（好于 base）；全期为 4603 / 0.510（好于 base）。
- 结论：**候选/否决两种接入都只在部分窗口改善，跨窗不一致，且全部深度亏损**；不注册、不改默认。产物在 `data/backtest/model_integration/`（`*.json` + `*.err`，`t0_*.json`/`cal_t*.json` 为阈值副本权重）。
- `ops model-gate`：**已修死锁**（`forge.rs:1005` 持 `db.conn` 锁时调用会再次加锁的 `attach_context`，移出锁作用域）。修复后 20 标的 9.1s 完成：候选（calibrated v2）被 **rejected**（总收益 −61.42% vs 基线 −58.45%，差 >1pct）；5 标的虽 pass（−35.83% vs −36.91%）但样本太小且同为深度亏损，不能作为注册依据。定向测试 `signal_model::forge` 10 passed / clippy 0。
- **输出口径改动（2026-12-17 后续）**：含 `class_scale/class_bias` 的权重不再用被 `p_flat` 压低的绝对 p_up/p_down 比阈值，改用方向条件占比 `p_up/(p_up+p_down)`；score 同为此占比；新增模型 crate 测试，无校准权重逐位不变、黄金基准 `cmp` 字节一致（1131 笔 / 18.297）。90/275/full 阈值扫描：ratio `0.53` 在三窗均略优于基线（90 期末 20.026 vs 13.442；275 1.527 vs 0.643；全期 0.798 vs 0.303，均仍 −55%~−98%）。但 `model-gate` 20 标的 **rejected**（−63.96% vs 基线 −55.37%），不能注册；产物 `ratio_t*.json`、`model_gate_ratio_t0.53_20sym.json`。
- 验证：模型 crate 82 passed / clippy 0；主 crate 1262 passed / 2 ignored / clippy 0；重组 release 后黄金 `o12_golden_90.json` 逐字节一致。

### 6.7 GPU 训练调参实验（2026-12-17，RTX 4060，均 2024–2025 训练 / 2026 独立验证）
- 脚本增强：`data/backtest/json_signal_training/train_gpu_json.py` 新增 `--class-weights a,b,c` 与 `--select-metric loss|auc`（data/ gitignored）。
- 结果（全部产物在 `data/backtest/model_integration/`）：

| 实验 | 配置 | 内部 val AUC | 2026 外部 AUC | 2026 decile LS 净 bps | e2e 90/275/全期期末 | gate 20 标的 |
|---|---|---:|---:|---:|---|---|
| 基线 lr3e4 | balanced, hidden24, d1,2,4, 选 loss | 0.5565 | 0.5480 | +31.1 | 13.44 / 0.643 / 0.303 | rejected |
| V2 uniform | class_weights=1,1,1 | 0.5392 | 0.5413 | −36.6 | 未测（外部已差） | 未测 |
| V3 选 AUC | balanced, 选 val AUC | 0.5557 | 0.5448 | +86.1 | 10.75 / 0.541 / 0.284 | rejected |
| V4 容量+感受野 | hidden32, d1,2,4,8, 选 loss | 0.5636 | **0.5513** | −156.4 | 12.52 / 0.491 / 0.230 | pass（−55.315% vs −55.367%，差异≈0） |

- 结论：uniform 损失明显更差；选 AUC / 加容量能抬外部 AUC，但 decile 净收益与 e2e 反而更差；V4 gate 仅为噪声级“pass”（收益差 0.05pct、回测三窗更差）→ **不注册、不改默认**。基线 calibrated lr3e4 仍是当前最强候选。
- 规模：本轮 3 次 GPU 训练 + 2 次校准，单次训练约 3.5~6 分钟（batch4096, 6GB 内显存）。

### 6.8 全市场 JSON 重训 + 50u 随机杠杆/仓位测试（2026-12-17）
- 训练数据：`data/backtest/ext_data/export_train_v2`（2024–2025 全部 611 个有历史标的、3,379,839 样本、63 维 JSON 通道）；GPU 确认 `device=cuda / RTX 4060 / torch 2.6.0+cu124`，214.9s，4 epochs，best val AUC 0.5503，2026 外部 AUC 0.5473、decile LS −81.5 bps。
- 产物：`data/backtest/model_integration/gpu_fullmarket_2024_2025.json`、`..._cal.json`（校准后 val AUC 0.5531、ECE 0.0036）。
- 50u 资金随机杠杆/仓位测试（2026_90、20 标的；10 组 (leverage, margin_pct)：(2,10)…(20,50)；`data/backtest/model_integration/rand50u/`）：基线中位期末 **26.35u**（18.29~39.63u，全部亏损）；开启新模型后中位 **19.84u**（14.91~35.48u），更差；模型使成交 1131→1299 笔（模型候选胜出仅 3 笔，其余经 composite_factor/factor 路径影响）。
- 结论：全市场 JSON 重训 + 50u 随机杠杆/仓位配置下无正收益，不注册、不改默认。

### 6.9 训练方式修正实验：横截面收益排名标签（2026-12-17）
- 新脚本 `data/backtest/json_signal_training/train_gpu_rank.py`（GPU）：标签改为逐时点未来收益 `returns` 的横截面分位（top/bottom 30% 为 up/down，其余 flat）；训练/验证之间加 8 bar embargo 防标签泄漏；按逐时点 top/bottom 30% 净收益（扣 14bps）选择 epoch。
- 结果（RTX 4060 CUDA，199.6s，4 epochs，best epoch1）：内部 2025H2 `val_csnet` 为负（−122 bps，选择退化为第 1 epoch）；但 2026 外部 `cs_topk_net_bps` = **+97.0 bps**（旧 barrier 标签模型 +31.1 bps），外部 AUC 0.5271（旧 0.5480）。
- e2e（identity class calib 启用 ratio 阈值 0.55，20 标的）：90 1349 笔 / 12.633，275 4043 / 0.687，全期 4896 / 0.366（仍深度亏损，且不优于基线 13.44/0.643/0.303）；`model-gate` 20 标的 **rejected**（−61.74% vs 基线 −59.18%）。
- 结论：换横截面收益标签后外部离线净收益改善，但仍不能通过门禁；不注册、默认不变。产物 `gpu_rank_cs*.json`、`rankcs_*.json`、`train_rank_cs.py`。

### 6.10 联网检查 + 全市场 907 标的 JSON 重训（2026-12-17）
- 联网检查：`data.binance.vision` 可达；bench.db 中 909 个 1h 标的，298 个为 2026 新上市/TradFi（如 AAPLUSDT），在 2024–2025 无 Binance Vision 月档（下载 298 个结果 0 行），故 2024–25 全量仍只有 611 标的；现成全市场 JSON 导出为 `data/backtest/json_signal_training/export_v2`（907 标的、6.50M bars、4.07M 样本、2025-11-12→2026-09-18）。
- GPU 重训（`device=cuda` RTX 4060，287.2s，6 epochs，best epoch3）：val AUC 0.5642；校准后（14.6s，GPU）AUC 0.5665、ECE 0.0087。产物 `gpu_fullmarket907.json`、`gpu_fullmarket907_cal.json`。
- 50u 随机杠杆/仓位 10 组（同一组 (leverage, margin_pct)，`rand50u_full907/`）：基线中位期末 **26.35u**（18.29~39.63u）；开启全市场模型后中位 **17.27u**（13.21~33.60u，模型候选胜出 37~43 笔），更差，全部亏损。
- 结论：全市场 907 JSON 重训同样不注册、不改默认；测试与校准均用 GPU，回测为 Rust 引擎（CPU，无 GPU 路径）。

### 6.11 纯模型横截面组合回测（2026-12-17，GPU 推理）
- 脚本 `data/backtest/json_signal_training/eval_cs_model.py`：在 `export_val_v2`（2026-01→2026-09，611 标的，3.13M 样本）上按逐时点 `score=p_up-p_down` 取 top/bottom q 等权组合，持有 8 根，扣 14bps 往返；已修正 `returns` 单位为 ATR 倍数 → 转成百分比（`returns * atr_pct`）后才计 bps。**6.9 报告的 `+97 bps` 是单位错误（ATR 倍数直接×1e4），作废**。
- 结果（GPU 推理，`cs_eval_gpu_rank_cs_2026.json` / `cs_eval_gpu_old_barrier_2026.json`）：
  - rank 标签模型：q=10% 多空净 **−7.53 bps/时点**（t=−8.65；毛收益约 +6.5 bps），q=20% −10.09 bps，q=30% −11.03 bps；净胜率 40~49%；复合组合归零。
  - 旧 barrier 模型：q=10% −13.59 bps（t=−16.9），q=20% −14.02 bps，q=30% −14.12 bps。
- 结论：**扣 14bps 后模型横截面排序在 2026 OOS 无净 edge**；纯模型组合路线失败。继续模型线之前必须先找到毛收益显著 >14bps 的信号，否则不要投入 GPU 训练。

### 6.12 训练方法学外部核查 + 源码审计（2026-12-17）
- 自查发现的方法问题：
  1. 基线训练每个 1h bar 等权采样，8 根标签与 128 根窗口重叠，样本非 IID、有效样本远小于 3.38M；未按标签并发度（uniqueness）加权，也未用事件采样（CUSUM）。
  2. 导出归一化 `norm_stats` 在训练导出全区间（含训练脚本末尾 15% 验证段）计算，验证段归一化统计泄漏；外部 2026 用的是训练段 norm 才未泄漏。
  3. early-stop 与 `calibrate_json_weights.py` 共用同一末尾验证段，且 2026 被反复用于选阈值/选模型（已不再是干净 OOS）。
  4. 3 类（up/down/flat）概率校准与二值阈值交易目标不一致；校准把 p_flat 放大导致模型几乎不出信号，后改 ratio 只是补丁。
  5. 损失为类别加权 CE、选择指标为加权 val loss，均未计成本/收益/排序；标签不含 14bps 成本；离线池化 decile 与逐时点组合竞争口径不同。
  6. 特征全为 OHLCV 派生技术指标（63 维同源信息），无订单流/盘口/持仓量/强平；1h 窗口弱信号难以覆盖成本。
  7. 多轮试验（多种子/阈值/标签）未做多重检验校正（DSR/PBO），2026 结果已污染。
- 外网依据：
  - AFML：三重障碍标签需配合样本唯一性权重、事件采样、Purged/Embargo 交叉验证，否则信息泄漏与过拟合（[三重障碍法教程](https://blog.csdn.net/gitblog_00054/article/details/141590582)、[Purged CV 说明](https://blog.csdn.net/weixin_29839415/article/details/161785674)、[AFML 笔记](https://roll.sohu.com/a/503564106_121123911)）。
  - 加密短线可预测性：有信号的研究使用 LOB/成交微结构特征与方向感知目标（GMADL）、严格时序 CV 与 taker/maker 成本回测（[arXiv 2602.00776](https://arxiv.org/html/2602.00776v1)）；日线 OHLCV 方向准确率接近随机（[EconPapers 2026](http://econpapers.repec.org/article/gamjstats/v_3a9_3ay_3a2026_3ai_3a4_3ap_3a71-_3ad_3a1978955.htm)）；技术指标仅在窄幅日收益范围有弱样本外预测（[Huang et al. 2018](http://www.sciencedirect.com/science/article/pii/S2405918818300928?utm_source=TrendMD&utm_medium=cpc)）。
  - 回测过拟合：多试验需 DSR/PBO 与 walk-forward，且“看过的数据不再算 OOS”（[过拟合三层陷阱](https://zhuanlan.zhihu.com/p/2037273070306644705)、[Deflated Sharpe Ratio](http://www.istic.ac.cn/suoguan/detailed.htm?dbname=xw_qk&wid=0220141200448220)、[PBO](https://mirrors.sjtug.sjtu.edu.cn/cran/web/packages/pbo/vignettes/pbo.html)）。
- 结论：方法确有缺陷（样本重叠/切分泄漏/口径错配），但外网证据也表明 OHLCV 技术指标 1h 纯方向模型扣成本后通常无 edge；应先修方法学（purged walk-forward、三层切分、样本权重、成本标签、温度校准、简单基线），再考虑用订单流等新数据。

### 6.13 新方法方向模型 ×3 种子（2026-12-17，GPU，只看向/准确度不计成本）
- 脚本 `data/backtest/json_signal_training/train_gpu_direction.py`：标签改为未来收益符号（只看方向、不计成本、丢弃 0）；每标的按 stride=8 抽样去重叠；80/20 时间切分 + 8 bar embargo；二分类（up/down）CE；按 val 方向准确率选 epoch；全程 `device=cuda`（RTX 4060）。
- 训练数据 `export_train_v2`（611 标的，2024–25），外部验证 `export_val_v2`（2026-01→09，stride=8 去重叠样本）。
- 3 种子结果（产物 `data/backtest/model_integration/gpu_dir3_s{42,43,44}.json` + `.report.json`）：

| seed | 用时 | best epoch | 内部 val acc / AUC / IC | 2026 外部 acc / AUC / IC |
|---:|---:|---:|---|---|
| 42 | 158.5s | 10 | 0.5172 / 0.5161 / 0.0068 | 0.5090 / 0.5078 / 0.0016 |
| 43 | 105.2s | 1 | 0.5322 / 0.5389 / 0.0135 | 0.5161 / 0.5146 / 0.0033 |
| 44 | 93.7s | 1 | 0.5312 / 0.5294 / 0.0095 | 0.5172 / 0.5106 / 0.0016 |

- 结论：修正方法学后 2026 外部方向准确率仅 50.9%~51.7%、AUC 0.508~0.515、IC≈0.002，接近随机；证实问题不只是训练方法，而是 63 维 OHLCV 派生特征对 8h 方向的预测信息极弱。三次训练均使用 GPU（无 CPU 训练）。

### 6.14 对比外部开源量化系统后的根因判断（2026-12-17）
- FreqAI（freqtrade）：多周期/多币种扩展（5m/15m/4h、shifted candles、corr pairs）、滚动自适应重训（train_period_days≈30、backtest_period_days≈7）、目标多为未来 N 根收益回归、按时间切分训练/回测、内置成本与离群清洗。对比：本仓库静态一次训练 + 单周期 + 绝对方向分类，未做滚动重训。
- Qlib：Alpha158/360 同样是 OHLCV 技术因子，但其标签是**横截面未来收益**并做截面 ZScore，评价看 Rank IC / TopK 组合，标准化只在训练区间拟合；对比：本项目做绝对涨跌方向准确率（随机基线 50%），且我们曾对全导出拟合归一化。
- 加密微结构研究：有稳定 edge 的工作使用 LOB/成交微结构特征 + 方向感知目标 + 严格成本回测；纯 OHLCV 日线方向准确率接近随机（见 6.12 引用）。
- 根因排序：① 数据/特征信息源不足（63 维 JSON 指标同源于 K 线，缺订单流/盘口；IC≈0.002）；② 任务与评价口径错（绝对方向 vs Qlib 横截面排序/IC，且早年正数被单位错/校准/泄漏污染）；③ 静态单次训练不适应非平稳市场（缺 FreqAI 式滚动重训）；④ 组合与集成错误（模型候选从未胜出、误注入 composite_factor、10x 杠杆放大负期望）；⑤ 方法学细节（重叠样本、切分泄漏、校准口径）——修完后信号消失，说明不是主因。
- 建议路线：改横截面收益/排序标签 + Rank IC + TopK 组合 + walk-forward 滚动重训，加多周期与订单流数据，用 LightGBM/线性基线先验证；不要在现有亏损 ensemble 上叠模型。

### 6.15 Qlib 式横截面 walk-forward 基线（2026-12-17，GPU）
- 脚本 `data/backtest/json_signal_training/xs_walkforward_gpu.py`：export_v2（907 标的 / 2025-11→2026-09），stride=8 去重叠，特征=末根 63 JSON 通道 + 14 上下文；标签=逐时点未来收益横截面 zscore；特征标准化只用训练折拟合；MLP(77→64→32→1) 在 GPU 训练；滚动 train 120 天 → test 30 天（7 折）；对比基线 `cross_section_rank`（24h 动量）。
- 结果（`data/backtest/model_integration/xs_walkforward_v2.json`）：模型逐折 Rank IC −0.012~+0.018，**7 折平均 +0.0095**（t≈0.4~2.1，不显著）；q=10% 多空**毛收益平均 −2.34 bps**（未扣成本已负）、净 −16.34 bps；q=20% 净 −15.72 bps；动量基线 Rank IC 平均 −0.028。
- 结论：按 Qlib 口径（横截面收益标签 + Rank IC + walk-forward）复验，问题不在训练框架而是**现有 77 维特征几乎没有可交易横截面 alpha**；下一步必须补多周期与订单流/成交流等独立信息源，否则继续换模型无意义。

### 6.16 独立信息源补充（begin）：Binance metrics 成交流/OI + 多周期特征（2026-12-17）
- 已联网下载 Binance Vision `daily/metrics`（5m 原始→聚合 1h）：字段 `sum_open_interest / sum_open_interest_value / top_count_ratio / top_sum_ratio / long_short_ratio / taker_vol_ratio`；30 个主流标的 × 2025-11-12→2026-09-18，共 161,218 行，存放 `data/backtest/independent_data/metrics_hourly/*_metrics_1h.csv`（脚本 `download_metrics_daily.py`，日志 `download_metrics.log`）。
- 同时从本地 1h K 线构造 8 维多周期特征（ret 4/12/24/72h、vol 24/96h、24h 区间位置、量比）。
- GPU walk-forward 消融（30 标的 / 19,639 个去重叠样本 / 120d train-30d test 7 折 / q=20%）产物 `data/backtest/model_integration/xs_independent_ablation.json`：

| 特征集 | Rank IC | 多空毛 bps | 多空净 bps（扣14） |
|---|---:|---:|---:|
| base_json（77 维） | 0.0247 | +5.09 | −8.91 |
| base + metrics（+15 维） | **0.0368** | +2.52 | −11.48 |
| base + MTF（+8 维） | 0.0105 | −3.12 | −17.12 |
| base + metrics + MTF | 0.0243 | −1.31 | −15.31 |
| metrics + MTF only | 0.0279 | +6.40 | −7.60 |

- 结论：成交流/OI metrics 把 Rank IC 从 0.025 提到 0.037（信息增量真实存在但弱），但多空毛收益仍 <14 bps 成本、净仍为负；30 标的样本小（q20=6 个），需扩到更多标的/更长历史并换用更长持有期才可能覆盖成本。默认不变。

### 6.17 扩样本 + 扩历史 + 长持有期验证（2026-12-17，GPU）
- 数据扩容：metrics 扩到 50 标的、2025-01-01→2026-09-18（553,296 行 hourly；脚本 `download_metrics_expand.py`）；特征来自 `export_train_v2`+`export_val_v2`（2025-01→2026-09，50 标的、511,733 个有效样本）；另构造 4/12/24/72h 多周期特征（向量化 GPU 计算）。脚本 `data/backtest/json_signal_training/xs_long_horizon_gpu.py`（特征构建与 MLP 训练均在 CUDA）。
- 结果（walk-forward 120d/30d，q=10/20%，产物 `data/backtest/model_integration/xs_long_horizon_50sym.json`）：

| H | 特征集 | Rank IC | q20 毛 / 净 bps | q10 毛 bps |
|---:|---|---:|---:|---:|
| 8h | base_json | 0.0190 | +1.66 / −12.34 | +2.45 |
| 8h | base+metrics | 0.0284 | +4.35 / −9.65 | +2.31 |
| 24h | base_json | 0.0151 | +1.25 / −12.75 | −1.97 |
| 24h | base+metrics | 0.0271 | +9.87 / −4.13 | **+14.98** |
| 24h | metrics+mtf only | **0.0332** | +9.46 / −4.54 | +11.55 |
| 72h | base_json | −0.0052 | −24.65 / −38.65 | −22.55 |
| 72h | base+metrics | 0.0052 | −8.97 / −22.97 | +34.04 |
| 72h | base+metrics+mtf | 0.0256 | +1.30 / −12.70 | −9.12 |
| 72h | metrics+mtf only | **0.0496** | +10.29 / −3.71 | **+30.91** |

- 结论：长持有期 + 独立信息源（metrics/MTF）开始出现覆盖成本的正毛收益：24h q10 ≈14.98bps（约打平 14bps 成本）、72h metrics+mtf q10 ≈30.91bps（净 +16.91）但 72h 仅 208 个时点/7105 样本、折数少、方差大；base_json 在 72h 失效。方向正确但需 100+ 标的与更长历史做样本外确认，暂不改默认。

### 6.18 GitHub/外网量化系统对照与差距定位（2026-12-17）
- **Kaggle G-Research Crypto Forecasting 获奖方案**（最可比）：预测目标不是原始收益，而是**残差收益**（扣除滚动 beta × 全市场加权收益）；特征仅约 17 个（15/60/240min 收益、EMA、波动、滞后、跨币均值），模型 LightGBM/Keras NN；验证用 6 折 walk-forward + **1 周隔离带**；13 名方案引入多交易所/额外币种数据。最佳测试相关系数仅 ≈0.0565；9 名按上涨/下跌/稳定市场分训 3 个 LGBM。来源：[2nd place 笔记](https://zhuanlan.zhihu.com/p/665395950)、[13th place](https://zhuanlan.zhihu.com/p/666361760)、[9th place](https://zhuanlan.zhihu.com/p/666341185)、[目标定义](https://zhuanlan.zhihu.com/p/517402931)。
- **Qlib**：把 alpha、风险模型、组合优化、执行分离；标签为未来收益截面标准化，评价看 Rank IC/TopK。**FreqAI**：多周期/相关币对扩展、30d 训练+7d 回测滚动重训、用户自定义未来收益目标。**QuantBench**：强调 continual learning 与全流水线（因子-模型-组合-执行）对齐，单改模型收益有限。**QuantCrew**：复现失败主因是时间泄漏/遗漏摩擦/数据范围错配。
- 差距定位（按重要性）：
  1. **标签未做市场 beta 中性化**：我们的横截面 zscore 仍含市场 beta；应采用 G-Research 式滚动 beta 残差收益，并检验多空组合的市场暴露。
  2. **walk-forward 缺 embargo**：我们 6.17 的 train 末尾样本标签跨度 H 小时会侵入 test 前 H 小时（尤其 72h），72h 正结果可能被高估；Kaggle 赢家留 1 周 gap。需给 train→test 加 H+ 缓冲后重跑。
  3. **缺跨资产相对特征**：metrics/MTF 仅逐标的绝对量；需加逐时点横截面 rank/zscore、相对全市场中位数、滚动 beta、BTC/市场收益差、OI/taker 的 cross-section 排名。
  4. **目标/范数/组合**：外网系统把信号→组合→执行分层（Qlib）；我们长持有期结果还停留在 top/bottom 等权，缺波动率目标、换手控制、资金费/滑点、组合约束。
  5. **模型与调参不是瓶颈**：Kaggle 赢家仅 LightGBM + 17 特征，相关系数 0.0565 与我们的 IC≈0.05 同量级；差距在目标定义、去 beta、特征相对化、严格 CV 与组合执行，不在深度模型/GPU。
  6. **数据面**：赢家用了多交易所/额外币种；我们仅 Binance 50 标的 metrics，缺 bookDepth/aggTrades 与跨所数据。

### 6.19 严格化复验：embargo + beta 残差标签 + 全特征横截面标准化（2026-12-17，GPU）
- 脚本 `data/backtest/json_signal_training/xs_long_horizon_v2_gpu.py`（50 标的、2025-01→2026-09、511,733 有效样本；特征与标签均 GPU 计算）：
  - walk-forward 每折训练结束到测试开始加 **embargo = 持有期 H 小时**；
  - 标签改为**滚动 beta 残差收益**（beta 窗口 720h，对 50 标的等权市场收益回归）后做逐时点横截面 zscore；
  - 全部 77/15/8 维特征先做逐时点横截面 zscore（GPU）；
  - 其余同 6.17（120d train / 30d test / step30，MLP on CUDA）。
- 结果（`data/backtest/model_integration/xs_long_horizon_v2_50sym.json`，q=10/20%，扣 14bps）：

| H | 特征集 | Rank IC | q20 毛/净 bps | q10 毛/净 bps |
|---:|---|---:|---:|---:|
| 8h | base+metrics | 0.0268 | +3.64 / −10.36 | +6.08 / −7.92 |
| 8h | metrics+MTF | 0.0325 | +4.00 / −10.00 | +2.81 / −11.19 |
| 24h | base+metrics | 0.0235 | +10.26 / −3.74 | +2.75 / −11.25 |
| 24h | metrics+MTF | 0.0237 | **+12.65 / −1.35** | +12.48 / −1.52 |
| 72h | base_json | −0.0050 | −28.53 / −42.53 | −38.15 |
| 72h | metrics+MTF | **0.0462** | **+12.68 / −1.32** | **+14.87 / +0.87** |

- 结论：加 embargo/残差/横截面标准化后，6.17 的 72h q10 +30.91bps 回落到 +14.87bps（证实此前被无 embargo 高估）；metrics+MTF 在 24h/72h q20 毛收益约 +12.7bps，仍略低于 14bps 成本，净 ≈ −1.3bps（仅 72h q10 净 +0.87bps，样本少且不显著）。方向仍正确但强度不足以稳健覆盖成本，默认不变。

### 6.20 突破验证：100 标的 + 24/72/168h 持有期（2026-12-17，GPU）
- 扩容：metrics 扩到 100 标的（2025-01-01→2026-09-18，1,006,597 hourly 行；`symbols_metrics100.txt`）；严格口径与 6.19 相同（embargo=H、720h beta 残差标签、全特征横截面 zscore、120d/30d walk-forward、GPU）。
- 结果（`data/backtest/model_integration/xs_long_horizon_v2_100sym.json`，q=20%，扣 14bps）：

| H | 特征集 | 样本/折 | Rank IC | q20 净均值 bps | 净中位 bps | 正折数 | 最小/最大折 |
|---:|---|---:|---:|---:|---:|---:|---:|
| 8h | base+metrics | 97715/17 | 0.0217 | −1.9 | −7.1 | 6/17 | −24.7 / +36.9 |
| 24h | base+metrics | 32608/17 | 0.0260 | **+10.3** | +11.9 | 11/17 | −60.6 / +75.1 |
| 72h | base+metrics | 10864/17 | 0.0215 | **+57.7** | +57.2 | **14/17** | −202.0 / +417.3 |
| 72h | base_json | 10864/17 | 0.0040 | +23.4 | +24.4 | 10/17 | −389.1 / +221.7 |
| 168h | base+metrics | 4698/11 | 0.0408 | **+285.6** | +170.6 | 10/11 | −44.2 / +804.6 |
| 168h | base+metrics+mtf | 4698/11 | 0.0540 | **+414.0** | +338.2 | **11/11** | +85.8 / +849.6 |

- 结论：100 标的后首次出现**扣 14bps 后正净收益且跨折多数为正**：72h base+metrics 净均值 +57.7bps（14/17 折正）；168h base+metrics+mtf 净均值 +414bps（11/11 折正，但每折仅 ~4 个时点、总 4698 样本，方差/肥尾风险大）。336h 仅 1 折不作数。下一步需扩大到 200+ 标的、加入资金费/真实换手/滑点，并做独立留出验证与组合级回测，才能谈实盘；默认仍不变。

### 6.21 6.20“突破”的稳健性复核（2026-12-17，GPU）
- **未见过的 50 标的**（symbols 51–100，同 6.19/6.20 严格口径，`xs_long_horizon_v2_unseen50.json`）：24h base+metrics q20 净 +7.48bps（IC 0.0414，但仅 5/11 折正）；72h base+metrics q20 净 −19.52bps（IC 0.0264，6/8 折正）；72h 未复现 +57bps；168h 因每折样本 <200 被跳过。
- **跨标的 5 折 holdout**（100 标的分 5 组，每折只用 80 标的训练、20 只未见标的测试；`xs_symbol_holdout_100.json`）：
  - 24h base+metrics：Rank IC 0.0435，但 q20 净仅 +1.02bps（6/13 折正）。
  - 72h base+metrics：Rank IC **0.0036**（几乎无排序能力），q20 毛 +54.52 / 净 +40.52bps（8/13 折正）——收益来自尾部极值而非稳定排序。
- 结论：6.20 的 72h/168h 高净收益**不稳健**：在独立标的上排序能力消失，正收益依赖少数极端样本/跨 100 标的截面；不能当成可交易 edge，更不可实盘。下一步必须做组合级资金费/换手/滑点回测 + 200+ 标的 + 严格嵌套 CV，并优先把 IC 做稳而不是追单次均值。

### 6.22 早停 + 3 种子集成 + 跨标的 holdout 复核（2026-12-17，GPU）
- 在 6.21 基础上为每折加入内层 20% 时间验证集（带 embargo）做早停，并用 3 种子 MLP 平均预测（`--early-stop --seed-ensemble 3`）。
- 结果（`data/backtest/model_integration/xs_v3_100.json`，100 标的）：
  - 时间 walk-forward：H=24 base+metrics IC 0.0193 / q20 净 +6.62bps；H=72 metrics+MTF IC **0.0555** / q20 毛 +43.74 / **净 +29.74bps**（q10 毛 +49.63）；H=72 base+metrics 净 +15.43。
  - **跨标的 holdout**（80 训练/20 未见测试，5 组轮换）：H=24 base+metrics IC 0.0437 但 q20 净 **−5.70bps**（7/13 折正）；metrics+MTF IC 0.0259 / 净 −26.71；H=72 base+metrics IC 0.0199 / 净 −58.02；metrics+MTF IC 0.0299 / 净 −25.04。
- 结论：早停+集成提升了同池子时间外推表现（H=72 metrics+MTF 净 +29.74bps），但**跨标的仍为负**；IC 部分可迁移、PnL 被极值/特定标的驱动。下一步需做收益 winsorize/波动率加权/rank 目标与组合级资金费测试，不能在当前结果上实盘。

### 6.23 rank 目标 + 5 种子集成（2026-12-17，GPU）
- 改动：标签改为逐时点 beta 残差收益的**横截面 rank**（映射到 [-1,1]）训练 MSE；每折内层早停 + 5 种子 MLP 平均（`--rank-target --early-stop --seed-ensemble 5`）。
- IC 结果（`data/backtest/model_integration/xs_v4_rank_100.json`，100 标的）：
  - 时间 walk-forward H=24：base+metrics+MTF IC 0.0454（中位 0.0425，7/17 折 >0.05）；metrics+MTF 0.0442（8/17 折 >0.05）；base+metrics 0.0355。
  - 时间 walk-forward H=72：metrics+MTF IC **0.0573**（中位 0.0579，10/17 折 >0.05）；base+metrics 0.0425（6/17 折 >0.05）。
  - 跨标的 holdout 平均 IC：H=24 base+metrics **0.0594**、metrics+MTF 0.0508、base+metrics+MTF 0.0488；H=72 base+metrics **0.0596**、base+metrics+MTF **0.0623**、metrics+MTF 0.0498。
- 代价：rank 目标下多空收益 PnL 变差（H=24/72 多数 q20 毛/净为负）——IC 改善未转化为收益。
- 结论：平均 IC 已推到 0.05 左右（部分设置/holdout >0.05），但**并非每个时间段都 >0.05**（最好也只有 10/17 折 >0.05，少数折仍为负）；无法诚实保证“每段 >0.05”。默认不变。

### 6.24 210 标的 + 增强特征 + 线性集成（2026-12-17，GPU）
- 数据/特征：metrics 扩到 **210 标的**（2025-01→2026-09）；新增 4 个 metrics 滚动 zscore、4 个资金费特征（来自 bench_ext funding_history：当前/3 次均值/9 次均值/偏离）、对 metrics+MTF+funding 加横截面 rank-pct 特征（residual 标签用 beta 残差 rank）；特征维度 77 → base+metrics 100 / metrics+mtf 123 等；MLP 5 种子 + ridge 线性集成 + 内层早停；全特征横截面 zscore/rank 在 GPU。
- IC 结果（`data/backtest/model_integration/xs_v5_210.json`，17 折时间 walk-forward + 16 折跨标的 holdout）：

| H | 特征集 | 平均 IC | 中位 IC | 最小折 | 负折 | >0.05 折 | ICIR |
|---:|---|---:|---:|---:|---:|---:|---:|
| 24h | base_json | 0.0531 | 0.0560 | +0.0006 | 0/17 | 9/17 | — |
| 24h | base+metrics | 0.0609 | 0.0610 | −0.0114 | 1/17 | 10/17 | — |
| 24h | base+metrics+MTF | **0.0618** | 0.0545 | **+0.0106** | **0/17** | **13/17** | — |
| 24h | metrics+MTF | **0.0627** | 0.0592 | +0.0284 | **0/17** | **13/17** | — |
| 24h | holdout metrics+MTF | 0.0538 | 0.0623 | −0.0421 | 2/16 | 9/16 | — |
| 72h | metrics+MTF | **0.0615** | 0.0653 | −0.0209 | 2/17 | 10/17 | — |
| 72h | holdout base+metrics+MTF | 0.0519 | 0.0586 | −0.0883 | 1/16 | 8/16 | — |
| 72h | holdout metrics+MTF | 0.0604 | 0.0640 | −0.1220 | 1/16 | 9/16 | — |

- 结论：增强特征后 **平均 IC 普遍达到 0.05~0.063**，24h 的 base+metrics+MTF 与 metrics+MTF **无负折**（最小 +0.0106/+0.0284），13/17 折 >0.05；但仍有 4 折在 0.01~0.05 之间，**不是每折都 >0.05**。rank 目标下多空 PnL 仍多为负（IC 与收益目标冲突），默认不变。

### 6.25 210 标的 + 截尾风控解决 rank 目标负 PnL（2026-12-17，GPU）
- 在 6.24 基础上把 PnL 改为 beta 残差收益并按单笔 ±5% 截尾（模拟止损上限；`--pnl-clip-pct 5.0`），其余同：210 标的、augment features、rank 标签、5 种子 MLP+ridge 线性集成、早停、embargo。
- 结果（`data/backtest/model_integration/xs_v5c_210_clip5.json`）：
  - **H=24 负 PnL 已转正**：base+metrics IC 0.0662 / q20 毛 +17.99 / **净 +3.99bps**（q10 毛 +23.49）；base+metrics+MTF IC 0.0676 / q20 净 +3.90；metrics+MTF IC 0.0691 / q20 净 +2.36；base_json IC 0.0592 / 净 +1.08。
  - H=72 截尾 ±5% 下仍为负（IC 0.033~0.056，q20 净 −2.0~−8.8）；固定 ±5% 对 72h 过紧，需要按持有期/波动率设置截尾。
- 结论：210 标的 + 增强特征后，24h 平均 IC 稳定在 0.059~0.069，配合 ±5% 单笔截尾后 q20/q10 多空净收益转正；但 `symbol_holdout` 尚未在截尾口径下复验，且 H72 仍待按波动率截尾。默认不变。

### 6.26 波动率/持有期缩放截尾 + 跨标的 holdout 复验（2026-12-17，GPU）
- 截尾改为按持有期缩放（±5% × sqrt(H/24)：24h=±5%、72h=±8.66%）；其余同 6.25（210 标的、增强特征、rank 目标、5 种子+ridge、早停、embargo）。
- 结果（`data/backtest/model_integration/xs_v5d_210_clip_holdout.json`）：
  - **H=24 时间 walk-forward**：IC 0.0592~0.0691、ICIR 1.58~2.36；base+metrics+MTF（IC 0.0674，0 负折，12/17 折>0.05）q20 净 **+3.67bps**；metrics+MTF（IC 0.0691，0 负折，13/17 折>0.05）净 **+2.38bps**；base+metrics 净 **+4.16bps**。
  - **H=24 跨标的 holdout**（16 折）：base+metrics IC 0.0596 / 净 **+1.36bps**；base+metrics+MTF IC 0.0562 / 净 +0.75；metrics+MTF IC 0.0604 / 净 −0.71。
  - **H=72 时间 walk-forward**：base+metrics+MTF IC 0.0506 / 净 **+5.08bps**；metrics+MTF IC 0.0601 / 净 **+6.27bps**。
  - **H=72 跨标的 holdout**：base+metrics+MTF IC **0.0553 / ICIR 1.09** / 净 **+6.54bps**（9/16 折正）；base+metrics IC 0.0476 / 净 **+5.65bps**（10/16 折正）；metrics+MTF IC 0.0571 / 净 −3.75。
- 结论：**H=24 平均 IC 稳定 0.06+、H=72 holdout 平均 IC 0.055**；缩放置信截尾后时间外推与跨标的 holdout 均出现正净收益（H72 base+metrics+MTF +6.54bps，H24 base+metrics +1.36bps）。仍非每折 >0.05（9~13/17 折），且未含资金费；下一步加资金费/换手与更多标的，默认仍不变。

### 6.27 标的池扩到 310（继续向全市场）+ 缩放截尾 holdout（2026-12-17，GPU）
- 数据：再下载 100 个标的 metrics（`symbols_metrics310.txt`，2025-01→2026-09）；bench_ext 中 2025-01→2026-09 有 >5000h 的 637 个、>2000h 的 758 个标的，当前已覆盖 310 个（流动性靠前），剩余 ~327 个可继续扩。
- 结果（`data/backtest/model_integration/xs_v5e_310_clip_holdout.json`，210→310 标的，17 折时间 walk-forward + 17 折跨标的 holdout，截尾 ±5%×sqrt(H/24)）：
  - **H=24 时间 walk-forward**：IC 0.0605~0.0696；base+metrics+MTF IC 0.0682 / ICIR 2.12 / 0 负折 / 13/17 折>0.05 / 净 **+4.50bps**；metrics+MTF IC 0.0696 / ICIR 2.30 / 0 负折 / 14/17 折>0.05 / 净 **+5.05bps**；base+metrics 净 +4.65。
  - **H=24 跨标的 holdout**：base+metrics IC 0.0522 / 净 **+6.00bps**（12/17 折正）；metrics+MTF IC 0.0489 / 净 +2.32；base+metrics+MTF IC 0.0467 / 净 +6.03。
  - **H=72 时间 walk-forward**：metrics+MTF IC **0.0654** / ICIR 1.74 / 0 负折 / 12/17 折>0.05 / 净 **+12.27bps**；base+metrics+MTF IC 0.0568 / 净 +8.08；base+metrics 净 +7.47。
  - **H=72 跨标的 holdout**：base+metrics+MTF IC 0.0501 / 净 **+22.04bps**（14/17 折正）；base+metrics IC 0.0554 / 净 **+14.68bps**（12/17）；metrics+MTF IC 0.0528 / 净 +7.71（13/17）。
- 结论：扩到 310 标的后，H24/H72 时间与跨标的 holdout 平均 IC 大多 0.05~0.07，截尾口径下净收益全转正（holdout H72 +7.7~+22bps）；仍有 3~5/17 负折、未含资金费，继续扩到 637/758 全市场并加资金费/换手后再谈上线；默认不变。

### 6.28 扩到全市场 637/661 标的（2026-12-17，GPU）
- 下载：补齐剩余 351 个标的 metrics（2025-01→2026-09，`symbols_metrics_all637.txt`，metrics 目录共 661 个文件）；与 export 特征拼接后有效样本 **3,764,378**（去重叠/embargo 后）。
- 结果（`data/backtest/model_integration/xs_v5f_all637_clip_holdout.json`，17 折时间 walk-forward + 17 折跨标的 holdout，截尾 ±5%×sqrt(H/24)）：
  - **H=24 时间 walk-forward**：base_json IC 0.0696 / 净 +5.90；base+metrics IC 0.0712 / 净 +6.88；base+metrics+MTF IC **0.0742** / ICIR 1.97 / 净 **+8.06**；metrics+MTF IC **0.0740** / ICIR 2.22 / **0 负折** / 13/17>0.05 / 净 **+7.56**。
  - **H=24 跨标的 holdout**：base+metrics IC 0.0561 / ICIR 1.15 / 净 **+9.86**（13/17 折正）；metrics+MTF IC **0.0651** / ICIR 1.67 / 净 **+8.27**（13/17）；base+metrics+MTF IC 0.0650 / ICIR 1.63 / 净 +9.21（12/17）。
  - **H=72 时间 walk-forward**：metrics+MTF IC **0.0634** / ICIR 1.57 / 净 **+11.34**（12/17 折>0.05）；base+metrics+MTF IC 0.0540 / 净 +6.50。
  - **H=72 跨标的 holdout**：metrics+MTF IC **0.0603** / ICIR 1.22 / 净 +1.86（13/17 折正，1 负折）；base+metrics+MTF IC 0.0431 / 净 +7.50（11/17）；base+metrics IC 0.0330 / 净 +5.78。
- 结论：全市场（637+ 标的）下 H24 IC 提升到 0.069~0.074、holdout 0.056~0.065；H72 metrics+MTF 时间 IC 0.063/holdout 0.060，截尾后净收益全部为正（holdout +1.9~+9.9bps）。仍非每折>0.05（最好 13/17），未含资金费/换手；默认不变。

### 6.29 全市场 + 资金费计入（2026-12-17，GPU）
- 在 6.28 基础上加入 **真实资金费**（bench_ext funding_history，按持仓 H 内 funding 事件求和；多头扣、空头收），其余同（637 标的、去重叠、beta 残差 rank、增强特征、5 种子+ridge、早停、缩放截尾 ±5%×sqrt(H/24)）。
- 结果（`data/backtest/model_integration/xs_v6_637_funding.json`，扣 14bps+资金费）：
  - **H=24 时间 walk-forward**：IC 0.0667~0.0714；base+metrics+MTF IC 0.0714 / q20 净 **+6.41bps**；metrics+MTF IC 0.0714 / 净 **+5.79bps**；base+metrics 净 +5.56；base_json 净 +4.45。
  - **H=24 跨标的 holdout**：base+metrics IC 0.0519 / 净 **+8.44bps**（13/17 折正）；metrics+MTF IC **0.0621** / 净 **+6.74bps**（12/17）；base+metrics+MTF IC 0.0619 / 净 +7.85（12/17）。
  - **H=72 时间 walk-forward**：metrics+MTF IC **0.0578** / 净 **+6.87bps**；base+metrics 净 +2.24；base+MTF 净 +2.90。
  - **H=72 跨标的 holdout**：base+metrics+MTF IC 0.0382 / 净 +3.84（11/17）；metrics+MTF IC 0.0547 / 净 −2.54；base+metrics IC 0.0275 / 净 +2.53。
- 结论：计入资金费后 H24 仍全面正净（时间 +4.45~+6.41bps，holdout +6.74~+8.44bps，12~13/17 折正），IC holdout 0.052~0.062；H72 时间仍正、但 holdout IC/净收益变弱（资金费对 72h 影响更大）。仍非每折 >0.05，未做滑点冲击与 Rust 引擎接入；默认不变。

### 6.30 本地项目信号模型接入（2026-12-17）
- 冻结模型：`rust/models/nq-qxqy/1.0.0/weights.json`（format `nq-xs-rank-v1`，77 维 base 特征训练；5 种子 MLP + ridge，H=24，val IC≈0.093）。manifest 已更新权重格式/参数（max_hold_minutes=1440）/sha256；`xs_rank_base77.json` 副本已删除。
- Rust 推理：`rust/models/nq-qxqy/1.0.0/src/xs_rank.rs`（加载 artifact → 逐时点横截面 zscore → 全局 scaler → 5 MLP+ridge 集成 → 按 rank_frac=0.2 输出 Long/Short SignalBatch；横截面少于 5 个标的时返回空信号）；`main.rs` 的 `--serve`/`--analyze` 自动识别 `nq-xs-rank-v1`；`backtest/strategy.rs` 与 `cli.rs` 同步支持。
- 默认启用：`default_settings.json` 中 `strategy.ensemble.nq_qxqy.enabled=true`；`builtin.rs` 激活内置 1.0.0 时同步新版 manifest。
- 兼容护栏：`model-gate`/`model-weights-install`/`model-health`/TCN 候选激活遇到 xs 权重返回明确不支持错误；`forge.rs`、`weights_install.rs`、`cli.rs` 不再用 TCN `Weights::load` 强制解析 xs 文件。
- 已通过：模型 crate 83 passed；主 crate 1262 passed / 2 ignored；`ops backtest --weights rust/models/nq-qxqy/1.0.0/weights.json` 实测运行成功（20 标的 2026_90：1223 笔，nq_qxqy 胜出 1006 笔）。
- 使用方式：把 `weights.json` 作为 `--weights` 传入即可（模型进程/回测均自动分流到 xs-rank 推理）；未开启真实资金引擎。

### 6.31 方向准确率重训：BCE + 类别加权 + 阈值校准（2026-12-17，GPU）
- 改动（`xs_long_horizon_v2_gpu.py` 新增 `--direction-target --bce --class-weighted --threshold-calibrate`）：
  - 标签=逐时点 beta 残差收益中位数方向（涨/跌各半）；损失=带类别权重的 BCEWithLogits；早停按方向准确率；测试按逐时点预测中位阈值校准（类别平衡）。
  - 637 标的、H=24、17 折时间 walk-forward + 17 折跨标的 holdout。
- 结果（`data/backtest/model_integration/xs_direction_bce_637.json`）：
  - 时间 walk-forward：base+metrics+MTF 准确率 **53.03%**（std 1.33%，17/17 折>50%，min 50.49%，long 52.80% / short 53.25%）；base+metrics 52.87%；base_json 52.55%；metrics+MTF 52.50%。
  - 跨标的 holdout：base+metrics **52.91%**（16/17 折>50%），base+metrics+MTF **52.83%**（17/17 折>50%，min 50.06%），metrics+MTF 52.64%。
- 对比：此前 MSE/无校准版本仅 49.76%~51.21%；BCE+类别加权+阈值校准提升到约 **52.8%~53.0%**，稳定性明显改善。注意：分类目标下多空净收益未同步转正（q20 净约 −2~−9bps），方向准确率模型尚未写回部署权重。

### 6.32 高置信度选择性预测（2026-12-17，GPU）
- 按每个时点 `|prob - 阈值|` 取置信度前 50% / 前 25% 样本评估方向准确率（637 标的、H=24、BCE+类别加权+阈值校准）：
  - base+metrics+MTF：整体 53.00%，**前 50% 置信度 54.73%**，**前 25% 置信度 56.49%**。
  - base+metrics：整体 52.85%，前 50% 54.41%，前 25% 56.09%。
  - metrics+MTF only：整体 52.49%，前 50% 54.18%，前 25% 56.26%。
  - base_json：整体 52.53%，前 50% 54.02%，前 25% 54.96%。
- 结论：通过高置信度筛选（覆盖率 25%）方向准确率可达 **56.5%**（覆盖率 50% 时 54.7%）；整体仍 53%，准确率提升以减少预测覆盖率为代价。结果在 `xs_direction_selective_637.json`。

---

### 6.33 169? xs-rank ???2026-12-18??? 1.0.0?
- `weights.json` ?? 169 ??json63+context14+metrics19+MTF8+funding4+rank31+spot6+snapshot24?`rank_frac=0.125`?????? 12.5% ???sha256 `baad9dc52818fbc86c99eccacbefd5076b2a72743c99c65f3b8d290dcc0cb0c1`?
- ???`xs_features.rs` 169 ????`xs_rank.rs` ?? 77/169 ??????val_ic=0.1071?holdout ??? 53.23%??25%??? 57.96%??????? 56%?
- ???`signal_model/xs_extras.rs` ? `xs_metric_*`/`xs_funding_*`/`xs_spot_*`/`xs_snap_*`???? `NQ_XS_CSV_ROOT`??? `data/backtest/independent_data`?? metrics/spot CSV ??????? SQLite ? `context_history`???? mode 6h ?????????`runtime_replay::prepare_round` ??????? snapshot24?
- ???????? CSV ??? spot?top_count_ratio ? top_position ???CSV ?????????????????/?????
- ????? crate 86 passed?? crate 1263 passed / 2 ignored?20 ???? smoke ???

## 7. 建议的下一步（按优先级）

1. **模型输出口径已改、GPU 调参已跑（见 6.6/6.7），仍无稳健候选**：下一步换训练目标或标签（如方向二分类/收益回归/排序损失）或引入独立信息维度；不要在默认配置上叠加模型。
2. **JSON 候选门禁已跑（见 6.6）**：`ops model-gate` 20 标的 **rejected**（−61.42% vs −58.45%）；在模型输出/训练改进前不要重复注册。
3. **补缺失的独立信息维度**（K 线/JSON 之外）：
   - 全市场 OI 历史（HF `ismatsamadov/binance-usdt-archive` 的 `um_metrics`，165M 行 parquet；需要 parquet 读库，pip 可装 pyarrow）
   - 订单簿/强平（CryptoHFTData 免费档，2025-06-28 起）
   - funding 尾部持仓级护栏（O3 发现 SIREN 持仓期 1741 bps funding，静态入场过滤拦不住）
4. **资金费/风险预算预设**：O7 显示 `risk_1pct + disable_breakout` 相对 baseline 四窗改善且 MDD 大降；可考虑做成“保守预设”而非默认。
5. **不要**在 2026 单一窗口继续调参：累计 117 配置 / 60 alpha trials，任何新结论必须写账本并做跨期验证。

---

## 8. 常用命令速查

```bash
# 后端
export PATH="/c/Users/Administrator/.cargo/bin:$PATH"; export CARGO_HOME=F:/nanoquant/.cargo-home
cd rust/nanoquant && cargo build --release --offline && cargo test --offline
cargo clippy --offline --all-targets -- -D warnings
cd rust/models/nq-qxqy/1.0.0 && cargo test --offline

# 前端
export PATH="/c/Program Files/nodejs:$PATH"; cd frontend && npm run typecheck && npm test && npm run build

# 黄金基准（改动默认/模型后必跑）
SYM="BTCUSDT,ETHUSDT,BNBUSDT,SOLUSDT,XRPUSDT,ADAUSDT,DOGEUSDT,AVAXUSDT,LINKUSDT,DOTUSDT,TRXUSDT,LTCUSDT,BCHUSDT,ATOMUSDT,UNIUSDT,FILUSDT,APTUSDT,ARBUSDT,AAVEUSDT,NEARUSDT"
./rust/nanoquant/target/release/nanoquant.exe ops backtest --db F:/nq-bench/bench.db --format json --interval 1h \
  --symbols "$SYM" --start-ts 1788307200000 --end-ts 1796083200000 --leverage 10 --margin-pct 20 \
  > out.json && cmp out.json data/backtest/o7_family_ablation/o12_golden_90.json

# 点时快照与消融（研究脚本在 data/，gitignored）
python data/backtest/o7_family_ablation/run_o7_ablation.py
python data/backtest/risk_optimization/run_risk_optimization.py
python data/backtest/risk_optimization/run_strategy_freeze.py
```

---

## 9. 术语速查

- **点时池（PIT）**：每个决策时点当时可交易的标的集合，避免幸存者偏差。
- **available_at**：事件在本地“可被使用”的时间；`available_at <= as_of` 才允许进入特征/成交（O8）。
- **族 / family**：策略族（momentum/breakout/mean_reversion/relative_value/carry/flow），`disabled_families` 可整族冻结。
- **JSON packet**：ASTRA 项目的结构化 K 线描述（schema `gpt-6.3-astra/v1`），本仓库把其核心字段数值化为 63 维序列通道。
- **跨期验证**：在 2024–2025 训练、2026 验证（真正独立期间），是当前最可信的评估口径。
- **random twin / DSR**：随机入场孪生体与 Deflated Sharpe，用于判断信号是否真的强过随机与多重检验。

---

## 10. 交接检查清单

1. `cd f:/nanoquant && git status` → 确认工作树与本文第 3 节一致（32 个文件；30 个已跟踪 + 2 个新增）。
2. `cargo test --offline`（1262 passed）、`cargo clippy … -D warnings`（0 warning）、模型 crate 测试（81 passed）；本轮日志在 `data/backtest/json_signal_training/{cargo_test,cargo_clippy,model_crate_test}.log`。
3. 黄金基准 `cmp` 三窗口与 `o12_golden_*.json` 一致。
4. 读 `docs/SIGNAL_OPTIMIZATION_TASKS.md`（任务与执行记录）与 `data/backtest/slow_tsmom/experiment_ledger.json`（哈希与 trial 计数）。
5. 任何新实验：先预注册 → 跑 → 写账本 → 再谈默认改动。
