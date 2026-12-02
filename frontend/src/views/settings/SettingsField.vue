<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import type { FieldRow, ModelOption } from './types'
import {
  fromDateTimeLocal,
  isOvernightRange,
  parseQuietHours,
  parseTradingWindows,
  serializeQuietHours,
  serializeTradingWindows,
  shortFieldValue,
  toDateTimeLocal,
  type EditableTimeRange,
  type EditableTimeWindow,
} from '../../utils/timeFields'

const props = defineProps<{
  field: FieldRow
  modelValue: any
  fieldId: string
  focus: boolean
  changed: boolean
  defaultValue?: unknown
  models?: ModelOption[]
  selectedModelId?: number
}>()

const emit = defineEmits<{
  (e: 'update:modelValue', value: any): void
  (e: 'select-model', value: ModelOption): void
}>()

const tagDraft = ref('')
const jsonText = ref('')
const jsonError = ref('')
const numberText = ref('')

const timeWindows = ref<EditableTimeWindow[]>([])
const quietRange = ref<EditableTimeRange | null>(null)

const selectedModel = computed(
  () => (props.models || []).find((model) => model.id === Number(props.selectedModelId || 0)) || null,
)
const isWide = computed(() =>
  ['json', 'roi', 'tags', 'time-windows', 'time-range'].includes(props.field.widget),
)
const defaultText = computed(() => shortFieldValue(props.defaultValue))
const showDefault = computed(
  () =>
    props.defaultValue !== undefined &&
    !['json', 'roi', 'tags', 'time-windows', 'time-range', 'model', 'datetime'].includes(
      props.field.widget,
    ),
)
const differsFromDefault = computed(
  () => JSON.stringify(props.modelValue) !== JSON.stringify(props.defaultValue),
)

function addTag() {
  const raw = tagDraft.value.trim()
  if (!raw) return
  const list: string[] = Array.isArray(props.modelValue) ? [...props.modelValue] : []
  for (const part of raw.split(/[\s,，]+/)) {
    if (part && !list.includes(part)) list.push(part)
  }
  emit('update:modelValue', list)
  tagDraft.value = ''
}

function removeTag(value: string) {
  emit(
    'update:modelValue',
    (props.modelValue || []).filter((v: string) => v !== value),
  )
}

function applyJson() {
  try {
    emit('update:modelValue', JSON.parse(jsonText.value || 'null'))
    jsonError.value = ''
  } catch {
    jsonError.value = 'JSON 格式有误，保存前请修正'
  }
}

watch(
  () => props.modelValue,
  (value) => {
    if (props.field.widget !== 'json') return
    let parsed: any
    try {
      parsed = JSON.parse(jsonText.value || 'null')
    } catch {
      parsed = undefined
    }
    // 自身编辑成功后的回写不再重排文本，保留用户输入原样
    if (JSON.stringify(parsed) === JSON.stringify(value)) return
    jsonText.value = JSON.stringify(value ?? null, null, 2)
    jsonError.value = ''
  },
  { immediate: true },
)

watch(
  () => props.modelValue,
  (value) => {
    if (props.field.widget !== 'number') return
    // 自己输入触发的回写不重排文本，保留 "05"、"5." 等中间输入，避免光标跳动。
    if (
      numberText.value !== '' &&
      value !== null &&
      value !== undefined &&
      Number(numberText.value) === Number(value)
    ) {
      return
    }
    numberText.value = value === null || value === undefined ? '' : String(value)
  },
  { immediate: true },
)

// 时间字段：把后端字符串转成编辑态；外部保存回写后同步，自身 emit 不会造成抖动。
watch(
  () => props.modelValue,
  (value) => {
    if (props.field.widget === 'time-windows') {
      const next = parseTradingWindows(value)
      if (JSON.stringify(next) !== JSON.stringify(timeWindows.value)) timeWindows.value = next
    }
    if (props.field.widget === 'time-range') {
      const next = parseQuietHours(value)
      if (JSON.stringify(next) !== JSON.stringify(quietRange.value)) quietRange.value = next
    }
  },
  { immediate: true },
)

function onNumberInput(event: Event) {
  const raw = (event.target as HTMLInputElement).value
  numberText.value = raw
  // 清空/非法中间态只留在输入框里，不污染待保存草稿，避免提交空字符串。
  if (raw.trim() === '') return
  const num = Number(raw)
  if (Number.isFinite(num)) emit('update:modelValue', num)
}

