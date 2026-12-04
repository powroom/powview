import { afterAll, describe, expect, test } from 'bun:test'
import { createHash } from 'node:crypto'
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { createServer, type Server } from 'node:http'
import { tmpdir } from 'node:os'
import path from 'node:path'
import {
  binaryAsset,
  binaryCachePath,
  binaryReleaseUrl,
  checksumFor,
  childEnv,
  cliCommand,
  cliEnv,
  compareVersions,
  findAllOnPath,
  helpText,
  latestRegistryVersion,
  missingPgTools,
  parseArgs,
  parsePortFlag,
  pgToolsNotice,
  resolveBinary,
  resolveDataDir,
  serveCommand,
  serveSettings,
  serverUrl,
  supportedBinaryPlatforms,
  updateCheckOn,
  updateNotice,
  waitForServer,
  type FetchLike,
  type ParsedArgs,
  type ServeOptions,
} from './lib/launcher.mjs'

const HOME = '/home/tester'
const VERSION = '0.1.11'
const LINUX_ASSET = 'powview-linux-x64'
const NO_OPTIONS: ServeOptions = { port: undefined, host: undefined, dataDir: undefined, open: true, yes: false }

const tempDirs: string[] = []
const servers: Server[] = []

afterAll(async () => {
  await Promise.all(
    servers.map(
      (server) =>
        new Promise<void>((resolve) => {
          const closeable = server as Server & { closeAllConnections?: () => void }
          closeable.closeAllConnections?.()
          server.close(() => resolve())
        }),
    ),
  )
  for (const dir of tempDirs) rmSync(dir, { recursive: true, force: true })
})

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), 'powview-launcher-test-'))
  tempDirs.push(dir)
  return dir
}

function sha256(content: Buffer): string {
  return createHash('sha256').update(content).digest('hex')
}

function sumsFor(asset: string, content: Buffer): string {
  return `0000000000000000000000000000000000000000000000000000000000000000  README.md\n${sha256(content)}  ${asset}\n`
}

interface ReleaseFixture {
  baseUrl: string
  hits: string[]
}

/** A local release mirror. `sums` and `binary` are null when that asset should answer 404. */
async function releaseFixture({
  sums,
  binary,
}: {
  sums: string | null
  binary: Buffer | null
}): Promise<ReleaseFixture> {
  const hits: string[] = []
  const server = createServer((request, response) => {
    const url = request.url ?? '/'
    hits.push(url)
    if (url.endsWith('/SHA256SUMS')) {
      if (sums === null) {
        response.writeHead(404).end('not found')
        return
      }
      response.writeHead(200, { 'content-type': 'text/plain' }).end(sums)
      return
    }
    if (url.endsWith(`/${LINUX_ASSET}`)) {
      if (binary === null) {
        response.writeHead(404).end('not found')
        return
      }
      response.writeHead(200, { 'content-type': 'application/octet-stream' }).end(binary)
      return
    }
    response.writeHead(404).end('not found')
  })
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  servers.push(server)
  const address = server.address()
  if (address === null || typeof address === 'string') throw new Error('the test server has no port')
  return { baseUrl: `http://127.0.0.1:${address.port}/download`, hits }
}

const mustNotFetch: FetchLike = async () => {
  throw new Error('the test must not use the network')
}

async function rejectionMessage(promise: Promise<unknown>): Promise<string> {
  try {
    await promise
  } catch (error) {
    return error instanceof Error ? error.message : String(error)
  }
  return ''
}

