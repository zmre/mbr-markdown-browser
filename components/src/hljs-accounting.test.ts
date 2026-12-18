import { beforeAll, describe, expect, it } from 'vitest'

/**
 * mbr's own highlight.js grammars for plain-text accounting
 * (`crates/mbr-core/templates/hljs.lang.ledger.js` and `…beancount.js`), run
 * on the vendored highlight.js core exactly as a page loads them: the core
 * first, then each grammar calling the global `hljs.registerLanguage`.
 */
declare const __MBR_HLJS_CORE_JS__: string
declare const __MBR_HLJS_LANGUAGE_MODULES__: Record<string, string>

interface Hljs {
  highlight(code: string, options: { language: string }): { value: string }
  getLanguage(name: string): unknown
  debugMode(): void
}

let hljs: Hljs

beforeAll(() => {
  const module = { exports: {} as unknown }
  new Function('module', 'exports', __MBR_HLJS_CORE_JS__)(module, module.exports)
  hljs = module.exports as Hljs
  // Throws on grammar mistakes (bad scope maps, zero-width loops) that the
  // release mode would only warn about.
  hljs.debugMode()
  new Function('hljs', __MBR_HLJS_LANGUAGE_MODULES__.ledger)(hljs)
  new Function('hljs', __MBR_HLJS_LANGUAGE_MODULES__.beancount)(hljs)
})

/** `[scope, text]` for every innermost highlighted span. */
function tokens(code: string, language: string): Array<[string, string]> {
  const host = document.createElement('div')
  host.innerHTML = hljs.highlight(code, { language }).value
  return [...host.querySelectorAll('span')]
    .filter((span) => span.querySelector('span') === null)
    .map((span) => [span.className.replace(/^hljs-/, ''), span.textContent ?? ''])
}

/** The texts highlighted with `scope` (e.g. `number`, `title class_`). */
function scoped(code: string, language: string, scope: string): string[] {
  return tokens(code, language)
    .filter(([cls]) => cls === scope)
    .map(([, text]) => text)
}

const ACCOUNT = 'title class_'

