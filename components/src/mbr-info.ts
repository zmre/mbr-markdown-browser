import { LitElement, html, css, nothing, type TemplateResult } from 'lit';
import { customElement, state } from 'lit/decorators.js';
import {
  getCanonicalPath,
  getGraphDepth,
  getTagSources,
  resolveUrl,
  subscribeSiteNav,
  type TagSourceConfig,
} from './shared.js';
import {
  buildRegistry,
  canonicalizeNotePath,
  capitalize,
  nodeTitle,
  DEFAULT_MAX_NODES,
  type PageLinks,
  type RelationTypeConfig,
  type SiteNote,
  type SiteRelationship,
} from './graph/relationship-graph.js';
import { fetchPageLinks } from './graph/links-cache.js';
import { loadGraphChunk } from './graph-chunk.js';
import { safeHref } from './safe-href.js';
import { isOutsideLinkTarget } from './link-kinds.ts';
import { isCardKey } from './contact-meta.js';
import { frontmatterLinksOf, linkedValueParts, type FrontmatterLinks } from './frontmatter-links.ts';
import { arePageShortcutsEnabled, isInputTarget, isMacPlatform, isPresentationPlaying } from './mbr-keys.js';
import type { MbrOverlay } from './overlay.js';
import { panelScrollAmount } from './panel-scroll.js';
import { showToast } from './toast.js';
import {
  copyDocument,
  copyOutcomeMessage,
  copyRoot,
  markdownSourcePath,
  prefetchMarkdownSource,
  type CopyFormat,
} from './copy-content.ts';
import { fileLocationFrom, renderFileLocationButton } from './info-file-location.ts';
import { ICON_BUTTON_CSS } from './controls.ts';
import { ICON_SM, icon, iconArrowLeft, iconArrowRight, iconArrowUpRight, iconChevronRight, iconInfo, iconX } from './icons.ts';

/** The disclosure chevron every info-panel summary starts with. */
const SUMMARY_CHEVRON = icon(iconChevronRight, { size: ICON_SM, className: 'chevron' });

interface Heading {
  level: number;
  id: string;
  text: string;
}

interface Frontmatter {
  [key: string]: unknown;
}

interface PageNavLink {
  url: string;
  title: string;
}

interface ExtendedMeta {
  wordCount: number;
  readingTimeMinutes: number;
  fleschReadingEase: number | null;
  fleschKincaidGrade: number | null;
  filePath: string;
  /** GUI pages only (see `info-file-location.ts`); `null` or absent elsewhere. */
  fileLocation?: unknown;
  modifiedTimestamp: number;
  prevPage?: PageNavLink;
  nextPage?: PageNavLink;
}

declare global {
  interface Window {
    frontmatter?: Frontmatter;
    headings?: Heading[];
    extendedMeta?: ExtendedMeta;
  }
  interface HTMLElementTagNameMap {
    'mbr-info': MbrInfoElement;
  }
}

/**
 * Whether a frontmatter value has nothing to show: absent, blank, or an empty
 * list/map. Such a row would be a label beside nothing — e.g. `relationships`,
 * whose list of maps the frontmatter simplifier leaves empty (the panel shows
 * them in their own section), or `gui_mode: ""` outside the GUI.
 */
export function isEmptyMetadataValue(value: unknown): boolean {
  if (value === null || value === undefined) return true;
  if (typeof value === 'string') return value.trim() === '';
  if (Array.isArray(value)) return value.length === 0;
  if (typeof value === 'object') return Object.keys(value).length === 0;
  return false;
}

/**
 * Whether links.json gives the graph anything to draw: an internal link out, a
 * link in, or a relationship. External links are not graph nodes.
 */
export function hasGraphableLinks(links: PageLinks): boolean {
  return (
    (links.outbound ?? []).some((link) => link.internal) ||
    (links.inbound ?? []).length > 0 ||
    (links.relationships ?? []).length > 0
  );
}

/** Title/description for a note, built from site.json frontmatter. */
interface NoteMeta {
  title: string;
  description?: string;
}

// The lazy mini-graph chunk loader is shared with the person/organization
// charts (graph-chunk.ts); re-exported so existing tests keep their seam.
export { setGraphChunkImporter } from './graph-chunk.js';

/**
 * Info panel component - displays document metadata, table of contents, and links.
 * Self-contained with trigger button and slide-out panel.
 */
/**
 * `<mbr-mini-graph>`'s close event. A literal rather than an import: the graph
 * element lives in the lazy chunk, which the main bundle must not import
 * (mbr-info.test.ts pins it to the chunk's `GRAPH_MODAL_CLOSE_EVENT`).
 */
export const GRAPH_MODAL_CLOSE_EVENT = 'mbr-graph-modal-close';

/** What the info panel drives on `<mbr-mini-graph>` (type-only: the element is in the chunk). */
type ExpandableGraph = HTMLElement & {
  readonly expanded?: boolean;
  openModal?: () => void;
  closeModal?: () => void;
};

/**
 * How long a Ctrl+Shift+G graph may wait for two nodes before it is given up
 * with a message: its neighbours are fetched first, and a note whose links all
 * lead to unknown pages never gets a graph to show.
 */
const STANDALONE_GRAPH_WAIT_MS = 4000;

@customElement('mbr-info')
export class MbrInfoElement extends LitElement implements MbrOverlay {
  @state()
  private _isOpen = false;

  /**
   * True while the full link graph opened by Ctrl+Shift+G with the panel
   * CLOSED is mounted (`.standalone-graph`, outside the panel). With the panel
   * open, Ctrl+Shift+G expands the panel's own graph instead.
   */
  @state()
  private _standaloneGraph = false;

  /** The standalone graph has been rendered but not yet told to expand. */
  private _standalonePending = false;

  private _standaloneTimer: ReturnType<typeof setTimeout> | undefined;

  /** In-flight links.json load, so the panel and Ctrl+Shift+G share it. */
  private _linksPromise: Promise<void> | null = null;

  @state()
  private _frontmatter: Frontmatter = {};