describe('parseArgs', () => {
  test('no command starts the server with default options', () => {
    expect(parseArgs([])).toEqual({ mode: 'serve', options: NO_OPTIONS })
  })

  test('start and serve are the same as no command, with flags', () => {
    const expected: ParsedArgs = {
      mode: 'serve',
      options: { port: 4000, host: '0.0.0.0', dataDir: '/srv/powview', open: false, yes: true },
    }
    expect(
      parseArgs(['start', '--port', '4000', '--host=0.0.0.0', '--data-dir', '/srv/powview', '--no-open', '-y']),
    ).toEqual(expected)
    expect(
      parseArgs(['serve', '--port=4000', '--host', '0.0.0.0', '--data-dir=/srv/powview', '--no-open', '--yes']),
    ).toEqual(expected)
  })

  test('flags without a command start the server', () => {
    expect(parseArgs(['--port', '3399', '--no-open'])).toEqual({
      mode: 'serve',
      options: { ...NO_OPTIONS, port: 3399, open: false },
    })
  })

  test('other commands are passed on to the native binary, unchanged', () => {
    expect(parseArgs(['status', '--json'])).toEqual({ mode: 'cli', args: ['status', '--json'] })
    expect(parseArgs(['help'])).toEqual({ mode: 'cli', args: ['help'] })
    expect(parseArgs(['status', '--help'])).toEqual({ mode: 'cli', args: ['status', '--help'] })
    expect(parseArgs(['conn', 'list'])).toEqual({ mode: 'cli', args: ['conn', 'list'] })
  })

  test('help and version', () => {
    expect(parseArgs(['--help'])).toEqual({ mode: 'help' })
    expect(parseArgs(['-h'])).toEqual({ mode: 'help' })
    expect(parseArgs(['start', '--help'])).toEqual({ mode: 'help' })
    expect(parseArgs(['--version'])).toEqual({ mode: 'version' })
    expect(parseArgs(['-v'])).toEqual({ mode: 'version' })
  })

  test('bad ports, missing values and unknown flags are errors', () => {
    expect(parseArgs(['--port', '70000']).mode).toBe('error')
    expect(parseArgs(['--port', 'abc']).mode).toBe('error')
    expect(parseArgs(['--port']).mode).toBe('error')
    expect(parseArgs(['--port', '--no-open']).mode).toBe('error')
    expect(parseArgs(['--host=']).mode).toBe('error')
    expect(parseArgs(['--data-dir', '']).mode).toBe('error')
    expect(parseArgs(['--frobnicate']).mode).toBe('error')
  })
})

describe('parsePortFlag', () => {
  test('accepts whole numbers from 1 to 65535', () => {
    expect(parsePortFlag('1')).toBe(1)
    expect(parsePortFlag('65535')).toBe(65535)
    expect(parsePortFlag(' 3333 ')).toBe(3333)
  })

  test('rejects everything else', () => {
    for (const value of ['0', '65536', '3.5', '-1', '', 'abc', undefined]) {
      expect(parsePortFlag(value)).toBeNull()
    }
  })
})

describe('versions', () => {
  test('compares numeric parts, not text', () => {
    expect(compareVersions('1.4.4', '1.4.4')).toBe(0)
    expect(compareVersions('1.4.3', '1.4.4')).toBe(-1)
    expect(compareVersions('1.10.0', '1.4.4')).toBe(1)
    expect(compareVersions('v1.4.5', '1.4.4')).toBe(1)
    expect(compareVersions('nope', '1.4.4')).toBeNull()
  })
})

