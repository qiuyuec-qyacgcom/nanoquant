# AlephTX/aleph-tx 有什么可取之处

> 结论先行：AlephTX 不是靠某个“赚钱策略”取胜的项目，而是一套把**执行不确定性、数据可得时间、研究可证伪性**工程化的高频/永续基础设施。它对 NanoQuant 最值得学的，不是 Go/Rust 共享内存或 10 小时协议本身，而是三个一等公民原则：**先把风险预算和意图持久化再下单、撤单未确认前绝不释放敞口、回放严格按“当时真正可得的信息”推进**。如果只选三样带走，我建议是 `typestate + 预占敞口 + fail-closed 日志`、` deterministic chaos simulation`、以及 `available_at_ms 因果回放与封存评测`。

## 一、项目画像

- 定位：AlphaWink 的永续合约执行与研究基础设施；Go feeder 采行情/私有事件，通过共享内存交给 Rust 执行器和策略；Python 做研究、数据湖与验证，React 做监控台。
- 规模：Rust 主 crate 约 12.6 万行 + 4 个 workspace crate 约 1.3 万行，合计约 13.9 万行；另有 Python 研究栈、Go feeder、TypeScript dashboard。
- 元数据：MIT，主语言 Rust；创建于 2026-02-13，最近推送 2026-12-16；64 stars / 24 forks（截至 2026-12-17）。
- 特点：文档密度高，包含 runbook、架构评审、研究协议、历史失败复盘；对外定位是“执行与研究基础设施”，不是黑箱策略产品。

## 二、最值得学的六个设计

### 1. 执行核心：用类型和 RAII 把“先风控、再持久化、再发单”变成编译期顺序

`crates/aleph-exec/src/typestate.rs` 把订单生命周期拆成 `DraftIntent -> RiskReservedIntent -> JournaledIntent -> DispatchedOrder`，每步由不同类型约束，不能越过风控或日志直接发单。风险预占用 `ExposureReservationLedger`（原子 CAS）和 `ReleaseGuard`（Drop 自动回滚）管理，正常路径显式释放、异常路径不会泄漏或重复释放。

同时，`risk_pipeline.rs` 有一个很关键的细节：**ReduceOnlyExit / EmergencyHedge / CancelAll 等降风险动作豁免入场风控**，即使时钟回归、日亏熔断、风控停机也不能把平仓/撤单卡住；而时钟回归会把系统置为 `Halted` 且不允许自动恢复。这个“不对称”比单纯多写几个 if 更值得学。

### 2. 把“不确定的敞口”当一等公民：Pending cancel 不释放风险

README 和 `UnifiedOms` 的核心不变量是：**撤单在途时订单仍可能成交，所以必须继续占用敞口，直到拿到权威终态和 fill coverage 证据**。这解决的是很多交易系统最危险的状态空洞：本地以为撤了、实际交易所又成交了。

`UnifiedOms` 还区分 gateway accepted、pending cancel、pending modify、terminal，并按 `(venue, market, trade_id)` 做成交去重；终态订单还要等成交回执覆盖完毕才释放预占。执行日志 `ExecutionJournal` 是 append-only JSONL + 严格单调 `session_epoch` + sidecar，遇到未决意图、未配对 `SessionStart` 或 `ShutdownUnverified` 就拒绝重启，必须带外部证据做 `ReconciledRecovery`。这就是把“重启安全”写进状态机，而不是依赖运维记忆。

### 3. DST：用确定性混沌测试证明执行不变量

`crates/aleph-exec/src/dst/` 和 `tests/dst_chaos_sim.rs` 做的是单种子可复现的混沌模拟：注入 WS 乱序/丢包/断线、HTTP 429/502、不确定超时、部分成交、撤单成交竞态、崩溃与跨日 rollover 等故障，并检查资金守恒误差 `<= 1e-9`、排空后残留仓位 `<= 1e-9`、预占缺口 `<= 1e-9` 等硬不变量；同一 seed 的 `DstReport` 必须字节级一致，16 个 seed 的状态哈希还要互不相同。

这比“单测覆盖某个函数”高一个层次：它验证的是**故障组合下的系统不变量和可复现性**。对执行系统来说，这是非常值得移植的测试范式。

### 4. 数据时间语义：严格区分 source time、received_at_ms、available_at_ms

项目在 capture/replay 中明确把交易所源时间、采集器收到时间、信息真正可用于决策的时间分开，并校验 `available_at_ms >= received_at_ms`、不可回退、不可早于当前 replay group；研究数据湖甚至明确要求按 `available_at_ms` 而不是 `source_time_ms` 排序/ASOF JOIN，理由是“把网络延迟的行情挪回交易所时间会制造虚假套利”。

配套的共享内存设计也很扎实：Go 写、Rust 读的 BBO 使用 seqlock + 每标的版本号，私有事件用 V2 ring（1024 槽 × 128 字节、奇偶 generation、producer_epoch），有 gap、溢出、槽损坏就置 integrity alarm 并要求对账；CI 还跑 Loom、Miri、Go race 与跨语言 ABI 校验。这里真正值得学的是**数据契约和失效语义**，而不是一定要用共享内存。

### 5. 研究纪律：连续窗口、预注册冻结、一次性封存评测

