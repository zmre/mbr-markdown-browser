/**
 * Turning a note's source path into the URL of the page that renders it.
 *
 * The panel lists notes across every file, so it needs a link for files that
 * are not the page in front of you. The server solves the same problem for
 * tasks by sending **both** `path` and `url_path` on every hit, precisely
 * because one cannot be derived from the other in general: `docs/index.md` is
 * served at `/docs/`, the `static_folder` overlay hides a directory level, and
 * the extension is gone. `site.json`'s `markdown_files` entries carry both too
 * (`raw_path` and `url_path`), so a listed file's URL is looked up there.
 *
 * A file the index does not list gets no link: a note on it renders as plain
 * text rather than as a link that may 404. Only {@link probeUrls}, which asks
 * the server about a file rather than sending the reader to it, falls back to
 * the URL the ordinary rules would give.
 *
 * Pure: the caller supplies the index-file name and the listed files.
 */

/** Strip a leading `./` or `/` and collapse `\` to `/`. */
function normalizeSource(file: string): string {
  return file.replace(/\\/g, '/').replace(/^\.?\//, '')
}

/** True for the markdown extensions mbr serves as pages. */
function isMarkdown(file: string): boolean {
  return /\.(md|markdown|mdown|mkd|mkdn|mdwn|text)$/i.test(file)
}

/**
 * The URL path `file` is *probably* served at, by mbr's trailing-slash
 * convention. Not verified — see {@link resolveFileUrlPath}.
 *
 * `index.md` collapses into its directory, which is the one rule that makes
 * this ambiguous in the other direction and the reason the result is checked
 * rather than trusted.
 */
export function deriveUrlPath(file: string, indexFile: string): string | null {
  const path = normalizeSource(file)
  if (path.length === 0 || !isMarkdown(path)) return null

  const segments = path.split('/')
  const last = segments.pop()!

  if (last === indexFile) {
    return segments.length === 0 ? '/' : `/${segments.join('/')}/`
  }

  const stem = last.replace(/\.[^.]+$/, '')
  if (stem.length === 0) return null
  return `/${[...segments, stem].join('/')}/`
}

/** Source path to `url_path` (decoded, as stored) for every listed note. */
export type ListedPages = ReadonlyMap<string, string>

/**
 * The URL path for `file`, or `null` when the index does not list it.
 *
 * An empty `listed` means the index has not loaded yet, in which case the
 * derived path is returned unverified — a link that might 404 is better than no
 * link at all while the page is still starting up.
 */
export function resolveFileUrlPath(file: string, indexFile: string, listed: ListedPages): string | null {
  if (listed.size === 0) return deriveUrlPath(file, indexFile)
  return listed.get(normalizeSource(file)) ?? null
}

/** The listed notes in a `site.json` payload, tolerating any shape. */
export function listedPages(siteData: unknown): Map<string, string> {
  const files = (siteData as { markdown_files?: unknown })?.markdown_files
  const pages = new Map<string, string>()
  if (!Array.isArray(files)) return pages
  for (const entry of files) {
    const { raw_path: source, url_path: url } = (entry ?? {}) as { raw_path?: unknown; url_path?: unknown }
    if (typeof source !== 'string' || typeof url !== 'string') continue
    if (source.length > 0 && url.length > 0) pages.set(normalizeSource(source), url)
  }
  return pages
}

/** Percent-encode a decoded URL path, segment by segment. */
export function encodeUrlPath(path: string): string {
  return path.split('/').map(encodeURIComponent).join('/')
}

/**
 * The addresses to ask the server about `file` at, encoded: its page, then the
 * file itself, which still answers when the page's address was a wrong guess.
 * Empty when the file is not one mbr serves as a page.
 */
export function probeUrls(file: string, indexFile: string, listed: ListedPages): string[] {
  const source = normalizeSource(file)
  const page = listed.get(source) ?? deriveUrlPath(file, indexFile)
  return page === null ? [] : [encodeUrlPath(page), encodeUrlPath(`/${source}`)]
}

/** The configured index file name from a `site.json` payload. */
export function indexFileOf(siteData: unknown): string {
  const name = (siteData as { index_file?: unknown })?.index_file
  return typeof name === 'string' && name.length > 0 ? name : 'index.md'
}
