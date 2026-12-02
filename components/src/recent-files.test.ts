import { describe, expect, it } from 'vitest'
import { blendRecent, parseRecentViews, recordView } from './recent-files.ts'
import type { MarkdownFile } from './sorting.ts'

const file = (url_path: string, modified: number): MarkdownFile => ({
  url_path,
  raw_path: `${url_path.slice(1, -1) || 'index'}.md`,
  created: 0,
  modified,
  frontmatter: null,
})

const identity = (url: string) => url

describe('parseRecentViews', () => {
  it('reads the timed format, newest first', () => {
    expect(
      parseRecentViews(
        [
          { url: '/a/', at: 10 },
          { url: '/b/', at: 30 },
        ],
        identity,
      ),
    ).toEqual([
      { url: '/b/', at: 30 },
      { url: '/a/', at: 10 },
    ])
  })

  it('reads the old format as untimed, after timed entries, in stored order', () => {
    expect(parseRecentViews(['/old1/', { url: '/new/', at: 5 }, '/old2/'], identity)).toEqual([
      { url: '/new/', at: 5 },
      { url: '/old1/', at: 0 },
      { url: '/old2/', at: 0 },
    ])
  })

  it('merges entries that decode alike, keeping the latest time', () => {
    expect(
      parseRecentViews(
        [{ url: '/a%20b/', at: 3 }, { url: '/a b/', at: 9 }, '/a%20b/'],
        decodeURI,
      ),
    ).toEqual([{ url: '/a b/', at: 9 }])
  })

  it('ignores junk', () => {
    expect(parseRecentViews('x', identity)).toEqual([])
    expect(parseRecentViews([1, null, { at: 4 }, { url: '/a/', at: 'x' }], identity)).toEqual([
      { url: '/a/', at: 0 },
    ])
  })
})

describe('recordView', () => {
  it('moves the note to the front with its time and caps the list', () => {
    const views = [
      { url: '/a/', at: 2 },
      { url: '/b/', at: 1 },
    ]
    expect(recordView(views, '/b/', 7, 2)).toEqual([
      { url: '/b/', at: 7 },
      { url: '/a/', at: 2 },
    ])
    expect(recordView(views, '/c/', 7, 2)).toEqual([
      { url: '/c/', at: 7 },
      { url: '/a/', at: 2 },
    ])
  })
})

describe('blendRecent', () => {
  const urls = (files: MarkdownFile[]) => files.map(f => f.url_path)

  it('ranks by the later of view time (ms) and modified (s)', () => {
    const files = [file('/viewed/', 100), file('/edited/', 500), file('/old/', 50)]
    const views = [{ url: '/viewed/', at: 400_000 }]
    expect(urls(blendRecent(files, views, 10))).toEqual(['/edited/', '/viewed/', '/old/'])
  })

  it('lets a note edited elsewhere outrank many notes viewed here', () => {
    const files = Array.from({ length: 20 }, (_, i) => file(`/n${i}/`, 1))
    const edited = file('/edited/', 10_000)
    const views = files.map((f, i) => ({ url: f.url_path, at: 1_000_000 + i }))
    expect(blendRecent([...files, edited], views, 30)[0]).toBe(edited)
  })

  it('breaks ties by url_path and caps the list', () => {
    const files = [file('/c/', 5), file('/a/', 5), file('/b/', 5)]
    expect(urls(blendRecent(files, [], 2))).toEqual(['/a/', '/b/'])
  })

  it('drops views of notes that no longer exist', () => {
    expect(urls(blendRecent([file('/a/', 1)], [{ url: '/gone/', at: 99_000 }], 5))).toEqual([
      '/a/',
    ])
  })
})
