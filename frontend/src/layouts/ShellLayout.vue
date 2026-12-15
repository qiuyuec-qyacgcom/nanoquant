<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useAppStore } from '../stores/app'
import { useAuthStore } from '../stores/auth'
import { wsUrl, getToken } from '../api/client'
import { fmt, timeStr } from '../utils/format'
import { useSilentRefresh } from '../composables/silentRefresh'
import CommandPalette from '../components/CommandPalette.vue'
import type { CommandItem } from '../components/commandPalette'
import { WORKSPACES, workspaceByPath, workspaceHome } from '../workspaces'

const app = useAppStore()
const auth = useAuthStore()
const route = useRoute()
const router = useRouter()

// 侧边栏只保留工作区入口，页内导航交给 WorkspaceLayout 的页签。
const nav = WORKSPACES
const workspace = computed(() => workspaceByPath(route.path))
const activeWorkspaceId = computed(() => workspace.value?.id)
const workspaceLabel = computed(() => workspace.value?.label || '')
// 页面标题也取自工作区配置，避免路由 meta 与导航清单各写一份。
const pageLabel = computed(
  () => workspace.value?.tabs.find((tab) => tab.path === route.path)?.label,
)

const title = computed(() => pageLabel.value || 'NanoQuant')

const status = computed(() => app.status)
const equity = computed(() => status.value?.account?.equity ?? 0)
const pnl = computed(() => {
  const account = status.value?.account
  if (!account) return 0
  return Number(account.positions || 0) > 0
    ? Number(account.positions_unrealized ?? account.unrealized ?? 0)
    : Number(account.unrealized ?? 0)
})

// 命令面板覆盖到每个页签，输入「工作区 / 页面」都能直达。
const commands: CommandItem[] = WORKSPACES.flatMap((workspace) =>
  workspace.tabs.map((tab) => ({
    label: `${workspace.label} / ${tab.label}`,
    path: tab.path,
    ico: workspace.ico,
  })),
)
const paletteOpen = ref(false)

function openPalette() {
  paletteOpen.value = true
}

function onCommandSelect(path: string) {
  paletteOpen.value = false
  router.push(path)
}

function onGlobalKey(event: KeyboardEvent) {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
    event.preventDefault()
    paletteOpen.value = !paletteOpen.value
  }
}

/** 移动端抽屉：切换路由后自动收起，避免遮挡内容 */
const navOpen = ref(false)
watch(
  () => route.path,
  () => {
    navOpen.value = false
  },
)
// 抽屉展开时锁定背景滚动，收起/卸载时恢复
watch(navOpen, (open) => {
  document.body.style.overflow = open ? 'hidden' : ''
})

let ws: WebSocket | null = null
let wsRetry: number | undefined

async function refresh() {
  await app.loadStatus()
}

useSilentRefresh(refresh, 3000)

async function toggleEngine() {
  if (!status.value) return
  try {
    const next = !status.value.enabled
    if (next) {
      const mode = status.value.mode
      if (!confirm(`确认启动引擎? 当前交易环境: ${mode === 'live' ? '实盘' : '模拟盘'}`)) return
    }
    await app.control({ enabled: next })
    app.notify(next ? '引擎已启动' : '引擎已停止', 'ok')
  } catch (err: any) {
    app.notify(err.message || '操作失败', 'error')
  }
}

async function toggleReverseEntry() {
  if (!status.value) return
  try {
    const next = !status.value.reverse_entry
    await app.control({ reverse_entry: next })
    app.notify(next ? '反向开仓已开启' : '反向开仓已关闭', 'ok')
  } catch (err: any) {
    app.notify(err.message || '操作失败', 'error')
  }
}

function connectWs() {
  try {
    ws = new WebSocket(wsUrl())
    ws.onopen = () => {
      // 连接后首帧鉴权，token 不进 URL（避免进 access log / 浏览器历史）
      ws?.send(JSON.stringify({ type: 'auth', token: getToken() }))
    }
    ws.onmessage = (evt) => {
      try {
        const payload = JSON.parse(evt.data)
        if (payload.type === 'event') {
          const e = payload.data
          if (e.category === 'trade') app.notify(e.message, 'ok')
          if (e.level === 'error') app.notify(e.message, 'error')
          refresh()
        }
      } catch { /* ignore */ }
    }
    ws.onclose = () => {
      wsRetry = window.setTimeout(connectWs, 6000)
    }
  } catch {
    wsRetry = window.setTimeout(connectWs, 8000)
  }
}

function logout() {
  auth.logout()
  router.push('/login')
}

onMounted(async () => {
  window.addEventListener('keydown', onGlobalKey)
  await auth.check()
  if (!Object.keys(app.settings).length) {
    app.loadSettings().catch(() => undefined)
  }
  await refresh()
  connectWs()
})

onBeforeUnmount(() => {
  window.removeEventListener('keydown', onGlobalKey)
  window.clearTimeout(wsRetry)
  ws?.close()
  document.body.style.overflow = ''
})
</script>

