<script setup lang="ts">
/**
 * 策略与因子：当前 NQ-Godkiller 策略目录 + 最新一轮策略因子票矩阵 + 神经特征。
 * 只读展示；策略 JSON 与阈值来自模型目录，动态权重来自模型状态文件。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { fmt, timeStr } from '../utils/format'
import {
  directionModeLabel,
  factorCellClass,
  factorScores,
  familyLabel,
  featureGroups,
  formatFactorScore,
  formatFeatureName,
  latestPerSymbol,
  latestRoundTime,
  regimeLabel,
  type FactorSignalRow,
  type StrategyCatalogItem,
  type StrategyCatalogPayload,
} from '../utils/strategyFactors'

const catalog = ref<StrategyCatalogPayload | null>(null)
const signals = ref<FactorSignalRow[]>([])
const loading = ref(false)
const error = ref('')
const query = ref('')
const familyFilter = ref('')
const showArchived = ref(false)

const strategies = computed(() => catalog.value?.strategies || [])
const enabledStrategies = computed(() => strategies.value.filter((item) => item.enabled !== false))
const families = computed(() =>
  Array.from(new Set(enabledStrategies.value.map((item) => item.family).filter(Boolean))).sort(),
)
const filteredStrategies = computed(() => {
  const keyword = query.value.trim().toLowerCase()
  return strategies.value.filter((item) => {
    if (familyFilter.value && item.family !== familyFilter.value) return false
    if (!keyword) return true
    return [item.code, item.id, item.name, item.family, item.notes, ...(item.tags || [])]
      .filter(Boolean)
      .some((value) => String(value).toLowerCase().includes(keyword))
  })
})
const factorCodes = computed(() => enabledStrategies.value.map((item) => item.code))
const strategyNames = computed(() =>
  Object.fromEntries(strategies.value.map((item) => [item.code, item.name])),
)
const latestRows = computed(() => latestPerSymbol(signals.value))
const latestTs = computed(() => latestRoundTime(signals.value))
const factorRows = computed(() =>
  latestRows.value.map((row) => ({
    row,
    scores: factorScores(row.features),
  })),
)
const thresholds = computed(() => catalog.value?.thresholds || {})
const neural = computed(() => catalog.value?.neural || {})
const state = computed(() => catalog.value?.state || {})
const allowedDirections = computed(() => {
  if (Array.isArray(neural.value.allowed_directions)) return neural.value.allowed_directions
  const fallback = thresholds.value.neural_allowed_directions
  return Array.isArray(fallback) ? fallback : []
})
const featureGroupList = computed(() => featureGroups(neural.value.features))
const unvalidated = computed(() => new Set(catalog.value?.unvalidated || []))
const dynamicWeights = computed(() => state.value.dynamic_weights || {})
const strategyStats = computed(() => state.value.stats || {})

function effectiveWeight(item: StrategyCatalogItem): number {
  if (typeof item.effective_weight === 'number') return item.effective_weight
  return Number(item.weight || 0) * Number(item.dynamic_weight ?? dynamicWeights.value[item.id] ?? 1)
}

function weightText(value: number): string {
  if (!Number.isFinite(value)) return '—'
  return value.toFixed(3).replace(/0+$/, '').replace(/\.$/, '')
}

function statText(item: StrategyCatalogItem): string {
  const stat = item.stats || strategyStats.value[item.id]
  if (!stat) return '暂无反馈样本'
  const wins = Number(stat.wins || 0)
  const losses = Number(stat.losses || 0)
  const total = wins + losses
  const pnl = Number(stat.pnl_bps_sum || 0)
  return `平仓 ${total} 笔 · 胜 ${wins} / 负 ${losses} · 累计 ${pnl >= 0 ? '+' : ''}${pnl.toFixed(1)}bps`
}

function snapshotOf(row: FactorSignalRow): Record<string, any> {
  return row.features?.journal_snapshot || {}
}

function rowDecision(row: FactorSignalRow): { text: string; cls: string } {
  if (row.decision === 'opened') return { text: '已开仓', cls: 'tag-long' }
  if (row.decision === 'rejected') return { text: '被拒', cls: 'tag-warn' }
  if (row.decision === 'pending') return { text: '挂单中', cls: 'tag-blue' }
  if (row.decision === 'flat') return { text: '平盘', cls: 'tag-dim' }
  return { text: row.decision || '—', cls: 'tag-dim' }
}

function directionText(direction: string | undefined): { text: string; cls: string } {
  if (direction === 'long') return { text: '多', cls: 'up' }
  if (direction === 'short') return { text: '空', cls: 'down' }
  return { text: '—', cls: 'flat' }
}

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [nextCatalog, nextSignals] = await Promise.all([
      http.get<StrategyCatalogPayload>('/engine/strategies'),
      http
        .get<{ items: FactorSignalRow[] }>('/engine/signals?limit=200&hide_noise=true')
        .catch(() => ({ items: [] })),
    ])
    catalog.value = nextCatalog
    signals.value = Array.isArray(nextSignals.items) ? nextSignals.items : []
    error.value = nextCatalog.available === false ? nextCatalog.error || '模型目录不可用' : ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载策略与因子数据失败'
  } finally {
    if (!silent) loading.value = false
  }
}

onMounted(() => load())
useSilentRefresh(() => load(true), 15_000)
</script>

<template>
  <div class="strategy-factors stack">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略与因子 · NQ-Godkiller</span>
        <div class="right" style="gap: 8px; flex-wrap: wrap">
          <span v-if="catalog?.model_version" class="tag tag-dim">模型 {{ catalog.model_version }}</span>
          <span v-if="catalog?.available === false" class="tag tag-warn">模型目录不可用</span>
          <button class="btn btn-sm" :disabled="loading" type="button" @click="load()">
            {{ loading ? '刷新中…' : '刷新' }}
          </button>
        </div>
      </div>
      <div class="panel-body">
        <p v-if="error" class="note warn" style="margin-bottom: 10px">{{ error }}</p>
        <div class="hint">
          策略即数据：模型目录下的策略 JSON 决定投票条件、基础权重与 regime；实时信号中的
          <code>factor_scores</code> 是每条策略本轮投出的带方向分数（正=偏多，负=偏空，0=未投票）。
          本页只读，不修改任何策略或权重。
        </div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">启用策略</div>
        <div class="kpi-value">{{ catalog?.counts?.enabled ?? enabledStrategies.length }}</div>
        <div class="kpi-foot">共 {{ catalog?.counts?.total ?? strategies.length }} 条 · 归档 {{ catalog?.counts?.archived ?? 0 }} 条</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">量化闸门</div>
        <div class="kpi-value">{{ fmt(Number(thresholds.min_confidence ?? 0), 2) }}</div>
        <div class="kpi-foot">min_confidence · 覆盖率 ≥ {{ fmt(Number(thresholds.min_analysis_coverage ?? 0), 2) }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">AI 否决惩罚阈值</div>
        <div class="kpi-value">{{ fmt(Number(thresholds.ai_veto_penalty_min_confidence ?? 0), 2) }}</div>
        <div class="kpi-foot">低置信否决只留痕，不调整权重</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">神经覆盖</div>
        <div class="kpi-value" :class="neural.available ? 'up' : 'down'">
          {{ neural.available ? `${neural.feature_count ?? 0} 维` : '不可用' }}
        </div>
        <div class="kpi-foot">
          校准置信 ≥ {{ fmt(Number(neural.min_confidence ?? thresholds.neural_min_confidence ?? 0), 2) }} ·
          {{ allowedDirections.join('/') || '—' }}
        </div>
      </div>
      <div class="kpi">
        <div class="kpi-label">在线缩放</div>
        <div class="kpi-value">{{ fmt(Number(state.inference_scale ?? 1), 3) }} / {{ fmt(Number(state.neural_scale ?? 1), 3) }}</div>
        <div class="kpi-foot">inference_scale / neural_scale</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略目录</span>
        <div class="right" style="gap: 8px; flex-wrap: wrap">
          <select v-model="familyFilter" class="select" style="width: 150px" aria-label="按策略族筛选">
            <option value="">全部策略族</option>
            <option v-for="family in families" :key="family" :value="family">{{ familyLabel(family) }}</option>
          </select>
          <input v-model="query" class="input" style="width: 180px" placeholder="搜索代码 / 名称 / 标签" />
        </div>
      </div>
      <div class="panel-body">
        <div v-if="!filteredStrategies.length" class="empty">没有匹配的策略</div>
        <div v-else class="strategy-grid">
          <article
            v-for="item in filteredStrategies"
            :key="item.id"
            class="strategy-card"
            :class="{ disabled: item.enabled === false }"
          >
            <header class="strategy-card-head">
              <div>
                <span class="code-badge">{{ item.code }}</span>
                <b>{{ item.name }}</b>
              </div>
              <div class="right" style="gap: 4px">
                <span class="tag tag-dim">v{{ item.version ?? 1 }}</span>
                <span class="tag" :class="item.enabled === false ? 'tag-warn' : 'tag-long'">
                  {{ item.enabled === false ? '未启用' : '启用中' }}
                </span>
              </div>
            </header>
            <div class="strategy-meta">
              <span>{{ familyLabel(item.family) }}</span>
              <span>{{ directionModeLabel(item.direction) }}</span>
              <span>{{ regimeLabel(item.regimes) }}</span>
              <span>{{ (item.timeframes || []).join(' / ') || '全周期' }}</span>
            </div>
            <div class="weight-row">
              <span>基础 <b>{{ weightText(Number(item.weight || 0)) }}</b></span>
              <span>动态 <b>{{ weightText(Number(item.dynamic_weight ?? dynamicWeights[item.id] ?? 1)) }}</b></span>
              <span>有效 <b :class="effectiveWeight(item) >= 1 ? 'up' : 'down'">{{ weightText(effectiveWeight(item)) }}</b></span>
            </div>
            <div class="condition-box">
              <div v-if="item.long_when && item.direction !== 'short_only' && item.direction !== 'flat_only'">
                <span class="cond-tag up">做多</span><code>{{ item.long_when }}</code>
              </div>
              <div v-if="item.short_when && item.direction !== 'long_only' && item.direction !== 'flat_only'">
                <span class="cond-tag down">做空</span><code>{{ item.short_when }}</code>
              </div>
              <div v-if="item.score"><span class="cond-tag">评分</span><code>{{ item.score }}</code></div>
              <div v-if="item.filters?.length"><span class="cond-tag">过滤</span><code>{{ item.filters.join(' && ') }}</code></div>
            </div>
            <div class="strategy-foot">
              <span v-for="tag in item.tags || []" :key="tag" class="tag tag-dim">{{ tag }}</span>
              <span v-if="unvalidated.has(item.code)" class="tag tag-warn">待真实数据验证</span>
              <span class="muted stat-line">{{ statText(item) }}</span>
            </div>
            <div v-if="item.notes" class="strategy-note">{{ item.notes }}</div>
            <a
              v-if="item.source?.url"
              class="source-link"
              :href="item.source.url"
              target="_blank"
              rel="noreferrer"
            >
              来源：{{ item.source.title || item.source.url }}
            </a>
          </article>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略因子矩阵 · 各标的最新信号</span>
        <div class="right">
          <span class="tag tag-dim">{{ latestTs ? timeStr(latestTs) : '暂无信号' }}</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table matrix-table">
          <thead>
            <tr>
              <th>标的</th>
              <th>方向</th>
              <th class="num">模型分</th>
              <th v-for="code in factorCodes" :key="code" class="num" :title="strategyNames[code]">
                {{ code }}
              </th>
              <th>决策</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in factorRows" :key="item.row.id ?? `${item.row.symbol}:${item.row.ts}`">
              <td><b>{{ item.row.symbol }}</b></td>
              <td>
                <span class="tag" :class="directionText(item.row.direction).cls === 'up' ? 'tag-long' : directionText(item.row.direction).cls === 'down' ? 'tag-short' : 'tag-dim'">
                  {{ directionText(item.row.direction).text }}
                </span>
              </td>
              <td class="num mono">{{ fmt(Number(snapshotOf(item.row).model_score ?? item.row.score ?? 0), 3) }}</td>
              <td
                v-for="code in factorCodes"
                :key="`${item.row.symbol}-${code}`"
                class="num mono"
                :class="factorCellClass(item.scores[code])"
                :title="`${strategyNames[code] || code}：${formatFactorScore(item.scores[code])}`"
              >
                {{ formatFactorScore(item.scores[code]) }}
              </td>
              <td>
                <span class="tag" :class="rowDecision(item.row).cls">{{ rowDecision(item.row).text }}</span>
              </td>
            </tr>
            <tr v-if="!factorRows.length">
              <td :colspan="3 + factorCodes.length" class="empty">
                暂无模型信号；引擎运行一轮后，这里会显示每个标的的策略因子投票
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="factor-map-grid">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">策略因子（投票权重）</span>
        </div>
        <div class="panel-body">
          <div v-if="!enabledStrategies.length" class="empty">暂无启用策略</div>
          <div v-for="item in enabledStrategies" :key="`factor-${item.id}`" class="factor-row">
            <span class="code-badge">{{ item.code }}</span>
            <span class="factor-name">{{ item.name }}</span>
            <span class="muted">{{ familyLabel(item.family) }}</span>
            <span class="mono">{{ weightText(effectiveWeight(item)) }}</span>
            <div class="weight-bar">
              <div
                class="weight-bar-fill"
                :style="{ width: `${Math.min(100, (effectiveWeight(item) / Math.max(3, ...enabledStrategies.map(effectiveWeight))) * 100)}%` }"
              />
            </div>
          </div>
        </div>
      </div>

      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">神经特征（{{ neural.feature_count ?? 0 }} 维）</span>
          <span class="tag" :class="neural.available ? 'tag-long' : 'tag-warn'">
            {{ neural.available ? '已加载' : '不可用' }}
          </span>
        </div>
        <div class="panel-body">
          <div v-if="!neural.available" class="note warn">{{ neural.error || '神经模型未加载' }}</div>
          <div v-for="group in featureGroupList" :key="group.name" class="feature-group">
            <div class="feature-group-title">{{ group.name }}</div>
            <div class="feature-chips">
              <span v-for="name in group.features" :key="name" class="feature-chip" :title="name">
                {{ formatFeatureName(name) }}
              </span>
            </div>
          </div>
          <div v-if="!featureGroupList.length && neural.available" class="empty">模型未返回特征名</div>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">归档策略</span>
        <button class="btn btn-sm btn-ghost" type="button" @click="showArchived = !showArchived">
          {{ showArchived ? '收起' : `展开 ${catalog?.archived?.length ?? 0} 条` }}
        </button>
      </div>
      <div v-if="showArchived" class="panel-body flush table-scroll">
        <table class="table">
          <thead>
            <tr><th>代码</th><th>名称</th><th>策略族</th><th>版本</th><th>周期</th><th>方向</th><th>Regime</th></tr>
          </thead>
          <tbody>
            <tr v-for="item in catalog?.archived || []" :key="`archived-${item.id}`">
              <td><span class="code-badge">{{ item.code }}</span></td>
              <td>{{ item.name }}</td>
              <td>{{ familyLabel(item.family) }}</td>
              <td>v{{ item.version ?? 1 }}</td>
              <td>{{ (item.timeframes || []).join(' / ') || '—' }}</td>
              <td>{{ directionModeLabel(item.direction) }}</td>
              <td>{{ regimeLabel(item.regimes) }}</td>
            </tr>
            <tr v-if="!catalog?.archived?.length"><td colspan="7" class="empty">暂无归档策略</td></tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>

<style scoped>
.strategy-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(330px, 1fr));
  gap: 12px;
}
.strategy-card {
  border: 1px solid var(--line);
  border-radius: 12px;
  padding: 12px;
  background: color-mix(in srgb, var(--panel-2) 55%, transparent);
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}
.strategy-card.disabled {
  opacity: 0.65;
}
.strategy-card-head {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 8px;
}
.strategy-card-head b {
  margin-left: 8px;
  font-size: 12px;
}
.code-badge {
  display: inline-block;
  font-family: var(--mono);
  font-size: 10px;
  padding: 2px 6px;
  border-radius: 5px;
  color: var(--accent-2);
  border: 1px solid var(--line);
  background: var(--accent-soft);
}
.strategy-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  color: var(--muted);
  font-size: 11px;
}
.strategy-meta span {
  padding: 1px 6px;
  border-radius: 5px;
  background: var(--panel-3);
}
.weight-row {
  display: flex;
  gap: 14px;
  font-size: 11px;
  color: var(--muted);
}
.weight-row b {
  color: var(--text);
  font-family: var(--mono);
  margin-left: 3px;
}
.condition-box {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 8px;
  border-radius: 8px;
  background: var(--surface-input);
  border: 1px solid var(--line-soft);
  min-width: 0;
}
.condition-box > div {
  display: flex;
  gap: 6px;
  align-items: flex-start;
  min-width: 0;
}
.condition-box code {
  font-family: var(--mono);
  font-size: 10.5px;
  color: var(--text-dim);
  overflow-wrap: anywhere;
  white-space: normal;
}
.cond-tag {
  flex: none;
  font-size: 10px;
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--panel-3);
  color: var(--muted);
}
.cond-tag.up { color: var(--accent); }
.cond-tag.down { color: var(--down); }
.strategy-foot {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  align-items: center;
}
.stat-line {
  font-size: 10.5px;
}
.strategy-note {
  font-size: 10.5px;
  color: var(--muted);
  line-height: 1.5;
}
.source-link {
  font-size: 10.5px;
  color: var(--accent-2);
  overflow-wrap: anywhere;
}
.matrix-table th,
.matrix-table td {
  white-space: nowrap;
}
.factor-cell {
  min-width: 54px;
  text-align: right;
  font-weight: 500;
}
.factor-cell.flat {
  color: var(--dim);
}
.factor-cell.long {
  color: var(--up);
  background: var(--up-soft);
}
.factor-cell.short {
  color: var(--down);
  background: var(--down-soft);
}
.factor-cell.strength-1 { opacity: 0.55; }
.factor-cell.strength-2 { opacity: 0.72; }
.factor-cell.strength-3 { opacity: 0.88; }
.factor-cell.strength-4 { opacity: 1; }
.factor-map-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr) minmax(0, 1.15fr);
  gap: 12px;
}
.factor-row {
  display: grid;
  grid-template-columns: 64px minmax(120px, 1fr) 90px 52px;
  gap: 8px;
  align-items: center;
  padding: 6px 0;
  border-bottom: 1px solid var(--line-soft);
  font-size: 11px;
}
.factor-row:last-child { border-bottom: 0; }
.factor-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.weight-bar {
  grid-column: 1 / -1;
  height: 3px;
  border-radius: 999px;
  background: var(--panel-3);
  overflow: hidden;
}
.weight-bar-fill {
  height: 100%;
  background: linear-gradient(90deg, var(--accent), var(--accent-2));
}
.feature-group {
  margin-bottom: 12px;
}
.feature-group:last-child { margin-bottom: 0; }
.feature-group-title {
  font-size: 11px;
  color: var(--muted);
  margin-bottom: 6px;
  font-family: var(--mono);
}
.feature-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 5px;
}
.feature-chip {
  font-size: 10.5px;
  padding: 2px 6px;
  border-radius: 5px;
  border: 1px solid var(--line-soft);
  background: var(--panel-2);
  color: var(--text-dim);
}
@media (max-width: 900px) {
  .factor-map-grid {
    grid-template-columns: 1fr;
  }
}
</style>
