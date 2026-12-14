# 上下文历史（回测帧扩展输入）预注册（2026-12-14）

- 状态：**预注册；实现已完成，数据自启用之日起积累**
- 关系：U 线（`2026-12-14-unified-signal-model-prereg.md`）的数据前置；按 `2026-12-10-signal-model-e-c-d-design.md` §12 治理规则登记为新数据源。
- 范围：把实盘已经在用的上下文按时间落库，回测帧按 `as_of` 取回。**不回填历史、不改线上策略配置、不注册权重。**

## 1. 目标

让回测帧与实盘帧在扩展输入上口径一致：实盘当时用到的上下文，回测在同一 `as_of` 能取到同样的值；取不到就按缺失处理，不插值、不用未来数据。

## 2. 数据来源（按项目现有集成原样记录，不新增来源）

| 类别 | 项目现有来源 | 代码位置 |
| --- | --- | --- |
| 新闻 | 1ms.news，写入 `news_messages` | `news/mod.rs` |
| 恐惧贪婪 | alternative.me | `market_context.rs:407` |
| 宏观（稳定币、MVRV、DXY、US10Y、VIX） | DefiLlama、CoinMetrics、FRED | `market_context.rs:541-586` |
| 清算统计与密集区 | 币安 forceOrder 流 | `market_context.rs:150` |
| 散户多空比、主动买卖比、基差、买卖盘大单墙 | 币安 `fapi.binance.com` | `market_context.rs:675-780` |
| 订单流（主动买卖差、VPIN）、footprint | 币安 aggTrade / depth | `book_stream.rs` |

说明：恐惧贪婪与宏观在项目里不是币安数据，本预注册按现有来源记录，不替换成币安口径。

决定（2026-12-14，用户）：恐惧贪婪与宏观**保持原状**，继续使用上表的外部来源；不改成币安派生口径，不重标定策略阈值。上下文历史照常记录这两类输入。

## 3. 存储（冻结）

```sql
CREATE TABLE context_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind VARCHAR(32) NOT NULL,
  symbol VARCHAR(32) NOT NULL,      -- 市场级用 '__market__'
  as_of_ms INTEGER NOT NULL,
  payload TEXT NOT NULL             -- JSON，键即扩展键
);
CREATE UNIQUE INDEX ix_context_history_lookup ON context_history (kind, symbol, as_of_ms);
```

| 项 | 值 |
| --- | --- |
| 类别 | `fear_greed`、`macro`、`liquidation_ready`、`symbol_context`、`liquidation`、`liquidation_cluster`、`flow`、`footprint` |
| 写入节流 | 同一 `(kind, symbol)` 至少间隔 60 秒 |
| 心跳 | 内容未变时按类别补写：订单流/footprint 1 分钟，清算/密集区 2 分钟，标的上下文 5 分钟，清算就绪 10 分钟，恐惧贪婪 30 分钟，宏观 6 小时 |
| 保留 | 30 天，按天清理 |
| 写入时机 | 每次实盘刷新快照后（与模型是否激活无关） |

新闻不重复落库：回测直接按 `as_of` 读 `news_messages`。

## 4. 回放口径（冻结）

- 每类取 `as_of_ms ≤ as_of` 且在有效期内的最新一条；超过有效期即视为缺失。
- 有效期：恐惧贪婪 2 小时，宏观 48 小时，清算就绪 1 小时，标的上下文 10 分钟，清算/密集区/订单流/footprint 5 分钟。
- 新闻：窗口 `[as_of − 120 分钟, as_of]`，最低重要度 2，语义与实盘 `event_signal` 一致（批量与逐标的已逐项比对）。
- 截面派生量（广度、平均相关、波动名次、与 BTC 相关性）不落历史，由证据引擎从帧内标的推导。
- 实盘与回测共用同一套「快照 → 扩展键」映射（`context_history::add_snapshot`）。

## 5. 验收（冻结）