describe('UNIT hljs ledger grammar', () => {
  it('registers ledger with the hledger, journal and ldg aliases', () => {
    for (const name of ['ledger', 'hledger', 'journal', 'ldg']) {
      expect(hljs.getLanguage(name), name).toBeTruthy()
    }
  })

  const TXN = [
    '2024-01-15=2024-01-20 * (1042) Grocery Store | weekly shop  ; :food:shopping:',
    '    ; Receipt: scanned',
    '    Expenses:Food:Groceries      $45.67  ; date:2024-01-16',
    '    Assets:Checking Account     $-45.67 = $1 234,56',
    '    (Budget:Food)               -45.67 EUR',
    '    [Assets:Savings]            10 "S&P 500" @ $1,234.56',
    '    Assets:Broker               10 AAPL {$150} [2024-01-01] @@ $1500',
    '    ! Liabilities:Visa',
  ].join('\n')

  it('highlights a transaction header: dates, status, code, payee | note, comment tags', () => {
    expect(scoped(TXN, 'ledger', 'meta')).toEqual(['2024-01-15', '=2024-01-20', '[2024-01-01]'])
    expect(scoped(TXN, 'ledger', 'keyword')).toEqual(['*', '!'])
    expect(scoped(TXN, 'ledger', 'string')).toEqual(['Grocery Store', 'weekly shop'])
    expect(scoped(TXN, 'ledger', 'symbol')).toEqual(['(1042)', ':food:shopping:'])
    expect(scoped(TXN, 'ledger', 'attr')).toEqual(['Receipt:', 'date:'])
  })

  it('separates accounts (single spaces inside, virtual brackets) from amounts', () => {
    expect(scoped(TXN, 'ledger', ACCOUNT)).toEqual([
      'Expenses:Food:Groceries',
      'Assets:Checking Account',
      '(Budget:Food)',
      '[Assets:Savings]',
      'Assets:Broker',
      'Liabilities:Visa',
    ])
    expect(scoped(TXN, 'ledger', 'number')).toEqual([
      '45.67',
      '-45.67',
      '1 234,56',
      '-45.67',
      '10',
      '1,234.56',
      '10',
      '150',
      '1500',
    ])
    expect(scoped(TXN, 'ledger', 'type')).toEqual(['$', '$', '$', 'EUR', '"S&P 500"', '$', 'AAPL', '$', '$'])
    expect(scoped(TXN, 'ledger', 'operator')).toEqual(['|', '=', '@', '@@'])
  })

  it('highlights directives and their arguments', () => {
    const code = [
      'account Assets:Checking  ; type: A',
      'commodity $1,000.00',
      '    format $1,000.00',
      '    note US dollars',
      'P 2024-01-01 AAPL $150.00',
      'D $1,000.00',
      'Y2024',
      'include other.journal',
      'alias checking = Assets:Checking',
      'apply account Personal',
      'end apply account',
      'decimal-mark ,',
    ].join('\n')
    expect(scoped(code, 'ledger', 'keyword').map((k) => k.trim())).toEqual([
      'account',
      'commodity',
      'format',
      'note',
      'P',
      'D',
      'Y',
      'include',
      'alias',
      'apply account',
      'end apply account',
      'decimal-mark',
    ])
    expect(scoped(code, 'ledger', ACCOUNT)).toEqual(['Assets:Checking', 'checking', 'Assets:Checking', 'Personal'])
    expect(scoped(code, 'ledger', 'meta')).toEqual(['2024-01-01'])
    expect(scoped(code, 'ledger', 'string')).toEqual(['US dollars', 'other.journal', ','])
  })

  it('highlights comments: line, indented, block, and every comment character', () => {
    const code = [
      '; semicolon',
      '# hash',
      '% percent',
      '| bar',
      '* star',
      'comment',
      '2024-01-01 not a transaction',
      'end comment',
    ].join('\n')
    const comments = scoped(code, 'ledger', 'comment')
    expect(comments.slice(0, 5)).toEqual(['; semicolon', '# hash', '% percent', '| bar', '* star'])
    expect(comments[5]).toContain('not a transaction')
    expect(scoped(code, 'ledger', 'meta')).toEqual([])
  })

  it('highlights periodic and automated transaction headers', () => {
    const code = ['~ monthly from 2024-01  Rent', '    Expenses:Rent   $1000', '= expenses:food', '    (Budget:Food)   *-1'].join(
      '\n'
    )
    expect(scoped(code, 'ledger', 'keyword')).toEqual(['~', '='])
    expect(scoped(code, 'ledger', 'string')).toEqual(['monthly from 2024-01  Rent', 'expenses:food'])
    expect(scoped(code, 'ledger', ACCOUNT)).toEqual(['Expenses:Rent', '(Budget:Food)'])
  })

  it('highlights timeclock entries', () => {
    const code = 'i 2024/01/01 10:00:00 Client:Project  coding\no 2024/01/01 12:30:00'
    expect(scoped(code, 'ledger', 'meta')).toEqual(['2024/01/01 10:00:00', '2024/01/01 12:30:00'])
    expect(scoped(code, 'ledger', ACCOUNT)).toEqual(['Client:Project'])
    expect(scoped(code, 'ledger', 'string')).toEqual(['coding'])
  })

  it('leaves the source text unchanged', () => {
    const host = document.createElement('div')
    host.innerHTML = hljs.highlight(TXN, { language: 'hledger' }).value
    expect(host.textContent).toBe(TXN)
  })
})