function onNumberBlur() {
  const raw = numberText.value.trim()
  if (raw !== '' && Number.isFinite(Number(raw))) {
    numberText.value = String(Number(raw))
    return
  }
  numberText.value =
    props.modelValue === null || props.modelValue === undefined ? '' : String(props.modelValue)
}

function onSelectChange(event: Event) {
  emit('update:modelValue', (event.target as HTMLSelectElement).value)
}

function onTextInput(event: Event) {
  emit('update:modelValue', (event.target as HTMLInputElement).value)
}

/* ------------------------------------------------ 交易时段 / 静默时段 */
function emitWindows() {
  emit('update:modelValue', serializeTradingWindows(timeWindows.value))
}

function toggleAllDay(index: number) {
  const row = timeWindows.value[index]
  if (!row) return
  row.allDay = !row.allDay
  if (row.allDay) {
    row.start = '00:00'
    row.end = '24:00'
  } else {
    row.start = '09:00'
    row.end = '18:00'
  }
  emitWindows()
}

function setWindowTime(index: number, side: 'start' | 'end', event: Event) {
  const row = timeWindows.value[index]
  if (!row) return
  const value = (event.target as HTMLInputElement).value
  if (!value) return
  row[side] = value
  row.allDay = false
  emitWindows()
}

function addWindow() {
  if (timeWindows.value.length >= 6) return
  timeWindows.value.push({ start: '09:00', end: '18:00', allDay: false })
  emitWindows()
}

function removeWindow(index: number) {
  timeWindows.value.splice(index, 1)
  if (!timeWindows.value.length) {
    timeWindows.value.push({ start: '00:00', end: '24:00', allDay: true })
  }
  emitWindows()
}

function setQuietTime(side: 'start' | 'end', event: Event) {
  const value = (event.target as HTMLInputElement).value
  if (!value) return
  const current = quietRange.value || { start: '23:00', end: '07:00' }
  quietRange.value = { ...current, [side]: value }
  emit('update:modelValue', serializeQuietHours(quietRange.value))
}

function enableQuiet() {
  quietRange.value = { start: '23:00', end: '07:00' }
  emit('update:modelValue', serializeQuietHours(quietRange.value))
}

function clearQuiet() {
  quietRange.value = null
  emit('update:modelValue', '')
}

/* ------------------------------------------------------- 日期时间 */
function onDateTimeInput(event: Event) {
  emit('update:modelValue', fromDateTimeLocal((event.target as HTMLInputElement).value))
}

function clearDateTime() {
  emit('update:modelValue', '')
}

/* ---------------------------------------------------------- 主模型 */
function onModelChange(event: Event) {
  const id = Number((event.target as HTMLSelectElement).value)
  const model = (props.models || []).find((item) => item.id === id)
  if (model) emit('select-model', model)
  else emit('select-model', { ...emptyModel, id: 0 })
}

const emptyModel: ModelOption = {
  id: 0,
  model: '',
  providerId: 0,
  providerName: '',
  protocol: '',
  baseUrl: '',
  enabled: false,
}

/** 阶梯止盈：两列档位编辑器，保存时仍是 [[分钟, 保证金收益率%], ...] */
function roiRows(): number[][] {
  const raw = props.modelValue
  return Array.isArray(raw) ? raw.map((r: any) => [Number(r?.[0] ?? 0), Number(r?.[1] ?? 0)]) : []
}

function setRoiCell(idx: number, col: 0 | 1, event: Event) {
  const rows = roiRows()
  if (!rows[idx]) return
  const num = Number((event.target as HTMLInputElement).value)
  rows[idx][col] = Number.isFinite(num) ? num : 0
  emit('update:modelValue', rows)
}

function addRoiTier() {
  const rows = roiRows()
  if (rows.length >= 12) return
  const last = rows[rows.length - 1]
  rows.push([
    last ? Math.min(2880, Number(last[0]) + 15) : 0,
    last ? Number(Math.max(0.05, Number(last[1]) * 0.75).toFixed(2)) : 0.8,
  ])
  emit('update:modelValue', rows)
}

function removeRoiTier(idx: number) {
  const rows = roiRows()
  rows.splice(idx, 1)
  emit('update:modelValue', rows)
}

function clearRoiTiers() {
  emit('update:modelValue', [])
}

const MONO_KEYS = new Set(['base_url', 'proxy'])
</script>

