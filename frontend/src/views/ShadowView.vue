<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { timeStr } from '../utils/format'

interface SummaryRow {
  params: string
  leverage: number
  source: string
  session: string
  samples: number
  win_rate_pct: number
  timeout_pct: number
  avg_roi: number
}

interface ShadowRecord {
  ts: number
  trade_date: string
  symbol: string
  direction: string
  source: string
  gate_hits: any
  params?: string
  leverage: number
  outcome: string
  roi: number
  atr_pct: number
  tp_pct: number
  sl_pct: number
}

const days = ref(7)
const summary = ref<SummaryRow[]>([])
const records = ref<ShadowRecord[]>([])
const coverage = ref<{ candidate_symbols: number; covered_symbols: number; note?: string } | null>(null)
const loading = ref(false)
const error = ref('')

const SOURCE_LABEL: Record<string, string> = {
  candidate: '实际候选',
  gate_rejected: '门禁拒绝',
  ai_rejected: 'AI 拒绝',
}

const OUTCOME_LABEL: Record<string, string> = {
  win: '止盈',
  loss: '止损',
  timeout: '超时',
}

const totals = computed(() => {
  const samples = summary.value.reduce((sum, row) => sum + row.samples, 0)
  const wins = summary.value.reduce((sum, row) => sum + (row.samples * row.win_rate_pct) / 100, 0)
  return {
    samples,
    winRate: samples > 0 ? (wins / samples) * 100 : 0,
  }
})

async function load() {
  loading.value = true
  error.value = ''
  try {
    const [summaryBody, recordsBody] = await Promise.all([
      http.get(`/shadow/summary?days=${days.value}`),
      http.get('/shadow/records?limit=200'),
    ])
    summary.value = summaryBody.items || []
    coverage.value = summaryBody.coverage || null
    records.value = recordsBody.items || []
  } catch (err: any) {
    error.value = err?.message || String(err)
  } finally {
    loading.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-hd">
        <div class="stack" style="gap: 3px">
          <span class="panel-title">影子回测 · 若放行会怎样</span>
          <span class="hint">
            用本地缓存的 15m K 线重演昨日全部候选（含被门禁/AI 拒绝的），只读只报告，绝不写回参数。
            统计按杠杆与候选来源分组；同一根 K 线双触保守按止损计。
          </span>
        </div>
        <div class="right">
          <select v-model.number="days" class="input" style="width: 96px" @change="load">
            <option :value="3">近 3 天</option>
            <option :value="7">近 7 天</option>
            <option :value="30">近 30 天</option>
          </select>
          <button class="btn btn-sm" :disabled="loading" @click="load">{{ loading ? '刷新中…' : '刷新' }}</button>
        </div>
      </div>
      <div v-if="error" class="panel-body"><div class="note down">{{ error }}</div></div>
      <div class="panel-body grid g3" style="gap: 10px">
        <div class="metric"><span>样本数</span><span class="mono">{{ totals.samples }}</span></div>
        <div class="metric"><span>整体胜率</span><span class="mono">{{ totals.winRate.toFixed(1) }}%</span></div>
        <div class="metric"><span>覆盖窗口</span><span class="mono">{{ days }} 天</span></div>
        <div class="metric"><span>缓存覆盖标的</span><span class="mono">{{ coverage ? coverage.covered_symbols + '/' + coverage.candidate_symbols : '--' }}</span></div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">分组统计</span></div>
      <div class="panel-body">
        <table class="table">
          <thead>
            <tr><th>档位</th><th>杠杆</th><th>来源</th><th>时段</th><th>样本</th><th>胜率</th><th>超时率</th><th>平均 ROI/笔</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in summary" :key="`${row.params}-${row.leverage}-${row.source}`">
              <td class="mono">{{ row.params }}</td>
              <td class="mono">{{ row.leverage }}x</td>
              <td>{{ SOURCE_LABEL[row.source] || row.source }}</td>
              <td class="mono">{{ row.samples }}</td>
              <td class="mono" :class="row.win_rate_pct >= 50 ? 'up' : 'down'">{{ row.win_rate_pct.toFixed(1) }}%</td>
              <td class="mono">{{ row.timeout_pct.toFixed(1) }}%</td>
              <td class="mono" :class="row.avg_roi >= 0 ? 'up' : 'down'">{{ row.avg_roi.toFixed(2) }}%</td>
            </tr>
            <tr v-if="!summary.length"><td colspan="8" class="empty">暂无影子回测数据；每日任务会在有候选后自动生成</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">逐条记录</span><span class="tag tag-dim">{{ records.length }} 条</span></div>
      <div class="panel-body" style="overflow: auto">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>标的</th><th>方向</th><th>来源</th><th>档位</th><th>杠杆</th><th>结果</th><th>ROI</th><th>ATR%</th><th>TP%</th><th>SL%</th><th>门禁命中</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in records" :key="`${row.ts}-${row.symbol}-${row.leverage}-${row.outcome}-${row.params}`">
              <td class="mono">{{ timeStr(row.ts) }}</td>
              <td class="mono">{{ row.symbol }}</td>
              <td :class="row.direction === 'long' ? 'up' : 'down'">{{ row.direction === 'long' ? '多' : '空' }}</td>
              <td>{{ SOURCE_LABEL[row.source] || row.source }}</td>
              <td class="mono">{{ row.params || '—' }}</td>
              <td class="mono">{{ row.leverage }}x</td>
              <td><span class="tag" :class="row.outcome === 'win' ? 'tag-long' : row.outcome === 'loss' ? 'tag-short' : 'tag-dim'">{{ OUTCOME_LABEL[row.outcome] || row.outcome }}</span></td>
              <td class="mono" :class="row.roi >= 0 ? 'up' : 'down'">{{ row.roi.toFixed(2) }}%</td>
              <td class="mono">{{ row.atr_pct.toFixed(2) }}</td>
              <td class="mono">{{ row.tp_pct.toFixed(2) }}</td>
              <td class="mono">{{ row.sl_pct.toFixed(2) }}</td>
              <td class="mono" style="max-width: 220px; overflow: hidden; text-overflow: ellipsis">{{ row.gate_hits?.length ? JSON.stringify(row.gate_hits) : '—' }}</td>
            </tr>
            <tr v-if="!records.length"><td colspan="12" class="empty">暂无记录</td></tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>