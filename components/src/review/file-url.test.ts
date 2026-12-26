import { describe, expect, it } from 'vitest'
import {
  deriveUrlPath,
  encodeUrlPath,
  indexFileOf,
  listedPages,
  probeUrls,
  resolveFileUrlPath,
} from './file-url.ts'

describe('deriveUrlPath', () => {
  it('maps a top-level page', () => {
    expect(deriveUrlPath('README.md', 'index.md')).toBe('/README/')
  })

  it('maps a nested page', () => {
    expect(deriveUrlPath('docs/guide.md', 'index.md')).toBe('/docs/guide/')
  })

  it('collapses an index file into its directory', () => {
    expect(deriveUrlPath('docs/index.md', 'index.md')).toBe('/docs/')
  })

  it('maps the root index to the root', () => {
    expect(deriveUrlPath('index.md', 'index.md')).toBe('/')
  })

  it('honours a non-default index file name', () => {
    expect(deriveUrlPath('docs/README.md', 'README.md')).toBe('/docs/')
    expect(deriveUrlPath('docs/index.md', 'README.md')).toBe('/docs/index/')
  })

  it('accepts the other markdown extensions mbr serves', () => {
    expect(deriveUrlPath('notes.markdown', 'index.md')).toBe('/notes/')
    expect(deriveUrlPath('notes.mkd', 'index.md')).toBe('/notes/')
  })

  it('rejects a non-markdown file', () => {
    expect(deriveUrlPath('images/logo.png', 'index.md')).toBeNull()
    expect(deriveUrlPath('Makefile', 'index.md')).toBeNull()
  })

  it('tolerates leading ./ and backslashes', () => {
    expect(deriveUrlPath('./docs/guide.md', 'index.md')).toBe('/docs/guide/')
    expect(deriveUrlPath('docs\\guide.md', 'index.md')).toBe('/docs/guide/')
  })

  it('rejects an empty path', () => {
    expect(deriveUrlPath('', 'index.md')).toBeNull()
  })
})

describe('resolveFileUrlPath', () => {
  const listed = new Map([
    ['docs/guide.md', '/docs/guide/'],
    ['odd/place.md', '/elsewhere/place/'],
  ])

  it('looks the page up in the site index', () => {
    expect(resolveFileUrlPath('docs/guide.md', 'index.md', listed)).toBe('/docs/guide/')
    // Even where the ordinary rules would have guessed something else.
    expect(resolveFileUrlPath('./odd/place.md', 'index.md', listed)).toBe('/elsewhere/place/')
  })

  it('returns null for a file the index does not list', () => {
    // A note that renders as plain text beats a link that 404s.
    expect(resolveFileUrlPath('content/hidden.md', 'index.md', listed)).toBeNull()
  })

  it('falls back to the unverified guess before site.json has loaded', () => {
    expect(resolveFileUrlPath('docs/guide.md', 'index.md', new Map())).toBe('/docs/guide/')
  })

  it('returns null for a non-page', () => {
    expect(resolveFileUrlPath('logo.png', 'index.md', listed)).toBeNull()
  })
})

describe('listedPages', () => {
  it('maps source paths to URL paths', () => {
    const pages = listedPages({
      markdown_files: [
        { raw_path: 'a.md', url_path: '/a/' },
        { raw_path: 'docs/index.md', url_path: '/docs/' },
      ],
    })
    expect([...pages]).toEqual([
      ['a.md', '/a/'],
      ['docs/index.md', '/docs/'],
    ])
  })

  it('is empty for a missing or malformed payload', () => {
    expect(listedPages(null).size).toBe(0)
    expect(listedPages({}).size).toBe(0)
    expect(listedPages({ markdown_files: 'nope' }).size).toBe(0)
  })

  it('skips entries without both paths', () => {
    const pages = listedPages({
      markdown_files: [{ raw_path: 'a.md', url_path: '/a/' }, {}, { url_path: '/b/' }, { raw_path: 'c.md' }, null, 7],
    })
    expect([...pages.keys()]).toEqual(['a.md'])
  })
})

describe('encodeUrlPath', () => {
  it('encodes each segment and keeps the slashes', () => {
    expect(encodeUrlPath('/sp ace/100% #1?/')).toBe('/sp%20ace/100%25%20%231%3F/')
    expect(encodeUrlPath('/')).toBe('/')
  })
})

describe('probeUrls', () => {
  const listed = new Map([['odd/place.md', '/elsewhere/my place/']])

  it('asks at the listed page, then at the file itself', () => {
    expect(probeUrls('odd/place.md', 'index.md', listed)).toEqual(['/elsewhere/my%20place/', '/odd/place.md'])
  })

  it('derives the page of an unlisted file', () => {
    expect(probeUrls('docs/index.md', 'index.md', listed)).toEqual(['/docs/', '/docs/index.md'])
  })

  it('has nothing to ask for a file that is not a page', () => {
    expect(probeUrls('logo.png', 'index.md', listed)).toEqual([])
  })
})

describe('indexFileOf', () => {
  it('reads the configured name', () => {
    expect(indexFileOf({ index_file: 'README.md' })).toBe('README.md')
  })

  it('defaults to index.md', () => {
    expect(indexFileOf({})).toBe('index.md')
    expect(indexFileOf(null)).toBe('index.md')
    expect(indexFileOf({ index_file: '' })).toBe('index.md')
  })
})
