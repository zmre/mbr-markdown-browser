/*! `ledger` grammar (Ledger and hledger journals) for Highlight.js 11, written for mbr.
 *
 * Not part of highlight.js, which ships no plain-text-accounting grammar. The
 * file name carries no highlight.js version on purpose: scripts/update-assets.sh
 * renames and deletes only the vendored `hljs.lang.<lang>.<version>.js` files.
 *
 * Informed by (no code copied): the Ledger manual's "Journal Format" chapter,
 * the hledger manual's "Journal" reference, Emacs ledger-mode's font-lock
 * rules, and the ledger / hledger TextMate grammars of the VS Code extensions.
 *
 * Registered as `ledger`, with the aliases `hledger`, `journal` and `ldg`.
 *
 * The grammar is line-oriented: every top-level rule is anchored at a line
 * start (highlight.js compiles with the `m` flag) and runs to the end of that
 * line. Every regex is linear in the length of a line (no nested quantifiers
 * over overlapping classes), so a long journal cannot stall the page.
 *
 * Scopes (as atom-one-dark draws them):
 *   meta         dates (transaction, secondary, price, lot, bracketed dates)
 *   keyword      directives, transaction / posting status (`*`, `!`), `~`, `=`
 *   symbol       transaction codes `(123)`, `:tags:` in comments
 *   string       descriptions, payee / note, period expressions, directive text
 *   title.class  account names (including virtual `(acct)` / `[acct]`)
 *   number       quantities
 *   type         commodities (`$`, `EUR`, `"S&P 500"`)
 *   operator     `@`, `@@`, `=`, `==`, `=*`, `==*`, `|`
 *   comment      comments, with `attr` for `key:` metadata inside them
 */
