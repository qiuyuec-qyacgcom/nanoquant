# 信号优化 · 任务清单

> 依据：2026-12-17 信号优化探索（净边际门禁、策略族消融、费率/出场/时段 A/B、2024/2025 外部 OOS 复验、4h 慢速时序动量原型）。
> 范围：**信号层、组合构造、执行成本模型、研究流程与慢速策略落地**；不包含安全/运维专项，不包含实盘授权。
> 目标：在不再堆叠无依据策略参数的前提下，找出跨多个独立市场区间可复现的正净边际，并把它工程化为可配置、可回放、可审计的 sleeve。

图例：`[ ]` 待办 · `[x]` 已完成 · `[~]` 部分完成（剩余点写在行尾） · `[-]` 需决策/暂不实施

> **交接入口**：新接手者先读 `docs/AI_HANDOFF.md`（环境/数据/已做工作/JSON 信号模型 v2 与 GPU 训练流水线/下一步优先级），再回到本文与 `data/backtest/slow_tsmom/experiment_ledger.json`。

## 当前事实（基线）

| 项目 | 当前结果 | 说明 |
|---|---|---|
| 2026 三组默认黄金基准（**2026-12-17 默认配置变更后重建**） | 新默认（`risk.max_trade_risk_pct=1.0`、`strategy.ensemble.disabled_families=["breakout"]`）：90 天线性 1131 笔 / 期末 18.297 / 单笔期望 −0.1124% / MDD 65.22%；90 天加权 1303 笔 / 13.5479 / −0.1502% / MDD 75.01%；275 天线性 3369 笔 / 1.9619 / −0.1262% / MDD 96.01%。旧默认（风险0/不冻结）：1173 / 0.4367 / −0.1044%；1351 / 0.1062 / −0.1403%；3499 / 0.0015 / −0.0795% | 期末权益与 MDD 明显改善（避免早期接近归零），但固定 20 标的窗口的单笔期望略退化；仍是负期望，不能作为默认盈利策略；新基准确定性复跑一致 |
| 成本结构 | 往返手续费/滑点/点差约 14 bps；费率 5→2→0 bps 时 90 天线性单笔期望 −0.1044% → −0.0444% → −0.0044% | 降费能显著减亏，但 **0 费率仍未转正**，毛边际本身不足 |
| 2025 外部 OOS（17 个完整历史标的） | 基线 3584 笔 / 期末≈0 / 单笔期望 −0.199%；30bps 门槛 −0.2304%、禁 relative_value −0.253%、禁 breakout+relative_value −0.263%、仅 combined −0.209%、0 费率 −0.099% | 2026 窗口上的门槛/禁族/时段改善均未跨期复现 |
| 4h 慢速时序动量（Slow TSMOM）原型 | 仅 tsmom、1x 杠杆、20% 保证金、336h 持有、关闭固定止盈/信号翻转：2026 90 天 28 笔 / +2.686% 单笔期望 / 期末 51.30；2026 275 天 81 笔 / +0.959% / 48.60；2025 OOS 81 笔 / +1.016% / 51.68；2024 OOS 80 笔 / +4.136% / 77.16 | **初步候选**，使用 17–20 个当前主流标的，存在幸存者偏差；随机孪生体已测两窗胜出 80%（未达 95% 门槛） |
| **点时 top30 Slow TSMOM 复验（O1，本轮）** | 2024 OOS 80 笔 / +4.717% / 期末 79.41；2025 OOS 80 笔 / +4.636% / 85.83；2026 275 天 82 笔 / +4.206% / 80.14；2026 90 天 28 笔 / **−5.915%** / 31.46；warnings 0、点时成员审计 0 违规 | 4h/7-14-28d/336h/1x/20% 保证金；2024/2025/2026_275 好于 17/20 手选，但 2026_90 明显转负；2026 随机孪生体胜出 94%/2%，未过 95%；DSR≈0；**O5 暂缓集成、默认不变** |
| **2026-only 预注册过滤复验（本轮后续）** | 过滤 TradFi/商品 + 上市满 30 天 + 30d funding 尾部后：A 基线 2026_275 82 笔 / +2.974% / 66.42、2026_90 29 笔 / **−2.836%** / 35.88；B 加 flip0.10：2026_275 90 笔 / +1.828%、2026_90 32 笔 / **−0.945%**；100 次随机孪生体胜出 A 87%/27%、B 82%/18% | 2026_90 是 2026_275 的重叠晚子窗，非独立期间；归因显示原 2026_275 crypto 组 47 笔 +7.79%、TradFi 35 笔 −0.61%，原 2026_90 crypto 18 笔 −0.86%、TradFi 10 笔 −15.01%（全亏）→ 过滤改善 90 天但仍负、275 天反而变差；**预注册结论 FAIL，Slow TSMOM 主线停止进入默认集成** |
| 已完成的研究工具 | `net_edge` 净边际模块；`--min-net-edge-bps`；`--disable-families`；`--max-hold-hours` / `--exit-threshold` / `--trading-windows` / `--timezone-offset` / `--strategy-overrides`；`tsmom.use_4h` 参数；本轮新增 `--slippage-bps`（回测口径）/ `--spread-bps` / `--stop-atr-mult`；X2 预估按显式慢速持有窗口与未来结算点校正 | 默认配置全部保持原行为，三组黄金基准逐字节不变（已二次比对 `cmp`）；已随本次提交入库 |

## P0 · 先验证新假设，不能直接上线

### `[~]` O1 点时 top30 全市场池构建与 Slow TSMOM 复验

- **目的**：消除当前 17–20 个当前主流标的的幸存者偏差，验证 Slow TSMOM 的跨期正收益不是“幸存者组合”偶然结果。
- **做法**：从 `bench.db` 按每个决策日之前 30 天的成交额排名生成 `as_of -> top30 symbols` 快照（覆盖 2024、2025、2026 三个 OOS 窗口）；用 `--universe-file` 注入回放；确认快照不引用未来数据、warnings 为空。
- **验收**：
  - 三个窗口各有完整点时池快照，并记录每天成分变化与并集数量；
  - 点时 top30 下 Slow TSMOM 至少两个独立窗口单笔期望 > 0，且不劣于当前 17/20 标的测试超过合理误差；
  - 若点时池下优势消失，暂停 O5 集成，回到策略研究。
- **本轮结果（2026-12-17）**：`data/backtest/slow_tsmom/` 生成点时快照（1h `volume*close`，UTC 日 D 00:00 快照只用 `[D-30, D-1]` 日聚合，全部 `close_time < key`；3 个抽样日用 SQL 显式区间直接复核通过）：
  - 2024_oos（275 天快照 / 3 天成分变化 / 并集 30）；2025_oos（275 天 / 40 天 / 并集 46，回放剔除 PUMPUSDT 的 8h 1h 缺口后 45，保证 warnings 为空）；2026_275（275 天 / 141 天 / 并集 113）；2026_90（90 天 / 42 天 / 并集 52，与历史 S2 记录一致）。
  - 数据限制：bench.db 1h 历史 2024 年仅 30 个标的、2025 年 51 个，因此这两年点时 top30 仍受数据库可得标的覆盖限制（并非 909 全市场）；2026 年覆盖 909 个标的，点时候选池才真正全市场。
  - 回放结果（336h 持有、1x、20% 保证金、50% 止损、5/1/2 bps）：2024_OOS 80 笔 / +4.717% / 期末 79.41 / PF 1.51 / MDD 45.0%；2025_OOS 80 笔 / +4.636% / 85.83 / PF 2.01 / MDD 24.0%；2026_275 82 笔 / +4.206% / 80.14 / PF 1.49 / MDD 44.5%；2026_90 28 笔 / **−5.915%** / 31.46 / PF 0.33 / MDD 39.6%。四窗 warnings=0、交易成员在信号时点快照内违规数=0。
  - 与 17/20 手选对照：2024 +4.717% vs +4.136%、2025 +4.636% vs +1.016%、2026_275 +4.206% vs +0.959% 均更好；但 2026_90 由 +2.686% 转为 −5.915%（点时池 90 天含大量 2026 新上市/商品/股票类永续合约，拖累明显），不满足“不劣于手选池”的全窗口要求。**结论：至少两个独立窗口正期望成立，但 2026_90 优势消失；按 O1 规则暂停 O5 集成。**
  - **2026-only 后续**（用户确认 2024/2025 全市场数据不可补，仅用本地 2026）：见下方“2026-only 预注册后续”小节；归因后过滤 TradFi/funding 尾部仍失败，原 2026_90 的 TradFi 10 笔全亏（均值 -15.01%），但 crypto 子集 18 笔也为负（-0.86%），说明问题不只是 TradFi 混入。

### `[~]` O2 Slow TSMOM 参数稳健性与统计门槛

- **目的**：避免单点参数命中。当前参数为 4h 周期、7d/14d/28d 回看、14d 持有、无固定止盈/信号翻转。
- **做法**：
  - 邻域参数网格：回看窗口（如 5/7/14/21/28/56 天）、持有期（7/14/28 天）、动量阈值（0/1/2/5%）、`min_agree`、权重组合；
  - 每个候选在 2024 / 2025 / 2026 窗口中独立报告，不做跨窗口拼参；
  - `--random-entry-runs` 至少 50 次随机孪生体，报告 95% 分位；
  - 记录 trial 数，使用 block bootstrap / 多重检验审计 / DSR（如可复用现有研究脚本）。
- **验收**：
  - 至少两个独立市场期间单笔净期望 > 0，且参数邻域为平台而非单点尖峰；
  - 随机孪生体胜出概率 ≥ 95%（沿用 G1 门槛）；
  - 单策略有效成交 ≥ 20 笔/窗口；输出容量、回撤、胜率、PF、最大连亏。
