/**
 * The front end's own source, for the tests that hold every shipped module to a
 * rule no runtime test can check (`edit-token.test.ts`, `native-dialogs.test.ts`).
 */

/**
 * The text of every `.ts` file under `src/`, keyed by `./`-relative path.
 *
 * Read through vite's `import.meta.glob` rather than `node:fs`, so the scan
 * needs no node typings and no assumption about the working directory — and so
 * that "every file vite would build" and "every file scanned here" are the same
 * list by construction.
 */
const ALL_SOURCES = import.meta.glob('./**/*.ts', {
  query: '?raw',
  import: 'default',
  eager: true,
}) as Record<string, string>

/** Every shipped module: the sources above, minus test scaffolding. */
export function shippedModules(): string[] {
  return Object.keys(ALL_SOURCES)
    .map((path) => path.replace(/^\.\//, ''))
    .filter(
      (path) =>
        !path.endsWith('.test.ts') &&
        !path.endsWith('.bench.ts') &&
        !path.endsWith('.d.ts') &&
        !path.endsWith('test-setup.ts') &&
        !path.endsWith('test-fixtures.ts') &&
        !path.endsWith('test-support.ts')
    )
    .sort()
}

/**
 * Source with comments removed.
 *
 * The scan has to distinguish `sessionStorage.setItem(…)` from a doc comment
 * explaining why nobody calls it, and the modules are full of the latter.
 * String literals are tracked so that a `//` inside a URL does not eat the rest
 * of a line.
 */
function stripComments(source: string): string {
  let out = ''
  let quote: string | null = null
  for (let i = 0; i < source.length; ) {
    const ch = source[i]
    if (quote !== null) {
      if (ch === '\\') {
        out += ch + (source[i + 1] ?? '')
        i += 2
        continue
      }
      if (ch === quote) quote = null
      out += ch
      i++
      continue
    }
    if (ch === "'" || ch === '"' || ch === '`') {
      quote = ch
      out += ch
      i++
      continue
    }
    if (ch === '/' && source[i + 1] === '/') {
      while (i < source.length && source[i] !== '\n') i++
      continue
    }
    if (ch === '/' && source[i + 1] === '*') {
      i += 2
      while (i < source.length && !(source[i] === '*' && source[i + 1] === '/')) i++
      i += 2
      continue
    }
    out += ch
    i++
  }
  return out
}

/** A shipped module's source without its comments. */
export function codeOf(file: string): string {
  return stripComments(ALL_SOURCES[`./${file}`] ?? '')
}
