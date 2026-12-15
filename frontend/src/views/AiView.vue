<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { http } from '../api/client'
import EChart from '../components/EChart.vue'
import Modal from '../components/Modal.vue'
import { useAppStore } from '../stores/app'
import type { AiModel, AiProvider } from '../types'
import { formatLatency, usageWarning } from '../utils/ai'
import { timeStr } from '../utils/format'

interface AiCallLogLike {
  id: number
  ts: number
  provider: string
  model: string
  purpose: string
  ok: boolean
  latency_ms: number
  prompt_tokens: number
  completion_tokens: number
  error: string
}

const app = useAppStore()
const providers = ref<AiProvider[]>([])
const usage = ref<any>(null)
const logs = ref<AiCallLogLike[]>([])
const showForm = ref(false)
const editing = ref<AiProvider | null>(null)
const diagnoseResult = ref<any>(null)
const diagnosing = ref(false)

const aiCfg = reactive<any>({
  enabled: true,
  provider_id: 0,
  model_id: 0,

  prompt_profile: 'full',
  review_mode: 'gate',
  max_calls_per_hour: 30,
  inject_news: true,
})

const availableModels = computed(() =>
  providers.value.flatMap((provider) =>
    (provider.models || []).map((model) => ({
      ...model,
      providerName: provider.name,
      providerEnabled: provider.enabled,
      protocol: provider.protocol,
      base_url: provider.base_url,
    })),
  ),
)
const currentModel = computed(
  () => availableModels.value.find((model) => model.id === aiCfg.model_id) || null,
)
const usageWarningInfo = computed(() => usageWarning(usage.value))

const form = reactive<any>({
  name: '',
  protocol: 'openai_chat',
  base_url: 'https://api.deepseek.com/v1',
  api_key: '',
  json_mode: true,
  enabled: false,
  priority: 100,
  role: 'primary',
})

const presets = [
  { label: 'DeepSeek', base: 'https://api.deepseek.com/v1' },
  { label: 'OpenAI', base: 'https://api.openai.com/v1' },
  { label: '通义千问', base: 'https://dashscope.aliyuncs.com/compatible-mode/v1' },
  { label: '智谱 GLM', base: 'https://open.bigmodel.cn/api/paas/v4' },
  { label: 'Kimi', base: 'https://api.moonshot.cn/v1' },
  { label: '本地 vLLM', base: 'http://127.0.0.1:8000/v1' },
]

const probePage = ref<{
  provider: AiProvider
  ok: boolean
  endpoint: string
  error?: string
  models: any[]
} | null>(null)
const picking = ref(0)

const modelEditor = ref<AiModel | null>(null)
const modelProbeResults = reactive<Record<number, any>>({})
const modelProbing = ref(0)
const modelForm = reactive({
  temperature: 0.2,
  max_tokens: 3000,
  reasoning_effort: 'auto',
  timeout_sec: 45,
})

const reasoningLib = ref<any>(null)
const modelFamily = computed(() => {
  const lib = reasoningLib.value
  const model = (modelEditor.value?.model || '').toLowerCase()
  if (!lib || !model) return null
  if ((lib.non_reasoning_hints || []).some((hint: string) => model.includes(hint))) return null
  return (lib.families || []).find((family: any) => (family.hints || []).some((hint: string) => model.includes(hint))) || null
})

