/**
 * `<mbr-review>` — the trigger and the in-document half of review notes.
 *
 * Ships in the main bundle and stays small: the two keyboard shortcuts, the
 * "Add note" action in the selection toolbar (`<mbr-selection-actions>`, which
 * owns the toolbar and its copy buttons; review only registers the action), the
 * chat-bubble FAB, the marker layer, and the re-anchoring pass. The panel and the form live in the
 * lazily-imported `mbr-review.min.js` chunk.
 *
 * Deliberately **no button in the page header**: the entry points are `r` on a
 * selection, `R` for the list, and the FAB once there is anything to list.
 *
 * This element owns every piece of state the chunk is not allowed to hold — the
 * store, the source reader, the site index — and injects them as Lit
 * properties, because a second copy of `review-store.ts` inside the chunk would
 * carry a second cache and a second subscriber set.
 */

import { LitElement, css, html, nothing, type TemplateResult } from 'lit'
import { customElement, query, state } from 'lit/decorators.js'
import { isReviewEnabled, subscribeSiteNav } from './shared.js'
import { arePageShortcutsEnabled, isInputTarget, isModalOpen, isPresentationPlaying } from './mbr-keys.js'
import { getMbrAssetBase, scheduleIdleTask, waitForDom } from './dynamic-loader.js'
// `RawRead` is aliased: `task-toggle.ts`'s `SourceRead` is the *transport*
// result (`ok`/`lines`/`status`), while `review/types.ts`'s is what the form
// consumes (`text`/`exact`). Two different things that wanted the same name.
import { currentDocumentPath, readSourceLines, type SourceRead as RawRead } from './task-toggle.js'
import { positionAnchored, positionAt } from './anchored-popover.js'
import type { MbrOverlay } from './overlay.js'
import { ICON_LG, icon, iconMessageSquareText } from './icons.ts'
import {
  addNote,
  allNotes,
  applyReanchor,
  isWritable,
  notesFor,
  removeNote,
  reviewStore,
  saveNote,
  subscribe,
} from './review-store.js'
import { anchorFromSelection, lineOfOffset, reviewRoot } from './review/anchor.js'
import {
  encodeUrlPath,
  indexFileOf,
  listedPages,
  probeUrls,
  resolveFileUrlPath,
  type ListedPages,
} from './review/file-url.js'
import { findMissingFiles } from './review/missing-files.js'
import { ReviewMarkerLayer, markerAnchorFromHash, markerId, type PassageHover } from './review/markers.js'
import { displayQuote } from './review/note-model.js'
import { nextAnchorState } from './review/reanchor.js'
import { buildTextIndex } from './find-in-page.js'
import {
  DEFAULT_NOTE_TYPE,
  typeDef,
  type MissingFileFinder,
  type NoteAnchor,
  type NoteType,
  type ReviewNote,
} from './review/types.js'
import { SLIDES_STATE_EVENT, isPresenterPane } from './mbr-slides.js'
import { registerSelectionAction } from './mbr-selection-actions.ts'
import { isEmbeddedPage } from './fab.ts'
import { showToast } from './toast.ts'

declare global {
  interface HTMLElementTagNameMap {
    'mbr-review': MbrReviewElement
  }
}

/**
 * Import the lazy panel chunk. Same seam, and the same reasons, as
 * `mbr-tasks.ts`: a runtime-computed URL so it resolves from any page depth,
 * `@vite-ignore` so vite does not code-split it at build time, and an
 * overridable module-level binding so tests can stub an import happy-dom
 * cannot execute.
 */
let importReviewChunk: () => Promise<unknown> = () => {
  const url = new URL(getMbrAssetBase() + 'components/mbr-review.min.js', document.baseURI).href
  return import(/* @vite-ignore */ url)
}

/** Test hook: replace the chunk importer (module-level seam). */
export function setReviewChunkImporter(importer: () => Promise<unknown>): void {
  importReviewChunk = importer
  reviewChunkPromise = null
}

/** Shared once-per-page promise for the chunk load; `true` when usable. */
let reviewChunkPromise: Promise<boolean> | null = null

