# 统一信号模型（U 线）预注册与设计：策略/因子内聚、自主推理、价格与时间输出、受治理进化

- 日期：2026-12-14
- 状态：**预注册，训练与评估运行前冻结**；实现已完成第一阶段（见 §11）
- 授权：用户 2026-12-14 指示四条：① 信号模型具备自主思考并随市场进化迭代；② 策略与 8 因子全部整合进模型并保留快捷扩展接口；③ 方向更准且在正确的价格和时间点给出方向；④ 所有新产生的数据只落在 F 盘。
- 范围：实现 + 离线训练 + 评估。**不注册权重、不激活、不改线上配置、不做生产在线训练。**
- 与主线关系：本文档是 `2026-12-10-signal-model-e-c-d-design.md` 的**新支线**（U 线），按该文档 §12 治理规则登记。支线只能否决假设，不能替代 §11.2 门禁，也不能作为上线依据。

## 1. 目标与可验证命题

| 编号 | 用户指示 | 可验证命题 |
| --- | --- | --- |
| U1 | 自主思考 | 模型内部按「证据 → 注意力 → 共识/分歧 → 融合 → 自检」确定性推理，并输出可审计轨迹；冲突、时机不足、盈亏比不足时弃权 |
| U2 | 随市场进化迭代 | 存在「触发 → 离线候选 → 门禁 → 影子/晋升」闭环；生产环境不在线改权重 |
| U3 | 策略与 8 因子整合 + 快捷扩展 | 模型进程内部运行 8 因子与 14 策略；新增策略/因子只需一条 JSON 声明或一个 trait 实现，训练与推理证据逐位一致 |
| U4 | 方向更准 | 在同一覆盖率下，方向命中率与方向收益率同时优于四基线（§8） |
| U5 | 正确的价格与时间 | 入场价、目标价、失效价、预期到达时间、时机分构成的计划，在真实成本下净期望为正且时间可校准（§8） |
| C1 | 数据只落 F 盘 | 构建、测试、训练、评估的全部产物与缓存路径在 F 盘 |

## 2. 已知事实与边界（不重复已否证的实验）

以下结论来自 `docs/EDGE_VALIDATION_FINAL.md` 与 `docs/superpowers/specs/2026-12-14-*.md`，本线不得重复验证：

- 1h 价量 + 14 维上下文的方向信息已取尽：up/down 样本外 AUC 约 0.53–0.56 / 0.57–0.58；容量、训练窗、新鲜度、数据量、持有期、分辨率、15m taker 流、幅度加权目标均无增益。
- 族头 + 门控只把同一份信息重新分配到类别先验上（准确率 +7.5pp，up/down AUC 各降 1.6/0.8pp）。
- 16 策略的入场没有经济 edge：193,869 样本安慰剂检验，配对差 +0.0228R，CI [−0.0286, +0.0761]，三条判据全 FAIL。
- 逐样本评估：注册模型触发信号命中率 48–51%，去市场后方向×超额 ≈ 0；温度校准后 NLL ≈ ln3。
- 治理硬约束：不做生产环境在线训练；候选必须过门禁；支线不能替代主线验收；预注册后不得改判定规则。

**推论**：把策略与因子整合进模型**不会创造新信息**。本线的价值在于把决策集中到一处并可审计、输出可执行的价格/时间计划并用可验证口径评估、建立受门禁约束的进化闭环。方向准确率能否提升是待验证命题，不是承诺。

## 3. 架构