<template>
  <div :id="fieldId" class="field-row" :class="{ focus, changed, wide: isWide }">
    <div class="field-meta">
      <div class="field-name-row">
        <div class="field-name" :title="field.key">
          {{ field.label }}
          <span v-if="field.unit" class="field-unit">{{ field.unit }}</span>
        </div>
        <span v-if="showDefault" class="field-default" :class="{ differ: differsFromDefault }">
          默认 {{ defaultText }}
        </span>
        <span v-if="changed" class="field-changed-tag">已改</span>
      </div>
      <div v-if="field.hint" class="field-hint">{{ field.hint }}</div>
    </div>

    <div class="field-ctrl">
      <div v-if="field.widget === 'switch'" class="row" style="gap: 10px">
        <div class="switch" :class="{ on: modelValue }" @click="emit('update:modelValue', !modelValue)" />
        <span class="muted" style="font-size: 11.5px">{{ modelValue ? '开启' : '关闭' }}</span>
      </div>

      <div v-else-if="field.widget === 'seg'" class="seg" role="group">
        <button
          v-for="opt in field.options || []"
          :key="String(opt[0])"
          type="button"
          class="seg-btn"
          :class="{ on: modelValue === opt[0] }"
          @click="emit('update:modelValue', opt[0])"
        >
          {{ opt[1] }}
        </button>
      </div>

      <select v-else-if="field.widget === 'select'" :value="modelValue" class="input" @change="onSelectChange">
        <option v-for="opt in field.options || []" :key="String(opt[0])" :value="opt[0]">{{ opt[1] }}</option>
      </select>

      <div v-else-if="field.widget === 'number'" class="num-wrap">
        <input
          :value="numberText"
          type="number"
          :step="field.step ?? 'any'"
          :min="field.min"
          :max="field.max"
          class="input mono"
          @input="onNumberInput"
          @blur="onNumberBlur"
        />
        <span v-if="field.unit" class="num-unit">{{ field.unit }}</span>
      </div>

      <div v-else-if="field.widget === 'tags'" class="tags-box">
        <span v-for="v in modelValue" :key="v" class="chip">
          {{ v }}<b class="chip-x" @click="removeTag(v)">×</b>
        </span>
        <input
          v-model="tagDraft"
          class="chip-input"
          :placeholder="modelValue?.length ? '继续添加…' : '输入后回车'"
          @keyup.enter="addTag"
          @blur="addTag"
        />
      </div>

      <div v-else-if="field.widget === 'json'" class="stack" style="gap: 4px">
        <textarea
          class="input mono"
          rows="3"
          :value="jsonText"
          @input="jsonText = ($event.target as HTMLTextAreaElement).value"
          @change="applyJson"
        />
        <span v-if="jsonError" class="down" style="font-size: 11px">{{ jsonError }}</span>
      </div>

      <div v-else-if="field.widget === 'roi'" class="roi-editor">
        <div class="roi-head">
          <span>持仓分钟</span>
          <span>盈利达 % 自动平仓</span>
          <span></span>
        </div>
        <div v-for="(tier, idx) in modelValue || []" :key="idx" class="roi-row">
          <input
            type="number" min="0" max="2880" step="1" class="input mono"
            :value="tier[0]"
            @input="setRoiCell(idx, 0, $event)"
          />
          <input
            type="number" min="0" max="50" step="0.05" class="input mono"
            :value="tier[1]"
            @input="setRoiCell(idx, 1, $event)"
          />
          <button class="btn btn-xs btn-danger" title="删除该档" @click="removeRoiTier(idx)">✕</button>
        </div>
        <div v-if="!(modelValue || []).length" class="hint">没有档位 = 关闭按盈利百分比自动平仓</div>
        <div class="row" style="gap: 8px; margin-top: 6px; flex-wrap: wrap">
          <button class="btn btn-xs" :disabled="(modelValue || []).length >= 12" @click="addRoiTier">
            + 添加一档
          </button>
          <button class="btn btn-xs btn-ghost" :disabled="!(modelValue || []).length" @click="clearRoiTiers">
            清空（关闭）
          </button>
          <span class="hint">最多 12 档；保存后自动按分钟升序生效</span>
        </div>
      </div>

      <!-- 交易时段：可视化起止时间，避免手输 HH:MM-HH:MM -->
      <div v-else-if="field.widget === 'time-windows'" class="time-windows">
        <div v-for="(window, index) in timeWindows" :key="index" class="time-window-row">
          <label class="tw-all">
            <input
              type="checkbox"
              :checked="window.allDay"
              @change="toggleAllDay(index)"
            />
            全天
          </label>
          <template v-if="!window.allDay">
            <input
              type="time"
              step="60"
              class="input mono tw-input"
              :value="window.start"
              @input="setWindowTime(index, 'start', $event)"
            />
            <span class="tw-arrow">至</span>
            <input
              type="time"
              step="60"
              class="input mono tw-input"
              :value="window.end"
              @input="setWindowTime(index, 'end', $event)"
            />
            <span v-if="window.end < window.start" class="tag tag-dim">跨夜</span>
          </template>
          <span v-else class="hint">00:00 至次日 00:00，全天开放</span>
          <div class="spacer" />
          <button class="btn btn-xs btn-ghost" title="删除该时段" @click="removeWindow(index)">✕</button>
        </div>
        <div class="row" style="gap: 8px; flex-wrap: wrap; margin-top: 6px">
          <button class="btn btn-xs" :disabled="timeWindows.length >= 6" @click="addWindow">
            + 添加时段
          </button>
          <span class="hint">只在时段内开新仓，持仓管理不受影响；支持跨夜，最多 6 段</span>
        </div>
      </div>

      <!-- 静默时段：空值 = 不静默；起止时间直接选择 -->
      <div v-else-if="field.widget === 'time-range'" class="time-range">
        <div v-if="quietRange" class="time-window-row">
          <input
            type="time"
            step="60"
            class="input mono tw-input"
            :value="quietRange.start"
            @input="setQuietTime('start', $event)"
          />
          <span class="tw-arrow">至</span>
          <input
            type="time"
            step="60"
            class="input mono tw-input"
            :value="quietRange.end"
            @input="setQuietTime('end', $event)"
          />
          <span v-if="isOvernightRange(quietRange)" class="tag tag-dim">跨夜</span>
          <div class="spacer" />
          <button class="btn btn-xs btn-ghost" @click="clearQuiet">清除</button>
        </div>
        <div v-else class="row" style="gap: 8px; flex-wrap: wrap">
          <span class="hint">未设置静默时段（全天正常推送）</span>
          <button class="btn btn-xs" @click="enableQuiet">设置静默时段</button>
        </div>

      </div>

      <!-- 日期时间：原生 datetime-local，避免手输格式 -->
      <div v-else-if="field.widget === 'datetime'" class="datetime-row">
        <input
          type="datetime-local"
          step="1"
          class="input mono"
          :value="toDateTimeLocal(modelValue)"
          @input="onDateTimeInput"
        />
        <button v-if="modelValue" class="btn btn-xs btn-ghost" @click="clearDateTime">清除</button>
        <span v-if="!modelValue" class="hint">留空 = 不限制，复盘全部历史量化单</span>
      </div>

      <!-- 主模型：只显示已添加模型，选择后同时同步供应商与模型 ID -->
      <div v-else-if="field.widget === 'model'" class="stack" style="gap: 5px">
        <select
          v-if="(models || []).length"
          class="input"
          :value="Number(selectedModelId || 0)"
          @change="onModelChange"
        >
          <option :value="0">未选择（回退量化执行）</option>
          <option v-for="model in models" :key="model.id" :value="model.id">
            {{ model.model }} · {{ model.providerName }}{{ model.enabled ? '' : '（已停用）' }}
          </option>
        </select>
        <div v-else class="note" style="margin: 0">
          还没有可用模型：请先到
          <router-link to="/admin/ai/models">AI 治理 → AI 供应商 → 模型接入</router-link>
          探测并添加模型。
        </div>
        <div v-if="selectedModel" class="hint">
          {{ selectedModel.providerName }} · {{ selectedModel.protocol }} · {{ selectedModel.baseUrl }}
        </div>
      </div>

      <input
        v-else
        :value="modelValue ?? ''"
        class="input"
        :class="{ mono: MONO_KEYS.has(field.key) }"
        @input="onTextInput"
      />
    </div>
  </div>