function loadReviewChunk(): Promise<boolean> {
  if (!reviewChunkPromise) {
    reviewChunkPromise = importReviewChunk()
      .then(() => true)
      .catch((err) => {
        console.warn('Failed to load the review chunk:', err)
        return false // No panel this page load; the trigger stays inert.
      })
  }
  return reviewChunkPromise
}

/** A button on the in-document note card, which is plain DOM. */
function cardButton(label: string, onClick: (e: MouseEvent) => void): HTMLButtonElement {
  const button = document.createElement('button')
  button.type = 'button'
  button.textContent = label
  button.addEventListener('click', onClick)
  return button
}

@customElement('mbr-review')
export class MbrReviewElement extends LitElement implements MbrOverlay {
  @state() private _panelOpen = false
  @state() private _formOpen = false
  @state() private _loading = false
  @state() private _chunkReady = false
  @state() private _count = 0

  /** Anchor for the note being written, or null for a file-level note. */
  @state() private _draftAnchor: NoteAnchor | null = null
  /** The note being edited, or null when creating. */
  @state() private _editing: ReviewNote | null = null

  /**
   * True while a slide deck plays, and always in a speaker-view pane: the FAB
   * would sit on Reveal's controls and the presenter's notes. The shortcuts and
   * the markers stay (review notes on slides are a feature).
   */
  @state() private _slidesPlaying = false

  /**
   * Viewport rect the note form anchors to: the selection being commented on,
   * or the marker of the note being edited.
   *
   * Taken when the form opens, before the form takes focus away from the
   * selection, so it keeps the place the reader was looking at.
   */
  private _formRect: DOMRect | null = null

  @query('.form-anchor')
  private _formAnchor!: HTMLElement | null

  private _markers: ReviewMarkerLayer | null = null
  private _unsubscribeStore: (() => void) | null = null
  private _unsubscribeNav: (() => void) | null = null
  private _unregisterAction: (() => void) | null = null
  /** The notes `site.json` lists. State, because {@link _canTellMissing} reads it. */
  @state() private _listed: ListedPages = new Map()
  private _indexFile = 'index.md'
  /** Marker whose card was opened by a click, and so stays up. */
  private _pinnedMarker: HTMLElement | null = null
  /** Set while Esc returns focus to a marker, so the card does not reopen. */
  private _suppressActivate = false
  private _popover: HTMLDivElement | null = null
  /** Marker the card on screen belongs to, pinned or not; null over a passage. */
  private _cardMarker: HTMLElement | null = null
  /** The card's "Really delete?" step, while it is showing. */
  private _armed: { actions: HTMLElement; disarm: () => void } | null = null
  private _hideTimer: number | undefined
  /** True while the card on screen is a hover over a washed passage. */
  private _passageCard = false
  /** True while the card on screen was pinned by a tap on a washed passage. */
  private _pinnedPassage = false

  // ========================================
  // Lifecycle
  // ========================================

  override connectedCallback(): void {
    super.connectedCallback()
    if (!isReviewEnabled()) return

    document.addEventListener('keydown', this._handleKeydown)
    window.addEventListener('hashchange', this._revealFromHash)
    document.addEventListener('pointerdown', this._onDocumentPointerDown)
    document.addEventListener(SLIDES_STATE_EVENT, this._onSlidesState)
    this._slidesPlaying = isPresentationPlaying() || isPresenterPane()

    // The selection toolbar has already checked the selection is a non-empty
    // one inside the note, which is all `anchorFromSelection` would add.
    this._unregisterAction = registerSelectionAction({
      label: 'Add note',
      title: 'Add a review note (r)',
      isAvailable: () => !this.isOpen && this._file() !== null,
      run: () => void this._openForm(anchorFromSelection(this._file() ?? '', window.getSelection())),
    })

    this._unsubscribeStore = subscribe(() => this._onStoreChanged())
    this._unsubscribeNav = subscribeSiteNav((navState) => {
      if (!navState.data) return
      this._listed = listedPages(navState.data)
      this._indexFile = indexFileOf(navState.data)
    })

    // Markers are page decoration, not first paint. Same idle scheduling as
    // `mbr-footnote-preview.ts`.
    void waitForDom()
      .then(() => scheduleIdleTask(() => this._install()))
      .catch((err) => console.warn('Review marker setup failed:', err))
  }

