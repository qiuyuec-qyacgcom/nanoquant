<script setup lang="ts">
/**
 * 运行模型面板
 * ---------------------------------------------------------------
 * 集中回答「交易链路现在到底用的哪些模型」：
 * - 主模型（AI 复核）仍在参数配置原位，这里只读展示；
 * - 信号生成 / AI 复核 / 风险判断 / 执行优化按职责展示 ACTIVE 版本；
 * - 自进化模型的选择从参数配置迁到这里（后端仍存 evolution.model_id）。
 * 模型接入与探测仍统一走「AI 供应商 → 模型接入」，这里不重复添加模型。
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

interface RoleMeta {
  value: string
  label: string
  ico: string
  desc: string
  fallback: string
}

const ROLES: RoleMeta[] = [
  {
    value: 'signal_generation',
    label: '信号生成',
    ico: '◈',
    desc: '每轮扫描产出方向、评分与结构化信号',
    fallback: '未激活时引擎没有信号输入，按 fail-closed 不开仓',
  },
  {
    value: 'ai_review',
    label: 'AI 复核',
    ico: '◎',
    desc: '复核量化候选，可同意、否决或降仓',
    fallback: '未激活时回退供应商 LLM 复核（主模型）',
  },
  {
    value: 'risk_judgement',
    label: '风险判断',
    ico: '◇',
    desc: '入场前独立判断风险，可批准、拒绝或缩量',
    fallback: '未激活时回退内置风控闸门',
  },
  {
    value: 'execution_optimization',
    label: '执行优化',
    ico: '▥',
    desc: '决定市价、限价、等待或拆单',
    fallback: '未激活时回退 RL / 默认执行逻辑',
  },
]

const app = useAppStore()
const router = useRouter()
const providers = ref<AiProvider[]>([])
const activeModelId = ref(0)
const roleStatuses = reactive<Record<string, RoleStatus | null>>({
  signal_generation: null,
  ai_review: null,
  risk_judgement: null,
  execution_optimization: null,
})
const evo = ref<any>(null)
const evoModel = ref('auto')
const loading = ref(true)
const error = ref('')
const notice = ref('')
const busy = ref('')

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

/** 主模型：优先参数配置里显式选择的 model_id，回退后端 active 模型。 */
const primaryModel = computed(() => {
  const configured = Number(app.settings.ai?.model_id || 0)
  if (configured) {
    const matched = allModels.value.find((model) => model.id === configured)
    if (matched) return matched
  }
  return allModels.value.find((model) => model.id === activeModelId.value) || allModels.value[0] || null
})

const activeRoleCount = computed(
  () => ROLES.filter((role) => Boolean(roleStatuses[role.value]?.active)).length,
)

const signalVersion = computed(() => roleStatuses.signal_generation?.active?.version || '未激活')

const evoChoices = computed(() => evo.value?.available_models || [])
const evoEffective = computed(() => evo.value?.effective_model_id || 'auto')

function roleStatus(role: string): RoleStatus | null {
  return roleStatuses[role] || null
}

function roleActive(role: string): ModelVersion | null {
  return roleStatuses[role]?.active || null
}

function metricValue(version: ModelVersion | null, key: keyof ModelMetrics): number {
  return Number(version?.metrics?.[key] || 0)
}

function openRole(role: string) {
  router.push(`/admin/ai/signal-model?role=${role}`)
}

async function load() {
  const [providerResult, evoResult, ...roleResults] = await Promise.allSettled([
    http.get('/ai/providers'),
    http.get('/evolution/config'),
    ...ROLES.map((role) => http.get(`/signal-model/status?role=${role.value}`)),
  ])
  if (providerResult.status === 'fulfilled') {
    providers.value = providerResult.value.items || []
    activeModelId.value = Number(providerResult.value.active?.model_id || 0)
  }
  if (evoResult.status === 'fulfilled') {
    evo.value = evoResult.value
    evoModel.value = String(evoResult.value.model_id || 'auto')
  }
  roleResults.forEach((result, index) => {
    const role = ROLES[index]?.value
    if (!role) return
    if (result.status === 'fulfilled') {
      roleStatuses[role] = result.value
    } else {
      roleStatuses[role] = null
    }
  })
  error.value = ''
  if (!Object.keys(app.settings).length) await app.loadSettings()
  loading.value = false
}

