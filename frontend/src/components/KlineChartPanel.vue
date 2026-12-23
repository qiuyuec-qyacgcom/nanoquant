<script setup lang="ts">
/**
 * klinecharts 封装 (与 astra-quant-agent 的 ChartWorkstation 同款图表库)
 * ---------------------------------------------------------------------
 * - 自带十字光标 / 缩放 / 拖动 / 指标计算;
 * - 增量刷新: 同一根蜡烛只 updateData, 出现新蜡烛才 applyNewData,
 *   并在全量重建后恢复缩放级别, 避免每 3 秒把用户视角重置。
 */
import { onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { LineType, dispose, init, type Chart } from 'klinecharts'
import type { Candle } from '../types/candle'
import type { PublicPosition } from '../api/public'

const props = withDefaults(
  defineProps<{
    items: Candle[]
    height?: string
    /** 主图指标: MA / EMA / BOLL / NONE */
    main?: string
    /** 副图指标: VOL / MACD / RSI / NONE */
    sub?: string
    /** 持仓价格线：止盈/止损/入场（脱敏后的公开持仓）。null 表示该标的无持仓。 */
    position?: PublicPosition | null
  }>(),
  { height: '430px', main: 'MA', sub: 'VOL', position: null }
)

const emit = defineEmits<{ (e: 'ready', chart: Chart): void }>()

const el = ref<HTMLDivElement | null>(null)
let chart: Chart | null = null
let observer: ResizeObserver | null = null
let rendered = { length: 0, first: 0 }

function cssVar(name: string, fallback: string): string {
  const value = getComputedStyle(document.documentElement).getPropertyValue(name).trim()
  return value || fallback
}

/** 图表样式统一读取全局 CSS 变量。 */
function chartStyles(): Record<string, any> {
  const line = cssVar('--line', 'rgba(255,255,255,0.10)')
  const lineStrong = cssVar('--line-strong', 'rgba(255,255,255,0.18)')
  const text = cssVar('--text', '#f4f4f5')
  const muted = cssVar('--muted', '#a1a1aa')
  const panel = cssVar('--panel', '#111113')
  const panel3 = cssVar('--panel-3', '#222226')
  const up = cssVar('--up', '#2ee6a6')
  const down = cssVar('--down', '#ff6b6b')
  return {
    grid: {
      horizontal: { color: line },
      vertical: { color: line },
    },
    candle: {
      bar: {
        upColor: up,
        downColor: down,
        noChangeColor: muted,
        upBorderColor: up,
        downBorderColor: down,
        upWickColor: up,
        downWickColor: down,
      },
      priceMark: {
        high: { text: { color: text } },
        low: { text: { color: text } },
        last: {
          text: { color: panel },
          line: { style: 'dashed' },
        },
      },
      tooltip: {
        text: { color: text, size: 11 },
        rect: {
          color: panel,
          borderColor: lineStrong,
          borderSize: 1,
          borderRadius: 4,
        },
      },
    },
    indicator: {
      lines: [{ color: cssVar('--warn', '#f2c94c') }, { color: cssVar('--accent-2', '#56ccf2') }, { color: cssVar('--accent', '#bb6bd9') }],
      tooltip: { text: { color: muted, size: 11 } },
      lastValueMark: { text: { color: text } },
    },
    xAxis: {
      axisLine: { color: lineStrong },
      tickLine: { color: lineStrong },
      tickText: { color: muted, size: 10 },
    },
    yAxis: {
      axisLine: { color: lineStrong },
      tickLine: { color: lineStrong },
      tickText: { color: muted, size: 10 },
    },
    separator: { color: lineStrong },
    crosshair: {
      horizontal: {
        line: { color: lineStrong },
        text: { backgroundColor: panel3, color: text },
      },
      vertical: {
        line: { color: lineStrong },
        text: { backgroundColor: panel3, color: text },
      },
    },
  }
}

function toData(items: Candle[]) {
  return items.map((c) => ({
    timestamp: c.t,
    open: c.o,
    high: c.h,
    low: c.l,
    close: c.c,
    volume: c.v,
    turnover: c.v * c.c,
  }))
}

/** klinecharts 默认价格精度是 2 位小数：ONE/JCT 这类 0.001~0.01 的币会被显示成 0.00，
 *  坐标轴也按 0.01 步长展开，看起来像一条直线。按最近价格自动定精度。 */
function pricePrecisionOf(items: Candle[]): number {
  const prices = items
    .slice(-120)
    .map((c) => Math.abs(Number(c.c)))
    .filter((v) => v > 0)
  if (!prices.length) return 2
  const min = Math.min(...prices)
  return Math.min(8, Math.max(2, Math.ceil(-Math.log10(min)) + 2))
}

let appliedPrecision = -1

function applyPrecision() {
  if (!chart) return
  const digits = pricePrecisionOf(props.items || [])
  if (digits === appliedPrecision) return
  appliedPrecision = digits
  chart.setPriceVolumePrecision(digits, 2)
}

function restoreViewport() {
  const space = (chart as any).getBarSpace?.()
  const offset = (chart as any).getOffsetRightDistance?.()
  return () => {
    if (typeof space === 'number' && (chart as any).setBarSpace) (chart as any).setBarSpace(space)
    if (typeof offset === 'number' && (chart as any).setOffsetRightDistance) {
      (chart as any).setOffsetRightDistance(offset)
    }
  }
}

function syncData() {
  if (!chart) return
  const items = props.items || []
  applyPrecision()
  if (!items.length) {
    chart.applyNewData([])
    rendered = { length: 0, first: 0 }
    return
  }
  const data = toData(items)
  const appended =
    rendered.length > 0 && items.length === rendered.length + 1 && items[0].t === rendered.first
  const replaced =
    rendered.length > 0 && items.length === rendered.length && items[0].t === rendered.first

  if (appended) {
    // 新一根蜡烛: 优先增量追加, 若图表库不支持追加再全量重建并恢复视角
    chart.updateData(data[data.length - 1])
    const size = (chart as any).getDataList?.().length ?? items.length
    if (size < items.length) {
      const restore = restoreViewport()
      chart.applyNewData(data)
      restore()
    }
  } else if (replaced) {
    // 未收盘蜡烛更新: 只更新最后一根, 保持缩放与滚动位置
    chart.updateData(data[data.length - 1])
  } else {
    // 首次加载 / 切标的 / 切周期: 全量重建
    chart.applyNewData(data)
  }
  rendered = { length: items.length, first: items[0].t }
  syncPriceLines()
}

// ---- 持仓价格线（止盈/止损/入场）：klinecharts priceLine overlay ----------------
let priceLineIds: string[] = []

function clearPriceLines() {
  if (!chart || !priceLineIds.length) return
  for (const id of priceLineIds) chart.removeOverlay({ id })
  priceLineIds = []
}

function syncPriceLines() {
  if (!chart) return
  clearPriceLines()
  const pos = props.position
  const items = props.items || []
  if (!pos || !items.length) return
  const timestamp = items[items.length - 1].t
  const up = cssVar('--up', '#2ee6a6')
  const down = cssVar('--down', '#ff6b6b')
  const muted = cssVar('--muted', '#a1a1aa')
  const panel = cssVar('--panel', '#111113')
  const addLine = (value: number, color: string) => {
    if (!Number.isFinite(value) || value <= 0) return
    const id = chart!.createOverlay({
      name: 'priceLine',
      points: [{ timestamp, value }],
      lock: true,
      styles: {
        line: { color, size: 1, style: LineType.Dashed },
        text: { color, size: 10, backgroundColor: panel, paddingLeft: 2, paddingRight: 2, paddingTop: 1, paddingBottom: 1 },
      },
    })
    if (typeof id === 'string') priceLineIds.push(id)
  }
  addLine(pos.entry_price, muted)
  addLine(pos.tp_price, up)
  addLine(pos.sl_price, down)
}

function buildChart() {
  if (!el.value) return
  chart = init(el.value, { styles: chartStyles() })
  if (!chart) return
  appliedPrecision = -1 // 新实例必须重新设一次精度
  if (props.main && props.main !== 'NONE') {
    chart.createIndicator(props.main, false, { id: 'candle_pane' })
  }
  if (props.sub && props.sub !== 'NONE') {
    chart.createIndicator(props.sub, true, { id: `${props.sub.toLowerCase()}_pane`, height: 78 })
  }
  ;(el.value as any).__chart = chart
  rendered = { length: 0, first: 0 }
  syncData()
  emit('ready', chart)
}

onMounted(() => {
  if (!el.value) return
  buildChart()
  observer = new ResizeObserver(() => chart?.resize())
  observer.observe(el.value)
})

onBeforeUnmount(() => {
  priceLineIds = []
  observer?.disconnect()
  observer = null
  if (el.value) {
    delete (el.value as any).__chart
    dispose(el.value)
  }
  chart = null
})

watch(() => props.items, syncData)
watch(() => props.position, syncPriceLines, { deep: true })
</script>

<template>
  <div ref="el" class="kline-panel" :style="{ height }" />
</template>

<style scoped>
.kline-panel {
  width: 100%;
  border-radius: 8px;
  border: 1px solid var(--line);
  background: var(--panel);
  overflow: hidden;
}
</style>
