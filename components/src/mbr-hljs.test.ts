import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The loader fetches scripts and defers the highlight pass to idle time;
 * neither happens under happy-dom, so both are stood in for. `idleTasks`
 * holds the deferred passes until a test runs them.
 */
const mocks = vi.hoisted(() => ({
  loadScript: vi.fn((_src: string) => Promise.resolve()),
  loadCss: vi.fn((_href: string) => Promise.resolve()),
  idleTasks: [] as Array<() => void>,
}))

vi.mock('./dynamic-loader.ts', () => ({
  waitForDom: () => Promise.resolve(),
  loadScript: mocks.loadScript,
  loadCss: mocks.loadCss,
  getMbrAssetBase: () => '/.mbr/',
  scheduleIdleTask: (task: () => void) => {
    mocks.idleTasks.push(task)
  },
}))

import {
  HIGHLIGHT_SELECTOR,
  LOCAL_LANGUAGE_ALIASES,
  LOCAL_LANGUAGES,
  highlightableCodeBlocks,
  hljsSettled,
  languageModuleFor,
  modulesToLoad,
} from './mbr-hljs.ts'

declare const __MBR_HLJS_CORE_JS__: string
declare const __MBR_HLJS_LANGUAGE_MODULES__: Record<string, string>

function stubHljs(): { highlightAll: ReturnType<typeof vi.fn>; configure: ReturnType<typeof vi.fn> } {
  const hljs = { highlightAll: vi.fn(), configure: vi.fn() }
  vi.stubGlobal('hljs', hljs)
  return hljs
}

async function flush(): Promise<void> {
  for (let i = 0; i < 4; i++) await new Promise((resolve) => setTimeout(resolve, 0))
}

async function mount(): Promise<HTMLElement> {
  const el = document.createElement('mbr-hljs')
  document.body.appendChild(el)
  await flush()
  return el
}

/** Whether `promise` has settled by now. */
async function isSettled(promise: Promise<unknown>): Promise<boolean> {
  let settled = false
  void promise.then(() => (settled = true))
  await flush()
  return settled
}

const CODE = '<pre><code class="language-rust">fn main() {}</code></pre>'

