<script setup lang="ts">
import SettingsField from './SettingsField.vue'
import type { ModelOption, SectionGroup } from './types'

defineProps<{
  section: SectionGroup
  draft: Record<string, any>
  changedKeys: string[]
  focusKey: string
  groupId: string
  defaults?: Record<string, any>
  models?: ModelOption[]
  selectedModelId?: number
}>()

const emit = defineEmits<{
  (e: 'update', key: string, value: any): void
  (e: 'select-model', value: ModelOption): void
}>()
</script>

<template>
  <section class="settings-section panel">
    <header class="panel-hd settings-section-hd">
      <div class="settings-section-copy">
        <span class="panel-title">{{ section.title }}</span>
        <span v-if="section.hint" class="settings-section-hint">{{ section.hint }}</span>
      </div>
      <span v-if="section.rows.length" class="tag tag-dim">{{ section.rows.length }} 项</span>
    </header>

    <div v-if="section.rows.length" class="panel-body">
      <div class="field-grid">
        <SettingsField
          v-for="f in section.rows"
          :key="f.key"
          :field="f"
          :model-value="draft[f.key]"
          :field-id="`fld-${groupId}-${f.key}`"
          :focus="focusKey === f.key"
          :changed="changedKeys.includes(f.key) || (f.widget === 'model' && changedKeys.includes('model_id'))"
          :default-value="f.defaultValue"
          :models="models"
          :selected-model-id="selectedModelId"
          @update:model-value="(v) => emit('update', f.key, v)"
          @select-model="(m) => emit('select-model', m)"
        />
      </div>
    </div>
    <div v-else class="panel-body settings-section-empty">
      <span class="hint">该区块当前无需配置字段，状态与入口见上方说明。</span>
    </div>
  </section>
</template>

<style scoped>
.settings-section {
  overflow: hidden;
}
.settings-section-hd {
  align-items: flex-start;
  gap: 12px;
}
.settings-section-copy {
  display: flex;
  flex-direction: column;
  gap: 3px;
  min-width: 0;
}
.settings-section-hint {
  font-size: 10.5px;
  color: var(--muted);
  line-height: 1.6;
  max-width: 920px;
}
.field-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 10px;
}
.settings-section-empty {
  padding-top: 10px;
  padding-bottom: 12px;
}
@media (max-width: 980px) {
  .field-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}
</style>