```
FeatureFrame(+extras)
   │
   ├─ 序列 128×7 ──► TCN 编码器 ──► h_seq
   ├─ 上下文 14 维 ──► MLP ────────► h_ctx
   │
   └─ 证据层（模型内部运行）
        8 因子（截面上下文）  factor.*
        14 策略（规则）        strategy.*
        声明式插件             custom.*
        每个证据 = (得分[-1,1], 置信度[0,1], 可用性)
   │
   ▼
思考层
   证据编码 MLP(2n→E)
   注意力门控 softmax(W[h_seq;h_ctx]) → 每个证据的权重
   共识 = Σ(注意力×置信度×得分)/Σ(注意力×置信度)
   分歧 = 1 − |Σ(注意力×置信度×sign(得分))|/Σ(注意力×置信度)
   │
   ▼
融合主干 MLP([h_seq; h_ctx; 证据编码; 共识; 分歧; 证据质量] → T)
   │
   ├─ 方向头  → [up, down, flat]（温度缩放 + 可选逐类校准）
   ├─ 收益头  → ATR 单位前向收益
   └─ 计划头  → [目标距离 ATR, 到达时间 log(bar), 入场偏移, 时机 logit]
   │
   ▼
自检与弃权：证据冲突 / 时机不足 / 盈亏比不足 / 校准三条件
   │
   ▼
Signal + TradePlan + 推理轨迹（factor_scores: ev.* att.* think.*）
```

代码位置：`rust/nanoquant-signals/`（策略与插件接口）、`rust/models/nq-qxqy/1.0.0/src/{evidence.rs, unified.rs, weights.rs}`、`rust/nanoquant-model-sdk/src/lib.rs`（`TradePlan`、帧 `extras`）。

## 4. 扩展接口（快捷添加策略与因子）

两条路，训练与推理必须使用同一份实现与同一份声明：

1. **Rust**：实现 `nanoquant_signals::plugin::EvidencePlugin`（`name/kind/family/outputs/evaluate_many`），调用 `EvidenceEngine::with_plugin` 注册。注册表保证证据名全局唯一，并把插件异常隔离为「不可用」，不会中断模型进程。
2. **JSON 声明**（无需重新编译）：模型进程启动时读取环境变量 `NQ_MODEL_PLUGINS` 指向的文件。

```json
{"api_version": 1, "plugins": [
  {"name": "custom.rsi_reversion", "kind": "factor", "family": "mean_reversion", "mode": "linear",
   "min_abs": 0.1, "terms": [{"prim": "rsi_14", "weight": -1.0, "offset": 50.0, "scale": 25.0}]},
  {"name": "custom.squeeze_breakout", "kind": "strategy", "family": "breakout", "mode": "rule",
   "long":  [{"prim": "donchian_20", "op": "gt", "value": 0.9}, {"prim": "vol_ratio_3_20", "op": "gte", "value": 1.2}],
   "short": [{"prim": "donchian_20", "op": "lt", "value": -0.9}],
   "bias": 0.55, "terms": [{"prim": "adx_14", "weight": 0.1, "scale": 40.0}]}
]}
```

- 证据名必须以 `custom.` 开头；40 个内置原语见 `declarative::PRIMITIVE_NAMES`，另可用 `extra.<键>` / `market.<键>` 读取帧扩展输入。
- 声明在加载时校验（版本、前缀、字符集、原语存在性、scale 非零、clip 范围、模式必要字段）；任何错误都让模型进程 fail-closed 退出。
- 证据顺序由 `weights.evidence.names` 固定；训练导出必须用同一顺序。
- **只固定训练数据支持过的证据**：`dataset.json` 的 `evidence.support` 记录每条证据带观点的行占比，训练侧只把 `support ≥ 1%` 的证据名写进 `weights.evidence.names`。实盘独有的证据（依赖订单流、新闻、清算、宏观的策略）在训练数据里没有支持时不得写进 names，否则推理时会收到训练中从未出现的非零证据。未被固定的证据在推理侧按不可用屏蔽。
- 帧扩展键的契约在 `nanoquant_signals::strategy_plugins::{SYMBOL_EXTRA_KEYS, MARKET_EXTRA_KEYS}`；主进程写入实现是 `rust/nanoquant/src/signal_model/extras.rs`。

新增一个因子/策略的步骤：写一条声明 → 放进模型版本目录 → `ops model-export --plugins <文件>` 导出含新证据的数据集 → 训练 → 权重 `evidence.names` 自动包含新证据名。

## 5. 「自主思考」的定义与边界