  @state()
  private _headings: Heading[] = [];

  @state()
  private _links: PageLinks | null = null;

  @state()
  private _linksLoading = false;

  /** True when this page has no links.json (link tracking disabled or 404). */
  @state()
  private _linksUnavailable = false;

  /** True once the lazy graph chunk has loaded (element is defined). */
  @state()
  private _graphReady = false;

  @state()
  private _extendedMeta: ExtendedMeta | null = null;

  @state()
  private _relationTypes: RelationTypeConfig[] = [];

  /**
   * Canonical url_path → title/description, from site.json frontmatter.
   * Reactive: site.json can resolve AFTER the panel opened, and the graph
   * section must re-render with the rebuilt lookups when it does.
   */
  @state()
  private _noteMeta = new Map<string, NoteMeta>();

  /**
   * This page's frontmatter links (`site.json` entry `frontmatter_links`):
   * a Metadata value that is a link renders as one.
   */
  @state()
  private _frontmatterLinks: FrontmatterLinks = {};

  private _unsubscribeSiteNav?: () => void;

  /** Injected into <mbr-mini-graph>: whether a path is a known note. */
  private _isKnownNote: (path: string) => boolean = (path) =>
    this._noteMeta.has(canonicalizeNotePath(path));

  /** Injected into <mbr-mini-graph>: hover-card metadata for a note. */
  private _getMeta: (path: string) => NoteMeta | undefined = (path) =>
    this._noteMeta.get(canonicalizeNotePath(path));

  // Keys to skip (internal/technical fields the server adds to the page's
  // frontmatter). `edit_enabled` is no longer sent there; it stays listed for
  // pages rendered by an older server or a custom template.
  private static skipKeys = new Set([
    'markdown_source', 'markdown_source_hash', 'server_mode', 'gui_mode', 'edit_enabled',
  ]);

  // Preferred display order for common keys
  private static preferredOrder = [
    'title', 'description', 'tags', 'keywords', 'date',
    'author', 'category', 'categories', 'draft', 'slug'
  ];

  override connectedCallback() {
    super.connectedCallback();
    document.addEventListener('keydown', this._handleKeydown);

    // Load frontmatter and headings from window
    this._frontmatter = window.frontmatter || {};
    this._headings = window.headings || [];
    this._extendedMeta = window.extendedMeta || null;

    // Pull relationship type labels and per-note metadata from site.json
    // (already loaded globally). The note-meta map backs the mini graph's
    // known-note gate and hover cards.
    this._unsubscribeSiteNav = subscribeSiteNav((state) => {
      const types = state.data?.relationship_types;
      if (Array.isArray(types)) {
        this._relationTypes = types as RelationTypeConfig[];
      }
      const files = state.data?.markdown_files;
      if (Array.isArray(files)) {
        const map = new Map<string, NoteMeta>();
        const here = canonicalizeNotePath(getCanonicalPath());
        this._frontmatterLinks = frontmatterLinksOf(
          (files as SiteNote[]).find(
            (file) => typeof file?.url_path === 'string' && canonicalizeNotePath(file.url_path) === here,
          ),
        );
        for (const file of files as SiteNote[]) {
          if (!file || typeof file.url_path !== 'string') continue;
          const fm = file.frontmatter ?? {};
          const description = fm['description'];
          map.set(canonicalizeNotePath(file.url_path), {
            title: nodeTitle(fm, file.url_path),
            description: typeof description === 'string' ? description : undefined,
          });
        }
        this._noteMeta = map;
        // Rebuild the injected lookups as NEW closures. `<mbr-mini-graph>`
        // restarts its BFS only when the `isKnownNote` property identity
        // changes; without this a site.json that resolves after the panel
        // opened would leave the graph permanently empty (every neighbor is
        // rejected as "unknown") until the panel is closed and reopened.
        this._isKnownNote = (path) => map.has(canonicalizeNotePath(path));
        this._getMeta = (path) => map.get(canonicalizeNotePath(path));
      }
    });
  }

  override disconnectedCallback() {
    super.disconnectedCallback();
    document.removeEventListener('keydown', this._handleKeydown);
    this._unsubscribeSiteNav?.();
    clearTimeout(this._standaloneTimer);
  }

  private _handleKeydown = (e: KeyboardEvent) => {
    // Ctrl+g to toggle, Ctrl+Shift+g for the full link graph. Deliberately NOT
    // Cmd+g: that is Find Next everywhere — `<mbr-find-bar>`'s Edit-menu
    // accelerator in GUI mode, and the real browser's find-next in server
    // mode. Same guard `mbr-keys.ts` uses. Not while a slide deck plays: the
    // panel would open behind it. `toLowerCase`: with Shift held, `key` is `G`.
    if (
      e.ctrlKey &&
      !e.metaKey &&
      !e.altKey &&
      e.key.toLowerCase() === 'g' &&
      !isPresentationPlaying() &&
      arePageShortcutsEnabled()
    ) {
      e.preventDefault();
      if (e.shiftKey) {
        void this.openGraph();
      } else {
        this._toggle();
      }
      return;
    }
    // Escape to close (an expanded graph claims its own Escape first, in the
    // capture phase, so this only runs once the graph is closed).
    if (e.key === 'Escape' && this._isOpen) {
      e.preventDefault();
      this._close();
      return;
    }
    // While the panel is open it owns the scroll keys (mbr-keys stands down:
    // the panel counts in isModalOpen), so j/k and Ctrl+d/u move the panel, not
    // the darkened page behind it.
    if (this._isOpen && !this._panelGraph()?.expanded && !isInputTarget(e)) {
      const pane = this.shadowRoot?.querySelector<HTMLElement>('.info-panel');
      if (!pane) return;
      const amount = panelScrollAmount(e, pane.clientHeight, isMacPlatform());
      if (amount !== null) {
        e.preventDefault();
        pane.scrollBy({ top: amount, behavior: 'smooth' });
      }
    }
  };

  /** True while the panel, or the full graph Ctrl+Shift+G opened without it, is showing. */
  get isOpen(): boolean {
    return this._isOpen || this._standaloneGraphShowing();
  }

