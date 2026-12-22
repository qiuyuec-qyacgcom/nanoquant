# 参考与设计映射

本轮联网检索找到多个同名项目，最相关的是：

- [EazyNick/AstraQuant](https://github.com/EazyNick/AstraQuant)：PPO + Transformer 的股票交易实验，强调 Agent/环境/组合管理/风险管理/经验记忆分层。
- [lilizero123/AstraQuant-Platform](https://github.com/lilizero123/AstraQuant-Platform)：本地量化桌面平台，强调策略研发、回测、AI 助手、数据源与风控一体化。

NQ-Godkiller 不复用上述代码，只吸收“分层、可组合、可审计、AI 辅助”的工程原则，并按本项目需求改成 **策略即数据 + 加权共识 + AI 同向门禁 + 平仓反馈**：

| 原则 | NQ-Godkiller 实现 |
|---|---|
| 策略与执行解耦 | 每个策略独立 JSON，执行器只读注册表 |
| 策略可热插拔 | `add/patch/weight`，原子写，版本 +1 |
| 多策略加权 | 基础权重 × 动态权重 × 新闻/regime 调整 |
| AI 二次复核 | `ReviewPacket` + 60 字总结 + 同向门禁 |
| 反馈学习 | 平仓 `pnl_pct` 更新动态权重 |
| 可审计 | `_index.json` SHA-256、决策流 JSONL、状态文件 |
| 紧凑表示 | `code` 短符号 + `NQG1` zlib+base64 token |

公开策略来源见 [SOURCES.md](SOURCES.md)。所有规则均为 DSL 重写，不包含私有实现或保证收益的承诺。