</template>

<style scoped>
.field-row {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
  padding: 11px 12px;
  border: 1px solid var(--line-soft);
  border-radius: 10px;
  background: color-mix(in srgb, var(--panel-2) 42%, transparent);
  transition: border-color var(--dur-1) var(--ease), background var(--dur-1) var(--ease);
}
.field-row:hover {
  border-color: var(--line);
}
.field-row.wide {
  grid-column: 1 / -1;
}

/* 改过但还没保存的字段：左边一条黄线 + "已改"角标，滚动时也能一眼看到 */
.field-row.changed {
  box-shadow: inset 2px 0 0 var(--warn);
  border-color: color-mix(in srgb, var(--warn) 32%, var(--line));
}
.field-changed-tag {
  flex: 0 0 auto;
  padding: 0 4px;
  font-size: 9px;
  font-weight: 400;
  color: var(--warn);
  border: 1px solid rgba(240, 169, 42, 0.35);
  border-radius: 4px;
}
.field-meta {
  min-width: 0;
}
.field-name-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.field-name {
  display: flex;
  align-items: baseline;
  gap: 6px;
  font-size: 12.5px;
  font-weight: 500;
  color: var(--text);
}
.field-unit {
  font-size: 10px;
  color: var(--muted);
  font-family: var(--mono);
  font-weight: 400;
}
.field-default {
  font-size: 9.5px;
  color: var(--dim);
  font-family: var(--mono);
}
.field-default.differ {
  color: var(--warn);
}
.field-hint {
  margin-top: 3px;
  font-size: 10.5px;
  color: var(--muted);
  line-height: 1.55;
}
.field-ctrl {
  min-width: 0;
}
.num-wrap {
  display: flex;
  align-items: center;
  gap: 8px;
}
.num-wrap .input {
  flex: 1;
  min-width: 0;
}
.num-unit {
  font-size: 10.5px;
  color: var(--muted);
  font-family: var(--mono);
  white-space: nowrap;
}
.seg {
  display: inline-flex;
  padding: 3px;
  gap: 3px;
  background: var(--surface-input);
  border: 1px solid var(--line);
  border-radius: 8px;
  flex-wrap: wrap;
}
.seg-btn {
  padding: 5px 11px;
  border: 1px solid transparent;
  border-radius: 6px;
  background: transparent;
  color: var(--text-dim);
  font-size: 11.5px;
  cursor: pointer;
  font-family: var(--sans);
  transition: all 0.15s ease;
}
.seg-btn:hover {
  color: var(--text);
}
.seg-btn.on {
  background: rgba(59, 130, 246, 0.16);
  border-color: rgba(59, 130, 246, 0.4);
  color: #dbe9ff;
}
.tags-box {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  padding: 6px 8px;
  min-height: 38px;
  background: var(--surface-input);
  border: 1px solid var(--line);
  border-radius: 7px;
}
.chip {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 2px 7px;
  border-radius: 5px;
  background: rgba(59, 130, 246, 0.12);
  border: 1px solid rgba(59, 130, 246, 0.28);
  color: #b9d1ff;
  font-size: 11px;
  font-family: var(--mono);
}
.chip-x {
  cursor: pointer;
  color: var(--muted);
  font-weight: 400;
}
.chip-x:hover {
  color: var(--down);
}
.chip-input {
  flex: 1;
  min-width: 90px;
  border: none;
  background: transparent;
  color: var(--text);
  font-size: 11.5px;
  outline: none;
  font-family: var(--mono);
}
@media (max-width: 980px) {
  .field-row {
    grid-column: 1 / -1;
  }
}