  /** Close the panel and any full graph opened without it. */
  close(): void {
    this._close();
    this._closeStandaloneGraph();
  }

  /** The graph inside the open panel, if rendered and upgraded. */
  private _panelGraph(): ExpandableGraph | null {
    return this.shadowRoot?.querySelector<ExpandableGraph>('.info-panel mbr-mini-graph') ?? null;
  }

  private _standaloneGraphEl(): ExpandableGraph | null {
    return this.shadowRoot?.querySelector<ExpandableGraph>('mbr-mini-graph.standalone-graph') ?? null;
  }

  /**
   * The standalone graph counts as open only once its dialog is on screen: a
   * graph still waiting for its nodes is invisible, and an invisible "open"
   * overlay would silence every bare-letter shortcut on the page.
   */
  private _standaloneGraphShowing(): boolean {
    const graph = this._standaloneGraphEl();
    return graph?.expanded === true && !!graph.shadowRoot?.querySelector('dialog.graph-modal');
  }

  private _closeStandaloneGraph(): void {
    clearTimeout(this._standaloneTimer);
    this._standalonePending = false;
    this._standaloneGraphEl()?.closeModal?.();
    this._standaloneGraph = false;
  }

  /**
   * Open the full (expanded) link graph — Ctrl+Shift+G. With the panel open
   * this expands the panel's own graph; otherwise a graph is mounted just for
   * the dialog and dropped when it closes. Says why when there is nothing to
   * graph (link tracking off, no links, chunk failed to load).
   */
  async openGraph(): Promise<void> {
    const inPanel = this._isOpen ? this._panelGraph() : null;
    if (inPanel?.openModal) {
      inPanel.openModal();
      return;
    }
    if (this._standaloneGraph) return;

    await this._ensureLinks();
    const links = this._links;
    if (!links) {
      showToast('No link graph here: link tracking is off');
      return;
    }
    if (!this._graphReady) {
      this._graphReady = await loadGraphChunk();
    }
    if (!this._graphReady) {
      showToast('The link graph could not be loaded');
      return;
    }
    if (!hasGraphableLinks(links)) {
      showToast('This note has no links to graph');
      return;
    }
    // The panel may have opened while links loaded: use its graph then.
    const lateInPanel = this._isOpen ? this._panelGraph() : null;
    if (lateInPanel?.openModal) {
      lateInPanel.openModal();
      return;
    }
    this._standalonePending = true;
    this._standaloneGraph = true;
    clearTimeout(this._standaloneTimer);
    this._standaloneTimer = setTimeout(() => {
      if (this._standaloneGraph && !this._standaloneGraphShowing()) {
        this._closeStandaloneGraph();
        showToast('No linked notes to graph');
      }
    }, STANDALONE_GRAPH_WAIT_MS);
  }

  override updated(): void {
    // Expand the standalone graph as soon as it exists — before its first
    // render, so its mini canvas is never drawn.
    if (this._standalonePending) {
      const graph = this._standaloneGraphEl();
      if (graph?.openModal) {
        this._standalonePending = false;
        graph.openModal();
      }
    }
  }

  private _toggle() {
    if (this._isOpen) {
      this._close();
    } else {
      this._open();
    }
  }

  /**
   * Opens the panel. Public so in-page controls (the contact card's
   * "Linked from N notes" chip) can reach it without synthesizing Ctrl+G.
   */
  open(): void {
    this._open();
  }

  private _open() {
    this._isOpen = true;
    // Load links data when panel opens (if not already loaded)
    void this._ensureLinks();
  }

  /** Load links.json (and the graph chunk) once; concurrent callers share the load. */
  private _ensureLinks(): Promise<void> {
    if (this._links || this._linksUnavailable) return Promise.resolve();
    if (!this._linksPromise) {
      this._linksPromise = this._loadLinks().finally(() => {
        this._linksPromise = null;
      });
    }
    return this._linksPromise;
  }

  private _close() {
    this._isOpen = false;
  }

  private async _loadLinks() {
    this._linksLoading = true;

    // The shared cache canonicalizes the path, de-duplicates concurrent
    // callers, and handles base paths for static builds. A null result means
    // this page has no links.json (e.g. link tracking disabled): the links/
    // relationships/graph sections all stay hidden.
    const links = await fetchPageLinks(getCanonicalPath());
    this._links = links;
    this._linksUnavailable = links === null;
    this._linksLoading = false;

    // With links present, pull in the lazy mini-graph chunk (once per page).
    if (links !== null) {
      const ready = await loadGraphChunk();
      this._graphReady = ready;
    }
  }

  private _getOrderedKeys(): string[] {
    const type = this._frontmatter['type'];
    const allKeys = Object.keys(this._frontmatter)
      .filter(k => !MbrInfoElement.skipKeys.has(k) && !isCardKey(type, k))
      .filter(k => !isEmptyMetadataValue(this._frontmatter[k]));

    return [
      ...MbrInfoElement.preferredOrder.filter(k => allKeys.includes(k)),
      ...allKeys.filter(k => !MbrInfoElement.preferredOrder.includes(k))
    ];
  }

  private _formatKey(key: string, tagSource?: TagSourceConfig): string {
    // Use configured label if this is a tag field
    if (tagSource) {
      return tagSource.label;
    }
    // Default: title-case the field name
    return key.charAt(0).toUpperCase() + key.slice(1).replace(/_/g, ' ');
  }

  private _formatValue(value: unknown): string {
    if (Array.isArray(value)) {
      return value.join(', ');
    } else if (typeof value === 'object' && value !== null) {
      return JSON.stringify(value);
    } else {
      return String(value);
    }
  }

  // ========================================
  // Tag Linking Helpers
  // ========================================

  /**
   * Normalize a tag value for URL construction.
   * Converts to lowercase and replaces spaces with underscores.
   */
  private _normalizeTagValue(value: string): string {
    return value.toLowerCase().replace(/\s+/g, '_');
  }

