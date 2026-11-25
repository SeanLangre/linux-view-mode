import { afterEach, expect, it, vi } from 'vitest'
import { addHistory, loadHistory } from './history'

afterEach(() => vi.unstubAllGlobals())

it('keeps watched streamers per profile, newest first, without duplicates', () => {
  const storage = new Map<string, string>()
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
  })
  addHistory({ login: 'a', name: 'A', art: '', at: 1 }, 'guest')
  addHistory({ login: 'b', name: 'B', art: '', at: 2 }, 'guest')
  addHistory({ login: 'a', name: 'A', art: 'x', at: 3 }, 'guest')
  addHistory({ login: 'c', name: 'C', art: '', at: 4 }, 'alice')
  expect(loadHistory('guest').map((h) => h.login)).toEqual(['a', 'b'])
  expect(loadHistory('alice').map((h) => h.login)).toEqual(['c'])
})