- 思考层是确定性前向：同一帧、同一权重、同一插件声明，输出逐位一致。
- 思考的产物是可审计轨迹：`ev.<证据名>`（掩码后的得分）、`att.<证据名>`（注意力权重，和为 1）、`think.consensus`、`think.dispersion`、`think.mass`、`think.timing`、`think.target_atr_norm`、`think.eta_norm`、`think.entry_offset_norm`、`think.reward_risk_norm`。
- 自检弃权（任一成立即不产出信号）：① |共识| ≥ `min_consensus_conflict` 且与方向相反；② `timing < min_timing`；③ 目标/止损 < `min_reward_risk`；④ 校准层三条件（`p_dir`、期望收益、收缩命中率）。
- 边界：不是黑箱代理；不读外部状态；不调用工具；不在生产环境在线改权重。

## 6. 进化机制（设计；控制器实现见 §11 缺口）

| 环节 | 规则 |
| --- | --- |
| 触发 | ① 漂移：`model-health` 的 PSI + 矩门禁告警；② 表现：激活后满 30 笔平仓、账户回撤 5%、或版本满 7 天（沿用 `docs/RUNBOOK.md`）；③ 校准漂移：ECE 超阈值 |
| 动作 | 生成进化任务：按滚动窗口**离线**重训，产出候选 `weights.json`（影子），不触碰 active |
| 验证 | 既有 90 天相对门禁（`signal_model/gate.rs`）+ 本文 §8 的 U4/U5/门禁 D |
| 晋升 | 通过后进入候选；`auto_activate` 缺省 **false**，需人工批准后才激活；失败登记 failed 并保留 active |
| 约束 | 生产不做在线训练；单次参数变化 ≤ 5%；退役闸门（`RETIRED.json`）继续生效；连续 3 次运行时失败自动回滚 |

## 7. 价格与时间输出

`Signal.plan: Option<TradePlan>`（可选字段，旧权重与旧 JSON 逐位兼容）：

| 字段 | 语义 | 约束 |
| --- | --- | --- |
| `entry_price` | 建议入场价（限价） | 多头 ≤ 现价，空头 ≥ 现价 |
| `target_price` | 目标价 | 多头 > 入场，空头 < 入场 |
| `expected_hold_bars` | 预期到达目标的时间 | 1..=horizon_bars |
| `timing_score` | 现在入场相对等待的优势 | [0,1] |
| `reward_risk` | 目标距离 / 止损距离 | > 0 |

`invalidation_price` 改为相对**入场价**计算（旧路径相对现价）；`flat` 信号不带计划。

计划标签（训练用，导出时计算，定义冻结）：

- `target_atr`：方向 d 上，从入场价（下一根开盘）起 horizon 内最大有利偏移，ATR 倍数，上限 `max_target_atr`。
- `eta_bars`：方向 d 的障碍（±`label.stop_atr` ATR）首次触达的 bar 数；未触达记 horizon。
- `entry_offset_atr`：前 `min(4, horizon/2)` 根内最有利价格相对**现价**的偏移，ATR 倍数，恒 ≤ 0。
- `timing`：`eta_bars ≤ horizon/2` 记 1，否则 0。
- 模型的入场偏移输出恒 ≤ 0（只等更好价格）；标签为正时训练侧截断到 0。
- `flat` 样本的计划标签缺失，训练时屏蔽。

## 8. 预注册验收（冻结；运行后不得修改）

### 8.1 U4 方向（沿用 E/C/D §15 第一性指标）

- 死区 `|r_{t,h}| < 0.25 × A_t` 不计入准确率分母，必须报剔除率；balanced hit =（多头命中率 + 空头命中率）/2。
- 覆盖率档 5% / 10% / 20% / 50% + 生产阈值档；所有准确率与覆盖率一起报。
- 四基线：随机、始终做多、24h 动量、1h 反转。
- **通过**：任一覆盖率档位下，balanced hit 与 gross bps **同时**优于全部四基线，按入场日分块 bootstrap 1000 次的 95% CI 下界 > 0；生产阈值档还须 n ≥ 100。
- 辅助门禁：up/down 二分类 AUC 分别 ≥ 0.55；ECE ≤ 0.05。

### 8.2 U5 计划（新增）

在生产阈值档信号上逐笔模拟计划几何（入场限价、目标、失效、`expected_hold_bars` 到期），成本口径 C1（taker 5bps + 滑点 1bps + 点差 2bps）：

