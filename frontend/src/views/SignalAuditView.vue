<script setup lang="ts">
/**
 * 信号审计: 每轮扫描的量化信号 → 最终裁决 (可解释的拒绝原因).
 * ---------------------------------------------------------------
 * 定位: 替代「实盘矩阵」的可解释性面板。超短线最关键的是"为什么没开仓"，
 * 这里把 NQ-QXQY 模型阶段、风控闸门、AI 复核与每一刀的拒绝原因摊开看。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { pct, timeStr } from '../utils/format'
import { displayDirection, displayScore, flatReasonText, isGate } from '../utils/signalAudit'

interface SignalRow {
  id: number
  ts: number
  symbol: string
  direction: string
  score: number
  features: Record<string, any> | null
  ai_action: string

  ai_reason: string
  decision: string
  reject_reason: string
  repeats: number
}

interface RuntimeStatus {
  state: {
    available?: boolean
    signals?: unknown[]
  } | null
}

const items = ref<SignalRow[]>([])
const summary = ref<any>(null)
const model = ref<{ id?: number; version?: string } | null>(null)
const runtime = ref<RuntimeStatus | null>(null)
const loading = ref(false)
const symbolFilter = ref('')
const decisionFilter = ref('')
const directionFilter = ref('')
const hideNoise = ref(true)

const DECISION_LABELS: Record<string, { text: string; cls: string }> = {
  opened: { text: '已开仓', cls: 'tag-long' },
  rejected: { text: '被拒', cls: 'tag-warn' },
  flat: { text: '平盘', cls: 'tag-dim' },
  pending: { text: '挂单中', cls: 'tag-blue' },
}

function decisionLabel(row: SignalRow): { text: string; cls: string } {
  if (row.features?.model_available === false) return { text: '模型不可用', cls: 'tag-warn' }
  if (isGate(row)) return { text: '初筛拒', cls: 'tag-warn' }
  return DECISION_LABELS[row.decision] || { text: row.decision, cls: 'tag-dim' }
}

function featureLine(row: SignalRow): string {
  const f = row.features || {}
  if (f.model_available === false) return String(f.model_reason || '模型不可用')
  const trace = (f.filter_trace || {}) as Record<string, any>
  const insight = (f.insight || {}) as Record<string, any>
  const rsi = f.rsi != null ? `RSI ${Number(f.rsi).toFixed(1)}` : ''
  const atr = f.atr_pct != null ? `ATR ${Number(f.atr_pct).toFixed(2)}%` : ''
  const vol = f.vol_ratio != null ? `量比 ${Number(f.vol_ratio).toFixed(2)}` : ''
  const ret = f.ret_5 != null ? `5根 ${pct(Number(f.ret_5))}` : ''
  const regime = f.regime && f.regime !== 'unknown' ? `regime ${f.regime}` : ''
  const strategy = f.strategy_type && f.strategy_type !== 'unknown' ? `策略 ${f.strategy_type}` : ''
  const stage = trace.stage ? `阶段 ${trace.stage}` : ''
  return [rsi, atr, vol, ret, regime, strategy, stage].filter(Boolean).join(' · ') || '--'
}

const modelUnavailable = computed(
  () => items.value.filter((row) => row.features?.model_available === false).length
)

const modelRuntime = computed(() => {
  if (!model.value) return { text: '未激活', cls: 'down' }
  const state = runtime.value?.state
  if (!state) return { text: '未评估', cls: 'warn' }
  if (state.available === false) return { text: '不可用', cls: 'down' }
  if (!state.signals?.length) return { text: '存活但无信号', cls: 'warn' }
  return { text: '可用', cls: 'up' }
})

const topReasons = computed(() => summary.value?.top_reasons || [])
const flatSummary = computed(() => flatReasonText(summary.value))
const maxReason = computed(() =>
  Math.max(1, ...topReasons.value.map((r: any) => Number(r.count) || 0))
)

/** 近 7 天信号密度（按小时），用来发现信号突然变多/变少 */
const byHour = computed(() => summary.value?.by_hour || [])
const maxHour = computed(() =>
  Math.max(1, ...byHour.value.map((b: any) => Number(b.count) || 0))
)

async function load() {
  loading.value = true
  const params = new URLSearchParams()
  params.set('limit', '200')
  if (hideNoise.value) params.set('hide_noise', 'true')
  if (symbolFilter.value) params.set('symbol', symbolFilter.value.toUpperCase())
  if (decisionFilter.value) params.set('decision', decisionFilter.value)
  if (directionFilter.value) params.set('direction', directionFilter.value)
  try {
    const [res, modelStatus, runtimeStatus] = await Promise.all([
      http.get<{ items: SignalRow[]; summary: any }>(`/engine/signals?${params.toString()}`),
      http
        .get<{ active: { id?: number; version?: string } | null }>('/signal-model/status')
        .catch(() => null),
      http.get<RuntimeStatus>('/signal-model/runtime').catch(() => null),
    ])
    items.value = res.items || []
    summary.value = res.summary || null
    model.value = modelStatus?.active ?? null
    runtime.value = runtimeStatus
  } catch (err: any) {
    items.value = []
  } finally {
    loading.value = false
  }
}