describe('UNIT hljs beancount grammar', () => {
  it('registers beancount with the bean alias', () => {
    expect(hljs.getLanguage('beancount')).toBeTruthy()
    expect(hljs.getLanguage('bean')).toBeTruthy()
  })

  const LEDGER = [
    'option "title" "My Ledger"',
    'plugin "beancount.plugins.auto_accounts"',
    '* Banking',
    '; comment line',
    '2024-01-01 open Assets:US:BofA:Checking USD',
    '2024-01-15 * "Grocery Store" "Weekly shop" #food ^receipt-42',
    '  invoice: "2024-001"',
    '  Expenses:Food:Groceries   45.67 USD ; inline',
    '  ! Assets:US:BofA:Checking  -45.67 USD',
    '2024-02-03 txn "Broker" "Buy"',
    '  Assets:Broker  10 VBMPX {12.34 USD, 2024-02-03} @ 12.40 USD',
    '  Assets:Broker  (10 * 2) USD @@ 20 USD',
    '2024-02-06 custom "budget" Expenses:Food "monthly" 400.00 USD TRUE',
    'Some org prose: we open the account and close it.',
  ].join('\n')

  it('highlights directives, flags, dates and strings', () => {
    expect(scoped(LEDGER, 'beancount', 'keyword')).toEqual(['option', 'plugin', 'open', '*', '!', 'txn', 'custom'])
    expect(scoped(LEDGER, 'beancount', 'meta')).toEqual([
      '2024-01-01',
      '2024-01-15',
      '2024-02-03',
      '2024-02-03',
      '2024-02-06',
    ])
    expect(scoped(LEDGER, 'beancount', 'string')).toContain('"Weekly shop"')
    expect(scoped(LEDGER, 'beancount', 'section')).toEqual(['* Banking'])
    expect(scoped(LEDGER, 'beancount', 'comment')).toEqual(['; comment line', '; inline'])
  })

  it('highlights accounts, numbers, currencies, tags, links, metadata and booleans', () => {
    expect(scoped(LEDGER, 'beancount', ACCOUNT)).toEqual([
      'Assets:US:BofA:Checking',
      'Expenses:Food:Groceries',
      'Assets:US:BofA:Checking',
      'Assets:Broker',
      'Assets:Broker',
      'Expenses:Food',
    ])
    expect(scoped(LEDGER, 'beancount', 'number')).toEqual([
      '45.67',
      '-45.67',
      '10',
      '12.34',
      '12.40',
      '10',
      '2',
      '20',
      '400.00',
    ])
    expect(new Set(scoped(LEDGER, 'beancount', 'type'))).toEqual(new Set(['USD', 'VBMPX']))
    expect(scoped(LEDGER, 'beancount', 'symbol')).toEqual(['#food'])
    expect(scoped(LEDGER, 'beancount', 'link')).toEqual(['^receipt-42'])
    expect(scoped(LEDGER, 'beancount', 'attr')).toEqual(['invoice:'])
    expect(scoped(LEDGER, 'beancount', 'literal')).toEqual(['TRUE'])
    expect(scoped(LEDGER, 'beancount', 'operator')).toEqual(['{', '}', '@', '@@'])
  })

  it('does not light up directive words in prose', () => {
    const prose = tokens('Some org prose: we open the account and close it.', 'beancount')
    expect(prose).toEqual([])
  })
})

describe('UNIT hljs accounting grammars / performance', () => {
  // A regex that backtracks on long input freezes the page, since
  // `highlightAll()` runs on the main thread. 5 000 lines of each, plus
  // adversarial lines (long runs of single spaces, digits, unclosed quotes).
  const LINES = 5000

  function ledgerJournal(): string {
    const out: string[] = []
    for (let i = 0; out.length < LINES; i++) {
      out.push(
        `2024-${String((i % 12) + 1).padStart(2, '0')}-${String((i % 28) + 1).padStart(2, '0')} * (${i}) Payee ${i} | note  ; :tag:`,
        `    Expenses:Category ${i % 50}:Sub Account      $${i},${String(i % 1000).padStart(3, '0')}.25 @ 1.1 EUR  ; key: v`,
        `    Assets:Checking`,
        ''
      )
    }
    out.push(`    Expenses:${'a '.repeat(2000)}`, `    Assets:X  ${'1'.repeat(3000)}`, `2024-01-01 ${'x '.repeat(3000)}`)
    return out.join('\n')
  }

  function beancountLedger(): string {
    const out: string[] = []
    for (let i = 0; out.length < LINES; i++) {
      out.push(
        `2024-01-${String((i % 28) + 1).padStart(2, '0')} * "Payee ${i}" "Narration" #tag ^link-${i}`,
        `  invoice: "${i}"`,
        `  Expenses:Category${i % 50}:Sub  ${i}.25 USD {1.10 EUR} @ 1.2 EUR`,
        '  Assets:Checking',
        ''
      )
    }
    out.push(`"${'x'.repeat(3000)}`, `Assets${':A'.repeat(2000)}`, '1,'.repeat(3000))
    return out.join('\n')
  }

  for (const [language, build] of [
    ['ledger', ledgerJournal],
    ['beancount', beancountLedger],
  ] as const) {
    it(`highlights a ${LINES}-line ${language} file quickly`, () => {
      const code = build()
      const start = performance.now()
      const html = hljs.highlight(code, { language }).value
      const elapsed = performance.now() - start
      expect(html.length).toBeGreaterThan(code.length)
      // Measured well under 200 ms; the bound only catches super-linear work.
      expect(elapsed).toBeLessThan(2000)
    })
  }
})