| 判据 | 阈值 |
| --- | --- |
| 可执行率：限价入场在 `min(4, horizon/2)` 根内成交 | ≥ 50% |
| 计划净期望（成交样本） | > 0，分块 bootstrap 95% CI 下界 > 0，n ≥ 100 |
| 时间校准：\|预测 eta − 实际触达时间\| 的中位数 | ≤ 2 根 |
| 时机分区分度：`timing_score` 高分位组净收益 > 低分位组 | 单侧 p < 0.05 |

**通过**：四项全部满足。任一不满足，计划字段不得用于下单。

### 8.3 门禁 D（生产一致性，沿用 §15）

up/down 两窗口、生产 universe、真实 taker 成本、线上几何（SL 2.0×ATR / TP 2.5×ATR / 8h 时间止损）下净期望均 > 0；每窗口 n ≥ 100；分块 bootstrap 95% CI 下界 > 0；合格标的（n ≥ 20）中 ≥ 60% 净期望为正；BH-FDR q = 0.10 通过。任一窗口不通过：不得上线。

### 8.4 工程

- 通过既有 90 天相对门禁（候选交易数 ≥ 10 且 ≥ 基线 50%；收益不劣于基线 1pp；回撤不超过基线 1.2 倍 + 0.5；Sharpe 不低于基线 0.05）。
- 100 标的单帧推理 < 100ms。统一路径每标的运行 14 策略 + 8 因子，**若超标必须优化后复测并记录，不得放宽阈值**。
- 权重文件 < 2MB，加载 < 1s；无 `evidence` 的旧权重输出逐位不变；备份恢复后 SHA 一致。

### 8.5 试验矩阵与多重比较（冻结）

- 架构 1 种；随机种子 3 个；证据集合 2 种（内置 22 条 / 内置 + 3 条声明式扩展）→ **合计 6 次训练**。
- 超参数沿用既有 GPU 训练器默认值，不做网格搜索。
- 报告全部 6 次结果与 deflated 指标；不得只报最好的一次。

### 8.6 失败判据

- U4 不通过 → 不得作为独立开仓依据。
- U5 不通过 → 计划字段只能用于监控与提示。
- 门禁 D 不通过 → 不得上线。
- 全部不通过 → 关闭 U 线，保留代码与证据，不重复调阈值或换窗口重试。

## 9. 数据与切分（冻结）

| 项 | 值 |
| --- | --- |
| 决策周期 / 路径 | 1h 决策；路径优先 5m，5m 不可得的标的剔除并报剔除率 |
| 训练窗口 | [T−730d, T−90d]，末段留 `horizon+1` 根 embargo |
| 评估窗口 | A（上涨）与 B（下跌）各 ≥ 60 天，按 BTC 45 天收益标注 |
| 标的池 | 生产 universe（`universe_snapshots` admitted）；不足时按既有规则回退 |
| 标签 | 三重障碍 ±1.2 ATR、8 根、下一根开盘入场、同根双触记 flat（不改） |
| 归一化/温度/门控 | 只在训练与验证折拟合 |

## 10. 不做清单

不改标签定义；不按结果调阈值、门槛或超参；不换窗口重试；不注册权重、不改 `model_active`、不改线上配置；不做生产在线训练；不用验证集选 checkpoint 后再报告验证集；不因单一窗口显著就上线；不隐藏失败的种子；不把 GPU 侧数字在未与 Rust 逐值对拍前用于结论。

## 11. 实施状态与缺口（2026-12-14）

已实现并通过测试：

