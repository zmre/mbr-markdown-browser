import { LitElement, css, html, nothing } from 'lit'
import { customElement, state } from 'lit/decorators.js'
import { findOverlay, isAnyOverlayOpen } from './overlay.js'
import { isGuiMode } from './shared.js'
import { KBD_CSS } from './controls.js'
import { calendarKeysEnabled, followPeriodicLink, openTodayDailyNote } from './calendar/periodic-nav.js'
import { jumpToAdjacentHeading } from './heading-nav.js'
import type { NavTab } from './mbr-fuzzy-nav.js'
import { scrollHalfPage, scrollLine, scrollPage, scrollToBottom, scrollToTop } from './reading-actions.js'

/**
 * Font size adjustment constants (percentage-based, matching Pico CSS breakpoint increments).
 */
const FONT_SIZE_STEP = 6.25;   // % step (matches Pico breakpoint increments)
const FONT_SIZE_MIN = 62.5;    // minimum %
const FONT_SIZE_MAX = 250;     // maximum %

/**
 * Check if the event target is an input element where we shouldn't intercept keys.
 * Uses composedPath to correctly identify inputs inside shadow DOMs: a
 * document-level listener sees the event retargeted to the shadow HOST, so
 * `e.target` and `document.activeElement` are unreliable there.
 *
 * Shared by other components with global key handlers (mbr-editor, mbr-slides,
 * mbr-browse, mbr-browse-single).
 */
export function isInputTarget(e: KeyboardEvent): boolean {
  // Use composedPath to get the actual target, even inside shadow DOMs
  const target = e.composedPath()[0];
  if (!target || !(target instanceof HTMLElement)) return false;
  const tagName = target.tagName.toLowerCase();
  return tagName === 'input' || tagName === 'textarea' || tagName === 'select' || target.isContentEditable;
}

/**
 * Whether mbr's page-level shortcuts are on: the single keys and chords that
 * act on the page or open a panel from it (`/`, `e`, `f`, `j`/`k`, `g g`, `p`,
 * `-`, Ctrl+K, Ctrl+G, …). An app embedding mbr that owns the keyboard turns
 * them off (`ServerConfig::page_shortcuts = false`, published as
 * `__MBR_CONFIG__.pageShortcuts`). Keys a panel handles once it is open, and
 * Reveal.js's keys while a deck plays, are not page shortcuts and keep
 * working; the reading actions stay callable as `window.mbr.scroll*`
 * (reading-actions.ts). On unless the page says `false`.
 */
export function arePageShortcutsEnabled(): boolean {
  return window.__MBR_CONFIG__?.pageShortcuts !== false;
}

/**
 * True on macOS/iOS.
 *
 * `Ctrl+f` is vim-style page-down here and ONLY here. On Windows and Linux
 * `Ctrl+F` is the browser's own find-in-page, and intercepting it left readers
 * of a long document with no way to search it — in server and static modes as
 * much as in GUI mode. GUI mode has `<mbr-find-bar>` on the native Edit menu
 * instead (Cmd+F on macOS, Ctrl+F elsewhere, which the menu accelerator claims
 * before this handler ever sees it).
 *
 * `navigator.platform` is deprecated but is the one signal every engine mbr
 * ships against still reports accurately; `userAgentData.platform` is
 * Chromium-only, so it is preferred when present.
 */