describe('UNIT MbrHljsElement / hljsSettled', () => {
  beforeEach(() => {
    document.body.innerHTML = ''
    mocks.idleTasks.length = 0
  })

  afterEach(() => {
    document.body.innerHTML = ''
    delete window.__MBR_EXPORT__
    vi.unstubAllGlobals()
    vi.clearAllMocks()
  })

  it('loads nothing for a page without code', async () => {
    await mount()
    expect(mocks.loadScript).not.toHaveBeenCalled()
    await expect(hljsSettled()).resolves.toBeUndefined()
  })

  it('settles only after the idle-time highlight pass has run', async () => {
    document.body.innerHTML = CODE
    const hljs = stubHljs()
    await mount()

    expect(mocks.loadScript).toHaveBeenCalledWith('/.mbr/hljs.lang.rust.js')
    const settled = hljsSettled()
    expect(await isSettled(settled)).toBe(false)
    expect(mocks.idleTasks).toHaveLength(1)

    mocks.idleTasks[0]()
    expect(hljs.highlightAll).toHaveBeenCalledTimes(1)
    expect(await isSettled(settled)).toBe(true)
  })

  it('in a PDF export, highlights at once instead of at idle', async () => {
    window.__MBR_EXPORT__ = { links: 'strip', paperWidthIn: 8.5, paperHeightIn: 11, margin: '0.5in' }
    document.body.innerHTML = CODE
    const hljs = stubHljs()
    await mount()
    await hljsSettled()

    expect(mocks.idleTasks).toHaveLength(0)
    expect(hljs.highlightAll).toHaveBeenCalledTimes(1)
  })

  it('never loads a language for a host-claimed block (no CDN fetch for "ledgeline")', async () => {
    document.body.innerHTML =
      '<pre data-mbr-claimed="ledgeline-report"><code class="language-ledgeline-report">balance</code></pre>'
    stubHljs()
    await mount()
    expect(mocks.loadScript).not.toHaveBeenCalled()
    expect(mocks.loadCss).not.toHaveBeenCalled()
  })

  it('never loads anything for a report query, claimed or not', async () => {
    document.body.innerHTML = '<pre><code class="language-ledgeline-report">balance</code></pre>'
    stubHljs()
    await mount()
    expect(mocks.loadScript).not.toHaveBeenCalled()
    expect(mocks.loadCss).not.toHaveBeenCalled()
  })

  it('leaves a report query out while highlighting the rest of the page', async () => {
    document.body.innerHTML = CODE + '<pre><code class="language-ledgeline-report">balance</code></pre>'
    stubHljs()
    await mount()
    expect(mocks.loadScript.mock.calls.map(([src]) => src)).toEqual(['/.mbr/hljs.js', '/.mbr/hljs.lang.rust.js'])
    const matched = [...document.querySelectorAll(HIGHLIGHT_SELECTOR)].map((el) => el.className)
    expect(matched).toEqual(['language-rust'])
  })

  it('reads a hyphenated language name whole', async () => {
    document.body.innerHTML = '<pre><code class="language-python-repl">&gt;&gt;&gt; 1</code></pre>'
    stubHljs()
    await mount()
    const loaded = mocks.loadScript.mock.calls.map(([src]) => src)
    expect(loaded).toHaveLength(2)
    expect(loaded[1]).toMatch(/\/languages\/python-repl\.min\.js$/)
  })

  it('highlights the other blocks and keeps hljs off the claimed ones', async () => {
    document.body.innerHTML =
      CODE +
      '<details class="mbr-fence-collapsed"><summary>Show query</summary>' +
      '<pre data-mbr-claimed="ledgeline-report"><code class="language-ledgeline-report">balance</code></pre></details>'
    const hljs = stubHljs()
    await mount()
    expect(mocks.loadScript.mock.calls.map(([src]) => src)).toEqual(['/.mbr/hljs.js', '/.mbr/hljs.lang.rust.js'])
    mocks.idleTasks[0]()
    expect(hljs.configure).toHaveBeenCalledWith({ cssSelector: HIGHLIGHT_SELECTOR })
    expect(hljs.highlightAll).toHaveBeenCalledTimes(1)
  })

  it('the highlight selector matches unclaimed blocks only', () => {
    document.body.innerHTML = CODE + '<pre data-mbr-claimed="chart"><code class="language-chart">x</code></pre>'
    const matched = [...document.querySelectorAll(HIGHLIGHT_SELECTOR)].map((el) => el.className)
    expect(matched).toEqual(['language-rust'])
    expect(highlightableCodeBlocks(document).map((el) => el.className)).toEqual(['language-rust'])
  })

  it('settles, not rejects, when hljs fails to load', async () => {
    document.body.innerHTML = CODE
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    mocks.loadScript.mockImplementationOnce(() => Promise.reject(new Error('offline')))
    await mount()
    await expect(hljsSettled()).resolves.toBeUndefined()
  })
})