- `rust/nanoquant-signals/`：14 策略整体搬迁（原有 37 个策略测试不变）、`EvidencePlugin` 接口与注册表、声明式插件、40 个原语、`candle_metrics`。60 个测试通过。
- 模型 crate：`evidence.rs`（证据引擎）、`unified.rs`（思考层、统一前向、自检、计划输出）、`weights.rs`（`EvidenceWeights`/`ThinkingParams` 与校验）。73 个测试通过；无 `evidence` 的权重输出与旧路径逐位一致。
- SDK：`TradePlan`、`Signal.plan`（可选）、`FeatureFrame.extras`（可选）、`FeatureFrame.footprints`（可选），19 个测试通过。
- 模型进程：`NQ_MODEL_PLUGINS` 加载声明式插件，错误 fail-closed。
- 训练导出：`ops model-export` 写出 `evidence.bin`（[行, 2E]，行号 = 块偏移 + 样本 `end`）与 `plan.bin`（[行, 4]），`dataset.json` 升到 version 3；新增 `--plugins <json>` 与 `--no-evidence`；4 个导出测试通过。
- 进化控制器：`signal_model/evolve.rs`（触发判定、任务规划、门禁裁决、SQLite 持久化；24 个测试通过）。**未接入运行时与 CLI，不执行激活。**
- 帧扩展输入：`signal_model/extras.rs` 在实盘模型帧上写入订单流（`taker_delta_usd`、`vpin`）、新闻（`news_score` 等）、清算（就绪开关、5m/15m 金额、密集区、盘口墙）、宏观（恐惧贪婪、稳定币、MVRV、DXY、US10Y、VIX、基差、多空比、相关性、广度）；与多策略评估同源，采集失败退化为缺失。4 个测试通过。
- 训练导出在 `dataset.json` 记录每条证据的 `support`。
- GPU 训练器统一分支（`F:/nanoquant-training/unified_train_gpu.py`）、评估（`unified_eval.py`）、前向核对（`unified_parity.py`）与推理耗时基准（`unified-bench`）。
- 上下文历史：`signal_model/context_history.rs`（8 类快照落库、60 秒节流与分类心跳、30 天保留、按 `as_of` 与有效期回放、新闻按 `as_of` 批量聚合）；回测数据集挂读取器后 `build_frame` 写入扩展输入；实盘每次刷新快照后录制。
- 订单流 footprint：SDK 新增可选 `FeatureFrame.footprints`，主进程取每标的前 5 档写入，模型侧 order_flow / flow_absorption 策略据此计分。
- 新闻批量查询：`news::event_signals_batch` 一次查询覆盖全部标的，语义与逐标的 `event_signal` 一致（测试逐标的比对），窗口按 `as_of` 取。
- 扩展输入持久化：`feature_snapshots.features` 带上标的级/市场级扩展键与 footprint 档位数，便于事后审计与将来训练取数（无表结构变更）。
- 实盘装配收敛为 `extras::apply_live_extras`：按策略配置采集、写入帧、返回写入规模并记 debug 日志。
- 主进程接线：`providers`/`book_stream` 复用共享类型，`entry_strategies` 改为复用共享 crate；配置审计同时扫描共享 crate。

缺口：

1. 试验矩阵 6 次训练与评估已完成，结论见 `2026-12-14-unified-signal-model-eval.md`：U5 与门禁 D 在 12 个「窗口×运行」全部不通过，U4 仅窗口 B 的部分档位通过，工程耗时门禁不通过；按 §8.6 不得上线，应关闭 U 线。
2. 回测帧与训练导出都能按 `as_of` 带扩展输入（上下文历史 + 1ms.news），训练库可用 `ops context-sync` 同步，见 `2026-12-14-context-history-prereg.md`；但主库与训练库目前都是 0 行，训练数据里这些证据仍无支持，按 §4 的规则不得写进 `weights.evidence.names`。
3. 进化控制器已接入 CLI（`ops model-evolve`：判定触发、登记离线重训任务，不训练、不激活，`auto_activate` 缺省 false）；运行时自动触发未接入。
4. 统一路径的推理耗时未实测。
5. 训练侧注意：模型输出的入场偏移恒 ≤ 0（只等更好价格），训练时须把 `entry_offset_atr` 标签截断到 ≤ 0。
6. 回测入口已改为统一路径（`backtest/strategy.rs::evaluate_frame_routed`、`backtest/signal_path.rs`）：权重含 `evidence` 分支时走 `evaluate_frame_with_plugins`，不再静默走旧序列路径；缺证据名（声明式插件缺失）直接报错，守卫在 `unified::evaluate_frame_unified`。
7. 声明式插件声明按版本目录约定 `plugins.json` 加载：主进程拉起模型进程时传 `NQ_MODEL_PLUGINS`（目录里没有则显式移除继承值），回测按权重旁的 `plugins.json`，`ops model-register` 的候选一并复制。