- **本轮结果（2026-12-17）**：39 个去重配置 × 4 窗 = 156 次回测（`o2_grid.json`）：
  - 5 个长回看配置（short/mid/long=56d、10/20/40d、14/28/56d）零成交：4h 聚合 K 线窗口上限约 30 天（180 根），超过后无法满足 `bars_72` 条件，属于策略输入上限而非市场结论。
  - 三主窗 2024/2025/2026_275 至少 20 笔的配置 34 个：2024 34/34 正期望（中位 +3.75%）、2025 31/34（+2.72%）、2026_275 33/34（+4.23%）、2026_90 20/33（中位 +0.05%，基准 −5.91%；全四窗 + 样本≥20 仅 18 个）。30/34 配置三主窗全正，回看/阈值/`min_agree`/权重邻域整体为平台；但持有期 7d/28d 在 2025 为负（−0.80% / −2.90%），说明持有期不是完全平坦，基准 14d 是三主窗最佳区间之一。基础配置 block bootstrap（block=5, 5000 次）单笔均值 95% CI：2024 [−0.62, +10.07]、2025 [+1.05, +8.36]、2026_275 [−1.11, +10.18]、2026_90 [−10.84, −0.31]（p_positive 0.926/0.985/0.893/0.041）；按 39 个参数 trial（累计 86 个配置）做 DSR 四窗均≈0.000（单次检验 PSR 约 0.96–0.97，但多重检验后不显著）。
  - 随机孪生体（seed=42，每窗 50 次）：2024 胜出 **98%**（基准 +4.717% vs 体中位 +0.022%，p95 +3.285%）；2025 **100%**（+4.636% vs −0.994%，p95 +1.881%）；2026_275 **94%**（+4.206% vs −1.198%，p95 +3.963%，3/50 孪生体更好、最好 +17.31%）；2026_90 **2%**（−5.915% vs +0.103%，p95 +7.222%）。**2024/2025 过 95%，2026 两窗未过，O2 随机门槛失败。**
  - 验收结论：跨期正期望与邻域平台在三主窗成立，但 2026 随机门槛未过、DSR≈0、2026_90 样本仅 28 笔且显著为负 → **O2 未通过，仍为研究候选，不进入默认。**

### `[~]` O3 Slow TSMOM 成本、资金费与风险敏感性

- **目的**：确认正收益在真实执行/资金费/风险约束下仍成立，而不是依赖理想成本。
- **做法**：
  - 手续费 `5 / 2 / 0` bps、滑点 `0 / 1 / 2 / 4` bps、点差 `0 / 2 / 4` bps 的固定敏感性矩阵；
  - 持有 14 天跨多个结算槽，显式核对 X2 的 funding 预估与实际资金费；
  - 杠杆/保证金/仓位：1x、2x、4x 与 `max_positions`、`max_trade_risk_pct`、`max_daily_entries` 对照，观察强平与回撤；
  - 至少加入 0.25 bps 额外研究 overhead 的净口径。
- **验收**：
  - 在保守成本（5 bps taker + 1 bps 滑点 + 2 bps 点差 + 实际 funding）下至少两个窗口仍正期望；
  - 不出现杠杆提高后收益仅靠尾部强平放大；
  - 记录容量上限与最大回撤，确定推荐的保守执行参数。
- **本轮结果（2026-12-17）**（`o3_sensitivity.json`、`o3_capacity.json`，共 20 方案 × 4 窗）：
  - 成本线性敏感且量级很小：手续费 5→2→0 bps，2024 单笔 +4.72→+4.78→+4.82%、2025 +4.64→+4.70→+4.74%、2026_275 +4.21→+4.27→+4.31%、2026_90 −5.91→−5.86→−5.82%（0 费率仍负）；滑点 0→4 bps 使 2026_275 +4.23→+4.14%；点差 0→4 bps 使 2026_275 +4.23→+4.19%；0.25 bps 研究 overhead 使单笔期望统一减少 0.0025pct（四窗 +4.715/+4.634/+4.203/−5.917%），不改变结论。
  - funding 核对与 X2 修正：原 `runtime_replay` 所有信号固定 `horizon_bars=4/max_hold_minutes=240`，导致 14 天慢速单被按 4h 估 funding（修正前 2026_275 预估均值仅 1.27 bps、预估槽数≈0–1）；本轮修正为显式慢速持有（>24h）按 `max_hold_bars/max_hold_hours` 计算 horizon，并修正回测区间起点前无历史时把区间末边界点误当下一次结算的问题。修正后：2024 预估槽数 42/笔（平均 5.25 bps，实际按默认 1bps/8h 记账均值 −4.03 bps 含方向符号）；2025 预估 42 槽/笔（−4.20 bps vs 实际 +2.86 bps）；2026_275 平均 65 槽/笔、预估 +78.82 bps vs 实际 +37.90 bps（加权 +31.0 bps，实际多于预估 43/82 笔）；2026_90 预估 −29.25 bps vs 实际 +3.85 bps。数据限制：bench.db `funding_history` 从 2025-12-01 起才有，2024/2025 窗口只能用默认 1bps/8h 兜底，无法用真实历史费率复核；2026 实际资金费存在极端长尾（如 SIRENUSDT long 14d 单笔 funding 1741 bps、ARIA 484 bps、CLUS 392 bps），是慢速持有必须硬限制的风险。
  - 杠杆/风险：lev_2 四窗强平 1/1/3/1 次、MDD 74.5/43.0/64.6/56.0%；lev_4 强平 8/11/16/3 次、MDD 95.4/72.7/81.5/90.4%，2026_275 单笔期望由 +4.21% 转为 −0.61%、期末 80.1→21.3，收益明显被强平尾部主导 → **不可提高杠杆**。`risk_1pct` 把 MDD 压到 5.3/2.7/7.4/4.7%（期末 48.4/48.4/48.4/43.5），`risk_2pct` MDD 10.4/5.4/13.6/9.2%；`margin_10` MDD 24.6/12.8/28.1/21.8%；`maxpos_2` 交易 40/40/41/14 笔、MDD 34.3/17.0/42.3/17.8%；`daily_4/8` 与基准一致（日频本就远低于 4 笔）；`maxpos_8` 期望无稳定改善。**推荐保守参数：只做 1x、margin≤20%、`max_trade_risk_pct` 1–2%（或 `max_positions` 2–4）、硬性 funding 尾部拦截与数据覆盖审计；不使用 2x/4x。**
  - 容量：基准交易平均名义仓位 $7.4–14.0，交易时点 24h 成交额中位 $188M/$273M/$237M/$545M（最小 $4.2–20.9M），中位参与率 <0.001 bps、最大 0.027 bps；按单笔 1% ADV 粗估容量上限约 $9.4M/$13.6M/$11.8M/$27.3M 权益，容量不是当前小资金瓶颈。
  - 验收结论：保守成本下 2024/2025/2026_275 三窗正期望、2026_90 负；2024/2025 实际 funding 数据缺失只能兜底；杠杆提高出现强平尾部放大 → **O3 部分通过，funding 数据覆盖与 2026_90 负期望保留为待办/风险项。**

### `[x]` O4 Slow TSMOM 退出与风控机制对照

- **目的**：当前原型使用 50% 极宽止损、无固定止盈、无信号翻转；需要确认更真实的退出机制不会破坏 edge。
- **做法**：
  - ATR 止损、移动止损、时间退出、动量反转退出分别做单变量 A/B；
  - 不使用当前窗口调出的“最优值”直接上线；所有参数先在 2024/2025 训练窗口确定，再看 2026；
  - 对比同风险预算下的期望、回撤、强平次数。
- **验收**：
  - 至少一个不依赖极宽止损的退出组合在两个独立窗口保持正期望；
  - 若只有 50% 宽止损可行，明确记录该风险特征与实盘边界。
- **本轮结果（2026-12-17）**（`o4_single.json`，单变量 A/B；`o4_combo_train.json` 训练窗口组合）：
  - 基准（50% 宽止损 + 14d 时间退出）：2024 +4.72% / 2025 +4.64% / 2026_275 +4.21% / 2026_90 −5.91%；止损几乎不触发（1/1/2/1 次），75/76 笔靠 timeout 离场。`no_timeout`：仅 5/8/6/5 笔，2025 −22.72%、2026_275 −26.78% → **时间退出不可关闭**。
  - ATR 止损（`--stop-pct 0 --stop-atr-mult`）：2.0x 平均止损 2.4–3.0%，交易数 290/307/337/105，期望 +0.29/−0.21/+0.50/+2.54%；3.0x 交易 197/228/218/59，期望 +1.15/−0.08/−0.02/+3.99%；4.0x 平均止损约 4.8–5.3%，交易 164/182/171/53、止损 115/134/122/35，期望 **+1.23/−0.29/+1.58/+2.60%**、MDD 25.5/35.6/33.2/15.4%。ATR 4x 不依赖 50% 宽止损，在 2024 与 2026 两个独立期间保持正期望（2026_275 与 2026_90 均为正；2025 轻微负 −0.29%），满足验收门槛；但 2025 未过、胜率仅 25–30%、最大连亏 13–22，风险特征与宽止损原型不同。
  - 移动止损（50% 止损不变，trailing 触发）：0.5R/5%：+2.96/+2.38/+3.10/−5.22%；1R/10%：+3.64/+4.00/+2.10/−5.91%；2R/10%：**+4.99/+5.18/+5.34/−5.91%**（MDD 40.9/24.0/28.1/39.6）；只在回撤触发时减仓，不改变 2026_90 的负结果。1R/5% 更差（2024 +0.72 且 MDD 50.1%）。
  - 动量反转退出（`exit_threshold` 作为 signal flip）：0.05：+5.48/+4.05/+4.33/−1.56%；**0.10：+5.27/+5.53/+5.27/−1.56%**（MDD 23.4/23.1/44.1/24.5，信号翻转 20/10/17/5 次、几乎无止损）；0.30：+5.65/+5.22/+3.27/−1.24%（翻转 3/3/6/4 次）。训练窗口 2024/2025 选出的 0.10 在三主窗均正、2026_90 仍负但由 −5.91% 收窄到 −1.56%；该方案仍保留 50% 宽止损作为尾部保护（只是极少触发）。
  - 训练窗口组合（2024/2025）：ATR4+flip ≈ ATR4 本身（+1.25/−0.29%）；ATR4+trailing 0.5R/5% +0.54/−0.33%；ATR4+flip+trail +0.55/−0.33%；flip0.10+trail0.5R/5% +1.21/+2.85%（弱于单独 flip0.10）。**结论：紧止损（ATR4）能保留 2024/2026 正期望但 2025 轻微负；50% 宽止损 + 信号翻转 0.10 是三主窗最佳且回撤更低，但 2026_90 仍负。实盘边界：若采用 50% 宽止损，必须叠加 funding 尾部限制与信号翻转/时间退出，且接受单笔权益大幅波动；不要用裸 50% 宽止损无时间/反转管理。**

