// Code behind the `powview` command (npx powview). See bin/powview.mjs.
//
// Runs on Node.js 18 or newer, with no dependencies. pow/view is a native Rust binary:
// this launcher finds and runs it, downloading the release asset for this platform on first use.
// Importing this module does nothing: main() does the work.

import { spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { chmodSync, createWriteStream, mkdirSync, readFileSync, renameSync, statSync, unlinkSync } from 'node:fs'
import { constants as osConstants, homedir } from 'node:os'
import path from 'node:path'
import { Readable, Transform } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { fileURLToPath } from 'node:url'

const DEFAULT_PORT = 3333
const DEFAULT_HOST = '127.0.0.1'

const PACKAGE_DIR = fileURLToPath(new URL('..', import.meta.url))
const SERVER_WAIT_MS = 15000
const SERVER_POLL_MS = 300

const RELEASE_BASE = 'https://github.com/powroom/powview/releases/download'
const CHECKSUMS_ASSET = 'SHA256SUMS'
const BINARY_ASSETS = new Map([
  ['linux/x64', 'powview-linux-x64'],
  ['linux/arm64', 'powview-linux-arm64'],
  ['darwin/x64', 'powview-darwin-x64'],
  ['darwin/arm64', 'powview-darwin-arm64'],
  ['win32/x64', 'powview-windows-x64.exe'],
])
/** The oldest glibc (2.28) that the Linux binaries run with: release.yml builds them against it. */
const MIN_GLIBC_MINOR = 28
const SERVE_VALUE_FLAGS = new Set(['--port', '--host', '--data-dir'])
const REGISTRY_LATEST_URL = 'https://registry.npmjs.org/powview/latest'
const REGISTRY_TIMEOUT_MS = 3000

// ---- small helpers ----------------------------------------------------------------------------

/** Path functions for the platform the paths belong to, so Windows paths can be tested anywhere. */
function pathsFor(platform) {
  return platform === 'win32' ? path.win32 : path.posix
}

function exeName(name, platform) {
  return platform === 'win32' ? `${name}.exe` : name
}

/** The value when it has text in it, otherwise undefined. An empty environment variable counts as unset. */
function nonEmpty(value) {
  return typeof value === 'string' && value.trim() !== '' ? value : undefined
}

function pathEnvOf(env) {
  return env.PATH ?? env.Path ?? ''
}

function usageError(message) {
  return { mode: 'error', message }
}

/** An error whose message is complete enough to print as "powview: <message>". */
function launcherError(message) {
  const error = new Error(message)
  error.name = 'PowviewLauncherError'
  return error
}

function isLauncherError(error) {
  return error instanceof Error && error.name === 'PowviewLauncherError'
}

function errorText(error) {
  return error instanceof Error ? error.message : String(error)
}

// ---- versions and ports -----------------------------------------------------------------------

/** "1.4.4", "v1.4.4" or "1.4.4-canary" as [1, 4, 4]. Null when the text does not start with a version. */
function parseVersion(text) {
  const match = /^v?(\d+)\.(\d+)\.(\d+)/.exec(String(text ?? '').trim())
  return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : null
}

/** -1, 0 or 1 when a is older, equal or newer than b. Null when either one is not a version. */
export function compareVersions(a, b) {
  const left = parseVersion(a)
  const right = parseVersion(b)
  if (!left || !right) return null
  for (let i = 0; i < 3; i++) {
    if (left[i] !== right[i]) return left[i] < right[i] ? -1 : 1
  }
  return 0
}

/** A port from a flag: a whole number from 1 to 65535, otherwise null. */
export function parsePortFlag(value) {
  const text = String(value ?? '').trim()
  if (!/^\d+$/.test(text)) return null
  const port = Number(text)
  return port >= 1 && port <= 65535 ? port : null
}

// ---- command line -----------------------------------------------------------------------------

/**
 * Reads the command line. Returns one of:
 *   { mode: 'serve', options }  start the server: no command, or "start" / "serve"
 *   { mode: 'cli', args }       an admin command, passed on to the native binary
 *   { mode: 'help' }            powview --help
 *   { mode: 'version' }         powview --version
 *   { mode: 'error', message }  a bad flag or value
 */
export function parseArgs(argv) {
  if (argv.length > 0 && !argv[0].startsWith('-')) {
    if (argv[0] === 'start' || argv[0] === 'serve') return parseServeArgs(argv.slice(1))
    return { mode: 'cli', args: argv }
  }
  return parseServeArgs(argv)
}

function parseServeArgs(argv) {
  const options = { port: undefined, host: undefined, dataDir: undefined, open: true }
  let help = false
  let version = false
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    const equals = arg.startsWith('--') ? arg.indexOf('=') : -1
    const name = equals > 0 ? arg.slice(0, equals) : arg
    let value = equals > 0 ? arg.slice(equals + 1) : undefined
    if (name === '-h' || name === '--help') help = true
    else if (name === '-v' || name === '--version') version = true
    else if (name === '--no-open') options.open = false
    else if (SERVE_VALUE_FLAGS.has(name)) {
      if (value === undefined) {
        value = argv[i + 1]
        if (value === undefined || value.startsWith('-')) return usageError(`${name} needs a value.`)
        i++
      }
      if (name === '--port') {
        options.port = parsePortFlag(value)
        if (options.port === null) return usageError('--port must be a whole number from 1 to 65535.')
      } else if (value.trim() === '') {
        return usageError(`${name} needs a value.`)
      } else if (name === '--host') {
        options.host = value.trim()
      } else {
        options.dataDir = value
      }
    } else {
      return usageError(`Unknown option "${arg}". Run "powview --help" to see the options.`)
    }
  }
  if (help) return { mode: 'help' }
  if (version) return { mode: 'version' }
  return { mode: 'serve', options }
}