describe('data folder and settings', () => {
  test('defaults to ~/.powview', () => {
    expect(resolveDataDir({ flag: undefined, env: {}, homeDir: HOME, platform: 'linux' })).toBe('/home/tester/.powview')
  })

  test('POWVIEW_DATA_DIR is used when no flag is given, and an empty value counts as unset', () => {
    expect(
      resolveDataDir({ flag: undefined, env: { POWVIEW_DATA_DIR: '/data' }, homeDir: HOME, platform: 'linux' }),
    ).toBe('/data')
    expect(resolveDataDir({ flag: undefined, env: { POWVIEW_DATA_DIR: '' }, homeDir: HOME, platform: 'linux' })).toBe(
      '/home/tester/.powview',
    )
  })

  test('the flag wins over the environment variable', () => {
    expect(
      resolveDataDir({ flag: '/flag', env: { POWVIEW_DATA_DIR: '/data' }, homeDir: HOME, platform: 'linux' }),
    ).toBe('/flag')
  })

  test('a leading ~ means the home folder, and relative paths become absolute', () => {
    expect(resolveDataDir({ flag: '~/db', env: {}, homeDir: HOME, platform: 'linux' })).toBe('/home/tester/db')
    expect(resolveDataDir({ flag: 'rel', env: {}, homeDir: HOME, platform: 'linux' })).toBe(path.posix.resolve('rel'))
  })

  test('Windows paths use backslashes', () => {
    expect(resolveDataDir({ flag: undefined, env: {}, homeDir: 'C:\\Users\\Ana', platform: 'win32' })).toBe(
      'C:\\Users\\Ana\\.powview',
    )
  })

  test('flags win over environment variables, which win over defaults', () => {
    const env = { PORT: '4000', HOST: '0.0.0.0', POWVIEW_DATA_DIR: '/env-data' }
    expect(serveSettings({ options: NO_OPTIONS, env, homeDir: HOME, platform: 'linux' })).toEqual({
      port: '4000',
      host: '0.0.0.0',
      dataDir: '/env-data',
      open: true,
      yes: false,
    })
    expect(
      serveSettings({
        options: { ...NO_OPTIONS, port: 3399, host: '127.0.0.1', dataDir: '/flag-data' },
        env,
        homeDir: HOME,
        platform: 'linux',
      }),
    ).toEqual({ port: '3399', host: '127.0.0.1', dataDir: '/flag-data', open: true, yes: false })
    expect(serveSettings({ options: NO_OPTIONS, env: {}, homeDir: HOME, platform: 'linux' })).toMatchObject({
      port: '3333',
      host: '127.0.0.1',
      dataDir: '/home/tester/.powview',
    })
  })

  test('the child process gets POWVIEW_DATA_DIR and keeps other variables', () => {
    expect(childEnv({ PORT: '1', HOST: 'x', KEEP: 'yes' }, '/d')).toEqual({
      PORT: '1',
      HOST: 'x',
      POWVIEW_DATA_DIR: '/d',
      POWVIEW_INSTALL: 'npm',
      KEEP: 'yes',
    })
    expect(cliEnv({ KEEP: 'yes' }, '/d')).toEqual({ KEEP: 'yes', POWVIEW_DATA_DIR: '/d' })
  })

  test('the browser address for a bound host', () => {
    expect(serverUrl('0.0.0.0', '3333')).toBe('http://127.0.0.1:3333/')
    expect(serverUrl('::', '3333')).toBe('http://[::1]:3333/')
    expect(serverUrl('127.0.0.1', '3399')).toBe('http://127.0.0.1:3399/')
  })
})

