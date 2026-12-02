/**
 * The browse sidebar's "Recent" list: one list of notes ordered by how
 * recently each was touched, either viewed on this device or modified
 * anywhere (another device included, as site.json's `modified` reports it).
 *
 * Pure: the element reads and writes `localStorage` itself (the module list
 * allowed to name it is pinned by `edit-token.test.ts`) and hands the parsed
 * views here.
 */

import type { MarkdownFile } from './sorting.js';

/**
 * One note viewed on this device. `at` is the view time in milliseconds since
 * the epoch, or `0` for an entry stored by an older mbr, which kept URLs only
 * (see {@link parseRecentViews}).
 */
export interface RecentView {
  readonly url: string;
  readonly at: number;
}

/**
 * Parse the stored list. Accepts the current `[{url, at}]` shape and the old
 * plain `[url, …]` one.
 *
 * Old entries have no view time, so they get `at: 0`: they rank by the note's
 * own `modified` time until the note is viewed again, and a time is never
 * invented for them. They are kept (in their stored order, after every timed
 * entry) so the next write persists them in the new shape.
 *
 * `decode` maps a stored URL to its canonical form (older builds stored the
 * percent-encoded pathname); entries that decode to the same URL are merged,
 * keeping the latest time.
 */
export function parseRecentViews(raw: unknown, decode: (url: string) => string): RecentView[] {
  if (!Array.isArray(raw)) return [];
  const latest = new Map<string, number>();
  for (const entry of raw) {
    const view = toView(entry);
    if (!view) continue;
    const url = decode(view.url);
    const seen = latest.get(url);
    if (seen === undefined || view.at > seen) latest.set(url, view.at);
  }
  return sortViews([...latest].map(([url, at]) => ({ url, at })));
}

function toView(entry: unknown): RecentView | null {
  if (typeof entry === 'string') return { url: entry, at: 0 };
  if (typeof entry !== 'object' || entry === null) return null;
  const { url, at } = entry as { url?: unknown; at?: unknown };
  if (typeof url !== 'string') return null;
  return { url, at: typeof at === 'number' && Number.isFinite(at) && at > 0 ? at : 0 };
}

/** Newest first; equal times keep their order (`Array.prototype.sort` is stable). */
function sortViews(views: RecentView[]): RecentView[] {
  return views.sort((a, b) => b.at - a.at);
}

/** The stored list after viewing `url` at `at`, newest first, at most `limit`. */
export function recordView(
  views: readonly RecentView[],
  url: string,
  at: number,
  limit: number,
): RecentView[] {
  return [{ url, at }, ...views.filter(v => v.url !== url)].slice(0, limit);
}

/**
 * The Recent list: every note ranked by `max(last view here, modified)`,
 * newest first, at most `limit`. `modified` is unix seconds (site.json), view
 * times milliseconds. Ties fall back to `url_path`, so the order never depends
 * on site.json's order.
 */
export function blendRecent(
  files: readonly MarkdownFile[],
  views: readonly RecentView[],
  limit: number,
): MarkdownFile[] {
  const viewedAt = new Map(views.map(v => [v.url, v.at]));
  return files
    .map(file => ({
      file,
      at: Math.max(viewedAt.get(file.url_path) ?? 0, (file.modified || 0) * 1000),
    }))
    .sort((a, b) => b.at - a.at || compareUrl(a.file.url_path, b.file.url_path))
    .slice(0, limit)
    .map(entry => entry.file);
}

function compareUrl(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}
