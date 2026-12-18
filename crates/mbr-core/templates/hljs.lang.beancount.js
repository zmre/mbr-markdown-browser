/*! `beancount` grammar for Highlight.js 11, written for mbr.
 *
 * Not part of highlight.js, which ships no plain-text-accounting grammar. The
 * file name carries no highlight.js version on purpose: scripts/update-assets.sh
 * renames and deletes only the vendored `hljs.lang.<lang>.<version>.js` files.
 *
 * Informed by (no code copied): the Beancount "Language Syntax" document and
 * the beancount TextMate grammar of the vscode-beancount extension.
 *
 * Registered as `beancount`, with the alias `bean`.
 *
 * Beancount is token based (a directive's parts are separated by whitespace,
 * free text is always quoted), so unlike the `ledger` grammar this one is a
 * flat list of tokens; only directive keywords and flags are tied to the date
 * before them, so prose in an org-mode file is not lit up. Every regex is
 * linear in the length of its input, so a long ledger cannot stall the page.
 *
 * Scopes (as atom-one-dark draws them):
 *   meta         dates
 *   keyword      directives (`open`, `txn`, `option`, …) and flags (`*`, `!`)
 *   string       quoted strings (payee, narration, option values)
 *   title.class  account names (`Assets:Bank:Checking`)
 *   number       numbers
 *   type         currencies (`USD`, `VBMPX`)
 *   symbol       `#tags`
 *   link         `^links`
 *   attr         metadata keys (`invoice: "…"`)
 *   literal      `TRUE`, `FALSE`, `NULL`
 *   operator     `@`, `@@`, `{`, `{{`, `}`, `}}`, `~`
 *   section      org-mode headings (`* Banking`)
 *   comment      `;` comments
 */
(() => {
  const beancount = (hljs) => {
    const DATE = /\d{4}[-/]\d{2}[-/]\d{2}/
    const DIRECTIVES = [
      'open',
      'close',
      'commodity',
      'txn',
      'balance',
      'pad',
      'note',
      'document',
      'price',
      'event',
      'query',
      'custom',
    ]
    const TOP_LEVEL_DIRECTIVES = ['option', 'plugin', 'include', 'pushtag', 'poptag', 'pushmeta', 'popmeta']
    // Transaction flags: `*` complete, `!` incomplete, and the single-letter
    // flags Beancount reserves for importers and the like.
    const FLAG = /[*!&#?%PSTCURM]/

    return {
      name: 'Beancount',
      aliases: ['bean'],
      disableAutodetect: true,
      unicodeRegex: true,
      contains: [
        // Org-mode headings, which Beancount ignores.
        { scope: 'section', match: /^\*+[ \t].*$/, relevance: 0 },
        { scope: 'comment', begin: /;/, end: /$/, relevance: 0 },
        // Strings may span lines; `\"` escapes a quote.
        {
          scope: 'string',
          begin: /"/,
          end: /"/,
          contains: [{ match: /\\[\s\S]/, relevance: 0 }],
          relevance: 0,
        },
        // `2024-01-01 open …`, `2024-01-01 * "Payee" "Narration"`.
        {
          match: [DATE, /[ \t]+/, new RegExp('(?:' + DIRECTIVES.join('|') + ')(?![\\p{L}\\p{N}_-])')],
          scope: { 1: 'meta', 3: 'keyword' },
          relevance: 0,
        },
        {
          match: [DATE, /[ \t]+/, new RegExp(FLAG.source + '(?=[ \\t]|$)')],
          scope: { 1: 'meta', 3: 'keyword' },
          relevance: 0,
        },
        { scope: 'meta', match: DATE, relevance: 0 },
        {
          scope: 'keyword',
          match: new RegExp('^(?:' + TOP_LEVEL_DIRECTIVES.join('|') + ')(?![\\p{L}\\p{N}_-])'),
          relevance: 0,
        },
        // A flag on a posting: `  ! Assets:Cash  10 USD`.
        {
          match: [/^[ \t]+/, new RegExp(FLAG.source + '(?=[ \\t])')],
          scope: { 2: 'keyword' },
          relevance: 0,
        },
        // Metadata: `  invoice: "2024-001"`.
        {
          match: [/^[ \t]+/, /[a-z][\p{L}\p{N}_-]*:(?=[ \t]|$)/],
          scope: { 2: 'attr' },
          relevance: 0,
        },
        { scope: 'symbol', match: /#[\p{L}\p{N}_/.-]+/, relevance: 0 },
        { scope: 'link', match: /\^[\p{L}\p{N}_/.-]+/, relevance: 0 },
        // `Assets:Bank:Checking`; root names are configurable (`option
        // "name_assets"`), so any capitalized root with one or more parts.
        {
          scope: 'title.class',
          match: /\p{Lu}[\p{L}\p{N}-]*(?::[\p{Lu}\p{N}][\p{L}\p{N}-]*)+/,
          relevance: 0,
        },
        { scope: 'literal', match: /\b(?:TRUE|FALSE|NULL)\b/, relevance: 0 },
        // Currencies: upper case, 2–24 characters, may hold `'._-` inside
        // (and start with `/` for some futures symbols).
        {
          scope: 'type',
          match: /(?:\b\p{Lu}|\/)[\p{Lu}\p{N}'._-]*[\p{Lu}\p{N}](?![\p{L}\p{N}_])/,
          relevance: 0,
        },
        {
          scope: 'number',
          match: /[-+]?(?:\d+(?:,\d{3})*(?:\.\d*)?|\.\d+)/,
          relevance: 0,
        },
        { scope: 'operator', match: /@@?|\{\{?|\}\}?|~/, relevance: 0 },
      ],
    }
  }
  hljs.registerLanguage('beancount', beancount)
})()