(() => {
  const ledger = (hljs) => {
    // A full or year-less date: 2024-01-31, 2024/1/31, 2024.01.31, 1/31.
    const DATE = String.raw`(?:\d{4}[-/.])?\d{1,2}[-/.]\d{1,2}`
    const TIME = String.raw`\d{1,2}:\d{2}(?::\d{2})?`

    // Metadata inside a comment: `:tag1:tag2:`, `key: value`, `key:: value`
    // (hledger `tag:value` too), and bracketed posting dates `[=2024-01-02]`.
    const COMMENT_CONTENTS = [
      { scope: 'symbol', match: /:(?:[^\s:]+:)+/, relevance: 0 },
      { scope: 'attr', match: /[^\s:,;()[\]]+::?/, relevance: 0 },
      { scope: 'meta', match: new RegExp(String.raw`\[=?` + DATE + String.raw`(?:=` + DATE + String.raw`)?\]`), relevance: 0 },
    ]

    // A comment that starts after something else on the line (header,
    // posting, directive).
    const TRAILING_COMMENT = {
      scope: 'comment',
      begin: /;/,
      end: /$/,
      contains: COMMENT_CONTENTS,
      relevance: 0,
    }

    // Quantities: sign, digit groups (`,` `.` `'`, a thin or no-break space,
    // or a plain space before exactly three digits), an optional trailing
    // decimal mark. Groups are separated by a mark, so the loop cannot
    // backtrack over the same digits two ways.
    const NUMBER = {
      scope: 'number',
      match: /[-+]?(?:\d+(?:[.,'\u00a0\u202f]\d+|[ ]\d{3}(?!\d))*[.,]?|[.,]\d+)/,
      relevance: 0,
    }
    const QUOTED_COMMODITY = { scope: 'type', match: /"[^"\n]*"/, relevance: 0 }
    // Any run of characters that cannot be part of a number, an operator or
    // a comment: `$`, `€`, `EUR`, `AAPL`, `kWh`.
    const COMMODITY = {
      scope: 'type',
      match: /[^\s\d"\-+.,;:@=*/{}()[\]|]+/,
      relevance: 0,
    }
    // Cost (`@`, `@@`), balance assertions and assignments (`=`, `==`, `=*`,
    // `==*`).
    const AMOUNT_OPERATOR = { scope: 'operator', match: /@@?|==?\*?/, relevance: 0 }
    const BRACKET_DATE = {
      scope: 'meta',
      match: new RegExp(String.raw`\[` + DATE + String.raw`\]`),
      relevance: 0,
    }
    // Lot price `{$10}`, fixed lot price `{=$10}`, total `{{$100}}`.
    const LOT_PRICE = {
      begin: /\{\{?/,
      end: /\}\}?/,
      contains: [
        { scope: 'operator', match: /=/, relevance: 0 },
        NUMBER,
        QUOTED_COMMODITY,
        COMMODITY,
      ],
      relevance: 0,
    }
    // Ledger value expressions `($10 * 3)`, and a lot note `(note)`.
    const PAREN_EXPRESSION = {
      begin: /\(/,
      end: /\)/,
      contains: ['self', NUMBER, QUOTED_COMMODITY, COMMODITY],
      relevance: 0,
    }
    const AMOUNT_PARTS = [
      TRAILING_COMMENT,
      LOT_PRICE,
      BRACKET_DATE,
      PAREN_EXPRESSION,
      AMOUNT_OPERATOR,
      NUMBER,
      QUOTED_COMMODITY,
      COMMODITY,
    ]

    // An account name runs to two spaces, a tab, a comment or the line's
    // end; single spaces are part of it. Lazy, with a fixed-width lookahead,
    // so each character is looked at a bounded number of times.
    const ACCOUNT_RE = /[^\s;*!][^\t\n;]*?(?=[ ]{2}|\t|[ \t]*;|[ \t]*$)/
    const ACCOUNT_ARGUMENT = {
      scope: 'title.class',
      match: /[^\s;=][^\t\n;=]*?(?=[ ]{2}|\t|[ \t]*[;=]|[ \t]*$)/,
      relevance: 0,
    }

    // Everything after a posting's account: amount, cost, assertion, comment.
    const POSTING_AMOUNT = {
      endsWithParent: true,
      contains: AMOUNT_PARTS,
      relevance: 0,
    }
    const POSTING = {
      begin: /^[ \t]+(?=[^\s;])/,
      end: /$/,
      contains: [
        { scope: 'keyword', match: /[*!](?=[ \t])/, relevance: 0 },
        { scope: 'title.class', match: ACCOUNT_RE, starts: POSTING_AMOUNT, relevance: 0 },
      ],
      relevance: 0,
    }

    // Lines under a directive (`account`, `commodity`, `payee`, `tag`):
    // `format $1,000.00` and `default` take an amount, the rest
    // (`note …`, `alias …`, `assert …`, `type A`) text.
    const DIRECTIVE_TEXT = {
      scope: 'string',
      match: /[^\s;][^\n;]*?(?=[ \t]*;|[ \t]*$)/,
      relevance: 0,
    }
    const SUBDIRECTIVE_AMOUNT = {
      scope: 'keyword',
      match: /^[ \t]+(?:format|default|nomarket)(?=[ \t]|$)/,
      starts: { end: /$/, contains: AMOUNT_PARTS, relevance: 0 },
      relevance: 0,
    }
    const SUBDIRECTIVE_TEXT = {
      scope: 'keyword',
      match: /^[ \t]+(?:note|alias|payee|check|assert|eval|type)(?=[ \t]|$)/,
      starts: { end: /$/, contains: [TRAILING_COMMENT, DIRECTIVE_TEXT], relevance: 0 },
      relevance: 0,
    }

    // Header after the date: `=secondary`, status, `(code)`, description,
    // `|` (hledger's payee | note), comment.
    const DESCRIPTION = {
      scope: 'string',
      begin: /[^\s;|*!(=]/,
      end: /(?=[ \t]*\||[ \t]+;)/,
      endsWithParent: true,
      relevance: 0,
    }
    const TRANSACTION = {
      scope: 'meta',
      match: new RegExp('^' + DATE),
      starts: {
        end: /$/,
        contains: [
          { scope: 'meta', match: new RegExp('=' + DATE), relevance: 0 },
          { scope: 'keyword', match: /[*!](?=[ \t]|$)/, relevance: 0 },
          { scope: 'symbol', match: /\([^)\n]*\)/, relevance: 0 },
          TRAILING_COMMENT,
          { scope: 'operator', match: /\|/, relevance: 0 },
          DESCRIPTION,
        ],
        relevance: 0,
      },
      relevance: 0,
    }

    // `~ monthly from 2024-01  description` and `= expenses:food` headers.
    const RULE_TEXT = {
      scope: 'string',
      begin: /[^\s;]/,
      end: /(?=[ \t]+;)/,
      endsWithParent: true,
      relevance: 0,
    }
    const PERIODIC = {
      scope: 'keyword',
      match: /^~/,
      starts: { end: /$/, contains: [TRAILING_COMMENT, RULE_TEXT], relevance: 0 },
      relevance: 0,
    }
    const AUTOMATED = {
      scope: 'keyword',
      match: /^=/,
      starts: { end: /$/, contains: [TRAILING_COMMENT, RULE_TEXT], relevance: 0 },
      relevance: 0,
    }

    // Directives, grouped by what their argument is.
    const directive = (names, argument) => ({
      scope: 'keyword',
      match: new RegExp('^(?:' + names + ')(?=[ \\t]|$)'),
      starts: { end: /$/, contains: argument, relevance: 0 },
      relevance: 0,
    })
    const APPLY = String.raw`apply[ \t]+`
    const ACCOUNT_DIRECTIVES = directive(
      ['account', APPLY + 'account', 'alias', 'bucket', 'A'].join('|'),
      [TRAILING_COMMENT, { scope: 'operator', match: /=/, relevance: 0 }, ACCOUNT_ARGUMENT]
    )
    const AMOUNT_DIRECTIVES = directive(
      ['commodity', 'year', APPLY + '(?:year|fixed)', 'fixed', 'P', 'D', 'N', 'C', 'Y'].join('|'),
      [TRAILING_COMMENT, { scope: 'meta', match: new RegExp(DATE + '(?:[ \\t]+' + TIME + ')?'), relevance: 0 }, ...AMOUNT_PARTS.slice(1)]
    )
    // hledger also accepts `Y2024`.
    const YEAR_SHORT = { scope: 'keyword', match: /^Y(?=\d)/, starts: { end: /$/, contains: [NUMBER], relevance: 0 }, relevance: 0 }
    const TIMECLOCK = directive('[iIoObh]', [
      TRAILING_COMMENT,
      { scope: 'meta', match: new RegExp(DATE + '(?:[ \\t]+' + TIME + ')?'), relevance: 0 },
      // `i 2024/01/01 10:00:00 Client:Project  what was done`
      {
        ...ACCOUNT_ARGUMENT,
        starts: { endsWithParent: true, contains: [TRAILING_COMMENT, DIRECTIVE_TEXT], relevance: 0 },
      },
    ])
    const TEXT_DIRECTIVES = directive(
      [
        'include',
        'payee',
        'tag',
        APPLY + 'tag',
        String.raw`end(?:[ \t]+(?:` + APPLY + '(?:account|tag|fixed|year)|aliases|tag|fixed))?',
        'endfixed',
        'decimal-mark',
        'define',
        'def',
        'assert',
        'check',
        'expr',
        'eval',
        'value',
        'capture',
        'import',
        'python',
      ].join('|'),
      [TRAILING_COMMENT, DIRECTIVE_TEXT]
    )

    return {
      name: 'Ledger',
      aliases: ['hledger', 'journal', 'ldg'],
      disableAutodetect: true,
      contains: [
        // Block comments: `comment` / `test` … `end comment` / `end test`.
        {
          scope: 'comment',
          begin: /^(?:comment|test)\b/,
          end: /^end[ \t]+(?:comment|test)\b/,
          relevance: 0,
        },
        // Whole-line comments, and an indented `;` note under a header.
        { scope: 'comment', begin: /^[;#%|*]/, end: /$/, contains: COMMENT_CONTENTS, relevance: 0 },
        { scope: 'comment', begin: /^[ \t]+;/, end: /$/, contains: COMMENT_CONTENTS, relevance: 0 },
        TRANSACTION,
        PERIODIC,
        AUTOMATED,
        ACCOUNT_DIRECTIVES,
        AMOUNT_DIRECTIVES,
        YEAR_SHORT,
        TIMECLOCK,
        TEXT_DIRECTIVES,
        SUBDIRECTIVE_AMOUNT,
        SUBDIRECTIVE_TEXT,
        POSTING,
      ],
    }
  }
  hljs.registerLanguage('ledger', ledger)
})()
