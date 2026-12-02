export type Widget =
  | 'switch'
  | 'number'
  | 'text'
  | 'seg'
  | 'select'
  | 'tags'
  | 'json'
  | 'roi'
  | 'time-windows'
  | 'time-range'
  | 'datetime'
  | 'model'

export interface FieldMeta {
  label: string
  hint?: string
  unit?: string
  widget?: Widget
  options?: [string | number, string][]
  min?: number
  max?: number
  step?: number
}

export interface FieldRow {
  key: string
  label: string
  hint?: string
  unit?: string
  widget: Widget
  options?: [string | number, string][]
  min?: number
  max?: number
  step?: number
  defaultValue?: unknown
}

export interface ModelOption {
  id: number
  model: string
  providerId: number
  providerName: string
  protocol: string
  baseUrl: string
  enabled: boolean
}

export interface SectionGroup {
  title: string
  hint?: string
  rows: FieldRow[]
}