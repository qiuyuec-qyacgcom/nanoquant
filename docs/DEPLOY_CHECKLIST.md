# 半 AI 优化 M0 部署清单

> 适用版本：nanoquant v1.1.0（2026-11-29 构建）
> 范围：P0 数据口径与风控修复（T0.1–T0.8）
> 约束：本轮只做本地代码、测试与构建脚本；线上部署由运维按本清单执行。

## 1. 构建与门禁

在仓库根目录执行：

```bash
cd rust/nanoquant
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --no-run
# 按 --no-run 输出的可执行文件直接运行，避免 FSM 对 cargo test 全量的拦截
```

前端：

```bash
cd frontend
npm ci
npm run typecheck
npm test -- --run
npm run build
```

构建产物：

- Rust 二进制：`rust/nanoquant/target/release/nanoquant`（由 `cargo build --release` 生成）。
- 前端静态资源：`frontend/dist/`（由 `npm run build` 生成）。
- 数据库迁移：启动时由 `schema::migrate` 自动补列，不需要手工执行 DDL。

## 2. 部署前备份

```bash
# 1) 数据库整库备份
cp -a data/nanoquant.db "data/backups/nanoquant-$(date +%Y%m%d-%H%M%S).db"

# 2) 记录当前线上版本与构建时间
curl -fsS http://127.0.0.1:8899/api/v1/health | tee /tmp/nanoquant-health-before.json
```

备份文件与 `data/.master_key` 分开保存；只恢复数据库、不恢复密钥会导致 AI 凭证无法解密。

## 3. 部署步骤

按现有运维流程执行 `scripts/update.sh`；本清单不自动操作线上。

```bash
bash scripts/update.sh
```

顺序要求：

1. 先备份数据库与当前二进制。
2. 再更新代码、构建 Rust 与前端。
3. 最后重启 `nanoquant.service`。

## 4. 版本核对

部署后核对三个位置，三者必须一致：

```bash
# 1) 探活接口
curl -fsS http://127.0.0.1:8899/api/v1/health

# 2) 系统信息接口
curl -fsS -H "Authorization: Bearer <token>" \
  http://127.0.0.1:8899/api/v1/system/info

# 3) 管理后台「系统」页：版本行显示 app v1.1.0 · 构建 <时间>
```

`build_time` 是 Unix 秒，来自 `rust/nanoquant/build.rs`；与本地构建时间对不上说明服务器仍在跑旧二进制。

## 5. 数据库迁移

启动时 `schema::migrate` 会补齐以下列（已存在则跳过）：

| 表 | 新增列 | 用途 |
|---|---|---|
| `positions` | `entry_fee` | 开仓手续费，部分平仓按比例分摊 |
| `positions` | `ai_action` / `ai_scale` / `ai_reviewed` | 开仓 AI 复核结论 |
| `positions` | `ai_provider` / `ai_model` / `ai_prompt_profile` / `ai_latency_ms` | AI 复核来源与延迟 |
| `trades` | 同上 AI 元数据列 | 成交继承开仓 AI 结论 |

新增列都有默认值，旧数据可继续读取；`trades.reviewed` 仍是复盘状态，AI 复核状态看 `trades.ai_reviewed`。

迁移后抽样核对：

```sql
SELECT id, symbol, status, entry_fee, fees FROM positions ORDER BY id DESC LIMIT 10;
SELECT id, symbol, exit_reason, ai_action, ai_reviewed, ai_reason, fees
FROM trades ORDER BY id DESC LIMIT 10;
```

## 6. 部署后验收

| 项 | 检查方法 | 通过标准 |
|---|---|---|
| 手续费 | 任选一笔平仓，核对 `trades.pnl` 与 `trades.fees` | `pnl` 已扣开仓费+平仓费；`fees` 为两费合计 |
| 归因 | 交易所条件单触发的平仓 | `exit_reason` 为 `stop_loss` / `take_profit`，不是 `venue_sync` |
| 连亏 | 连续亏损平仓 | `engine_state.consecutive_losses` 递增；达到阈值后写 `loss_halt_until` |
| AI 元数据 | 新开仓后查 positions / trades | `ai_reviewed=1`，`ai_action`、`ai_scale`、`ai_provider`、`ai_model` 有值 |
| AI 双向 | 管理后台「半 AI 运行」面板 | 4h/8h/24h 三行均能显示否决组与采纳组样本、净收益、胜率 |
| RTT | 管理后台「下单 RTT」 | 显示最近 500 笔订单的 p50 / p95 / p99 |
| 限频 | 触发 429/418 后看事件面板 | 出现「开仓已暂停: 交易所限频 429/418」，平仓仍可执行 |
| 版本 | `/api/v1/health` 与系统页 | `version=1.1.0`，`build_time` 与本轮构建一致 |

## 7. 回滚

代码回滚：

```bash
git log --oneline -5
git checkout <上一个稳定 tag 或 commit>
bash scripts/update.sh
```

数据库回滚：

- 新增列向后兼容，通常不需要回滚数据库。
- 若必须回滚到 M0 之前的版本：停服务 → 用第 2 步备份覆盖 `data/nanoquant.db` → 启动旧二进制。
- 回滚后核对 `/api/v1/health` 的版本与构建时间，确认旧二进制已生效。

## 8. 本轮未部署项

- 线上 `scripts/update.sh` 执行与真实交易所联调不在本轮本地范围。
- 线上 13 笔历史交易的最终归因以本地基线报告为参照，部署后用第 6 节 SQL 复核。
- 研究脚本（T1.x）、评分模型替换（T1.10–T1.12）尚未进入本轮部署。

## 9. 风险提示

- `max_order_rtt_ms` 是新增的 `risk` 参数，默认 5000 ms；改得过低会在正常网络抖动时暂停开仓。
- 限频暂停只拦截新开仓，不拦截平仓；若交易所整体不可用，平仓仍可能失败，需要人工兜底。
- AI 元数据列在同一事务内写入；旧库缺列时不会阻断开仓，但审计字段会为空。
- `trades.pnl` 已改为净盈亏（扣两费）；与历史毛盈亏报表对比时要统一口径。