// ---- folders ----------------------------------------------------------------------------------

/** The data folder: --data-dir, else POWVIEW_DATA_DIR, else ~/.powview. Always an absolute path. */
export function resolveDataDir({ flag, env, homeDir, platform }) {
  const p = pathsFor(platform)
  const chosen = nonEmpty(flag) ?? nonEmpty(env.POWVIEW_DATA_DIR)
  if (chosen === undefined) return p.join(homeDir, '.powview')
  let expanded = chosen
  if (chosen === '~') expanded = homeDir
  else if (/^~[\\/]/.test(chosen)) expanded = p.join(homeDir, chosen.slice(2))
  return p.resolve(expanded)
}

/** Settings for starting the server. Flags win over environment variables, which win over defaults. */
export function serveSettings({ options, env, homeDir, platform }) {
  return {
    port: options.port !== undefined ? String(options.port) : (nonEmpty(env.PORT) ?? String(DEFAULT_PORT)),
    host: options.host ?? nonEmpty(env.HOST) ?? DEFAULT_HOST,
    dataDir: resolveDataDir({ flag: options.dataDir, env, homeDir, platform }),
    open: options.open,
  }
}

/** The environment for the native server process. */
export function childEnv(baseEnv, dataDir) {
  return {
    ...baseEnv,
    POWVIEW_DATA_DIR: dataDir,
    POWVIEW_INSTALL: 'npm',
  }
}

/** False when POWVIEW_UPDATE_CHECK is off, false or 0. The update check is on otherwise. */
export function updateCheckOn(env) {
  const value = String(env.POWVIEW_UPDATE_CHECK ?? '')
    .trim()
    .toLowerCase()
  return value !== 'off' && value !== 'false' && value !== '0'
}

/** The line to print when latest is a newer version than current, or null (also when either is not a version). */
export function updateNotice(current, latest) {
  if (compareVersions(latest, current) !== 1) return null
  return `pow/view ${latest} is available (you have ${current}). Stop pow/view and run: npx powview@latest`
}

/**
 * The newest version on the npm registry, or null. Makes no request when the update check is off.
 * Never throws: a timeout or a bad answer is just null.
 */