describe('UNIT languageModuleFor', () => {
  it('maps fence aliases to the embedded module that declares them', () => {
    expect(languageModuleFor('hledger')).toBe('ledger')
    expect(languageModuleFor('journal')).toBe('ledger')
    expect(languageModuleFor('HLedger')).toBe('ledger')
    expect(languageModuleFor('bean')).toBe('beancount')
    expect(languageModuleFor('js')).toBe('javascript')
    expect(languageModuleFor('tsx')).toBe('typescript')
    expect(languageModuleFor('sh')).toBe('bash')
    expect(languageModuleFor('yml')).toBe('yaml')
    expect(languageModuleFor('html')).toBe('xml')
    expect(languageModuleFor('svg')).toBe('xml')
    expect(languageModuleFor('rs')).toBe('rust')
    expect(languageModuleFor('golang')).toBe('go')
    expect(languageModuleFor('docker')).toBe('dockerfile')
  })

  it('leaves every other name as it is, lower-cased', () => {
    for (const name of ['ledger', 'beancount', 'rust', 'yaml', 'haskell', 'toString', 'constructor']) {
      expect(languageModuleFor(name)).toBe(name.toLowerCase())
    }
    expect(languageModuleFor('Haskell')).toBe('haskell')
  })

  it('maps only to embedded modules', () => {
    for (const [alias, module] of LOCAL_LANGUAGE_ALIASES) {
      expect(LOCAL_LANGUAGES.has(module), `${alias} -> ${module}`).toBe(true)
    }
  })

  it('maps only aliases the target module itself registers', () => {
    // A fresh core with every bundled grammar removed, then the module file
    // alone: the alias must resolve to the module's own grammar, or the
    // class would still be unknown after the load.
    for (const [alias, module] of LOCAL_LANGUAGE_ALIASES) {
      const holder = { exports: {} as unknown }
      new Function('module', 'exports', __MBR_HLJS_CORE_JS__)(holder, holder.exports)
      const hljs = holder.exports as {
        listLanguages(): string[]
        unregisterLanguage(name: string): void
        getLanguage(name: string): { name?: string } | undefined
      }
      for (const name of hljs.listLanguages()) hljs.unregisterLanguage(name)
      const source = __MBR_HLJS_LANGUAGE_MODULES__[module]
      expect(source, `no embedded module file for ${module}`).toBeTypeOf('string')
      new Function('hljs', source)(hljs)
      expect(hljs.getLanguage(alias), `${alias} after loading ${module}`).toBeDefined()
      expect(hljs.getLanguage(alias)).toBe(hljs.getLanguage(module))
    }
  })

  it('every embedded language has a module file', () => {
    for (const language of LOCAL_LANGUAGES) {
      expect(__MBR_HLJS_LANGUAGE_MODULES__[language], language).toBeTypeOf('string')
    }
  })
})

describe('UNIT modulesToLoad', () => {
  it('skips names the core already knows and resolves the rest once each', () => {
    const known = new Set(['js', 'cs', 'rust'])
    const modules = modulesToLoad(['js', 'cs', 'rust', 'hledger', 'ledger', 'bean', 'haskell', 'Yml'], (n) =>
      known.has(n)
    )
    expect([...modules]).toEqual(['ledger', 'beancount', 'haskell', 'yaml'])
  })

  it('the vendored core already knows common aliases, so they load nothing', () => {
    const holder = { exports: {} as unknown }
    new Function('module', 'exports', __MBR_HLJS_CORE_JS__)(holder, holder.exports)
    const hljs = holder.exports as { getLanguage(name: string): unknown }
    const modules = modulesToLoad(['js', 'ts', 'html', 'cs', 'kt', 'cpp', 'toml', 'hledger', 'haskell'], (n) =>
      Boolean(hljs.getLanguage(n))
    )
    expect([...modules]).toEqual(['ledger', 'haskell'])
  })
})

describe('UNIT MbrHljsElement / plain-text accounting fences', () => {
  beforeEach(() => {
    document.body.innerHTML = ''
  })

  afterEach(() => {
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
    vi.clearAllMocks()
  })

  it('loads the local ledger and beancount modules once each, never the CDN', async () => {
    document.body.innerHTML = ['ledger', 'hledger', 'journal', 'beancount', 'bean']
      .map((lang) => `<pre><code class="language-${lang}">2026-01-01 x</code></pre>`)
      .join('')
    stubHljs()
    await mount()
    expect(mocks.loadScript.mock.calls.map(([src]) => src).sort()).toEqual([
      '/.mbr/hljs.js',
      '/.mbr/hljs.lang.beancount.js',
      '/.mbr/hljs.lang.ledger.js',
    ])
  })
})

describe('UNIT MbrHljsElement / languages the core already has', () => {
  afterEach(() => {
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
    vi.clearAllMocks()
  })

  it('fetches no module for a name the loaded core resolves, and no CDN file for an alias', async () => {
    document.body.innerHTML = ['js', 'html', 'cs', 'hledger']
      .map((lang) => `<pre><code class="language-${lang}">x</code></pre>`)
      .join('')
    const known = new Set(['js', 'html', 'cs'])
    vi.stubGlobal('hljs', {
      highlightAll: vi.fn(),
      configure: vi.fn(),
      getLanguage: (name: string) => (known.has(name) ? {} : undefined),
    })
    await mount()
    expect(mocks.loadScript.mock.calls.map(([src]) => src)).toEqual(['/.mbr/hljs.js', '/.mbr/hljs.lang.ledger.js'])
  })
})
