import { existsSync, readFileSync, readdirSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { defineConfig } from 'vitest/config'

/**
 * `crates/mbr-core/templates/theme.css`, read at config time and handed to the
 * tests as a constant.
 *
 * `icons.test.ts` needs it: the six review-note icons are defined in CSS so the
 * in-document markers and the panel badge share one copy, and only a test that
 * reads both ends catches a renamed custom property — which otherwise shows up
 * as a blank marker with no error anywhere.
 *
 * Not imported with Vite's `?raw` because vitest runs with `css: false`, which
 * stubs every CSS import to an empty string; the test would then pass
 * vacuously against nothing. Config files run in Node, so this reads it
 * directly and cannot be silently emptied.
 */
const themeCss = readFileSync(
  fileURLToPath(new URL('../crates/mbr-core/templates/theme.css', import.meta.url)),
  'utf8'
)

/**
 * Two more files outside `components/`, read the same way (Vite's `?raw` is
 * denied outside its root): `_head.html`, whose viewport tag the narrow-screen
 * tests check, and the iOS app's `AppBridge.swift`, whose string literals are
 * the other half of the bridge contract `app-bridge.test.ts` pins.
 */
const readRepoFile = (relative: string): string =>
  readFileSync(fileURLToPath(new URL(relative, import.meta.url)), 'utf8')

/**
 * The editor parity corpus, `tests/fixtures/editor-roundtrip/`: every `*.md`
 * fixture with its renderer outline golden (`*.outline.json`, written by
 * mbr-core's `editor_parity` test), keyed by fixture name. Read byte for byte
 * — `crlf.md` must reach the test with its `\r\n`s. A fixture without a
 * golden maps to `null`, which the parity test reports as a failure.
 */
/**
 * The icon source of truth, `crates/mbr-core/templates/icons/*.svg`, keyed by
 * file name, for `icons.test.ts`: it regenerates `src/icon-shapes.ts` from these
 * and fails when the checked-in module is stale, and checks theme.css's mask
 * icons draw the same shapes.
 */
const readIconSvgs = (): Record<string, string> => {
  const dir = fileURLToPath(new URL('../crates/mbr-core/templates/icons/', import.meta.url))
  return Object.fromEntries(
    readdirSync(dir)
      .filter((f) => f.endsWith('.svg'))
      .sort()
      .map((f) => [f, readFileSync(`${dir}${f}`, 'utf8')])
  )
}

const readEditorFixtures = (): Record<string, { source: string; outline: string | null }> => {
  const dir = fileURLToPath(new URL('../tests/fixtures/editor-roundtrip/', import.meta.url))
  const fixtures: Record<string, { source: string; outline: string | null }> = {}
  for (const file of readdirSync(dir).filter((f) => f.endsWith('.md')).sort()) {
    const name = file.slice(0, -'.md'.length)
    let outline: string | null = null
    try {
      outline = readFileSync(`${dir}${name}.outline.json`, 'utf8')
    } catch {
      outline = null
    }
    fixtures[name] = { source: readFileSync(`${dir}${file}`, 'utf8'), outline }
  }
  return fixtures
}

/**
 * The vendored asciimath2tex UMD build (`asciimath2tex.<version>.min.js`, the
 * version in the name), so `math-render.test.ts` can run the converter
 * `<mbr-katex>` actually ships rather than a stand-in.
 */
function readAsciiMath2Tex(): string {
  const dir = fileURLToPath(new URL('../crates/mbr-core/templates/', import.meta.url))
  const file = readdirSync(dir).find((name) => /^asciimath2tex\..+\.min\.js$/.test(name))
  if (!file) throw new Error(`no asciimath2tex.*.min.js in ${dir}`)
  return readFileSync(`${dir}${file}`, 'utf8')
}

/**
 * The vendored highlight.js core (`hljs.<version>.js`, the version in the name
 * so an `update-assets.sh --hljs` bump needs no change here).
 */
function readHljsCore(): string {
  const dir = fileURLToPath(new URL('../crates/mbr-core/templates/', import.meta.url))
  const file = readdirSync(dir).find((name) => /^hljs\.\d[^/]*\.js$/.test(name))
  if (!file) throw new Error(`no hljs.<version>.js in ${dir}`)
  return readFileSync(`${dir}${file}`, 'utf8')
}

/**
 * Every embedded highlight.js language module, keyed by language:
 * `hljs.lang.<lang>.<version>.js` (vendored) and `hljs.lang.<lang>.js`
 * (mbr's own grammars).
 */
function readHljsLanguageModules(): Record<string, string> {
  const dir = fileURLToPath(new URL('../crates/mbr-core/templates/', import.meta.url))
  const modules: Record<string, string> = {}
  for (const name of readdirSync(dir)) {
    const match = /^hljs\.lang\.([a-z0-9-]+)\.(?:\d[^/]*\.)?js$/.exec(name)
    if (match) modules[match[1]] = readFileSync(`${dir}${name}`, 'utf8')
  }
  return modules
}

/**
 * The Rust half of the PDF export contract (`src/pdf_export/mod.rs`), whose
 * string literals `export-ready.test.ts` pins against the page's constants, or
 * `null` if that module is missing (the test then fails, naming it).
 */
function readPdfExportRs(): string | null {
  const path = fileURLToPath(new URL('../src/pdf_export/mod.rs', import.meta.url))
  return existsSync(path) ? readFileSync(path, 'utf8') : null
}

export default defineConfig({
  define: {
    __MBR_THEME_CSS__: JSON.stringify(themeCss),
    // The slides' own sheet (loaded only while a deck plays): the exit button
    // and the kanban slide rules live there.
    __MBR_REVEAL_SLIDES_CSS__: JSON.stringify(readRepoFile('../crates/mbr-core/templates/reveal-slides.css')),
    // mbr-report.test.ts: the button's place in the header, and the names the
    // app and the page both spell.
    __MBR_NAV_TEMPLATE__: JSON.stringify(readRepoFile('../crates/mbr-core/templates/_nav.html')),
    __MBR_REPORT_UPDATE_RS__: JSON.stringify(
      ['mod', 'request'].map((name) => readRepoFile(`../src/report_update/${name}.rs`)).join('\n')
    ),
    __MBR_HEAD_TEMPLATE__: JSON.stringify(readRepoFile('../crates/mbr-core/templates/_head.html')),
    // The classic script that turns the templates' `data-mbr-globals` JSON
    // blocks into page globals (strict-CSP pages), for bootstrap.test.ts.
    __MBR_BOOTSTRAP_JS__: JSON.stringify(readRepoFile('../crates/mbr-core/templates/mbr-bootstrap.js')),
    // Pico itself, for the flashcard deck's guard against its [role=group] rules.
    __MBR_PICO_CSS__: JSON.stringify(readRepoFile('../crates/mbr-core/templates/pico-main/pico.min.css')),
    __MBR_APP_BRIDGE_SWIFT__: JSON.stringify(readRepoFile('../apple/ios/MBRMobile/Web/AppBridge.swift')),
    __MBR_ICON_SVGS__: JSON.stringify(readIconSvgs()),
    __MBR_EDITOR_FIXTURES__: JSON.stringify(readEditorFixtures()),
    // Shared with mbr-core's `editor_math_parity`; under tests/fixtures/ so the
    // Nix test sandbox (flake.nix's source filter) has it too.
    __MBR_ASCIIMATH2TEX_JS__: JSON.stringify(readAsciiMath2Tex()),
    __MBR_PDF_EXPORT_RS__: JSON.stringify(readPdfExportRs()),
    // highlight.js core plus every embedded language module (vendored and
    // mbr's own), for hljs-accounting.test.ts and mbr-hljs.test.ts.
    __MBR_HLJS_CORE_JS__: JSON.stringify(readHljsCore()),
    __MBR_HLJS_LANGUAGE_MODULES__: JSON.stringify(readHljsLanguageModules()),
    __MBR_EDITOR_MATH_CASES__: JSON.stringify(readRepoFile('../tests/fixtures/editor-math-cases.json')),
  },
  test: {
    environment: 'happy-dom',
    include: ['src/**/*.test.ts', 'vite-plugins/**/*.test.ts'],
    setupFiles: ['./src/test-setup.ts'],
    benchmark: {
      include: ['src/**/*.bench.ts'],
    },
  },
})