/* ------------------------------------------------ 阶梯止盈档位编辑器 */
.roi-editor {
  display: flex;
  flex-direction: column;
  gap: 6px;
  width: 100%;
}
.roi-head,
.roi-row {
  display: grid;
  grid-template-columns: minmax(88px, 1fr) minmax(110px, 1fr) 28px;
  gap: 8px;
  align-items: center;
}
.roi-head {
  font-size: 10.5px;
  color: var(--muted);
}
.roi-row .input {
  padding: 5px 8px;
}
@media (max-width: 560px) {
  .roi-head,
  .roi-row {
    grid-template-columns: minmax(70px, 1fr) minmax(88px, 1fr) 26px;
    gap: 5px;
  }
}

/* ------------------------------------------------ 时间类字段 */
.time-windows,
.time-range {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.time-window-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.tw-input {
  width: 108px;
  padding: 5px 8px;
}
.tw-arrow {
  font-size: 11px;
  color: var(--muted);
}
.tw-all {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  color: var(--text-dim);
  cursor: pointer;
}
.tw-all input {
  accent-color: var(--accent);
}
.datetime-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.datetime-row .input {
  width: auto;
  min-width: 220px;
}

/* 搜索跳转后闪一下，解决"点完不知道跳到哪了" */
.field-row.focus {
  animation: field-flash 2s ease;
}
@keyframes field-flash {
  0%,
  55% {
    background: rgba(59, 130, 246, 0.16);
    box-shadow: inset 2px 0 0 var(--accent);
  }
  100% {
    background: transparent;
    box-shadow: inset 2px 0 0 transparent;
  }
}
</style>