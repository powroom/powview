import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { localTimeHint, pickTemporal, textToValue } from './value-editors'
import type { GridColumn } from './types'

// The browser zone is set for these tests: Central European time, summer time from 30 March to 26 October 2025.
const zoneBefore = process.env.TZ

describe('picking a date or time', () => {
  beforeAll(() => {
    process.env.TZ = 'Europe/Berlin'
  })
  afterAll(() => {
    if (zoneBefore === undefined) delete process.env.TZ
    else process.env.TZ = zoneBefore
  })

  test('a date in summer time gets the summer offset of the browser zone', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '2025-03-01 12:00:00+01', { date: '2025-07-01' })).toBe(
      '2025-07-01 12:00:00+02',
    )
  })

  test('a date in winter time gets the winter offset', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '2025-07-01 12:00:00+02', { date: '2025-01-15' })).toBe(
      '2025-01-15 12:00:00+01',
    )
  })

  test('the offset follows the picked time too', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '2025-07-01 10:00:00.5+02', { time: '08:30:00', frac: '' })).toBe(
      '2025-07-01 08:30:00+02',
    )
    expect(
      pickTemporal('timestamp', 'timestamptz', '2025-07-01 10:00:00+02', { date: '2025-10-26', time: '12:00:00' }),
    ).toBe('2025-10-26 12:00:00+01')
  })

  test('a value without an offset gets the browser zone at the picked date', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '', { date: '2025-07-01', time: '12:00:00' })).toBe(
      '2025-07-01 12:00:00+02',
    )
  })

  test('the fraction of a second is kept on a date pick', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '2025-03-01 12:00:00.919472+01', { date: '2025-07-01' })).toBe(
      '2025-07-01 12:00:00.919472+02',
    )
  })

  test('an offset of another zone stays with the value', () => {
    expect(pickTemporal('timestamp', 'timestamptz', '2025-03-01 12:00:00+07', { date: '2025-07-01' })).toBe(
      '2025-07-01 12:00:00+07',
    )
    expect(pickTemporal('timestamp', 'timestamptz', '2025-03-01 12:00:00+00', { date: '2025-07-01' })).toBe(
      '2025-07-01 12:00:00+00',
    )
  })

  test('a timestamp without a zone gets no offset', () => {
    expect(pickTemporal('timestamp', 'timestamp', '2025-03-01 12:00:00', { date: '2025-07-01' })).toBe(
      '2025-07-01 12:00:00',
    )
  })

  test('the hint names the local time only for an offset of another zone', () => {
    expect(localTimeHint('2025-07-01 12:00:00+02', 'timestamp', 'timestamptz')).toBeNull()
    expect(localTimeHint('2025-07-01 12:00:00+07', 'timestamp', 'timestamptz')).toStartWith('Your time: ')
  })
})

describe('text typed into an editor', () => {
  const flag: GridColumn = { name: 'flag', typeName: 'boolean', kind: 'boolean', nullable: true }
  const flagNew: GridColumn = { ...flag, hasDefault: true }

  test('boolean text is staged as the boolean it names', () => {
    expect(textToValue('tr', flag)).toBe(true)
    expect(textToValue('OFF', flag)).toBe(false)
    expect(textToValue(' 1 ', flag)).toBe(true)
  })

  test('other boolean text stays text, so the validator reports it', () => {
    expect(textToValue('maybe', flag)).toBe('maybe')
    expect(textToValue('o', flag)).toBe('o')
  })

  test('an empty boolean field is NULL, or DEFAULT for a new row', () => {
    expect(textToValue('', flag)).toBeNull()
    expect(textToValue('', flagNew, true)).toEqual({ default: true })
  })
})
