import { describe, expect, test } from 'bun:test'
import { looksLikePrivateKey, shortenMiddle } from './ssh'

describe('looksLikePrivateKey', () => {
  test('recognises PEM and OpenSSH key text', () => {
    expect(looksLikePrivateKey('-----BEGIN RSA PRIVATE KEY-----')).toBe(true)
    expect(looksLikePrivateKey('-----BEGIN OPENSSH PRIVATE KEY-----')).toBe(true)
    expect(looksLikePrivateKey('ssh-ed25519 AAAA user@host')).toBe(false)
  })
})

describe('shortenMiddle', () => {
  test('keeps short text as it is', () => {
    expect(shortenMiddle('SHA256:abc')).toBe('SHA256:abc')
  })

  test('cuts the middle of a long fingerprint', () => {
    expect(shortenMiddle('SHA256:abcdefghijklmnopqrstuvwxyz0123456789', 6)).toBe('SHA256…456789')
  })
})
