/**
 * Which files with review notes are gone from the repository.
 *
 * The answer lets the panel offer to delete those notes, so it errs one way
 * only: a file is missing when the server answers `404` for **every** address
 * it could have, and anything else (a `503` for a note still downloading, an
 * auth failure, a network error) means "don't know", which reads as present.
 *
 * `site.json` cannot answer this. A file in an ignored folder opens normally
 * and is not listed, and a deleted one can stay listed for a while.
 *
 * Pure apart from the injected `fetch`: the trigger supplies the addresses,
 * which come from the site index.
 */

/** How many files are asked about at once. A `HEAD` costs the server a full page render. */
const CONCURRENCY = 4

/** What {@link findMissingFiles} needs from the page. */
export interface FileProbe {
  /**
   * Addresses `file` could be served at, likeliest first. Later ones are only
   * asked after a `404`. Empty means there is no way to ask.
   */
  readonly urlsFor: (file: string) => readonly string[]
  readonly fetch: (url: string, init: RequestInit) => Promise<Response>
}

/**
 * Whether `file` is under a dot folder or is one itself. The server answers
 * `404` for those whether or not they exist, unless it was started on that
 * folder (`mbr -s .scratch`), so its answer says nothing about the file.
 */
function isHidden(file: string): boolean {
  return file.split('/').some((segment) => segment.startsWith('.'))
}

async function isMissing(urls: readonly string[], probe: FileProbe, signal?: AbortSignal): Promise<boolean> {
  if (urls.length === 0) return false
  for (const url of urls) {
    try {
      const response = await probe.fetch(url, { method: 'HEAD', cache: 'no-store', signal })
      if (response.status !== 404) return false
    } catch {
      return false
    }
  }
  return true
}

/** The files in `files` that no longer exist. Empty once `signal` aborts. */
export async function findMissingFiles(
  files: Iterable<string>,
  probe: FileProbe,
  signal?: AbortSignal
): Promise<Set<string>> {
  const queue = [...new Set(files)].filter((file) => !isHidden(file))
  const missing = new Set<string>()

  const worker = async (): Promise<void> => {
    for (let file = queue.shift(); file !== undefined && !signal?.aborted; file = queue.shift()) {
      if (await isMissing(probe.urlsFor(file), probe, signal)) missing.add(file)
    }
  }
  await Promise.all(Array.from({ length: CONCURRENCY }, worker))

  return signal?.aborted ? new Set() : missing
}