describe('release assets', () => {
  test('names the asset for every supported platform and arch', () => {
    const cases: [string, string, string][] = [
      ['linux', 'x64', 'powview-linux-x64'],
      ['linux', 'arm64', 'powview-linux-arm64'],
      ['darwin', 'x64', 'powview-darwin-x64'],
      ['darwin', 'arm64', 'powview-darwin-arm64'],
      ['win32', 'x64', 'powview-windows-x64.exe'],
    ]
    for (const [platform, arch, asset] of cases) {
      expect(binaryAsset({ platform, arch })).toBe(asset)
    }
    expect(supportedBinaryPlatforms()).toEqual(['linux/x64', 'linux/arm64', 'darwin/x64', 'darwin/arm64', 'win32/x64'])
  })

  test('has no asset for other platforms and architectures', () => {
    expect(binaryAsset({ platform: 'freebsd', arch: 'x64' })).toBeNull()
    expect(binaryAsset({ platform: 'linux', arch: 'ia32' })).toBeNull()
    expect(binaryAsset({ platform: 'win32', arch: 'arm64' })).toBeNull()
  })

  test('cache paths put the version and asset under ~/.powview/bin', () => {
    expect(binaryCachePath({ version: VERSION, platform: 'linux', arch: 'x64', homeDir: HOME })).toBe(
      '/home/tester/.powview/bin/v0.1.11/powview-linux-x64',
    )
    expect(binaryCachePath({ version: VERSION, platform: 'darwin', arch: 'arm64', homeDir: HOME })).toBe(
      '/home/tester/.powview/bin/v0.1.11/powview-darwin-arm64',
    )
    expect(binaryCachePath({ version: VERSION, platform: 'win32', arch: 'x64', homeDir: 'C:\\Users\\Ana' })).toBe(
      'C:\\Users\\Ana\\.powview\\bin\\v0.1.11\\powview-windows-x64.exe',
    )
    expect(binaryCachePath({ version: VERSION, platform: 'freebsd', arch: 'x64', homeDir: HOME })).toBeNull()
  })

  test('release URLs use the version tag and the asset name', () => {
    expect(binaryReleaseUrl({ version: VERSION, asset: LINUX_ASSET })).toBe(
      'https://github.com/powroom/powview/releases/download/v0.1.11/powview-linux-x64',
    )
    expect(binaryReleaseUrl({ version: VERSION, asset: 'SHA256SUMS', baseUrl: 'http://127.0.0.1:9/download/' })).toBe(
      'http://127.0.0.1:9/download/v0.1.11/SHA256SUMS',
    )
    expect(binaryReleaseUrl({ version: VERSION, asset: LINUX_ASSET, baseUrl: '' })).toBe(
      'https://github.com/powroom/powview/releases/download/v0.1.11/powview-linux-x64',
    )
  })

  test('checksumFor reads coreutils SHA256SUMS lines and finds the right asset', () => {
    const content = Buffer.from('fake binary')
    const digest = sha256(content)
    const sums = `aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other-asset\n${digest}  ${LINUX_ASSET}\n`
    expect(checksumFor(sums, LINUX_ASSET)).toBe(digest)
    expect(checksumFor(sums, 'powview-darwin-arm64')).toBeNull()
    expect(checksumFor(`${digest} ${LINUX_ASSET}`, LINUX_ASSET)).toBeNull()
    expect(checksumFor('', LINUX_ASSET)).toBeNull()
  })
})