### `[x]` 2026-only 预注册过滤后续（2026-12-17，用户确认仅 2026 继续）

- **预注册**：`data/backtest/slow_tsmom/preregistration_2026_only.json`（在跑过滤回测前冻结；`tradfi_symbols_2026.json` 固化 214 个 TradFi/商品/ETF/股票类标的——按 2026 周末/工作日 1h 绝对收益均值比 <0.56 重建分类，并显式补 `MSTU/IWM/ANTHROPIC`；含初始 24 名单遗漏的替换标的）。
- **过滤规则**：点时 top30 只保留 crypto 永续；上市年龄 ≥30 天；前 30 天 1h 覆盖 ≥648 根；前 30 天 8h 归一 funding ≥10 个点且 max|8h rate|<1.0% 且 mean|8h rate|<5 bps。快照完全用 `close_time < D` 与 `funding ts < D`；2026_275：275 天 / 149 天成分变化 / 并集 119；2026_90：90 天 / 44 天 / 并集 62；warnings=0、成员违规=0。
- **先做归因（原始点时池）**：`o1_2026_attribution.json`：
  - 2026_275：crypto 47 笔 / 单笔 **+7.79%** / PnL +37.46 USDT；TradFi 35 笔 / −0.61% / −5.76 USDT。
  - 2026_90：crypto 18 笔 / **−0.86%** / −2.38 USDT；TradFi 10 笔 / **−15.01%** / −11.20 USDT（**10 笔全亏**，worst: SNXX −50.6、CL −27.0、SKHY −25.5、BZ −25.3、SKHYNIX −20.2）。
  - 结论：TradFi 集中解释了 2026_90 大部分亏损，但 crypto 子集在 2026_90 仍为负，不能简单归因于 TradFi。
- **预注册变体结果**（`prereg_2026_results.json` / `prereg_2026_random100.json` / `prereg_2026_verdict.json`）：
  - A_filtered_base（仅过滤 universe，其余同 O1 基线）：2026_275 82 笔 / **+2.974%** / 期末 66.42 / MDD 47.9% / PF 1.28；2026_90 29 笔 / **−2.836%** / 35.88 / MDD 47.5% / PF 0.71；funding 成本由原 3.45 USDT 降到 1.08 USDT（2026_90 −0.13 USDT），但期望反而低于原始点时池。
  - B_filtered_flip010（A + 信号翻转 0.10，来自 O4 2024/2025 训练选择）：2026_275 90 笔 / **+1.828%** / 53.16 / MDD 50.2% / PF 1.07；2026_90 32 笔 / **−0.945%** / 38.00 / MDD 47.5% / PF 0.79。
  - 100 次随机孪生体（seed=42）：A 胜出 **87% / 27%**（体中位 −0.247% / −0.176%，最好 +11.41% / +22.42%）；B 胜出 **82% / 18%**（体中位 +0.358% / +1.376%，最好 +6.28% / +27.82%）。两变体均未过 ≥95%，且 2026_90 单笔期望均 < 0；block bootstrap 95% CI 四组全含 0 或负；DSR(41/88)≈0。
  - SIREN 案例失败原因：其 −2%/4h 极端 funding 发生在持仓期间（2026-03-22，entry 2026-03-15），入场前 30 天 max 仅 0.33%、mean 0.016%，尾部筛查无法预知未来 funding 尖峰；A 组 SIREN 仍实现 1741 bps funding。**未来 funding 尖峰需要持仓期动态 cap/退出，而非仅入场前筛。**
- **预注册验收**：2026_275 与 2026_90 同时 >0（失败，90 天两变体均负）、random ≥95%（失败）、样本 ≥20（满足）、warnings/violations=0（满足）→ **FAIL**。按预注册规则：**不接入 O5，Slow TSMOM 停止作为默认集成主线，只保留归档研究记录。**

### `[-]` O5 Slow TSMOM 作为独立低频 sleeve 接入（暂缓）

- **目的**：不破坏原有 Tsmom / 1h ensemble，把慢速动量作为独立可选 sleeve。
- **做法**：评估两种实现：`tsmom.use_4h` 配置化 vs 新增独立 `StrategyKind`；优先保持默认 `Tsmom` 行为和黄金基准不变；
  - 若需要默认配置，必须同步 settings meta/param registry/前端说明/模型证据数量/测试；
  - 与现有 1h ensemble 分开归因，记录两套组合的收益、相关性、回撤；
  - 接入 `--only-strategy`、`--strategy-overrides` 之外的正式配置入口。
- **验收**：
  - 独立 sleeve 可配置、可回测、可审计；默认关闭或明确评审后再改默认；
  - 组合 A/B 报告：收益、单笔期望、回撤、相关性、容量；
  - 不在没有 O1–O4 证据时改变默认线上策略。
- **本轮结论**：O1 的 2026_90 转负、O2 的 2026 随机孪生体门槛未过且 DSR≈0、O3 的 actual funding 长尾/2024–2025 数据缺口、O4 的 2026_90 仍负，以及 **2026-only 预注册过滤实验 FAIL**（A/B 两变体 2026_90 仍负、random 100 次胜出 87%/27% 与 82%/18%）→ 按总门槛**未通过**，本轮不新增独立 sleeve、不改默认配置；**Slow TSMOM 停止默认集成主线，仅保留研究归档**。`tsmom.use_4h` 仍为研究参数默认 false。

### `[x]` O6 净边际门槛默认策略决策

- **目的**：当前 `min_expected_net_edge_bps` 默认 0（关闭）；30bps 在 2026 90w/275 有局部改善，但在 90lin 基本持平、2025 OOS 变差。
- **做法**：在 O1 点时池和 O2 多窗口上复验 5/10/15/20/30/40 bps；确认是否改为分市场/分波动率门槛；必要时用自适应门槛替代固定 bps。
- **验收**：
  - 门槛在至少两个独立窗口净期望改善且不劣化随机对照；
  - 若未通过，保持默认关闭并在 docs 记录；通过后才更新默认配置和黄金基准。
- **本轮结果（2026-12-17）**（`o6_gate.json`，点时 Slow TSMOM 基准，X2 已按 336h 固定收益窗口估算）：0→5/10/15/20/30/40 bps 四窗单笔期望（%）：2024 +4.72→+2.47/+1.99/+3.02/+2.15/+2.19/+1.51；2025 +4.64→+2.45/+1.72/+1.83/+2.48/+2.23/+2.87；2026_275 +4.21→+1.72/+1.44/+4.05/+6.02/**+7.53**/+1.22；2026_90 −5.91→+2.48/+3.77/−2.83/−0.58/+2.16/+4.05。通过率仅 1.8–47.5%（慢速预期边际经 X2 funding 与成本后多数候选被挡）。30bps 仅在 2026 两窗改善、2024/2025 明显退化；5/10bps 的 2026_90 改善以三主窗退化为代价；40bps 同样不一致。没有任何固定 bps 门槛在两个独立窗口改善且不劣化其他窗口。**决策：`min_expected_net_edge_bps` 保持默认 0（关闭），不改默认配置/黄金基准；自适应或分波动率门槛留待下一轮预注册研究。**

### `[x]` O7 策略族冻结/消融机制产品化

- **目的**：现有 `--disable-families` 已验证 breakout / relative_value 等族在不同窗口不稳定；需要让冻结机制可复用而不是临时脚本。
- **做法**：确认 `ensemble.disabled_families` 在实盘 settings、回测 CLI、前端 JSON 编辑中的入口一致；输出点时池版 `by_family` / `by_strategy` 净边际消融矩阵；定义 killing rule：某族连续两个独立窗口净期望为负且无增量信息，则默认降权/冻结，需评审后执行。
- **验收**：一份可复跑的族消融报告（含 2024/2025/2026 与点时池）；默认配置只冻结有充分跨期证据的族，不按单窗口结果砍族。
- **入口产品化（2026-12-17）**：
  - `default_settings.json` 的 `strategy.ensemble` 新增 `disabled_families: []`（默认空=不冻结任何族）；实盘 `runtime.rs` 已通过 `EnsembleConfig::from_strategy` 读取同一字段，无需另写开关。
  - `settings_api::validate` 校验该数组元素只能是可迁移六族（`momentum/breakout/mean_reversion/relative_value/carry/flow`），拒绝 `combined/news` 或非数组；单测 `strategy_ensemble_disabled_families_validates_known_family_names` 覆盖。
  - 回测 CLI `--disable-families` 增加同样的已知族校验（非法族返回码 2）；HTTP `/api/v1/backtest/run` 的 `RunRequest` 新增 `disabled_families` 并映射 `RunConfig`；前端参数页 `ensemble` JSON 提示/设置目录明确列出可冻结族（settings JSON 编辑器可编辑 `disabled_families`）。