`TEN_HOUR_RESEARCH.md` 和 `INDEPENDENT_STRATEGY_RESEARCH.md` 定义了连续 10 小时决策窗口、状态跨 shard 延续、warm-up/terminal drain 单列、配置与数据切分先冻结；`scripts/aleph_sealed_eval_gateway.py` 用 SHA-256 manifest、文件锁、一次性 ledger、允许列表评测器和 pending marker 防止重复使用 holdout；项目还把 Quant profit、Hedge arbitrage、Incentive turnover 三条研究线分别记账、分别风控，不互相补贴。

更难得的是它保存负面结果和“未验证项”：例如资金费 screen 的结论不被包装成结构性套利，承诺未确认的 incentive/points 一律按 0 计，缺证据就标记 `unverified`。这套“证据等级”意识比很多只展示漂亮回测曲线的项目可靠得多。

### 6. 工程治理：强 lint + 机械门禁 + 可操作的运行手册

- `Cargo.toml` 直接 deny `unwrap_used`、`undocumented_unsafe_blocks`、`todo`、`dbg_macro`、`unimplemented`、`await_holding_lock`。
- `scripts/check_repo_hygiene.py` 检查文件行数棘轮（新文件 ≤800 行，存量文件有祖父上限）、敏感字段、受保护策略/签名库 SHA-256、Git 索引卫生。
- CI（`.github/workflows/ci.yml`）覆盖 fmt、clippy、Go vet、Rust/Go/Python 测试、Miri、Loom、cargo-deny、links、ruff、pyright、便携构建 RPATH、所有 example profile 离线检查。
- 运行模式分 `--check` / `--shadow` / `--canary-preflight` / `--canary` / `--flatten-once`，并有明确的实盘授权与回滚约束。项目把“离线通过不等于上线授权”写进文档，这是很成熟的边界意识。

## 三、对 NanoQuant 的落地优先级

NanoQuant 目前是单交易所（Binance）、Rust 主服务 + SQLite + Vue，已经具备同一套多策略回放、黄金基准、风险预算、ADL/清算风控等基础。建议不要直接搬 AlephTX 的 Go+SHM+多 venue 架构，而是按以下顺序吸收：

| 优先级 | 借鉴项 | 在 NanoQuant 的最小落点 |
|---|---|---|
| P0 | 执行意图日志与“不确定敞口”状态机 | 在 `execution.rs` / `live` 路径增加 append-only intent journal + epoch/recovery 门禁；把 pending cancel 的敞口保留到终态+成交覆盖确认；平仓/撤单/降风险动作绕过入场风控；重启前检查未决 intent |
| P0 | 类型状态机/预占守卫 | 至少把 `Draft -> RiskReserved -> Journaled -> Dispatched` 作为纯 Rust 状态层引入；用 RAII guard 防止异常路径泄漏预占 |
| P1 | 确定性执行故障测试 | 为实盘/模拟执行器加固定 seed 的确定性模拟：重复/乱序成交、撤单成交竞态、部分成交、超时、重启、行情缺口；断言敞口/资金守恒与幂等 |
| P1 | 数据可用时间与回放因果性 | 在行情/信号/成交存储中显式记录 `source_ts`、`received_at`、`available_at`；回测和决策只使用 `available_at <= as_of` 的事件，禁止用交易所时间“回填”未来信息 |
| P2 | 研究预注册与一次性评测 | 把现有 G1/G2、S1–S7 的对照矩阵进一步固化为 manifest（配置/数据哈希、一次评测、失败也记账），并保持“未验证/未确认=0 价值”口径 |
| P2 | 工程门禁 | 对核心执行/风控文件启用 `unwrap_used = deny`、unsafe 记录、文件行数上限、仓库卫生脚本；在 CI 中加入 golden replay 与执行故障套件 |

## 四、哪些地方不能照搬

1. **复杂度与运维成本很高**：约 14 万行 Rust + Go feeder + 共享内存 + 多 venue + Python lakehouse + 多主机/东京边缘节点，单交易所、小团队或低延迟需求不强时，照搬会显著增加故障面。正确做法是只取“状态机、日志、幂等、对账、时间语义”这些原则。
2. **平台与供应链依赖**：原生 Lighter signer、x86-64 Linux 目标、外部行情/账户依赖、多个 venue 的私有限制和字段语义；其 `src/native` 二进制需要单独审阅来源、许可与升级链，不能因为 MIT 就当成完全透明的纯 Rust 项目。
3. **项目仍处于高频迭代与严审阶段**：仓库自己的架构/可靠性计划里仍有“尚未通过放行审查”“暂停升级”等记录，说明它是一套持续演进且敢于暴露问题的工程系统，不是可直接复制到生产的成熟成品；另外 64 stars / 创建不到一年，也缺少长期实盘样本的第三方验证。
4. **它不是策略 alpha 的证明**：其研究文档反而大量记录负面结果与未验证假设。学习它的基础设施和验证方法，不应把其中的策略参数、venue 逻辑或“10 小时窗口”当作收益保证。

## 五、一句话总结

AlephTX 最可取的是**把交易系统当成“状态机 + 证据链 + 可证伪研究流程”来建造**：执行上不允许不确定状态被当作安全状态，数据上不允许未来信息混入历史，研究上不允许未验证的结论进入账本，工程上用机械门禁和故障模拟把这些约束固定下来。这四点是 NanoQuant 目前最值得吸收、也最容易以较小代价落地的部分。
