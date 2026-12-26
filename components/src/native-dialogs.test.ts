/**
 * `window.confirm`, `alert` and `prompt` do nothing in the Mac app: its web view
 * has no panel for them, so `confirm` is always "no". A Delete button built on
 * one looked fine in a browser and did nothing in the app. `dialog.ts` is what
 * to use instead.
 */
import { describe, expect, it } from 'vitest'
import { codeOf, shippedModules } from './source-scan.test-support.ts'

/** `window.confirm` in any use, or a bare `confirm(…)` that is not a method. */
const NATIVE_DIALOG =
  /\b(?:window|globalThis|self)\s*\??\.\s*(?:confirm|alert|prompt)\b|(?<![\w$.#])(?:confirm|alert|prompt)\s*\(/

describe('native dialogs', () => {
  it('are called from nowhere in the front end', () => {
    expect(shippedModules().filter((file) => NATIVE_DIALOG.test(codeOf(file)))).toEqual([])
  })

  it.each([
    'if (window.confirm("x")) go()',
    'const ask = hooks.confirm ?? window.confirm',
    'alert(message)',
    'globalThis.prompt("x")',
  ])('are recognised in %s', (code) => {
    expect(NATIVE_DIALOG.test(code)).toBe(true)
  })

  it.each(['this._confirm(x)', 'hooks.confirm?.(q)', 'alertDialog(message)', 'makeAlert(x)'])(
    'are not mistaken for %s',
    (code) => {
      expect(NATIVE_DIALOG.test(code)).toBe(false)
    }
  )
})
