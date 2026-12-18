<script setup lang="ts">
/**
 * NQ-BT 回测页面：NQ-QXQY 信号同源、历史数据点时切片、成本/强平/组合风控。
 * 运行是同步的（模型按 bar 评估），按钮期间禁用；结果同时落库可供历史查看与导出。
 */
import { onMounted, ref } from 'vue'
import { http } from '../api/client'
import { timeStr } from '../utils/format'

function dateDaysAgo(days: number) {
  const date = new Date()
  date.setDate(date.getDate() - days)
  return date.toISOString().slice(0, 10)
}

const symbols = ref('BTCUSDT,ETHUSDT')
const startDate = ref(dateDaysAgo(30))
const endDate = ref(dateDaysAgo(0))
const timeframe = ref('1h')
const modelVersion = ref('nq-qxqy-1.0.0')
const modelVersions = ref<string[]>(['nq-qxqy-1.0.0'])
const equity = ref(10_000)
const marginPct = ref(20)
const leverage = ref(3)
const maxPositions = ref(3)
const maxSame = ref(2)
const maxTradeRiskPct = ref(1)
const maxPortfolioRiskPct = ref(0)
const maxDailyEntries = ref(0)
const minNetEdgeBps = ref(0)
const maxHoldBars = ref(0)
const stopPct = ref(0)
const tpPct = ref(0)
const takerBps = ref(5)
const slippageBps = ref(1)
const spreadBps = ref(2)
const allowPartialUniverse = ref(false)
const decisionInterval = ref(1)
const running = ref(false)
const error = ref('')
const result = ref<any>(null)
const runs = ref<any[]>([])
const mode = ref<'single' | 'walkforward' | 'grid'>('single')
const trainBars = ref(240)
const testBars = ref(120)
const embargoBars = ref(12)
const currentRunId = ref('')
const folds = ref<any[]>([])
const gridMargins = ref('10,20,30')
const gridLeverages = ref('2,3,5')
const gridSlippages = ref('0,1,2')
const gridEntries = ref<any[]>([])

function ms(date: string) {
  return new Date(`${date}T00:00:00Z`).getTime()
}

function sleep(ms: number) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function toNumbers(value: string): number[] {
  return value.split(',').map((item) => Number(item.trim())).filter((item) => Number.isFinite(item) && item >= 0)
}

async function runBacktest() {
  const list = symbols.value.split(',').map((s) => s.trim().toUpperCase()).filter(Boolean)
  if (!list.length) { error.value = '请填写至少一个标的'; return }
  if (ms(endDate.value) <= ms(startDate.value)) { error.value = '结束日期必须晚于开始日期'; return }
  running.value = true
  result.value = null
  folds.value = []
  error.value = ''
  const clientRunId = typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `bt-${Date.now()}`
  currentRunId.value = clientRunId
  const payload: any = {
    client_run_id: clientRunId,
    symbols: list,
    start_ts: ms(startDate.value),
    end_ts: ms(endDate.value) + 86_400_000 - 1,
    timeframe: timeframe.value,
    initial_equity: equity.value,
    margin_pct: marginPct.value,
    leverage: leverage.value,
    max_positions: maxPositions.value,
    max_same_direction: maxSame.value,
    max_trade_risk_pct: maxTradeRiskPct.value,
    max_portfolio_risk_pct: maxPortfolioRiskPct.value,
    max_daily_entries: maxDailyEntries.value,
    min_expected_net_edge_bps: minNetEdgeBps.value,
    max_hold_bars: maxHoldBars.value,
    global_stop_pct: stopPct.value,
    take_profit_pct: tpPct.value,
    costs: {
      taker_bps: takerBps.value,
      maker_bps: 2,
      slippage_bps: slippageBps.value,
      spread_bps: spreadBps.value,
      funding_default_bps_8h: 1,
      maintenance_margin_rate: 0.005,
    },
    model_version: modelVersion.value,
    allow_partial_universe: allowPartialUniverse.value,
    decision_interval: decisionInterval.value,
    trials: 1,
  }
  if (mode.value === 'walkforward') {
    payload.train_bars = trainBars.value
    payload.test_bars = testBars.value
    payload.embargo_bars = embargoBars.value
    if (gridMargins.value.trim() || gridLeverages.value.trim() || gridSlippages.value.trim()) {
      payload.select = {
        margin_pct: toNumbers(gridMargins.value),
        leverage: toNumbers(gridLeverages.value),
        slippage_bps: toNumbers(gridSlippages.value),
      }
    }
  }
  if (mode.value === 'grid') {
    payload.grid = {
      margin_pct: toNumbers(gridMargins.value),
      leverage: toNumbers(gridLeverages.value),
      slippage_bps: toNumbers(gridSlippages.value),
    }
  }
  const endpoint = mode.value === 'walkforward'
    ? '/backtest/walkforward'
    : mode.value === 'grid'
      ? '/backtest/grid'
      : '/backtest/run'
  try {
    const started = await http.post<any>(endpoint, payload, 30_000)
    const runId = started.run_id || clientRunId
    currentRunId.value = runId
    for (let attempt = 0; attempt < 1_800 && running.value; attempt += 1) {
      await sleep(1_000)
      const run = await http.get<any>(`/backtest/runs/${encodeURIComponent(runId)}`)
      if (run.status === 'finished') {
        const payloadResult = run.result
        if (mode.value === 'grid') {
          gridEntries.value = payloadResult || []
        } else if (mode.value === 'walkforward') {
          result.value = payloadResult?.result ?? null
          folds.value = payloadResult?.folds ?? []
        } else {
          result.value = payloadResult
        }
        await loadRuns()
        return
      }
      if (run.status === 'failed') {
        error.value = run.error || '回测失败'
        return
      }
    }
    if (running.value) {
      error.value = '回测等待超时，可到历史记录查看或重新运行'
    }
  } catch (err: any) {
    error.value = err?.message || '回测失败'
  } finally {
    running.value = false
    currentRunId.value = ''
  }
}

