import { LitElement, css, html, nothing, type TemplateResult } from 'lit'
import { customElement, state, query } from 'lit/decorators.js'
import { unsafeHTML } from 'lit/directives/unsafe-html.js'
import { getBasePath, resolveUrl, isNewTabModifier, openInNewTab, safeDecodePath, siteNav } from './shared.js'
import { getMbrAssetBase } from './dynamic-loader.js'
import type { MbrOverlay } from './overlay.js'
import { trackVisualViewport } from './visual-viewport.js'
import type { MbrMediaBrowserElement } from './mbr-media-browser.js'
import { arePageShortcutsEnabled, isMacPlatform, isPresentationPlaying } from './mbr-keys.js'
import { ICON_BUTTON_CSS, KBD_CSS } from './controls.ts'
import { ICON_SM, icon, iconCalendarDays, iconImage, iconSearch, iconX } from './icons.ts'
import { calendarOverlayAvailable, openCalendarOverlay, searchScope } from './calendar/open-overlay.js'
import type { MarkdownFile } from './sorting.js'
import { todayKey } from './calendar/note-date.js'
import {
  filterByDate,
  formatMatchedDate,
  matchDateFacets,
  splitDateFacets,
  type DateFacet,
  type DatedFile,
  type MatchedDate,
} from './calendar/date-facets.js'

// Dynamically import the media browser component when needed
const loadMediaBrowser = () => import('./mbr-media-browser.js')

/**
 * MBR configuration injected by the server/build.
 */
interface MbrConfig {
  serverMode: boolean;
  searchEndpoint: string;
}

/**
 * Search result from the API (unified format for both server and Pagefind).
 */
export interface SearchResult {
  url_path: string;
  title: string | null;
  description: string | null;
  tags: string | null;
  score: number;
  snippet: string | null;
  snippetHtml: string | null; // HTML snippet with <mark> highlights (from Pagefind)
  is_content_match: boolean;
  filetype: string;
  /** The date the first date facet matched on; only with a date facet. */
  matched_date?: MatchedDate | null;
}

/**
 * Search response from the server API.
 */
interface SearchResponse {
  query: string;
  total_matches: number;
  results: SearchResult[];
  duration_ms: number;
  error?: string;
}

/**
 * Pagefind types (minimal subset we need).
 */
interface PagefindResult {
  id: string;
  data: () => Promise<PagefindResultData>;
}

interface PagefindResultData {
  url: string;
  excerpt: string;
  meta: {
    title?: string;
    image?: string;
  };
  sub_results?: Array<{
    title: string;
    url: string;
    excerpt: string;
  }>;
}

interface PagefindSearchResponse {
  results: PagefindResult[];
}

interface Pagefind {
  init: () => Promise<void>;
  options: (opts: { baseUrl?: string;[key: string]: any }) => Promise<void>;
  search: (query: string) => Promise<PagefindSearchResponse>;
}

/**
 * Search scope options.
 */
type SearchScope = 'all' | 'metadata' | 'content';

/**
 * Folder scope options.
 */
type FolderScope = 'current' | 'everywhere';

/**
 * Filetype options.
 */
type FiletypeFilter = 'markdown' | 'all';

/**
 * POST body for the server search endpoint.
 *
 * Field names and values mirror the Rust `SearchQuery` struct (src/search.rs):
 * `filetype`, `folder` and `folder_scope` are `#[serde(default)]` and the struct
 * does NOT set `deny_unknown_fields`, so a misspelled key is silently ignored by
 * the server and degrades to its default instead of returning an error. This
 * type plus the exact-body assertions in mbr-search.test.ts are the only guards
 * against that drift.
 */
export interface SearchRequestBody {
  /** Query string (supports `key:value` facet syntax). */
  q: string;
  /** Maximum number of results to return. */
  limit: number;
  /** Rust `SearchScope`, serialized lowercase. */
  scope: SearchScope;
  /** Rust `FolderScope`, serialized lowercase. */
  folder_scope: FolderScope;
  /** Folder prefix to search within; only sent when `folder_scope` is `current`. */
  folder?: string;
  /** Only sent when non-markdown files should be included. */
  filetype?: 'all';
  /**
   * The reader's local date (`YYYY-MM-DD`), always sent: relative date facets
   * (`when:-7d`) resolve against it, and only the browser knows it.
   */
  today: string;
}

/** A `site.json` markdown entry, as static-mode date filtering reads it. */
type SiteFile = DatedFile & { frontmatter?: Record<string, unknown> | null };

/**
 * Most Pagefind results a static search with a date facet inspects for ones
 * that pass it. Pagefind cannot filter by date, so each candidate costs a
 * fragment load; past this many, the result count is a lower bound.
 */
const STATIC_DATE_SCAN_LIMIT = 200;

/** Results a search shows. */
const RESULT_LIMIT = 20;

/** A frontmatter string field, or `null`. */
function frontmatterString(file: SiteFile, key: string): string | null {
  const value = file.frontmatter?.[key];
  return typeof value === 'string' ? value : null;
}

/** A static-mode result for a note found by its date alone. */
function siteFileResult(file: SiteFile, matched: MatchedDate, score: number): SearchResult {
  return {
    url_path: file.url_path,
    title: frontmatterString(file, 'title'),
    description: frontmatterString(file, 'description'),
    tags: null,
    score,
    snippet: null,
    snippetHtml: null,
    is_content_match: false,
    filetype: 'markdown',
    matched_date: matched,
  };
}

/** A Pagefind result in the unified shape. */
function pagefindToResult(data: PagefindResultData, score: number, matched: MatchedDate | null): SearchResult {
  return {
    url_path: data.url,
    title: data.meta?.title || null,
    description: null,
    tags: null,
    score, // Higher rank = higher score
    snippet: null,
    snippetHtml: data.excerpt || null, // Pagefind provides HTML with <mark> tags
    is_content_match: true, // Pagefind searches content
    filetype: 'markdown', // Pagefind indexes HTML from markdown
    matched_date: matched,
  };
}

/**
 * The `site.json` path of a Pagefind result URL (`/notes/a%20b/` →
 * `/notes/a b/`): Pagefind runs with `baseUrl: "/"` and serves encoded URLs,
 * while `url_path` is stored decoded.
 */