export async function latestRegistryVersion({ env, fetchImpl = globalThis.fetch }) {
  if (!updateCheckOn(env)) return null
  try {
    const response = await fetchImpl(REGISTRY_LATEST_URL, {
      headers: { accept: 'application/json' },
      signal: AbortSignal.timeout(REGISTRY_TIMEOUT_MS),
    })
    if (!response.ok) return null
    const data = await response.json()
    return typeof data?.version === 'string' ? data.version : null
  } catch {
    return null
  }
}

export function cliEnv(baseEnv, dataDir) {
  return { ...baseEnv, POWVIEW_DATA_DIR: dataDir }
}

/** The address a browser should open for a server bound to host and port. */
export function serverUrl(host, port) {
  let name = host
  if (name === '0.0.0.0' || name === '') name = '127.0.0.1'
  else if (name === '::') name = '::1'
  if (name.includes(':') && !name.startsWith('[')) name = `[${name}]`
  return `http://${name}:${port}/`
}

// ---- the native binary ------------------------------------------------------------------------

/** The release asset for a platform and architecture, or null when there is none. */
export function binaryAsset({ platform, arch }) {
  return BINARY_ASSETS.get(`${platform}/${arch}`) ?? null
}

/** The platform/architecture pairs that have a release asset. */
export function supportedBinaryPlatforms() {
  return [...BINARY_ASSETS.keys()]
}

/**
 * Where the binary for this version is cached: ~/.powview/bin/v<version>/<asset>.
 * It lives under ~/.powview even when the data folder moves.
 */
export function binaryCachePath({ version, asset, platform, homeDir }) {
  return pathsFor(platform).join(homeDir, '.powview', 'bin', `v${version}`, asset)
}

function releaseBase(baseUrl) {
  const chosen = nonEmpty(baseUrl) ?? RELEASE_BASE
  return chosen.replace(/\/+$/, '')
}

/** The URL of a release asset for this version: <base>/v<version>/<asset>. */
export function binaryReleaseUrl({ version, asset, baseUrl }) {
  return `${releaseBase(baseUrl)}/v${version}/${asset}`
}

/** The checksum for an asset from a SHA256SUMS file (coreutils format: "<hex>  <name>"). */
export function checksumFor(sumsText, asset) {
  for (const line of String(sumsText ?? '').split(/\r?\n/)) {
    const match = /^([0-9a-f]{64}) {2}(.+)$/.exec(line.trimEnd())
    if (match && match[2] === asset) return match[1]
  }
  return null
}

function unsupportedPlatformMessage(platform, arch) {
  return (
    `No powview binary is available for ${platform}/${arch}. ` +
    `Supported: ${supportedBinaryPlatforms().join(', ')}. ` +
    'Set POWVIEW_BINARY to a binary you built yourself.'
  )
}

/**
 * Why the release binary cannot run with the C library of a Linux system, or null when it can.
 * `glibc` is the version of glibc, and undefined on a system with another C library.
 */
export function glibcProblem(glibc) {
  const advice = 'Use the Docker image, or set POWVIEW_BINARY to a binary you built yourself.'
  if (glibc === undefined) {
    return `The powview binary needs glibc, and this system has another C library, as Alpine Linux does. ${advice}`
  }
  const [major, minor] = glibc.split('.').map(Number)
  if (major > 2 || (major === 2 && minor >= MIN_GLIBC_MINOR)) return null
  return `The powview binary needs glibc 2.${MIN_GLIBC_MINOR} or newer, and this system has ${glibc}. ${advice}`
}

/** The glibc version of this system, as Node.js reports it. Undefined on a system without glibc. */
function systemGlibc() {
  return process.report.getReport().header.glibcVersionRuntime
}

function makeExecutable(file, platform) {
  if (platform === 'win32') return
  try {
    chmodSync(file, 0o755)
  } catch (error) {
    throw launcherError(`Could not make ${file} executable: ${errorText(error)}`)
  }
}

