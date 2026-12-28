import { expect, test } from 'bun:test'
import pkg from '../../package.json'
import { APP_VERSION } from './version'

test('the app version is the version in package.json', () => {
  expect(APP_VERSION).toBe(pkg.version)
})
