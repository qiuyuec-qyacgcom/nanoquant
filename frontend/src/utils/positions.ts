/** 持仓表分组：主仓在前，救援/对冲子腿紧跟父仓展开。 */

export interface RescueLegLedger {
  qty?: number
  price?: number
  ts?: number
}

export interface PositionLike {
  id: number
  leg_type?: string
  parent_id?: number
  opened_at?: number
  /** 实盘同向救援腿已并入主仓，这里保存分腿账。 */
  rescue_legs?: RescueLegLedger[]
}

export type PositionWithLeg<T extends PositionLike> = T & {
  is_leg: boolean
  leg_label: string
  rescue_legs?: RescueLegLedger[]
}

function isLeg(position: PositionLike): boolean {
  return position.leg_type === 'rescue' || position.leg_type === 'hedge'
}

function legLabel(position: PositionLike): string {
  if (position.leg_type === 'rescue') return '救援'
  if (position.leg_type === 'hedge') return '对冲'
  return ''
}

function byOpenTime<T extends PositionLike>(left: T, right: T): number {
  return (left.opened_at || 0) - (right.opened_at || 0) || left.id - right.id
}

/**
 * 主仓保持原顺序；每个主仓下面按开仓时间挂子腿。
 * 找不到父仓的孤立腿放在末尾，仍然带“救援/对冲”标签，避免被静默隐藏。
 */
export function buildPositionRows<T extends PositionLike>(items: T[]): PositionWithLeg<T>[] {
  const mains = items.filter((item) => !isLeg(item))
  const legs = items.filter(isLeg)
  const children = new Map<number, T[]>()
  for (const leg of legs) {
    const parentId = Number(leg.parent_id || 0)
    const rows = children.get(parentId) || []
    rows.push(leg)
    children.set(parentId, rows)
  }

  const out: PositionWithLeg<T>[] = []
  const seen = new Set<number>()
  for (const main of mains) {
    out.push({ ...main, is_leg: false, leg_label: '' })
    seen.add(main.id)
    for (const child of (children.get(main.id) || []).sort(byOpenTime)) {
      out.push({ ...child, is_leg: true, leg_label: legLabel(child) })
      seen.add(child.id)
    }
  }
  for (const orphan of legs.filter((leg) => !seen.has(leg.id)).sort(byOpenTime)) {
    out.push({ ...orphan, is_leg: true, leg_label: legLabel(orphan) })
  }
  return out
}
