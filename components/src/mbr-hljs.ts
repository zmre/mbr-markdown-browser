/**
 * Highlight.js dynamic loader component.
 *
 * Scans the page for code blocks with language classes and dynamically loads
 * only the HLJS core, CSS, and required language modules. Languages not embedded
 * locally are fetched from CDN.
 *
 * Detection: <code class="language-*"> elements, except inside a block an
 * embedding app claimed (`<pre data-mbr-claimed="LANG">`, `claimed_languages`
 * in config): the app renders those itself, so they are neither highlighted
 * nor used to pick a language to load. The same goes for report queries
 * (`language-ledgeline-report`), which nothing can highlight.
 */
import { LitElement, nothing } from 'lit'
import { customElement } from 'lit/decorators.js'
import { waitForDom, loadScript, loadCss, getMbrAssetBase } from './dynamic-loader.ts'
import { scheduleRenderTask } from './export-mode.ts'

/** Window with HLJS global */
interface WindowWithHljs extends Window {
  hljs?: {
    highlightAll: () => void
    configure?: (options: { cssSelector?: string }) => void
    getLanguage?: (name: string) => unknown
  }
}

/** The attribute `html.rs` puts on the `<pre>` of a host-claimed fence. */
export const CLAIMED_ATTR = 'data-mbr-claimed'

/**
 * The class of a Ledgeline report query (```` ```ledgeline-report ````). It is
 * not a programming language: no highlighter exists for it, here or on the
 * CDN, so its blocks are left alone and nothing is fetched for them, claimed
 * by a host or not.
 */
export const REPORT_QUERY_CLASS = 'language-ledgeline-report'

/**
 * What `highlightAll()` highlights: hljs's default (`pre code`) minus the
 * blocks a host claimed and report queries.
 */
export const HIGHLIGHT_SELECTOR = `pre:not([${CLAIMED_ATTR}]) code:not(.${REPORT_QUERY_CLASS})`

/**
 * The page's code blocks with a language class, minus host-claimed ones and
 * report queries.
 */
export function highlightableCodeBlocks(root: ParentNode): Element[] {
  return [...root.querySelectorAll(`code[class*="language-"]:not(.${REPORT_QUERY_CLASS})`)].filter(
    (el) => !el.closest(`[${CLAIMED_ATTR}]`)
  )
}

/** Languages embedded locally (matches embedded_hljs.rs `HLJS_LANGUAGES`) */
export const LOCAL_LANGUAGES: ReadonlySet<string> = new Set([
  'bash',
  'beancount',
  'css',
  'dockerfile',
  'go',
  'java',
  'javascript',
  'json',
  'ledger',
  'markdown',
  'nix',
  'python',
  'ruby',
  'rust',
  'scala',
  'sql',
  'typescript',
  'xml',
  'yaml',
])

/**
 * Fence names that an embedded language module registers as an alias, mapped
 * to that module. The class name otherwise names the file to load, so
 * without this ```` ```js ```` would ask the CDN for `js.min.js` and
 * ```` ```hledger ```` for `hledger.min.js`, neither of which exists.
 *
 * Only aliases the module itself declares (highlight.js 11.12.0's `aliases`
 * for the vendored grammars, ours for `ledger`/`beancount`), so the class
 * resolves once the module has loaded; `mbr-hljs.test.ts` holds every entry
 * to that by loading the real files. Names spelled with other characters than
 * word characters and hyphens (`c++`, `c#`) never reach here whole:
 * `_extractLanguages` takes `[\w-]+`.
 */
export const LOCAL_LANGUAGE_ALIASES: ReadonlyMap<string, string> = new Map([
  ['sh', 'bash'],
  ['zsh', 'bash'],
  ['bean', 'beancount'],
  ['docker', 'dockerfile'],
  ['golang', 'go'],
  ['jsp', 'java'],
  ['js', 'javascript'],
  ['jsx', 'javascript'],
  ['mjs', 'javascript'],
  ['cjs', 'javascript'],
  ['jsonc', 'json'],
  ['json5', 'json'],
  ['hledger', 'ledger'],
  ['journal', 'ledger'],
  ['ldg', 'ledger'],
  ['md', 'markdown'],
  ['mkdown', 'markdown'],
  ['mkd', 'markdown'],
  ['nixos', 'nix'],
  ['py', 'python'],
  ['gyp', 'python'],
  ['ipython', 'python'],
  ['rb', 'ruby'],
  ['gemspec', 'ruby'],
  ['podspec', 'ruby'],
  ['thor', 'ruby'],
  ['irb', 'ruby'],
  ['rs', 'rust'],
  ['ts', 'typescript'],
  ['tsx', 'typescript'],
  ['mts', 'typescript'],
  ['cts', 'typescript'],
  ['html', 'xml'],
  ['xhtml', 'xml'],
  ['rss', 'xml'],
  ['atom', 'xml'],
  ['xjb', 'xml'],
  ['xsd', 'xml'],
  ['xsl', 'xml'],
  ['plist', 'xml'],
  ['wsf', 'xml'],
  ['svg', 'xml'],
  ['yml', 'yaml'],
])