  /**
   * Find a matching TagSource config for a frontmatter field.
   * Matches field names case-insensitively.
   */
  private _getTagSourceForField(field: string): TagSourceConfig | undefined {
    const lowerField = field.toLowerCase();
    return getTagSources().find(ts => ts.field.toLowerCase() === lowerField);
  }

  /**
   * Build a URL for a tag value using the tag source's URL pattern.
   * E.g., for urlSource="tags" and value="Rust", returns "/tags/rust/"
   */
  private _buildTagUrl(tagSource: TagSourceConfig, value: string): string {
    const normalized = this._normalizeTagValue(value);
    return resolveUrl(`/${tagSource.urlSource}/${normalized}/`);
  }

  /**
   * Render a tag value as a clickable link.
   */
  private _renderTagLink(tagSource: TagSourceConfig, value: string): TemplateResult {
    const url = this._buildTagUrl(tagSource, value);
    return html`<a href="${url}" class="tag-link" @click=${() => this._close()}>${value}</a>`;
  }

  /**
   * Render a metadata value, using links for tag fields.
   */
  private _renderValue(key: string, value: unknown): TemplateResult | string {
    // A value that is a frontmatter link (`customer: "[[Customer X]]"`).
    const parts = linkedValueParts(value, this._frontmatterLinks, key);
    if (parts) {
      return html`${parts.map((part, i) => html`${i > 0 ? ', ' : ''}${part.url
        ? html`<a href="${safeHref(resolveUrl(part.url))}" class="frontmatter-link" @click=${() => this._close()}>${part.text}</a>`
        : part.text}`)}`;
    }

    const tagSource = this._getTagSourceForField(key);

    // If not a tag field, use simple formatting
    if (!tagSource) {
      return this._formatValue(value);
    }

    // Handle arrays of tags
    if (Array.isArray(value)) {
      const links = value.map((v, i) => {
        const str = String(v);
        const link = this._renderTagLink(tagSource, str);
        return i < value.length - 1 ? html`${link}, ` : link;
      });
      return html`${links}`;
    }

    // Handle single tag value
    return this._renderTagLink(tagSource, String(value));
  }

  // ========================================
  // Extended Metadata Helpers
  // ========================================

  /**
   * Format a UNIX timestamp to a readable date string.
   */
  private _formatModifiedDate(timestamp: number): string {
    if (!timestamp) return '';
    const date = new Date(timestamp * 1000);
    return date.toLocaleDateString(undefined, {
      year: 'numeric',
      month: 'short',
      day: 'numeric',
    });
  }

  /**
   * Format reading time in a human-friendly way.
   */
  private _formatReadingTime(minutes: number): string {
    if (minutes < 1) return '< 1 min read';
    if (minutes === 1) return '1 min read';
    return `${minutes} min read`;
  }

  // ========================================
  // Render Methods
  // ========================================

  private _renderTrigger(): TemplateResult {
    return html`
      <button
        class="info-trigger mbr-icon-btn"
        @click=${() => this._open()}
        aria-label="Open info panel"
        aria-expanded=${this._isOpen ? 'true' : 'false'}
        title=${isMacPlatform() ? 'Info (⌘G)' : 'Info (Ctrl+G)'}
      >
        ${icon(iconInfo)}
      </button>
    `;
  }

  private _renderMetadataSection(): TemplateResult | typeof nothing {
    const keys = this._getOrderedKeys();

    if (keys.length === 0) {
      return nothing;
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}<strong>Metadata</strong></summary>
        <div class="info-content">
          <table class="metadata-table striped">
            <tbody>
              ${keys.map(key => {
      const value = this._frontmatter[key];
      if (value === null || value === undefined || value === '') {
        return nothing;
      }
      const tagSource = this._getTagSourceForField(key);
      return html`
                  <tr>
                    <th scope="row">${this._formatKey(key, tagSource)}</th>
                    <td>${this._renderValue(key, value)}</td>
                  </tr>
                `;
    })}
            </tbody>
          </table>
        </div>
      </details>
    `;
  }

  /**
   * Human-readable band label for a Flesch Reading Ease score.
   * Thresholds follow the widely-cited Flesch interpretation table:
   * 90+ Very Easy, 80+ Easy, 70+ Fairly Easy, 60+ Standard,
   * 50+ Fairly Difficult, 30+ Difficult, otherwise Very Difficult.
   */
  private _fleschBand(score: number): string {
    if (score >= 90) return 'Very Easy';
    if (score >= 80) return 'Easy';
    if (score >= 70) return 'Fairly Easy';
    if (score >= 60) return 'Standard';
    if (score >= 50) return 'Fairly Difficult';
    if (score >= 30) return 'Difficult';
    return 'Very Difficult';
  }

  private _renderDocumentInfoSection(): TemplateResult | typeof nothing {
    const meta = this._extendedMeta;
    if (!meta || (!meta.wordCount && !meta.modifiedTimestamp && !meta.filePath)) {
      return nothing;
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}<strong>Document Info</strong></summary>
        <div class="info-content">
          <table class="metadata-table striped">
            <tbody>
              ${meta.wordCount > 0 ? html`
                <tr>
                  <th scope="row">Words</th>
                  <td>${meta.wordCount.toLocaleString()}</td>
                </tr>
              ` : nothing}
              ${meta.readingTimeMinutes > 0 ? html`
                <tr>
                  <th scope="row">Reading Time</th>
                  <td>${this._formatReadingTime(meta.readingTimeMinutes)}</td>
                </tr>
              ` : nothing}
              ${meta.fleschReadingEase != null ? html`
                <tr>
                  <th scope="row" title="Flesch Reading Ease (0–100, higher = easier)">
                    Reading Ease
                  </th>
                  <td>
                    ${Math.round(meta.fleschReadingEase)} —
                    ${this._fleschBand(meta.fleschReadingEase)}
                  </td>
                </tr>
              ` : nothing}
              ${meta.fleschKincaidGrade != null ? html`
                <tr>
                  <th scope="row" title="Flesch-Kincaid Grade Level (US school grade)">
                    Grade Level
                  </th>
                  <td>Grade ${meta.fleschKincaidGrade.toFixed(1)}</td>
                </tr>
              ` : nothing}
              ${meta.modifiedTimestamp > 0 ? html`
                <tr>
                  <th scope="row">Modified</th>
                  <td>${this._formatModifiedDate(meta.modifiedTimestamp)}</td>
                </tr>
              ` : nothing}
              ${meta.filePath ? html`
                <tr>
                  <th scope="row">
                    <span class="file-label">File${renderFileLocationButton(
                      fileLocationFrom(meta.fileLocation),
                      meta.filePath,
                      { report: (message) => showToast(message) },
                    )}</span>
                  </th>
                  <td><code class="file-path">${meta.filePath}</code></td>
                </tr>
              ` : nothing}
            </tbody>
          </table>
        </div>
      </details>
    `;
  }

