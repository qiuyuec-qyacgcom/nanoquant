<script setup lang="ts">
/**
 * 运行模型面板
 * ---------------------------------------------------------------
 * 交易链路里两类模型分开管理：
 * - 信号生成：版本化信号模型，按 ACTIVE 版本运行；
 * - AI 复核 / 风险判断 / 执行优化：直接选择已接入的 AI 模型；
 *   未指定时按各自策略回退，主模型选择仍保留在参数配置原位。
 * 自进化不在交易链路内，其模型选择在「自进化心法 → 复盘模型参数」。
 */
import { computed, onMounted, reactive, ref } from 'vue'
import { useRouter } from 'vue-router'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { useAppStore } from '../stores/app'
import type { AiProvider } from '../types'
import { timeStr } from '../utils/format'

interface ModelMetrics {
  last_evaluate_at?: number
  last_latency_ms?: number
  last_signal_count?: number
  last_available?: boolean
  last_reason?: string
  lifetime_evaluations?: number
  lifetime_failures?: number
}

interface ModelVersion {
  id: number
  model_name: string
  role?: string
  version: string
  status: string
  activated_at: number | null
  is_active: boolean
  is_previous: boolean
  metrics?: ModelMetrics | null
  parameters?: Record<string, number>
}

interface RoleStatus {
  role: string
  model_name: string
  active: ModelVersion | null
  previous_version_id: number | null
  models_root?: string
}

interface AiRoleMeta {
  value: string
  label: string
  ico: string
  desc: string
  autoLabel: string
  fallback: string
}

const SIGNAL_ROLE = {
  value: 'signal_generation',
  label: '信号生成',
  ico: '◈',
  desc: '每轮扫描产出方向、评分与结构化信号',
  fallback: '未激活时引擎没有信号输入，按 fail-closed 不开仓',
}

const AI_ROLES: AiRoleMeta[] = [
  {
    value: 'ai_review',
    label: 'AI 复核',
    ico: '◎',
    desc: '复核量化候选，可同意、否决或降仓',
    autoLabel: 'auto · 跟随主模型',
    fallback: '未指定或调用失败时回退主模型 / 内置复核，不阻塞下单',
  },
  {
    value: 'risk_judgement',
    label: '风险判断',
    ico: '◇',
    desc: '入场前独立判断风险，可批准、拒绝或缩量',
    autoLabel: 'auto · 使用内置风控',
    fallback: '未指定或调用失败时回退内置风控，不能绕过本地硬风控',
  },
  {
    value: 'execution_optimization',
    label: '执行优化',
    ico: '▥',
    desc: '决定市价、限价、等待或拆单',
    autoLabel: 'auto · 使用 RL / 默认执行',
    fallback: '未指定或调用失败时回退 RL / 默认执行，不改方向与仓位',
  },
]

const app = useAppStore()
const router = useRouter()
const providers = ref<AiProvider[]>([])
const activeModelId = ref(0)
const activeProviderId = ref(0)
const signalStatus = ref<RoleStatus | null>(null)
const roleSelections = reactive<Record<string, number>>({
  ai_review: 0,
  risk_judgement: 0,
  execution_optimization: 0,
})
const roleSaving = ref('')

const allModels = computed(() =>
  providers.value.flatMap((provider) =>
    (provider.models || []).map((model) => ({
      ...model,
      providerName: provider.name,
      protocol: provider.protocol,
      baseUrl: provider.base_url,
      providerEnabled: provider.enabled,
    })),
  ),
)

/** 主模型：优先参数配置里显式选择的 model_id，再回退当前供应商的默认模型。 */
const primaryModel = computed(() => {
  const configured = Number(app.settings.ai?.model_id || 0)
  if (configured) {
    const matched = allModels.value.find((model) => model.id === configured)
    if (matched) return matched
  }
  const providerId = Number(app.settings.ai?.provider_id || activeProviderId.value || 0)
  const providerModels = providerId
    ? allModels.value.filter((model) => model.provider_id === providerId)
    : []
  return (
    providerModels.find((model) => model.id === activeModelId.value) ||
    providerModels[0] ||
    allModels.value.find((model) => model.id === activeModelId.value) ||
    allModels.value[0] ||
    null
  )
})