async function saveEvolutionModel() {
  busy.value = 'evo'
  notice.value = ''
  try {
    const res = await http.put('/evolution/config', { model_id: evoModel.value })
    evo.value = { ...evo.value, ...res }
    evoModel.value = String(res.model_id || evoModel.value)
    await app.loadSettings()
    notice.value = `自进化模型已保存：${res.effective_model_id || evoModel.value}`
    app.notify('自进化模型已保存，下次复盘生效', 'ok')
  } catch (err: any) {
    error.value = err?.message || '保存自进化模型失败'
  } finally {
    busy.value = ''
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
            <span class="tag" :class="activeRoleCount ? 'tag-long' : 'tag-warn'">
              职责模型 {{ activeRoleCount }} / {{ ROLES.length }}
            </span>
          </div>
          <div class="hint" style="margin-top: 6px; line-height: 1.7">
            模型以独立进程运行；每个职责只允许一个 ACTIVE 版本，失败会自动回滚上一版本。
            主模型选择保持不变，仍在「参数配置 → AI 复核」；其余模型选择与版本状态集中在这里。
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
        <div class="kpi-label">职责模型 ACTIVE</div>
        <div class="kpi-value">{{ activeRoleCount }} <span class="muted" style="font-size: 14px">/ {{ ROLES.length }}</span></div>
        <div class="kpi-foot">缺失职责按各自回退策略执行，不阻塞交易链路</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">信号生成模型</div>
        <div class="kpi-value runtime-kpi-model">{{ signalVersion }}</div>
        <div class="kpi-foot">{{ roleStatus('signal_generation')?.active?.model_name || 'nq-qxqy' }} · 无信号即不开仓</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">自进化生效模型</div>
        <div class="kpi-value runtime-kpi-model">{{ evoEffective }}</div>
        <div class="kpi-foot">选择入口已从参数配置迁到本页</div>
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

      <div class="panel runtime-card span2">
        <div class="panel-hd">
          <span class="panel-title">自进化模型</span>
          <div class="right">
            <span class="tag tag-dim">下次复盘生效</span>
          </div>
        </div>
        <div class="panel-body stack" style="gap: 10px">
          <div class="runtime-evo-row">
            <select v-model="evoModel" class="input">
              <option value="auto">auto · 跟随已启用的供应商</option>
              <option v-for="model in evoChoices" :key="model.id" :value="model.model">
                {{ model.name || model.model }} · {{ model.model }}{{ model.enabled ? '' : '（已停用）' }}
              </option>
            </select>
            <button class="btn btn-sm btn-primary" :disabled="busy === 'evo'" @click="saveEvolutionModel">
              {{ busy === 'evo' ? '保存中…' : '保存模型' }}
            </button>
            <router-link to="/admin/ai/evolution" class="btn btn-sm">自进化面板</router-link>
          </div>
          <div class="hint">
            自进化负责平仓复盘与心法沉淀，不影响实时开仓；当前生效模型
            <b class="mono">{{ evoEffective }}</b>。推理强度、思考超时与分析深度仍在
            <router-link to="/admin/settings/params?group=evolution">参数配置 → 自进化</router-link>。
          </div>
          <div v-if="notice" class="hint" style="color: var(--up)">{{ notice }}</div>
          <div v-if="error" class="hint" style="color: var(--warn)">{{ error }}</div>
        </div>
      </div>

      <div v-for="role in ROLES" :key="role.value" class="panel runtime-card">
        <div class="panel-hd">
          <span class="panel-title">{{ role.ico }} {{ role.label }}</span>
          <div class="right">
            <span v-if="roleActive(role.value)" class="tag tag-long">ACTIVE {{ roleActive(role.value)?.version }}</span>
            <span v-else class="tag tag-warn">未激活</span>
          </div>
        </div>
        <div class="panel-body stack runtime-role-body">
          <div>
            <div class="runtime-model-name">{{ roleActive(role.value)?.model_name || roleStatus(role.value)?.model_name || '—' }}</div>
            <div class="runtime-model-sub">
              {{ roleActive(role.value) ? roleActive(role.value)?.version : '等待激活版本' }}
              <template v-if="roleStatus(role.value)?.previous_version_id">
                · 上一版本 #{{ roleStatus(role.value)?.previous_version_id }}
              </template>
            </div>
          </div>
          <div class="hint">{{ role.desc }}</div>
          <div v-if="roleActive(role.value)" class="runtime-kv">
            <div class="metric"><span>激活时间</span><span class="mono">{{ timeStr(roleActive(role.value)?.activated_at || 0, false) }}</span></div>
            <div class="metric"><span>评估 / 失败</span><span class="mono">{{ metricValue(roleActive(role.value), 'lifetime_evaluations') }} / {{ metricValue(roleActive(role.value), 'lifetime_failures') }}</span></div>
            <div class="metric"><span>最近延迟</span><span class="mono">{{ metricValue(roleActive(role.value), 'last_latency_ms') ? metricValue(roleActive(role.value), 'last_latency_ms') + 'ms' : '—' }}</span></div>
            <div class="metric"><span>最近信号</span><span class="mono">{{ metricValue(roleActive(role.value), 'last_signal_count') }}</span></div>
          </div>
          <div v-else class="note" style="margin: 0">{{ role.fallback }}</div>
          <div v-if="roleActive(role.value)?.metrics?.last_available === false" class="hint" style="color: var(--warn)">
            最近失败：{{ roleActive(role.value)?.metrics?.last_reason || '未知原因' }}
          </div>
          <div class="row" style="gap: 8px; margin-top: auto">
            <button class="btn btn-sm" @click="openRole(role.value)">管理版本</button>
            <span class="hint">上传、构建、激活与回滚在信号模型页</span>
          </div>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">职责模型版本速览</span>
        <div class="right">
          <span class="tag tag-dim">每 30s 刷新</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table runtime-table">
          <thead>
            <tr>
              <th>职责</th>
              <th>ACTIVE 版本</th>
              <th>模型</th>
              <th>激活时间</th>
              <th>评估 / 失败</th>
              <th>延迟</th>
              <th>回退策略</th>
              <th></th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="role in ROLES" :key="role.value">
              <td><b>{{ role.label }}</b></td>
              <td>
                <span v-if="roleActive(role.value)" class="tag tag-long">{{ roleActive(role.value)?.version }}</span>
                <span v-else class="tag tag-warn">未激活</span>
              </td>
              <td class="mono">{{ roleActive(role.value)?.model_name || '—' }}</td>
              <td class="mono muted">{{ timeStr(roleActive(role.value)?.activated_at || 0, false) }}</td>
              <td class="mono">
                {{ roleActive(role.value) ? `${metricValue(roleActive(role.value), 'lifetime_evaluations')} / ${metricValue(roleActive(role.value), 'lifetime_failures')}` : '—' }}
              </td>
              <td class="mono">{{ roleActive(role.value) && metricValue(roleActive(role.value), 'last_latency_ms') ? metricValue(roleActive(role.value), 'last_latency_ms') + 'ms' : '—' }}</td>
              <td class="muted">{{ roleActive(role.value) ? '失败 3 次自动回滚上一版本' : role.fallback }}</td>
              <td class="right"><button class="btn btn-xs" @click="openRole(role.value)">管理</button></td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="note">
      <b>职责边界：</b>运行模型只负责判断与执行选择，不能改写全局杠杆、单仓保证金、最大持仓、日亏熔断与止损止盈；
      AI 复核只能同意 / 否决 / 降仓，模型调用失败时按上方回退策略继续，不阻塞交易链路。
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
.runtime-evo-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.runtime-evo-row .input {
  flex: 1;
  min-width: 220px;
}
.runtime-table td {
  white-space: nowrap;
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