  private _renderTocSection(): TemplateResult | typeof nothing {
    if (this._headings.length === 0) {
      return nothing;
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}<strong>Table of Contents</strong></summary>
        <nav class="toc-nav">
          <ul class="toc-list">
            ${this._headings.map(heading => html`
              <li class="toc-item toc-level-${heading.level}">
                <a href="#${heading.id}" @click=${() => this._close()}>${heading.text}</a>
              </li>
            `)}
          </ul>
        </nav>
      </details>
    `;
  }

  // ========================================
  // Relationships
  // ========================================

  /**
   * Returns the plural display label for a predicate, using the relation-type
   * registry from site.json when available and falling back to a simple
   * title-cased pluralization otherwise.
   */
  private _predicateLabel(predicate: string): string {
    return (
      buildRegistry(this._relationTypes).get(predicate)?.label_plural ??
      `${capitalize(predicate)}s`
    );
  }

  /** Formats an edge's attributes as "key value" pairs (e.g. "married 1925"). */
  private _formatEdgeAttributes(attributes: Record<string, unknown>): string {
    return Object.entries(attributes)
      .map(([key, value]) => `${key.replace(/_/g, ' ')} ${this._formatValue(value)}`)
      .join(' · ');
  }

  /** Renders a single neighbor row (linked when resolved). */
  private _renderRelationshipRow(rel: SiteRelationship): TemplateResult {
    const attrs = this._formatEdgeAttributes(rel.attributes ?? {});
    const neighbor = rel.resolved && rel.neighbor
      ? html`<a
          href="${resolveUrl(rel.neighbor)}"
          class="link-url"
          @click=${() => this._close()}
          >${rel.neighbor_title}</a
        >`
      : html`<span class="rel-unresolved" title="Unresolved">${rel.neighbor_title}</span>`;

    return html`
      <li class="link-item">
        ${neighbor}
        ${attrs ? html`<span class="rel-attrs">${attrs}</span>` : nothing}
      </li>
    `;
  }

  private _renderRelationshipsSection(): TemplateResult | typeof nothing {
    if (this._linksLoading) {
      return nothing;
    }

    const relationships = this._links?.relationships || [];
    if (relationships.length === 0) {
      return nothing;
    }

    // Group edges by viewpoint predicate, preserving registry order first.
    const groups = new Map<string, SiteRelationship[]>();
    for (const rel of relationships) {
      const key = rel.predicate;
      const bucket = groups.get(key);
      if (bucket) {
        bucket.push(rel);
      } else {
        groups.set(key, [rel]);
      }
    }

    // Order groups by the registry's relation-type order, then any extras.
    const orderedKeys: string[] = [];
    for (const t of this._relationTypes) {
      if (groups.has(t.name)) orderedKeys.push(t.name);
    }
    for (const key of groups.keys()) {
      if (!orderedKeys.includes(key)) orderedKeys.push(key);
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}
          <strong>Relationships</strong>
          <span class="link-count">(${relationships.length})</span>
        </summary>
        <div class="info-content">
          ${orderedKeys.map((key) => {
            const edges = groups.get(key) || [];
            return html`
              <div class="link-group">
                <h4 class="link-group-title">${this._predicateLabel(key)} (${edges.length})</h4>
                <ul class="links-list">
                  ${edges.map((rel) => this._renderRelationshipRow(rel))}
                </ul>
              </div>
            `;
          })}
        </div>
      </details>
    `;
  }