  override disconnectedCallback(): void {
    super.disconnectedCallback()
    document.removeEventListener('keydown', this._handleKeydown)
    window.removeEventListener('hashchange', this._revealFromHash)
    document.removeEventListener('pointerdown', this._onDocumentPointerDown)
    document.removeEventListener(SLIDES_STATE_EVENT, this._onSlidesState)
    this._unsubscribeStore?.()
    this._unsubscribeNav?.()
    this._markers?.clear()
    this._popover?.remove()
    this._popover = null
    this._unregisterAction?.()
    this._unregisterAction = null
  }

  /**
   * First paint of the markers, plus the re-anchoring pass.
   *
   * Bails when the element has been disconnected since the idle task was
   * queued. `scheduleIdleTask` cannot be cancelled, and `reviewRoot()` is a
   * document-level query, so without this guard a removed element still
   * injects markers and still writes re-anchored lines to the store —
   * observable as a live element's own pass finding the work already done.
   */
  private _install(): void {
    if (!this.isConnected) return
    const root = reviewRoot()
    if (root === null) return
    this._markers = new ReviewMarkerLayer(
      root,
      (notes, marker, pinned) => this._showPopover(notes, marker, pinned),
      (hover) => this._onPassageHover(hover),
      (hover) => this._onPassageTap(hover)
    )
    this._reanchor()
    this._redraw()
    this._revealFromHash()
  }

  // ========================================
  // MbrOverlay
  // ========================================

  /**
   * True while this element owns the keyboard.
   *
   * Covers the **form** as well as the panel: the form's `<select>` and its
   * buttons are not `isInputTarget`, so without this a bare `j` would scroll
   * the page behind an open form. It stays false when the feature is off — an
   * `isOpen` that reported true behind an invisible overlay would make
   * `isModalOpen()` suppress every bare-letter shortcut on the page.
   *
   * `_loading` is deliberately NOT part of it, the same way `<mbr-tasks>`
   * reports only `_isOpen`: the flag it would add is already implied, since
   * both `_openPanel` and `_openForm` set their own state before awaiting the
   * chunk. Including it would also make `close()` fail to close — the load
   * outlives the click that cancelled it.
   */
  public get isOpen(): boolean {
    return this._panelOpen || this._formOpen
  }

  public open(): void {
    void this._openPanel()
  }

  public close(): void {
    this._panelOpen = false
    this._formOpen = false
    this._draftAnchor = null
    this._editing = null
  }

  // ========================================
  // Keyboard
  // ========================================

  /**
   * `r` adds a note, `R` opens the list.
   *
   * The six-part guard is `mbr-tasks.ts`'s, and both are **open-only rather
   * than toggles** for its documented reason: once the form is open its
   * textarea makes `isInputTarget` true, so `r` has to reach it as a literal
   * character. `Esc` and the buttons close.
   *
   * Note the `!shiftKey` / `shiftKey` split — the same asymmetry `mbr-keys.ts`
   * uses for `f` and `F`.
   */
  private _handleKeydown = (e: KeyboardEvent): void => {
    // Esc is "no" to "Really delete?", and leaves the card up.
    if (e.key === 'Escape' && this._armed !== null) {
      e.preventDefault()
      this._armed.disarm()
      return
    }
    // Esc closes a pinned note card. Checked before every other guard: the
    // card can be open while a marker holds focus, and Esc must reach it.
    if (e.key === 'Escape' && this._pinnedPassage) {
      e.preventDefault()
      this._hidePopover()
      return
    }
    if (e.key === 'Escape' && this._pinnedMarker !== null) {
      e.preventDefault()
      const marker = this._pinnedMarker
      this._hidePopover()
      // Returning focus to the marker would re-fire its `focus` handler and
      // reopen the card Esc just closed. Suppress that one activation; the
      // next hover or click behaves normally.
      this._suppressActivate = true
      marker.focus()
      window.setTimeout(() => (this._suppressActivate = false), 0)
      return
    }

    if (e.ctrlKey || e.metaKey || e.altKey) return
    if (!arePageShortcutsEnabled()) return
    if (!isReviewEnabled() || this.isOpen || this._loading) return
    if (isInputTarget(e) || isModalOpen()) return

    if (e.key === 'r' && !e.shiftKey) {
      e.preventDefault()
      void this._openForm(anchorFromSelection(this._file() ?? '', window.getSelection()))
      return
    }
    if (e.key === 'R' && e.shiftKey) {
      e.preventDefault()
      void this._openPanel()
    }
  }