function sitePathOf(url: string): string {
  const path = url.replace(/[?#].*$/, '').replace(/index\.html$/, '');
  return safeDecodePath(path.startsWith('/') ? path : '/' + path);
}

/**
 * Get MBR configuration from the global scope.
 */
function getMbrConfig(): MbrConfig {
  return (window as any).__MBR_CONFIG__ ?? {
    serverMode: false,
    searchEndpoint: '/.mbr/search'
  };
}

/** The folder holding `path`: everything up to and including its last `/` but one. */
function parentFolder(path: string): string {
  const trimmed = path.endsWith('/') ? path.slice(0, -1) : path;
  const lastSlash = trimmed.lastIndexOf('/');
  return lastSlash > 0 ? trimmed.substring(0, lastSlash + 1) : '/';
}

/**
 * The folder "Current folder only" scopes a search to, as a DECODED url-path
 * prefix ending in `/` — the form the server's folder filter compares against
 * `url_path` (src/search.rs `matches_folder_filter`, a plain `starts_with`).
 *
 * The URL alone cannot tell a note from a folder: every markdown page is served
 * at a trailing-slash URL, so `/people/john/` is John's *note*, and treating it
 * as a folder scoped the search to John and nothing else. `markdownSource` (the
 * page's repo-relative source path, set on every rendered markdown page) is
 * what disambiguates:
 *
 * - no `markdownSource` (section, home, tag pages) → the URL is the folder;
 * - an index note (`people/index.md` served at `/people/`) → its URL is its
 *   own folder, recognised by the source's directory equalling the URL;
 * - any other note → the parent of its URL.
 *
 * The pathname is percent-decoded first (`url_path` is stored decoded, so
 * `/My%20Notes/` would match nothing); a malformed escape keeps the raw text.
 */
export function searchFolderFor(pathname: string, markdownSource?: string | null): string {
  const decoded = safeDecodePath(pathname) || '/';
  if (!markdownSource) {
    return decoded.endsWith('/') ? decoded : parentFolder(decoded);
  }
  const page = decoded.endsWith('/') ? decoded : `${decoded}/`;
  const sourceDir = markdownSource.split('/').slice(0, -1).filter(Boolean).join('/');
  const sourceFolder = sourceDir ? `/${sourceDir}/` : '/';
  return page === sourceFolder ? page : parentFolder(page);
}

/**
 * Value prefix of the note-type `<option>`s in the scope select. Scope values
 * (`all`/`metadata`/`content`) never contain a colon, so the two cannot clash.
 */
const TYPE_OPTION_PREFIX = 'type:';

/**
 * The lazy `mbr-search-extras.min.js` chunk: the folder picker element plus the
 * type-list and facet helpers. Kept out of the main bundle (which every page
 * pays for) because nothing in it is needed before the search modal opens.
 */
export type SearchExtrasModule = typeof import('./search-extras/index.js');

const defaultSearchExtrasImporter = (): Promise<SearchExtrasModule> =>
  import(
    /* @vite-ignore */ new URL(getMbrAssetBase() + 'components/mbr-search-extras.min.js', document.baseURI).href
  ) as Promise<SearchExtrasModule>;

let importSearchExtras = defaultSearchExtrasImporter;
let searchExtrasPromise: Promise<SearchExtrasModule | null> | null = null;

/** Test seam: replace the chunk importer (`null` restores the default). */
export function setSearchExtrasImporter(importer: (() => Promise<SearchExtrasModule>) | null): void {
  importSearchExtras = importer ?? defaultSearchExtrasImporter;
  searchExtrasPromise = null;
}

/** Load the chunk once per page; resolves `null` (search still works) on failure. */
function loadSearchExtras(): Promise<SearchExtrasModule | null> {
  searchExtrasPromise ??= importSearchExtras().catch((err) => {
    console.warn('Failed to load the search extras chunk:', err);
    return null;
  });
  return searchExtrasPromise;
}

/** The current page's search folder (see {@link searchFolderFor}). */
function getCurrentFolder(): string {
  const source = window.frontmatter?.['markdown_source'];
  return searchFolderFor(window.location.pathname, typeof source === 'string' ? source : null);
}

/**
 * Search component for MBR.
 *
 * In server mode, queries the POST /.mbr/search endpoint.
 * In static mode, uses Pagefind for client-side search.
 */
@customElement('mbr-search')
export class MbrSearchElement extends LitElement implements MbrOverlay {
  @state()
  private _query = '';

  @state()
  private _results: SearchResult[] = [];

  @state()
  private _totalMatches = 0;

  @state()
  private _durationMs = 0;

  @state()
  private _isLoading = false;

  @state()
  private _isOpen = false;
  /** Stops `--mbr-vvh` tracking; set only while the modal is open. */
  private _stopViewportTracking: (() => void) | null = null;

  /**
   * Index into `_results` of the highlighted row, or -1 for none. This is the
   * **only** thing that marks a row as selected: the `.selected` class, the
   * scroll-into-view and `Enter` all read it, and nothing else may paint a row
   * as highlighted (there is deliberately no `.result:hover` rule — a hover
   * highlight follows the pointer, not this index, so a row left under a
   * stationary mouse looked selected alongside the keyboard's row). Written
   * only by keyboard navigation, `_selectFromPointer` (real pointer movement)
   * and `_setResults` (0 whenever a new result list lands).
   */
  @state()
  private _selectedIndex = -1;

  @state()
  private _scope: SearchScope = 'all';

  @state()
  private _folderScope: FolderScope = 'everywhere';

  @state()
  private _filetypeFilter: FiletypeFilter = 'markdown';

  /**
   * A folder chosen in the folder picker, overriding the current page's folder
   * while `_folderScope` is `current`. `null` means "the folder I am in".
   */
  @state()
  private _folderOverride: string | null = null;

  /** Folders and note types derived (chunk-side) from site.json on first open. */
  @state()
  private _folders: string[] = [];

  @state()
  private _noteTypes: Array<{ type: string; count: number }> = [];

  /**
   * "Custom…" chosen in the When select before any range is entered (the
   * query has no `when:` facet yet, so the select could not otherwise show it).
   */
  @state()
  private _whenCustom = false;

  /** site.json markdown entries by `url_path`, for static date filtering. */
  private _siteIndex: { source: unknown; byPath: Map<string, SiteFile> } | null = null;

  /** Loaded `mbr-search-extras` chunk, once the modal has opened. */
  private _extras: SearchExtrasModule | null = null;

  /** site.json payload `_folders`/`_noteTypes` were derived from. */
  private _facetSource: unknown = null;

  @state()
  private _error: string | null = null;

  @query('#search-input')
  private _input!: HTMLInputElement;

  @state()
  private _isPagefindLoading = false;

  @state()
  private _isMediaBrowserOpen = false;

  @query('mbr-media-browser')
  private _mediaBrowser!: MbrMediaBrowserElement;

  private _debounceTimeout: number | null = null;
  private _abortController: AbortController | null = null;
  private _pagefind: Pagefind | null = null;
  private _pagefindLoadPromise: Promise<Pagefind | null> | null = null;

  /**
   * Monotonic id for search runs. Bumped when a search starts and when the modal
   * closes, so a slow in-flight search can detect that it has been superseded and
   * skip its state writes. The 150 ms input debounce only prevents *starting* a
   * search per keystroke; a search slower than that can still overlap the next
   * one and land last, leaving results that do not match the visible query.
   */
  private _searchGeneration = 0;

  /**
   * Last pointer position seen over the results, or `null` before the first one
   * of this modal session. Mouse selection requires the pointer to have moved
   * since then: browsers (WebKit, which is the GUI's webview, and Chromium)
   * re-dispatch mouseover/mouseenter/mousemove at an unchanged position when
   * content moves under a stationary cursor — results re-rendering, or the list
   * scrolling for `Ctrl-N` — and acting on those let the row that happened to
   * sit under the pointer steal the selection from the first result and from the
   * keyboard.
   */
  private _lastPointer: { x: number; y: number } | null = null;

  /**
   * Build a predicate that reports whether the search run identified by
   * `generation`/`query` has been superseded (newer search started, query
   * changed, or the modal closed). Callers must consult it before every state
   * write that follows an `await`.
   */
  private _makeStaleCheck(generation: number, query: string): () => boolean {
    return () => generation !== this._searchGeneration || query !== this._query;
  }

  override connectedCallback() {
    super.connectedCallback();
    // Listen for keyboard shortcut (Ctrl+K or Cmd+K)
    document.addEventListener('keydown', this._handleGlobalKeydown);

    // Pre-check Pagefind availability in static mode
    const config = getMbrConfig();
    if (!config.serverMode) {
      this._loadPagefind();
    }
  }

  override disconnectedCallback() {
    super.disconnectedCallback();
    document.removeEventListener('keydown', this._handleGlobalKeydown);
    this._stopViewportTracking?.();
    this._stopViewportTracking = null;
    if (this._debounceTimeout) {
      clearTimeout(this._debounceTimeout);
    }
    if (this._abortController) {
      this._abortController.abort();
    }
  }

  // ========================================
  // Public Methods (the MbrOverlay contract, called from mbr-keys)
  // ========================================

  /** True while the search modal is showing. */
  public get isOpen(): boolean {
    return this._isOpen;
  }

  /** Open the search modal and focus its input. */
  public open(): void {
    this._openSearch();
  }

  /** Close the search modal, clearing the query and any in-flight search. */
  public close(): void {
    this._closeSearch();
  }

  /**
   * The search on screen: its query, the results shown (at most one page,
   * each with `matched_date` when the query has a date facet) and how many
   * matched in all. A snapshot for handing the result set to another view
   * without searching again; a full date-only set can be rebuilt from
   * site.json with `calendar/date-facets.ts`.
   */
  public get session(): {
    readonly query: string;
    readonly results: readonly SearchResult[];
    readonly totalMatches: number;
  } {
    return { query: this._query, results: this._results, totalMatches: this._totalMatches };
  }

  /**
   * Open the media-browser popup (the `=` shortcut). Resolves once the lazily
   * imported `<mbr-media-browser>` chunk has loaded.
   */
  public openMediaBrowser(): Promise<void> {
    return this._openMediaBrowser();
  }

  /**
   * Lazily load and initialize Pagefind.
   */
  private async _loadPagefind(): Promise<Pagefind | null> {
    // Return cached instance if available
    if (this._pagefind) {
      return this._pagefind;
    }

    // Return existing promise if already loading
    if (this._pagefindLoadPromise) {
      return this._pagefindLoadPromise;
    }

    this._isPagefindLoading = true;

    this._pagefindLoadPromise = (async () => {
      try {
        // Load Pagefind from the .mbr assets location
        // Use URL() to resolve relative to page, not the component module
        const basePath = getBasePath();
        const pagefindUrl = new URL(basePath + '.mbr/pagefind/pagefind.js', window.location.href).href;
        const pagefind = await import(/* @vite-ignore */ pagefindUrl) as Pagefind;
        // Configure baseUrl and ranking to prioritize title/filename matches
        await pagefind.options({
          baseUrl: "/",
          ranking: {
            termFrequency: 0.5,    // Short docs (title matches) less penalized
            pageLength: 0.0,       // Neutralize page length effect
            termSaturation: 2.0    // High density helps (titles repeat term)
          }
        });
        await pagefind.init();
        this._pagefind = pagefind;
        return pagefind;
      } catch (err) {
        console.warn('Pagefind not available:', err);
        return null;
      } finally {
        this._isPagefindLoading = false;
      }
    })();

    return this._pagefindLoadPromise;
  }

  private _handleGlobalKeydown = (e: KeyboardEvent) => {
    // Ctrl+K or Cmd+K to open search
    // (Not while a slide deck plays: the modal would open behind it.)
    if ((e.ctrlKey || e.metaKey) && e.key === 'k' && !isPresentationPlaying() && arePageShortcutsEnabled()) {
      e.preventDefault();
      this._openSearch();
    }
    // Escape to close - media browser popup first, then search modal
    if (e.key === 'Escape') {
      if (this._isMediaBrowserOpen) {
        e.preventDefault();
        this._closeMediaBrowser();
      } else if (this._picker()?.isOpen) {
        e.preventDefault();
        this._picker()?.close();
      } else if (this._isOpen) {
        e.preventDefault();
        this._closeSearch();
      }
    }
  };

  private _openSearch() {
    this._isOpen = true;
    this._lastPointer = null;
    // Size the modal to the part of the screen the keyboard leaves visible
    // (see visual-viewport.ts); set before the render so it opens at that size.
    this._stopViewportTracking ??= trackVisualViewport(this);
    if (getMbrConfig().serverMode) this._loadSiteFacets();
    // Render now and focus in the same call stack. iOS WebKit raises the
    // software keyboard only for a focus() made while it still considers the
    // user to be interacting (the tap, or the app's menu choice that called
    // `open()`); a focus after Lit's microtask render falls outside that
    // window, so the field gets focus but no keyboard. `performUpdate` is a
    // no-op when no update is pending, and the scheduled one then finds
    // nothing left to do.
    if (this.isConnected) {
      this.performUpdate();
      this._input?.focus();
    }
    // Fallback for a render that could not happen synchronously (not yet
    // connected, or an update already in flight).
    this.updateComplete.then(() => {
      if (this._isOpen && this.shadowRoot?.activeElement !== this._input) this._input?.focus();
    });
  }

  /**
   * Derive the folder list and note types from site.json. Runs when the modal
   * opens — never at page load — and only once per site.json payload; both are
   * O(files), which is fine on a user action but not on the critical path.
   */
  private _loadSiteFacets(): void {
    void Promise.all([loadSearchExtras(), siteNav.catch(() => null)]).then(([extras, data]) => {
      // The When select needs only the chunk, not site.json.
      if (extras && !this._extras) {
        this._extras = extras;
        this.requestUpdate();
      }
      if (!extras || !data || data === this._facetSource) return;
      this._facetSource = data;
      const { folders, types } = extras.deriveSearchFacets(data);
      this._folders = folders;
      this._noteTypes = types;
    });
  }

  /** The chunk's folder picker, once defined and rendered. */
  private _picker(): HTMLElementTagNameMap['mbr-folder-picker'] | null {
    const el = this.shadowRoot?.querySelector('mbr-folder-picker');
    return el && typeof el.close === 'function' ? el : null;
  }

  private _closeSearch() {
    this._isOpen = false;
    this._whenCustom = false;
    this._stopViewportTracking?.();
    this._stopViewportTracking = null;
    this._query = '';
    this._setResults([]);
    this._lastPointer = null;
    this._error = null;
    // Invalidate any in-flight search so its response cannot repopulate the
    // results we just cleared (visible again the next time the modal opens).
    this._searchGeneration++;
    this._isLoading = false;
    if (this._abortController) {
      this._abortController.abort();
      this._abortController = null;
    }
    if (this._debounceTimeout) {
      clearTimeout(this._debounceTimeout);
      this._debounceTimeout = null;
    }
  }

  private async _openMediaBrowser() {
    // Dynamically load the media browser component
    await loadMediaBrowser();
    this._isMediaBrowserOpen = true;
    // Focus the text filter after the component renders
    this.updateComplete.then(() => {
      this._mediaBrowser?.focusTextFilter();
    });
  }

  private _closeMediaBrowser() {
    this._isMediaBrowserOpen = false;
  }

  /** The clear button: empty the field the way typing would, keep focus. */
  private _clearQuery = (): void => {
    const input = this.shadowRoot?.querySelector<HTMLInputElement>('#search-input');
    if (!input) return;
    input.value = '';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.focus();
  };

  private _handleInput(e: Event) {
    const target = e.target as HTMLInputElement;
    this._query = target.value;
    // The selection is left alone: the list on screen is still the previous
    // query's until the next one lands, and `_setResults` resets it then.
    // Clearing it here left the visible list with no selected row, so an
    // Enter typed before the debounce fired did nothing.

    // Debounce search
    if (this._debounceTimeout) {
      clearTimeout(this._debounceTimeout);
    }

    if (this._query.length >= 2) {
      this._debounceTimeout = window.setTimeout(() => {
        this._performSearch();
      }, 150);
    } else {
      this._setResults([]);
      this._totalMatches = 0;
    }
  }

  /**
   * Replace the result list. Every write of `_results` goes through here so a
   * new list always starts with its first row selected: an index carried over
   * from the previous list (moved there by `Ctrl-N` or the mouse while the next
   * query was in flight) would otherwise land on whatever row now sits at that
   * position.
   */
  private _setResults(results: SearchResult[]): void {
    this._results = results;
    this._selectedIndex = results.length > 0 ? 0 : -1;
  }

  /**
   * Select the row under the pointer, but only when the pointer has actually
   * moved (see `_lastPointer`). The first event of a session only records a
   * baseline, so a modal opening under a resting cursor selects nothing.
   */
  /**
   * Record every pointer position inside the modal, not only over rows. A
   * pointer that last moved over a row and then came to rest elsewhere in the
   * modal (the input, the header, empty space below a short list) would
   * otherwise keep the row's old position as its baseline, and when a longer
   * list rendered under the resting pointer the browser's re-dispatched move
   * would differ from it and steal the selection. Row handlers run first (the
   * event bubbles from the row to here), so they still compare against the
   * previous position.
   */
  private _recordPointer = (e: MouseEvent): void => {
    this._lastPointer = { x: e.clientX, y: e.clientY };
  };

  private _selectFromPointer(e: MouseEvent, index: number): void {
    const last = this._lastPointer;
    this._lastPointer = { x: e.clientX, y: e.clientY };
    if (last === null || (last.x === e.clientX && last.y === e.clientY)) return;
    if (index !== this._selectedIndex) this._selectedIndex = index;
  }

  private _handleKeydown(e: KeyboardEvent) {
    // Handle Ctrl key combinations for scrolling and navigation
    if (e.ctrlKey) {
      const resultsContainer = this.shadowRoot?.querySelector('.results-container');

      switch (e.key.toLowerCase()) {
        case 'n': // Ctrl+n - next result (readline-style)
          e.preventDefault();
          this._selectedIndex = Math.min(this._selectedIndex + 1, this._results.length - 1);
          this._scrollSelectedIntoView();
          return;
        case 'p': // Ctrl+p - previous result (readline-style)
          e.preventDefault();
          this._selectedIndex = Math.max(this._selectedIndex - 1, -1);
          this._scrollSelectedIntoView();
          return;
        case 'd': // Ctrl+d - half page down
          if (resultsContainer) {
            e.preventDefault();
            resultsContainer.scrollBy({ top: resultsContainer.clientHeight / 2, behavior: 'smooth' });
          }
          return;
        case 'u': // Ctrl+u - half page up
          if (resultsContainer) {
            e.preventDefault();
            resultsContainer.scrollBy({ top: -resultsContainer.clientHeight / 2, behavior: 'smooth' });
          }
          return;
        case 'f': // Ctrl+f - full page down
          if (resultsContainer) {
            e.preventDefault();
            resultsContainer.scrollBy({ top: resultsContainer.clientHeight - 50, behavior: 'smooth' });
          }
          return;
        case 'b': // Ctrl+b - full page up
          if (resultsContainer) {
            e.preventDefault();
            resultsContainer.scrollBy({ top: -(resultsContainer.clientHeight - 50), behavior: 'smooth' });
          }
          return;
      }
    }

    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault();
        this._selectedIndex = Math.min(this._selectedIndex + 1, this._results.length - 1);
        this._scrollSelectedIntoView();
        break;
      case 'ArrowUp':
        e.preventDefault();
        this._selectedIndex = Math.max(this._selectedIndex - 1, -1);
        this._scrollSelectedIntoView();
        break;
      case 'Enter':
        e.preventDefault();
        if (this._selectedIndex >= 0 && this._results[this._selectedIndex]) {
          // Located by the index itself, not by a `.selected` class that might
          // not have been rendered yet.
          const selectedLink =
            this.shadowRoot?.querySelectorAll<HTMLAnchorElement>('a.result')[this._selectedIndex] ?? null;
          if (selectedLink) {
            if (isNewTabModifier(e)) {
              openInNewTab(selectedLink.href);
            } else {
              selectedLink.click();
            }
          }
        }
        break;
      case 'Escape':
        e.preventDefault();
        this._closeSearch();
        break;
    }
  }

  /**
   * Scroll the selected result into view if needed.
   */
  private _scrollSelectedIntoView() {
    this.updateComplete.then(() => {
      const resultsContainer = this.shadowRoot?.querySelector('.results-container');
      const selectedEl = this.shadowRoot?.querySelector('.result.selected');
      if (resultsContainer && selectedEl) {
        selectedEl.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
      }
    });
  }

  private _handleScopeChange(e: Event) {
    const target = e.target as HTMLSelectElement;
    if (target.value.startsWith(TYPE_OPTION_PREFIX)) {
      this._applyNoteType(target.value.slice(TYPE_OPTION_PREFIX.length));
      // The type is now visible as a `type:` token in the query; the select
      // goes back to showing the scope, which is what it controls.
      target.value = this._scope;
      return;
    }
    this._scope = target.value as SearchScope;
    if (this._query.length >= 2) {
      this._performSearch();
    }
  }

  /**
   * Restrict the search to one note type by writing a `type:` facet into the
   * query. Content-only scope never consults facets on a facet-only query (the
   * server runs content search only when there are free-text terms), so it is
   * widened to All; the other scopes already apply facets.
   */
  private _applyNoteType(type: string): void {
    if (!this._extras) return;
    this._query = this._extras.withTypeFacet(this._query, type);
    if (this._scope === 'content') this._scope = 'all';
    this._selectedIndex = -1;
    this.updateComplete.then(() => this._input?.focus());
    if (this._query.length >= 2) this._performSearch();
  }

  /**
   * The When select: write its preset as the query's `when:` facet (replacing
   * any), or remove it for "Any time". "Custom…" changes nothing until a date
   * is entered. Content scope is widened as for a note type.
   */
  private _handleWhenChange(e: Event): void {
    if (!this._extras) return;
    const value = (e.target as HTMLSelectElement).value;
    this._whenCustom = value === this._extras.WHEN_CUSTOM;
    if (this._whenCustom) {
      this.updateComplete.then(() =>
        this.shadowRoot?.querySelector<HTMLInputElement>('.when-custom input')?.focus()
      );
      return;
    }
    this._applyWhen(value || null);
  }

  /** A "Custom…" date input changed: write `when:A..B` from both. */
  private _handleWhenCustomInput(): void {
    if (!this._extras) return;
    const inputs = this.shadowRoot?.querySelectorAll<HTMLInputElement>('.when-custom input');
    const from = inputs?.[0]?.value ?? '';
    const to = inputs?.[1]?.value ?? '';
    this._applyWhen(this._extras.whenCustomValue(from, to));
  }

  private _applyWhen(value: string | null): void {
    if (!this._extras) return;
    this._query = this._extras.withFacet(this._query, 'when', value);
    if (value && this._scope === 'content') this._scope = 'all';
    this._selectedIndex = -1;
    if (this._query.length >= 2) {
      this._performSearch();
    } else {
      this._setResults([]);
      this._totalMatches = 0;
    }
  }

  private _handleFolderScopeChange(e: Event) {
    const target = e.target as HTMLInputElement;
    this._folderScope = target.checked ? 'current' : 'everywhere';
    // Unchecking clears a picked folder: the next check means "here" again.
    if (!target.checked) this._folderOverride = null;
    if (this._query.length >= 2) {
      this._performSearch();
    }
  }

  /** Clicks inside the modal never reach the backdrop; outside the picker they close it. */
  private _handleModalClick = (e: Event): void => {
    e.stopPropagation();
    const picker = this._picker();
    if (picker?.isOpen && !e.composedPath().includes(picker)) picker.close(false);
  };

  private _handleFolderPick = (e: CustomEvent<{ folder: string }>): void => {
    this._folderOverride = e.detail.folder;
    this._folderScope = 'current';
    this.updateComplete.then(() => this._input?.focus());
    if (this._query.length >= 2) this._performSearch();
  };

  private _handleFiletypeChange(e: Event) {
    const target = e.target as HTMLInputElement;
    this._filetypeFilter = target.checked ? 'all' : 'markdown';
    if (this._query.length >= 2) {
      this._performSearch();
    }
  }

  private async _performSearch() {
    const config = getMbrConfig();

    if (config.serverMode) {
      await this._performServerSearch();
    } else {
      await this._performPagefindSearch();
    }
  }

  /**
   * Perform search using the server API.
   */
  private async _performServerSearch() {
    const config = getMbrConfig();

    // Cancel any in-flight request
    if (this._abortController) {
      this._abortController.abort();
    }
    const abortController = new AbortController();
    this._abortController = abortController;

    const query = this._query;
    const generation = ++this._searchGeneration;
    const isStale = this._makeStaleCheck(generation, query);

    this._isLoading = true;
    this._error = null;

    try {
      // Build search request with folder context
      const searchBody: SearchRequestBody = {
        q: query,
        limit: RESULT_LIMIT,
        scope: this._scope,
        folder_scope: this._folderScope,
        today: todayKey(),
      };

      // Add folder path when searching current folder
      if (this._folderScope === 'current') {
        searchBody.folder = this._folderOverride ?? getCurrentFolder();
      }

      // Add filetype filter
      if (this._filetypeFilter === 'all') {
        searchBody.filetype = 'all';
      }

      const response = await fetch(config.searchEndpoint, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
        },
        body: JSON.stringify(searchBody),
        signal: abortController.signal,
      });

      const data: SearchResponse = await response.json();

      if (!response.ok || data.error) {
        throw new Error(data.error || `Search failed: ${response.status}`);
      }
      if (isStale()) return;
      this._setResults(data.results.map((r: SearchResult) => ({ ...r, snippetHtml: null })));
      this._totalMatches = data.total_matches;
      this._durationMs = data.duration_ms;
    } catch (err) {
      if (err instanceof Error && err.name === 'AbortError') {
        // Ignore abort errors
        return;
      }
      if (isStale()) return;
      console.error('Search error:', err);
      this._error = err instanceof Error ? err.message : 'Search failed';
      this._setResults([]);
    } finally {
      // Only the newest run owns the loading indicator; a superseded run
      // clearing it would hide "Searching..." while a search is still running.
      if (generation === this._searchGeneration) {
        this._isLoading = false;
      }
    }
  }

  /**
   * Perform search using Pagefind (static mode).
   *
   * Pagefind has no facets, so date facets (`when:-7d`, …) are taken out of
   * the query and applied here against site.json: with only date facets the
   * site index is filtered directly (newest first, as the server orders a
   * date-only query); with text too, Pagefind's results are filtered,
   * inspecting at most {@link STATIC_DATE_SCAN_LIMIT} of them.
   */
  private async _performPagefindSearch() {
    const startTime = performance.now();

    const query = this._query;
    const generation = ++this._searchGeneration;
    const isStale = this._makeStaleCheck(generation, query);

    this._isLoading = true;
    this._error = null;

    try {
      const { text, facets } = splitDateFacets(query, todayKey());
      if (facets.length > 0 && !text) {
        const files = await this._siteFiles();
        if (isStale()) return;
        const hits = filterByDate(files, facets);
        this._totalMatches = hits.length;
        this._setResults(
          hits.slice(0, RESULT_LIMIT).map((hit, i) => siteFileResult(hit.file, hit.matched, hits.length - i))
        );
        this._durationMs = Math.round(performance.now() - startTime);
        return;
      }

      const pagefind = await this._loadPagefind();
      if (isStale()) return;
      if (!pagefind) {
        this._error = 'Search index not available. Run "npx pagefind --site <build_dir> --output-subdir .mbr/pagefind" after building.';
        this._setResults([]);
        return;
      }

      // Perform the search against the captured query, not the live one
      const searchResponse = await pagefind.search(facets.length > 0 ? text : query);
      if (isStale()) return;

      const { results, total } =
        facets.length > 0
          ? await this._dateFilteredPagefind(searchResponse.results, facets, isStale)
          : await this._pagefindPage(searchResponse.results);
      // All state writes happen after the last await so a superseded run cannot
      // leave _totalMatches describing one query and _results another.
      if (isStale()) return;

      this._totalMatches = total;
      this._setResults(results);
      this._durationMs = Math.round(performance.now() - startTime);
    } catch (err) {
      if (isStale()) return;
      console.error('Pagefind search error:', err);
      this._error = err instanceof Error ? err.message : 'Search failed';
      this._setResults([]);
    } finally {
      if (generation === this._searchGeneration) {
        this._isLoading = false;
      }
    }
  }

  /** The first page of Pagefind results in the unified shape. */
  private async _pagefindPage(found: PagefindResult[]): Promise<{ results: SearchResult[]; total: number }> {
    const resultData = await Promise.all(found.slice(0, RESULT_LIMIT).map((r) => r.data()));
    return {
      results: resultData.map((data, index) => pagefindToResult(data, found.length - index, null)),
      total: found.length,
    };
  }

  /**
   * Pagefind results that pass the date facets, looked up in site.json by
   * URL, loading fragments a page at a time until a page of hits is found or
   * {@link STATIC_DATE_SCAN_LIMIT} have been inspected. The next page is
   * fetched while this one is checked, so the rounds overlap (at most one
   * page is loaded for nothing). `total` counts the hits found, so it is a
   * lower bound when the scan stopped early.
   */
  private async _dateFilteredPagefind(
    found: PagefindResult[],
    facets: readonly DateFacet[],
    isStale: () => boolean
  ): Promise<{ results: SearchResult[]; total: number }> {
    const byPath = await this._sitePaths();
    const candidates = found.slice(0, STATIC_DATE_SCAN_LIMIT);
    const hits: SearchResult[] = [];
    const load = (i: number) =>
      i < candidates.length ? Promise.all(candidates.slice(i, i + RESULT_LIMIT).map((r) => r.data())) : null;
    let pending = load(0);
    for (let i = 0; pending && hits.length < RESULT_LIMIT && !isStale(); i += RESULT_LIMIT) {
      const page = await pending;
      pending = load(i + RESULT_LIMIT);
      for (const data of page) {
        const file = byPath.get(sitePathOf(data.url));
        const matched = file ? matchDateFacets(file, facets) : null;
        if (matched && hits.length < RESULT_LIMIT) {
          hits.push(pagefindToResult(data, candidates.length - hits.length, matched));
        }
      }
    }
    // A page fetched ahead and never read must not surface as an unhandled rejection.
    void pending?.catch(() => {});
    return { results: hits, total: hits.length };
  }

  /** site.json's markdown entries (static date filtering). A test seam. */
  private async _siteFiles(): Promise<SiteFile[]> {
    const data = await siteNav.catch(() => null);
    return Array.isArray(data?.markdown_files) ? (data.markdown_files as SiteFile[]) : [];
  }

  /**
   * "Show in calendar" (design/calendar.md §6.4): the calendar overlay over
   * this result set, plotted by note date. No new search: a date-only query
   * is rebuilt in full from site.json, any other is the results on screen.
   */
  private _showInCalendar = async (): Promise<void> => {
    const files = (await this._siteFiles()) as unknown as MarkdownFile[];
    const scope = searchScope(this.session, files, todayKey());
    this._closeSearch();
    openCalendarOverlay(scope);
  };

  /** site.json's markdown entries by `url_path`, built once per payload. */
  private async _sitePaths(): Promise<Map<string, SiteFile>> {
    const files = await this._siteFiles();
    if (this._siteIndex?.source !== files) {
      this._siteIndex = { source: files, byPath: new Map(files.map((f) => [f.url_path, f])) };
    }
    return this._siteIndex.byPath;
  }

  private _renderResult(result: SearchResult, index: number) {
    const isSelected = index === this._selectedIndex;
    const title = result.title || result.url_path;

    return html`
      <a
        href=${resolveUrl(result.url_path)}
        class="result ${isSelected ? 'selected' : ''} ${result.is_content_match ? 'content-match' : 'metadata-match'}"
        @mousemove=${(e: MouseEvent) => this._selectFromPointer(e, index)}
      >
        <div class="result-header">
          <span class="result-title">${title}</span>
          ${result.matched_date
            ? html`<span class="result-date">${formatMatchedDate(result.matched_date)}</span>`
            : nothing}
          ${result.filetype && result.filetype !== 'markdown'
            ? html`<span class="result-type">${result.filetype}</span>`
            : nothing}
        </div>
        <div class="result-path">${result.url_path}</div>
        ${result.snippetHtml ? html`
          <div class="result-snippet">${unsafeHTML(result.snippetHtml)}</div>
        ` : result.snippet ? html`
          <div class="result-snippet">${result.snippet}</div>
        ` : nothing}
        ${result.tags ? html`
          <div class="result-tags">
            ${result.tags.split(',').map(tag => html`
              <span class="tag">${tag.trim()}</span>
            `)}
          </div>
        ` : nothing}
      </a>
    `;
  }

  /** What the When select shows: the query's `when:` facet, or "Custom…". */
  private _whenValue(): string {
    const extras = this._extras;
    if (!extras) return '';
    const value = extras.whenSelectValue(this._query);
    return value === extras.WHEN_ANY && this._whenCustom ? extras.WHEN_CUSTOM : value;
  }

  /**
   * The When select (design/calendar.md §6.3). Its presets come from the lazy
   * search-extras chunk, so it appears once that has loaded; until then a
   * `when:` facet can still be typed.
   */
  private _renderWhenSelect() {
    const extras = this._extras;
    if (!extras) return nothing;
    const value = this._whenValue();
    return html`
      <select class="when-select" aria-label="When" title="When" @change=${this._handleWhenChange}>
        <option value=${extras.WHEN_ANY} ?selected=${value === extras.WHEN_ANY}>Any time</option>
        ${extras.WHEN_PRESETS.map((p) => html`
          <option value=${p.value} ?selected=${value === p.value}>${p.label}</option>
        `)}
        <option value=${extras.WHEN_CUSTOM} ?selected=${value === extras.WHEN_CUSTOM}>Custom…</option>
      </select>
    `;
  }

  /** "Custom…": two dates, written to the query as `when:A..B`. */
  private _renderWhenCustom() {
    const extras = this._extras;
    if (!extras || this._whenValue() !== extras.WHEN_CUSTOM) return nothing;
    const { from, to } = extras.whenCustomRange(this._query);
    return html`
      <div class="when-custom">
        <label>From <input type="date" .value=${from} @change=${this._handleWhenCustomInput} /></label>
        <label>To <input type="date" .value=${to} @change=${this._handleWhenCustomInput} /></label>
      </div>
    `;
  }

  private _renderTrigger() {
    const shortcut = isMacPlatform() ? '⌘K' : 'Ctrl+K';

    // A filled field from 1024px, a ghost icon button like its neighbours
    // below; the text and key hint are hidden by CSS, so one element serves
    // both and keeps its accessible name.
    return html`
      <button
        class="search-trigger mbr-icon-btn"
        @click=${this._openSearch}
        aria-label="Search"
        aria-keyshortcuts=${isMacPlatform() ? 'Meta+K' : 'Control+K'}
        title="Search (${shortcut})"
      >
        ${icon(iconSearch)}
        <span class="search-text" aria-hidden="true">Search</span>
        <kbd class="shortcut" aria-hidden="true">${shortcut}</kbd>
      </button>
    `;
  }

  private _renderModal() {
    if (!this._isOpen) return nothing;

    const config = getMbrConfig();
    // Hide scope selector in static mode (Pagefind searches everything)
    const showScopeSelector = config.serverMode;

    return html`
      <div class="modal-backdrop" @click=${this._closeSearch}>
        <div class="modal" @click=${this._handleModalClick} @mousemove=${this._recordPointer}>
          <div class="search-header">
            <div class="search-input-wrapper">
              ${icon(iconSearch, { className: 'search-icon' })}
              <input
                id="search-input"
                type="search"
                placeholder="Search files..."
                .value=${this._query}
                @input=${this._handleInput}
                @keydown=${this._handleKeydown}
                autocomplete="off"
                autocorrect="off"
                autocapitalize="off"
                spellcheck="false"
                enterkeyhint="search"
              />
              ${this._isLoading ? html`<span class="loading-indicator" aria-busy="true">Searching...</span>` : nothing}
              ${this._query
                ? html`<button class="search-clear mbr-icon-btn sm" @click=${this._clearQuery} aria-label="Clear search" title="Clear">
                    ${icon(iconX, { size: ICON_SM })}
                  </button>`
                : nothing}
            </div>
            ${showScopeSelector ? html`
              <select class="scope-select" @change=${this._handleScopeChange}>
                <option value="all" ?selected=${this._scope === 'all'}>All</option>
                <option value="metadata" ?selected=${this._scope === 'metadata'}>Titles & Tags</option>
                <option value="content" ?selected=${this._scope === 'content'}>Content</option>
                ${this._noteTypes.length > 0 ? html`
                  <option disabled>── Note types ──</option>
                  ${this._noteTypes.map((t) => html`
                    <option value=${TYPE_OPTION_PREFIX + t.type}>${t.type} (${t.count})</option>
                  `)}
                ` : nothing}
              </select>
            ` : nothing}
            ${showScopeSelector ? this._renderWhenSelect() : nothing}
          </div>
          ${showScopeSelector ? this._renderWhenCustom() : nothing}

          ${showScopeSelector ? html`
            <div class="search-options">
              <span class="folder-scope">
                <label class="option-toggle">
                  <input
                    type="checkbox"
                    .checked=${this._folderScope === 'current'}
                    @change=${this._handleFolderScopeChange}
                  />
                  ${this._folderOverride && this._folderScope === 'current'
                    ? html`<span>Only in: <span class="folder-name" title=${this._folderOverride}>${this._folderOverride}</span></span>`
                    : html`<span>Current folder only</span>`}
                </label>
                <mbr-folder-picker .folders=${this._folders} @mbr-folder-pick=${this._handleFolderPick}></mbr-folder-picker>
              </span>
              <label class="option-toggle">
                <input
                  type="checkbox"
                  ?checked=${this._filetypeFilter === 'all'}
                  @change=${this._handleFiletypeChange}
                />
                <span>Include PDFs & text files</span>
              </label>
            </div>
          ` : nothing}

          <div class="results-container">
            ${this._error ? html`
              <div class="error">${this._error}</div>
            ` : nothing}

            ${this._results.length > 0 ? html`
              <div class="results-meta">
                <span>${this._totalMatches} result${this._totalMatches !== 1 ? 's' : ''} in ${this._durationMs}ms</span>
                ${calendarOverlayAvailable() ? html`<button class="show-calendar mbr-icon-btn sm labeled" @click=${this._showInCalendar} title="Show these results in the calendar">
                  ${icon(iconCalendarDays, { size: ICON_SM })}<span>Show in calendar</span>
                </button>` : nothing}
              </div>
              <div class="results-list">
                ${this._results.map((r, i) => this._renderResult(r, i))}
              </div>
            ` : this._query.length >= 2 && !this._isLoading && !this._error ? html`
              <div class="no-results">No results found for "${this._query}"</div>
            ` : nothing}

            ${this._query.length < 2 && !this._error ? html`
              <div class="hint">
                ${this._isPagefindLoading ? html`
                  <p aria-busy="true">Loading search index...</p>
                ` : html`
                  <p>Type at least 2 characters to search</p>
                  ${showScopeSelector ? html`
                    <p class="hint-facets">Tip: Use <code>field:value</code> for faceted search (e.g., <code>tags:rust</code> or <code>category:guide</code>), and <code>when:</code>, <code>date:</code>, <code>created:</code> or <code>modified:</code> for dates (e.g., <code>when:-7d</code> or <code>date:2026-10</code>)</p>
                  ` : nothing}
                `}
              </div>
            ` : nothing}
          </div>

          <div class="search-footer">
            <button class="media-browser-button mbr-icon-btn labeled" @click=${this._openMediaBrowser} title="Browse media files (=)">
              ${icon(iconImage, { size: ICON_SM })}
              <span>Media</span>
              <kbd>=</kbd>
            </button>
            <span class="footer-hint">
              <span><kbd>^n</kbd><kbd>^p</kbd> navigate</span>
              <span><kbd>↵</kbd> open</span>
              <span><kbd>esc</kbd> close</span>
            </span>
          </div>
        </div>
      </div>
    `;
  }

  private _renderMediaBrowserPopup(): TemplateResult | typeof nothing {
    if (!this._isMediaBrowserOpen) return nothing;

    return html`
      <div class="media-browser-backdrop" @click=${this._closeMediaBrowser}>
        <div class="media-browser-popup" @click=${(e: Event) => e.stopPropagation()}>
          <div class="media-browser-header">
            <h2>Browse Media</h2>
            <button
              class="media-browser-close mbr-icon-btn"
              @click=${this._closeMediaBrowser}
              aria-label="Close media browser"
              title="Close (Esc)"
            >
              ${icon(iconX)}
            </button>
          </div>
          <div class="media-browser-content">
            <mbr-media-browser></mbr-media-browser>
          </div>
        </div>
      </div>
    `;
  }

  override render() {
    return html`
      ${this._renderTrigger()}
      ${this._renderModal()}
      ${this._renderMediaBrowserPopup()}
    `;
  }

  // The trigger is a ghost icon button below 1024px and, from 1024px with a
  // fine pointer, a filled borderless search field (the macOS toolbar field)
  // with a muted "Search" and a hairline key hint. The modal hides the
  // engine's search-cancel glyph (WebKit drew a bold blue one) for its own
  // clear button. Result type labels appear only for non-markdown results.
  static override styles = [ICON_BUTTON_CSS, KBD_CSS, css`
    :host {
      display: inline-block;
    }

    :host {
      vertical-align: middle;
    }

    .search-text,
    .shortcut {
      display: none;
    }

    @media (min-width: 1024px) and (pointer: fine) {
      .search-trigger.mbr-icon-btn {
        width: auto;
        min-width: 11rem;
        height: 36px;
        margin-inline-start: 0.5rem;
        padding: 0 0.375rem 0 0.625rem;
        justify-content: flex-start;
        gap: 0.5rem;
        background: var(--mbr-field-bg, rgba(127, 127, 127, 0.08));
        font-size: 0.875rem;
      }

      .search-text {
        display: inline;
        flex: 1;
        text-align: left;
        color: var(--pico-muted-color, #666);
      }

      .shortcut {
        display: inline;
      }
    }

    /* The field's own shortcut stays a muted, unfilled hint: it sits inside
       the filled search field, like the placeholder beside it. */
    .shortcut {
      border-color: var(--pico-muted-border-color, #ccc);
      background: transparent;
      color: var(--pico-muted-color, #666);
    }

    /* Modal backdrop */
    /* Covers the visual viewport, not the layout one: iOS Safari leaves the
       layout viewport (and so inset, vh and dvh) at full height under the
       on-screen keyboard. --mbr-vvh / --mbr-vv-top come from
       visual-viewport.ts while the modal is open; without them this is
       inset: 0. Box-sizing so the padding is inside that height. */
    .modal-backdrop {
      --mbr-search-top: calc(env(safe-area-inset-top, 0px) + min(10dvh, var(--mbr-vvh, 100dvh) * 0.1));
      position: fixed;
      inset: 0;
      top: var(--mbr-vv-top, 0px);
      height: var(--mbr-vvh, 100%);
      box-sizing: border-box;
      background: rgba(0, 0, 0, 0.5);
      display: flex;
      align-items: flex-start;
      justify-content: center;
      padding-top: 10vh;
      padding-top: var(--mbr-search-top);
      z-index: 1000;
    }

    /* Modal */
    .modal {
      width: 100%;
      max-width: 600px;
      max-height: 70vh;
      /* Never past the bottom of the visible area (the keyboard's top edge),
         so the end of the results list can always be scrolled into view. */
      max-height: min(70dvh, calc(var(--mbr-vvh, 100dvh) - var(--mbr-search-top) - 0.75rem));
      margin: 0 1rem;
      background: var(--pico-background-color, #fff);
      border-radius: 12px;
      box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 0.25);
      display: flex;
      flex-direction: column;
      overflow: hidden;
    }

    /* Search header */
    .search-header {
      display: flex;
      align-items: center;
      gap: 0.5rem;
      padding: 0.75rem;
      border-bottom: 1px solid var(--pico-muted-border-color, #eee);
    }

    .search-input-wrapper {
      flex: 1;
      display: flex;
      align-items: center;
      gap: 0.5rem;
    }

    .search-icon {
      color: var(--mbr-icon-color, var(--pico-muted-color, #999));
      flex-shrink: 0;
    }

    #search-input::-webkit-search-cancel-button,
    #search-input::-webkit-search-decoration {
      -webkit-appearance: none;
      appearance: none;
      display: none;
    }

    #search-input {
      flex: 1;
      border: none;
      background: transparent;
      font-size: 1rem;
      color: var(--pico-color, #333);
      outline: none;
      min-width: 0;
    }

    #search-input::placeholder {
      color: var(--pico-muted-color, #999);
    }

    .loading-indicator {
      color: var(--pico-muted-color, #999);
      animation: pulse 1s infinite;
    }

    @keyframes pulse {
      0%, 100% { opacity: 1; }
      50% { opacity: 0.5; }
    }

    .scope-select {
      padding: 0.25rem 0.5rem;
      border: 1px solid var(--pico-muted-border-color, #ccc);
      border-radius: 4px;
      background: var(--pico-background-color, #fff);
      font-size: 0.75rem;
      color: var(--pico-color, #333);
      cursor: pointer;
    }

    /* Search options toggles */
    .search-options {
      display: flex;
      align-items: center;
      gap: 1rem;
      padding: 0.5rem 0.75rem;
      border-bottom: 1px solid var(--pico-muted-border-color, #eee);
      font-size: 0.8rem;
    }

    .option-toggle {
      display: flex;
      align-items: center;
      gap: 0.35rem;
      cursor: pointer;
      color: var(--pico-muted-color, #666);
      user-select: none;
    }

    .option-toggle input[type="checkbox"] {
      margin: 0;
      width: 14px;
      height: 14px;
      cursor: pointer;
    }

    .option-toggle:hover {
      color: var(--pico-color, #333);
    }

    /* "Current folder only" / "Only in: …" + the lazily defined picker */
    .folder-scope {
      display: inline-flex;
      align-items: center;
      gap: 0.25rem;
      min-width: 0;
    }

    .folder-name {
      display: inline-block;
      max-width: 16rem;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      vertical-align: bottom;
      font-family: var(--pico-font-family-monospace, monospace);
      color: var(--pico-color, #333);
    }

    /* Results container */
    .results-container {
      flex: 1;
      overflow-y: auto;
      padding: 0.5rem;
    }

    .results-meta {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.5rem;
      padding: 0.25rem 0.5rem;
      font-size: 0.75rem;
      color: var(--pico-muted-color, #999);
    }

    .results-list {
      display: flex;
      flex-direction: column;
      gap: 0.25rem;
    }

    /* Result item */
    .result {
      display: block;
      text-decoration: none;
      color: inherit;
      padding: 0.75rem;
      border-radius: 8px;
      cursor: pointer;
      transition: background 0.1s ease;
    }

    /* .selected only, never :hover — _selectedIndex is the one source of the
       highlight, and real pointer movement moves it (_selectFromPointer). */
    .result.selected {
      background: var(--pico-primary-focus, rgba(99, 102, 241, 0.15));
    }

    .result-header {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.5rem;
    }

    .result-title {
      font-weight: 500;
      color: var(--pico-color, #333);
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .when-select {
      max-width: 9rem;
      padding: 0.25rem 0.5rem;
      border: 1px solid var(--pico-muted-border-color, #ccc);
      border-radius: 4px;
      background: var(--pico-background-color, #fff);
      font-size: 0.75rem;
      color: var(--pico-color, #333);
      cursor: pointer;
    }
    .when-custom {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 0.75rem;
      padding: 0.5rem 0.75rem;
      border-bottom: 1px solid var(--pico-muted-border-color, #eee);
      font-size: 0.8rem;
      color: var(--pico-muted-color, #666);
    }
    .when-custom input {
      margin: 0 0 0 0.25rem;
      padding: 0.125rem 0.375rem;
      width: auto;
      height: auto;
      font-size: 0.8rem;
    }
    .result-date {
      flex-shrink: 0;
      margin-inline-start: auto;
      color: var(--pico-muted-color, #666);
      font-size: 0.75rem;
      white-space: nowrap;
    }
    .result-type {
      flex-shrink: 0;
      padding: 0.0625rem 0.375rem;
      border: 1px solid var(--pico-muted-border-color, #ccc);
      border-radius: 4px;
      color: var(--pico-muted-color, #666);
      font-size: 0.6875rem;
      text-transform: uppercase;
      letter-spacing: 0.03em;
    }

    .result-path {
      font-size: 0.8rem;
      color: var(--pico-muted-color, #666);
      margin-top: 0.25rem;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .result-snippet {
      font-size: 0.85rem;
      color: var(--pico-muted-color, #666);
      margin-top: 0.35rem;
      line-height: 1.4;
      display: -webkit-box;
      -webkit-line-clamp: 2;
      -webkit-box-orient: vertical;
      overflow: hidden;
    }

    /* Pagefind highlight styling */
    .result-snippet mark {
      background: var(--pico-mark-background-color, #ff0);
      color: var(--pico-mark-color, inherit);
      padding: 0 0.1em;
      border-radius: 2px;
    }

    .result-tags {
      display: flex;
      flex-wrap: wrap;
      gap: 0.25rem;
      margin-top: 0.35rem;
    }

    .tag {
      padding: 0.1rem 0.4rem;
      border-radius: 4px;
      background: var(--pico-muted-border-color, #d1d5db);
      color: var(--pico-color, #333);
      font-size: 0.7rem;
    }

    .content-match .result-snippet {
      border-left: 2px solid var(--pico-primary, #0d6efd);
      padding-left: 0.5rem;
    }

    /* Empty states */
    .no-results,
    .hint,
    .error {
      padding: 1.5rem;
      text-align: center;
      color: var(--pico-muted-color, #666);
    }

    .hint p {
      margin: 0 0 0.5rem 0;
    }

    .hint p:last-child {
      margin-bottom: 0;
    }

    .hint-facets {
      font-size: 0.8rem;
      opacity: 0.8;
    }

    .hint-facets code {
      padding: 0.1rem 0.3rem;
      border-radius: 3px;
      background: var(--pico-code-background-color, #f5f5f5);
      color: var(--pico-code-color, #333);
      font-size: 0.75rem;
    }

    .error {
      color: var(--pico-del-color, #dc3545);
    }

    /* Footer */
    .search-footer {
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 0.5rem 0.75rem;
      border-top: 1px solid var(--pico-muted-border-color, #eee);
      font-size: 0.75rem;
      color: var(--pico-muted-color, #999);
    }

    .media-browser-button.mbr-icon-btn {
      height: 30px;
      margin-inline-start: -0.375rem;
      padding-inline: 0.5rem;
      gap: 0.375rem;
      font-size: 0.75rem;
    }

    .footer-hint {
      display: flex;
      align-items: center;
      gap: 0.875rem;
      white-space: nowrap;
    }

    .footer-hint kbd + kbd {
      margin-inline-start: 0.125rem;
    }

    .footer-hint kbd:last-of-type {
      margin-inline-end: 0.25rem;
    }

    @media (max-width: 600px) {
      .footer-hint {
        display: none;
      }
      /* 16px stops iOS zooming the page when a date field takes focus. */
      .when-custom input {
        font-size: 16px;
      }
    }

    /* On a touch screen with no keyboard the shortcut hints only take space.
       Browse Media stays: it is a button, only its "=" key cap goes. */
    @media (hover: none) and (pointer: coarse) {
      .footer-hint,
      .media-browser-button kbd {
        display: none;
      }
    }


    /* Media Browser Popup */
    .media-browser-backdrop {
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.7);
      display: flex;
      align-items: center;
      justify-content: center;
      z-index: 1100;
      padding: 1rem;
      animation: fadeIn 0.2s ease;
    }

    @keyframes fadeIn {
      from { opacity: 0; }
      to { opacity: 1; }
    }

    .media-browser-popup {
      width: 90vw;
      max-width: 90vw;
      height: 90vh;
      height: 90dvh;
      max-height: 90vh;
      max-height: 90dvh;
      background: var(--pico-background-color, #fff);
      border-radius: 12px;
      box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 0.4);
      display: flex;
      flex-direction: column;
      overflow: hidden;
      animation: slideUp 0.25s ease;
    }

    @keyframes slideUp {
      from { opacity: 0; transform: translateY(20px); }
      to { opacity: 1; transform: translateY(0); }
    }

    .media-browser-header {
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 0.75rem 1rem;
      border-bottom: 1px solid var(--pico-muted-border-color, #eee);
      flex-shrink: 0;
    }

    .media-browser-header h2 {
      margin: 0;
      font-size: 1.1rem;
      font-weight: 600;
      color: var(--pico-color, #333);
    }


    .media-browser-content {
      flex: 1;
      overflow: hidden;
    }

    .media-browser-content mbr-media-browser {
      height: 100%;
    }

    /* Responsive adjustments for media browser */
    @media (max-width: 768px) {
      .media-browser-popup {
        max-width: 100%;
        height: 100vh;
        height: 100dvh;
        max-height: 100vh;
        max-height: 100dvh;
        padding-bottom: env(safe-area-inset-bottom, 0px);
        box-sizing: border-box;
        border-radius: 0;
      }

      .media-browser-backdrop {
        padding: 0;
      }
    }
  `];
}

declare global {
  interface HTMLElementTagNameMap {
    'mbr-search': MbrSearchElement
  }
}