async function fetchOk(url, { fetchImpl, version }) {
  let response
  try {
    response = await fetchImpl(url)
  } catch (error) {
    throw launcherError(
      `Could not download ${url}: ${errorText(error)}. ` +
        'Check your network connection, or set POWVIEW_BINARY to a binary you built yourself.',
    )
  }
  if (!response.ok) {
    await response.body?.cancel().catch(() => {})
    if (response.status === 404) {
      throw launcherError(
        `The powview v${version} release is not published yet (HTTP 404 for ${url}). ` +
          'Try again later, or set POWVIEW_BINARY to a binary you built yourself.',
      )
    }
    const status = `HTTP ${response.status}${response.statusText ? ` ${response.statusText}` : ''}`
    throw launcherError(`Could not download ${url} (${status}).`)
  }
  return response
}

/**
 * Downloads the release asset to `cachePath` after it read its checksum. Streams the asset to a temp
 * file next to that path, verifies its SHA-256, then renames it into place. A failed download
 * or checksum leaves no temp file behind.
 */
async function downloadBinary({ version, asset, platform, arch, cachePath, baseUrl, fetchImpl, log }) {
  const p = pathsFor(platform)
  const folder = p.dirname(cachePath)
  try {
    mkdirSync(folder, { recursive: true })
  } catch (error) {
    throw launcherError(`Could not create ${folder}: ${errorText(error)}`)
  }

  log(`Downloading powview ${version} for ${platform}/${arch} ...`)
  const sumsUrl = binaryReleaseUrl({ version, asset: CHECKSUMS_ASSET, baseUrl })
  const assetUrl = binaryReleaseUrl({ version, asset, baseUrl })
  const sumsResponse = await fetchOk(sumsUrl, { fetchImpl, version })
  let sumsText
  try {
    sumsText = await sumsResponse.text()
  } catch (error) {
    throw launcherError(
      `Could not read SHA256SUMS from ${sumsUrl}: ${errorText(error)}. ` +
        'Check your network connection, or set POWVIEW_BINARY to a binary you built yourself.',
    )
  }
  const expected = checksumFor(sumsText, asset)
  if (expected === null) {
    throw launcherError(
      `The SHA256SUMS file from ${sumsUrl} has no checksum for ${asset}. ` +
        'Set POWVIEW_BINARY to a binary you built yourself.',
    )
  }

  const response = await fetchOk(assetUrl, { fetchImpl, version })
  if (!response.body) throw launcherError(`The download of ${asset} from ${assetUrl} returned no data.`)

  const tempPath = p.join(folder, `${asset}.${process.pid}.${Date.now()}.tmp`)
  const hash = createHash('sha256')
  const hasher = new Transform({
    transform(chunk, _encoding, callback) {
      hash.update(chunk)
      callback(null, chunk)
    },
  })
  try {
    await pipeline(Readable.fromWeb(response.body), hasher, createWriteStream(tempPath, { mode: 0o755 }))
    const actual = hash.digest('hex')
    if (actual !== expected) {
      throw launcherError(
        `The downloaded ${asset} does not match SHA256SUMS (expected ${expected}, got ${actual}). ` +
          'The download was deleted; try again, or set POWVIEW_BINARY to a binary you built yourself.',
      )
    }
    makeExecutable(tempPath, platform)
    renameSync(tempPath, cachePath)
  } catch (error) {
    try {
      unlinkSync(tempPath)
    } catch {
      // Already gone, or never created.
    }
    if (isLauncherError(error)) throw error
    throw launcherError(
      `Could not download ${asset} from ${assetUrl}: ${errorText(error)}. ` +
        'Check your network connection, or set POWVIEW_BINARY to a binary you built yourself.',
    )
  }
  log(`Saved the native binary to ${cachePath}.`)
  return cachePath
}

/**
 * Finds the native binary to run. Order: POWVIEW_BINARY when it points at a file, then the cache at
 * ~/.powview/bin/v<version>/<asset>, then a download of the release asset. Makes no download when
 * the binary is already available. `glibc` reads the glibc version of a Linux system. `glibc`,
 * `fetchImpl` and `log` are injected for tests.
 */