const signalActive = computed(() => signalStatus.value?.active || null)
const signalVersion = computed(() => signalActive.value?.version || '未激活')
const configuredRoleCount = computed(
  () => AI_ROLES.filter((role) => Number(roleSelections[role.value] || 0) > 0).length,
)

function modelById(id: number) {
  return allModels.value.find((model) => model.id === Number(id || 0)) || null
}

function roleEffective(role: AiRoleMeta): string {
  const selected = Number(roleSelections[role.value] || 0)
  if (selected > 0) {
    const model = modelById(selected)
    return model ? `${model.model} · ${model.providerName}` : '已选模型不存在，保存前请重选'
  }
  if (role.value === 'ai_review') return `主模型 ${primaryModel.value?.model || '未选择'}`
  if (role.value === 'risk_judgement') return '内置风控闸门'
  return 'RL / 默认执行'
}

function metricValue(version: ModelVersion | null, key: keyof ModelMetrics): number {
  return Number(version?.metrics?.[key] || 0)
}

function openSignalVersions() {
  router.push('/admin/ai/signal-model?role=signal_generation')
}

async function load() {
  const [providerResult, roleModelsResult, signalResult] = await Promise.allSettled([
    http.get('/ai/providers'),
    http.get('/ai/role-models'),
    http.get('/signal-model/status?role=signal_generation'),
  ])
  if (providerResult.status === 'fulfilled') {
    providers.value = providerResult.value.items || []
    activeModelId.value = Number(providerResult.value.active?.model_id || 0)
    activeProviderId.value = Number(providerResult.value.active?.provider_id || 0)
  }
  if (roleModelsResult.status === 'fulfilled') {
    const items = roleModelsResult.value.items || []
    for (const role of AI_ROLES) {
      const row = items.find((item: any) => item.role === role.value)
      roleSelections[role.value] = Number(row?.model_id || 0)
    }
  }
  if (signalResult.status === 'fulfilled') {
    signalStatus.value = signalResult.value
  } else {
    signalStatus.value = null
  }
  if (!Object.keys(app.settings).length) await app.loadSettings()
}

async function saveRoleModel(role: AiRoleMeta) {
  roleSaving.value = role.value
  try {
    const res = await http.put(`/ai/role-models/${role.value}`, {
      model_id: Number(roleSelections[role.value] || 0),
    })
    roleSelections[role.value] = Number(res.item?.model_id || 0)
    app.notify(
      res.item
        ? `${role.label}已指定 ${res.item.model}`
        : `${role.label}已恢复自动回退`,
      'ok',
    )
  } catch (error: any) {
    app.notify(error?.message || `${role.label}模型保存失败`, 'error')
  } finally {
    roleSaving.value = ''
  }
}

onMounted(async () => {
  if (!Object.keys(app.settings).length) await app.loadSettings()
  await load()
})

useSilentRefresh(load, 30_000)
</script>

