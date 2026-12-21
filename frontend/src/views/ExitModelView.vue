<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api } from '../api/client'

const health = ref<any>(null)
const decisions = ref<any[]>([])
const loading = ref(false)
const error = ref('')
const actionMsg = ref('')

async function approve() {
  if (!health.value?.version) return
  actionMsg.value = ''
  try {
    const r = await api<any>('/exit_model/approve', {
      method: 'POST',
      body: JSON.stringify({ version: health.value.version }),
    })
    actionMsg.value = r?.ok ? `已审批并激活 ${health.value.version}` : `审批失败: ${r?.error || '未知错误'}`
    await load()
  } catch (e: any) {
    actionMsg.value = e?.message || '审批失败'
  }
}

async function rollback() {
  actionMsg.value = ''
  try {
    const r = await api<any>('/exit_model/rollback', {
      method: 'POST',
      body: JSON.stringify({ reason: 'manual_rollback' }),
    })
    actionMsg.value = r?.ok ? '已回滚到上一版本' : `回滚失败: ${r?.error || '未知错误'}`
    await load()
  } catch (e: any) {
    actionMsg.value = e?.message || '回滚失败'
  }
}

async function load() {
  loading.value = true
  error.value = ''
  try {
    const [h, d] = await Promise.all([
      api<any>('/exit_model/health'),
      api<any>('/exit_model/decisions?limit=100'),
    ])
    health.value = h
    decisions.value = Array.isArray(d?.items) ? d.items : []
  } catch (e: any) {
    error.value = e?.message || '加载失败'
  } finally {
    loading.value = false
  }
}

onMounted(load)
</script>

<template>
  <section class="exit-model-page">
    <header class="head">
      <h2>平仓模型 NQ-Exit</h2>
      <button type="button" :disabled="loading" @click="load">{{ loading ? '加载中…' : '刷新' }}</button>
      <button type="button" :disabled="loading || !health" @click="approve">审批并激活</button>
      <button type="button" :disabled="loading" @click="rollback">回滚上一版本</button>
    </header>
    <p v-if="actionMsg" class="msg">{{ actionMsg }}</p>
    <p v-if="error" class="err">{{ error }}</p>
    <div v-if="health" class="cards">
      <div><b>模式</b><span>{{ health.mode }}</span></div>
      <div><b>版本</b><span>{{ health.version }}</span></div>
      <div><b>模型可用</b><span>{{ health.model_available ? '是' : '否' }}</span></div>
      <div><b>健康级别</b><span>{{ health.health?.level }}</span></div>
      <div><b>决策数</b><span>{{ health.decisions }}</span></div>
      <div><b>错误数</b><span>{{ health.errors }}</span></div>
      <div><b>最近延迟 ms</b><span>{{ health.health?.last_latency_ms }}</span></div>
      <div><b>数据年龄 ms</b><span>{{ health.health?.data_age_ms ?? '待机（无持仓）' }}</span></div>
      <div><b>持仓/已监控</b><span>{{ health.health?.open_positions }} / {{ health.health?.monitored_positions }}</span></div>
      <div v-if="health.model_error" class="wide"><b>模型错误</b><span>{{ health.model_error }}</span></div>
    </div>
    <h3>最近决策</h3>
    <table>
      <thead>
        <tr>
          <th>时间</th><th>模式</th><th>标的</th><th>方向</th><th>动作</th>
          <th>p_hold</th><th>p_reduce</th><th>p_close</th><th>置信</th><th>延迟ms</th><th>状态</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="d in decisions" :key="d.decision_id">
          <td>{{ new Date(d.ts_ms).toLocaleString() }}</td>
          <td>{{ d.mode }}</td>
          <td>{{ d.symbol }}</td>
          <td>{{ d.side }}</td>
          <td>{{ d.action }}</td>
          <td>{{ Number(d.p_hold).toFixed(3) }}</td>
          <td>{{ Number(d.p_reduce).toFixed(3) }}</td>
          <td>{{ Number(d.p_close).toFixed(3) }}</td>
          <td>{{ (d.reduce_fraction ?? 0).toFixed(2) }}</td>
          <td>{{ Number(d.latency_ms).toFixed(2) }}</td>
          <td>{{ d.execution_status }} {{ d.error }}</td>
        </tr>
        <tr v-if="!decisions.length"><td colspan="11">暂无决策</td></tr>
      </tbody>
    </table>
  </section>
</template>

<style scoped>
.exit-model-page { padding: 16px; }
.head { display: flex; align-items: center; justify-content: space-between; }
.cards { display: grid; grid-template-columns: repeat(auto-fill, minmax(180px, 1fr)); gap: 10px; margin: 12px 0; }
.cards > div { border: 1px solid #2a2f3a; border-radius: 8px; padding: 10px; display: flex; flex-direction: column; gap: 4px; }
.cards .wide { grid-column: 1 / -1; }
.cards b { opacity: 0.7; font-weight: 500; font-size: 12px; }
table { width: 100%; border-collapse: collapse; font-size: 12px; }
th, td { border-bottom: 1px solid #2a2f3a; padding: 6px 8px; text-align: left; white-space: nowrap; }
.err { color: #e66; }
</style>