  private _renderLinksOutSection(): TemplateResult | typeof nothing {
    if (this._linksLoading) {
      return html`
        <details class="info-section" open>
          <summary>${SUMMARY_CHEVRON}<strong>Links Out</strong></summary>
          <div class="info-content">
            <p class="loading-text">Loading...</p>
          </div>
        </details>
      `;
    }

    const outbound = this._links?.outbound || [];
    const internalLinks = outbound.filter(l => l.internal);
    const externalLinks = outbound.filter(l => !l.internal);

    if (outbound.length === 0) {
      return nothing;
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}<strong>Links Out</strong> <span class="link-count">(${outbound.length})</span></summary>
        <div class="info-content">
          ${internalLinks.length > 0 ? html`
            <div class="link-group">
              <h4 class="link-group-title">Internal (${internalLinks.length})</h4>
              <ul class="links-list">
                ${internalLinks.map(link => html`
                  <li class="link-item">
                    <a href="${safeHref(resolveUrl(`${link.to}${link.anchor || ''}`))}" class="link-url" @click=${() => this._close()}>
                      ${link.text || link.to}
                    </a>
                    ${link.anchor ? html`<span class="link-anchor">${link.anchor}</span>` : nothing}
                  </li>
                `)}
              </ul>
            </div>
          ` : nothing}
          ${externalLinks.length > 0 ? html`
            <div class="link-group">
              <h4 class="link-group-title">External (${externalLinks.length})</h4>
              <ul class="links-list">
                ${externalLinks.map(link => html`
                  <li class="link-item">
                    ${isOutsideLinkTarget(link.to) ? html`
                      <a href="${safeHref(resolveUrl(link.to))}" class="link-url external" @click=${() => this._close()}>
                        ${link.text || link.to}
                      </a>
                    ` : html`
                      <a href="${safeHref(link.to)}" class="link-url external" target="_blank" rel="noopener">
                        ${link.text || link.to}
                        <span class="external-icon" role="img" aria-label="Opens in new tab">${icon(iconArrowUpRight, { size: 14 })}</span>
                      </a>
                    `}
                  </li>
                `)}
              </ul>
            </div>
          ` : nothing}
        </div>
      </details>
    `;
  }

  private _renderLinksInSection(): TemplateResult | typeof nothing {
    if (this._linksLoading) {
      return html`
        <details class="info-section" open>
          <summary>${SUMMARY_CHEVRON}<strong>Links In</strong></summary>
          <div class="info-content">
            <p class="loading-text">Loading...</p>
          </div>
        </details>
      `;
    }

    const inbound = this._links?.inbound || [];

    if (inbound.length === 0) {
      return nothing;
    }

    return html`
      <details class="info-section" open>
        <summary>${SUMMARY_CHEVRON}<strong>Links In</strong> <span class="link-count">(${inbound.length})</span></summary>
        <div class="info-content">
          <ul class="links-list">
            ${inbound.map(link => html`
              <li class="link-item">
                <a href="${safeHref(resolveUrl(`${link.from}`))}" class="link-url" @click=${() => this._close()}>
                  <span class="link-source">${link.from}</span>
                </a>
                ${link.text ? html`<span class="link-text">"${link.text}"</span>` : nothing}
                ${link.anchor ? html`<span class="link-anchor">${link.anchor}</span>` : nothing}
              </li>
            `)}
          </ul>
        </div>
      </details>
    `;
  }

  private _renderPageNavSection(): TemplateResult | typeof nothing {
    const meta = this._extendedMeta;
    if (!meta || (!meta.prevPage && !meta.nextPage)) {
      return nothing;
    }

    return html`
      <div class="page-nav">
        ${meta.prevPage
          ? html`
            <a href="${meta.prevPage.url}" class="nav-prev" @click=${() => this._close()}>
              <span class="nav-arrow">${icon(iconArrowLeft, { size: ICON_SM })}</span>
              <span class="nav-label">Previous</span>
              <span class="nav-title">${meta.prevPage.title}</span>
            </a>
          `
          : html`<div class="nav-spacer"></div>`}
        ${meta.nextPage
          ? html`
            <a href="${meta.nextPage.url}" class="nav-next" @click=${() => this._close()}>
              <span class="nav-label">Next</span>
              <span class="nav-title">${meta.nextPage.title}</span>
              <span class="nav-arrow">${icon(iconArrowRight, { size: ICON_SM })}</span>
            </a>
          `
          : html`<div class="nav-spacer"></div>`}
      </div>
    `;
  }

  /**
   * The mini link-graph, first in the panel. Rendered only when this page has
   * a links.json AND the lazy graph chunk loaded; the element itself renders
   * nothing when the graph has fewer than two nodes. All services are injected
   * as properties so the chunk stays free of stateful main-bundle imports.
   */
  private _renderGraphSection(): TemplateResult | typeof nothing {
    if (!this._links || !this._graphReady) {
      return nothing;
    }
    return this._renderGraph('');
  }

  /**
   * The full graph Ctrl+Shift+G opens with the panel closed: the same element,
   * mounted only for its dialog (top layer, so the zero-size host never shows)
   * and dropped when the dialog closes.
   */
  private _renderStandaloneGraph(): TemplateResult | typeof nothing {
    if (!this._standaloneGraph || !this._links || !this._graphReady) {
      return nothing;
    }
    return this._renderGraph('standalone-graph', () => {
      clearTimeout(this._standaloneTimer);
      this._standalonePending = false;
      this._standaloneGraph = false;
    });
  }

  private _renderGraph(className: string, onClose?: () => void): TemplateResult {
    return html`
      <mbr-mini-graph
        class=${className}
        @mbr-graph-modal-close=${onClose}
        .focusPath=${getCanonicalPath()}
        .depth=${getGraphDepth()}
        .maxNodes=${DEFAULT_MAX_NODES}
        .fetchLinks=${fetchPageLinks}
        .isKnownNote=${this._isKnownNote}
        .getMeta=${this._getMeta}
        .resolveHref=${resolveUrl}
      ></mbr-mini-graph>
    `;
  }

  /**
   * "Copy page: Markdown · Rich" between Metadata and Document Info — the
   * whole note as its markdown source (frontmatter dropped) or as rich text
   * (`copy-content.ts`). "Markdown" reads "Text" where the page cannot read
   * its source (static builds, editing off). Absent on a page with no note body.
   */
  private _renderCopyPage(): TemplateResult | typeof nothing {
    if (copyRoot() === null) return nothing;
    const hasSource = markdownSourcePath() !== null;
    // Warm the shared source cache, so the click can write synchronously.
    if (hasSource) prefetchMarkdownSource();
    const copy = async (format: CopyFormat): Promise<void> => {
      showToast(copyOutcomeMessage(await copyDocument(format), 'page'));
    };
    return html`
      <div class="info-section copy-page" role="group" aria-label="Copy page">
        <strong>Copy page</strong>
        <span class="copy-page-buttons">
          <button
            class="mbr-icon-btn sm labeled copy-page-markdown"
            data-kind=${hasSource ? 'markdown' : 'text'}
            @click=${() => void copy('markdown')}
            title=${hasSource ? 'Copy the whole note as markdown (without its frontmatter)' : 'Copy the whole note as plain text'}
          >${hasSource ? 'Markdown' : 'Text'}</button>
          <button class="mbr-icon-btn sm labeled copy-page-rich" @click=${() => void copy('rich')} title="Copy the whole note with its formatting">Rich</button>
        </span>
      </div>
    `;
  }

  private _renderPanel(): TemplateResult {
    return html`
      <div class="info-panel-backdrop" @click=${() => this._close()}></div>
      <aside class="info-panel" aria-label="Document information">
        <div class="info-panel-content">
          <button class="info-panel-close mbr-icon-btn" @click=${() => this._close()} aria-label="Close info panel" title="Close (Esc)">
            ${icon(iconX)}
          </button>

          <h2>Info</h2>

          ${this._renderGraphSection()}
          ${this._renderMetadataSection()}
          ${this._renderCopyPage()}
          ${this._renderDocumentInfoSection()}
          ${this._renderRelationshipsSection()}
          ${this._renderTocSection()}
          ${this._renderLinksOutSection()}
          ${this._renderLinksInSection()}
          ${this._renderPageNavSection()}
        </div>
      </aside>
    `;
  }

  override render() {
    return html`
      ${this._renderTrigger()}
      ${this._isOpen ? this._renderPanel() : nothing}
      ${this._renderStandaloneGraph()}
    `;
  }

  // ========================================
  // Styles
  // ========================================

  static override styles = [ICON_BUTTON_CSS, css`
    /* Holds only a top-layer dialog: no box of its own in the header. */
    .standalone-graph {
      position: absolute;
      width: 0;
      height: 0;
      overflow: hidden;
    }

    :host {
      display: contents;
    }

    /* Backdrop overlay */
    .info-panel-backdrop {
      position: fixed;
      top: 0;
      left: 0;
      width: 100vw;
      height: 100vh;
      height: 100dvh;
      background-color: rgba(0, 0, 0, 0.5);
      z-index: 1000;
      animation: fadeIn 0.2s ease;
    }

    @keyframes fadeIn {
      from { opacity: 0; }
      to { opacity: 1; }
    }

    /* Info panel drawer */
    .info-panel {
      position: fixed;
      top: 0;
      right: 0;
      height: 100vh;
      height: 100dvh;
      width: 100%;
      max-width: 500px;
      padding-top: env(safe-area-inset-top, 0px);
      padding-bottom: env(safe-area-inset-bottom, 0px);
      box-sizing: border-box;
      background-color: var(--pico-background-color, #fff);
      border-left: 1px solid var(--pico-muted-border-color, #e0e0e0);
      box-shadow: -4px 0 12px rgba(0, 0, 0, 0.2);
      overflow-y: auto;
      z-index: 1001;
      animation: slideIn 0.25s ease;
    }

    @keyframes slideIn {
      from { transform: translateX(100%); }
      to { transform: translateX(0); }
    }

    /* Panel content container */
    .info-panel-content {
      padding: 2rem;
      max-width: 100%;
    }

    .info-panel-content h2 {
      margin-top: 0;
      margin-bottom: 1.5rem;
      color: var(--pico-color, #333);
    }

    /* A section box like the others, one row: the label where a summary's
     * would be, the buttons at the end. Two classes, to outrank the
     * .info-section padding declared below. */
    .info-section.copy-page {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.5rem;
      padding: 0.5rem 0.5rem 0.5rem 1rem;
      color: var(--pico-color, #333);
    }

    .copy-page-buttons {
      display: flex;
      gap: 0.25rem;
    }

    .copy-page .mbr-icon-btn {
      width: auto;
      padding: 0 0.5rem;
      font-size: 0.85rem;
    }

    /* The reveal / copy-path button beside the File label (GUI only). */
    .file-label {
      display: inline-flex;
      align-items: center;
      gap: 0.25rem;
    }

    .file-label .mbr-icon-btn {
      margin: -0.25rem 0;
    }

    /* Close button */
    /* Absolute inside the fixed panel, so the panel's safe-area padding does
     * not move it: in the iOS app it sat under the native bar, untappable. */
    .info-panel-close {
      position: absolute;
      top: calc(0.75rem + env(safe-area-inset-top, 0px));
      right: calc(0.75rem + env(safe-area-inset-right, 0px));
    }

    /* Info section styling */
    .info-section {
      margin-bottom: 1.5rem;
      border: 1px solid var(--pico-muted-border-color, #e0e0e0);
      border-radius: 4px;
      padding: 0.5rem;
    }

    .info-section summary {
      display: flex;
      align-items: center;
      gap: 0.375rem;
      list-style: none;
      cursor: pointer;
      padding: 0.5rem;
      user-select: none;
      color: var(--pico-color, #333);
      border-radius: calc(var(--mbr-control-radius, 8px) - 2px);
      transition: background-color 120ms ease;
    }

    .info-section summary::-webkit-details-marker {
      display: none;
    }

    @media (hover: hover) {
      .info-section summary:hover {
        background-color: var(--mbr-control-hover-bg, rgba(127, 127, 127, 0.12));
      }
    }

    .info-section summary:focus-visible {
      outline: none;
      box-shadow: var(--mbr-focus-ring, 0 0 0 2px var(--pico-primary, #0172ad));
    }

    .info-section summary .chevron {
      flex: none;
      color: var(--mbr-icon-color, var(--pico-muted-color, #666));
      transition: transform 150ms ease;
    }

    .info-section[open] > summary .chevron {
      transform: rotate(90deg);
    }

    @media (prefers-reduced-motion: reduce) {
      .info-section summary .chevron {
        transition: none;
      }
    }

    .info-content {
      padding: 1rem;
    }

    .info-content p {
      margin: 0;
      color: var(--pico-muted-color, #666);
    }

    /* Metadata table styling */
    .metadata-table {
      width: 100%;
      margin: 0;
    }

    .metadata-table th {
      text-align: left;
      font-weight: 600;
      color: var(--pico-muted-color, #666);
      white-space: nowrap;
      width: 1%;  /* Shrink to fit content */
      padding-right: 1rem;
      border-bottom: 1px solid var(--pico-muted-border-color);
    }

    .metadata-table td {
      color: var(--pico-color, #333);
      border-bottom: 1px solid var(--pico-muted-border-color);
    }

    /* Tag link styling */
    .tag-link {
      color: var(--pico-primary, #1095c1);
      text-decoration: none;
      transition: color 0.2s ease;
    }

    .tag-link:hover {
      text-decoration: underline;
      color: var(--pico-primary-hover, #0d7a9e);
    }

    /* Extended metadata styling */
    .file-path {
      font-size: 0.85em;
      background-color: var(--pico-code-background-color, #f4f4f4);
      padding: 0.1em 0.3em;
      border-radius: 3px;
      word-break: break-all;
    }

    /* Table of Contents styling */
    .toc-nav {
      padding: 1rem 0;
    }

    .toc-list {
      list-style: none;
      padding-left: 0;
      margin: 0;
    }

    .toc-item {
      margin: 0.25rem 0;
    }

    .toc-item a {
      color: var(--pico-color, #333);
      text-decoration: none;
      display: block;
      padding: 0.25rem 0.5rem;
      border-radius: 4px;
      transition: background-color 0.2s ease, color 0.2s ease;
    }

    .toc-item a:hover {
      background-color: var(--pico-secondary-hover-background, #d3d3d3);
      color: var(--pico-secondary-inverse, #fff);
      text-decoration: none;
    }

    /* Indentation for different heading levels */
    .toc-level-1 {
      padding-left: 0;
      font-weight: 600;
    }

    .toc-level-2 {
      padding-left: 1rem;
    }

    .toc-level-3 {
      padding-left: 2rem;
    }

    .toc-level-4 {
      padding-left: 3rem;
    }

    .toc-level-5 {
      padding-left: 4rem;
    }

    .toc-level-6 {
      padding-left: 5rem;
      font-size: 0.9em;
    }

    /* Links section styling */
    .link-count {
      font-size: 0.85em;
      font-weight: normal;
      color: var(--pico-muted-color, #666);
    }

    .link-group {
      margin-bottom: 1rem;
    }

    .link-group:last-child {
      margin-bottom: 0;
    }

    .link-group-title {
      font-size: 0.85rem;
      font-weight: 600;
      color: var(--pico-muted-color, #666);
      margin: 0 0 0.5rem 0;
      text-transform: uppercase;
      letter-spacing: 0.05em;
    }

    .links-list {
      list-style: none;
      padding-left: 0;
      margin: 0;
    }

    .link-item {
      margin: 0.25rem 0;
      padding: 0.25rem 0;
      border-bottom: 1px solid var(--pico-muted-border-color, #e0e0e0);
    }

    .link-item:last-child {
      border-bottom: none;
    }

    .link-url {
      color: var(--pico-primary, #1095c1);
      text-decoration: none;
      display: inline-block;
      word-break: break-word;
    }

    .link-url:hover {
      text-decoration: underline;
    }

    .link-url.external {
      color: var(--pico-secondary, #5755d9);
    }

    .external-icon {
      display: inline-flex;
      vertical-align: -0.1em;
      margin-left: 0.25rem;
      opacity: 0.7;
    }

    .link-source {
      font-family: var(--pico-font-family-monospace, monospace);
      font-size: 0.9em;
    }

    .link-text {
      display: block;
      font-size: 0.85em;
      color: var(--pico-muted-color, #666);
      font-style: italic;
      margin-top: 0.15rem;
    }

    .link-anchor {
      display: inline-block;
      font-size: 0.8em;
      color: var(--pico-muted-color, #666);
      margin-left: 0.5rem;
      font-family: var(--pico-font-family-monospace, monospace);
    }

    .loading-text {
      color: var(--pico-muted-color, #666);
      font-style: italic;
    }

    /* Relationship edge styling */
    .rel-attrs {
      display: block;
      font-size: 0.8em;
      color: var(--pico-muted-color, #666);
      margin-top: 0.1rem;
    }

    .rel-unresolved {
      color: var(--pico-muted-color, #666);
      font-style: italic;
    }

    /* Page navigation styling */
    .page-nav {
      display: flex;
      justify-content: space-between;
      gap: 1rem;
      margin-top: 1.5rem;
      padding-top: 1.5rem;
      border-top: 1px solid var(--pico-muted-border-color, #e0e0e0);
    }

    .nav-prev,
    .nav-next {
      display: flex;
      flex-direction: column;
      padding: 0.75rem 1rem;
      border-radius: 4px;
      text-decoration: none;
      background-color: var(--pico-secondary-background, #f8f8f8);
      transition: background-color 0.2s ease;
      max-width: 45%;
    }

    .nav-prev {
      align-items: flex-start;
    }

    .nav-next {
      align-items: flex-end;
      text-align: right;
    }

    .nav-prev:hover,
    .nav-next:hover {
      background-color: var(--pico-primary-hover-background, #1095c1);
      color: var(--pico-primary-inverse, #fff);
    }

    .nav-prev:hover .nav-label,
    .nav-prev:hover .nav-title,
    .nav-prev:hover .nav-arrow,
    .nav-next:hover .nav-label,
    .nav-next:hover .nav-title,
    .nav-next:hover .nav-arrow {
      color: var(--pico-primary-inverse, #fff);
    }

    .nav-arrow {
      display: inline-flex;
      color: var(--pico-primary, #1095c1);
    }

    .nav-label {
      font-size: 0.75rem;
      text-transform: uppercase;
      letter-spacing: 0.05em;
      color: var(--pico-muted-color, #666);
    }

    .nav-title {
      font-size: 0.9rem;
      color: var(--pico-color, #333);
      font-weight: 500;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      max-width: 150px;
    }

    .nav-spacer {
      flex: 1;
    }

    /* Responsive design for tablets */
    @media (min-width: 768px) {
      .info-panel {
        max-width: 450px;
        width: 45vw;
        min-width: 320px;
      }
    }

    /* Responsive design for larger screens */
    @media (min-width: 1200px) {
      .info-panel {
        max-width: 550px;
        width: 35vw;
        min-width: 400px;
      }
    }

    /* Responsive design for extra-wide screens */
    @media (min-width: 1800px) {
      .info-panel {
        max-width: 650px;
        width: 30vw;
        min-width: 500px;
      }
    }

    /* Responsive design for mobile */
    @media (max-width: 767px) {
      .info-panel {
        width: 100vw;
        max-width: 100vw;
      }

      .info-panel-content {
        padding: 1.5rem 1rem;
      }
    }
  `];
}
