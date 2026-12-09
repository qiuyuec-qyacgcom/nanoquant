<script setup lang="ts">
/**
 * 策略与因子：按轮展示标的池内每个标的在信号模型全部策略与内置因子上的
 * 方向、分数、是否通过与原因；同轮同标的最高分标星。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { useAppStore } from '../stores/app'
import { timeStr } from '../utils/format'

interface EvalRow {
  round_id: number
  symbol: string
  side: string
  score: number
  passed: boolean
  winner: boolean
  reason: string
}

interface EvalModule {
  kind: 'strategy' | 'factor'
  name: string
  rows: EvalRow[]
}

interface Payload {
  mode: string
  limit: number
  rounds: { id: number; ts: number; symbol_count: number }[]
  symbols: string[]
  modules: EvalModule[]
}

interface ScoreItem {
  strategy: string
  samples: number
  wins: number
  win_rate: number
  total_pnl: number
  avg_pnl: number
  avg_roi_pct: number
  max_consecutive_losses: number
  last_closed_at: number
  cooldown_until: number
  cooldown_reason: string
  weight: number
}

interface ScorePayload {
  mode: string
  lookback: number
  weighting_enabled: boolean
  items: ScoreItem[]
}

const app = useAppStore()
const mode = ref<'demo' | 'live'>('demo')
const payload = ref<Payload | null>(null)
const scoreboard = ref<ScorePayload | null>(null)
const loading = ref(false)
const error = ref('')

const strategyLabels: Record<string, string> = {
  nq_qxqy: 'NQ-QXQY 模型',
  trend: '趋势策略',
  tsmom: '时序动量',
  regime_switch: '状态切换',
  volatility_breakout: '波动突破',
  trend_pullback: '趋势回调',
  breakout: '突破策略',
  mean_reversion: '均值回归',
  cross_section: '截面轮动',
  carry_funding: '资金费套利',
  order_flow: '订单流',
  flow_absorption: '订单流吸收',
  quarter_hour: '15 分钟窗口',
  news_event: '新闻事件',
  liquidation_reversal: '清算反转',
  composite_factor: '综合因子',
}

const factorLabels: Record<string, string> = {
  trend: '趋势因子',
  mean_reversion: '均值回归因子',
  cross_section: '截面因子',
  breakout: '突破因子',
  carry_funding: '资金费因子',
  flow: '订单流因子',
  reversal: '反转因子',
  volume_vol: '波动量能因子',
}

const rounds = computed(() => payload.value?.rounds || [])
const symbols = computed(() => payload.value?.symbols || [])
const strategyModules = computed(
  () => (payload.value?.modules || []).filter((item) => item.kind === 'strategy'),
)
const factorModules = computed(
  () => (payload.value?.modules || []).filter((item) => item.kind === 'factor'),
)

const cellMaps = computed(() => {
  const maps = new Map<string, Map<string, EvalRow>>()
  for (const module of payload.value?.modules || []) {
    const map = new Map<string, EvalRow>()
    for (const row of module.rows) map.set(`${row.round_id}:${row.symbol}`, row)
    maps.set(`${module.kind}:${module.name}`, map)
  }
  return maps
})

function moduleLabel(module: EvalModule): string {
  const labels = module.kind === 'strategy' ? strategyLabels : factorLabels
  return labels[module.name] || module.name
}

function cell(module: EvalModule, roundId: number, symbol: string): EvalRow {
  return (
    cellMaps.value.get(`${module.kind}:${module.name}`)?.get(`${roundId}:${symbol}`) || {
      round_id: roundId,
      symbol,
      side: 'flat',
      score: 0,
      passed: false,
      winner: false,
      reason: '',
    }
  )
}

function sideText(side: string): string {
  if (side === 'long') return '多'
  if (side === 'short') return '空'
  return '—'
}

function cellClass(row: EvalRow): string[] {
  if (row.side === 'flat') return ['eval-cell', 'flat']
  return [
    'eval-cell',
    row.side === 'long' ? 'long' : 'short',
    row.passed ? 'passed' : 'unpassed',
    row.winner ? 'winner' : '',
  ]
}

async function load() {
  loading.value = true
  try {
    const [factors, board] = await Promise.all([
      http.get<Payload>(`/strategy-factors?mode=${mode.value}&limit=20`),
      http.get<ScorePayload>(`/strategy-scoreboard?mode=${mode.value}`),
    ])
    payload.value = factors
    scoreboard.value = board
    error.value = ''
  } catch (err: any) {
    error.value = err?.message || '加载策略与因子数据失败'
  } finally {
    loading.value = false
  }
}

function pnlClass(value: number): string {
  if (value > 0) return 'pnl-up'
  if (value < 0) return 'pnl-down'
  return ''
}

function weightClass(value: number): string {
  if (value > 1.001) return 'pnl-up'
  if (value < 0.999) return 'pnl-down'
  return ''
}

async function switchMode() {
  await load()
}

onMounted(async () => {
  if (!app.status) {
    try {
      await app.loadStatus()
    } catch {
      /* 状态接口失败不阻塞页面 */
    }
  }
  if (app.status?.mode) mode.value = app.status.mode
  await load()
})