- **点时池族消融报告（可复跑：`data/backtest/o7_family_ablation/run_o7_ablation.py` → `o7_ablation.json`/`o7_report.json`）**：默认设置 + leverage 10 / margin 20 / 1h / 点时 top30 原始池，10 个变体 × 4 窗（2024/2025/2026_275/2026_90；2024 仅 30 标的、2025 回放 45 标的受 bench.db 覆盖限制；2026_90 为 2026_275 重叠晚子窗非独立）：
  - 基线：2024 3600 笔 −0.0675% / 2025 3557 笔 −0.1852% / 2026_275 3546 笔 −0.1519% / 2026_90 1207 笔 −0.1704%；四窗 warnings=0；默认高杠杆下最终权益≈0、MDD≈100%（与既有默认 ensemble 负期望一致）。
  - 族级 `by_family` 净边际（按名义加权 gross−exec−fees−funding，bps/ROI）：2024 breakout +0.54%、combined +0.48% 正，mean_reversion −2.44%、momentum −0.35%、relative_value −1.03%；2025 breakout +0.43%、combined +0.13% 正，其余负；2026_275 仅 mean_reversion +0.11% 正，breakout −0.35%、combined −0.28%、momentum −0.77%、relative_value −0.52%；2026_90 仅 momentum +0.12% 正，其余全负。**没有任何族在四个点时窗口净边际稳定为正**。策略级 `by_strategy` 明细见 `o7_report.json`（2026_90：trend gross +0.55%/ratio 4.0 pass；breakout/volatility_breakout/trend_pullback/cross_section/regime_switch/composite_factor 均 fail/样本不足）。
  - 增量消融（禁用族后组合单笔期望变化，pp）：disable_breakout 四窗**全部改善**（2024 +0.0028 / 2025 +0.0207 / 2026_275 +0.0252 / 2026_90 +0.0585），对应每笔 +0.28/+2.07/+2.52/+5.85 bps；disable_relative_value 四窗全部恶化（−0.0905/−0.0518/−0.0423/−0.0294）→ 该族有正增量信息；disable_momentum 两窗改善两窗恶化；disable_mean_reversion 两窗改善两窗恶化；disable_carry / disable_flow 与基线完全一致（carry 默认本就关闭、flow 当前无映射策略）；disable_all_migratable 与 only_composite_factor 完全一致（news_event 无新闻数据时零成交）。
  - **killing rule 与默认决策**：定义候选条件为“移除该族后组合单笔期望在所有点时窗口改善 + 族内等权平均每笔 ROI 全负 + 至少一个 2026 点时全市场窗口净边际为负”。按此规则 **breakout 是唯一候选**（2024/2025 加权净边际仍为正，严格“连续两个独立窗口净期望为负”不干净成立；且移除后组合仍为负、效果约 0.3–5.9 bps/笔，属卫生问题不是 edge）。按验收“默认配置只冻结有充分跨期证据的族、评审后执行”，本轮**不冻结任何族，默认 `disabled_families=[]` 保持不变**；建议评审后再决定是否冻结 `["breakout"]`。
- **新假设（H_O7_1：过滤后 crypto 点时池跑默认 ensemble）**：沿用 2026-only 预注册过滤池（crypto/上市30d/funding 尾部），默认 ensemble（leverage10 margin20）2026_275 3508 笔 −0.1982% / 2026_90 1165 笔 −0.1883%；叠加 `disable_breakout` 后 −0.1793% / −0.2682%（`o7_new_hypothesis_filtered_ensemble.json`）。两窗均负，**H_O7_1 FAIL**，不进入后续随机孪生体阶段；默认设置/策略不变。
- **O7 后续探索（2026-12-17，用户确认不补 2024/2025 历史数据后继续）**：
  - **风险预算 / 交易频率 / 净边际门禁矩阵**（`data/backtest/risk_optimization/risk_optimization.json`，点时 top30 默认 ensemble）：2024/2025/2026_275/2026_90 四窗单笔期望（%）/ MDD（%）：
    - baseline：−0.0675 / −0.1852 / −0.1519 / −0.1704；MDD 100/100/100/99.9。
    - `risk_1pct`：−0.0688 / −0.1797 / −0.1543 / −0.1653；MDD 58.5/93.6/96.1/70.3。
    - `risk_1pct + disable_breakout`：**−0.0598 / −0.1602 / −0.1347 / −0.1029**；MDD 69.4/91.3/96.3/70.9（相对 baseline 四窗期望均改善、MDD 下降，但仍全面负期望）。
    - `risk_2pct + disable_breakout`：期望同上，MDD 92.3/99.3/99.8/89.9（风险预算抬到 2% 后回撤明显变差，不如 1%）。
    - `daily_4`：−0.1596 / −0.2067 / **+0.0119** / **+0.0361**；`daily_4 + disable_breakout`：−0.0990 / −0.2201 / +0.0005 / **+0.0838**；`daily_4 + risk_1pct + disable_breakout`：期望同上，MDD 32.0/60.1/48.1/20.6（2026 两窗正、2024/2025 为负，且 2026_90 与 2026_275 重叠 → 不能作为跨期 edge）。
    - `daily_2 + risk_1pct + disable_breakout`：−0.2108 / −0.2029 / −0.0315 / +0.0315，MDD 29.7/30.0/29.0/11.2；`maxpos_2 + risk_1pct + disable_breakout`：+0.0421 / −0.1775 / −0.1663 / −0.0082，MDD 29.4/73.1/83.2/29.8（仅 2024 正，混合）。
    - `min_edge_20/30 + disable_breakout`：四窗均比 baseline 更差（如 2026_275 −0.1466/−0.1803），默认 ensemble 上净边际门槛仍无效。
    - 结论：**风险预算是回撤卫生工具（1% 优于 2%，配合 `disable_breakout` 相对改善）但不能把负 edge 变正；`daily_4` 的 2026 正值在 2024/2025 不可复现且不是独立窗口；默认配置保持不变。**
  - **单策略冻结探索**（`strategy_freeze_matrix.json`，通过 `--strategy-overrides` 将单条 ensemble 策略 `enabled=false`）：`disable_trend_pullback`（2024 −0.0932 / 2025 −0.1665 / 2026_275 −0.1155 / 2026_90 −0.1834）和 `disable_volatility_breakout`（−0.1005/−0.1899/−0.1193/−0.0590）均两窗改善两窗恶化；`disable_regime_switch` 2024/2025 恶化、2026 改善；`disable_cross_section` 四窗全恶化；`disable_breakout+trend_pullback`（−0.0323/−0.1636/−0.1573/−0.1758）与三策略组合均混合。**没有比整族 disable_breakout 更稳健的单策略冻结。**
  - **API 校验补强**：HTTP `/api/v1/backtest/run` 的 `disabled_families` 现在也在 `prepare` 阶段校验非法族名（与 CLI/settings 同口径），未知族返回 400。
  - **默认配置落地（用户批准后）**：`default_settings.json` 改为 `risk.max_trade_risk_pct=1.0`、`strategy.ensemble.disabled_families=["breakout"]`；CLI backtest 的 `max_trade_risk_pct` 缺省改为读取 settings risk 组（API `RunRequest.max_trade_risk_pct` 改为 `Option` 并回读 settings risk），前端回测页初始值同步为 1；三组黄金基准按新默认重建：90lin 1131 笔/期末 18.297/−0.1124%/MDD65.22%，90w 1303 笔/13.5479/−0.1502%/MDD75.01%，275lin 3369 笔/1.9619/−0.1262%/MDD96.01%（旧：1173/0.4367/−0.1044%；1351/0.1062/−0.1403%；3499/0.0015/−0.0795%）。新默认大幅提高期末权益/降低回撤，但固定 20 标的窗口单笔期望略退化；90lin 二次运行逐字节一致；backend 1262 passed / clippy 0；frontend typecheck+142 tests+build 通过。

### `[x]` O8 因果数据时间语义（available_at）