export async function resolveBinary({
  env,
  homeDir,
  platform,
  arch,
  version,
  glibc = systemGlibc,
  fetchImpl = globalThis.fetch,
  log = (message) => console.error(message),
}) {
  const fromEnv = nonEmpty(env.POWVIEW_BINARY)
  if (fromEnv !== undefined) {
    if (statIsFile(fromEnv)) return { bin: fromEnv, source: 'env' }
    throw launcherError(`POWVIEW_BINARY is set to ${fromEnv}, but no file exists there.`)
  }

  const asset = binaryAsset({ platform, arch })
  if (asset === null) throw launcherError(unsupportedPlatformMessage(platform, arch))
  const problem = platform === 'linux' ? glibcProblem(glibc()) : null
  if (problem !== null) throw launcherError(problem)
  const cachePath = binaryCachePath({ version, asset, platform, homeDir })
  if (statIsFile(cachePath)) {
    makeExecutable(cachePath, platform)
    return { bin: cachePath, source: 'cache' }
  }

  const baseUrl = env.POWVIEW_RELEASE_BASE
  const bin = await downloadBinary({ version, asset, platform, arch, cachePath, baseUrl, fetchImpl, log })
  return { bin, source: 'download' }
}

/** The command that starts the server. Flags carry host and port; the data folder travels in the environment. */
export function serveCommand({ binary, settings, baseEnv = process.env }) {
  return {
    command: binary,
    args: ['serve', '--host', settings.host, '--port', String(settings.port)],
    env: childEnv(baseEnv, settings.dataDir),
  }
}

/** The command for an admin command such as "conn list" or "query". Arguments are passed on unchanged. */
export function cliCommand({ binary, args, dataDir, baseEnv = process.env }) {
  return {
    command: binary,
    args: [...args],
    env: cliEnv(baseEnv, dataDir),
  }
}

// ---- PostgreSQL client tools ------------------------------------------------------------------

/**
 * The client tools that are not found. pg_dump counts as found when POWVIEW_PG_DUMP is set;
 * pg_restore and psql count as found when POWVIEW_PG_BIN is set. Otherwise they must be on PATH.
 */
export function missingPgTools({ env, platform, isFile }) {
  const pathValue = pathEnvOf(env)
  const onPath = (name) => findAllOnPath(name, { pathValue, platform, isFile }).length > 0
  const missing = []
  if (nonEmpty(env.POWVIEW_PG_DUMP) === undefined && !onPath('pg_dump')) missing.push('pg_dump')
  if (nonEmpty(env.POWVIEW_PG_BIN) === undefined && !onPath('pg_restore')) missing.push('pg_restore')
  if (nonEmpty(env.POWVIEW_PG_BIN) === undefined && !onPath('psql')) missing.push('psql')
  return missing
}

/** Every file called `command` in the PATH folders, in PATH order. `isFile` is injected for tests. */
export function findAllOnPath(command, { pathValue, platform, isFile }) {
  const p = pathsFor(platform)
  const file = exeName(command, platform)
  const separator = platform === 'win32' ? ';' : ':'
  const found = []
  for (const entry of String(pathValue ?? '').split(separator)) {
    const dir = entry.trim().replace(/^"(.*)"$/, '$1')
    if (dir === '') continue
    const candidate = p.join(dir, file)
    if (!found.includes(candidate) && isFile(candidate)) found.push(candidate)
  }
  return found
}

// ---- text -------------------------------------------------------------------------------------

function helpText(version) {
  return [
    `powview ${version}: a web app for browsing and managing PostgreSQL databases`,
    '',
    'pow/view runs as a native binary. The first run downloads it from GitHub Releases',
    'and caches it in ~/.powview/bin.',
    '',
    'Usage:',
    '  powview                    start pow/view (same as "powview start")',
    '  powview <command> [...]    admin commands, for example "powview status" (see "powview help")',
    '',
    'Start options:',
    '  --port <n>               port to listen on (default: $PORT, else 3333)',
    '  --host <address>         address to listen on (default: $HOST, else 127.0.0.1)',
    '  --data-dir <path>        data folder (default: $POWVIEW_DATA_DIR, else ~/.powview)',
    '  --no-open                do not open the browser',
    '  -v, --version            print the version',
    '  -h, --help               show this help',
    '',
    'Set POWVIEW_BINARY to run a binary you built yourself, and POWVIEW_RELEASE_BASE to use a mirror.',
    'The admin commands (status, tables, query, dump, restore, ...) talk to the running server.',
    'Run "powview help" to see them.',
  ].join('\n')
}