  // ========================================
  // Selection
  // ========================================

  /** Rect of the live selection right now, or null. */
  private _currentSelectionRect(): DOMRect | null {
    const selection = window.getSelection()
    if (!selection || selection.rangeCount === 0 || selection.isCollapsed) return null
    const rect = selection.getRangeAt(0).getBoundingClientRect()
    return rect.width === 0 && rect.height === 0 ? null : rect
  }

  // ========================================
  // Notes
  // ========================================

  private _file(): string | null {
    return currentDocumentPath()
  }

  /**
   * A slide deck replaced the page with clones of it: the markers in there
   * are copies without their listeners, and the wash's ranges point into the
   * detached original. Draw both again over the deck (the clones keep their
   * `data-mbr-line`s, so every note finds its slide).
   */
  private _onSlidesState = (e: Event): void => {
    const playing = (e as CustomEvent<{ playing: boolean }>).detail?.playing === true
    this._slidesPlaying = playing || isPresenterPane()
    if (!playing) return
    this._hidePopover()
    this._redraw()
  }

  private _onStoreChanged(): void {
    this._count = allNotes().length
    this._redraw()
  }

  private _redraw(): void {
    const file = this._file()
    this._count = allNotes().length
    if (this._markers && file !== null) this._markers.render(notesFor(file))
  }

  /**
   * Re-locate every note on this page whose quoted text may have moved.
   *
   * Runs on load and after any store change, both of which hand us a fresh DOM.
   * Nothing incremental is tracked because nothing needs to be: `<mbr-live-reload>`
   * reloads the page when the file changes on disk, and the WYSIWYG editor's
   * save lands on a fresh render too.
   */
  private _reanchor(): void {
    const file = this._file()
    const root = reviewRoot()
    if (file === null || root === null) return

    const notes = notesFor(file).filter((note) => note.quote !== null)
    if (notes.length === 0) return

    const index = buildTextIndex(root)
    const updates = new Map<string, Partial<ReviewNote>>()
    for (const note of notes) {
      const next = nextAnchorState(note, index.text, (offset) => lineOfOffset(index, offset))
      if (
        next.line !== note.line ||
        next.endLine !== note.endLine ||
        next.anchorState !== note.anchorState
      ) {
        updates.set(note.id, next)
      }
    }
    // One write and one notification, and none at all in the common case where
    // nothing moved.
    applyReanchor(updates)
  }

  // ========================================
  // Panel and form
  // ========================================

  private async _openPanel(): Promise<void> {
    if (this._panelOpen || !isReviewEnabled()) return
    this._hidePopover()
    this._panelOpen = true
    if (await this._ensureChunk()) return
    this._panelOpen = false
  }

  private async _openForm(anchor: NoteAnchor | null): Promise<void> {
    if (this._formOpen || !isReviewEnabled()) return
    const file = this._file()
    if (file === null) return
    // Remember where the reader was looking BEFORE clearing the selection
    // highlight, so the form can open next to the text being commented on.
    this._formRect = this._currentSelectionRect()
    this._draftAnchor = anchor ?? { file, line: null, endLine: null, quote: null }
    this._editing = null
    this._formOpen = true
    if (await this._ensureChunk()) return
    this._formOpen = false
    this._draftAnchor = null
  }

  private async _editNote(note: ReviewNote): Promise<void> {
    const marker = document.getElementById(markerId(note))
    this._formRect = marker?.getBoundingClientRect() ?? this._formRect
    this._editing = note
    this._draftAnchor = {
      file: note.file,
      line: note.line,
      endLine: note.endLine,
      quote: note.quote,
    }
    this._formOpen = true
    if (await this._ensureChunk()) return
    this._formOpen = false
    this._editing = null
  }

