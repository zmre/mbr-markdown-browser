/**
 * In-document task behaviour: clickable checkboxes and the deep-link jump.
 *
 * Two small jobs that both belong to the rendered page rather than to the task
 * panel, and therefore ship in the main bundle:
 *
 * 1. **Toggling.** With editing on, `.mbr-task-check` inputs lose their
 *    `disabled` attribute and one delegated listener on `main#wrapper` turns a
 *    left click into "done ↔ open" and a right click into "canceled ↔ open"
 *    (TASKS_SPEC.md's editing section). One listener, not one per box: a daily
 *    note can carry hundreds.
 * 2. **Jumping.** The task panel's `Enter` navigates to
 *    `{url_path}#mbr-task-42` for a checkbox, or `{url_path}#mbr-marker-42`
 *    for an incomplete marker (`TK`/`TODO`/…, which has no checkbox to carry
 *    an id, so `markdown.rs` puts one on the highlight span instead). This
 *    element handles **both**: it scrolls that line clear of the sticky header
 *    and flashes it, on load and on every `hashchange`.
 *
 * The jump half runs everywhere, including static builds: `task_checkbox_html`
 * emits the `id` in every mode, so a bookmarked deep link works on a built site
 * even though nothing there can produce one. (Marker anchors additionally
 * depend on `mark_incomplete`, which is off by default in a build.) The toggle
 * half self-gates on `isEditEnabled()`, which is false in a build.
 *
 * Only the checkbox half is writable, and it needs no marker guard of its own:
 * `checkboxFrom` requires an `HTMLInputElement` carrying `.mbr-task-check`,
 * which a marker's `<span class="mbr-incomplete">` can never be.
 *
 * # Why the page does not reload any more
 *
 * A successful write makes the server broadcast a file change, and this used to
 * let `<mbr-live-reload>` re-render the page — the render being the only thing
 * that could draw a newly stamped `@done(...)` chip. It no longer does: the
 * edit token lives in memory for the life of the page (`edit-token.ts`), so a
 * reload after every checkbox would 401 the next click on a token-protected
 * server. The write suppresses its own reload and this element finishes the job
 * instead — the optimistic flip covers the box, the status attribute and the
 * strikethrough, and the response's source line redraws the chip. On failure no
 * broadcast happens, and the flip is reverted.
 */
import { LitElement, nothing } from 'lit'
import { customElement } from 'lit/decorators.js'
import { waitForDom } from './dynamic-loader.js'
import { isEditEnabled } from './shared.js'
import { alertDialog, isDialogOpen } from './dialog.js'
import { offerReload } from './stale-note.js'
import { syncDoneChip } from './task-chips.js'
import {
  applyCheckboxStatus,
  checkboxStatus,
  currentDocumentPath,
  nextCancelStatus,
  nextToggleStatus,
  toggleTask,
} from './task-toggle.js'
import type { TaskStatus, TaskToggleOutcome } from './tasks/types.js'

/** Class marking a checkbox this element has made interactive. */
const EDITABLE_CLASS = 'mbr-task-editable'

/** Class driving the arrival flash; the animation lives in `theme.css`. */
const FLASH_CLASS = 'mbr-task-flash'

/** Clearance above and below a task before it counts as "on screen". */
const SCROLL_PADDING = 24

/** Belt-and-braces flash cleanup for browsers that skip `animationend`. */
const FLASH_TIMEOUT_MS = 2500

/**
 * The element **id** a task-ish fragment names, or `null`.
 *
 * Returns the id rather than the line number so one regex covers both anchors
 * the renderer emits — `mbr-task-<n>` on a checkbox (`html.rs`) and
 * `mbr-marker-<n>` on an incomplete-marker highlight (`markdown.rs`) — and the
 * caller can hand it straight to `getElementById` without re-deciding which
 * prefix it just matched.
 *
 * Deliberately strict: `#mbr-task-4` and `#mbr-marker-4` are jumps;
 * `#mbr-task-4x`, `#mbr-tasks` and `#mbr-markers` are somebody else's anchor
 * and must never reach the flash.
 */
export function taskAnchorFromHash(hash: string): string | null {
  const match = /^#?(mbr-(?:task|marker)-(\d+))$/.exec(hash)
  if (!match) return null
  const line = Number(match[2])
  return Number.isSafeInteger(line) && line > 0 ? match[1] : null
}