describe('resolving the native binary', () => {
  test('POWVIEW_BINARY wins, is not downloaded, and works even on an unsupported platform', async () => {
    const home = tempDir()
    const file = path.join(home, 'my-powview')
    writeFileSync(file, 'fake binary')
    expect(
      await resolveBinary({
        env: { POWVIEW_BINARY: file },
        homeDir: home,
        platform: 'freebsd',
        arch: 'x64',
        version: VERSION,
        fetchImpl: mustNotFetch,
        log: () => {},
      }),
    ).toEqual({ bin: file, source: 'env' })
  })

  test('a missing POWVIEW_BINARY is an actionable error', async () => {
    const home = tempDir()
    const message = await rejectionMessage(
      resolveBinary({
        env: { POWVIEW_BINARY: path.join(home, 'gone') },
        homeDir: home,
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        fetchImpl: mustNotFetch,
      }),
    )
    expect(message).toContain('POWVIEW_BINARY')
    expect(message).toContain(path.join(home, 'gone'))
    expect(message).toContain('no file exists there')
  })

  test('reuses a cached binary and makes it executable without downloading', async () => {
    const home = tempDir()
    const cache = binaryCachePath({ version: VERSION, platform: 'linux', arch: 'x64', homeDir: home })!
    mkdirSync(path.dirname(cache), { recursive: true })
    writeFileSync(cache, 'already here')
    chmodSync(cache, 0o644)
    expect(
      await resolveBinary({
        env: {},
        homeDir: home,
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        fetchImpl: mustNotFetch,
        log: () => {},
      }),
    ).toEqual({ bin: cache, source: 'cache' })
    if (process.platform !== 'win32') expect(statSync(cache).mode & 0o777).toBe(0o755)
  })

  test('unsupported platforms name the pair and the supported set', async () => {
    const message = await rejectionMessage(
      resolveBinary({
        env: {},
        homeDir: tempDir(),
        platform: 'freebsd',
        arch: 'x64',
        version: VERSION,
        fetchImpl: mustNotFetch,
      }),
    )
    expect(message).toContain('freebsd/x64')
    for (const pair of supportedBinaryPlatforms()) expect(message).toContain(pair)
    expect(message).toContain('POWVIEW_BINARY')
  })

  test('downloads the asset and SHA256SUMS from a local mirror, verifies, and caches', async () => {
    const binary = Buffer.from('#!/bin/sh\nprintf fake-powview\n')
    const fixture = await releaseFixture({ sums: sumsFor(LINUX_ASSET, binary), binary })
    const home = tempDir()
    const expectedPath = binaryCachePath({ version: VERSION, platform: 'linux', arch: 'x64', homeDir: home })!

    const resolved = await resolveBinary({
      env: { POWVIEW_RELEASE_BASE: fixture.baseUrl },
      homeDir: home,
      platform: 'linux',
      arch: 'x64',
      version: VERSION,
      log: () => {},
    })

    expect(resolved).toEqual({ bin: expectedPath, source: 'download' })
    expect(readFileSync(expectedPath)).toEqual(binary)
    if (process.platform !== 'win32') expect(statSync(expectedPath).mode & 0o777).toBe(0o755)
    expect(fixture.hits).toEqual(['/download/v0.1.11/SHA256SUMS', '/download/v0.1.11/powview-linux-x64'])

    expect(
      await resolveBinary({
        env: { POWVIEW_RELEASE_BASE: fixture.baseUrl },
        homeDir: home,
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        fetchImpl: mustNotFetch,
        log: () => {},
      }),
    ).toEqual({ bin: expectedPath, source: 'cache' })
    expect(fixture.hits).toHaveLength(2)
  })

  test('a checksum mismatch deletes the temp file and explains what happened', async () => {
    const binary = Buffer.from('downloaded bytes')
    const fixture = await releaseFixture({ sums: sumsFor(LINUX_ASSET, Buffer.from('something else')), binary })
    const home = tempDir()
    const message = await rejectionMessage(
      resolveBinary({
        env: { POWVIEW_RELEASE_BASE: fixture.baseUrl },
        homeDir: home,
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        log: () => {},
      }),
    )
    expect(message).toContain('does not match SHA256SUMS')
    expect(message).toContain('expected')
    expect(message).toContain('got')
    expect(message).toContain('POWVIEW_BINARY')
    const cacheFolder = path.join(home, '.powview', 'bin', `v${VERSION}`)
    expect(readdirSync(cacheFolder)).toEqual([])
  })

  test('a missing checksum entry is an actionable error', async () => {
    const binary = Buffer.from('downloaded bytes')
    const fixture = await releaseFixture({
      sums: `0000000000000000000000000000000000000000000000000000000000000000  some-other-asset\n`,
      binary,
    })
    const message = await rejectionMessage(
      resolveBinary({
        env: { POWVIEW_RELEASE_BASE: fixture.baseUrl },
        homeDir: tempDir(),
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        log: () => {},
      }),
    )
    expect(message).toContain('has no checksum')
    expect(message).toContain(LINUX_ASSET)
    expect(message).toContain('POWVIEW_BINARY')
  })

  test('a 404 says the release is not published yet', async () => {
    const binary = Buffer.from('downloaded bytes')
    const fixture = await releaseFixture({ sums: sumsFor(LINUX_ASSET, binary), binary: null })
    const message = await rejectionMessage(
      resolveBinary({
        env: { POWVIEW_RELEASE_BASE: fixture.baseUrl },
        homeDir: tempDir(),
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        log: () => {},
      }),
    )
    expect(message).toContain(`v${VERSION} release is not published yet`)
    expect(message).toContain('HTTP 404')
    expect(message).toContain('POWVIEW_BINARY')
  })

  test('a network failure mentions the URL and POWVIEW_BINARY', async () => {
    const failing: FetchLike = async () => {
      throw new TypeError('fetch failed')
    }
    const message = await rejectionMessage(
      resolveBinary({
        env: { POWVIEW_RELEASE_BASE: 'http://127.0.0.1:9/download' },
        homeDir: tempDir(),
        platform: 'linux',
        arch: 'x64',
        version: VERSION,
        fetchImpl: failing,
        log: () => {},
      }),
    )
    expect(message).toContain('http://127.0.0.1:9/download/v0.1.11/SHA256SUMS')
    expect(message).toContain('fetch failed')
    expect(message).toContain('POWVIEW_BINARY')
  })
})