function pgToolsNotice(missing) {
  return [
    'NOTICE: backups and restores need the PostgreSQL client tools pg_dump, pg_restore and psql.',
    'Not found: ' + missing.join(', ') + '. pg_dump must be at least as new as your PostgreSQL server.',
    'Everything else works without them. To install them:',
    '  macOS:          brew install libpq, then add its bin folder to PATH',
    '                  (/opt/homebrew/opt/libpq/bin, or /usr/local/opt/libpq/bin on Intel Macs)',
    '  Debian/Ubuntu:  sudo apt install postgresql-client',
    '  Windows:        run the PostgreSQL installer from https://www.postgresql.org/download/windows/',
    '                  and select only the command line tools',
    'Or point POWVIEW_PG_DUMP (pg_dump) and POWVIEW_PG_BIN (folder with psql and pg_restore) at them.',
  ].join('\n')
}

// ---- running things ---------------------------------------------------------------------------

/**
 * The version of the package, from the package.json in its folder. Throws a launcher error when
 * that file cannot be read or has no version of the form X.Y.Z, because the version names the
 * release to download.
 */
export function packageVersion(packageDir = PACKAGE_DIR) {
  const file = path.join(packageDir, 'package.json')
  let manifest
  try {
    manifest = JSON.parse(readFileSync(file, 'utf8'))
  } catch (error) {
    throw launcherError(`Could not read the version from ${file}: ${errorText(error)}. Reinstall powview.`)
  }
  const version = manifest?.version
  if (typeof version !== 'string' || !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
    throw launcherError(`${file} must have a version of the form X.Y.Z. Reinstall powview.`)
  }
  return version
}

/** Resolves when the URL answers with any HTTP response. Stops early when isGone() is true. */
export async function waitForServer(
  url,
  { isGone = () => false, timeoutMs = SERVER_WAIT_MS, intervalMs = SERVER_POLL_MS } = {},
) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    if (isGone()) return false
    if (await answers(url)) return true
    if (Date.now() >= deadline) return false
    await new Promise((resolve) => setTimeout(resolve, intervalMs))
  }
}

async function answers(url) {
  try {
    const response = await fetch(url, { redirect: 'manual', signal: AbortSignal.timeout(2000) })
    await response.body?.cancel()
    return true
  } catch {
    return false
  }
}

function waitForExit(child) {
  return new Promise((resolve) => {
    child.on('error', (error) => {
      console.error(`powview: ${error.message}`)
      resolve(1)
    })
    // A process stopped by a signal exits with 128 + the signal number, as shells report it (130 for Ctrl+C).
    child.on('exit', (code, signal) => {
      if (code !== null) return resolve(code)
      resolve(signal ? 128 + (osConstants.signals[signal] ?? 0) : 1)
    })
  })
}

/**
 * Starts a child that shares this terminal and resolves with its exit code. SIGINT and SIGTERM are
 * passed on to the child, so the program can clean up before it ends. The listeners are there before
 * the child starts: a signal in between would end the launcher and leave the child running. They are
 * removed when the child has ended, which gives back the default handling of those signals.
 */
async function superviseChild(command, args, env) {
  let child
  const forwards = ['SIGINT', 'SIGTERM'].map((signal) => {
    // Runs from the event loop, so the child below has been started by then.
    const forward = () => child.kill(signal)
    process.on(signal, forward)
    return [signal, forward]
  })
  try {
    child = spawn(command, args, { stdio: 'inherit', env, windowsHide: true })
    return await waitForExit(child)
  } finally {
    for (const [signal, forward] of forwards) process.off(signal, forward)
  }
}