/** Height of the sticky page header, which a jump must not land underneath. */
function stickyHeaderHeight(): number {
  const header = document.querySelector<HTMLElement>('body > header')
  return header?.getBoundingClientRect().height ?? 0
}

/**
 * Scroll `element` clear of the sticky header, doing nothing when it is
 * already comfortably visible.
 *
 * Modelled on `find-in-page.ts`'s `scrollRangeIntoView`, and no-op-when-visible
 * for a specific reason here: the browser performs its own fragment jump on
 * load (correctly, thanks to `scroll-padding-top` in `theme.css`). Scrolling
 * unconditionally would fight that with a second, differently-computed jump.
 */
export function scrollTaskIntoView(element: Element, topInset: number): void {
  const rect = element.getBoundingClientRect()
  // A detached element — and every element under happy-dom — reports zeros.
  if (rect.width === 0 && rect.height === 0) return

  const top = topInset + SCROLL_PADDING
  const bottom = window.innerHeight - SCROLL_PADDING
  if (rect.top >= top && rect.bottom <= bottom) return

  window.scrollTo({ top: Math.max(0, window.scrollY + rect.top - top), behavior: 'auto' })
}

/** The element to highlight for a task: its list item, else the checkbox. */
function flashTarget(input: HTMLElement): HTMLElement {
  return input.closest('li') ?? input
}

/** Which flash owns an element's highlight, so an earlier one cannot end it. */
const flashTokens = new WeakMap<HTMLElement, number>()
let flashCounter = 0

/** Run the arrival flash, restarting it if the same task is re-targeted. */
export function flashTask(element: HTMLElement): void {
  element.classList.remove(FLASH_CLASS)
  // Force a reflow so re-adding the class restarts the animation rather than
  // being coalesced into "no change" — the classic CSS-animation replay.
  void element.offsetWidth
  element.classList.add(FLASH_CLASS)

  const token = ++flashCounter
  flashTokens.set(element, token)
  const clear = () => {
    // Back/forward between two tasks can re-flash this one before the previous
    // run's timeout fires; whoever started last owns the class.
    if (flashTokens.get(element) === token) element.classList.remove(FLASH_CLASS)
  }
  element.addEventListener('animationend', clear, { once: true })
  window.setTimeout(clear, FLASH_TIMEOUT_MS)
}

/**
 * Reveal the task or marker named by `hash`. Returns the element it acted on,
 * or `null` when the fragment is neither, or names a line not on this page.
 */
export function revealTaskFromHash(hash: string): HTMLElement | null {
  const anchor = taskAnchorFromHash(hash)
  if (anchor === null) return null
  const element = document.getElementById(anchor)
  if (!element) return null

  // Generalises to a marker for free: `flashTarget` falls back to the element
  // itself when there is no enclosing `<li>` — which is the usual case for a
  // marker span in a paragraph — and `theme.css` styles the bare
  // `.mbr-task-flash` class rather than a checkbox-specific selector.
  const target = flashTarget(element)
  scrollTaskIntoView(target, stickyHeaderHeight())
  flashTask(target)
  return target
}

/**
 * Scroll any element of the page clear of the sticky header and flash it — the
 * same arrival treatment as a task. Injected into the calendar chunk (which
 * may not import this module) for the agenda's "show me this entry".
 */
export function revealElement(element: HTMLElement): void {
  scrollTaskIntoView(element, stickyHeaderHeight())
  flashTask(element)
}

/** Make every rendered checkbox in `root` interactive. Idempotent. */
export function enableTaskCheckboxes(root: ParentNode): void {
  root.querySelectorAll<HTMLInputElement>('input.mbr-task-check').forEach((input) => {
    input.disabled = false
    input.classList.add(EDITABLE_CLASS)
    input.title = 'Click to complete · right-click to cancel'
  })
}

/** The task checkbox an event landed on, or `null`. */
function checkboxFrom(event: Event): HTMLInputElement | null {
  const target = event.target
  return target instanceof HTMLInputElement && target.classList.contains('mbr-task-check')
    ? target
    : null
}