describe('commands handed to the binary', () => {
  test('serve passes host and port as flags and the data folder in the environment', () => {
    const settings = serveSettings({
      options: { ...NO_OPTIONS, port: 3399, host: '0.0.0.0', dataDir: '/srv/data' },
      env: {},
      homeDir: HOME,
      platform: 'linux',
    })
    expect(serveCommand({ binary: '/cache/powview-linux-x64', settings, baseEnv: { KEEP: 'yes', PORT: '1' } })).toEqual(
      {
        command: '/cache/powview-linux-x64',
        args: ['serve', '--host', '0.0.0.0', '--port', '3399'],
        env: { KEEP: 'yes', PORT: '1', POWVIEW_DATA_DIR: '/srv/data', POWVIEW_INSTALL: 'npm' },
      },
    )
  })

  test('admin commands pass their arguments through unchanged', () => {
    const args = ['conn', 'list', '--json']
    const command = cliCommand({ binary: '/cache/powview', args, dataDir: '/srv/data', baseEnv: { KEEP: 'yes' } })
    expect(command).toEqual({
      command: '/cache/powview',
      args: ['conn', 'list', '--json'],
      env: { KEEP: 'yes', POWVIEW_DATA_DIR: '/srv/data' },
    })
    expect(command.args).not.toBe(args)
  })
})

describe('PostgreSQL client tools', () => {
  test('nothing is missing when all three are on PATH', () => {
    const files = new Set(['/usr/bin/pg_dump', '/usr/bin/pg_restore', '/usr/bin/psql'])
    expect(missingPgTools({ env: { PATH: '/usr/bin' }, platform: 'linux', isFile: (file) => files.has(file) })).toEqual(
      [],
    )
  })

  test('everything is missing with an empty PATH', () => {
    expect(missingPgTools({ env: {}, platform: 'linux', isFile: () => false })).toEqual([
      'pg_dump',
      'pg_restore',
      'psql',
    ])
  })

  test('POWVIEW_PG_DUMP and POWVIEW_PG_BIN count as set tools', () => {
    expect(
      missingPgTools({
        env: { POWVIEW_PG_DUMP: '/opt/pg/pg_dump', POWVIEW_PG_BIN: '/opt/pg/bin' },
        platform: 'linux',
        isFile: () => false,
      }),
    ).toEqual([])
    expect(
      missingPgTools({ env: { POWVIEW_PG_DUMP: '/opt/pg/pg_dump' }, platform: 'linux', isFile: () => false }),
    ).toEqual(['pg_restore', 'psql'])
  })

  test('findAllOnPath keeps PATH order and skips empty entries', () => {
    const files = new Set(['/a/psql', '/c/psql'])
    expect(
      findAllOnPath('psql', { pathValue: '/a::/b:/c', platform: 'linux', isFile: (file) => files.has(file) }),
    ).toEqual(['/a/psql', '/c/psql'])
  })
})