  /** Load the chunk if needed; true when the UI can render. */
  private async _ensureChunk(): Promise<boolean> {
    if (this._chunkReady) return true
    this._loading = true
    try {
      this._chunkReady = await loadReviewChunk()
    } finally {
      this._loading = false
    }
    return this._chunkReady
  }

  private _onSave(e: CustomEvent<{ type: NoteType; body: string; suggestion: string | null }>): void {
    const anchor = this._draftAnchor
    const existing = this._editing
    const detail = e.detail

    if (existing !== null) {
      saveNote({ ...existing, ...detail, updatedAt: Date.now() })
    } else if (anchor !== null) {
      addNote({
        file: anchor.file,
        line: anchor.line,
        endLine: anchor.endLine,
        quote: anchor.quote,
        type: detail.type,
        body: detail.body,
        suggestion: detail.suggestion,
      })
    }

    this._formOpen = false
    this._draftAnchor = null
    this._editing = null
    this._redraw()
  }

  /**
   * Take over editing from the panel.
   *
   * `mbr-review-edit` is dispatched cancelable, and the panel falls back to an
   * inline form of its own if nobody claims it. **`preventDefault()` is what
   * claims it** — without this call both forms open at once, each with its own
   * idea of what is being edited. One form instance, one save path.
   */
  private _onPanelEdit = (e: CustomEvent<ReviewNote>): void => {
    e.preventDefault()
    void this._editNote(e.detail)
  }

  private _onCancelForm(): void {
    this._formOpen = false
    this._draftAnchor = null
    this._editing = null
  }

  /**
   * Read the source lines a suggestion should start from.
   *
   * Falls back to the rendered quote when `/.mbr/raw` is unavailable — it sits
   * behind `check_edit_access`, so a 403 is the ordinary answer on a server
   * started without `--edit`, not a failure. The form says which one it got.
   */
  private _readSource = async (
    file: string,
    line: number | null,
    endLine: number | null
  ): Promise<{ text: string; exact: boolean }> => {
    const fallback = displayQuote(this._draftAnchor?.quote ?? null)
    if (line === null) return { text: fallback, exact: false }

    let read: RawRead
    try {
      read = await readSourceLines(file)
    } catch {
      return { text: fallback, exact: false }
    }
    if (!read.ok) return { text: fallback, exact: false }

    const slice = read.lines.slice(line - 1, (endLine ?? line))
    if (slice.length === 0) return { text: fallback, exact: false }
    return { text: slice.join('\n'), exact: true }
  }

  private _resolveHref = (file: string): string | null => {
    const path = resolveFileUrlPath(file, this._indexFile, this._listed)
    return path === null ? null : encodeUrlPath(path)
  }

  private _findMissing: MissingFileFinder = (files, signal) =>
    findMissingFiles(
      files,
      {
        urlsFor: (file) => probeUrls(file, this._indexFile, this._listed),
        fetch: (url, init) => fetch(url, init),
      },
      signal
    )

  /**
   * Whether a 404 can mean "deleted". Not in the iOS app with a single file
   * opened in place: only that file exists for mbr there, so every other one
   * looks gone. Nothing on the page says which way the app was opened, but such
   * a vault lists one note at most, so the check waits for a second one. A real
   * vault of one note merely goes without the cleanup.
   */
  private get _canTellMissing(): boolean {
    return !isEmbeddedPage() || this._listed.size > 1
  }

  /**
   * Place the note form beside the text it is about.
   *
   * Runs after every update rather than once on open: the chunk loads
   * asynchronously, so the form does not exist on the update that opened it,
   * and its height changes when the type switches to `suggestion` and the code
   * box appears.
   */
  override updated(): void {
    const anchor = this._formAnchor
    if (!anchor || !this._formOpen) return
    if (this._formRect) {
      positionAt(this._formRect, anchor)
    } else {
      // A file-level note with nothing selected has no place on the page to
      // point at; sit above the FAB, out of the way of the text.
      anchor.style.left = ''
      anchor.style.top = ''
      anchor.classList.add('form-corner')
    }
  }

  // ========================================
  // In-document popover
  // ========================================