function toggleHideNoise() {
  hideNoise.value = !hideNoise.value
  load()
}

/** 累计统计可下钻：点 KPI 直接筛选对应裁决。 */
function drill(decision: string) {
  decisionFilter.value = decision
  hideNoise.value = decision === 'opened' || decision === 'rejected'
  load()
}

onMounted(load)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-body" style="padding: 16px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap">
          <span class="panel-title" style="font-size: 14px">信号审计</span>
          <span class="tag tag-dim">NQ-QXQY 模型</span>
          <span class="tag tag-dim">AI 复核</span>
          <span class="tag tag-dim">拒绝原因可解释</span>
          <span v-if="model" class="tag tag-long">模型 {{ model.version }}</span>
          <span v-else class="tag tag-warn">模型未激活</span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">每轮扫描 · 周期见总览，仅当前交易环境</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          引擎每一轮对标的池逐标的跑 NQ-QXQY 模型、主进程多策略评估、风控闸门与 AI 复核，才可能开仓。
          任何一步不通过都会写入「拒绝原因」，本页按时间倒序摊开；历史 legacy 信号仍保留。
          所有池内标的每轮都会进入模型与多策略评估，模型不可用会写入审计；是否开仓由候选竞争、风控与 AI 复核决定。
        </div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi kpi-drill" title="点击查看全部信号" @click="drill('')">
        <div class="kpi-label">扫描信号</div>
        <div class="kpi-value">{{ summary?.scans ?? summary?.total ?? '--' }}</div>
        <div class="kpi-foot">合并后 {{ summary?.total ?? 0 }} 行 · 相同信号合并计 repeats（同状态在合并窗口内重复扫描次数）</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型状态</div>
        <div class="kpi-value" :class="modelRuntime.cls">{{ model ? model.version || '已激活' : '未激活' }}</div>
        <div class="kpi-foot">运行态 {{ modelRuntime.text }} · 最近 200 条中 {{ modelUnavailable }} 条模型不可用</div>
      </div>
      <div class="kpi kpi-drill" title="点击只看已开仓" @click="drill('opened')">
        <div class="kpi-label">已开仓</div>
        <div class="kpi-value up">{{ summary?.opened ?? '--' }}</div>
        <div class="kpi-foot">通过全部闸门</div>
      </div>
      <div class="kpi kpi-drill" title="点击只看被拒" @click="drill('rejected')">
        <div class="kpi-label">被拒</div>
        <div class="kpi-value down">{{ summary?.rejected ?? '--' }}</div>
        <div class="kpi-foot">含明确拒绝原因</div>
      </div>
      <div class="kpi kpi-drill" :title="flatSummary" @click="drill('flat')">
        <div class="kpi-label">平盘 / 待定</div>
        <div class="kpi-value">{{ (summary?.flat ?? 0) + (summary?.pending ?? 0) }}</div>
        <div class="kpi-foot">{{ flatSummary }}</div>
      </div>
    </div>

    <div class="grid" style="grid-template-columns: minmax(0, 1fr) 300px; gap: 12px">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">信号流水</span>
          <div class="right">
            <span class="tag tag-dim">最近 {{ items.length }} 条</span>
            <button class="btn btn-sm" :disabled="loading" @click="load">刷新</button>
          </div>
        </div>
        <div class="table-toolbar">
          <input v-model="symbolFilter" class="input mono" style="width: 140px" placeholder="标的，如 BTC" @keyup.enter="load" />
          <select v-model="directionFilter" class="input" style="width: 96px" @change="load">
            <option value="">全部方向</option>
            <option value="long">做多</option>
            <option value="short">做空</option>
            <option value="flat">平盘</option>
          </select>
          <select v-model="decisionFilter" class="input" style="width: 110px" @change="load">
            <option value="">全部裁决</option>
            <option value="opened">已开仓</option>
            <option value="rejected">被拒</option>
            <option value="flat">平盘</option>
            <option value="pending">挂单中</option>
          </select>
          <button class="btn btn-sm btn-primary" :disabled="loading" @click="load">应用筛选</button>
          <button class="btn btn-sm" :class="{ 'btn-primary': hideNoise }" :title="hideNoise ? '当前隐藏无入场信号（0 分）' : '当前显示全部信号'" @click="toggleHideNoise">
            {{ hideNoise ? '已隐藏无入场信号' : '显示全部信号' }}
          </button>
          <span class="spacer" />
          <span class="hint">特征读数与拒绝原因完整保留，用来回答「为什么开 / 为什么没开」；读数取自已收盘 K 线，同一根 K 线内分数不会变化</span>
        </div>
        <div class="panel-body flush table-scroll">
          <div v-if="loading" class="empty" style="padding: 40px">加载中…</div>
          <div v-else-if="!items.length" class="empty" style="padding: 40px">
            {{ hideNoise && (summary?.total ?? 0) > 0 ? '当前筛选已隐藏无入场信号（0 分）；关闭隐藏可查看全部' : '暂无信号记录' }}
          </div>
          <table v-else class="table audit-table">
            <thead>
              <tr>
                <th style="width: 118px">时间</th>
                <th style="width: 92px">标的</th>
                <th style="width: 60px">方向</th>
                <th style="width: 70px">评分</th>
                <th class="wrap">特征读数</th>
                <th style="width: 108px">AI</th>
                <th style="width: 84px">裁决</th>
                <th class="wrap" style="width: 280px">拒绝原因</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in items" :key="row.id">
                <td class="mono muted">
                  {{ timeStr(row.ts) }}
                  <span v-if="(row.repeats ?? 1) > 1" class="tag tag-dim" title="同状态重复扫描已合并">×{{ row.repeats }}</span>
                </td>
                <td class="mono">{{ row.symbol }}</td>
                <td :class="displayDirection(row).cls">
                  {{ displayDirection(row).text }}
                </td>
                <td class="mono" :class="displayScore(row).cls">{{ displayScore(row).text }}</td>
                <td class="mono muted feature-cell">{{ featureLine(row) }}</td>
                <td>
                  <span v-if="isGate(row)" class="muted" style="font-size: 10.5px">— 未进入</span>
                  <div v-else class="stack" style="gap: 2px">
                    <span class="mono" style="font-size: 10.5px">{{ row.ai_action || '—' }}</span>

                  </div>
                </td>
                <td>
                  <span class="tag" :class="decisionLabel(row).cls">{{ decisionLabel(row).text }}</span>
                </td>
                <td class="muted reason-cell">{{ row.reject_reason || '—' }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <aside class="panel audit-aside" style="align-self: start">
        <div class="panel-hd"><span class="panel-title">拒绝原因 Top</span></div>
        <div class="panel-body stack" style="gap: 10px">
          <div v-if="!topReasons.length" class="empty" style="padding: 20px 0">暂无被拒信号</div>
          <div v-for="r in topReasons" :key="r.reason" class="stack" style="gap: 4px">
            <div class="row" style="gap: 8px; font-size: 11px">
              <span class="muted" style="flex: 1; line-height: 1.6">{{ r.reason }}</span>
              <span class="mono" style="color: var(--warn)">{{ r.count }}</span>
            </div>
            <div class="bar"><div class="bar-fill" :style="{ width: (r.count / maxReason) * 100 + '%' }" /></div>
          </div>

          <div class="muted" style="font-size: 11px; margin-top: 6px">信号密度（近 7 天 · 按小时，UTC）</div>
          <div v-if="byHour.length" class="hours">
            <div
              v-for="b in byHour"
              :key="b.hour"
              class="hour-col"
              :title="`${b.hour}:00 · ${b.count} 条`"
            >
              <div class="hour-bar" :style="{ height: Math.max(2, (b.count / maxHour) * 100) + '%' }" />
            </div>
          </div>
          <div v-if="byHour.length" class="row hours-axis">
            <span>00</span><span>06</span><span>12</span><span>18</span><span>23</span>
          </div>
        </div>
      </aside>
    </div>
  </div>
</template>

<style scoped>
.hours {
  display: flex;
  align-items: flex-end;
  gap: 2px;
  height: 48px;
  padding: 4px 2px;
  background: var(--surface-input);
  border-radius: 6px;
}
.hour-col {
  flex: 1;
  display: flex;
  align-items: flex-end;
  height: 100%;
}
.hour-bar {
  width: 100%;
  background: linear-gradient(180deg, rgba(59, 130, 246, 0.9), rgba(59, 130, 246, 0.35));
  border-radius: 2px;
}
.hours-axis {
  justify-content: space-between;
  font-size: 9.5px;
  color: var(--muted);
  padding: 0 2px;
}

.bar {
  height: 4px;
  border-radius: 2px;
  background: var(--panel-3);
  overflow: hidden;
}
.bar-fill {
  height: 100%;
  background: linear-gradient(90deg, #e0b155, #f0c674);
  border-radius: 2px;
}
.audit-table {
  min-width: 940px;
}
.kpi-value.warn {
  color: var(--warn);
}
.kpi-drill {
  cursor: pointer;
}
.kpi-drill:hover {
  border-color: var(--accent);
}
.feature-cell {
  font-size: 10.5px;
  white-space: normal;
  word-break: break-word;
  min-width: 220px;
  line-height: 1.6;
}
.reason-cell {
  font-size: 11px;
  white-space: normal;
  word-break: break-word;
  line-height: 1.6;
}
.audit-aside {
  position: sticky;
  top: 70px;
  max-height: calc(100vh - 90px);
  overflow: auto;
}
@media (max-width: 960px) {
  .grid {
    grid-template-columns: minmax(0, 1fr) !important;
  }
  .audit-aside {
    position: static;
    max-height: none;
  }
}
</style>
