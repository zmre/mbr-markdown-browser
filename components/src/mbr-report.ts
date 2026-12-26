/**
 * `<mbr-report>`: "Update charts and tables" on a Ledgeline report (main
 * bundle).
 *
 * Only in mbr's own window: the server says so with `reportUpdate` in
 * `__MBR_CONFIG__` (editing on, `ledgeline-reporter` found), never `mbr -s`, a
 * static build or a host app. On a `type: report` note with a
 * `ledgeline-report` block it draws a button beside `<mbr-slides>`' and
 * `<mbr-flashcards>`', in their style.
 *
 * A press only *asks*: it posts `mbr:update-report:` and the note's
 * repository-relative path over the window's IPC channel. The app checks the
 * request, asks the reader for permission in a system dialog the first time,
 * runs the tool and shows the result (`src/report_update/`). It then either
 * reloads the page or calls {@link MbrReportElement.finish}, so the spinner
 * always stops.
 *
 * Unlike its two neighbours it stays in the header on a narrow window: a third
 * floating button would crowd the corner.
 */
import { LitElement, html, nothing, type TemplateResult } from 'lit'
import { customElement, state } from 'lit/decorators.js'
import { waitForDom } from './dynamic-loader.js'
import { icon, iconRefreshCw } from './icons.ts'
import { MbrSlidesElement } from './mbr-slides.js'
import { REPORT_QUERY_CLASS } from './mbr-hljs.js'
import { currentDocumentPath } from './task-toggle.js'

/** Must match `IPC_UPDATE_REPORT_PREFIX` in `src/report_update/request.rs`. */
export const IPC_UPDATE_REPORT_PREFIX = 'mbr:update-report:'

const LABEL = 'Update charts and tables'

@customElement('mbr-report')
export class MbrReportElement extends LitElement {
  /** This page's report, or `null` when there is nothing to update here. */
  @state() private _path: string | null = null
  @state() private _busy = false

  override connectedCallback(): void {
    super.connectedCallback()
    void waitForDom().then(() => {
      const isReport =
        window.__MBR_CONFIG__?.reportUpdate === true &&
        window.frontmatter?.['type'] === 'report' &&
        document.querySelector(`main pre > code.${REPORT_QUERY_CLASS}`)
      this._path = isReport ? currentDocumentPath() : null
    })
  }

  /**
   * The run is over and the page stays. Called by the app, by this name, from
   * a Rust string (`FINISH_SCRIPT`); `mbr-report.test.ts` pins it.
   */
  finish(): void {
    this._busy = false
  }

  private _update(): void {
    // `aria-disabled`, not `disabled`, so the button keeps keyboard focus.
    if (this._busy || !this._path || !window.ipc) return
    this._busy = true
    window.ipc.postMessage(IPC_UPDATE_REPORT_PREFIX + this._path)
  }

  override render(): TemplateResult | typeof nothing {
    if (!this._path) return nothing
    const glyph = this._busy ? html`<span class="loading-spinner"></span>` : icon(iconRefreshCw)
    // prettier-ignore
    return html`<button type="button" class="mbr-icon-btn" @click=${() => this._update()} aria-label=${LABEL} title=${LABEL} aria-busy=${this._busy} aria-disabled=${this._busy}>${glyph}</button>`
  }

  // <mbr-slides>' own sheet, as <mbr-flashcards> uses it: no second copy of
  // the button and spinner rules on every page.
  static override styles = MbrSlidesElement.styles
}

declare global {
  interface HTMLElementTagNameMap {
    'mbr-report': MbrReportElement
  }
}
