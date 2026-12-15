import { describe, expect, it } from 'vitest'
import { activeOrders, distancePct, isActiveOrder, isMakerOrder, orderPurposeLabel, positionLimitText, protectionForPosition, protectionStatus, protectionTagClass } from './dashboard'

describe('dashboard helpers', () => {
  it('filters final order statuses out of active orders', () => {
    const orders = [
      { id: 1, status: 'FILLED' },
      { id: 2, status: 'CANCELED' },
      { id: 3, status: 'CANCELLED' },
      { id: 4, status: 'EXPIRED' },
      { id: 5, status: 'REJECTED' },
    ]
    expect(activeOrders(orders)).toEqual([])
  })

  it('keeps pending and unknown statuses', () => {
    const orders = [
      { id: 1, status: 'NEW' },
      { id: 2, status: 'ACCEPTED' },
      { id: 3, status: 'PARTIALLY_FILLED' },
      { id: 4, status: 'UNKNOWN' },
      { id: 5, status: 'SUBMITTING' },
    ]
    expect(activeOrders(orders).map((order) => order.id)).toEqual([1, 2, 3, 4, 5])
  })

  it('treats missing status as active instead of hiding it', () => {
    expect(isActiveOrder({})).toBe(true)
  })

  it('maps order purposes to Chinese labels', () => {
    expect(orderPurposeLabel('entry')).toBe('开仓')
    expect(orderPurposeLabel('stop_loss')).toBe('止损')
    expect(orderPurposeLabel('take_profit')).toBe('止盈')
    expect(orderPurposeLabel('custom')).toBe('custom')
    expect(orderPurposeLabel()).toBe('--')
  })

  it('selects only maker limit orders', () => {
    const orders = [
      { id: 1, order_type: 'LIMIT' },
      { id: 2, order_type: 'MARKET' },
      { id: 3, order_type: 'STOP_MARKET' },
      { id: 4, order_type: 'LIMIT_POST_ONLY' },
      { id: 5, order_type: 'POST_ONLY' },
      { id: 6 },
    ]
    expect(orders.filter(isMakerOrder).map((order) => order.id)).toEqual([1, 4, 5])
  })

  it('computes absolute distance from mark to trigger', () => {
    expect(distancePct(100, 102)).toBeCloseTo(2)
    expect(distancePct(100, 98)).toBeCloseTo(2)
    expect(distancePct(0, 102)).toBeNull()
    expect(distancePct(100, 0)).toBeNull()
  })

  it('labels a stop-only trend position as ROI take-profit instead of partial protection', () => {
    expect(protectionStatus({ tp_mode: 'roi', sl_price: 95 }, { trigger_price: 95 })).toBe('止损已挂（ROI 止盈）')
    expect(protectionStatus({ tp_mode: 'roi', sl_price: 95 })).toBe('未挂')
    expect(protectionStatus({ tp_mode: 'exchange', tp_price: 110 }, { trigger_price: 95 })).toBe('部分')
    expect(protectionStatus({ tp_mode: 'exchange' }, { trigger_price: 95 }, { trigger_price: 110 })).toBe('已挂')
    expect(protectionTagClass('止损已挂（ROI 止盈）')).toBe('tag-long')
    expect(protectionTagClass('部分')).toBe('tag-warn')
    expect(protectionTagClass('未挂')).toBe('tag-dim')
  })

  it('matches exchange protection orders by symbol and close side', () => {
    const protections = [
      { symbol: 'BTCUSDT', side: 'SELL', type: 'STOP_MARKET', trigger_price: 95 },
      { symbol: 'BTCUSDT', side: 'SELL', type: 'TAKE_PROFIT_MARKET', trigger_price: 110 },
      { symbol: 'BTCUSDT', side: 'BUY', type: 'STOP_MARKET', trigger_price: 105 },
    ]
    const long = protectionForPosition({ symbol: 'BTCUSDT', side: 'long' }, protections)
    expect(long.stop?.trigger_price).toBe(95)
    expect(long.takeProfit?.trigger_price).toBe(110)
    const missing = protectionForPosition({ symbol: 'ETHUSDT', side: 'short' }, protections)
    expect(missing.stop).toBeUndefined()
    expect(missing.takeProfit).toBeUndefined()
  })
  it('shows the real position limit and never fakes one', () => {
    expect(positionLimitText({ max_positions: 2 })).toBe('2')
    expect(positionLimitText({ max_positions: 0 })).toBe('')
    expect(positionLimitText({})).toBe('')
    expect(positionLimitText(null)).toBe('')
  })
})