<template>
  <div class="shell" :class="{ 'nav-open': navOpen }">
    <div v-if="navOpen" class="drawer-mask" @click="navOpen = false" />
    <aside class="sidebar">
      <button class="drawer-close" type="button" aria-label="关闭菜单" @click="navOpen = false">×</button>
      <div class="brand">
        <div class="brand-mark">N</div>
        <div>
          <div class="brand-name">NanoQuant</div>
          <div class="brand-sub">trading terminal</div>
        </div>
      </div>
      <nav class="nav">
        <div class="nav-group">工作区</div>
        <router-link
          v-for="workspace in nav"
          :key="workspace.id"
          :to="workspaceHome(workspace)"
          class="nav-item"
          :class="{ active: activeWorkspaceId === workspace.id }"
          :title="workspace.hint"
        >
          <span class="ico">{{ workspace.ico }}</span>
          <span>{{ workspace.label }}</span>
        </router-link>
      </nav>
      <router-link to="/" class="nav-item" style="margin: 6px 10px 0">
        <span class="ico">⌂</span>
        <span>返回前台</span>
      </router-link>

      <div class="sidebar-foot">
        <div class="row" style="gap: 6px">
          <span class="dot" :class="status?.running ? (status?.enabled ? 'on' : 'off') : 'err'" />
          <span>{{ status?.running ? (status?.enabled ? '引擎运行中' : '引擎待命') : (status?.enabled ? '引擎已开启但无心跳' : '引擎未运行') }}</span>
        </div>
        <div class="mono" style="margin-top: 6px; font-size: 10px">
          v{{ status?.version || '—' }} · {{ status?.mode === 'live' ? '实盘' : '模拟盘' }} · {{ status?.last_cycle_ms || 0 }}ms
        </div>
      </div>
    </aside>

    <div class="main">
      <header class="topbar">
        <button class="nav-toggle" type="button" aria-label="打开菜单" @click="navOpen = true">☰</button>
        <div>
          <div class="page-title">{{ title }}</div>
          <div class="page-sub">{{ workspaceLabel ? workspaceLabel + ' · ' : '' }}小资金 · 币安 U 本位永续 · 超短线</div>
        </div>
        <div class="topbar-right">
          <button class="command-trigger hide-sm" type="button" @click="openPalette">
            搜索 / 命令 <kbd>⌘K</kbd>
          </button>
          <span class="tag" :class="status?.mode === 'live' ? 'tag-short' : 'tag-long'">
            {{ status?.mode === 'live' ? 'LIVE 实盘' : 'DEMO 模拟盘' }}
          </span>
          <div class="field hide-sm" style="align-items: flex-end; gap: 2px">
            <span class="mono" style="font-size: 14px">{{ fmt(equity, 4) }} USDT</span>
            <span class="mono" style="font-size: 10.5px" :class="pnl >= 0 ? 'up' : 'down'">
              浮盈亏 {{ pnl >= 0 ? '+' : '' }}{{ fmt(pnl, 4) }}
            </span>
          </div>
          <div class="row hide-sm" style="gap: 6px" title="开启后新开仓方向与信号相反，止盈止损自动按反向仓位镜像计算">
            <span class="muted" style="font-size: 10.5px">反向开仓</span>
            <div class="switch" :class="{ on: status?.reverse_entry }" @click="toggleReverseEntry" />
          </div>
          <button class="btn" :class="status?.enabled ? 'btn-danger' : 'btn-primary'" :disabled="!status" @click="toggleEngine">
            {{ status?.enabled ? '停止引擎' : '启动引擎' }}
          </button>
          <button class="btn btn-sm btn-ghost" title="退出登录" @click="logout">退出</button>
        </div>
      </header>

      <main class="content">
        <div v-if="auth.mustChangePassword" class="note error" style="margin-bottom: 12px">
          当前仍是初始密码，后台除改密外的操作都已被拒绝。
          <router-link to="/admin/settings/params" style="text-decoration: underline">去「参数配置 → 安全」修改密码</router-link>
        </div>
        <div v-if="status?.last_error" class="note error" style="margin-bottom: 12px">
          引擎最近错误: {{ status.last_error }}
        </div>
        <div v-if="status?.halted" class="note warn" style="margin-bottom: 12px">
          风控提示: {{ status.halted }}
        </div>
        <router-view />
        <footer class="muted" style="margin-top: 26px; font-size: 10.5px; text-align: center">
          NanoQuant · 仅用于研究与自担风险的交易 · 合约杠杆可能造成本金全部损失 · 最后心跳
          {{ timeStr(status?.last_cycle_ts || 0) }}
        </footer>
      </main>
    </div>
    <CommandPalette
      :open="paletteOpen"
      :items="commands"
      @close="paletteOpen = false"
      @select="onCommandSelect"
    />
  </div>
</template>
