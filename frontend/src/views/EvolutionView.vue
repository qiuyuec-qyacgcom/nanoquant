<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { http } from '../api/client'
import Modal from '../components/Modal.vue'
import { useAppStore } from '../stores/app'
import type { Mantra, Trade } from '../types'
import { CATEGORY_LABELS, EXIT_LABELS, timeStr, usdt } from '../utils/format'
import { resolveEvolutionStatus } from '../utils/evolutionStatus'
import { fromDateTimeLocal, toDateTimeLocal } from '../utils/timeFields'

const app = useAppStore()
const mantras = ref<Mantra[]>([])
const stats = ref<any>(null)
const injection = ref<any>(null)
const runs = ref<any[]>([])
const trades = ref<Trade[]>([])
const effect = ref<any>(null)
const report = ref<any>(null)
const evoConfig = ref<any>({
  model_id: 'auto',
  effective_model_id: 'auto',
  reasoning_effort: 'high',
  thinking_timeout: 300,
  analysis_depth: 'deep',
  evolution_start_time: '2026-09-01 00:00:00',
  available_models: [],
})
const configBusy = ref(false)
const testModelText = ref('')
const reportStatus = computed(() => resolveEvolutionStatus(report.value?.change_status, report.value?.llm_error))
const category = ref('')
const busy = ref(false)
const showForm = ref(false)
const editing = ref<Mantra | null>(null)
const reviewResult = ref<any>(null)
const form = reactive({ title: '', rule: '', category: 'entry', confidence: 0.55 })

/** 复盘开始时间：原生 datetime-local，写回后端需要的 "YYYY-MM-DD HH:MM:SS"。 */
const evoStartLocal = computed({
  get: () => toDateTimeLocal(evoConfig.value.evolution_start_time || ''),
  set: (value: string) => {
    evoConfig.value.evolution_start_time = fromDateTimeLocal(value)
  },
})

/** 当前保存的模型名不在模型接入列表中时，仍给一个可见占位，避免下拉空白。 */
const evoModelMissing = computed(() => {
  const current = String(evoConfig.value.model_id || 'auto')
  return (
    current !== 'auto' &&
    !(evoConfig.value.available_models || []).some((model: any) => model.model === current)
  )
})

const filtered = computed(() => (category.value ? mantras.value.filter((m) => m.category === category.value) : mantras.value))
const perMantra = computed(() => effect.value?.per_mantra || [])

const deduping = ref(false)

