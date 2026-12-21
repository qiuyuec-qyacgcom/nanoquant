<script setup lang="ts">
/**
 * 实时决策流：每轮 NQ-Godkiller 信号 → AI 复核 → 执行链的实时时间线。
 * 数据源：/engine/signals（信号审计）+ /engine/decisions（订单/持仓/成交）+ /engine/model-status。
 * 只读展示，轮询刷新；暂停刷新不会停止引擎。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { exitLabel, fmt, px, timeStr, usdt } from '../utils/format'
import { displayDirection, displayScore } from '../utils/signalDisplay'
import {
  aiActionLabel,
  decisionChainFor,
  decisionLabel,
  modelFeatureSummary,
  signalReason,
  type StreamDecision,
  type StreamSignal,
} from '../utils/decisionStream'
import { factorCellClass, formatFactorScore } from '../utils/strategyFactors'

const signals = ref<StreamSignal[]>([])
const decisions = ref<StreamDecision[]>([])
const modelStatus = ref<any>(null)
const summary = ref<any>(null)
const loading = ref(false)
const error = ref('')
const autoRefresh = ref(true)
const lastUpdated = ref(0)
const symbolFilter = ref('')
const directionFilter = ref('')
const decisionFilter = ref('')
const hideNoise = ref(true)
const expanded = ref<Record<number, boolean>>({})
const newIds = ref<Set<number>>(new Set())
const lastMaxId = ref(0)

const modelRuntime = computed(() => {
  const status = modelStatus.value
  if (!status) return { text: '未获取', cls: 'tag-dim', detail: '模型状态接口未返回' }
  if (status.available === false) {
    return { text: '模型不可用', cls: 'tag-warn', detail: status.reason || 'fail-closed 不开仓' }
  }
  return {
    text: status.model_version ? `模型 ${status.model_version}` : '模型可用',
    cls: 'tag-long',
    detail: `信号 ${status.signal_count ?? 0} · 复核包 ${status.review_packet_count ?? 0} · ${status.elapsed_ms ?? 0}ms`,
  }
})

const thresholds = computed(() => modelStatus.value?.thresholds || {})
const topReasons = computed(() => summary.value?.top_reasons || [])
const flatReasons = computed(() => summary.value?.flat_reasons || [])
const neuralPaused = computed(() => {
  const until = Number(modelStatus.value?.neural_paused_until || 0)
  return until > Date.now()
})

function reasonText(row: StreamSignal): string {
  return signalReason(row)
}

function rowKey(row: StreamSignal): number {
  return Number(row.id) || 0
}

function isExpanded(row: StreamSignal): boolean {
  return Boolean(expanded.value[rowKey(row)])
}

function toggle(row: StreamSignal) {
  const key = rowKey(row)
  expanded.value = { ...expanded.value, [key]: !expanded.value[key] }
}

function chainOf(row: StreamSignal): StreamDecision | null {
  return decisionChainFor(row, decisions.value)
}

function aiActionText(action: string | undefined): string {
  return aiActionLabel(action)
}

function modelRows(row: StreamSignal): [string, string][] {
  const summaryValue = modelFeatureSummary(row.features)
  const features = row.features || {}
  const stopBand = summaryValue.stopBand ? summaryValue.stopBand.map((v) => v.toFixed(1)).join(' ~ ') : ''
  const rows: [string, string | number | null | undefined][] = [
    ['模型分', summaryValue.modelScore != null ? summaryValue.modelScore.toFixed(3) : ''],
    ['共识缩放 x50', summaryValue.consensusX50 != null ? summaryValue.consensusX50.toFixed(1) : ''],
    ['方向强度', summaryValue.directionStrength != null ? String(summaryValue.directionStrength) : ''],
    ['持仓周期', summaryValue.horizonBars != null ? `${summaryValue.horizonBars} 根` : ''],
    ['止损区间', stopBand ? `${stopBand} ATR` : ''],
    ['ATR / 量比', `${fmt(Number(features.atr_pct || 0), 2)}% / ${fmt(Number(features.vol_ratio || 0), 2)}`],
    ['点差 / 趋势', `${fmt(Number(features.spread_bps || 0), 2)}bp / ${fmt(Number(features.trend_consistency || 0), 2)}`],
    ['Regime', [row.regime, row.sub_regime].filter(Boolean).join(' / ')],
    ['信号原因', summaryValue.signalReason || features.signal_reason],
  ]
  return rows
    .filter(([, value]) => value !== '' && value !== null && value !== undefined)
    .map(([label, value]) => [label, String(value)])
}

function aiRows(row: StreamSignal): [string, string][] {
  const features = row.features || {}
  const latency = features.ai_latency || {}
  const rows: [string, string | null | undefined][] = [
    ['AI 结论', aiActionText(row.ai_action)],
    ['AI 说明', row.ai_reason],
    ['供应商 / 模型', [features.ai_provider, features.ai_model].filter(Boolean).join(' / ')],
    ['Prompt', features.ai_prompt_profile],
    ['延迟', latency.wall_ms ? `${latency.wall_ms}ms（provider ${latency.provider_ms ?? 0} / queue ${latency.queue_ms ?? 0}）` : ''],
    ['仓位缩放', features.ai_scale != null ? Number(features.ai_scale).toFixed(2) : ''],
    ['自评 dq', features.ai_dq != null ? Number(features.ai_dq).toFixed(2) : ''],
    ['自评 rr', features.ai_rr != null ? Number(features.ai_rr).toFixed(2) : ''],
    ['有效期', features.ai_vb != null ? `${features.ai_vb} 根` : ''],
    ['失效价', features.ai_ip != null ? px(Number(features.ai_ip)) : ''],
    ['失效条件', features.ai_inv],
    ['风险提示', features.ai_risk],
  ]
  return rows
    .filter(([, value]) => value !== '' && value !== null && value !== undefined)
    .map(([label, value]) => [label, String(value)])
}

async function load(silent = false) {
  if (!silent) loading.value = true
  const params = new URLSearchParams()
  params.set('limit', '200')
  if (hideNoise.value) params.set('hide_noise', 'true')
  if (symbolFilter.value.trim()) params.set('symbol', symbolFilter.value.trim().toUpperCase())
  if (directionFilter.value) params.set('direction', directionFilter.value)
  if (decisionFilter.value) params.set('decision', decisionFilter.value)
  try {
    const [signalResponse, decisionResponse, statusResponse] = await Promise.all([
      http.get<{ items: StreamSignal[]; summary?: any }>(`/engine/signals?${params.toString()}`),
      http.get<{ items: StreamDecision[] }>('/engine/decisions?limit=200').catch(() => ({ items: [] })),
      http.get<any>('/engine/model-status').catch(() => null),
    ])
    const items = Array.isArray(signalResponse.items) ? signalResponse.items : []
    const maxId = items.reduce((max, item) => Math.max(max, Number(item.id) || 0), 0)
    if (silent && lastMaxId.value > 0) {
      newIds.value = new Set(items.filter((item) => Number(item.id) > lastMaxId.value).map((item) => item.id))
    } else if (!silent) {
      newIds.value = new Set()
    }
    lastMaxId.value = Math.max(lastMaxId.value, maxId)
    signals.value = items
    decisions.value = Array.isArray(decisionResponse.items) ? decisionResponse.items : []
    modelStatus.value = statusResponse
    summary.value = signalResponse.summary || null
    lastUpdated.value = Date.now()
    error.value = ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载决策流失败'
  } finally {
    if (!silent) loading.value = false
  }
}

function applyFilters() {
  lastMaxId.value = 0
  void load()
}

onMounted(() => load())
useSilentRefresh(() => {
  if (!autoRefresh.value) return
  return load(true)
}, 3000)
</script>

<template>
  <div class="decision-stream stack">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">实时决策流</span>
        <div class="right" style="gap: 8px; flex-wrap: wrap">
          <span class="live-indicator" :class="{ on: autoRefresh }">
            <span class="live-dot" />{{ autoRefresh ? 'LIVE · 3s' : '已暂停' }}
          </span>
          <span class="tag tag-dim">{{ lastUpdated ? timeStr(Math.floor(lastUpdated / 1000)) : '未刷新' }}</span>
          <button class="btn btn-sm btn-ghost" type="button" @click="autoRefresh = !autoRefresh">
            {{ autoRefresh ? '暂停刷新' : '继续刷新' }}
          </button>
          <button class="btn btn-sm" :disabled="loading" type="button" @click="load()">
            {{ loading ? '刷新中…' : '刷新' }}
          </button>
        </div>
      </div>
      <div class="panel-body">
        <p v-if="error" class="note warn" style="margin-bottom: 10px">{{ error }}</p>
        <div class="filter-row">
          <input
            v-model="symbolFilter"
            class="input"
            style="width: 150px"
            placeholder="标的，如 BTCUSDT"
            @keyup.enter="applyFilters"
          />
          <select v-model="directionFilter" class="select" style="width: 120px" @change="applyFilters">
            <option value="">全部方向</option>
            <option value="long">做多</option>
            <option value="short">做空</option>
            <option value="flat">平盘</option>
          </select>
          <select v-model="decisionFilter" class="select" style="width: 120px" @change="applyFilters">
            <option value="">全部决策</option>
            <option value="opened">已开仓</option>
            <option value="rejected">被拒</option>
            <option value="pending">挂单中</option>
            <option value="flat">平盘</option>
          </select>
          <label class="check-line">
            <input v-model="hideNoise" type="checkbox" @change="applyFilters" />
            隐藏 0 分平盘噪音
          </label>
          <div class="spacer" />
          <span class="muted" style="font-size: 10.5px">仅当前交易环境 · 点击行展开因子票与执行链</span>
        </div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">模型状态</div>
        <div class="kpi-value" style="font-size: 15px">
          <span class="tag" :class="modelRuntime.cls">{{ modelRuntime.text }}</span>
        </div>
        <div class="kpi-foot">{{ modelRuntime.detail }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">信号总数</div>
        <div class="kpi-value">{{ summary?.total ?? '—' }}</div>
        <div class="kpi-foot">扫描 {{ summary?.scans ?? 0 }} 次（合并后行数）</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">已开仓</div>
        <div class="kpi-value up">{{ summary?.opened ?? '—' }}</div>
        <div class="kpi-foot">通过全部闸门</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">被拒</div>
        <div class="kpi-value down">{{ summary?.rejected ?? '—' }}</div>
        <div class="kpi-foot">风控 / AI / 粗筛拒绝</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">挂单中</div>
        <div class="kpi-value">{{ summary?.pending ?? '—' }}</div>
        <div class="kpi-foot">等待成交或对账</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型闸门</div>
        <div class="kpi-value" style="font-size: 15px">
          {{ fmt(Number(thresholds.min_confidence ?? 0), 2) }} / {{ fmt(Number(thresholds.min_analysis_coverage ?? 0), 2) }}
        </div>
        <div class="kpi-foot">
          conf / coverage ·
          <span :class="neuralPaused ? 'down' : 'up'">{{ neuralPaused ? '神经覆盖暂停' : `神经缩放 ${fmt(Number(modelStatus?.neural_scale ?? 1), 2)}` }}</span>
        </div>
      </div>
    </div>

    <div v-if="topReasons.length || flatReasons.length" class="panel">
      <div class="panel-hd">
        <span class="panel-title">拒绝 / 平盘原因分布</span>
        <span class="tag tag-dim">按 repeats 加权</span>
      </div>
      <div class="panel-body reason-grid">
        <div v-for="item in topReasons" :key="`reason-${item.reason}`" class="reason-item">
          <span class="reason-count">{{ item.count }}</span>
          <span class="reason-text">{{ item.reason }}</span>
        </div>
        <div v-for="item in flatReasons" :key="`flat-${item.reason}`" class="reason-item flat">
          <span class="reason-count">{{ item.count }}</span>
          <span class="reason-text">{{ item.reason }}</span>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">决策时间线</span>
        <span class="tag tag-dim">最近 {{ signals.length }} 条</span>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table stream-table">
          <thead>
            <tr>
              <th style="width: 28px"></th>
              <th>时间</th>
              <th>标的</th>
              <th>方向</th>
              <th class="num">分数</th>
              <th>AI 复核</th>
              <th>最终决策</th>
              <th>原因</th>
              <th class="num">重复</th>
            </tr>
          </thead>
          <tbody>
            <template v-for="row in signals" :key="row.id">
              <tr
                class="stream-row"
                :class="{ 'is-new': newIds.has(row.id), expanded: isExpanded(row) }"
                @click="toggle(row)"
              >
                <td class="chev">{{ isExpanded(row) ? '▾' : '▸' }}</td>
                <td class="mono muted">{{ timeStr(row.ts, false) }}</td>
                <td><b>{{ row.symbol }}</b></td>
                <td>
                  <span class="tag" :class="displayDirection(row).cls === 'up' ? 'tag-long' : displayDirection(row).cls === 'down' ? 'tag-short' : 'tag-dim'">
                    {{ displayDirection(row).text }}
                  </span>
                </td>
                <td class="mono" :class="displayScore(row).cls">{{ displayScore(row).text }}</td>
                <td>
                  <span v-if="row.ai_action && row.ai_action !== 'none'" class="tag tag-ai">
                    {{ aiActionText(row.ai_action) }}
                  </span>
                  <span v-else class="muted">—</span>
                </td>
                <td>
                  <span class="tag" :class="decisionLabel(row.decision).cls">{{ decisionLabel(row.decision).text }}</span>
                </td>
                <td class="reason-cell muted">{{ reasonText(row) }}</td>
                <td class="mono muted">×{{ row.repeats ?? 1 }}</td>
              </tr>
              <tr v-if="isExpanded(row)" class="detail-row">
                <td colspan="9">
                  <div class="detail-grid">
                    <div class="detail-card">
                      <div class="detail-title">量化 / 模型</div>
                      <div v-for="[label, value] in modelRows(row)" :key="label" class="detail-kv">
                        <span>{{ label }}</span><b>{{ value }}</b>
                      </div>
                      <div v-if="modelFeatureSummary(row.features).factorVotes.length" class="detail-factors">
                        <div class="detail-title" style="margin-top: 8px">策略因子票</div>
                        <div class="factor-votes">
                          <span
                            v-for="[code, score] in modelFeatureSummary(row.features).factorVotes"
                            :key="code"
                            class="factor-vote"
                            :class="factorCellClass(score)"
                            :title="code"
                          >
                            {{ code }} {{ formatFactorScore(score) }}
                          </span>
                        </div>
                      </div>
                    </div>
                    <div class="detail-card">
                      <div class="detail-title">AI 复核</div>
                      <div v-if="!aiRows(row).length" class="muted" style="font-size: 11px">未进入 AI 复核</div>
                      <div v-for="[label, value] in aiRows(row)" :key="label" class="detail-kv">
                        <span>{{ label }}</span><b>{{ value }}</b>
                      </div>
                    </div>
                    <div class="detail-card">
                      <div class="detail-title">执行链</div>
                      <template v-if="chainOf(row)">
                        <template v-if="chainOf(row)?.order">
                          <div class="detail-subtitle">开仓委托</div>
                          <div class="detail-kv"><span>状态</span><b>{{ (chainOf(row)!.order!.statuses || []).join(' / ') || '—' }}</b></div>
                          <div class="detail-kv"><span>价格 / 数量</span><b>{{ px(chainOf(row)!.order!.price) }} / {{ fmt(chainOf(row)!.order!.qty, 4) }}</b></div>
                          <div class="detail-kv"><span>委托笔数</span><b>{{ chainOf(row)!.order!.orders ?? 1 }} · {{ chainOf(row)!.order!.order_type || '—' }}</b></div>
                        </template>
                        <template v-if="chainOf(row)?.position">
                          <div class="detail-subtitle">持仓</div>
                          <div class="detail-kv"><span>状态</span><b>{{ chainOf(row)!.position!.status }}</b></div>
                          <div class="detail-kv"><span>入场 / 杠杆</span><b>{{ px(chainOf(row)!.position!.entry_price) }} / {{ chainOf(row)!.position!.leverage }}x</b></div>
                          <div class="detail-kv"><span>已实现</span><b :class="Number(chainOf(row)!.position!.realized_pnl || 0) >= 0 ? 'up' : 'down'">{{ usdt(chainOf(row)!.position!.realized_pnl, 4) }}</b></div>
                        </template>
                        <template v-if="chainOf(row)?.trade">
                          <div class="detail-subtitle">平仓成交</div>
                          <div class="detail-kv"><span>盈亏</span><b :class="Number(chainOf(row)!.trade!.pnl || 0) >= 0 ? 'up' : 'down'">{{ usdt(chainOf(row)!.trade!.pnl, 4) }} USDT</b></div>
                          <div class="detail-kv"><span>退出原因</span><b>{{ exitLabel(chainOf(row)!.trade!.exit_reason || '', Number(chainOf(row)!.trade!.pnl || 0)) }}</b></div>
                          <div class="detail-kv"><span>平仓时间</span><b>{{ timeStr(chainOf(row)!.trade!.closed_at, false) }}</b></div>
                        </template>
                      </template>
                      <div v-else class="muted" style="font-size: 11px">
                        {{ row.decision === 'opened' || row.decision === 'pending' ? '执行链尚未生成（等待下单回报/对账）' : '未进入执行链（量化粗筛或 AI 复核拒绝）' }}
                      </div>
                    </div>
                  </div>
                  <div v-if="row.reject_reason || row.ai_reason" class="detail-reason">
                    <span class="muted">完整说明：</span>{{ row.reject_reason || row.ai_reason }}
                  </div>
                </td>
              </tr>
            </template>
            <tr v-if="!signals.length">
              <td colspan="9" class="empty">
                暂无决策记录；引擎运行后每轮扫描都会在这里留下信号 → 复核 → 执行链
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>

<style scoped>
.live-indicator {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 10.5px;
  color: var(--muted);
  font-family: var(--mono);
}
.live-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--dim);
}
.live-indicator.on .live-dot {
  background: var(--accent);
  box-shadow: 0 0 0 4px var(--accent-soft);
  animation: pulse 1.8s ease-in-out infinite;
}
@keyframes pulse {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.35; }
}
.filter-row {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}
.check-line {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  color: var(--muted);
  cursor: pointer;
}
.reason-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
  gap: 8px;
}
.reason-item {
  display: flex;
  gap: 8px;
  align-items: flex-start;
  padding: 8px 10px;
  border-radius: 8px;
  border: 1px solid var(--line-soft);
  background: var(--panel-2);
  font-size: 11px;
}
.reason-item.flat { opacity: 0.75; }
.reason-count {
  flex: none;
  min-width: 34px;
  font-family: var(--mono);
  color: var(--warn);
  text-align: right;
}
.reason-text {
  color: var(--text-dim);
  overflow-wrap: anywhere;
}
.stream-table th,
.stream-table td {
  white-space: nowrap;
}
.stream-row {
  cursor: pointer;
}
.stream-row.is-new td {
  background: color-mix(in srgb, var(--accent-soft) 65%, transparent);
}
.stream-row.expanded td {
  border-bottom-color: transparent;
}
.chev {
  color: var(--dim);
  font-family: var(--mono);
}
.reason-cell {
  max-width: 380px;
  overflow: hidden;
  text-overflow: ellipsis;
}
.detail-row td {
  padding: 0 0 12px 28px;
  white-space: normal;
  background: var(--panel-2);
}
.detail-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 10px;
  padding: 10px 12px 0 0;
}
.detail-card {
  border: 1px solid var(--line-soft);
  border-radius: 8px;
  padding: 10px;
  background: var(--surface-input);
  min-width: 0;
}
.detail-title {
  font-size: 11px;
  font-weight: 600;
  color: var(--text-dim);
  margin-bottom: 6px;
}
.detail-subtitle {
  font-size: 10.5px;
  color: var(--accent-2);
  margin: 8px 0 4px;
  font-family: var(--mono);
}
.detail-subtitle:first-of-type { margin-top: 0; }
.detail-kv {
  display: flex;
  justify-content: space-between;
  gap: 8px;
  font-size: 10.5px;
  padding: 2px 0;
  color: var(--muted);
}
.detail-kv b {
  color: var(--text);
  font-weight: 500;
  text-align: right;
  overflow-wrap: anywhere;
}
.detail-factors {
  margin-top: 6px;
}
.factor-votes {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
}
.factor-vote {
  font-family: var(--mono);
  font-size: 10px;
  padding: 2px 5px;
  border-radius: 4px;
  border: 1px solid var(--line-soft);
}
.factor-vote.long { color: var(--up); background: var(--up-soft); }
.factor-vote.short { color: var(--down); background: var(--down-soft); }
.factor-vote.flat { color: var(--dim); }
.detail-reason {
  margin-top: 8px;
  font-size: 10.5px;
  color: var(--muted);
  overflow-wrap: anywhere;
  padding-right: 12px;
}
@media (max-width: 1000px) {
  .detail-grid {
    grid-template-columns: 1fr;
  }
  .reason-cell {
    max-width: 220px;
  }
}
</style>