async function cancelBacktest() {
  if (!currentRunId.value) return
  try {
    await http.post(`/backtest/runs/${currentRunId.value}/cancel`, {})
    error.value = '已请求取消，等待当前 fold 结束'
  } catch (err: any) {
    error.value = err?.message || '取消失败'
  }
}

async function loadRuns() {
  try {
    const res = await http.get<{ runs: any[] }>('/backtest/runs?limit=20')
    runs.value = res.runs || []
  } catch { /* 历史列表失败不影响主结果 */ }
}

async function loadModelVersions() {
  try {
    const res = await http.get<{ model_versions?: string[] }>('/backtest/datasets')
    if (res.model_versions?.length) {
      modelVersions.value = res.model_versions
      if (!res.model_versions.includes(modelVersion.value)) {
        modelVersion.value = res.model_versions[0]
      }
    }
  } catch { /* 选项失败时使用内置版本列表 */ }
}

function exportCsv(id: string) {
  window.open(`/api/v1/backtest/runs/${id}/export`, '_blank')
}

onMounted(() => {
  loadRuns()
  loadModelVersions()
})
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-body" style="padding: 16px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap">
          <span class="panel-title" style="font-size: 14px">NQ-BT 回测</span>
          <span class="tag tag-dim">NQ-QXQY 同源</span>
          <span class="tag tag-ai">点时切片</span>
          <span class="tag tag-warn">成本/资金费/强平</span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">同步执行 · 结果落库可导出</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          信号只在收盘后生成、下一根开盘成交；默认按多策略口径回放，不依赖在线模型进程。
          缺少 4h/1d/盘口/OI 时按缺失处理，不填 0。
        </div>
        <div v-if="result?.caliber_notes?.length" class="hint" style="margin-top: 8px; color: var(--warn)">
          <strong>与实盘的口径差异</strong>（先看这几条再看收益）
          <ul style="margin: 4px 0 0; padding-left: 18px">
            <li v-for="(note, index) in result.caliber_notes" :key="index">{{ note }}</li>
          </ul>
        </div>
        <div v-if="error" class="hint" style="margin-top: 6px; color: var(--warn)">{{ error }}</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">回测参数</span>
        <div class="right">
          <span class="tag tag-dim">{{ mode === 'walkforward' ? 'Walk-forward' : mode === 'grid' ? '参数/成本扫描' : '单次回测' }}</span>
          <span class="tag tag-dim">{{ modelVersion }}</span>
        </div>
      </div>
      <div class="panel-body section-gap">
        <section class="bt-group">
          <div class="bt-group-hd">
            <span class="bt-group-title">范围与模型</span>
            <span class="bt-group-hint">信号只在收盘后生成，下一根 bar 开盘成交</span>
          </div>
          <div class="field-grid">
            <label class="field bt-symbols"><span class="label">标的（逗号分隔）</span><input v-model="symbols" class="input mono" /></label>
            <label class="field"><span class="label">开始日期</span><input v-model="startDate" type="date" class="input" /></label>
            <label class="field"><span class="label">结束日期</span><input v-model="endDate" type="date" class="input" /></label>
            <label class="field"><span class="label">K 线周期</span>
              <select v-model="timeframe" class="input">
                <option value="5m">5m</option><option value="15m">15m</option><option value="30m">30m</option>
                <option value="1h">1h</option><option value="4h">4h</option><option value="1d">1d</option>
              </select>
            </label>
            <label class="field"><span class="label">模型版本</span>
              <select v-model="modelVersion" class="input mono">
                <option v-for="version in modelVersions" :key="version" :value="version">{{ version }}</option>
              </select>
            </label>
            <label class="field"><span class="label">决策周期 / bar</span><input v-model.number="decisionInterval" type="number" min="1" class="input mono" /></label>
            <label class="field"><span class="label">历史 universe</span>
              <select v-model="allowPartialUniverse" class="input">
                <option :value="false">严格（覆盖不足拒绝）</option>
                <option :value="true">允许（标记幸存者偏差）</option>
              </select>
            </label>
            <label class="field"><span class="label">回测模式</span>
              <select v-model="mode" class="input">
                <option value="single">单次</option>
                <option value="walkforward">Walk-forward</option>
                <option value="grid">参数/成本扫描</option>
              </select>
            </label>
          </div>
        </section>

        <section class="bt-group">
          <div class="bt-group-hd">
            <span class="bt-group-title">资金与仓位</span>
            <span class="bt-group-hint">止损/止盈填 0 表示交给模型或关闭</span>
          </div>
          <div class="field-grid">
            <label class="field"><span class="label">初始权益</span><input v-model.number="equity" type="number" class="input mono" /></label>
            <label class="field"><span class="label">单仓保证金 %</span><input v-model.number="marginPct" type="number" class="input mono" /></label>
            <label class="field"><span class="label">杠杆</span><input v-model.number="leverage" type="number" class="input mono" /></label>
            <label class="field"><span class="label">最大仓位数</span><input v-model.number="maxPositions" type="number" class="input mono" /></label>
            <label class="field"><span class="label">同向上限</span><input v-model.number="maxSame" type="number" class="input mono" /></label>
            <label class="field"><span class="label">单笔风险上限 %（0=关）</span><input v-model.number="maxTradeRiskPct" type="number" class="input mono" /></label>
            <label class="field"><span class="label">组合风险上限 %（0=关）</span><input v-model.number="maxPortfolioRiskPct" type="number" class="input mono" /></label>
            <label class="field"><span class="label">每日开仓上限笔（0=关）</span><input v-model.number="maxDailyEntries" type="number" min="0" class="input mono" /></label>
            <label class="field"><span class="label">净边际门槛 bps（0=关）</span><input v-model.number="minNetEdgeBps" type="number" min="0" step="0.5" class="input mono" /></label>
            <label class="field"><span class="label">最长持仓 bar（0=关）</span><input v-model.number="maxHoldBars" type="number" class="input mono" /></label>
            <label class="field"><span class="label">强制止损 %（0=模型）</span><input v-model.number="stopPct" type="number" class="input mono" /></label>
            <label class="field"><span class="label">固定止盈 %（0=关）</span><input v-model.number="tpPct" type="number" class="input mono" /></label>
          </div>
        </section>

        <section class="bt-group">
          <div class="bt-group-hd">
            <span class="bt-group-title">执行成本</span>
            <span class="bt-group-hint">bps = 万分之一；成本直接扣减净收益</span>
          </div>
          <div class="field-grid">
            <label class="field"><span class="label">taker 手续费 bps</span><input v-model.number="takerBps" type="number" class="input mono" /></label>
            <label class="field"><span class="label">滑点 bps</span><input v-model.number="slippageBps" type="number" class="input mono" /></label>
            <label class="field"><span class="label">点差 bps</span><input v-model.number="spreadBps" type="number" class="input mono" /></label>
          </div>
        </section>

        <section v-if="mode === 'walkforward' || mode === 'grid'" class="bt-group">
          <div class="bt-group-hd">
            <span class="bt-group-title">{{ mode === 'walkforward' ? 'Walk-forward 切分' : '网格取值' }}</span>
            <span class="bt-group-hint">{{ mode === 'walkforward' ? '隔离 embargo 防止训练段与样本段泄漏' : '逗号分隔，最多 12 组组合' }}</span>
          </div>
          <div class="field-grid">
            <template v-if="mode === 'walkforward'">
              <label class="field"><span class="label">训练/预热 bars</span><input v-model.number="trainBars" type="number" class="input mono" /></label>
              <label class="field"><span class="label">样本外 bars</span><input v-model.number="testBars" type="number" class="input mono" /></label>
              <label class="field"><span class="label">隔离 bars</span><input v-model.number="embargoBars" type="number" class="input mono" /></label>
            </template>
            <label class="field"><span class="label">保证金 % 列表</span><input v-model="gridMargins" class="input mono" placeholder="10,20,30" /></label>
            <label class="field"><span class="label">杠杆列表</span><input v-model="gridLeverages" class="input mono" placeholder="2,3,5" /></label>
            <label class="field"><span class="label">滑点 bps 列表</span><input v-model="gridSlippages" class="input mono" placeholder="0,1,2" /></label>
          </div>
        </section>

        <div class="row bt-actions" style="gap: 8px; flex-wrap: wrap">
          <button class="btn btn-primary" :disabled="running" @click="runBacktest">
            {{ running ? '回测中…' : mode === 'walkforward' ? '运行 Walk-forward' : mode === 'grid' ? '运行参数扫描' : '运行回测' }}
          </button>
          <button v-if="running" class="btn" @click="cancelBacktest">取消</button>
          <span class="hint">同步执行，结果落库后可导出 CSV；默认按多策略口径评估。</span>
        </div>
      </div>
    </div>

    <div v-if="running" class="empty" style="padding: 40px">
      {{ mode === 'walkforward' ? 'Walk-forward 逐折评估中，请稍候…' : '模型逐 bar 评估中，请稍候…' }}
    </div>

    <template v-if="result">
      <div class="kpi-grid">
        <div class="kpi"><div class="kpi-label">最终权益</div><div class="kpi-value mono">{{ result.final_equity?.toFixed?.(2) ?? '—' }}</div></div>
        <div class="kpi"><div class="kpi-label">总收益</div><div class="kpi-value mono" :class="(result.metrics?.total_return_pct || 0) >= 0 ? 'up' : 'down'">{{ (result.metrics?.total_return_pct || 0).toFixed?.(2) }}%</div></div>
        <div class="kpi"><div class="kpi-label">Sharpe</div><div class="kpi-value mono">{{ (result.metrics?.sharpe || 0).toFixed?.(2) }}</div></div>
        <div class="kpi"><div class="kpi-label">最大回撤</div><div class="kpi-value mono down">{{ (result.metrics?.max_drawdown_pct || 0).toFixed?.(2) }}%</div></div>
        <div class="kpi"><div class="kpi-label">成交 / 胜率</div><div class="kpi-value mono">{{ result.metrics?.trades ?? 0 }} / {{ ((result.metrics?.win_rate || 0) * 100).toFixed?.(1) }}%</div></div>
        <div class="kpi"><div class="kpi-label">Deflated Sharpe</div><div class="kpi-value mono">{{ (result.metrics?.deflated_sharpe || 0).toFixed?.(3) }}</div></div>
      </div>

      <div v-if="folds.length" class="panel">
        <div class="panel-hd"><span class="panel-title">Walk-forward 折</span><span class="muted" style="font-size: 11px">{{ folds.length }} 折</span></div>
        <div class="panel-body" style="padding: 0">
          <table class="table">
            <thead><tr><th>#</th><th>训练/预热</th><th>样本外</th><th>成交</th><th>收益%</th></tr></thead>
            <tbody>
              <tr v-for="(fold, index) in folds" :key="index">
                <td class="mono">{{ index + 1 }}</td>
                <td class="muted" style="font-size: 11px">{{ timeStr(fold.train_start, false) }} → {{ timeStr(fold.train_end, false) }}</td>
                <td class="muted" style="font-size: 11px">{{ timeStr(fold.test_start, false) }} → {{ timeStr(fold.test_end, false) }}</td>
                <td class="mono">{{ fold.trades }}</td>
                <td class="mono">{{ fold.metrics?.total_return_pct?.toFixed?.(2) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div class="panel">
        <div class="panel-hd"><span class="panel-title">交易明细</span><span class="muted" style="font-size: 11px">{{ result.trades?.length || 0 }} 笔</span></div>
        <div class="panel-body" style="padding: 0">
          <table class="table">
            <thead><tr><th>标的</th><th>方向</th><th>开仓</th><th>平仓</th><th>入场价</th><th>出场价</th><th>PnL</th><th>保证金收益率</th><th>退出原因</th><th>模型</th></tr></thead>
            <tbody>
              <tr v-for="(trade, index) in (result.trades || [])" :key="index">
                <td class="mono">{{ trade.symbol }}</td>
                <td><span class="tag" :class="trade.side === 'long' ? 'tag-long' : 'tag-short'">{{ trade.side }}</span></td>
                <td class="muted">{{ timeStr(trade.entry_ts, false) }}</td>
                <td class="muted">{{ timeStr(trade.exit_ts, false) }}</td>
                <td class="mono">{{ trade.entry?.toFixed?.(4) }}</td>
                <td class="mono">{{ trade.exit?.toFixed?.(4) }}</td>
                <td class="mono" :class="trade.pnl >= 0 ? 'up' : 'down'">{{ trade.pnl?.toFixed?.(4) }}</td>
                <td class="mono" :class="trade.pnl_pct >= 0 ? 'up' : 'down'">{{ trade.pnl_pct?.toFixed?.(2) }}%</td>
                <td class="muted">{{ trade.exit_reason }}</td>
                <td class="mono muted" style="font-size: 10px">{{ trade.model_version }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
      <div class="hint">
        数据哈希 {{ result.data_hash?.slice?.(0, 16) }}… · 区间 {{ timeStr(result.start_ts, false) }} → {{ timeStr(result.end_ts, false) }} · 模型 {{ result.model_version }}
        <span v-if="result.warnings?.length"> · 警告 {{ result.warnings.length }} 条</span>
        <span v-if="result.caliber_notes?.length" style="color: var(--warn)"> · 与实盘口径差异 {{ result.caliber_notes.length }} 条（见页面顶部）</span>
      </div>
    </template>

    <template v-if="gridEntries.length">
      <div class="panel">
        <div class="panel-hd"><span class="panel-title">参数/成本扫描结果</span><span class="muted" style="font-size: 11px">{{ gridEntries.length }} 组 · 按总收益排序</span></div>
        <div class="panel-body" style="padding: 0">
          <table class="table">
            <thead><tr><th>保证金%</th><th>杠杆</th><th>滑点 bps</th><th>收益%</th><th>回撤%</th><th>成交</th><th>Sharpe</th></tr></thead>
            <tbody>
              <tr v-for="(entry, index) in gridEntries" :key="index">
                <td class="mono">{{ entry.params?.margin_pct }}</td>
                <td class="mono">{{ entry.params?.leverage }}</td>
                <td class="mono">{{ entry.params?.slippage_bps }}</td>
                <td class="mono" :class="(entry.metrics?.total_return_pct || 0) >= 0 ? 'up' : 'down'">{{ entry.metrics?.total_return_pct?.toFixed?.(2) }}%</td>
                <td class="mono down">{{ entry.metrics?.max_drawdown_pct?.toFixed?.(2) }}%</td>
                <td class="mono">{{ entry.metrics?.trades ?? 0 }}</td>
                <td class="mono">{{ entry.metrics?.sharpe?.toFixed?.(2) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">历史回测</span><span class="muted" style="font-size: 11px">最近 20 次</span></div>
      <div class="panel-body" style="padding: 0">
        <table class="table">
          <thead><tr><th>ID</th><th>状态</th><th>时间</th><th>收益%</th><th>成交</th><th>操作</th></tr></thead>
          <tbody>
            <tr v-for="item in runs" :key="item.id">
              <td class="mono" style="font-size: 11px">{{ item.id }}</td>
              <td><span class="tag" :class="item.status === 'finished' ? 'tag-long' : item.status === 'failed' ? 'tag-warn' : 'tag-dim'">{{ item.status }}</span></td>
              <td class="muted">{{ timeStr(item.created_at, false) }}</td>
              <td class="mono">{{ item.metrics?.total_return_pct?.toFixed?.(2) ?? '—' }}</td>
              <td class="mono">{{ item.metrics?.trades ?? '—' }}</td>
              <td><button class="btn" :disabled="item.status !== 'finished'" @click="exportCsv(item.id)">导出 CSV</button></td>
            </tr>
          </tbody>
        </table>
        <div v-if="!runs.length" class="empty" style="padding: 24px">暂无历史回测</div>
      </div>
    </div>
  </div>
</template>
<style scoped>
.bt-group {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px;
  border: 1px solid var(--line-soft);
  border-radius: 10px;
  background: color-mix(in srgb, var(--panel-2) 32%, transparent);
}
.bt-group-hd {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 8px;
}
.bt-group-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
}
.bt-group-hint {
  font-size: 10.5px;
  color: var(--muted);
}
.bt-symbols {
  grid-column: span 2;
}
.bt-actions {
  padding-top: 4px;
  border-top: 1px solid var(--line-soft);
}
@media (max-width: 860px) {
  .bt-symbols {
    grid-column: auto;
  }
}
</style>