| 判据 | 阈值 |
| --- | --- |
| 无未来数据 | `as_of` 之后的记录与新闻在任何回放时点都不可见 |
| 缺失即缺失 | 过期或无记录时不写键，不插值、不回退到更早的记录 |
| 实盘/回放一致 | 同一 `as_of` 下，回放取到的扩展键与实盘当时写入的一致（单元测试覆盖节流、心跳、有效期、新闻窗口） |
| 写入量 | 每标的每类 ≤ 1 条/分钟 |
| 不影响主流程 | 写入失败只告警 |

## 6. 与训练、评估的关系

- 历史从启用之日起积累；训练库 `F:\nanoquant-training\backtest_nq.db` 没有 `context_history` 与 `news_messages`，训练数据里这些证据没有支持。
- 按 U 线 §4 的规则，`support` 不足的证据名不得写进 `weights.evidence.names`；在训练数据具备支持之前，这些证据在模型里按不可用屏蔽。
- 要让训练数据带上这些输入，需要把历史数据落到训练所用的库（回填或同步），属另立预注册。

## 7. 不做

不回填历史；不把非币安来源换成币安口径；不改标签、阈值、线上策略配置；不注册权重；不因回测帧有了扩展输入就放宽 U 线的证据固定规则。

## 8. 风险

- 记录是分钟级快照，回测决策周期是 1h：回放取到的是 `as_of` 前有效期内的最新快照，不是逐笔窗口。
- 录制依赖引擎运行；引擎不运行时没有记录。
- 写入量随标的数增长：100 标的满负荷约每分钟数百行，30 天保留期内数据库体积会增长。

## 9. 同步到训练库与训练导出（2026-12-14 追加）

命令：

```
ops context-sync --db <主库> --to <训练库> [--start-ts ms --end-ts ms] [--dry-run] [--migrate]
```

| 规则 | 内容 |
| --- | --- |
| 目标库 | 必须已存在；不新建文件，不在目标库跑主库迁移 |
| 缺表 | 按源库的建表语句在目标库创建，索引同理 |
| 写入 | `INSERT OR REPLACE`，重复执行幂等；`--dry-run` 只统计 |
| 源库缺表 | 报错并提示迁移（启动一次引擎，或本命令加 `--migrate`） |
| 同库保护 | 目标库与源库相同时拒绝 |

训练导出：`ops model-export` 按样本时点读取上下文历史（逐条点查，语句缓存复用）与新闻（窗口内预加载后按 `as_of` 聚合），写入证据向量；没有读取器时与旧行为一致。

现状（2026-12-14）：主库已迁移到 36 张表；训练库 `backtest_nq.db` 已建 `context_history` 与 `news_messages`（含唯一索引）。两库目前都是 0 行，训练数据里这些证据仍无支持。

限制：导出逐样本点查，100 万样本约增加 1–2 分钟。

## 10. 存量查看（2026-12-14 追加）

`ops context-stats --db <库路径>` 输出上下文历史各类别的行数、时间范围、标的数，以及新闻的行数与时间范围（只读）。用于判断新数据维度是否已积累到可以另立预注册的程度。

现状：主库与训练库都是 0 行。积累的前提是引擎实际运行（实盘每次刷新快照后录制）。

用户决定（2026-12-14）：不创建定时同步任务。下次训练前手动运行一次 `ops context-sync --db F:/nanoquant/data/nanoquant.db --to F:/nanoquant-training/backtest_nq.db` 即可。

离线核对：`live_record_sync_replay_roundtrip` 用实盘同一套写入入口（清算、强平就绪开关、主动成交、盘口）造数据，走「采集 → 录制 → 同步 → 回放」全链路，核对回放值与实盘采集逐键一致、训练库与主库一致、新闻随行同步。footprint 价格经 JSON 往返后可能差 1 个最低有效位，按相对误差 1e-12 比较；其余键逐位相等。