- **目的**：参考 AlephTX 的时间语义，区分交易所源时间、接收时间、可用时间；避免回放/信号未来泄漏。
- **做法**：行情、funding、OI、flow、signal 记录补充 `source_ts / received_at / available_at`；回测只允许 `available_at <= as_of` 的事件入场与计算特征；增加回放因果性单测与历史数据迁移/兼容策略。
- **验收**：构造未来信息污染测试能稳定失败/被拦截；现有三组黄金基准在关闭新字段时保持不变，开启后行为可解释。
- **本轮结果（2026-12-17）**：
  - **Schema/迁移**：`market_candles`、`market_metrics`、`signals` 的 `schema_baseline.json` 增 `source_ts INTEGER` / `received_at INTEGER` / `available_at INTEGER`；`market_flow`、`funding_history`、`open_interest_history` 由 `market_store::ensure_time_columns` 建表/旧库 `ALTER TABLE ADD COLUMN` 兼容；所有新列可空，旧行 NULL 时回退事件时间本身（`close_time/ts`），迁移幂等、表数不变。
  - **写入语义**：实时 `upsert_candles/upsert_metrics` 写 `source_ts=交易所 close_time/ts`、`received_at=available_at=本地写入 ms`；历史归档 `import_klines/import_metrics` 写 `source_ts=事件时间`、`received_at=本地导入 ms`、`available_at=事件时间`（历史回填按交易所发布时间可用，避免把历史数据全部藏到导入时刻之后）；信号审计 `signal_audit::record` 对存在新列的库补写 `source_ts=signal ts`、`received_at=available_at=写入 ms`（旧测试夹具缺列时自动跳过）。
  - **回测严格模式**：新增 `--strict-available-at`（HTTP `/backtest/run` 的 `strict_available_at`；`RunConfig.strict_available_at` 默认 false 且 false 时不序列化）。开启时 `load_dataset_with_causality` 读取上述三列并写入 `Dataset` 的 `bar/bar_4h/bar_1d/funding/open_interest/flow_available_at` 映射（仅含有显式时间戳的行，旧 NULL 行保持旧行为）；`window/window_4h/window_1d` 过滤 `available_at <= as_of`（`BarWindow::Owned` 仅在过滤掉未来事件时分配，默认零拷贝借用）；`bar_at` 要求 `available_at <= 事件时间`；`funding_rate_at` / `open_interest_at` / `flow_point_at` / `flow_recent` / `funding_points_at` / `open_interest_points_at` 只取已可用事件，并贯通 `strategy` 特征、`runtime_replay` 的 funding/flow/OI 与预热缓存（严格模式下丢弃 `available_at > close_time` 的晚发布 bar）、`engine` 的资金费预估/结算/buy-and-hold、`liquidation_risk` 的 OI 级联检测；晚到事件在到达 `available_at` 之后重新可用。关闭开关时不读新列、映射为空且跳过序列化，`Dataset::hash/结果/黄金基准` 不变。
  - **测试**：新增 `data::tests::future_available_events_are_blocked_until_available_at`（构造 available_at 未来污染的 bar/funding/OI/flow，断言 as_of=3000 被拦截、as_of=5000 恢复可用）、`api::causal_time_tests::strict_available_at_blocks_future_published_events_loaded_from_db`（DB 真实写入未来 available_at，strict=false 旧行为 5 根、strict=true 仅 3 根且 funding/OI/flow 均取不到污染点）、`schema::tests::migrate_adds_event_time_columns_to_legacy_tables`（旧表补三列且迁移幂等）、import 测试断言 `source_ts=2000 / available_at=2000 / received_at>=2000`。
  - **黄金基准**：关闭新字段时 `o8_golden_90/90w/275` 与 O7 黄金文件 `cmp` **逐字节一致**；`--strict-available-at` 跑 bench.db（旧行三列 NULL，无显式可用时间）时 `data_hash/metrics/trades` 与关闭时完全一致（行为可解释：无新时间列的历史库按事件时间语义），开启且新列有值时才按 `available_at` 过滤。

### `[ ]` O9 Maker / Post-only 执行仿真

- **目的**：当前 Slow TSMOM 为低频、可等待成交，适合评估 Maker 入场能节省的往返成本（理论 5→2 bps）。
- **做法**：在回放中加入限价单成交概率、排队/部分成交、撤单等待、逆向选择（markout）；对 Slow TSMOM 对照 taker 与 maker/post-only 的净期望、成交率、漏单成本；不以“假设全部成交”作为成本节省。
- **验收**：给出 maker 成交率、1s/5s/30s markout、净成本与 taker 对比；只有净期望改善且成交率/逆向选择可接受，才建议执行方式切换。
- **本轮状态**：未实施；O3 已显示慢速策略对 5→0 bps 费率仅约 0.10pct/单笔的线性敏感，执行方式切换优先级低于解决 O2/O3 的门槛问题。**

## P1 · 验证通过后的工程化与组合接入

（O5 暂缓；O7 已完成产品化与点时池消融报告/新假设验证，默认未冻结任何族；O8 已完成 available_at 因果语义；O9 未完成。）

## P2 · 研究流程与长期运行

### `[x]` O10 预注册实验账本与多重检验审计

- **目的**：防止反复试参数导致看起来有 edge。把“配置/数据哈希、窗口、trial 数、结果”固化为可审计记录。
- **做法**：manifest 记录 config/data hash、运行时间、随机种子、random twin 结果、参数邻域；同窗口重复配置不重复计独立样本；接入实验运行工具或脚本。
- **验收**：任意一次回测可从 manifest 复现；输出累计 trial 数、DSR/多重检验结果，重复运行不会“重开样本”。
- **本轮结果（2026-12-17）+ O7 更新**：生成 `data/backtest/slow_tsmom/experiment_ledger.json`（含 binary/db/脚本/快照/关键结果文件 sha256、四个窗口 data_hash、universe 快照规则与审计、O1–O7 结果摘要、可复现命令与步骤）。累计独立配置 trial：O2 参数网格 39 + O4 新退出单变量 15 + O4 组合 7 + O6 门槛 6 + O3 成本/风险新方案 19 + 基线（与 O2 base 共用不计双份）= 86 个旧配置；2026-only 预注册后续 +2 = 88；O7 族消融 10 变体 + O7 新假设过滤池 ensemble 2 变体 = 100；**O7 后续风险预算/交易频率/门禁 10 变体 + 单策略冻结 7 变体 → 累计 117 个独立配置**；DSR 用 alpha 网格 trial=39（旧）/41（含 2026 预注册）/43（含 O7 新假设）/60（含 O7 后续 17 个变体）与累计 117 口径均≈0.000；随机孪生体累计 **600 次**（O2 原 200 次 + 2026-only 两变体×两窗×100 次=400 次，seed=42）单列不计入独立配置 trial。规则固化：同窗口 + 同配置哈希只算一个样本，重复运行不重开样本；`build_ledger.py` / 预注册 / O7 脚本可重复生成。新增产物：`preregistration_2026_only.json`、`tradfi_symbols_2026.json`、`build_universe_2026_filtered.py`、`universe_top30_2026_*_filtered.json`、`prereg_2026_verdict.json`、`data/backtest/o7_family_ablation/{run_o7_ablation.py,o7_ablation.json,o7_report.json,o7_new_hypothesis_filtered_ensemble.json,o7_baseline_*.json}`、`data/backtest/risk_optimization/{run_risk_optimization.py,run_strategy_freeze.py,risk_optimization.json,strategy_freeze_matrix.json}`。注：研究脚本位于 `data/backtest/`（data/ 不入库），零 Python 仓库门禁下未纳入 `scripts/`。**

### `[ ]` O11 Slow TSMOM 影子/观察期验证

- **目的**：仅在 O1–O5 通过后，将 Slow TSMOM 以只读/影子或最小资金试验方式观察真实成交、滑点、funding 和回放一致性。
- **做法**：记录每笔信号、理论成交、实际成交、markout、资金费、回撤；与离线回放对照；不改变既有策略默认。
- **验收**：连续观察期内实际净成本、成交率、持仓周期与回放误差在可接受范围；明确是否需要进入默认组合。
- **本轮状态**：未开始（O1/O2/O3 总门槛未通过，且无实盘/影子数据接入授权；依赖 O5 评审）。**

### `[~]` O12 收口：文档、默认配置与黄金基准

- **目的**：把验证通过的改动正式收口，避免“实验代码”和“默认行为”混在一起。
- **做法**：更新 `docs/SIGNAL_MODEL_TASKS.md` 执行记录与参数说明；必要时同步 `default_settings.json`、前端设置/回测页、模型证据/策略数相关断言；重跑三组黄金基准并二次运行 cmp。
- **验收**：所有默认/回测/实盘/前端测试和 clippy 通过；默认配置变更后的三组黄金基准确定性一致，变更前默认行为不被意外改变。
- **本轮结果（2026-12-17）**：
  - 代码（P0 阶段）：`cli.rs` 补 `--slippage-bps`（回测成本生效）、`--spread-bps`、`--stop-atr-mult`；`runtime_replay.rs` 增加 `configured_signal_horizon`，仅当显式慢速持有（`max_hold_bars>24` 或 `max_hold_hours>24`）时按持有窗口估 X2 funding，默认 4h/240 不变；`engine.rs` 修正回测无历史时把区间边界未来资金费点误当下一次结算的问题；补 `configured_signal_horizon` 单测。
  - 代码（O7 阶段）：`default_settings.json` 的 `strategy.ensemble` 新增 `disabled_families: []`；`settings_api.rs` 校验可冻结族名并补单测；`backtest/api.rs` `/backtest/run` 接受 `disabled_families`；`cli.rs` 校验 `--disable-families` 族名；前端 `settings/meta.ts` / `settingsCatalog.ts` 更新 ensemble JSON 说明。
  - 黄金基准：O7 加默认空数组后三组黄金基准的 metrics/trades 与旧黄金文件完全一致；因回显配置新增 `disabled_families: []`，整包 JSON 仅多该 field（90lin 1173 笔 / 0.4367016 / −0.1044%、90w 1351 笔 / 0.1062266 / −0.1403%、275lin 3499 笔 / 0.0014951 / −0.0795%）；90lin 二次运行 `cmp` 逐字节一致（`data/backtest/o7_family_ablation/golden_{90,90w,275}.json`、`golden_90_run2.json`）。
  - 测试/clippy：`cargo test --offline` **1262 passed / 0 failed / 2 ignored**（含 O7 `strategy_ensemble_disabled_families_validates_known_family_names` 与 O8 3 个新测试；日志 `data/backtest/slow_tsmom/o8_cargo_test.log`），`cargo clippy --offline --all-targets -- -D warnings` **0 warning / exit 0**（`o8_cargo_clippy.log`）；前端 `npm run typecheck` + `npm test` **142 passed / 23 files** + build 通过（O7 前端文案变更后重跑；O8 未改前端）。
  - O8 代码：`schema_baseline.json`（market_candles/market_metrics/signals 三列）、`market_store.rs`（动态表迁移/写入时间列）、`backtest/import.rs`（历史导入时间列）、`signal_audit.rs`（信号审计时间列）、`backtest/data.rs`（availability 映射 + `BarWindow` + 访问器过滤）、`backtest/api.rs`（`load_dataset_with_causality` + strict API）、`cli.rs`（`--strict-available-at`）、`backtest/mod.rs`（`strict_available_at` 默认 false 不序列化）、`runtime_replay.rs`/`strategy.rs`/`engine.rs`/`liquidation_risk.rs`（严格模式事件过滤）。三组黄金基准与 strict 关闭前逐字节一致：`data/backtest/o7_family_ablation/o8_golden_{90,90w,275}.json` 与 O7 黄金文件 `cmp` 一致；`o8_strict_90legacy.json` 在旧 NULL 数据上与 legacy `data_hash/metrics/trades` 一致。
  - 剩余：O9/O11 未完成；O2 随机门槛与 DSR、O3 的 2024/2025 实际 funding 数据覆盖、O1 的 2026_90 子窗为后续阻塞项；2026-only 预注册过滤 A/B 失败，Slow TSMOM 停止默认集成主线；O7 已产出点时族消融报告并打通入口，默认未冻结任何族（breakout 仅列为待评审候选）。