## 14. 部署（2026-12-14，用户决定）

- 用户决定：统一模型直接以 1.0.0 部署，线上按 1.0.0 运行；未通过门禁的旧版本 1.0.1–1.0.5 删除，不并入 1.0.0；旧信号模型代码保留，不删除。
- 部署目录 `data/models/nq-qxqy/1.0.0`：`nq-signal-model.exe`、`manifest.json`（`weights` 引用同目录 `weights.json`）、`weights.json`（builtin_s42，16 个证据名）、`source.tar.gz`。
- 激活方式：引擎启动时 `signal_model/builtin.rs::ensure_builtin_active` 发现 manifest 与可执行文件后自动注册并激活 1.0.0。2026-12-14 21:34 验证 release 构建时启动过一次引擎（随后已停止）：主库 `model_versions` / `model_active` 已登记并激活 1.0.0（trigger=builtin）。同一次启动的自动换池（`symbol_scan.enabled=true`）把 `trading_symbols` 从 3 个标的（BTCUSDT、ETHUSDT、SOLUSDT）改成 12 个：保留 BTC/ETH，SOLUSDT 因当时行情数据不完整被移除，新增 10 个 tier_2_momentum 标的。没有成交，也没有生成模型信号（引擎 `enabled=false`、`mode=demo`、未接执行内核）。
- 权重选择：6 份统一权重按预注册标准都未过门禁，预注册也没有指定生产候选；按推荐默认部署 builtin_s42（不依赖插件文件），需要换成 extended_* 时把对应权重与 `plugins.json` 放进同一目录并更新 manifest 的 sha256。
- 该决定覆盖 §8.6 的「不得上线」结论与 `data/models/nq-qxqy/RETIRED.json` override 的范围限制；台账见 `2026-12-10-signal-model-e-c-d-design.md` 的登记行。

本轮发现并修复的问题：

- 训练导出用单标的帧时，截面因子的 universe 恒为 1，证据恒不可用（训练/推理口径不一致）。引擎改为取 `max(帧内标的数, market.universe_size)`，并允许 `extras.vol_rank` 覆盖截面波动名次。
- 策略搬迁后，配置消费审计把共享 crate 里的策略参数判为「未接线」。审计已把 `nanoquant-signals/src` 纳入扫描。
- 新闻模块测试的临时库路径只按毫秒命名，并行时互相覆盖；已加进程号与计数器。

本轮发现的既有缺陷（未修，仅记录）：旧路径在带 `calibration` 的权重下把 `seq.expected_return_bps`（无界）与 `seq.return_head_version`（=2）写入 `factor_scores`，超出契约值域 `[-1,1]`，会使 `Signal::validate()` 失败、主进程整批拒绝。统一路径已改为 `seq.expected_return_bps_x100` 并去掉版本字段。

## 12. 风险

- 信息上限：方向准确率大概率仍达不到 §8.1；计划指标（§8.2）是更可能产生区分度的部分，但同样没有先验保证。
- 统一路径推理成本：14 策略 + 8 因子每标的每帧运行，可能超出 100ms 预算。
- 策略与因子在模型内运行时的输入口径与主进程不完全一致（`range_pos_24h`/`prior_24h_trend_pct` 用 K 线而非标记价；footprint 只传前 5 档且训练数据里没有）。
- 工作区存在大量未提交改动；本次改动与它们共存，未回滚任何既有修改。

## 13. 修订 v1.1（2026-12-14，运行前；无任何结果产生前冻结）

训练库 `F:
anoquant-trainingacktest_nq.db` 的实际数据范围与 v1.0 的冻结口径有出入，按「运行前可修订、运行后不得改判定」处理：