/** 一次性整理存量重复心法（新复盘已会自动替代，这里清历史遗留） */
async function dedupe() {
  if (!confirm('把语义重复的旧心法标记为「被替代」？保留每组中置信度最高的一条。')) return
  deduping.value = true
  try {
    const res = await http.post('/evolution/mantras/dedupe', {})
    const mode = res.mode === 'ai' ? 'AI 去重' : res.mode === 'rule' ? '规则去重' : '去重'
    const suffix = res.error ? ` · AI 未生效：${String(res.error).slice(0, 50)}` : ''
    app.notify(`${mode}：合并 ${res.replaced?.length || 0} 条，保留 ${res.kept || 0} 条${suffix}`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    deduping.value = false
  }
}

async function load() {
  const [m, inj, r, t, e, rep, cfg] = await Promise.allSettled([
    http.get('/evolution/mantras?limit=300'),
    http.get('/evolution/injection'),
    http.get('/evolution/runs?limit=20'),
    http.get('/engine/trades?limit=12'),
    http.get('/evolution/effectiveness?limit=500'),
    http.get('/evolution/report'),
    http.get('/evolution/config'),
  ])
  if (m.status === 'fulfilled') {
    mantras.value = m.value.items
    stats.value = m.value.stats
  }
  if (inj.status === 'fulfilled') injection.value = inj.value
  if (r.status === 'fulfilled') runs.value = r.value.items
  if (t.status === 'fulfilled') trades.value = t.value.items
  if (e.status === 'fulfilled') effect.value = e.value
  if (rep.status === 'fulfilled') report.value = rep.value.report
  if (cfg.status === 'fulfilled') evoConfig.value = { ...evoConfig.value, ...cfg.value }
}

async function saveEvolutionConfig() {
  configBusy.value = true
  testModelText.value = ''
  try {
    const res = await http.put('/evolution/config', {
      model_id: evoConfig.value.model_id || 'auto',
      reasoning_effort: evoConfig.value.reasoning_effort,
      thinking_timeout: Number(evoConfig.value.thinking_timeout) || 300,
      analysis_depth: evoConfig.value.analysis_depth,
      start_time: evoConfig.value.evolution_start_time,
    })
    evoConfig.value = { ...evoConfig.value, ...res }
    app.notify(res.effect || '自进化配置已保存', 'ok')
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    configBusy.value = false
  }
}

async function testEvolutionModel() {
  configBusy.value = true
  testModelText.value = '测试中…'
  try {
    const res = await http.post('/evolution/test-model', {
      model_id: evoConfig.value.model_id,
      reasoning_effort: evoConfig.value.reasoning_effort,
      thinking_timeout: Math.min(Number(evoConfig.value.thinking_timeout) || 60, 120),
    })
    testModelText.value = res.ok ? `连接正常 · ${res.latency_ms}ms` : String(res.message || '连接失败').slice(0, 120)
    app.notify(res.ok ? '模型连接正常' : '模型连接失败', res.ok ? 'ok' : 'error')
  } catch (err: any) {
    testModelText.value = err.message
    app.notify(err.message, 'error')
  } finally {
    configBusy.value = false
  }
}

function openCreate() {
  editing.value = null
  Object.assign(form, { title: '', rule: '', category: 'entry', confidence: 0.55 })
  showForm.value = true
}

function openEdit(m: Mantra) {
  editing.value = m
  Object.assign(form, { title: m.title, rule: m.rule, category: m.category, confidence: m.confidence })
  showForm.value = true
}

async function save() {
  try {
    if (editing.value) {
      await http.patch(`/evolution/mantras/${editing.value.id}`, {
        ...form,
        expected_version: editing.value.version,
      })
    } else {
      await http.post('/evolution/mantras', { ...form })
    }
    showForm.value = false
    app.notify('心法已保存', 'ok')
    await load()
  } catch (err: any) {
    if (err.status === 409 || err.status === 428) {
      const current = err.payload?.current_version
      app.notify(`${err.message}${current != null ? `（当前 v${current}）` : ''}`, 'error')
      showForm.value = false
      editing.value = null
      await load()
      return
    }
    app.notify(err.message, 'error')
  }
}

async function toggle(m: Mantra) {
  try {
    await http.patch(`/evolution/mantras/${m.id}`, { enabled: !m.enabled, expected_version: m.version })
    await load()
  } catch (err: any) {
    if (err.status === 409 || err.status === 428) {
      const current = err.payload?.current_version
      app.notify(`${err.message}${current != null ? `（当前 v${current}）` : ''}`, 'error')
      await load()
      return
    }
    app.notify(err.message, 'error')
  }
}

async function remove(m: Mantra) {
  if (!confirm(`删除心法「${m.title}」?`)) return
  try {
    await http.del(`/evolution/mantras/${m.id}`)
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  }
}

async function globalReview() {
  busy.value = true
  reviewResult.value = null
  try {
    reviewResult.value = { ...(await http.post('/evolution/global-review')), title: '全局复盘结果' }
    app.notify('全局复盘完成', 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}

async function reviewTrade(t: Trade) {
  busy.value = true
  try {
    const res = await http.post(`/evolution/review/${t.id}?force=true`)
    if (res.skipped) app.notify(res.reason || '等待批量样本', 'ok')
    else app.notify(`批量复盘 ${res.sample_size || 0} 笔 · ${res.change_status} · 产出 ${res.applied?.length || 0} 条`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}

/** 手动批量复盘：攒够样本才调模型，NO_CHANGE / AI 失败都不写心法 */
async function batchReview(force = false) {
  busy.value = true
  try {
    const res = await http.post(`/evolution/review-batch${force ? '?force=true' : ''}`)
    reviewResult.value = { ...res, title: '批量台账复盘结果' }
    app.notify(res.skipped ? (res.reason || '等待批量样本') : `${res.sample_size} 笔样本 · ${res.change_status}`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}

/** 按真实平仓证据重算健康分并归档低分条目 */
async function healthRefresh() {
  busy.value = true
  try {
    const res = await http.post('/evolution/health-refresh')
    app.notify(`健康分重算: 更新 ${res.rescored || 0} 条 · 归档 ${res.archived || 0} 条`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="stack">
    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">心法总数</div>
        <div class="kpi-value">{{ stats?.total ?? 0 }}</div>
        <div class="kpi-foot">生效中 {{ stats?.active ?? 0 }} · 归档 {{ stats?.archived ?? 0 }} · 已替代 {{ stats?.superseded ?? 0 }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">证据健康分覆盖</div>
        <div class="kpi-value">{{ stats?.evidence_scored ?? 0 }} <span class="muted" style="font-size: 14px">/ {{ stats?.total ?? 0 }}</span></div>
        <div class="kpi-foot">按平仓样本重算 · 需 {{ stats?.min_health_sample ?? 10 }} 笔</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">注入上限</div>
        <div class="kpi-value">{{ stats?.max_injected ?? 8 }}</div>
        <div class="kpi-foot">实际注入 {{ injection?.report?.injected ?? injection?.count ?? 0 }} 条 · 自动复盘取最新 {{ stats?.auto_review_size ?? 10 }} 条（结构门槛 {{ stats?.min_structural_sample ?? 10 }} 笔）</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">分类分布</div>
        <div class="kpi-value" style="font-size: 13px; display: flex; gap: 5px; flex-wrap: wrap; margin-top: 8px">
          <span v-for="(v, k) in stats?.by_category || {}" :key="k" class="tag tag-dim">{{ CATEGORY_LABELS[String(k)] || k }} {{ v }}</span>
          <span v-if="!Object.keys(stats?.by_category || {}).length" class="muted">暂无</span>
        </div>
      </div>
    </div>

    <div v-if="report" class="panel">
      <div class="panel-hd">
        <span class="panel-title">自进化复盘报告</span>
        <div class="right">
          <span class="tag" :class="reportStatus.adminBadgeClass">{{ reportStatus.key || 'EMPTY' }}</span>
          <span class="tag tag-dim">{{ report.kind === 'global_review' ? '全局复盘' : '批量复盘' }}</span>
          <span class="muted">{{ timeStr(report.timestamp) }}</span>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 10px">
        <div class="kpi-grid">
          <div class="kpi">
            <div class="kpi-label">平仓样本</div>
            <div class="kpi-value">{{ report.total_trades ?? 0 }}</div>
            <div class="kpi-foot">胜率 {{ report.win_rate ?? 0 }}% · 盈亏比 {{ report.profit_factor ?? 0 }}</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">开仓证据覆盖</div>
            <div class="kpi-value">{{ report.evidence_coverage_pct ?? 0 }}%</div>
            <div class="kpi-foot">梯队因子可观测占比</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">离场机制确认</div>
            <div class="kpi-value">{{ report.exit_cause_coverage_pct ?? 0 }}%</div>
            <div class="kpi-foot">机制确认 / 全部平仓</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">心法规模</div>
            <div class="kpi-value">{{ report.core_lessons?.length ?? 0 }}</div>
            <div class="kpi-foot">本轮动作 {{ report.actions_taken?.length ?? 0 }} 条</div>
          </div>
        </div>
        <div v-if="report.llm_error" class="hint" style="color: var(--down)">LLM 失败：{{ report.llm_error }}</div>
        <div v-if="report.evidence_gap_reasons?.length" class="hint">
          <div class="label">证据缺口</div>
          <div v-for="gap in report.evidence_gap_reasons" :key="gap">• {{ gap }}</div>
        </div>
        <div v-if="report.insights?.length" class="stack" style="gap: 4px">
          <div class="label">诊断洞察</div>
          <div v-for="item in report.insights" :key="item" class="note" style="margin: 0">{{ item }}</div>
        </div>
        <div v-if="report.actions_taken?.length" class="stack" style="gap: 4px">
          <div class="label">行动项</div>
          <div v-for="(item, index) in report.actions_taken" :key="index" class="note" style="margin: 0">
            {{ item.title || item.action || item }}
          </div>
        </div>
        <div v-if="report.quality && report.quality.evidence_rows" class="hint">
          离场质量：样本 {{ report.quality.evidence_rows }} 行 · R 口径 {{ report.quality.r_rows }} 行
          <span v-if="report.quality.overall"> · 平均兑现率 {{ report.quality.overall.avg_efficiency_pct ?? '--' }}%</span>
          <span v-if="report.quality.insufficient?.length"> · {{ report.quality.insufficient.join('；') }}</span>
        </div>
        <div v-if="report.snapshot_audit" class="stack" style="gap: 6px">
          <div class="label">快照可观测性</div>
          <div class="grid g4" style="gap: 8px">
            <div class="note" style="margin: 0">
              <div class="hint">总笔数</div>
              <div class="kpi-value" style="font-size: 16px; margin-top: 2px">{{ report.snapshot_audit.total ?? 0 }}</div>
            </div>
            <div class="note" style="margin: 0">
              <div class="hint">完全可观测</div>
              <div class="kpi-value" style="font-size: 16px; margin-top: 2px">{{ report.snapshot_audit.DYNAMICS_OBSERVED ?? 0 }}</div>
            </div>
            <div class="note" style="margin: 0">
              <div class="hint">部分可观测</div>
              <div class="kpi-value" style="font-size: 16px; margin-top: 2px">{{ report.snapshot_audit.PARTIAL ?? 0 }}</div>
            </div>
            <div class="note" style="margin: 0">
              <div class="hint">仅价格</div>
              <div class="kpi-value" style="font-size: 16px; margin-top: 2px">{{ report.snapshot_audit.PRICE_ONLY ?? 0 }}</div>
            </div>
          </div>
          <div class="hint">
            无快照 {{ report.snapshot_audit.NONE ?? 0 }} ·
            开仓快照存在 {{ report.snapshot_audit.entry_snapshot_present ?? 0 }} ·
            离场机制确认 {{ report.snapshot_audit.exit_mechanism ?? 0 }} ·
            推断 {{ report.snapshot_audit.exit_inferred ?? 0 }} ·
            未标注 {{ report.snapshot_audit.exit_unlabeled ?? 0 }}
          </div>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">复盘模型参数与时间窗</span>
        <div class="right"><span class="tag tag-dim">{{ evoConfig.effective_model_id || 'auto' }}</span></div>
      </div>
      <div class="panel-body grid g2" style="gap: 12px">
        <div class="field">
          <span class="label">自进化模型</span>
          <select v-model="evoConfig.model_id" class="select">
            <option value="auto">auto · 跟随已启用的供应商</option>
            <option v-if="evoModelMissing" :value="evoConfig.model_id">
              {{ evoConfig.model_id }}（当前选择，未在模型接入中）
            </option>
            <option v-for="model in evoConfig.available_models || []" :key="model.id" :value="model.model">
              {{ model.name || model.model }} · {{ model.model }}{{ model.enabled ? '' : '（已停用）' }}
            </option>
          </select>
          <span class="hint">
            从「AI 供应商 → 模型接入」已添加的模型中选；保存后下次复盘生效，当前生效
            <b class="mono">{{ evoConfig.effective_model_id || 'auto' }}</b>。
          </span>
        </div>
        <div class="field">
          <span class="label">推理档位</span>
          <select v-model="evoConfig.reasoning_effort" class="select">
            <option value="low">low · 速度优先</option>
            <option value="medium">medium</option>
            <option value="high">high · 推荐</option>
            <option value="max">max · 最深入</option>
          </select>
        </div>
        <div class="field">
          <span class="label">思考超时（秒）</span>
          <input v-model.number="evoConfig.thinking_timeout" type="number" min="60" max="600" class="input mono" />
        </div>
        <div class="field">
          <span class="label">分析深度</span>
          <select v-model="evoConfig.analysis_depth" class="select">
            <option value="standard">standard · 常规复盘</option>
            <option value="deep">deep · 证据与离场归因</option>
          </select>
        </div>
        <div class="field">
          <span class="label">复盘开始时间</span>
          <input v-model="evoStartLocal" type="datetime-local" step="1" class="input mono" />
          <span class="hint">早于此时间的历史人工订单会被过滤；留空=不限制</span>
        </div>
        <div class="field" style="display: flex; align-items: flex-end; gap: 6px">
          <button class="btn btn-sm btn-primary" :disabled="configBusy" @click="saveEvolutionConfig">保存配置</button>
          <button class="btn btn-sm" :disabled="configBusy" @click="testEvolutionModel">测试模型</button>
          <span class="muted" style="font-size: 11px">{{ testModelText }}</span>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">当前注入 Prompt 的心法</span>
          <div class="right"><span class="tag tag-blue">{{ injection?.count ?? 0 }} 条生效</span></div>
        </div>
        <div class="panel-body">
          <pre v-if="injection?.text" class="code">{{ injection.text }}</pre>
          <div v-else class="empty">暂无可注入心法 · 完成交易复盘后会自动沉淀</div>
          <div class="hint" style="margin-top: 8px">
            生效 {{ injection?.report?.active ?? 0 }} 条 → 实际注入 {{ injection?.report?.injected ?? 0 }} 条（上限 {{ injection?.report?.limit ?? 0 }}），
            未注入 {{ injection?.report?.not_injected?.length ?? 0 }} 条、未经证据重算 {{ injection?.report?.unscored ?? 0 }} 条。
            决策时注入的心法 ID 会随成交落库，供效果对照与命中率回写使用。
          </div>
        </div>
      </div>

      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">复盘动作</span>
          <div class="right" style="gap: 6px; flex-wrap: wrap">
            <button class="btn btn-sm btn-primary" :disabled="busy" @click="batchReview(false)">批量复盘</button>
            <button class="btn btn-sm" :disabled="busy" @click="batchReview(true)">强制复盘</button>
            <button class="btn btn-sm" :disabled="busy" @click="healthRefresh">重算健康分</button>
            <button class="btn btn-sm" :disabled="busy" @click="globalReview">全局复盘</button>
          </div>
        </div>
        <div class="hint" style="padding: 8px 12px 0">
          攒够批量样本才调模型；证据不足或模型判定 NO_CHANGE 时只记录台账事实、不写心法。
        </div>
        <div class="panel-body flush table-scroll" style="max-height: 250px">
          <table class="table">
            <thead><tr><th>时间</th><th>标的</th><th>盈亏</th><th>出场</th><th>复盘</th><th></th></tr></thead>
            <tbody>
              <tr v-for="t in trades" :key="t.id">
                <td class="mono muted">{{ timeStr(t.closed_at, false) }}</td>
                <td>{{ t.symbol }}</td>
                <td class="mono" :class="t.pnl >= 0 ? 'up' : 'down'">{{ usdt(t.pnl, 5) }}</td>
                <td class="muted">{{ EXIT_LABELS[t.exit_reason] || t.exit_reason }}</td>
                <td><span class="tag" :class="t.reviewed ? 'tag-long' : 'tag-dim'">{{ t.reviewed ? '已复盘' : '待复盘' }}</span></td>
                <td class="right"><button class="btn btn-xs" :disabled="busy" @click="reviewTrade(t)">复盘</button></td>
              </tr>
              <tr v-if="!trades.length"><td colspan="6" class="empty">还没有闭环交易</td></tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">心法效果对照（观察性）</span>
        <div class="right">
          <span class="tag" :class="effect?.sample_ok ? 'tag-long' : 'tag-warn'">{{ effect?.verdict || '读取中…' }}</span>
          <button class="btn btn-xs" @click="load">刷新</button>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 10px">
        <div class="kpi-grid">
          <div class="kpi">
            <div class="kpi-label">采用组（AI + 心法）</div>
            <div class="kpi-value">{{ effect?.injected?.trades ?? 0 }} <span class="muted" style="font-size: 12px">笔</span></div>
            <div class="kpi-foot">胜率 {{ effect?.injected?.win_rate ?? 0 }}% · 均盈亏 {{ (effect?.injected?.avg_pnl ?? 0).toFixed(4) }}</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">对照组（AI 无注入）</div>
            <div class="kpi-value">{{ effect?.control?.trades ?? 0 }} <span class="muted" style="font-size: 12px">笔</span></div>
            <div class="kpi-foot">胜率 {{ effect?.control?.win_rate ?? 0 }}% · 均盈亏 {{ (effect?.control?.avg_pnl ?? 0).toFixed(4) }}</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">胜率差（采用 − 对照）</div>
            <div class="kpi-value mono" :class="(effect?.delta_win_rate_pct ?? 0) >= 0 ? 'up' : 'down'">
              {{ (effect?.delta_win_rate_pct ?? 0) > 0 ? '+' : '' }}{{ effect?.delta_win_rate_pct ?? 0 }}%
            </div>
            <div class="kpi-foot">需两组各 ≥ {{ effect?.min_sample ?? 10 }} 笔才给结论</div>
          </div>
          <div class="kpi">
            <div class="kpi-label">单笔均值差</div>
            <div class="kpi-value mono" :class="(effect?.delta_avg_pnl ?? 0) >= 0 ? 'up' : 'down'">
              {{ (effect?.delta_avg_pnl ?? 0).toFixed(4) }}
            </div>
            <div class="kpi-foot">未走 AI {{ effect?.ai_off?.trades ?? 0 }} 笔 · 旧数据 {{ effect?.legacy?.trades ?? 0 }} 笔</div>
          </div>
        </div>

        <div class="muted" style="font-size: 11px; line-height: 1.7">{{ effect?.note || '' }}</div>

        <table v-if="perMantra.length" class="table">
          <thead>
            <tr><th>心法 ID</th><th>命中笔数</th><th>胜率</th><th>累计盈亏</th><th>均盈亏</th><th>盈亏比</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in perMantra" :key="row.id">
              <td class="mono">#{{ row.id }}</td>
              <td class="mono">{{ row.trades }}</td>
              <td class="mono">{{ row.win_rate }}%</td>
              <td class="mono" :class="row.pnl >= 0 ? 'up' : 'down'">{{ row.pnl.toFixed(4) }}</td>
              <td class="mono">{{ row.avg_pnl.toFixed(4) }}</td>
              <td class="mono muted">{{ row.profit_factor }}</td>
            </tr>
          </tbody>
        </table>
        <div v-else class="empty" style="padding: 18px">还没有带注入快照的成交；新成交完成后这里会按心法逐条统计。</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">分析心法库</span>
        <div class="right">
          <select v-model="category" class="select" style="width: 120px; padding: 4px 8px">
            <option value="">全部分类</option>
            <option v-for="(label, key) in CATEGORY_LABELS" :key="key" :value="key">{{ label }}</option>
          </select>
          <button class="btn btn-sm" :disabled="deduping" @click="dedupe">
            {{ deduping ? '合并中…' : '合并重复' }}
          </button>
          <button class="btn btn-sm btn-primary" @click="openCreate">+ 手工新增</button>
        </div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 560px">
        <table class="table mantra-table">
          <thead>
            <tr><th>标题 / 规则</th><th>分类</th><th>置信</th><th>健康</th><th>命中/胜负</th><th>版本</th><th>来源</th><th>状态</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="m in filtered" :key="m.id">
              <td style="white-space: normal; max-width: 460px">
                <div style="font-weight: 600; font-size: 12px">{{ m.title }}</div>
                <div class="muted" style="font-size: 11px; line-height: 1.6; margin-top: 2px">{{ m.rule }}</div>
              </td>
              <td><span class="tag tag-dim">{{ CATEGORY_LABELS[m.category] || m.category }}</span></td>
              <td class="mono">{{ (m.confidence * 100).toFixed(0) }}%</td>
              <td>
                <div class="row" style="gap: 6px">
                  <div class="bar-track" style="width: 46px"><div class="bar-fill" :style="{ width: Math.round(m.health * 100) + '%' }" /></div>
                  <span class="mono muted" style="font-size: 10.5px">{{ (m.health * 100).toFixed(0) }}</span>
                </div>
              </td>
              <td class="mono muted">{{ m.hits }} / {{ m.wins }}-{{ m.losses }}</td>
              <td class="mono">v{{ m.version }}</td>
              <td class="muted">{{ m.source === 'manual' ? '手工' : m.source === 'global_review' ? '全局' : '复盘' }}</td>
              <td>
                <span v-if="m.superseded_by" class="tag tag-warn">被 v{{ m.version + 1 }} 替代</span>
                <span v-else-if="m.expired" class="tag tag-warn">已过期</span>
                <span v-else class="tag" :class="m.enabled ? 'tag-long' : 'tag-dim'">{{ m.enabled ? '生效' : '停用' }}</span>
              </td>
              <td>
                <div class="row" style="gap: 4px">
                  <button class="btn btn-xs" @click="toggle(m)">{{ m.enabled ? '停用' : '启用' }}</button>
                  <button class="btn btn-xs" @click="openEdit(m)">编辑</button>
                  <button class="btn btn-xs btn-danger" @click="remove(m)">删</button>
                </div>
              </td>
            </tr>
            <tr v-if="!filtered.length"><td colspan="9" class="empty">心法库为空 · 平仓后系统会自动复盘生成，也可手工新增</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">进化执行记录</span>
        <div class="right"><span class="tag tag-dim">{{ runs.length }} 次</span></div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 320px">
        <table class="table">
          <thead><tr><th>时间</th><th>类型</th><th>输入</th><th>新增</th><th>替代</th><th>结论</th></tr></thead>
          <tbody>
            <tr v-for="r in runs" :key="r.id">
              <td class="mono muted">{{ timeStr(r.ts) }}</td>
              <td><span class="tag" :class="r.kind === 'global_review' ? 'tag-blue' : r.kind === 'batch_review' ? 'tag-long' : 'tag-dim'">{{ r.kind === 'global_review' ? '全局复盘' : r.kind === 'batch_review' ? '批量复盘' : '逐笔复盘' }}</span></td>
              <td class="mono">{{ r.input_count }}</td>
              <td class="mono up">{{ r.produced }}</td>
              <td class="mono warn">{{ r.replaced }}</td>
              <td class="muted" style="white-space: normal; max-width: 520px">{{ r.summary }}</td>
            </tr>
            <tr v-if="!runs.length"><td colspan="6" class="empty">暂无记录</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <Modal v-if="showForm" :title="editing ? '编辑心法' : '新增心法'" @close="showForm = false">
      <div class="stack">
        <div class="field"><span class="label">标题</span><input v-model="form.title" class="input" placeholder="例如: 量能萎缩时禁止追多" /></div>
        <div class="field">
          <span class="label">规则 (需含触发条件)</span>
          <textarea v-model="form.rule" class="input" rows="4" placeholder="当 1 分钟量比 < 0.85 且 ATR 占比 < 0.2% 时，即使信号分达标也不开仓。" />
        </div>
        <div class="grid g2" style="gap: 12px">
          <div class="field">
            <span class="label">分类</span>
            <select v-model="form.category" class="select">
              <option v-for="(label, key) in CATEGORY_LABELS" :key="key" :value="key">{{ label }}</option>
            </select>
          </div>
          <div class="field"><span class="label">置信度</span><input v-model.number="form.confidence" type="number" step="0.05" min="0" max="1" class="input mono" /></div>
        </div>
        <div class="hint">手工录入豁免样本量门槛，但仍受宪法门禁：抬升杠杆 / 放宽止损 / 下调风控阈值 / 硬编码绝对金额 / 引用不可观测因子一律拒收。</div>
      </div>
      <template #footer>
        <button class="btn" @click="showForm = false">取消</button>
        <button class="btn btn-primary" @click="save">保存</button>
</template>

<style scoped>
.mantra-table {
  min-width: 1080px;
}
</style>
    </Modal>

    <Modal v-if="reviewResult" :title="reviewResult.title || '全局复盘结果'" wide @close="reviewResult = null">
      <div class="stack">
        <div class="row">
          <span class="tag" :class="reviewResult.ok ? 'tag-long' : 'tag-short'">{{ reviewResult.ok ? '完成' : '失败' }}</span>
          <span v-if="reviewResult.change_status" class="tag" :class="reviewResult.change_status === 'NO_CHANGE' ? 'tag-dim' : 'tag-blue'">
            {{ reviewResult.change_status }}
          </span>
          <span v-if="reviewResult.sample_size" class="tag tag-dim">{{ reviewResult.sample_size }} 笔样本</span>
          <span class="muted" style="font-size: 11px">{{ reviewResult.used_ai ? 'AI 参与' : '台账事实兜底' }} · {{ reviewResult.error }}</span>
        </div>
        <div v-if="reviewResult.insights?.length" class="stack" style="gap: 4px">
          <div class="label">台账事实（不写心法）</div>
          <div v-for="d in reviewResult.insights" :key="d" class="note" style="margin: 0">{{ d }}</div>
        </div>
        <div v-if="reviewResult.diagnosis?.length" class="stack" style="gap: 4px">
          <div class="label">识别到的不足</div>
          <div v-for="d in reviewResult.diagnosis" :key="d" class="note" style="margin: 0">{{ d }}</div>
        </div>
        <div v-if="reviewResult.applied?.length" class="stack" style="gap: 4px">
          <div class="label">产出心法</div>
          <div v-for="(a, i) in reviewResult.applied" :key="i" class="row" style="font-size: 11.5px">
            <span class="tag tag-dim">{{ a.action }}</span>
            <span>{{ a.title }}</span>
            <span class="muted">{{ a.reason }}</span>
          </div>
        </div>
        <div v-if="reviewResult.retired?.length" class="stack" style="gap: 4px">
          <div class="label">淘汰</div>
          <div v-for="r in reviewResult.retired" :key="r" class="row" style="font-size: 11.5px"><span class="tag tag-warn">retire</span>{{ r }}</div>
        </div>
        <div v-if="reviewResult.stats" class="code">{{ JSON.stringify(reviewResult.stats, null, 2) }}</div>
      </div>
    </Modal>
  </div>
</template>
