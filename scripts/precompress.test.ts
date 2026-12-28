import { describe, expect, test } from 'bun:test'
import path from 'node:path'
import { PRECOMPRESS_MIN_BYTES, clientDirectory, shouldPrecompress } from './precompress'

describe('shouldPrecompress', () => {
  test('listed extensions over the size floor', () => {
    expect(shouldPrecompress('assets/index-abc.js', PRECOMPRESS_MIN_BYTES + 1)).toBe(true)
    expect(shouldPrecompress('index.HTML', 5000)).toBe(true)
    expect(shouldPrecompress('site.webmanifest', 2000)).toBe(true)
  })

  test('small files, other types and names without an extension are skipped', () => {
    expect(shouldPrecompress('assets/a.js', PRECOMPRESS_MIN_BYTES)).toBe(false)
    expect(shouldPrecompress('logo.png', 90_000)).toBe(false)
    expect(shouldPrecompress('font.woff2', 90_000)).toBe(false)
    expect(shouldPrecompress('LICENSE', 90_000)).toBe(false)
    expect(shouldPrecompress('a.js.gz', 90_000)).toBe(false)
  })
})

describe('clientDirectory', () => {
  const root = path.resolve('/repo')

  test('defaults to dist/spa under the repository root', () => {
    expect(clientDirectory(undefined, root)).toBe(path.join(root, 'dist', 'spa'))
  })

  test('a relative argument is relative to the repository root', () => {
    expect(clientDirectory('build/client', root)).toBe(path.join(root, 'build', 'client'))
  })

  test('an absolute argument stays where it is', () => {
    const elsewhere = path.resolve('/tmp/client-output')
    expect(clientDirectory(elsewhere, root)).toBe(elsewhere)
  })
})
