<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { http } from '../api/client'
import EChart from '../components/EChart.vue'
import Modal from '../components/Modal.vue'
import { useAppStore } from '../stores/app'
import type { AiProvider } from '../types'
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
  cost_usd: number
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
const testResult = ref<any>(null)
const testingId = ref(0)

const aiCfg = reactive<any>({
  enabled: true,
  provider_id: 0,
  min_confidence: 0.45,
  scale_on_confidence: true,
  fail_open_scale: 0.5,
  prompt_profile: 'full',
  max_calls_per_hour: 30,
  monthly_budget_usd: 3,
  timeout_sec: 45,
  temperature: 0.2,
  inject_news: true,
  inject_mantras: true,
  decision_schema_version: 2,
})

const enabledProviders = computed(() => providers.value.filter((provider) => provider.enabled))

const form = reactive<any>({
  name: '',
  protocol: 'openai_chat',
  base_url: 'https://api.deepseek.com/v1',
  api_key: '',
  model: '',
  temperature: 0.2,
  max_tokens: 3000,
  reasoning_effort: 'auto',
  timeout_sec: 45,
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

const probing = ref(false)
const probe = ref<{ ok: boolean; endpoint: string; error?: string; models: { id: string; name: string; context?: number }[] } | null>(null)
const probeShown = computed(() => (probe.value?.models || []).slice(0, 40))

const modelPicker = ref<{ provider: AiProvider; ok: boolean; endpoint: string; error?: string; models: any[] } | null>(null)
const picking = ref(0)

const reasoningLib = ref<any>(null)
const modelFamily = computed(() => {
  const lib = reasoningLib.value
  const model = (form.model || '').toLowerCase()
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

const budgetPct = computed(() => {
  const used = usage.value?.budget?.used_usd || 0
  const total = usage.value?.budget?.monthly_usd || 1
  return Math.min(100, (used / total) * 100)
})

async function loadAll() {
  const [providerResponse, usageResponse, logResponse, reasoningResponse] = await Promise.allSettled([
    http.get('/ai/providers'),
    http.get('/ai/usage'),
    http.get('/ai/logs?limit=40'),
    http.get('/ai/reasoning-models'),
  ])
  if (providerResponse.status === 'fulfilled') {
    providers.value = providerResponse.value.items
    const activeId = providerResponse.value.active?.provider_id || 0
    if (!providers.value.some((provider) => provider.enabled && provider.id === aiCfg.provider_id)) {
      aiCfg.provider_id = activeId || enabledProviders.value[0]?.id || 0
    }
  }
  if (usageResponse.status === 'fulfilled') usage.value = usageResponse.value
  if (logResponse.status === 'fulfilled') logs.value = logResponse.value.items
  if (reasoningResponse.status === 'fulfilled') reasoningLib.value = reasoningResponse.value
  if (!Object.keys(app.settings).length) await app.loadSettings()
  const cfg = app.settings.ai
  if (cfg) Object.assign(aiCfg, cfg)
  // 开启的供应商没有模型时，自动探测其模型；有模型则不打扰。
  const missingModel = providers.value.find((provider) => provider.enabled && !provider.model)
  if (missingModel && !modelPicker.value) await probeProvider(missingModel)
}

function openCreate() {
  editing.value = null
  Object.assign(form, {
    name: '',
    protocol: 'openai_chat',
    base_url: 'https://api.deepseek.com/v1',
    api_key: '',
    model: '',
    temperature: 0.2,
    max_tokens: 3000,
    reasoning_effort: 'auto',
    timeout_sec: 45,
    json_mode: true,
    enabled: providers.value.length === 0,
    priority: 100,
    role: 'primary',
  })
  probe.value = null
  showForm.value = true
}

function openEdit(provider: AiProvider) {
  editing.value = provider
  Object.assign(form, {
    name: provider.name,
    protocol: provider.protocol,
    base_url: provider.base_url,
    api_key: '',
    model: provider.model,
    temperature: provider.temperature,
    max_tokens: provider.max_tokens,
    reasoning_effort: provider.reasoning_effort || 'auto',
    timeout_sec: provider.timeout_sec,
    json_mode: provider.json_mode,
    enabled: provider.enabled,
    priority: provider.priority,
    role: provider.role,
  })
  probe.value = null
  showForm.value = true
}

function applyPreset(preset: { base: string }) {
  form.base_url = preset.base
}

async function probeModels() {
  if (!form.base_url) {
    app.notify('先填接口地址再探测', 'error')
    return
  }
  probing.value = true
  probe.value = null
  try {
    const response: any = await http.post('/ai/providers/fetch-models', {
      base_url: form.base_url,
      api_key: form.api_key,
      protocol: form.protocol,
      provider_id: editing.value?.id || 0,
    })
    probe.value = response
    if (response.ok && response.models?.length && !form.model) {
      form.model = response.models[0].id
    }
    if (response.ok) app.notify(`探测到 ${response.models.length} 个模型`, 'ok')
    else app.notify(response.error || '探测失败', 'error')
  } catch (error: any) {
    app.notify(error?.message || '探测失败', 'error')
  } finally {
    probing.value = false
  }
}

async function save() {
  try {
    if (!form.name || !form.base_url) {
      app.notify('供应商名称 / 接口地址必填', 'error')
      return
    }
    if (!form.model) await probeModels()
    if (!form.model) {
      app.notify('请先探测并选择供应商内的模型', 'error')
      return
    }
    if (editing.value) {
      const patch = { ...form }
      if (!patch.api_key) delete patch.api_key
      await http.patch(`/ai/providers/${editing.value.id}`, patch)
    } else {
      await http.post('/ai/providers', form)
    }
    showForm.value = false
    app.notify('供应商已保存', 'ok')
    await loadAll()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function removeProvider(provider: AiProvider) {
  if (!confirm(`删除供应商 ${provider.name}?`)) return
  try {
    await http.del(`/ai/providers/${provider.id}`)
    app.notify('已删除供应商', 'ok')
    await loadAll()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function toggleProvider(provider: AiProvider) {
  try {
    await http.patch(`/ai/providers/${provider.id}`, { enabled: !provider.enabled })
    await loadAll()
  } catch (error: any) {
    app.notify(error.message, 'error')
  }
}

async function probeProvider(provider: AiProvider) {
  picking.value = provider.id
  try {
    const response: any = await http.get(`/ai/providers/${provider.id}/models`)
    modelPicker.value = { provider, ok: response.ok, endpoint: response.endpoint || '', error: response.error, models: response.models || [] }
    if (!response.ok) app.notify(response.error || '探测失败', 'error')
  } catch (error: any) {
    app.notify(error?.message || '探测失败', 'error')
  } finally {
    picking.value = 0
  }
}

async function pickModel(model: any) {
  if (!modelPicker.value) return
  try {
    await http.patch(`/ai/providers/${modelPicker.value.provider.id}`, { model: model.id })
    modelPicker.value = null
    app.notify(`已选择模型 ${model.id}`, 'ok')
    await loadAll()
  } catch (error: any) {
    app.notify(error?.message || '选择模型失败', 'error')
  }
}

async function testProvider(provider: AiProvider) {
  testingId.value = provider.id
  testResult.value = null
  try {
    testResult.value = await http.post(`/ai/providers/${provider.id}/test`, { prompt: '用一句话说明你是哪个模型' })
  } catch (error: any) {
    testResult.value = { ok: false, error: error.message }
  } finally {
    testingId.value = 0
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
    if (!aiCfg.provider_id && enabledProviders.value.length) {
      aiCfg.provider_id = enabledProviders.value[0].id
    }
    await app.saveGroup('ai', { ...aiCfg })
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
        <div class="grid g4" style="gap: 12px">
          <div class="field">
            <span class="label">当前供应商</span>
            <select v-model.number="aiCfg.provider_id" class="select">
              <option :value="0">未选择</option>
              <option v-for="provider in enabledProviders" :key="provider.id" :value="provider.id">
                {{ provider.name }} · {{ provider.model || '待探测模型' }}
              </option>
            </select>
            <span class="hint">同一时间只允许开启一家供应商；在下方供应商列表切换。</span>
          </div>
          <div class="field">
            <span class="label">最低置信度</span>
            <input v-model.number="aiCfg.min_confidence" type="number" step="0.05" min="0" max="1" class="input mono" />
          </div>
          <div class="field">
            <span class="label">每小时调用上限</span>
            <input v-model.number="aiCfg.max_calls_per_hour" type="number" min="0" max="600" class="input mono" />
          </div>
          <div class="field">
            <span class="label">月度预算 (USD)</span>
            <input v-model.number="aiCfg.monthly_budget_usd" type="number" step="0.5" min="0" class="input mono" />
          </div>
          <div class="field">
            <span class="label">单次超时 (秒)</span>
            <input v-model.number="aiCfg.timeout_sec" type="number" min="5" max="300" class="input mono" />
          </div>
          <div class="field">
            <span class="label">温度</span>
            <input v-model.number="aiCfg.temperature" type="number" step="0.1" min="0" max="2" class="input mono" />
          </div>
          <div class="field">
            <span class="label">决策协议</span>
            <select v-model.number="aiCfg.decision_schema_version" class="select">
              <option :value="2">v2 紧凑英文 · 后台转中文</option>
              <option :value="1">v1 中文详细 JSON</option>
            </select>
          </div>
          <div class="field">
            <span class="label">提示词档位</span>
            <select v-model="aiCfg.prompt_profile" class="select">
              <option value="full">完整上下文</option>
              <option value="slim">瘦身（8 根 K 线 / 4 条资讯 / 3 条经验与心法）</option>
            </select>
          </div>
        </div>
        <div class="row row-wrap" style="gap: 18px">
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: aiCfg.scale_on_confidence }" @click="aiCfg.scale_on_confidence = !aiCfg.scale_on_confidence" />
            <span class="label">按置信度缩放仓位</span>
          </div>
          <div class="field" style="min-width: 150px">
            <span class="label">AI 不可用降仓系数</span>
            <input v-model.number="aiCfg.fail_open_scale" type="number" step="0.05" min="0" max="1" class="input mono" />
          </div>
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: aiCfg.inject_mantras }" @click="aiCfg.inject_mantras = !aiCfg.inject_mantras" />
            <span class="label">注入分析心法</span>
          </div>
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: aiCfg.inject_news }" @click="aiCfg.inject_news = !aiCfg.inject_news" />
            <span class="label">注入 1ms.news 资讯</span>
          </div>
        </div>
        <div class="hint">
          已开启供应商 {{ enabledProviders.length }} 家（最多 1 家）。供应商的模型通过“探测模型”自动发现，不再手工添加模型。
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">供应商接入</span>
        <div class="right">
          <span class="tag tag-dim">{{ providers.length }} 家供应商</span>
          <button class="btn btn-sm btn-primary" @click="openCreate">+ 添加供应商</button>
        </div>
      </div>
      <div class="panel-body flush">
        <table class="table">
          <thead>
            <tr><th>供应商</th><th>当前模型</th><th>协议</th><th>接口地址</th><th>Key</th><th>状态</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="provider in providers" :key="provider.id">
              <td><b>{{ provider.name }}</b></td>
              <td class="mono">{{ provider.model || '待探测' }}</td>
              <td class="muted">{{ provider.protocol }}</td>
              <td class="mono muted ellipsis" style="max-width: 260px" :title="provider.base_url">{{ provider.base_url }}</td>
              <td class="mono muted">{{ provider.has_key ? provider.api_key_masked : '未配置' }}</td>
              <td>
                <div class="switch" :class="{ on: provider.enabled }" @click="toggleProvider(provider)" />
              </td>
              <td>
                <div class="row" style="gap: 5px">
                  <button class="btn btn-xs" :disabled="testingId === provider.id" @click="testProvider(provider)">
                    {{ testingId === provider.id ? '…' : '测试' }}
                  </button>
                  <button class="btn btn-xs" :disabled="diagnosing" @click="diagnose(provider)">诊断</button>
                  <button class="btn btn-xs" :disabled="picking === provider.id" @click="probeProvider(provider)">
                    {{ picking === provider.id ? '探测中…' : '探测模型' }}
                  </button>
                  <button class="btn btn-xs" @click="openEdit(provider)">编辑</button>
                  <button class="btn btn-xs btn-danger" @click="removeProvider(provider)">删</button>
                </div>
              </td>
            </tr>
            <tr v-if="!providers.length">
              <td colspan="7" class="empty">还没有供应商 · 支持 OpenAI 兼容接口（DeepSeek / Qwen / GLM / Kimi / vLLM 等）</td>
            </tr>
          </tbody>
        </table>
      </div>
      <div v-if="testResult" class="panel-body">
        <div class="note" :class="testResult.ok ? 'ok' : 'error'">
          <div class="row" style="gap: 8px; margin-bottom: 4px">
            <span class="tag" :class="testResult.ok ? 'tag-long' : 'tag-short'">{{ testResult.ok ? '连通正常' : '调用失败' }}</span>
            <span class="muted">{{ testResult.latency_ms }}ms · {{ testResult.model }}</span>
            <span class="muted" v-if="testResult.cost_usd">${{ testResult.cost_usd.toFixed(6) }}</span>
          </div>
          <div class="mono" style="font-size: 11px; white-space: pre-wrap">{{ testResult.ok ? testResult.text : testResult.error }}</div>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">调用用量 · 30 天</span>
          <div class="right"><span class="tag tag-dim">总计 {{ usage?.total_30d?.calls ?? 0 }} 次 / ${{ (usage?.total_30d?.cost_usd || 0).toFixed(4) }}</span></div>
        </div>
        <div class="panel-body">
          <EChart v-if="usage?.by_day?.length" :option="usageOption" height="200px" />
          <div v-else class="empty">暂无调用记录</div>
          <div style="margin-top: 10px">
            <div class="row" style="justify-content: space-between; font-size: 11px">
              <span class="muted">月度预算</span>
              <span class="mono">${{ (usage?.budget?.used_usd || 0).toFixed(4) }} / ${{ usage?.budget?.monthly_usd }}</span>
            </div>
            <div class="bar-track" style="margin-top: 5px"><div class="bar-fill" :style="{ width: budgetPct + '%' }" /></div>
          </div>
        </div>
      </div>

      <div class="panel">
        <div class="panel-hd"><span class="panel-title">按供应商</span></div>
        <div class="panel-body flush table-scroll" style="max-height: 260px">
          <table class="table">
            <thead><tr><th>供应商</th><th>调用</th><th>失败</th><th>成本</th></tr></thead>
            <tbody>
              <tr v-for="row in usage?.by_provider || []" :key="row.provider">
                <td>{{ row.provider }}</td>
                <td class="mono">{{ row.calls }}</td>
                <td class="mono" :class="{ down: row.errors }">{{ row.errors }}</td>
                <td class="mono">${{ (row.cost || 0).toFixed(5) }}</td>
              </tr>
              <tr v-if="!usage?.by_provider?.length"><td colspan="4" class="empty">暂无数据</td></tr>
            </tbody>
          </table>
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
          <thead><tr><th>时间</th><th>供应商</th><th>用途</th><th>结果</th><th>耗时</th><th>Tokens</th><th>成本</th><th>错误</th></tr></thead>
          <tbody>
            <tr v-for="log in logs" :key="log.id">
              <td class="mono muted">{{ timeStr(log.ts) }}</td>
              <td>{{ log.provider }}</td>
              <td><span class="tag tag-dim">{{ log.purpose }}</span></td>
              <td><span class="tag" :class="log.ok ? 'tag-long' : 'tag-short'">{{ log.ok ? '成功' : '失败' }}</span></td>
              <td class="mono">{{ log.latency_ms }}ms</td>
              <td class="mono muted">{{ log.prompt_tokens }}/{{ log.completion_tokens }}</td>
              <td class="mono">${{ (log.cost_usd || 0).toFixed(5) }}</td>
              <td class="muted ellipsis" style="max-width: 300px" :title="log.error">{{ log.error || '—' }}</td>
            </tr>
            <tr v-if="!logs.length"><td colspan="8" class="empty">暂无调用日志</td></tr>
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
          <div class="field">
            <span class="label">供应商内模型</span>
            <div class="row" style="gap: 6px">
              <span class="tag" :class="form.model ? 'tag-long' : 'tag-warn'">{{ form.model || '尚未探测' }}</span>
              <button class="btn btn-sm" :disabled="probing" @click="probeModels">{{ probing ? '探测中…' : '探测模型' }}</button>
            </div>
            <span class="hint">添加/编辑供应商时自动探测其模型，不再手工输入模型名。</span>
          </div>
          <div class="field"><span class="label">温度</span><input v-model.number="form.temperature" type="number" step="0.1" min="0" max="2" class="input mono" /></div>
          <div class="field">
            <span class="label">最大输出 tokens</span>
            <input v-model.number="form.max_tokens" type="number" min="64" max="8000" class="input mono" />
            <span class="hint">推理型模型建议 ≥3000；过小会因 finish_reason=length 截断 JSON。</span>
          </div>
          <div class="field">
            <span class="label">思考强度</span>
            <select v-model="form.reasoning_effort" class="select">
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
          <div class="field"><span class="label">超时 (秒)</span><input v-model.number="form.timeout_sec" type="number" min="5" max="300" class="input mono" /></div>
        </div>
        <div class="row" style="gap: 18px">
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: form.json_mode }" @click="form.json_mode = !form.json_mode" />
            <span class="label">请求 JSON 模式</span>
          </div>
          <div class="row" style="gap: 6px">
            <div class="switch" :class="{ on: form.enabled }" @click="form.enabled = !form.enabled" />
            <span class="label">保存后启用（将关闭其他供应商）</span>
          </div>
        </div>
        <div v-if="probe" class="probe">
          <div class="row" style="gap: 8px; font-size: 11px; flex-wrap: wrap">
            <span class="muted">探测地址</span>
            <span class="mono" style="word-break: break-all">{{ probe.endpoint || '—' }}</span>
            <span class="tag" :class="probe.ok ? 'tag-long' : 'tag-warn'">{{ probe.ok ? `${probe.models.length} 个模型` : '探测失败' }}</span>
          </div>
          <div v-if="probe.ok" class="row" style="gap: 6px; flex-wrap: wrap; margin-top: 8px">
            <button v-for="model in probeShown" :key="model.id" class="btn btn-xs" :class="{ 'btn-primary': model.id === form.model }" :title="model.name" @click="form.model = model.id">
              {{ model.id }}
            </button>
            <span v-if="probe.models.length > probeShown.length" class="muted" style="font-size: 11px">等 {{ probe.models.length }} 个，可继续探测</span>
          </div>
          <div v-else class="muted" style="font-size: 11px; color: var(--down); margin-top: 6px">{{ probe.error }}</div>
        </div>
        <div class="hint">Key 使用 Fernet 加密后落库，接口只返回掩码；供应商启用状态同时只允许一家。</div>
      </div>
      <template #footer>
        <button class="btn" @click="showForm = false">取消</button>
        <button class="btn btn-primary" @click="save">保存</button>
      </template>
    </Modal>

    <Modal v-if="modelPicker" :title="`探测模型 · ${modelPicker.provider.name}`" wide @close="modelPicker = null">
      <div class="stack" style="gap: 10px">
        <div class="row" style="gap: 8px; font-size: 11px; flex-wrap: wrap">
          <span class="muted">探测地址</span>
          <span class="mono" style="word-break: break-all">{{ modelPicker.endpoint || '—' }}</span>
          <span class="tag" :class="modelPicker.ok ? 'tag-long' : 'tag-warn'">{{ modelPicker.ok ? `${modelPicker.models.length} 个模型` : '探测失败' }}</span>
        </div>
        <div v-if="!modelPicker.ok" class="muted" style="color: var(--down); font-size: 12px">{{ modelPicker.error }}</div>
        <template v-else>
          <div class="row" style="gap: 6px; flex-wrap: wrap">
            <button v-for="model in modelPicker.models" :key="model.id" class="btn btn-xs" :class="{ 'btn-primary': model.id === modelPicker.provider.model }" @click="pickModel(model)">
              {{ model.id }}
            </button>
          </div>
          <div class="hint">点击任意模型立即切换并保存；当前使用 {{ modelPicker.provider.model || '未选择' }}</div>
        </template>
      </div>
      <template #footer><button class="btn" @click="modelPicker = null">关闭</button></template>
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