  private _getPopover(): HTMLDivElement {
    if (this._popover) return this._popover
    const el = document.createElement('div')
    el.className = 'mbr-review-popover'
    el.setAttribute('role', 'tooltip')
    el.style.display = 'none'
    el.addEventListener('mouseenter', () => this._cancelHide())
    el.addEventListener('mouseleave', () => this._scheduleHide())
    document.body.appendChild(el)
    this._popover = el
    return el
  }

  /**
   * Show the note card for a marker.
   *
   * `pinned` is a click rather than a hover. A pinned card stays up until it is
   * dismissed deliberately: hover semantics make the Edit and Delete buttons
   * almost unusable, because the pointer has to cross the gap between the
   * marker and the card, and on a touch device there is no hover at all.
   * Clicking the same marker again closes it.
   */
  private _showPopover(notes: ReviewNote[], marker: HTMLElement, pinned = false): void {
    // A focus restored by Esc must not reopen what Esc closed.
    if (!pinned && this._suppressActivate) return
    // Hovering another marker on the way to the button must not swap the card
    // under a question that is still open.
    if (!pinned && this._armed !== null) return

    if (pinned && this._pinnedMarker === marker) {
      this._hidePopover()
      return
    }

    this._cancelHide()
    const popover = this._fillPopover(notes, pinned)
    positionAnchored(marker, popover)

    this._passageCard = false
    this._pinnedPassage = false
    this._cardMarker = marker
    this._pinnedMarker = pinned ? marker : null
    if (!pinned) {
      marker.addEventListener('mouseleave', () => this._scheduleHide(), { once: true })
      marker.addEventListener('blur', () => this._scheduleHide(), { once: true })
    }
  }

  /**
   * The pointer moved onto (or off) a washed passage: show its notes the way
   * hovering their marker does, over the line under the pointer. A pinned
   * card stays put, and leaving a passage only hides a card the passage put
   * up (not one the marker's own hover did).
   */
  private _onPassageHover(hover: PassageHover | null): void {
    if (this._pinnedMarker !== null || this._pinnedPassage) return
    if (hover === null) {
      if (this._passageCard) this._scheduleHide()
      return
    }
    this._cancelHide()
    const popover = this._fillPopover(hover.notes, false)
    positionAt(hover.rect, popover)
    this._cardMarker = null
    this._passageCard = true
  }

  /**
   * A tap on a washed passage (touch only): the card, pinned, the way a tap
   * on the marker opens it. While a slide deck plays this is the only touch
   * route to a note on the slide, since the markers are hidden there.
   */
  private _onPassageTap(hover: PassageHover): void {
    this._cancelHide()
    const popover = this._fillPopover(hover.notes, true)
    positionAt(hover.rect, popover)
    this._cardMarker = null
    this._pinnedMarker = null
    this._passageCard = false
    this._pinnedPassage = true
  }

  /**
   * Put `notes`' cards in the popover and show it. A hover card clamps long
   * text (`peek`); a pinned one shows it all, since it can be scrolled.
   */
  private _fillPopover(notes: ReviewNote[], pinned: boolean): HTMLDivElement {
    const popover = this._getPopover()
    this._armed = null
    popover.replaceChildren(...notes.map((note) => this._popoverCard(note)))
    popover.classList.toggle('peek', !pinned)
    popover.style.display = 'block'
    return popover
  }

  /**
   * Dismiss a pinned card on a click anywhere outside it. A click elsewhere in
   * the card only backs out of "Really delete?".
   */
  private _onDocumentPointerDown = (e: MouseEvent): void => {
    if (this._pinnedMarker === null && !this._pinnedPassage) return
    const path = e.composedPath()
    if (this._pinnedMarker !== null && path.includes(this._pinnedMarker)) return
    if (this._popover && path.includes(this._popover)) {
      if (this._armed !== null && !path.includes(this._armed.actions)) this._armed.disarm()
      return
    }
    this._hidePopover()
  }