useSilentRefresh(load, 15_000)
</script>

<template>
  <div class="stack">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略与因子 · 逐轮评估</span>
        <div class="right" style="gap: 8px">
          <select v-model="mode" class="select" style="width: 108px" @change="switchMode">
            <option value="demo">模拟盘</option>
            <option value="live">实盘</option>
          </select>
          <button class="btn btn-sm" :disabled="loading" @click="load">
            {{ loading ? '刷新中…' : '刷新' }}
          </button>
        </div>
      </div>
      <div class="panel-body">
        <div class="hint" style="line-height: 1.75">
          每轮把标的池内每个标的送进信号模型的
          <b>15 个策略</b>，并由 <b>8 个内置因子</b>加权生成 1 个「综合因子」独立候选，
          与策略一起竞争最高分。绿色=达到该候选最低分，灰色=未通过，
          右上角 ★=同轮同标的最高分。原始 8 个因子在下方单独展示，仅用于诊断，不参与竞争。
        </div>
        <div v-if="error" class="note error" style="margin-top: 10px">{{ error }}</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略记分牌</span>
        <span class="tag tag-dim mono">
          最近 {{ scoreboard?.lookback || 0 }} 笔/策略 · 权重{{ scoreboard?.weighting_enabled ? '生效' : '关闭' }}
        </span>
      </div>
      <div v-if="scoreboard?.items?.length" class="panel-body flush table-scroll">
        <table class="table">
          <thead>
            <tr>
              <th>策略</th>
              <th>样本</th>
              <th>胜率</th>
              <th>总盈亏</th>
              <th>平均盈亏</th>
              <th>平均 ROI</th>
              <th>最大连亏</th>
              <th>动态权重</th>
              <th>冷却</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in scoreboard?.items || []" :key="item.strategy">
              <td>{{ strategyLabels[item.strategy] || item.strategy }}</td>
              <td class="mono">{{ item.samples }}</td>
              <td class="mono">{{ (item.win_rate * 100).toFixed(0) }}%</td>
              <td class="mono" :class="pnlClass(item.total_pnl)">
                {{ item.total_pnl.toFixed(2) }}
              </td>
              <td class="mono" :class="pnlClass(item.avg_pnl)">
                {{ item.avg_pnl.toFixed(2) }}
              </td>
              <td class="mono" :class="pnlClass(item.avg_roi_pct)">
                {{ item.avg_roi_pct.toFixed(2) }}%
              </td>
              <td class="mono">{{ item.max_consecutive_losses }}</td>
              <td class="mono" :class="weightClass(item.weight)">{{ item.weight.toFixed(2) }}</td>
              <td>
                <span v-if="item.cooldown_until" class="tag tag-dim" :title="item.cooldown_reason">
                  冷却中
                </span>
                <span v-else class="muted">—</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div v-else class="panel-body empty">暂无成交归因数据</div>
    </div>

    <div v-if="!rounds.length && !loading" class="panel">
      <div class="panel-body empty">暂无评估数据，等待引擎跑完一轮扫描。</div>
    </div>

    <template v-if="rounds.length">
      <div class="section-title">
        策略与综合因子（{{ strategyModules.length }}）
        <span class="muted" style="font-weight: 400; font-size: 11px">
          最近 {{ rounds.length }} 轮 · 标的 {{ symbols.length }} 个
        </span>
      </div>
      <div
        v-for="module in strategyModules"
        :key="`strategy-${module.name}`"
        class="panel"
      >
        <div class="panel-hd">
          <span class="panel-title">{{ moduleLabel(module) }}</span>
          <span class="tag tag-dim mono">{{ module.name }}</span>
        </div>
        <div class="panel-body flush table-scroll">
          <table class="table eval-table">
            <thead>
              <tr>
                <th class="round-col">轮次</th>
                <th v-for="symbol in symbols" :key="symbol" class="mono">{{ symbol }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="round in rounds" :key="round.id">
                <td class="round-col mono muted">{{ timeStr(round.ts) }}</td>
                <td
                  v-for="symbol in symbols"
                  :key="symbol"
                  :class="cellClass(cell(module, round.id, symbol))"
                  :title="cell(module, round.id, symbol).reason"
                >
                  <span v-if="cell(module, round.id, symbol).winner" class="winner-star">★</span>
                  <span class="side">{{ sideText(cell(module, round.id, symbol).side) }}</span>
                  <span
                    v-if="cell(module, round.id, symbol).side !== 'flat'"
                    class="score mono"
                  >{{ cell(module, round.id, symbol).score.toFixed(2) }}</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div class="section-title">
        原始因子（{{ factorModules.length }}）
        <span class="muted" style="font-weight: 400; font-size: 11px">
          仅诊断展示，不参与竞争
        </span>
      </div>
      <div v-for="module in factorModules" :key="`factor-${module.name}`" class="panel">
        <div class="panel-hd">
          <span class="panel-title">{{ moduleLabel(module) }}</span>
          <span class="tag tag-dim mono">{{ module.name }}</span>
        </div>
        <div class="panel-body flush table-scroll">
          <table class="table eval-table">
            <thead>
              <tr>
                <th class="round-col">轮次</th>
                <th v-for="symbol in symbols" :key="symbol" class="mono">{{ symbol }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="round in rounds" :key="round.id">
                <td class="round-col mono muted">{{ timeStr(round.ts) }}</td>
                <td
                  v-for="symbol in symbols"
                  :key="symbol"
                  :class="cellClass(cell(module, round.id, symbol))"
                  :title="cell(module, round.id, symbol).reason"
                >
                  <span class="side">{{ sideText(cell(module, round.id, symbol).side) }}</span>
                  <span
                    v-if="cell(module, round.id, symbol).side !== 'flat'"
                    class="score mono"
                  >{{ cell(module, round.id, symbol).score.toFixed(2) }}</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>
  </div>
</template>

<style scoped>
.section-title {
  display: flex;
  align-items: baseline;
  gap: 8px;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-dim);
  margin: 4px 0 -2px;
}
.eval-table th,
.eval-table td {
  text-align: center;
  white-space: nowrap;
}
.eval-table .round-col {
  position: sticky;
  left: 0;
  z-index: 1;
  text-align: left;
  background: var(--panel);
}
.eval-cell {
  position: relative;
  min-width: 74px;
  font-size: 11px;
}
.eval-cell .side {
  font-weight: 600;
}
.eval-cell .score {
  margin-left: 4px;
  color: var(--muted);
}
.eval-cell.long .side {
  color: var(--up);
}
.eval-cell.short .side {
  color: var(--down);
}
.eval-cell.flat .score {
  color: var(--muted);
}
.eval-cell.passed {
  background: color-mix(in srgb, var(--accent) 7%, transparent);
}
.eval-cell.winner {
  box-shadow: inset 0 0 0 1px var(--accent);
}
.winner-star {
  position: absolute;
  top: 1px;
  right: 3px;
  font-size: 9px;
  color: var(--accent);
}
.pnl-up {
  color: var(--up);
}
.pnl-down {
  color: var(--down);
}
</style>
