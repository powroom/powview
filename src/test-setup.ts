// Loaded before every test (bunfig.toml). The build defines the app version from package.json
// (vite.config.ts); a test run has no build, so it reads the same file.
import pkg from '../package.json'

Object.assign(globalThis, { __POWVIEW_VERSION__: pkg.version })