  /** Plain DOM rather than Lit: the popover is a `body >` child, not ours. */
  private _popoverCard(note: ReviewNote): HTMLElement {
    const card = document.createElement('div')
    card.className = 'mbr-review-popover-card'

    const head = document.createElement('div')
    head.className = 'mbr-review-popover-head'
    head.textContent = (typeDef(note.type)?.label ?? note.type).toUpperCase()
    if (note.anchorState === 'lost') head.textContent += ' · text not found'
    card.appendChild(head)

    const body = document.createElement('div')
    body.className = 'mbr-review-popover-body'
    body.textContent = note.body
    card.appendChild(body)

    if (note.type === 'suggestion' && note.suggestion) {
      const pre = document.createElement('pre')
      pre.textContent = note.suggestion
      card.appendChild(pre)
    }

    // No control is shown that cannot work: a store written by a newer mbr is
    // read-only, here as in the panel.
    if (isWritable()) {
      const actions = document.createElement('div')
      actions.className = 'mbr-review-popover-actions'
      this._fillCardActions(actions, note)
      card.appendChild(actions)
    }
    return card
  }

  /** The card's resting buttons. Returns Delete, for whoever wants to focus it. */
  private _fillCardActions(actions: HTMLElement, note: ReviewNote): HTMLButtonElement {
    const edit = cardButton('Edit', () => {
      this._hidePopover()
      void this._editNote(note)
    })
    const del = cardButton('Delete', () => this._armDelete(actions, note))
    actions.replaceChildren(edit, del)
    return del
  }

  /**
   * Swap the card's buttons for "Really delete?" and Cancel.
   *
   * In the card, as the panel does it, and not `window.confirm`: the Mac app's
   * web view has no dialog for it and answers "no" by itself, which made Delete
   * do nothing at all.
   *
   * The card is pinned for as long as the question is open, since a hover card
   * would leave with the pointer. The focus goes to Cancel, so a stray Enter
   * keeps the note.
   */
  private _armDelete(actions: HTMLElement, note: ReviewNote): void {
    this._armed?.disarm()
    this._cancelHide()
    this._pinnedMarker = this._cardMarker
    this._pinnedPassage = this._cardMarker === null
    this._passageCard = false

    const disarm = (): void => {
      this._armed = null
      this._fillCardActions(actions, note).focus()
    }
    const really = cardButton('Really delete?', (e) => {
      // The second half of a double click on Delete, which can land here.
      if (e.detail > 1) return
      this._hidePopover()
      if (!removeNote(note.id)) showToast('Could not delete the note. This browser refused the write.')
    })
    really.classList.add('danger')
    const cancel = cardButton('Cancel', disarm)
    actions.replaceChildren(really, cancel)
    this._armed = { actions, disarm }
    cancel.focus()
  }

  private _scheduleHide(): void {
    if (this._pinnedMarker !== null || this._pinnedPassage) return
    this._cancelHide()
    this._hideTimer = window.setTimeout(() => this._hidePopover(), 150)
  }

  private _cancelHide(): void {
    if (this._hideTimer !== undefined) {
      clearTimeout(this._hideTimer)
      this._hideTimer = undefined
    }
  }

  private _hidePopover(): void {
    this._cancelHide()
    this._armed = null
    this._cardMarker = null
    this._pinnedMarker = null
    this._passageCard = false
    this._pinnedPassage = false
    if (this._popover) this._popover.style.display = 'none'
  }

  /** Scroll to and flash a `#mbr-review-<id>` deep link. */
  private _revealFromHash = (): void => {
    const id = markerAnchorFromHash(window.location.hash)
    if (id === null) return
    const marker = document.getElementById(id)
    if (marker === null) return
    marker.scrollIntoView({ block: 'center' })
    marker.focus()
  }

  // ========================================
  // Render
  // ========================================

  private _renderFab(): TemplateResult | typeof nothing {
    if (this._count === 0 || this.isOpen || this._slidesPlaying) return nothing
    return html`
      <button
        class="review-fab"
        @click=${() => void this._openPanel()}
        aria-label="Open review notes (R)"
        title="Review notes (R)"
      >
        ${icon(iconMessageSquareText, { size: ICON_LG })}
        <span class="fab-count">${this._count}</span>
      </button>
    `
  }