@customElement('mbr-task-doc')
export class MbrTaskDocElement extends LitElement {
  /** Lines with a write in flight, so a double click cannot race itself. */
  private _inFlight = new Set<number>()

  override connectedCallback() {
    super.connectedCallback()
    window.addEventListener('hashchange', this._handleHashChange)
    waitForDom()
      .then(() => this._install())
      .catch((err) => console.warn('Task document setup failed:', err))
  }

  override disconnectedCallback() {
    super.disconnectedCallback()
    window.removeEventListener('hashchange', this._handleHashChange)
    const wrapper = this._wrapper()
    wrapper?.removeEventListener('click', this._handleClick)
    wrapper?.removeEventListener('contextmenu', this._handleContextMenu)
  }

  private _wrapper(): HTMLElement | null {
    return document.querySelector<HTMLElement>('main#wrapper') ?? document.querySelector('main')
  }

  private _install(): void {
    // The browser has already jumped to the fragment by now; this adds the
    // header clearance and the flash on top of that.
    revealTaskFromHash(window.location.hash)

    if (!isEditEnabled()) return
    const wrapper = this._wrapper()
    if (!wrapper) return
    enableTaskCheckboxes(wrapper)
    wrapper.addEventListener('click', this._handleClick)
    wrapper.addEventListener('contextmenu', this._handleContextMenu)
  }

  private _handleHashChange = () => {
    revealTaskFromHash(window.location.hash)
  }

  private _handleClick = (event: Event) => {
    const input = checkboxFrom(event)
    if (!input) return
    // Deliberately NOT `preventDefault()`. Cancelling a checkbox's click
    // restores its pre-click state *after* the listener returns, which would
    // silently undo the optimistic flip made below. Letting the browser's own
    // flip stand costs nothing, because `data-mbr-task-status` — not
    // `checked` — is what the next click reads back, and `_write` restores
    // both whenever it declines or the server refuses.
    void this._write(input, nextToggleStatus(checkboxStatus(input)))
  }

  private _handleContextMenu = (event: MouseEvent) => {
    const input = checkboxFrom(event)
    if (!input) return
    // Right-click cancels (TASKS_SPEC.md:75), so the context menu must not
    // open on top of it.
    event.preventDefault()
    void this._write(input, nextCancelStatus(checkboxStatus(input)))
  }

  private async _write(input: HTMLInputElement, to: TaskStatus): Promise<void> {
    const previous = checkboxStatus(input)
    const path = currentDocumentPath()
    const line = Number(input.dataset.mbrTaskLine)
    // Every decline restores the box: a left click has already moved it (see
    // `_handleClick`), so returning without this would leave the page claiming
    // a status nothing wrote.
    if (!path || !Number.isSafeInteger(line) || line <= 0 || this._inFlight.has(line)) {
      applyCheckboxStatus(input, previous)
      return
    }

    this._inFlight.add(line)
    applyCheckboxStatus(input, to)
    try {
      const outcome = await toggleTask({ path, line, to })
      if (!outcome.ok) {
        applyCheckboxStatus(input, previous)
        this._report(outcome)
      } else if (outcome.text !== undefined) {
        // The write suppressed its own reload, so this is where a newly
        // stamped `@done(...)` appears — or disappears, on a reopen.
        syncDoneChip(input, outcome.text)
      }
    } finally {
      this._inFlight.delete(line)
    }
  }

  /**
   * Surface a failure. A dialog rather than a toast on purpose: this
   * fires only when a write was refused, which on a local server means a real
   * misconfiguration the user needs to see rather than dismiss.
   *
   * A conflict is different: the note changed somewhere else (another device,
   * another editor) since this page was rendered, so every checkbox on it may
   * name the wrong line. The fix is a reload, so that is what is offered.
   *
   * One dialog for several quick clicks that all failed: they failed for the
   * same reason, and every box is already back to what it was.
   */
  private _report(failure: Extract<TaskToggleOutcome, { ok: false }>): void {
    console.warn('Task toggle failed:', failure.message)
    if (isDialogOpen()) return
    void (failure.kind === 'conflict' ? offerReload(failure.message) : alertDialog(failure.message))
  }

  override render() {
    return nothing
  }
}

declare global {
  interface HTMLElementTagNameMap {
    'mbr-task-doc': MbrTaskDocElement
  }
}