const usageOption = computed(() => {
  const rows = usage.value?.by_day || []
  return {
    grid: { left: 44, right: 16, top: 20, bottom: 26 },
    tooltip: { trigger: 'axis', backgroundColor: '#18181b', borderColor: 'rgba(255,255,255,0.12)', textStyle: { color: '#f4f4f5', fontSize: 11 } },
    xAxis: {
      type: 'category',
      data: rows.map((row: any) => row.date.slice(5)),
      axisLine: { lineStyle: { color: 'rgba(255,255,255,0.10)' } },
      axisLabel: { color: '#8a8a93', fontSize: 10 },
    },
    yAxis: [{ type: 'value', splitLine: { lineStyle: { color: 'rgba(255,255,255,0.06)' } }, axisLabel: { color: '#8a8a93', fontSize: 10 } }],
    series: [
      {
        name: '调用次数',
        type: 'bar',
        barMaxWidth: 18,
        data: rows.map((row: any) => row.calls),
        itemStyle: { color: getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() || '#2ee6a6', borderRadius: [4, 4, 0, 0] },
      },
      {
        name: '失败',
        type: 'bar',
        barMaxWidth: 18,
        data: rows.map((row: any) => row.calls - row.ok),
        itemStyle: { color: '#f04b5a', borderRadius: [4, 4, 0, 0] },
      },
    ],
  }
})

async function refreshSettings() {
  await app.loadSettings()
  await loadAll()
}

async function loadAll() {
  let activeModelId = 0
  let activeProviderId = 0
  const [providerResponse, usageResponse, logResponse, reasoningResponse] = await Promise.allSettled([
    http.get('/ai/providers'),
    http.get('/ai/usage'),
    http.get('/ai/logs?limit=40'),
    http.get('/ai/reasoning-models'),
  ])
  if (providerResponse.status === 'fulfilled') {
    providers.value = providerResponse.value.items
    activeModelId = Number(providerResponse.value.active?.model_id || 0)
    activeProviderId = Number(providerResponse.value.active?.provider_id || 0)
  }
  if (usageResponse.status === 'fulfilled') usage.value = usageResponse.value
  if (logResponse.status === 'fulfilled') logs.value = logResponse.value.items
  if (reasoningResponse.status === 'fulfilled') reasoningLib.value = reasoningResponse.value
  if (!Object.keys(app.settings).length) {
    try {
      await app.loadSettings()
    } catch {
      // 配置读取失败不阻塞供应商/用量展示，下面按接口返回的 active 兜底。
    }
  }
  const cfg = app.settings.ai
  if (cfg) Object.assign(aiCfg, cfg)
  const available = availableModels.value
  if (!available.some((model) => model.id === aiCfg.model_id)) {
    const activeModels = available.filter((model) => model.provider_id === activeProviderId)
    aiCfg.model_id = activeModels[0]?.id || activeModelId || available[0]?.id || 0
  }
  const selected = available.find((model) => model.id === aiCfg.model_id)
  if (selected) aiCfg.provider_id = selected.provider_id
  else if (activeProviderId) aiCfg.provider_id = activeProviderId
}

function openCreate() {
  editing.value = null
  Object.assign(form, {
    name: '',
    protocol: 'openai_chat',
    base_url: 'https://api.deepseek.com/v1',
    api_key: '',
    json_mode: true,
    enabled: false,
    priority: 100,
    role: 'primary',
  })
  showForm.value = true
}

function openEdit(provider: AiProvider) {
  editing.value = provider
  Object.assign(form, {
    name: provider.name,
    protocol: provider.protocol,
    base_url: provider.base_url,
    api_key: '',
    json_mode: provider.json_mode,
    enabled: provider.enabled,
    priority: provider.priority,
    role: provider.role,
  })
  showForm.value = true
}

function applyPreset(preset: { base: string }) {
  form.base_url = preset.base
}