  override render(): TemplateResult | typeof nothing {
    // The template gates on `server_mode and review_enabled`; this second guard
    // covers a stale custom `_footer.html`.
    if (!isReviewEnabled()) return nothing

    return html`
      ${this._renderFab()}
      ${this._loading
        ? html`<div class="review-loading" role="status">Loading review notes…</div>`
        : nothing}
      ${this._panelOpen && this._chunkReady
        ? html`
            <mbr-review-panel
              .store=${reviewStore}
              .resolveHref=${this._resolveHref}
              .readSource=${this._readSource}
              .currentFile=${this._file()}
              .findMissing=${this._canTellMissing ? this._findMissing : null}
              @mbr-review-close=${() => this.close()}
              @mbr-review-edit=${this._onPanelEdit}
            ></mbr-review-panel>
          `
        : nothing}
      ${this._formOpen && this._chunkReady
        ? html`
            <div class="form-anchor">
            <mbr-review-form
              .anchor=${this._draftAnchor}
              .existing=${this._editing}
              .readSource=${this._readSource}
              .defaultType=${DEFAULT_NOTE_TYPE}
              .writable=${isWritable()}
              @mbr-review-save=${this._onSave}
              @mbr-review-cancel=${() => this._onCancelForm()}
            ></mbr-review-form>
            </div>
          `
        : nothing}
    `
  }

  static override styles = css`
    :host {
      display: contents;
    }

    /*
     * Insets keep it off the home indicator; the stack offset (fab.ts) lifts
     * it above a floating slides/flashcards play button in the same corner.
     */
    .review-fab {
      position: fixed;
      right: calc(1rem + var(--mbr-inset-right, 0px) + env(safe-area-inset-right, 0px));
      bottom: calc(1rem + env(safe-area-inset-bottom, 0px) + var(--mbr-fab-stack-offset, 0px));
      z-index: 800;
      width: 56px;
      height: 56px;
      display: flex;
      align-items: center;
      justify-content: center;
      border: none;
      border-radius: 50%;
      background: var(--pico-primary, #0172ad);
      color: var(--pico-primary-inverse, #fff);
      box-shadow: 0 8px 20px -6px rgba(0, 0, 0, 0.45);
      cursor: pointer;
    }

    .fab-count {
      position: absolute;
      top: -0.2rem;
      right: -0.2rem;
      min-width: 1.25rem;
      height: 1.25rem;
      padding: 0 0.25rem;
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 0.7rem;
      font-weight: 700;
      border-radius: 0.75rem;
      background: var(--pico-background-color, #fff);
      color: var(--pico-color, #333);
      border: 1px solid var(--pico-muted-border-color, #ccc);
    }

    /*
     * The note form is fixed-position and carries the card chrome.
     *
     * mbr-review-form is display:contents and styles only its own fields,
     * because the panel embeds it inline in its own layout. Rendered
     * standalone from here it would otherwise lay out in normal flow at the
     * very end of the document -- which is where mbr-review sits in
     * _footer.html -- so autofocusing its textarea scrolled the reader to the
     * bottom of the page, away from the text they were commenting on.
     */
    .form-anchor {
      position: fixed;
      z-index: 1100;
      width: min(420px, calc(100vw - 2rem));
      max-height: 80vh;
      overflow-y: auto;
      padding: 0.15rem;
      background: var(--pico-background-color, #fff);
      border: 1px solid var(--pico-muted-border-color, #ccc);
      border-radius: 8px;
      box-shadow: 0 12px 32px -12px rgba(0, 0, 0, 0.45);
    }

    /* No selection to point at: park it clear of the floating action button. */
    .form-anchor.form-corner {
      right: calc(1rem + var(--mbr-inset-right, 0px) + env(safe-area-inset-right, 0px));
      bottom: calc(5rem + env(safe-area-inset-bottom, 0px) + var(--mbr-fab-stack-offset, 0px));
    }

    .review-loading {
      position: fixed;
      inset: 0;
      z-index: 1200;
      display: flex;
      align-items: center;
      justify-content: center;
      background: rgba(0, 0, 0, 0.35);
      color: var(--pico-color, #333);
    }

    @media print {
      .review-fab,
      .review-loading {
        display: none !important;
      }
    }
  `
}