/**
 * The language module a `language-X` class needs, lower case (`hledger` →
 * `ledger`, `JS` → `javascript`, `Haskell` → `haskell`).
 */
export function languageModuleFor(language: string): string {
  const lower = language.toLowerCase()
  return LOCAL_LANGUAGE_ALIASES.get(lower) ?? lower
}

/**
 * The module files a page's fence names need once the core has loaded:
 * none for a name the core already knows (the vendored build bundles ~35
 * common grammars with their aliases: `cs`, `kt`, `cpp`, `toml`, …), else
 * the module `languageModuleFor` names, each once.
 */
export function modulesToLoad(names: Iterable<string>, known: (name: string) => boolean): Set<string> {
  const modules = new Set<string>()
  for (const name of names) {
    if (!known(name)) modules.add(languageModuleFor(name))
  }
  return modules
}

/** HLJS version - must match embedded version in embedded_hljs.rs */
const HLJS_VERSION = '11.12.0'

/** CDN base URL for languages not embedded locally */
const CDN_BASE = `https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@${HLJS_VERSION}/build`

/**
 * The initial highlight in flight, if any: set when the page's code blocks are
 * found, settled once hljs and its languages have loaded and the highlight
 * pass has run (or anything along the way failed).
 */
let initialRender: Promise<void> | null = null

/**
 * Resolves once the page's code has been highlighted, at once when there is
 * none or highlighting has not started. Never rejects. The hljs counterpart of
 * `mermaidSettled()` / `mathSettled()`, for the PDF export's readiness wait
 * (`export-ready.ts`).
 */
export function hljsSettled(): Promise<void> {
  return initialRender ?? Promise.resolve()
}

@customElement('mbr-hljs')
export class MbrHljsElement extends LitElement {
  private _initialized = false

  override connectedCallback() {
    super.connectedCallback()
    waitForDom().then(() => {
      // Claimed synchronously, in the same callback that finds the blocks, so
      // `hljsSettled()` is never asked between the two.
      if (this._initialized) return
      this._initialized = true

      // Find all code blocks with language classes, minus host-claimed ones
      const codeBlocks = highlightableCodeBlocks(document)
      if (codeBlocks.length === 0) return

      // Extract unique languages needed
      const languages = this._extractLanguages(codeBlocks)
      if (languages.size === 0) return

      initialRender = this._enhance(languages).catch((e) => console.warn('hljs failed to load:', e))
    })
  }

  private async _enhance(languages: Set<string>) {
    const assetBase = getMbrAssetBase()

    // Step 1: Load CSS and core HLJS in parallel (CSS doesn't depend on JS)
    await Promise.all([
      loadCss(`${assetBase}hljs.atom-one-dark.css`),
      loadScript(`${assetBase}hljs.js`),
    ])

    // Step 2: NOW load language files (window.hljs is defined)
    // Language files call hljs.registerLanguage() on load, so core must be loaded first
    const hljsCore = (window as WindowWithHljs).hljs
    const modules = [...modulesToLoad(languages, (name) => Boolean(hljsCore?.getLanguage?.(name)))]
    const langLoads = modules.map((lang) =>
      LOCAL_LANGUAGES.has(lang)
        ? loadScript(`${assetBase}hljs.lang.${lang}.js`)
        : loadScript(`${CDN_BASE}/languages/${lang}.min.js`)
    )
    const results = await Promise.allSettled(langLoads)
    for (const [i, result] of results.entries()) {
      if (result.status === 'rejected') {
        const lang = modules[i]
        console.warn(`hljs: failed to load language "${lang}"`, result.reason)
      }
    }

    // Step 3: Highlight during idle time to avoid blocking the main thread
    // (at once in a PDF export, where idle time comes late).
    await new Promise<void>((resolve) => {
      scheduleRenderTask(() => {
        try {
          const hljs = (window as WindowWithHljs).hljs
          hljs?.configure?.({ cssSelector: HIGHLIGHT_SELECTOR })
          hljs?.highlightAll()
        } finally {
          resolve()
        }
      })
    })
  }

  /**
   * Extract unique language names from code block class attributes.
   * Handles both "language-X" and "lang-X" patterns.
   */
  private _extractLanguages(codeBlocks: readonly Element[]): Set<string> {
    const langs = new Set<string>()
    codeBlocks.forEach((el) => {
      // The whole name, hyphens included (`python-repl`, as hljs itself reads it).
      const match = el.className.match(/(?:language|lang)-([\w-]+)/)
      if (match) {
        langs.add(match[1])
      }
    })
    return langs
  }

  // This component renders nothing - it only loads resources
  override render() {
    return nothing
  }
}

declare global {
  interface HTMLElementTagNameMap {
    'mbr-hljs': MbrHljsElement
  }
}
