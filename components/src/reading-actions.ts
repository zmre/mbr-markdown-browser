/**
 * The page's reading actions: scroll by a line, half a page or a page, and
 * jump to the top or bottom. `<mbr-keys>` binds them to `j`/`k`, `Ctrl+d/u`,
 * `Ctrl+f/b`, `g g` and `G`; they are also `window.mbr.scroll*`, so an app
 * that embeds mbr and turns its page shortcuts off
 * (`ServerConfig::page_shortcuts = false`, `__MBR_CONFIG__.pageShortcuts`)
 * can call them for the keys it keeps.
 */

/** One "line" of `j`/`k`, in CSS pixels. */
export const SCROLL_LINE = 40

/** Half the viewport: `Ctrl+d` / `Ctrl+u`. */
export const scrollHalfPageAmount = (): number => window.innerHeight / 2

/** A viewport, less some context: `Ctrl+f` / `Ctrl+b`. */
export const scrollPageAmount = (): number => window.innerHeight - 100

function scrollWindowBy(amount: number): void {
  window.scrollBy({ top: amount, behavior: 'smooth' })
}

/** Scrolls the page `lines` lines (negative: up). */
export function scrollLine(lines = 1): void {
  scrollWindowBy(SCROLL_LINE * lines)
}

/** Scrolls the page `halves` half pages (negative: up). */
export function scrollHalfPage(halves = 1): void {
  scrollWindowBy(scrollHalfPageAmount() * halves)
}

/** Scrolls the page `pages` pages (negative: up). */
export function scrollPage(pages = 1): void {
  scrollWindowBy(scrollPageAmount() * pages)
}

/** Scrolls to the top of the page. */
export function scrollToTop(): void {
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

/** Scrolls to the bottom of the page. */
export function scrollToBottom(): void {
  window.scrollTo({ top: document.body.scrollHeight, behavior: 'smooth' })
}

/** What `window.mbr` offers a host page. */
export interface MbrReadingActions {
  scrollLine(lines?: number): void
  scrollHalfPage(halves?: number): void
  scrollPage(pages?: number): void
  scrollToTop(): void
  scrollToBottom(): void
}

declare global {
  interface Window {
    /** mbr's functions for a host page (see reading-actions.ts). */
    mbr?: Partial<MbrReadingActions>
  }
}

/**
 * Puts the reading actions on `window.mbr`, keeping anything already there.
 * Coerces the count, so a host passing a string or nothing gets 1.
 */
export function installReadingActions(target: Window = window): void {
  const count = (value: unknown): number => {
    const n = Number(value ?? 1)
    return Number.isFinite(n) ? n : 1
  }
  target.mbr = Object.assign(target.mbr ?? {}, {
    scrollLine: (lines?: number) => scrollLine(count(lines)),
    scrollHalfPage: (halves?: number) => scrollHalfPage(count(halves)),
    scrollPage: (pages?: number) => scrollPage(count(pages)),
    scrollToTop,
    scrollToBottom,
  } satisfies MbrReadingActions)
}

installReadingActions()