/** Opens the browser. A missing opener is not an error: the URL is printed anyway. */
function openBrowser(url, platform) {
  let command = 'xdg-open'
  let args = [url]
  let extra = {}
  if (platform === 'darwin') command = 'open'
  if (platform === 'win32') {
    command = 'cmd'
    args = ['/c', 'start', '""', url]
    extra = { windowsVerbatimArguments: true }
  }
  const child = spawn(command, args, { stdio: 'ignore', detached: true, windowsHide: true, ...extra })
  child.on('error', () => {})
  child.unref()
}

async function serve(binary, settings, platform, version) {
  console.error(`Data folder: ${settings.dataDir}`)
  const missing = missingPgTools({ env: process.env, platform, isFile: statIsFile })
  if (missing.length > 0) console.error(`\n${pgToolsNotice(missing)}\n`)

  const url = serverUrl(settings.host, settings.port)
  const port = parsePortFlag(settings.port)
  // If something already answers there, the server will fail to bind and print the real error.
  // Waiting for an answer would then report that other program as pow/view, so the wait is skipped.
  const busy = port !== null && (await answers(url))
  if (busy)
    console.error(`Something is already answering at ${url}. If it is not pow/view, use --port to pick another port.`)

  // Started now and read after the server is up, so the check never delays the start.
  const latestCheck = latestRegistryVersion({ env: process.env })
  const { command, args, env } = serveCommand({ binary, settings })
  let gone = false
  const exited = superviseChild(command, args, env).then((code) => {
    gone = true
    return code
  })

  if (port !== null && !busy) {
    const up = await waitForServer(url, { isGone: () => gone })
    if (up) {
      console.error(`Open ${url} in your browser. Press Ctrl+C to stop.`)
      if (settings.open && process.stdout.isTTY) openBrowser(url, platform)
      latestCheck.then((latest) => {
        const notice = updateNotice(version, latest)
        if (notice) console.error(notice)
      })
    } else if (!gone) {
      console.error(
        `pow/view has not answered at ${url} after ${SERVER_WAIT_MS / 1000} seconds. Check the messages above.`,
      )
    }
  }
  return exited
}

function runCli(binary, args, dataDir) {
  const { command, args: commandArgs, env } = cliCommand({ binary, args, dataDir })
  return superviseChild(command, commandArgs, env)
}

function statIsFile(file) {
  try {
    return statSync(file).isFile()
  } catch {
    return false
  }
}

/**
 * Runs the command line. Resolves with the exit code. For the server it resolves when the server
 * stops. bin/powview.mjs passes the code to process.exit. The package version is read from the
 * package.json of the package unless `version` is given.
 */
export async function main(argv, { version: suppliedVersion } = {}) {
  const parsed = parseArgs(argv)
  if (parsed.mode === 'error') {
    console.error(`powview: ${parsed.message}`)
    return 2
  }
  let version
  try {
    version = suppliedVersion ?? packageVersion()
  } catch (error) {
    console.error(`powview: ${errorText(error)}`)
    return 1
  }
  if (parsed.mode === 'help') {
    console.log(helpText(version))
    return 0
  }
  if (parsed.mode === 'version') {
    console.log(version)
    return 0
  }

  const platform = process.platform
  const homeDirectory = homedir()
  let binary
  try {
    binary = await resolveBinary({
      env: process.env,
      homeDir: homeDirectory,
      platform,
      arch: process.arch,
      version,
      isFile: statIsFile,
    })
  } catch (error) {
    console.error(`powview: ${errorText(error)}`)
    return 1
  }

  if (parsed.mode === 'cli') {
    const dataDir = resolveDataDir({ flag: undefined, env: process.env, homeDir: homeDirectory, platform })
    return runCli(binary.bin, parsed.args, dataDir)
  }
  const settings = serveSettings({ options: parsed.options, env: process.env, homeDir: homeDirectory, platform })
  return serve(binary.bin, settings, platform, version)
}