describe('messages', () => {
  test('help lists the start options, mentions the native binary, and points to the admin commands', () => {
    const text = helpText('0.1.0')
    expect(text.startsWith('powview 0.1.0')).toBe(true)
    expect(text.toLowerCase()).not.toContain('bun')
    expect(text).toContain('native binary')
    for (const flag of ['--port', '--host', '--data-dir', '--no-open', '--yes']) expect(text).toContain(flag)
    expect(text).toContain('powview help')
  })

  test('the PostgreSQL notice names the missing tools and the install steps', () => {
    const text = pgToolsNotice(['psql'])
    expect(text).toContain('Not found: psql.')
    expect(text).toContain('brew install libpq')
    expect(text).toContain('sudo apt install postgresql-client')
  })
})

describe('waitForServer', () => {
  test('gives up at once when the server process is already gone (no network used)', async () => {
    expect(await waitForServer('http://127.0.0.1:9/', { isGone: () => true })).toBe(false)
  })
})

describe('update notice', () => {
  test('the notice names the newer version, the current one, and the command', () => {
    expect(updateNotice('0.1.0', '0.1.1')).toBe(
      'pow/view 0.1.1 is available (you have 0.1.0). Stop pow/view and run: npx powview@latest',
    )
  })

  test('no notice for the same or an older version, or when a version is unknown', () => {
    expect(updateNotice('0.1.1', '0.1.1')).toBeNull()
    expect(updateNotice('0.1.1', '0.1.0')).toBeNull()
    expect(updateNotice('unknown', '0.1.1')).toBeNull()
    expect(updateNotice('0.1.0', null)).toBeNull()
  })

  test('the update check is off for POWVIEW_UPDATE_CHECK off, false or 0', () => {
    expect(updateCheckOn({})).toBe(true)
    expect(updateCheckOn({ POWVIEW_UPDATE_CHECK: 'on' })).toBe(true)
    expect(updateCheckOn({ POWVIEW_UPDATE_CHECK: 'OFF' })).toBe(false)
    expect(updateCheckOn({ POWVIEW_UPDATE_CHECK: 'false' })).toBe(false)
    expect(updateCheckOn({ POWVIEW_UPDATE_CHECK: ' 0 ' })).toBe(false)
  })

  test('the registry is asked for the latest version, with a timeout', async () => {
    const asked: { url: string; signal: AbortSignal | undefined }[] = []
    const fetchImpl = async (url: string | URL | Request, init?: RequestInit) => {
      asked.push({ url: String(url), signal: init?.signal ?? undefined })
      return new Response(JSON.stringify({ name: 'powview', version: '0.1.1' }), { status: 200 })
    }
    expect(await latestRegistryVersion({ env: {}, fetchImpl })).toBe('0.1.1')
    expect(asked[0]!.url).toBe('https://registry.npmjs.org/powview/latest')
    expect(asked[0]!.signal).toBeDefined()
  })

  test('no request when the update check is off', async () => {
    let asked = 0
    const fetchImpl = async () => {
      asked++
      return new Response('{}', { status: 200 })
    }
    expect(await latestRegistryVersion({ env: { POWVIEW_UPDATE_CHECK: 'off' }, fetchImpl })).toBeNull()
    expect(asked).toBe(0)
  })

  test('failures are silent: an error, a bad status, or a bad body gives null', async () => {
    const failing = async () => {
      throw new TypeError('fetch failed')
    }
    const notOk = async () => new Response('busy', { status: 503 })
    const notJson = async () => new Response('<html>', { status: 200 })
    const noVersion = async () => new Response('{"name":"powview"}', { status: 200 })
    expect(await latestRegistryVersion({ env: {}, fetchImpl: failing })).toBeNull()
    expect(await latestRegistryVersion({ env: {}, fetchImpl: notOk })).toBeNull()
    expect(await latestRegistryVersion({ env: {}, fetchImpl: notJson })).toBeNull()
    expect(await latestRegistryVersion({ env: {}, fetchImpl: noVersion })).toBeNull()
  })
})