## 总体验收门槛（任何新策略进入默认前）

1. **点时标的池**：不使用未来幸存者名单；记录每日成分与数据缺口。→ 本轮已建立快照与审计（2024/2025 受 bench.db 覆盖限制；PUMP 8h 缺口剔除回放池）。
2. **跨期正净边际**：至少两个独立市场期间，扣 5 bps taker + 滑点 + 点差 + 实际 funding 后单笔净期望 > 0。→ 2024/2025/2026_275 三主窗满足（但 2024/2025 实际 funding 缺失用默认兜底；2026_90 负）。
3. **随机对照**：随机入场孪生体胜出概率 ≥ 95%，且有效交易样本 ≥ 20 笔/窗口。→ 2024 98% / 2025 100% 过；2026_275 94% / 2026_90 2% 未过；样本量 28–82 笔。
4. **成本/风险**：0/2/5 bps 费率、滑点压力、杠杆强平与最大回撤报告齐全；不能靠杠杆尾部放大收益。→ 报告齐全；lev_2/4 出现强平尾部放大，已排除；2026_90 在保守成本仍负。
5. **统计纪律**：预注册/记录 trial 数、邻域稳健性、多窗口报告；不按单窗口调参。→ 账本已记录累计 86 配置 / alpha 网格 39 trials；DSR≈0，整体不显著。
6. **默认隔离**：未通过前默认关闭，黄金基准保持逐字节一致；通过后才改默认并重建基准。→ 通过：未改默认，三组黄金基准 cmp 一致；O5 暂缓。

**总门槛结论（2026-12-17）：Slow TSMOM 未通过总门槛（第 2/3/4/5 项存在未过项），且 2026-only 预注册过滤复验 A/B 均 FAIL（2026_90 仍负、random 87%/27% 与 82%/18%）；不进入默认组合、不新增实盘/影子执行；Slow TSMOM 主线停止默认集成，继续保留为归档研究记录。**

## 执行记录

