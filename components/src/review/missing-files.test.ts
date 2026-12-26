import { describe, expect, it, vi } from 'vitest'
import { findMissingFiles, type FileProbe } from './missing-files.ts'

const urls = (file: string): string[] => [`/${file.replace(/\.md$/, '')}/`, `/${file}`]

/** A fetch answering `statuses[url]`, 200 for any URL not listed. */
function server(statuses: Record<string, number | 'offline'>) {
  return vi.fn(async (url: string, _init?: RequestInit) => {
    const status = statuses[url] ?? 200
    if (status === 'offline') throw new TypeError('Failed to fetch')
    return { status } as Response
  })
}

const probe = (fetch: ReturnType<typeof server>): FileProbe => ({ urlsFor: urls, fetch })

describe('findMissingFiles', () => {
  it('reports a file whose page and source both answer 404', async () => {
    const fetch = server({ '/gone/': 404, '/gone.md': 404 })
    expect(await findMissingFiles(['gone.md', 'here.md'], probe(fetch))).toEqual(new Set(['gone.md']))
  })

  it('asks with HEAD, uncached, and asks for the source only after a 404', async () => {
    const fetch = server({ '/gone/': 404, '/gone.md': 404 })
    await findMissingFiles(['gone.md', 'here.md'], probe(fetch))
    expect(fetch.mock.calls.map(([url]) => url).sort()).toEqual(['/gone.md', '/gone/', '/here/'])
    for (const [, init] of fetch.mock.calls) {
      expect(init).toMatchObject({ method: 'HEAD', cache: 'no-store' })
    }
  })

  it('keeps a file that is served somewhere, listed in the index or not', async () => {
    // The page address was a wrong guess, but the file itself answers.
    const fetch = server({ '/odd/': 404 })
    expect(await findMissingFiles(['odd.md'], probe(fetch))).toEqual(new Set())
  })

  it.each([
    ['503, still downloading', 503],
    ['401', 401],
    ['500', 500],
    ['a network error', 'offline'],
  ] as const)('does not know about %s, so never reports it', async (_name, answer) => {
    expect(await findMissingFiles(['a.md'], probe(server({ '/a/': answer, '/a.md': 404 })))).toEqual(new Set())
    expect(await findMissingFiles(['a.md'], probe(server({ '/a/': 404, '/a.md': answer })))).toEqual(new Set())
  })

  it('does not ask about a file with no address, or one in a hidden folder', async () => {
    // The server answers 404 for every dot path, whether or not it exists.
    const fetch = vi.fn(async () => ({ status: 404 }) as Response)
    const found = await findMissingFiles(['.scratch/plan.md', 'data.txt'], {
      urlsFor: (file) => (file === 'data.txt' ? [] : urls(file)),
      fetch,
    })
    expect(found).toEqual(new Set())
    expect(fetch).not.toHaveBeenCalled()
  })

  it('asks about each file once, a few at a time', async () => {
    let active = 0
    let most = 0
    const fetch = vi.fn(async () => {
      active += 1
      most = Math.max(most, active)
      await new Promise((resolve) => setTimeout(resolve, 1))
      active -= 1
      return { status: 200 } as Response
    })
    const files = Array.from({ length: 20 }, (_, i) => `n${i % 10}.md`)
    await findMissingFiles(files, { urlsFor: urls, fetch })
    expect(fetch).toHaveBeenCalledTimes(10)
    expect(most).toBeLessThanOrEqual(4)
    expect(most).toBeGreaterThan(1)
  })

  it('stops asking once aborted, and reports nothing', async () => {
    const controller = new AbortController()
    const fetch = vi.fn(async () => {
      controller.abort()
      return { status: 404 } as Response
    })
    const files = Array.from({ length: 20 }, (_, i) => `n${i}.md`)
    expect(await findMissingFiles(files, { urlsFor: urls, fetch }, controller.signal)).toEqual(new Set())
    expect(fetch.mock.calls.length).toBeLessThanOrEqual(4)
  })
})
