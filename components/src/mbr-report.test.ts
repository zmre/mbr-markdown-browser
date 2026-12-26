import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import './mbr-report.js'
import { IPC_UPDATE_REPORT_PREFIX, type MbrReportElement } from './mbr-report.js'
import { MbrSlidesElement } from './mbr-slides.js'

/** `src/report_update/request.rs`, read by vitest.config.ts. */
declare const __MBR_REPORT_UPDATE_RS__: string
/** `_nav.html`, read by vitest.config.ts. */
declare const __MBR_NAV_TEMPLATE__: string

const QUERY = '<main><details><pre><code class="language-ledgeline-report">balance</code></pre></details></main>'
const postMessage = vi.fn()

let element: MbrReportElement

/** A page that shows the button; each test takes one condition away. */
function installReport(): void {
  document.body.innerHTML = QUERY
  window.__MBR_CONFIG__ = { serverMode: true, guiMode: true, editEnabled: true, reportUpdate: true }
  window.frontmatter = { type: 'report', markdown_source: 'books/july.md' }
  window.ipc = { postMessage }
}

async function mount(): Promise<MbrReportElement> {
  element = document.createElement('mbr-report')
  document.body.append(element)
  await new Promise((resolve) => setTimeout(resolve, 0))
  await element.updateComplete
  return element
}

const button = (): HTMLButtonElement | null => element.shadowRoot!.querySelector('button')

async function press(): Promise<void> {
  button()!.click()
  await element.updateComplete
}

describe('UNIT MbrReportElement', () => {
  beforeEach(() => {
    postMessage.mockReset()
    installReport()
  })

  afterEach(() => {
    document.body.innerHTML = ''
    delete window.__MBR_CONFIG__
    delete window.frontmatter
    delete window.ipc
  })

  it('shows a labelled button on a report', async () => {
    await mount()
    expect(button()!.getAttribute('aria-label')).toBe('Update charts and tables')
    expect(button()!.title).toBe('Update charts and tables')
    expect(button()!.querySelector('svg')).not.toBeNull()
    expect(button()!.getAttribute('aria-busy')).toBe('false')
  })

  const hidden: [string, () => void][] = [
    ['the app did not offer it (mbr -s, a build, a host app, editing off, no tool)', () => delete window.__MBR_CONFIG__!.reportUpdate],
    ['reportUpdate is false', () => (window.__MBR_CONFIG__!.reportUpdate = false)],
    ['the note is another type', () => (window.frontmatter!['type'] = 'reports')],
    ['the note has no type', () => delete window.frontmatter!['type']],
    ['the page has no frontmatter', () => delete window.frontmatter],
    ['there is no report block', () => (document.body.innerHTML = '<main><pre><code class="language-ledger">x</code></pre></main>')],
    ['the block is outside the note', () => (document.body.innerHTML = '<main></main><pre><code class="language-ledgeline-report">x</code></pre>')],
    ['the note has no source path', () => delete window.frontmatter!['markdown_source']],
  ]
  it.each(hidden)('draws nothing when %s', async (_why, change) => {
    change()
    await mount()
    expect(button()).toBeNull()
  })

  it('asks the app for this note, once, and shows it is busy', async () => {
    await mount()
    await press()
    await press()
    expect(postMessage.mock.calls).toEqual([['mbr:update-report:books/july.md']])
    expect(button()!.getAttribute('aria-busy')).toBe('true')
    expect(button()!.getAttribute('aria-disabled')).toBe('true')
    expect(button()!.querySelector('.loading-spinner')).not.toBeNull()
  })

  it('stops the spinner when the app says the run is over, and can ask again', async () => {
    await mount()
    await press()
    element.finish()
    await element.updateComplete
    expect(button()!.getAttribute('aria-busy')).toBe('false')
    await press()
    expect(postMessage).toHaveBeenCalledTimes(2)
  })

  it('does not start spinning without an app to ask', async () => {
    delete window.ipc
    await mount()
    await press()
    expect(button()!.getAttribute('aria-busy')).toBe('false')
  })

  it('stays in the header when narrow: not the class the floating-button rule hides', async () => {
    await mount()
    expect(button()!.classList.contains('play-slides-btn')).toBe(false)
    expect((element.constructor as typeof MbrReportElement).styles).toBe(MbrSlidesElement.styles)
  })

  it('sits beside the slides and flashcards buttons', () => {
    expect(__MBR_NAV_TEMPLATE__).toContain(
      '<li><mbr-slides></mbr-slides><mbr-flashcards></mbr-flashcards><mbr-report></mbr-report></li>'
    )
  })

  it('spells the names the app spells', async () => {
    expect(__MBR_REPORT_UPDATE_RS__).toContain(`IPC_UPDATE_REPORT_PREFIX: &str = "${IPC_UPDATE_REPORT_PREFIX}"`)
    expect(__MBR_REPORT_UPDATE_RS__).toContain("document.querySelector('mbr-report')")
    expect(__MBR_REPORT_UPDATE_RS__).toContain('.finish')
    await mount()
    expect(typeof element.finish).toBe('function')
  })
})