| 日期 | 状态 | 任务 | 结果 |
|---|---|---|---|
| 2026-12-17 | 本次提交 | 已完成的前置探索 | 净边际门禁、族/费率/出场/时段 A/B、外部 OOS 失效验证、Slow TSMOM 原型四窗口正收益；默认配置未改变 |
| 2026-12-17 | 本轮提交 | **O1–O4 点时池复验、O6 门槛决策、O10 实验账本、O12 收口** | 点时 top30 快照（2024 275/3/30；2025 275/40/46→回放 45；2026_275 275/141/113；2026_90 90/42/52）与直接 SQL 审计 warnings=0、违规=0；Slow TSMOM 点时四窗 +4.717/+4.636/+4.206/**−5.915**%；O2 39 配置×4 窗邻域平台（三主窗 30/34 全正）但 random 50 孪生胜出 98/100/94/2%、bootstrap 95%CI 多含 0、DSR(39/86)≈0；O3 成本线性 5→0bps 仅约 +0.10pct/单笔仍 2026_90 负、lev2/4 强平 1–16 次且 lev4 2026_275 转负、修正 X2 慢速持有 horizon 与未来结算点（2026_275 预估 78.8bps vs 实际 37.9bps，SIREN 单笔 1741bps）、risk_1pct MDD 5.3/2.7/7.4/4.7%；O4 ATR4 平均止损 5%、2024/2026 正期望（+1.23/+1.58/+2.60%，2025 −0.29%），flip0.10 +5.27/+5.53/+5.27/−1.56% 三主窗最佳且 2026_90 收窄，timeout 不可关；O6 门槛无一致改善保持默认 0；O10 ledger 86 独立配置/39 alpha trials；默认配置未改、三组黄金基准 cmp 逐字节一致（1173/0.4367、1351/0.1062、3499/0.0015）；O5 暂缓、O7/O8/O9/O11 待办 |
| 2026-12-17 | 本轮提交（后续） | **2026-only 预注册过滤复验（用户确认仅 2026 继续）**：归因 + 固化 TradFi/商品分类 + crypto/30d上市/30d funding 尾部过滤点时 top30；A 过滤基线、B 过滤+flip0.10 两变体；100 随机孪生体/窗 | 归因：原 2026_275 crypto 47 笔 +7.79% vs TradFi 35 笔 −0.61%；原 2026_90 crypto 18 笔 −0.86% vs TradFi 10 笔 −15.01%（10 笔全亏）。过滤后 A：2026_275 82 笔 +2.974% / 66.42 / MDD47.9 / random100 胜出 87%；2026_90 29 笔 −2.836% / 35.88 / random 27%。B：2026_275 90 笔 +1.828% / random 82%；2026_90 32 笔 −0.945% / random 18%。A/B 无 warnings/违规；SIREN 持仓期 funding 尖峰 1741bps 漏过入场前过滤。预注册验收 FAIL → Slow TSMOM 停止默认集成；默认配置/Rust 代码未改；O10 ledger 更新至 88 独立配置 / 41 alpha trials / 600 random twins；黄金基准与默认行为仍保持逐字节一致 |
| 2026-12-17 | 本轮提交（O8） | **O8 因果数据时间语义**：6 张表补 `source_ts/received_at/available_at`（schema 基线 + 旧库迁移兼容）；实时/历史导入/信号审计写入三类时间；回测新增 `--strict-available-at` / API `strict_available_at`，Dataset availability 映射过滤 K 线/funding/OI/flow 的特征、成交、资金费与级联检测，晚到事件到 `available_at` 后恢复可用 | 后端 **1262 passed / 0 failed / 2 ignored**（新增未来污染数据/DB 严格加载/旧表迁移/导入时间断言测试），clippy **0 warning**；关闭新字段三组黄金基准 `cmp` 与 O7 黄金文件逐字节一致；strict 跑旧 bench.db（NULL 行）`data_hash/metrics/trades` 与 legacy 一致；未来 available_at 污染在 strict 下被稳定拦截（测试覆盖） |
| 2026-12-17 | 本轮提交（O7 后续） | **不补 2024/2025 历史数据，继续风险预算/交易频率/门禁与单策略冻结探索**：`risk_optimization.json`（10 变体×4 窗）、`strategy_freeze_matrix.json`（7 变体×4 窗）；API `/backtest/run` 补齐 `disabled_families` 非法族校验 | `risk_1pct + disable_breakout` 四窗期望相对 baseline 均改善（−0.0598/−0.1602/−0.1347/−0.1029%）且 MDD 下降（69.4/91.3/96.3/70.9%）但仍全负；`daily_4` 2026 两窗正（+0.0119/+0.0361%）但 2024/2025 负（−0.1596/−0.2067%），`daily_4+risk1+disable_breakout` MDD 32/60.1/48.1/20.6；`min_edge_20/30` 更差；单策略冻结均两窗好两窗坏（无稳健收益），`disable_cross_section` 四窗恶化；探索阶段默认未改；backend 1262 passed、clippy 0、黄金 90lin 与 O8 golden `cmp` 一致；ledger 更新至 117 独立配置 / 60 alpha trials / 600 random twins |
| 2026-12-17 | 本轮提交（默认变更/O12） | **执行用户批准的默认配置优化**：`risk.max_trade_risk_pct 0→1.0`、`strategy.ensemble.disabled_families []→["breakout"]`；CLI/API backtest 缺省风险预算改读 settings risk 组；前端回测页默认单笔风险 1；重建三组黄金基准 | backend 1262 passed / 0 failed / 2 ignored、clippy 0；frontend typecheck + 142 tests + build 通过；新黄金基准：90lin 1131 笔 / 18.297 / −0.1124% / MDD65.22%、90w 1303 / 13.5479 / −0.1502% / MDD75.01%、275lin 3369 / 1.9619 / −0.1262% / MDD96.01%；90lin 二次运行 `cmp` 一致；新默认期末权益/MDD 明显改善、单笔期望略退化；仍为负期望，不构成盈利策略 |
| 2026-12-17 | 本轮提交（O7） | **O7 点时池族消融/入口产品化/新假设**：`disabled_families` 进入 default_settings（默认 []）、settings_api 族名校验、HTTP `/backtest/run` 字段、CLI 族名校验、前端 ensemble JSON 提示；点时 top30 原始池默认 ensemble 10 变体×4 窗消融矩阵；新假设 H_O7_1（过滤 crypto 点时池 + 默认 ensemble ± 禁 breakout） | 入口一致；消融报告 `data/backtest/o7_family_ablation/o7_report.json`：基线四窗 −0.0675/−0.1852/−0.1519/−0.1704%、warnings0；无族四窗净边际全正；disable_breakout 四窗均改善组合期望（+0.28/+2.07/+2.52/+5.85 bps/笔），disable_relative_value 四窗均恶化；killing rule 仅 breakout 为候选但 2024/2025 加权净边际仍正且移除后组合仍负 → 默认保持空、待评审不冻结；H_O7_1 FAIL（过滤池 ensemble 2026_275 −0.1982% / 2026_90 −0.1883%；禁 breakout −0.1793% / −0.2682%）。backend 1259 passed / 0 failed / 2 ignored、clippy 0；frontend typecheck + 142 tests 通过；黄金基准 metrics/trades 与旧一致、仅 config 回显新增 disabled_families:[] 且重跑确定性一致；ledger 更新至 100 独立配置 / 43 alpha trials / 600 random twins |
| 2026-12-17 | 本轮提交（JSON 信号模型/GPU） | **使用新 JSON 版 K 线重训信号模型**：模型 crate 增加 63 维 ASTRA JSON packet `channel_version=2`，动态权重/推理/数据集/导出；Rust 导出 1h 全市场训练集，Python+PyTorch CUDA 在 RTX 4060 训练同构 TCN，输出兼容权重并做验证集校准 | 907 标的 / 6.50M bars / 4.07M samples；GPU 7 epochs best val AUC 0.5625、ECE 0.0586，校准后 AUC 0.5659、ECE 0.0082；Rust 可加载 v2 权重；90/275 固定窗口回测仍负（未校准 −0.1391/−0.1542%/笔），因此不注册、不改默认模型；backend 1262 passed/2 ignored、clippy 0、model crate 81 passed；默认黄金基准逐字节不变 |
| 2026-12-17 | 本轮提交（外部数据 / 跨期） | **外网开源训练数据调研 + 实际下载 + 跨期重训**：Binance Vision 官方期货档案（um 1h klines + fundingRate，300 标的 × 2024-01..2025-12 = 3,483,031 根 K 线 + 630,573 资金费）导入 `bench_ext.db`（2024–2025 覆盖 611 标的）；导出 2024–2025 训练集（3.38M 样本）与独立 2026 验证集（3.13M 样本） | GPU 训练结果（跨期 2026）：JSON packet v2 AUC 0.5476~0.5480 / ECE 0.034 / 多空净 +12.7~+31.1 bps（扣 14 bps） vs 原 K 线 v1 AUC 0.5441 / ECE 0.071 / **−403.7 bps**；JSON 化表示在跨期上稳定优于原 K 线；边际仍薄，不注册默认模型；新增候选权重 `data/backtest/ext_data/gpu_json_2024_2025_lr3e4_calibrated.json` |
| 2026-12-17 | 本轮提交（模型接入诊断） | **查清端到端回测里模型从不生效 + 实测候选/否决两种接入**：定位 `threshold=0.55` 且校准后 `p_flat` 占优导致模型几乎不产出 Long/Short；用阈值副本权重（`data/backtest/model_integration/cal_t*.json`、`t0_*.json`）做 2026_90/275/全期对比，并测 `--model-veto` 仅否决口径 | 阈值降至 0.45 后 2026_90 略好（1357 笔 / 期末 15.958 vs base 1301 / 13.442），但 275 变差（4119 / 0.489 vs 3898 / 0.643）、全期几乎持平（5005 / 0.367 vs 4742 / 0.303）；仅否决 90 变差、275/全期略好；全部窗口仍 −64%~−99%，无跨窗稳健收益 → 不注册、不改默认；`ops model-gate` 带 20 标的 10 分钟未完成（已终止），无标的运行直接 skipped |
| 2026-12-17 | 本轮提交（model-gate 修复） | **修复 `ops model-gate` 死锁**：`run_candidate_gate` 持 `db.conn` 锁时调用 `attach_context`，后者再次 lock 同一 `Mutex` 导致永久挂起；把 `attach_context` 移到锁作用域外 | 20 标的门禁 9.1s 完成：候选 calibrated v2 被 **rejected**（总收益 −61.42% vs baseline −58.45%）；5 标的虽 pass（−35.83% vs −36.91%）但样本不足且深度亏损，不注册；`signal_model::forge` 定向 10 passed / clippy 0 |
| 2026-12-17 | 本轮提交（输出口径/门禁复跑） | **校准权重输出口径修复**：含 `class_scale/class_bias` 时 `threshold` 改按方向条件占比 `p_up/(p_up+p_down)` 判定并作为 score；无校准权重逐位不变；模型 crate 新增测试；ratio 阈值扫描 0.50~0.55 | ratio 0.53 在 90/275/全期均略优于基线（90 期末 20.026 vs 13.442；275 1.527 vs 0.643；全期 0.798 vs 0.303，仍 −55%~−98%）；但 `model-gate` 20 标的 **rejected**（−63.96% vs baseline −55.37%）→ 不注册、不改默认；模型 crate 82 passed / clippy 0，主 crate 1262 passed / 2 ignored / clippy 0，黄金 90 `cmp` 逐字节一致 |
| 2026-12-17 | 本轮提交（GPU 调参） | **GPU 训练脚本增强与三组重训**：`train_gpu_json.py` 增 `--class-weights`、`--select-metric loss|auc`；跑 uniform 权重、选 val AUC、hidden32+d1,2,4,8 容量版，并各自校准/回测/门禁 | uniform 外部 AUC 0.5413 / LS −36.6bps 最差；选 AUC 外部 0.5448 / LS +86.1bps 但 e2e 三窗更差、gate rejected；容量版外部 AUC 0.5513 但 LS −156.4bps、e2e 三窗更差，gate 仅噪声级 pass（−55.315% vs −55.367%）→ 全部不注册、默认不变；基线 calibrated v2 仍最强候选 |
| 2026-12-17 | 本轮提交（全市场重训/50u 随机） | **新版 JSON K 线全市场 GPU 重训 + 50u 资金随机杠杆/仓位回测**：用 `export_train_v2`（611 标的 / 3.38M 样本）在 RTX 4060 CUDA 重训并校准；10 组随机 (leverage, margin_pct) 从 (2,10) 到 (20,50) 对比开/关模型 | GPU 训练 214.9s、best val AUC 0.5503、2026 外部 AUC 0.5473、decile LS −81.5bps；50u 回测：基线中位期末 26.35u（18.29~39.63u），开模型中位 19.84u（14.91~35.48u）更差，全部亏损 → 不注册、默认不变 |
| 2026-12-17 | 本轮提交（训练方式修正） | **GPU 横截面收益排名标签重训**：新增 `train_gpu_rank.py`；标签用未来收益跨标的 30/30/40 分位，8 bar embargo 切分，按逐时点 top/bottom 30% 净收益（扣 14bps）选 epoch | 199.6s、4 epochs、best epoch1；内部 val_csnet −122bps，2026 外部 cs_topk_net +97.0bps（AUC 0.5271）；e2e 90/275/全期 1349/4043/4896 笔、期末 12.633/0.687/0.366，仍深度亏损且不优于基线；gate 20 标的 rejected（−61.74% vs −59.18%）→ 不注册、默认不变 |
| 2026-12-17 | 本轮提交（全市场 907/联网检查） | **联网检查 + 全市场 JSON 重训 + 50u 随机杠杆仓位测试**：验证 Binance Vision 可达；确认 298 个 2026 新标的无 2024–25 月档；用 `export_v2`（907 标的 / 4.07M 样本）在 CUDA 重训并校准，10 组随机 (leverage, margin_pct) 对比 | GPU 训练 287.2s、6 epochs、best val AUC 0.5642；校准后 AUC 0.5665、ECE 0.0087；50u 回测基线中位 26.35u vs 开模型 17.27u（13.21~33.60u），更差且全亏 → 不注册、默认不变 |
| 2026-12-17 | 本轮提交（纯模型组合验证） | **GPU 推理纯模型横截面组合回测（2026 OOS）**：`eval_cs_model.py`，逐时点 score=p_up−p_down 多空 top/bottom q=10/20/30%，持有 8 根，扣 14bps；修正 ATR 收益单位换算，作废 6.9 的 +97bps（单位错误） | rank 模型多空净 −7.53/−10.09/−11.03 bps/时点（q=10 毛约 +6.5bps，t=−8.65），旧 barrier 模型 −13.59/−14.02/−14.12 bps；纯模型组合无净 edge → 模型线暂停，不改默认 |
| 2026-12-17 | 本轮提交（新方法方向模型×3） | **新方法 GPU 方向模型 3 种子**：`train_gpu_direction.py`，未来收益符号标签（不计成本）、stride=8 去重叠、80/20+8bar embargo、二分类 CE、按 val 准确率选择 | GPU 用时 158.5/105.2/93.7s；内部 val acc 0.517/0.532/0.531、AUC 0.516/0.539/0.529；2026 外部 acc 0.509/0.516/0.517、AUC 0.508/0.515/0.511、IC≈0.002，接近随机 → 不改默认 |
| 2026-12-17 | 本轮提交（Qlib 式横截面基线） | **GPU Qlib 式横截面 walk-forward 基线**：`xs_walkforward_gpu.py`，907 标的 export_v2、stride=8、末根 63 JSON+14 上下文特征、逐时点横截面 zscore 标签、rolling 120d train/30d test 7 折、MLP vs 动量基线 | 模型 7 折平均 Rank IC +0.0095（不显著）；q10 多空毛收益 −2.34bps（未扣成本已负）、净 −16.34bps；q20 净 −15.72bps；动量基线 Rank IC −0.028 → 现有特征无横截面 alpha，不改默认 |
| 2026-12-17 | 本轮提交（补独立信息源） | **联网补充 Binance metrics（OI/成交流/多空比）+ 多周期特征并 GPU 消融**：下载 30 标的×310 天 daily metrics 聚合 1h（161,218 行）；本地 1h 构造 8 维多周期特征；30 标的 GPU walk-forward 对比 5 组特征 | base_json Rank IC 0.0247 / q20 毛 +5.09 / 净 −8.91bps；base+metrics IC 0.0368（提升）/ 毛 +2.52 / 净 −11.48；base+MTF IC 0.0105；metrics+MTF only IC 0.0279 / 毛 +6.40 / 净 −7.60 → 信息有增量但仍不覆盖成本，默认不变 |
| 2026-12-17 | 本轮提交（扩样本/长持有期） | **50 标的×2025-01→2026-09 + 8/24/72h 长持有期 GPU 验证**：metrics 扩至 50 标的 553,296 行；向量化 GPU 构建 JSON+metrics+MTF 特征；walk-forward 120/30 对比 4 特征集 | 8h base+metrics IC 0.0284 q20 毛 +4.35/净 −9.65；24h base+metrics IC 0.0271 q20 毛 +9.87/净 −4.13、q10 毛 +14.98；72h metrics+MTF IC 0.0496 q20 毛 +10.29/净 −3.71、q10 毛 +30.91（样本仅 7105/208 时点，方差大）→ 长持有+独立信息源初现覆盖成本潜力，需更大样本确认，默认不变 |
| 2026-12-17 | 本轮提交（严格化复验） | **embargo + beta 残差标签 + 全特征横截面标准化 GPU 复验**：`xs_long_horizon_v2_gpu.py`，50 标的 511,733 样本，H=8/24/72h，训练结束到测试开始隔离 H 小时；标签滚动 beta 残差（720h 窗口）；特征逐时点横截面 zscore | 8h/24h q20 净 −10.36/−1.35bps；24h metrics+MTF IC 0.0237 q20 毛 +12.65/净 −1.35；72h metrics+MTF IC 0.0462 q20 毛 +12.68/净 −1.32、q10 毛 +14.87/净 +0.87（6.17 的 +30.91 回落到 +14.87，证实此前无 embargo 高估）→ 不显著、不改默认 |
| 2026-12-17 | 本轮提交（100 标的突破） | **100 标的 metrics 扩容 + 24/72/168h 长持有 GPU 复验**：metrics 扩至 100 标的 1,006,597 行；严格口径（embargo=H + beta 残差 + 横截面标准化 + 120/30 walk-forward） | 扣 14bps 后：24h base+metrics 净均值 +10.3bps（11/17 折正）；72h base+metrics 净均值 +57.7bps、中位 +57.2、14/17 折正；168h base+metrics+mtf 净均值 +414bps、11/11 折正（仅 4698 样本/11 折，肥尾风险）；336h 仅 1 折 |
| 2026-12-17 | 本轮提交（稳健性复核） | **6.20 突破的未见标的与跨标的 holdout 复核**：后 50 标的单独测试；100 标的按 5 组分产，每折 80 只训练/20 只未见标的测试 | 未见 50 标的：24h q20 净 +7.48bps（IC 0.0414，5/11 折正）；72h 净 −19.52bps（IC 0.0264）未复现；跨标的 holdout：24h IC 0.0435 但净仅 +1.02bps（6/13 折正）；72h IC 0.0036、净 +40.52bps（8/13 折正，尾部驱动）→ 6.20 不稳健，不可实盘 |
| 2026-12-17 | 本轮提交（早停+集成） | **内层早停 + 3 种子集成 + 跨标的 holdout**：每折内层 20% 时间验证早停（带 embargo），3 种子平均；测试 base/metrics/MTF 特征集 | 时间 walk：H24 base+metrics 净 +6.62；H72 metrics+MTF IC 0.0555、q20 净 +29.74bps；但跨标的 holdout 全部为负：H24 base+metrics −5.70（IC 0.0437）、metrics+MTF −26.71；H72 base+metrics −58.02、metrics+MTF −25.04（IC 0.0299）→ 同池改进但跨标的失败，不改默认 |
| 2026-12-17 | 本轮提交（rank 目标） | **横截面 rank 目标 + 5 种子集成 + 早停 GPU 重训**：标签改 beta 残差收益的逐时点 rank（[-1,1]），内层早停，5 种子平均 | 时间 walk：H24 base+metrics+MTF IC 0.0454（7/17 折>0.05）；H72 metrics+MTF IC 0.0573（10/17 折>0.05）；跨标的 holdout 平均 IC：H24 base+metrics 0.0594、H72 base+metrics+MTF 0.0623；但并非每段 >0.05（最好 10/17 折），且多空 PnL 转负 → 不改默认 |
| 2026-12-17 | 本轮提交（210 标的增强） | **metrics 扩至 210 标的 + 资金费/滚动 zscore/横截面 rank 特征 + ridge 线性集成**：GPU 特征与训练；beta 残差 rank 标签；5 种子 MLP+线性+早停；17 折 walk-forward + 16 折跨标的 holdout | 平均 IC 普遍 0.05~0.063：H24 base+metrics+MTF 0.0618（0 负折、13/17 折>0.05、min +0.0106）；H24 metrics+MTF 0.0627（0 负折、min +0.0284）；H72 metrics+MTF 0.0615（2 负折、10/17>0.05）；holdout 0.05~0.06；仍非每折 >0.05，PnL 仍多为负 |
| 2026-12-17 | 本轮提交（截尾风控 PnL） | **210 标的 rank 模型 + beta 残差 PnL + 单笔 ±5% 截尾**：`--pnl-clip-pct 5.0`，其余同 6.24，仅时间 walk-forward | H24 四个特征集 PnL 全部转正：base+metrics IC 0.0662 / q20 毛 +17.99 / 净 +3.99bps（q10 毛 +23.49）；base+metrics+MTF IC 0.0676 / q20 净 +3.90；metrics+MTF IC 0.0691 / 净 +2.36；base_json 0.0592 / 净 +1.08；H72 固定 ±5% 仍负（−2.0~−8.8）→ 需按波动率/持有期截尾，默认不变 |
| 2026-12-17 | 本轮提交（缩放截尾+holdout） | **截尾按 sqrt(H/24) 缩放 + 跨标的 holdout 复验**：24h ±5%、72h ±8.66%；210 标的 / 增强特征 / rank 目标 / 5 种子+ridge / 早停 / embargo；17 折时间 walk-forward + 16 折跨标的 holdout | H24：IC 0.059~0.069、ICIR 1.58~2.36，时间净 +0.87~+4.16bps；holdout base+metrics IC 0.0596/净 +1.36、base+mtf 0.0562/+0.75、metrics+mtf 0.0604/−0.71。H72：时间 IC 0.0506~0.0601、净 +5.08~+6.27；holdout base+mtf **IC 0.0553/ICIR 1.09/净 +6.54bps**，base+metrics 0.0476/+5.65，metrics+mtf 0.0571/−3.75 → 时间与跨标的均转正，未含资金费，默认不变 |
| 2026-12-17 | 本轮提交（310 标的） | **metrics 扩至 310 标的 + 缩放截尾 holdout 复验**：再下载 100 标的 metrics；同 6.26 全流程（GPU，17+17 折） | H24 时间 IC 0.0605~0.0696，base+mtf IC 0.0682/ICIR 2.12/0 负折/净 +4.50bps，metrics+mtf 0.0696/2.30/+5.05；H24 holdout base+metrics 0.0522/+6.00（12/17），metrics+mtf 0.0489/+2.32。H72 时间 metrics+mtf IC 0.0654/ICIR 1.74/净 +12.27；H72 holdout base+mtf IC 0.0501/净 +22.04（14/17），base+metrics 0.0554/+14.68（12/17），metrics+mtf 0.0528/+7.71（13/17）→ 全转正，未含资金费，默认不变 |
| 2026-12-17 | 本轮提交（全市场 637+） | **补齐剩余 351 标的 metrics 到全市场（661 文件）+ 全量复验**：3,764,378 有效样本；同 6.26 全流程（GPU，17+17 折，缩放截尾） | H24 时间 IC 0.0696~0.0742（metrics+mtf IC 0.0740/ICIR 2.22/0 负折/净 +7.56；base+mtf 0.0742/净 +8.06）；H24 holdout base+metrics IC 0.0561/净 +9.86（13/17），metrics+mtf 0.0651/+8.27（13/17）。H72 时间 metrics+mtf IC 0.0634/ICIR 1.57/净 +11.34；H72 holdout metrics+mtf IC 0.0603/净 +1.86（13/17，1 负折）；全正净，未含资金费 |
| 2026-12-17 | 本轮提交（含资金费） | **全市场 + 真实资金费**：bench_ext funding_history 按持有期求和（多扣空收），其余同 6.28（637 标的、beta 残差 rank、增强特征、5 种子+ridge、早停、缩放截尾、17+17 折） | H24 时间 IC 0.0667~0.0714、净 +4.45~+6.41bps；H24 holdout base+metrics IC 0.0519/净 +8.44（13/17），metrics+mtf 0.0621/+6.74（12/17），base+mtf 0.0619/+7.85；H72 时间 metrics+mtf IC 0.0578/净 +6.87；H72 holdout base+mtf IC 0.0382/净 +3.84（11/17）→ H24 含资金费仍正，默认不变 |
| 2026-12-17 | 本轮提交（接入信号模型） | **本地项目信号模型接入**：训练冻结 `xs_rank_base77.json`（77 维 base，5 种子 MLP+ridge，H24，val IC 0.093）；新增 `nq-qxqy::xs_rank` 模块与 `main.rs`/`backtest/strategy.rs`/`cli.rs` 对 `nq-xs-rank-v1` 自动分流；支持 `--serve`/`--analyze`/`ops backtest --weights` | 模型 crate 83 passed、主 crate 1262 passed / 2 ignored；20 标的 2026_90 回测实测运行成功（1223 笔，nq_qxqy 胜 1006 笔）；默认配置与 live 引擎未切换 |