export function isMacPlatform(): boolean {
  if (typeof navigator === 'undefined') return false
  const hinted = (navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData?.platform
  return /mac|iphone|ipad|ipod/i.test(hinted || navigator.platform || navigator.userAgent || '')
}

/**
 * True while a slide deck is presenting (or loading to present): `<mbr-slides>`
 * swaps the page's `slides` body class for `slides-container` the moment it
 * starts, and a failed start swaps it back. The presentation is Reveal.js's,
 * and so is the keyboard: its own `?` help, `f` fullscreen, `s` speaker notes,
 * `p`/`n` and the arrows. mbr's page shortcuts would open panels behind (or
 * over) the deck, so the global handlers whose keys or panels would collide
 * stand down while this is true. Review notes (`r`) stay available: selecting
 * a slide's text and noting it is part of rehearsing a deck.
 */
export function isPresentationPlaying(): boolean {
  return document.body.classList.contains('slides-container');
}

/**
 * Check if any modal/popup is currently open (excluding help overlay).
 *
 * Shared with mbr-editor so bare-letter shortcuts don't hijack keys while a
 * modal is open (e.g. arrow-keying through search results).
 */
export function isModalOpen(): boolean {
  // Search modal, browse panel, sidebar drawer, fuzzy-nav modal. Each reports
  // itself through the shared MbrOverlay contract rather than through a
  // private field, so renaming their backing state cannot silently disable
  // this guard (see overlay.ts).
  if (isAnyOverlayOpen()) return true;

  // Check for info panel
  const infoPanel = document.getElementById('info-panel-toggle') as HTMLInputElement | null;
  if (infoPanel?.checked) return true;

  return false;
}

/**
 * True for the `p` / `P` that starts a page's "play" mode — `<mbr-slides>` on
 * a `style: slides` page, `<mbr-flashcards>` on a `type: flashcard` page — with
 * the guards both share: never while typing or while an overlay owns the
 * keyboard, and never with a modifier, so `Cmd+P` / `Ctrl+P` still prints.
 */
export function isPlayKey(e: KeyboardEvent): boolean {
  return (
    (e.key === 'p' || e.key === 'P') &&
    arePageShortcutsEnabled() &&
    // A held key's auto-repeat is not a second press: once the deck is up,
    // `p` is Reveal's "previous slide", and once a flashcard deck is open it
    // owns the keyboard.
    !e.repeat &&
    !e.ctrlKey &&
    !e.metaKey &&
    !e.altKey &&
    !isInputTarget(e) &&
    !isModalOpen() &&
    // A playing deck's `p` is Reveal's "previous slide", never a start.
    !isPresentationPlaying()
  );
}

/**
 * Open `<mbr-fuzzy-nav>` on a tab, if the element is present and upgraded.
 * Its `open()` takes a tab argument, so it is driven through its element type
 * rather than the narrower MbrOverlay contract.
 */
function openFuzzyNav(tab: NavTab): void {
  const nav = document.querySelector('mbr-fuzzy-nav');
  if (nav && typeof nav.open === 'function') {
    nav.open(tab);
  }
}

/**
 * Open `<mbr-search>`'s media-browser popup (the `=` shortcut). Not part of the
 * MbrOverlay contract — it is a popup nested inside the search element.
 */
function openMediaBrowser(): void {
  const search = document.querySelector('mbr-search');
  if (search && typeof search.openMediaBrowser === 'function') {
    void search.openMediaBrowser();
  }
}

/**
 * Toggle the info panel open/closed.
 */
function toggleInfoPanel(): void {
  const checkbox = document.getElementById('info-panel-toggle') as HTMLInputElement | null;
  if (checkbox) {
    checkbox.checked = !checkbox.checked;
  }
}

/**
 * Get the current --pico-font-size as a percentage number, defaulting to 100.
 */
function getCurrentFontSizePercent(): number {
  const raw = getComputedStyle(document.documentElement)
    .getPropertyValue('--pico-font-size')
    .trim();
  if (raw.endsWith('%')) {
    const parsed = parseFloat(raw);
    if (!isNaN(parsed)) return parsed;
  }
  return 100;
}

/**
 * Set --pico-font-size on :root, clamped to [FONT_SIZE_MIN, FONT_SIZE_MAX].
 */
function setFontSizePercent(percent: number): void {
  const clamped = Math.min(FONT_SIZE_MAX, Math.max(FONT_SIZE_MIN, percent));
  document.documentElement.style.setProperty('--pico-font-size', `${clamped}%`);
}

/**
 * Keyboard shortcut definition.
 */
interface Shortcut {
  keys: string;
  description: string;
}

/**
 * Shortcut category.
 */
interface ShortcutCategory {
  title: string;
  shortcuts: Shortcut[];
  /** Only listed in GUI mode, where the native Edit menu supplies the keys. */
  guiOnly?: true;
}

/**
 * All keyboard shortcuts organized by category.
 */
const SHORTCUTS: ShortcutCategory[] = [
  {
    title: 'Navigation',
    shortcuts: [
      { keys: 'j / k', description: 'Scroll down / up' },
      { keys: 'Ctrl+d / Ctrl+u', description: 'Half page down / up' },
      { keys: 'Ctrl+f / Ctrl+b', description: 'Full page down / up (Ctrl+f: macOS only)' },
      { keys: 'g g', description: 'Go to top' },
      { keys: 'G', description: 'Go to bottom' },
      { keys: 'H / L', description: 'Previous / next sibling' },
      { keys: 'd', description: "Today's daily note (else the latest)" },
      { keys: '[ / ]', description: 'Previous / next periodic note (day, week, month…), else previous / next heading' },
      { keys: 'Ctrl+o / Ctrl+i', description: 'History back / forward' },
    ],
  },
  {
    title: 'Panels',
    shortcuts: [
      { keys: '/', description: 'Open search' },
      { keys: '=', description: 'Open media browser' },
      { keys: '- or F2', description: 'Open file browser' },
      { keys: 'Ctrl+g', description: 'Toggle info panel (j / k, Ctrl+d / Ctrl+u scroll it)' },
      { keys: 'Ctrl+Shift+g', description: 'Open the full link graph' },
      { keys: 't', description: 'Open task browser (server/GUI only)' },
      { keys: 'e', description: 'Open editor (when editing enabled)' },
      { keys: 'r', description: 'Add a review note (anchored to the selection)' },
      { keys: 'R', description: 'Open review notes (server/GUI only)' },
      { keys: 'p', description: 'Play slides / flashcards' },
      { keys: 'c', description: 'Open the calendar (month / week / list of notes)' },
      { keys: 'C', description: 'Toggle the calendar companion (mini month, day agenda)' },
      { keys: 'Esc', description: 'Close panel' },
    ],
  },
  {
    title: 'Quick Navigation',
    shortcuts: [
      { keys: 'f', description: 'Open links out' },
      { keys: 'F', description: 'Open links in (backlinks)' },
      { keys: 'T', description: 'Open table of contents' },
      { keys: '⌘+Enter / Ctrl+Enter', description: 'Open link in new tab' },
    ],
  },
  {
    // GUI mode only: elsewhere the browser's own find bar owns these keys.
    title: 'Find in Page',
    guiOnly: true,
    shortcuts: [
      { keys: '⌘+f / Ctrl+f', description: 'Open find bar' },
      { keys: '⌘+g / F3', description: 'Find next' },
      { keys: '⇧⌘+g / Shift+F3', description: 'Find previous' },
      { keys: 'Enter / Shift+Enter', description: 'Next / previous match' },
      { keys: 'Esc', description: 'Close find bar' },
    ],
  },
  {
    title: 'Search (when open)',
    shortcuts: [
      { keys: 'Ctrl+n / Ctrl+p', description: 'Navigate results' },
      { keys: '↑ / ↓', description: 'Navigate results' },
      { keys: 'Enter', description: 'Open selected result' },
      { keys: '⌘+Enter / Ctrl+Enter', description: 'Open in new tab' },
      { keys: 'Ctrl+d / Ctrl+u', description: 'Scroll results' },
    ],
  },
  {
    title: 'File Browser (when open)',
    shortcuts: [
      { keys: 'j / k / ↑ / ↓', description: 'Navigate tree' },
      { keys: 'Ctrl+n / Ctrl+p', description: 'Navigate tree' },
      { keys: 'h', description: 'Collapse / go to parent' },
      { keys: 'l or Enter', description: 'Expand / open' },
      { keys: 'o or ⌘+Enter / Ctrl+Enter', description: 'Open in new tab' },
      { keys: 'Ctrl+d / Ctrl+u', description: 'Scroll panel' },
    ],
  },
  {
    title: 'Task Browser (when open)',
    shortcuts: [
      { keys: 'Ctrl+n / Ctrl+p', description: 'Navigate tasks' },
      { keys: '↑ / ↓', description: 'Navigate tasks' },
      { keys: '← / →', description: 'Collapse / expand group (empty filter)' },
      { keys: 'Enter', description: 'Open task / toggle group' },
      { keys: 'Space', description: 'Complete / reopen focused task (editing on)' },
      { keys: 'x', description: 'Cancel / reopen focused task (editing on)' },
      { keys: 'Tab', description: 'Switch pane' },
      { keys: 'Ctrl+d / Ctrl+u', description: 'Scroll active pane' },
    ],
  },
  {
    title: 'Review Notes (when open)',
    shortcuts: [
      { keys: '↑ / ↓', description: 'Navigate notes' },
      { keys: 'Ctrl+n / Ctrl+p', description: 'Navigate notes' },
      { keys: 'Enter', description: 'Open the focused note' },
      { keys: 'e', description: 'Edit the focused note' },
      { keys: 'd', description: 'Delete the focused note (confirms)' },
      { keys: 'a', description: 'Switch between this file and all files' },
      { keys: 'c', description: 'Copy the notes shown as markdown' },
      { keys: 'Esc', description: 'Back out of a delete, or close' },
    ],
  },
  {
    title: 'Media Browser (when open)',
    shortcuts: [
      { keys: '↑ / ↓', description: 'Navigate cards' },
      { keys: 'Ctrl+n / Ctrl+p', description: 'Navigate cards' },
      { keys: 'Enter', description: 'Open selected' },
      { keys: '⌘+Enter / Ctrl+Enter', description: 'Open in new tab' },
      { keys: 'Ctrl+d / Ctrl+u', description: 'Scroll grid' },
    ],
  },
  {
    title: 'Display',
    shortcuts: [
      { keys: 'Ctrl++ / Cmd++', description: 'Increase font size' },
      { keys: 'Ctrl+- / Cmd+-', description: 'Decrease font size' },
      { keys: 'Ctrl+0 / Cmd+0', description: 'Reset font size' },
    ],
  },
  {
    title: 'Help',
    shortcuts: [
      { keys: '?', description: 'Toggle this help' },
    ],
  },
];

/**
 * Global keyboard shortcuts component for vim-like navigation.
 *
 * Provides:
 * - `/` to open search
 * - `-` or F2 to open browse panel
 * - `j/k` for line scrolling (page or active modal)
 * - `Ctrl+d/u` for half-page scrolling
 * - `Ctrl+f/b` for full-page scrolling
 * - `H/L` for prev/next page navigation (when mbr-nav is present)
 * - `g g` for scroll to top, `G` for scroll to bottom
 * - `d` for today's daily note, `[` / `]` for the previous / next periodic note
 *   (else the previous / next heading of the note)
 * - `?` for help overlay
 */
@customElement('mbr-keys')
export class MbrKeysElement extends LitElement {
  @state()
  private _helpOpen = false;

  private _lastKeyTime = 0;
  private _lastKey = '';

  override connectedCallback() {
    super.connectedCallback();
    document.addEventListener('keydown', this._handleKeydown);
  }

  override disconnectedCallback() {
    super.disconnectedCallback();
    document.removeEventListener('keydown', this._handleKeydown);
  }

  private _closeHelp() {
    this._helpOpen = false;
  }

  private _handleKeydown = (e: KeyboardEvent) => {
    // A playing slide deck owns the keyboard, `?` included: Reveal.js shows
    // its own help (the slide keys, speaker notes, `q` to exit) on `?`, and
    // mbr's page shortcuts (`f`, `/`, `j`/`k`, `H`/`L`, Ctrl+O/I…) would act
    // on the page hidden behind the deck. Any help already open closes.
    if (isPresentationPlaying()) {
      this._helpOpen = false;
      return;
    }

    // Handle ? for help. Skipped while typing in an input/textarea/select/
    // contenteditable so a literal "?" can still be typed (editor, search box,
    // rename and picker fields all live behind this document-level listener).
    if (e.key === '?' && !e.ctrlKey && !e.metaKey && !isInputTarget(e) && arePageShortcutsEnabled()) {
      e.preventDefault();
      this._helpOpen = !this._helpOpen;
      return;
    }

    // Close help with Escape
    if (e.key === 'Escape' && this._helpOpen) {
      e.preventDefault();
      this._helpOpen = false;
      return;
    }

    // Close info panel with Escape
    if (e.key === 'Escape') {
      const infoPanel = document.getElementById('info-panel-toggle') as HTMLInputElement | null;
      if (infoPanel?.checked) {
        e.preventDefault();
        infoPanel.checked = false;
        return;
      }
    }

    // Don't process other keys when help is open
    if (this._helpOpen) {
      return;
    }

    // An embedding app owns the page's keys (only Esc, above, still closes
    // what is open). See arePageShortcutsEnabled.
    if (!arePageShortcutsEnabled()) {
      return;
    }

    // Don't intercept when typing in inputs (unless it's a ctrl/cmd combo)
    if (isInputTarget(e) && !e.ctrlKey && !e.metaKey) {
      return;
    }

    // Handle Ctrl+o/i for history navigation (works regardless of modal state)
    // Handle Ctrl+g for info panel toggle
    if (e.ctrlKey && !e.metaKey) {
      switch (e.key.toLowerCase()) {
        case 'o': // Ctrl+o - history back (vim jump list style)
          e.preventDefault();
          history.back();
          return;

        case 'i': // Ctrl+i - history forward (vim jump list style)
          e.preventDefault();
          history.forward();
          return;

        case 'g': // Ctrl+g - toggle info panel (vim file info style)
          // Ctrl+Shift+g is the full link graph, handled by <mbr-info>.
          if (e.shiftKey) return;
          e.preventDefault();
          toggleInfoPanel();
          return;
      }
    }

    // Handle Ctrl/Cmd +/-/0 for font size adjustment (works regardless of modal state)
    if (e.ctrlKey || e.metaKey) {
      if (e.key === '=' || e.key === '+') {
        e.preventDefault();
        setFontSizePercent(getCurrentFontSizePercent() + FONT_SIZE_STEP);
        return;
      }
      if (e.key === '-') {
        e.preventDefault();
        setFontSizePercent(getCurrentFontSizePercent() - FONT_SIZE_STEP);
        return;
      }
      if (e.key === '0') {
        e.preventDefault();
        document.documentElement.style.removeProperty('--pico-font-size');
        return;
      }
    }

    // Handle ctrl/cmd key combinations for page scrolling (only when no modal is open)
    // Modals handle their own Ctrl+d/u/f/b scrolling
    if ((e.ctrlKey || e.metaKey) && !isModalOpen()) {
      switch (e.key.toLowerCase()) {
        case 'd': // Ctrl+d - half page down
          if (!e.metaKey) { // Don't override Cmd+D (bookmark)
            e.preventDefault();
            scrollHalfPage(1);
          }
          return;

        case 'u': // Ctrl+u - half page up
          if (!e.metaKey) {
            e.preventDefault();
            scrollHalfPage(-1);
          }
          return;

        case 'f': // Ctrl+f - full page down, macOS only (see isMacPlatform)
          if (!e.metaKey && isMacPlatform()) {
            e.preventDefault();
            scrollPage(1);
          }
          return;

        case 'b': // Ctrl+b - full page up
          if (!e.metaKey) {
            e.preventDefault();
            scrollPage(-1);
          }
          return;
      }
      return;
    }

    // Don't intercept plain keys when in input
    if (isInputTarget(e)) {
      return;
    }

    // Handle gg (go to top) - track double key press (only when no modal is open)
    const now = Date.now();
    if (e.key === 'g' && !e.shiftKey && !isModalOpen()) {
      if (this._lastKey === 'g' && now - this._lastKeyTime < 500) {
        e.preventDefault();
        scrollToTop();
        this._lastKey = '';
        return;
      }
      this._lastKey = 'g';
      this._lastKeyTime = now;
      return;
    }
    this._lastKey = e.key;
    this._lastKeyTime = now;

    switch (e.key) {
      case '/': // Open search
        if (!isModalOpen()) {
          e.preventDefault();
          findOverlay('mbr-search')?.open();
        }
        break;

      case '=': // Open media browser
        if (!isModalOpen()) {
          e.preventDefault();
          openMediaBrowser();
        }
        break;

      case '-': // Open browse (already handled in mbr-browse, but ensure it works)
        // mbr-browse handles this itself
        break;

      case 'F2': // Open browse
        e.preventDefault();
        findOverlay('mbr-browse')?.open();
        break;

      case 'j': // Scroll down (main page only, modals handle their own j/k)
        if (!isModalOpen()) {
          e.preventDefault();
          scrollLine(1);
        }
        break;

      case 'k': // Scroll up (main page only)
        if (!isModalOpen()) {
          e.preventDefault();
          scrollLine(-1);
        }
        break;

      case 'G': // Go to bottom (shift+g, main page only)
        if (e.shiftKey && !isModalOpen()) {
          e.preventDefault();
          scrollToBottom();
        }
        break;

      case 'H': // Previous page (shift+h)
        if (e.shiftKey) {
          e.preventDefault();
          const nav = document.querySelector('mbr-nav');
          if (nav) {
            const prevLink = nav.shadowRoot?.querySelector('a.nav-button.prev') as HTMLAnchorElement;
            if (prevLink) {
              prevLink.click();
            }
          }
        }
        break;

      case 'L': // Next page (shift+l)
        if (e.shiftKey) {
          e.preventDefault();
          const nav = document.querySelector('mbr-nav');
          if (nav) {
            const nextLink = nav.shadowRoot?.querySelector('a.nav-button.next') as HTMLAnchorElement;
            if (nextLink) {
              nextLink.click();
            }
          }
        }
        break;

      case 'f': // Open fuzzy nav - links out (lowercase f)
        if (!e.shiftKey && !isModalOpen()) {
          e.preventDefault();
          openFuzzyNav('links-out');
        }
        break;

      case 'F': // Open fuzzy nav - links in (Shift+f)
        if (e.shiftKey && !isModalOpen()) {
          e.preventDefault();
          openFuzzyNav('links-in');
        }
        break;

      case 'd': // Today's daily note (else the most recent one)
        if (!e.altKey && !isModalOpen() && calendarKeysEnabled()) {
          e.preventDefault();
          void openTodayDailyNote();
        }
        break;

      case '[': // Previous periodic note (follows the bar's rel=prev link), else previous heading
      case ']': // Next periodic note (rel=next), else next heading
        if (!e.altKey && !isModalOpen()) {
          const direction = e.key === '[' ? 'prev' : 'next';
          if (
            (calendarKeysEnabled() && followPeriodicLink(direction)) ||
            jumpToAdjacentHeading(direction)
          ) {
            e.preventDefault();
          }
        }
        break;

      case 'T': // Open fuzzy nav - table of contents (Shift+t)
        if (e.shiftKey && !isModalOpen()) {
          e.preventDefault();
          openFuzzyNav('toc');
        }
        break;
    }
  };

  override render() {
    if (!this._helpOpen) return nothing;

    return html`
      <div class="help-backdrop" @click=${this._closeHelp}>
        <div class="help-modal" @click=${(e: Event) => e.stopPropagation()}>
          <div class="help-header">
            <h2>Keyboard Shortcuts</h2>
            <button class="close-button" @click=${this._closeHelp} aria-label="Close">
              <kbd>?</kbd> or <kbd>Esc</kbd>
            </button>
          </div>
          <div class="help-content">
            ${SHORTCUTS.filter(category => !category.guiOnly || isGuiMode()).map(category => html`
              <div class="shortcut-category">
                <h3>${category.title}</h3>
                <dl class="shortcut-list">
                  ${category.shortcuts.map(shortcut => html`
                    <div class="shortcut-item">
                      <dt><kbd>${shortcut.keys}</kbd></dt>
                      <dd>${shortcut.description}</dd>
                    </div>
                  `)}
                </dl>
              </div>
            `)}
          </div>
        </div>
      </div>
    `;
  }

  static override styles = [KBD_CSS, css`
    :host {
      display: contents;
    }

    .help-backdrop {
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.6);
      display: flex;
      align-items: center;
      justify-content: center;
      z-index: 10000;
      animation: fadeIn 0.15s ease;
    }

    @keyframes fadeIn {
      from { opacity: 0; }
      to { opacity: 1; }
    }

    .help-modal {
      background: var(--pico-background-color, #fff);
      border-radius: 12px;
      box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 0.25);
      max-width: 760px;
      max-height: 85vh;
      max-height: 85dvh;
      width: 90vw;
      display: flex;
      flex-direction: column;
      overflow: hidden;
      animation: slideUp 0.2s ease;
    }

    @keyframes slideUp {
      from {
        opacity: 0;
        transform: translateY(20px);
      }
      to {
        opacity: 1;
        transform: translateY(0);
      }
    }

    .help-header {
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 1rem 1.5rem;
      border-bottom: 1px solid var(--pico-muted-border-color, #eee);
      flex-shrink: 0;
    }

    .help-header h2 {
      margin: 0;
      font-size: 1.25rem;
      color: var(--pico-color, #333);
    }

    .close-button {
      background: transparent;
      border: none;
      color: var(--pico-muted-color, #666);
      cursor: pointer;
      font-size: 0.85rem;
      padding: 0.25rem 0.5rem;
      display: flex;
      align-items: center;
      gap: 0.25rem;
    }

    .close-button:hover {
      color: var(--pico-color, #333);
    }

    /* min-height: 0 lets this flex child shrink below its content so it
       scrolls inside the modal (the default min-height: auto clipped the
       last rows with no way to reach them). The four backgrounds are the
       scroll-shadow idiom: a shadow at an edge appears only while there is
       more to scroll that way, so the cut-off is never silent. */
    .help-content {
      min-height: 0;
      padding: 1rem 1.5rem;
      overflow-y: auto;
      overscroll-behavior: contain;
      background:
        linear-gradient(var(--pico-background-color, #fff) 30%, transparent) top / 100% 2.5rem no-repeat local,
        linear-gradient(transparent, var(--pico-background-color, #fff) 70%) bottom / 100% 2.5rem no-repeat local,
        radial-gradient(farthest-side at 50% 0, rgba(0, 0, 0, 0.18), transparent) top / 100% 0.75rem no-repeat scroll,
        radial-gradient(farthest-side at 50% 100%, rgba(0, 0, 0, 0.18), transparent) bottom / 100% 0.75rem no-repeat scroll;
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
      gap: 1.5rem;
    }

    .shortcut-category h3 {
      margin: 0 0 0.75rem 0;
      font-size: 0.8rem;
      font-weight: 600;
      text-transform: uppercase;
      letter-spacing: 0.05em;
      color: var(--pico-primary, #0d6efd);
    }

    .shortcut-list {
      margin: 0;
      padding: 0;
    }

    .shortcut-item {
      display: flex;
      align-items: baseline;
      gap: 0.75rem;
      padding: 0.25rem 0;
    }

    .shortcut-item dt {
      flex-shrink: 0;
      min-width: 7.5rem;
    }

    .shortcut-item dd {
      margin: 0;
      color: var(--pico-muted-color, #666);
      font-size: 0.9rem;
    }

    .help-modal {
      --mbr-kbd-size: 0.8rem;
    }
  `];
}

declare global {
  interface HTMLElementTagNameMap {
    'mbr-keys': MbrKeysElement
  }
}