async function save() {
  try {
    if (!form.name || !form.base_url) {
      app.notify('供应商名称 / 接口地址必填', 'error')
      return
    }
    if (editing.value) {
      const patch = { ...form }
      if (!patch.api_key) delete patch.api_key
      await http.patch(`/ai/providers/${editing.value.id}`, patch)
    } else {
      // 供应商只接入供应商；模型由下方模型接入区块探测添加。
      await http.post('/ai/providers', { ...form, model: '' })
    }
    showForm.value = false
    app.notify('供应商已保存', 'ok')
    await refreshSettings()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function removeProvider(provider: AiProvider) {
  if (!confirm(`删除供应商 ${provider.name}?`)) return
  try {
    await http.del(`/ai/providers/${provider.id}`)
    app.notify('已删除供应商', 'ok')
    await refreshSettings()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function toggleProvider(provider: AiProvider) {
  try {
    await http.patch(`/ai/providers/${provider.id}`, { enabled: !provider.enabled })
    await refreshSettings()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function probeProvider(provider: AiProvider) {
  picking.value = provider.id
  try {
    const response: any = await http.get(`/ai/providers/${provider.id}/models`)
    probePage.value = { provider, ok: response.ok, endpoint: response.endpoint || '', error: response.error, models: response.models || [] }
    if (!response.ok) app.notify(response.error || '探测失败', 'error')
  } catch (error: any) {
    app.notify(error?.message || '探测失败', 'error')
  } finally {
    picking.value = 0
  }
}

function isAdded(provider: AiProvider, modelId: string) {
  const current = providers.value.find((item) => item.id === provider.id) || provider
  return (current.models || []).some((model) => model.model === modelId)
}

async function addModel(provider: AiProvider, model: any) {
  try {
    await http.post(`/ai/providers/${provider.id}/models`, { model: model.id })
    app.notify(`已添加模型 ${model.id}`, 'ok')
    await refreshSettings()
  } catch (error: any) {
    app.notify(error?.message || '添加模型失败', 'error')
  }
}

async function deleteModel(model: AiModel) {
  if (!confirm(`删除模型 ${model.model}?`)) return
  try {
    await http.del(`/ai/models/${model.id}`)
    if (aiCfg.model_id === model.id) aiCfg.model_id = 0
    app.notify('已删除模型', 'ok')
    await refreshSettings()
  } catch (error: any) {
    app.notify(error?.message || '删除模型失败', 'error')
  }
}

function openModelEdit(model: AiModel) {
  modelEditor.value = model
  Object.assign(modelForm, {
    temperature: model.temperature,
    max_tokens: model.max_tokens,
    reasoning_effort: model.reasoning_effort || 'auto',
    timeout_sec: model.timeout_sec,
  })
}

async function saveModel() {
  if (!modelEditor.value) return
  try {
    await http.patch(`/ai/models/${modelEditor.value.id}`, { ...modelForm })
    modelEditor.value = null
    app.notify('模型参数已保存', 'ok')
    await loadAll()
  } catch (error: any) {
    app.notify(error?.message || '保存模型失败', 'error')
  }
}

async function probeModel(provider: AiProvider, model: AiModel) {
  modelProbing.value = model.id
  modelProbeResults[model.id] = null
  try {
    modelProbeResults[model.id] = await http.post(
      `/ai/providers/${provider.id}/test`,
      { prompt: '用一句话说明你是哪个模型', model_id: model.id },
    )
  } catch (error: any) {
    modelProbeResults[model.id] = { ok: false, error: error?.message || '探测失败' }
  } finally {
    modelProbing.value = 0
  }
}

async function diagnose(provider: AiProvider) {
  diagnosing.value = true
  diagnoseResult.value = { provider: provider.name, checks: [] }
  try {
    diagnoseResult.value = await http.get(`/ai/providers/${provider.id}/diagnose?deep=true`)
  } catch (error: any) {
    diagnoseResult.value = { ok: false, checks: [{ name: '诊断失败', ok: false, detail: error.message, latency_ms: 0 }] }
  } finally {
    diagnosing.value = false
  }
}

async function saveAiConfig() {
  try {
    const selected = availableModels.value.find((model) => model.id === aiCfg.model_id)
    if (!selected) {
      app.notify('请先在模型接入中添加模型，并在「当前模型」中选择', 'error')
      return
    }
    const provider = providers.value.find((item) => item.id === selected.provider_id)
    if (provider && !provider.enabled) {
      await http.patch(`/ai/providers/${provider.id}`, { enabled: true })
    }
    aiCfg.provider_id = selected.provider_id
    await app.saveGroup('ai', { ...aiCfg })
    await refreshSettings()
    app.notify('AI 决策配置已保存', 'ok')
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

onMounted(loadAll)
</script>

<template>
  <div class="stack">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">AI 决策配置</span>
        <div class="right">
          <div class="row" style="gap: 6px">
            <span class="muted" style="font-size: 11px">启用</span>
            <div class="switch" :class="{ on: aiCfg.enabled }" @click="aiCfg.enabled = !aiCfg.enabled" />
          </div>
          <button class="btn btn-sm btn-primary" @click="saveAiConfig">保存</button>
        </div>
      </div>
      <div class="panel-body stack">
        <div class="config-section">
          <div class="config-section-title">模型与协议</div>
          <div class="field-grid">
            <div class="field">
              <span class="label">当前模型</span>
              <select v-model.number="aiCfg.model_id" class="select">
                <option :value="0">未选择</option>
                <option v-for="model in availableModels" :key="model.id" :value="model.id">
                  {{ model.model }} · {{ model.providerName }}{{ model.providerEnabled ? '' : '（供应商未启用）' }}
                </option>
              </select>
              <span class="hint">
                模型从下方模型接入区块添加；选择未启用供应商的模型时，保存会自动启用该供应商。
                <template v-if="currentModel">当前生效：{{ currentModel.model }} · {{ currentModel.providerName }}</template>
              </span>
            </div>
            <div class="field">
              <span class="label">提示词档位</span>
              <select v-model="aiCfg.prompt_profile" class="select">
                <option value="full">完整上下文</option>
                <option value="slim">瘦身（8 根 K 线 / 4 条资讯 / 3 条经验与心法）</option>
              </select>
            </div>
            <div class="field">
              <span class="label">复核模式</span>
              <select v-model="aiCfg.review_mode" class="select">
                <option value="gate">gate：AI 结论生效</option>
                <option value="shadow">shadow：只记录不执行</option>
                <option value="off">off：不调用 AI</option>
              </select>
              <span class="hint">shadow 只把 AI 结论写进审计，不改方向、仓位与止损止盈</span>
            </div>

          </div>
        </div>

        <div class="config-section">
          <div class="config-section-title">调用限制</div>
          <div class="field-grid">
            <div class="field">
              <span class="label">每小时调用上限</span>
              <input v-model.number="aiCfg.max_calls_per_hour" type="number" min="0" max="600" class="input mono" />
              <span class="hint">只限制调用次数，不涉及费用或预算</span>
            </div>
          </div>
        </div>

        <div class="config-section">
          <div class="config-section-title">复核行为</div>
          <div class="row row-wrap" style="gap: 18px">

            <div class="row" style="gap: 6px">
              <div class="switch" :class="{ on: aiCfg.inject_news }" @click="aiCfg.inject_news = !aiCfg.inject_news" />
              <span class="label">注入 1ms.news 资讯</span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">供应商接入</span>
        <div class="right">
          <button class="btn btn-sm btn-primary" @click="openCreate">+ 添加供应商</button>
        </div>
      </div>
      <div class="panel-body flush">
        <table class="table">
          <thead>
            <tr><th>供应商</th><th>协议</th><th>接口地址</th><th>Key</th><th>状态</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="provider in providers" :key="provider.id">
              <td><b>{{ provider.name }}</b></td>
              <td class="muted">{{ provider.protocol }}</td>
              <td class="mono muted ellipsis" style="max-width: 260px" :title="provider.base_url">{{ provider.base_url }}</td>
              <td class="mono muted">{{ provider.has_key ? provider.api_key_masked : '未配置' }}</td>
              <td>
                <div class="row" style="gap: 6px">
                  <div class="switch" :class="{ on: provider.enabled }" @click="toggleProvider(provider)" />
                  <span class="tag" :class="provider.enabled ? 'tag-long' : 'tag-dim'">{{ provider.enabled ? '已启用' : '已停用' }}</span>
                </div>
              </td>
              <td>
                <div class="row" style="gap: 5px">
                  <button class="btn btn-xs" :disabled="diagnosing" @click="diagnose(provider)">诊断连通</button>
                  <button class="btn btn-xs" @click="openEdit(provider)">编辑</button>
                  <button class="btn btn-xs btn-danger" @click="removeProvider(provider)">删</button>
                </div>
              </td>
            </tr>
            <tr v-if="!providers.length">
              <td colspan="6" class="empty">还没有供应商 · 支持 OpenAI 兼容接口（DeepSeek / Qwen / GLM / Kimi / vLLM 等）</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">模型接入</span></div>
      <div class="panel-body stack">
        <div v-if="!providers.length" class="empty" style="padding: 16px">
          请先在上方「供应商接入」添加供应商，再在此添加模型。
        </div>
        <div v-for="provider in providers" :key="provider.id" class="probe model-provider">
          <div class="row" style="gap: 8px; flex-wrap: wrap; align-items: center">
            <button class="btn btn-xs" :disabled="picking === provider.id" @click="probeProvider(provider)">
              {{ picking === provider.id ? '读取中…' : '+ 添加模型' }}
            </button>
            <span class="muted" style="font-size: 11px">{{ provider.name }}</span>
            <span v-if="provider.enabled" class="tag tag-long">供应商已启用</span>
          </div>
          <div v-if="!provider.models?.length" class="muted" style="font-size: 12px; margin-top: 6px">尚未添加模型，点击「+ 添加模型」从供应商模型列表添加。</div>
          <div v-for="model in provider.models" :key="model.id" class="model-item">
            <div class="row" style="gap: 8px; flex-wrap: wrap; align-items: center; padding: 8px 0">
              <div style="min-width: 220px">
                <b>{{ model.model }}</b>
                <span v-if="model.id === aiCfg.model_id" class="tag tag-long" style="margin-left: 6px">当前模型</span>
                <div class="muted" style="font-size: 11px">{{ provider.protocol }} · {{ provider.base_url }}</div>
              </div>
              <div class="spacer" />
              <button class="btn btn-xs" :disabled="modelProbing === model.id" @click="probeModel(provider, model)">
                {{ modelProbing === model.id ? '探测中…' : '探测' }}
              </button>
              <button class="btn btn-xs" @click="openModelEdit(model)">编辑</button>
              <button class="btn btn-xs btn-danger" @click="deleteModel(model)">删除</button>
            </div>
            <div v-if="modelProbeResults[model.id]" class="model-probe-result">
              <span class="tag" :class="modelProbeResults[model.id].ok ? 'tag-long' : 'tag-short'">
                {{ modelProbeResults[model.id].ok ? '连通正常' : '调用失败' }}
              </span>
              <span class="muted">{{ modelProbeResults[model.id].latency_ms }}ms · {{ modelProbeResults[model.id].model || model.model }}</span>
              <span class="mono model-probe-text" :class="{ down: !modelProbeResults[model.id].ok }">
                {{ modelProbeResults[model.id].ok ? modelProbeResults[model.id].text : modelProbeResults[model.id].error }}
              </span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">调用用量 · 30 天</span>
          <div class="right">
            <span class="tag tag-dim">总计 {{ usage?.total_30d?.calls ?? 0 }} 次</span>
            <span class="tag" :class="(usage?.total_30d?.failed ?? 0) > 0 ? 'tag-warn' : 'tag-dim'">
              失败 {{ usage?.total_30d?.failed ?? 0 }}（{{ Number(usage?.total_30d?.failure_rate_pct ?? 0).toFixed(1) }}%）
            </span>
            <span class="tag tag-dim">P95 {{ formatLatency(usage?.latency_ms?.p95_ms) }}</span>
          </div>
        </div>
        <div class="panel-body">
          <div v-if="usageWarningInfo.warn" class="note warn" style="margin-bottom: 10px">
            {{ usageWarningInfo.text }}
            <router-link to="/admin/settings/params?group=ai">去参数配置调整 timeout_sec / review_budget_sec / review_concurrency</router-link>
          </div>
          <div class="grid g4" style="gap: 10px; margin-bottom: 12px">
            <div class="metric"><span>30 天调用</span><span class="mono">{{ usage?.total_30d?.calls ?? 0 }}</span></div>
            <div class="metric"><span>失败 / 失败率</span><span class="mono" :class="{ down: (usage?.total_30d?.failed ?? 0) > 0 }">{{ usage?.total_30d?.failed ?? 0 }} / {{ Number(usage?.total_30d?.failure_rate_pct ?? 0).toFixed(1) }}%</span></div>
            <div class="metric"><span>延迟 P50 / P95</span><span class="mono">{{ formatLatency(usage?.latency_ms?.p50_ms) }} / {{ formatLatency(usage?.latency_ms?.p95_ms) }}</span></div>
            <div class="metric"><span>延迟最大</span><span class="mono">{{ formatLatency(usage?.latency_ms?.max_ms) }}</span></div>
          </div>
          <EChart v-if="usage?.by_day?.length" :option="usageOption" height="200px" />
          <div v-else class="empty">暂无调用记录</div>
        </div>
      </div>
      <div class="panel">
        <div class="panel-hd"><span class="panel-title">按供应商</span></div>
        <div class="panel-body flush table-scroll" style="max-height: 300px">
          <table class="table">
            <thead><tr><th>供应商</th><th>调用</th><th>失败</th><th>失败率</th><th>P95</th></tr></thead>
            <tbody>
              <tr v-for="row in usage?.by_provider || []" :key="row.provider">
                <td>{{ row.provider }}</td>
                <td class="mono">{{ row.calls }}</td>
                <td class="mono" :class="{ down: row.errors }">{{ row.errors }}</td>
                <td class="mono">{{ Number(row.failure_rate_pct ?? 0).toFixed(1) }}%</td>
                <td class="mono">{{ formatLatency(row.latency_ms?.p95_ms) }}</td>
              </tr>
              <tr v-if="!usage?.by_provider?.length"><td colspan="5" class="empty">暂无数据</td></tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">按用途与失败原因</span>
        <div class="right"><span class="tag tag-dim">{{ usage?.by_purpose?.length ?? 0 }} 类用途</span></div>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table">
          <thead><tr><th>用途</th><th>调用</th><th>失败</th><th>失败率</th><th>P50</th><th>P95</th><th>最大</th></tr></thead>
          <tbody>
            <tr v-for="row in usage?.by_purpose || []" :key="row.purpose">
              <td><span class="tag tag-dim">{{ row.purpose }}</span></td>
              <td class="mono">{{ row.calls }}</td>
              <td class="mono" :class="{ down: row.errors }">{{ row.errors }}</td>
              <td class="mono" :class="{ down: row.failure_rate_pct >= 1 }">{{ Number(row.failure_rate_pct ?? 0).toFixed(1) }}%</td>
              <td class="mono">{{ formatLatency(row.latency_ms?.p50_ms) }}</td>
              <td class="mono">{{ formatLatency(row.latency_ms?.p95_ms) }}</td>
              <td class="mono">{{ formatLatency(row.latency_ms?.max_ms) }}</td>
            </tr>
            <tr v-if="!usage?.by_purpose?.length"><td colspan="7" class="empty">暂无数据</td></tr>
          </tbody>
        </table>
      </div>
      <div v-if="usage?.error_breakdown?.length" class="panel-body" style="padding-top: 10px">
        <div class="row" style="gap: 6px; flex-wrap: wrap; align-items: center">
          <span class="muted" style="font-size: 11px">失败原因：</span>
          <span v-for="item in usage.error_breakdown" :key="item.category" class="tag tag-warn">{{ item.category }} · {{ item.count }}</span>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">调用日志</span>
        <div class="right"><span class="tag tag-dim">{{ logs.length }} 条</span></div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 340px">
        <table class="table">
          <thead><tr><th>时间</th><th>供应商</th><th>用途</th><th>结果</th><th>耗时</th><th>Tokens</th><th>错误</th></tr></thead>
          <tbody>
            <tr v-for="log in logs" :key="log.id">
              <td class="mono muted">{{ timeStr(log.ts) }}</td>
              <td>{{ log.provider }}</td>
              <td><span class="tag tag-dim">{{ log.purpose }}</span></td>
              <td><span class="tag" :class="log.ok ? 'tag-long' : 'tag-short'">{{ log.ok ? '成功' : '失败' }}</span></td>
              <td class="mono">{{ log.latency_ms }}ms</td>
              <td class="mono muted">{{ log.prompt_tokens }}/{{ log.completion_tokens }}</td>
              <td class="muted ellipsis" style="max-width: 300px" :title="log.error">{{ log.error || '—' }}</td>
            </tr>
            <tr v-if="!logs.length"><td colspan="7" class="empty">暂无调用日志</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <Modal v-if="showForm" :title="editing ? `编辑供应商 · ${editing.name}` : '添加供应商'" @close="showForm = false">
      <div class="stack">
        <div class="row row-wrap" style="gap: 6px">
          <button v-for="preset in presets" :key="preset.label" class="btn btn-xs" @click="applyPreset(preset)">{{ preset.label }}</button>
        </div>
        <div class="grid g2" style="gap: 12px">
          <div class="field"><span class="label">供应商名称</span><input v-model="form.name" class="input" placeholder="例如 DeepSeek" /></div>
          <div class="field">
            <span class="label">协议</span>
            <select v-model="form.protocol" class="select">
              <option value="openai_chat">OpenAI Chat Completions</option>
              <option value="openai_responses">OpenAI Responses</option>
              <option value="anthropic_messages">Anthropic Messages</option>
            </select>
          </div>
          <div class="field" style="grid-column: span 2"><span class="label">接口地址 (base_url)</span><input v-model="form.base_url" class="input mono" /></div>
          <div class="field">
            <span class="label">API Key {{ editing ? '(留空则不修改)' : '' }}</span>
            <input v-model="form.api_key" class="input mono" type="password" placeholder="sk-..." />
          </div>
        </div>
        <div class="row" style="gap: 18px">
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: form.json_mode }" @click="form.json_mode = !form.json_mode" />
            <span class="label">请求 JSON 模式</span>
          </div>
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: form.enabled }" @click="form.enabled = !form.enabled" />
            <span class="label">保存后启用</span>
          </div>
        </div>
        <div class="hint">Key 使用 Fernet 加密后落库；供应商只负责接入，模型请在下方「模型接入」区块添加。</div>
      </div>
      <template #footer>
        <button class="btn" @click="showForm = false">取消</button>
        <button class="btn btn-primary" @click="save">保存</button>
      </template>
    </Modal>

    <Modal v-if="probePage" :title="`探测模型 · ${probePage.provider.name}`" wide @close="probePage = null">
      <div class="stack" style="gap: 10px">
        <div class="row" style="gap: 8px; font-size: 11px; flex-wrap: wrap">
          <span class="muted">探测地址</span>
          <span class="mono" style="word-break: break-all">{{ probePage.endpoint || '—' }}</span>
          <span class="tag" :class="probePage.ok ? 'tag-long' : 'tag-warn'">
            {{ probePage.ok ? `${probePage.models.length} 个模型` : '探测失败' }}
          </span>
        </div>
        <div v-if="!probePage.ok" class="muted" style="color: var(--down); font-size: 12px">{{ probePage.error }}</div>
        <div v-else class="stack">
          <div v-for="model in probePage.models" :key="model.id" class="row" style="gap: 8px; align-items: center; padding: 8px 0; border-bottom: 1px solid rgba(255,255,255,0.06)">
            <div style="min-width: 240px">
              <b class="mono">{{ model.id }}</b>
              <div class="muted" style="font-size: 11px">{{ model.name || model.id }}</div>
            </div>
            <div class="spacer" />
            <button v-if="!isAdded(probePage.provider, model.id)" class="btn btn-xs btn-primary" @click="addModel(probePage.provider, model)">＋ 添加</button>
            <span v-else class="tag tag-long">已添加</span>
          </div>
        </div>
        <div class="hint">点击「＋ 添加」把模型加入模型接入区块；已添加模型在模型接入区块编辑参数或删除。</div>
      </div>
      <template #footer><button class="btn" @click="probePage = null">关闭</button></template>
    </Modal>

    <Modal v-if="modelEditor" :title="`编辑模型 · ${modelEditor.model}`" @close="modelEditor = null">
      <div class="grid g2" style="gap: 12px">
        <div class="field">
          <span class="label">温度</span>
          <input v-model.number="modelForm.temperature" type="number" step="0.1" min="0" max="2" class="input mono" />
        </div>
        <div class="field">
          <span class="label">最大输出 tokens</span>
          <input v-model.number="modelForm.max_tokens" type="number" min="64" max="16000" class="input mono" />
          <span class="hint">推理型模型建议 ≥3000；过小会因 finish_reason=length 截断 JSON。</span>
        </div>
        <div class="field">
          <span class="label">思考强度</span>
          <select v-model="modelForm.reasoning_effort" class="select">
            <option value="auto">自动</option>
            <option value="none">关闭</option>
            <option value="minimal">极简</option>
            <option value="low">低</option>
            <option value="medium">中</option>
            <option value="high">高</option>
            <option value="xhigh">超高</option>
            <option value="max">极值</option>
          </select>
          <span class="hint" v-if="modelFamily">已识别：{{ modelFamily.label }}</span>
        </div>
        <div class="field">
          <span class="label">超时 (秒)</span>
          <input v-model.number="modelForm.timeout_sec" type="number" min="5" max="300" class="input mono" />
        </div>
      </div>
      <template #footer>
        <button class="btn" @click="modelEditor = null">取消</button>
        <button class="btn btn-primary" @click="saveModel">保存</button>
      </template>
    </Modal>

    <Modal v-if="diagnoseResult" :title="`接口诊断 · ${diagnoseResult.provider || ''}`" wide @close="diagnoseResult = null">
      <div v-if="diagnosing" class="empty">诊断中…</div>
      <div v-else class="stack">
        <div class="row">
          <span class="tag" :class="diagnoseResult.ok ? 'tag-long' : 'tag-warn'">{{ diagnoseResult.ok ? '全部通过' : '存在异常' }}</span>
          <span class="muted" style="font-size: 11px">{{ diagnoseResult.protocol }} · {{ diagnoseResult.model }}</span>
        </div>
        <table class="table">
          <thead><tr><th>检查项</th><th>结果</th><th>耗时</th><th>详情</th></tr></thead>
          <tbody>
            <tr v-for="check in diagnoseResult.checks" :key="check.name">
              <td>{{ check.name }}</td>
              <td><span class="tag" :class="check.ok ? 'tag-long' : 'tag-short'">{{ check.ok ? '通过' : '失败' }}</span></td>
              <td class="mono">{{ check.latency_ms ? check.latency_ms + 'ms' : '-' }}</td>
              <td class="muted" style="white-space: normal">
                {{ check.detail }}
                <div v-if="check.hint" class="hint">{{ check.hint }}</div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </Modal>
  </div>
</template>
<style scoped>
.config-section {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px;
  border: 1px solid var(--line-soft);
  border-radius: 10px;
  background: color-mix(in srgb, var(--panel-2) 32%, transparent);
}
.config-section-title {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
}
.config-section-title::before {
  content: '';
  width: 3px;
  height: 12px;
  border-radius: 2px;
  background: var(--accent);
}
.model-provider {
  padding: 10px 0;
  border-bottom: 1px solid var(--line-soft);
}
.model-provider:last-child {
  border-bottom: none;
}
.model-item {
  border-top: 1px dashed var(--line-soft);
}
.model-probe-result {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  padding: 4px 0 8px;
  font-size: 11px;
}
.model-probe-text {
  font-size: 10.5px;
  color: var(--muted);
  white-space: normal;
  word-break: break-word;
  max-width: 880px;
}
</style>