<template>
  <div class="stack runtime-page">
    <div class="panel runtime-hero">
      <div class="panel-body runtime-hero-body">
        <div class="runtime-hero-copy">
          <div class="row" style="gap: 8px">
            <span class="panel-title" style="font-size: 15px">运行模型</span>
            <span class="tag tag-dim">交易链路</span>
            <span class="tag" :class="signalActive ? 'tag-long' : 'tag-warn'">
              信号模型 {{ signalVersion }}
            </span>
          </div>
          <div class="hint" style="margin-top: 6px; line-height: 1.7">
            信号生成使用版本化模型；AI 复核、风险判断、执行优化直接选择已接入的 AI 模型，
            未指定时按各自策略回退。主模型选择仍在「参数配置 → AI 复核」，自进化模型在「自进化心法」。
          </div>
        </div>
        <div class="runtime-flow" aria-label="模型调用链">
          <span class="runtime-flow-node">信号生成</span>
          <span class="runtime-flow-arrow">→</span>
          <span class="runtime-flow-node">风险判断</span>
          <span class="runtime-flow-arrow">→</span>
          <span class="runtime-flow-node">AI 复核</span>
          <span class="runtime-flow-arrow">→</span>
          <span class="runtime-flow-node">执行优化</span>
        </div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">主模型 · AI 复核</div>
        <div class="kpi-value runtime-kpi-model">{{ primaryModel?.model || '未选择' }}</div>
        <div class="kpi-foot">
          {{ primaryModel?.providerName || '尚未接入模型' }} · 位置固定在参数配置-AI 复核
        </div>
      </div>
      <div class="kpi">
        <div class="kpi-label">信号生成模型</div>
        <div class="kpi-value runtime-kpi-model">{{ signalVersion }}</div>
        <div class="kpi-foot">{{ signalActive?.model_name || '等待激活' }} · 无信号即不开仓</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">AI 职责模型</div>
        <div class="kpi-value">{{ configuredRoleCount }} <span class="muted" style="font-size: 14px">/ {{ AI_ROLES.length }}</span></div>
        <div class="kpi-foot">已指定模型的职责数；其余职责自动回退</div>
      </div>
    </div>

    <div class="runtime-grid">
      <div class="panel runtime-card span2">
        <div class="panel-hd">
          <span class="panel-title">主模型 · AI 复核</span>
          <div class="right">
            <span class="tag" :class="app.settings.ai?.enabled !== false ? 'tag-long' : 'tag-dim'">
              {{ app.settings.ai?.enabled !== false ? 'AI 复核已开启' : 'AI 复核已关闭' }}
            </span>
          </div>
        </div>
        <div class="panel-body runtime-primary-body">
          <div class="runtime-primary-model">
            <div class="runtime-model-name">{{ primaryModel?.model || '未选择模型' }}</div>
            <div class="runtime-model-sub">
              {{ primaryModel?.providerName || '—' }}
              <template v-if="primaryModel"> · {{ primaryModel.protocol }} · {{ primaryModel.baseUrl }}</template>
            </div>
          </div>
          <div class="runtime-kv">
            <div class="metric"><span>最低置信度</span><span class="mono">{{ app.settings.ai?.min_confidence ?? '—' }}</span></div>
            <div class="metric"><span>高分免复核</span><span class="mono">{{ app.settings.ai?.high_score_threshold ?? '—' }}</span></div>
            <div class="metric"><span>低分直接拒绝</span><span class="mono">{{ app.settings.ai?.low_score_threshold ?? '—' }}</span></div>
            <div class="metric"><span>提示词档位</span><span class="mono">{{ app.settings.ai?.prompt_profile || '—' }}</span></div>
          </div>
          <div class="note" style="margin: 0">
            主模型及其字段位置保持不变：选择仍在
            <router-link to="/admin/settings/params?group=ai&key=provider_id">参数配置 → AI 复核 → 当前模型</router-link>。
            模型的新增、探测与编辑统一在
            <router-link to="/admin/ai/models">AI 供应商 → 模型接入</router-link>。
          </div>
        </div>
      </div>

      <div class="panel runtime-card">
        <div class="panel-hd">
          <span class="panel-title">{{ SIGNAL_ROLE.ico }} {{ SIGNAL_ROLE.label }}</span>
          <div class="right">
            <span v-if="signalActive" class="tag tag-long">ACTIVE {{ signalActive.version }}</span>
            <span v-else class="tag tag-warn">未激活</span>
          </div>
        </div>
        <div class="panel-body stack runtime-role-body">
          <div>
            <div class="runtime-model-name">{{ signalActive?.model_name || '—' }}</div>
            <div class="runtime-model-sub">{{ signalActive ? signalActive.version : '等待激活版本' }}</div>
          </div>
          <div class="hint">{{ SIGNAL_ROLE.desc }}</div>
          <div v-if="signalActive" class="runtime-kv">
            <div class="metric"><span>激活时间</span><span class="mono">{{ timeStr(signalActive.activated_at || 0, false) }}</span></div>
            <div class="metric"><span>评估 / 失败</span><span class="mono">{{ metricValue(signalActive, 'lifetime_evaluations') }} / {{ metricValue(signalActive, 'lifetime_failures') }}</span></div>
            <div class="metric"><span>最近延迟</span><span class="mono">{{ metricValue(signalActive, 'last_latency_ms') ? metricValue(signalActive, 'last_latency_ms') + 'ms' : '—' }}</span></div>
            <div class="metric"><span>最近信号</span><span class="mono">{{ metricValue(signalActive, 'last_signal_count') }}</span></div>
          </div>
          <div v-else class="note" style="margin: 0">{{ SIGNAL_ROLE.fallback }}</div>
          <div v-if="signalActive?.metrics?.last_available === false" class="hint" style="color: var(--warn)">
            最近失败：{{ signalActive?.metrics?.last_reason || '未知原因' }}
          </div>
          <div class="row" style="gap: 8px; margin-top: auto; flex-wrap: wrap">
            <button class="btn btn-sm" @click="openSignalVersions">管理版本</button>
            <span class="hint">上传、构建、激活与回滚在信号模型页</span>
          </div>
        </div>
      </div>

      <div v-for="role in AI_ROLES" :key="role.value" class="panel runtime-card">
        <div class="panel-hd">
          <span class="panel-title">{{ role.ico }} {{ role.label }}</span>
          <div class="right">
            <span class="tag" :class="roleSelections[role.value] ? 'tag-long' : 'tag-dim'">
              {{ roleSelections[role.value] ? 'AI 模型' : '自动回退' }}
            </span>
          </div>
        </div>
        <div class="panel-body stack runtime-role-body">
          <div class="hint">{{ role.desc }}</div>
          <select v-model.number="roleSelections[role.value]" class="input runtime-role-select">
            <option :value="0">{{ role.autoLabel }}</option>
            <option v-for="model in allModels" :key="model.id" :value="model.id">
              {{ model.model }} · {{ model.providerName }}{{ model.providerEnabled ? '' : '（供应商未启用）' }}
            </option>
          </select>
          <div class="row" style="gap: 8px; flex-wrap: wrap">
            <button class="btn btn-sm btn-primary" :disabled="roleSaving === role.value" @click="saveRoleModel(role)">
              {{ roleSaving === role.value ? '保存中…' : '保存模型' }}
            </button>
            <span class="hint">{{ role.fallback }}</span>
          </div>
          <div class="note" style="margin: 0">
            当前使用：<b class="mono">{{ roleEffective(role) }}</b>
          </div>
        </div>
      </div>
    </div>

    <div class="note">
      <b>职责边界：</b>AI 复核只能同意 / 否决 / 降仓；风险判断只能批准 / 拒绝 / 缩量；
      执行优化只能选择市价 / 限价 / 等待 / 拆单。三者都不能改写全局杠杆、单仓保证金、
      最大持仓、日亏熔断与止损止盈；调用失败时按各卡片的回退策略继续。
      需要新增模型请到 <router-link to="/admin/ai/models">AI 供应商 → 模型接入</router-link>。
    </div>
  </div>