| 项 | v1.0 | v1.1（本修订） | 原因 |
| --- | --- | --- | --- |
| 标的池 | 生产 universe（`universe_snapshots` admitted） | 训练窗口 1h 覆盖 ≥ 90% 且评估窗口 5m 完整的标的，共 26 个 | 训练库 `universe_snapshots` 为 0 行 |
| 训练窗口 | [T−730d, T−90d] | [2024-08-01, 2026-07-31] | 1h 数据自 2024-01-01 起；实际起点受「每标的最近 20000 根」限制（约 2024-08-27） |
| 评估窗口 | A、B 各 ≥ 60 天，按 BTC 45 天收益标注 | A = [2026-08-01, 2026-09-29]（BTC 45 日 +32.5%），B = [2026-10-01, 2026-11-29]（BTC 45 日 −28.0%） | 5m 路径数据只有 2026-08-01 → 2026-11-30 |
| 训练/评估隔离 | 90 天 | 121 天（更长） | 两个 60 天窗口需要 120 天样本外 |
| 路径 | 5m | 5m（26 个标的均完整，35,135 根） | 不变 |

标的池：1000PEPEUSDT、AAVEUSDT、ADAUSDT、ARBUSDT、AVAXUSDT、BCHUSDT、BNBUSDT、BTCUSDT、DOGEUSDT、ENAUSDT、ETHUSDT、FILUSDT、LINKUSDT、LITUSDT、LTCUSDT、NEARUSDT、ONDOUSDT、SOLUSDT、SUIUSDT、TAOUSDT、TRXUSDT、UNIUSDT、WLDUSDT、XMRUSDT、XRPUSDT、ZECUSDT。

不变项：标签定义、覆盖率档位、四基线、bootstrap 与 BH-FDR 口径、成本 C1、§8 全部阈值、试验矩阵（3 种子 × 2 证据集合 = 6 次）、不做清单。

训练库的 `context_history` 与 `news_messages` 为 0 行，§4 的证据支持度规则照常生效。

## 15. 联网市场状态与权重进化闭环（2026-12-14，用户决定）

用户决定：模型能联网获取标的市场状态；进化时能修改自己的权重（重训 + 门禁通过才换）。

### 15.1 联网市场状态

- 模型进程内新增 `market_state`：只访问公开行情接口（K 线、24h 行情、资金费、持仓量、盘口），不碰 API Key、数据库或凭证。
- 地址由主进程按模式注入（demo 走测试网，live 走实盘，备用地址取 `data` 配置）；`NQ_MODEL_MARKET_URL` 缺失即关闭。
- 后台线程按 `NQ_MODEL_MARKET_REFRESH_SEC`（缺省 60 秒）刷新，评估时只读缓存；单次请求超时 `NQ_MODEL_MARKET_TIMEOUT_MS`（缺省 5000）。
- 只补帧里缺失的字段与 `regime`（实盘原为 `unknown`）；引擎已给的数据优先；`replay` 帧不回填；失败退化为无状态。
- 单标的入口：`nq-signal-model --market-state <SYMBOL> --market-url <url>`、`--analyze <SYMBOL> --weights-file <w> --market-url <url>`。
- 已知限制：本机连不上币安实盘地址，只验证了测试网。

### 15.2 权重进化闭环

- 触发：沿用进化控制器（平仓笔数、回撤、版本年龄、漂移、ECE；冷却 24 小时）。
- 流程：导出训练窗口 → `unified_train_gpu.py` 重训 → `ops model-gate`（候选与当前权重同一 90 天窗口回测，走 `gate::gate`）→ 通过才 `ops model-weights-install` 替换权重；不通过保留旧权重并登记结果。
- 权重不原地覆盖：新文件 `weights-<sha8>.json`，manifest 指向它；`weights_history.json` 保留最近 5 份；`--rollback` 指回上一份。
- 引擎侧：权重文件指纹变化时自动重启模型进程；每小时评估一次触发，触发且无任务在跑时以低优先级后台启动 `F:/nanoquant-training/evolve_weights.py`。
- 边界：门禁是相对门禁（不劣于当前权重），不是绝对边际为正；主库写入只经 `ops model-weights-install`。
- 验证：`ops model-gate` 同权重对比 pass（763 笔 / 收益 −10.07% / Sharpe −0.278，26 标的 90 天）；安装与回滚单测通过；未做真实重训替换（先跑 `python evolve_weights.py --no-install` 可验证到门禁为止）。