</template>

<style scoped>
.runtime-page {
  gap: 14px;
}
.runtime-hero-body {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 18px;
}
.runtime-hero-copy {
  flex: 1;
  min-width: 280px;
}
.runtime-flow {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--panel-2);
}
.runtime-flow-node {
  padding: 4px 9px;
  border-radius: 7px;
  border: 1px solid var(--line);
  color: var(--text-dim);
  font-size: 11px;
  white-space: nowrap;
}
.runtime-flow-arrow {
  color: var(--muted);
  font-size: 10px;
}
.runtime-kpi-model {
  font-size: 17px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.runtime-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px;
  align-items: stretch;
}
.runtime-card {
  min-width: 0;
  display: flex;
  flex-direction: column;
}
.runtime-card.span2 {
  grid-column: span 2;
}
.runtime-role-body {
  flex: 1;
}
.runtime-model-name {
  font-family: var(--mono);
  font-size: 17px;
  font-weight: 600;
  color: var(--text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.runtime-model-sub {
  margin-top: 3px;
  font-size: 10.5px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.runtime-primary-body {
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.runtime-primary-model {
  padding: 12px;
  border: 1px solid var(--line-soft);
  border-radius: 10px;
  background: color-mix(in srgb, var(--panel-2) 55%, transparent);
}
.runtime-kv {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 8px 14px;
}
.runtime-role-select {
  width: 100%;
}
@media (max-width: 1000px) {
  .runtime-grid {
    grid-template-columns: minmax(0, 1fr);
  }
  .runtime-card.span2 {
    grid-column: auto;
  }
}
@media (max-width: 560px) {
  .runtime-kv {
    grid-template-columns: minmax(0, 1fr);
  }
}
</style>