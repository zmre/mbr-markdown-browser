import { afterEach, describe, expect, it, vi } from 'vitest'
import { alertDialog, confirmDialog, isDialogOpen } from './dialog.ts'
import { answerDialog, dialogButtons, dialogMessage } from './dialog.test-support.ts'

const ask = (options = {}) => confirmDialog({ message: 'Go on?', confirmLabel: 'Go', ...options })
const key = (init: KeyboardEventInit) =>
  document.body.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, cancelable: true, composed: true, ...init }))
/** happy-dom names the button itself where a browser would name its shadow host. */
const focused = () => (document.activeElement?.shadowRoot?.activeElement ?? document.activeElement)?.textContent

afterEach(() => {
  document.body.innerHTML = ''
})

describe('confirmDialog', () => {
  it('resolves with the button pressed, and leaves nothing behind', async () => {
    const yes = ask()
    expect(isDialogOpen()).toBe(true)
    expect(dialogMessage()).toBe('Go on?')
    expect(dialogButtons().map((b) => b.textContent)).toEqual(['Cancel', 'Go'])
    await answerDialog('Go')
    expect(await yes).toBe(true)
    expect(isDialogOpen()).toBe(false)

    const no = ask()
    await answerDialog('Cancel')
    expect(await no).toBe(false)
  })

  it('takes Escape and a click on the backdrop for a no', async () => {
    const first = ask()
    expect(key({ key: 'Escape' })).toBe(false)
    expect(await first).toBe(false)

    const second = ask()
    const dialog = document.querySelector('[data-mbr-dialog]')!.shadowRoot!.querySelector('dialog')!
    dialog.querySelector('p')!.click()
    expect(isDialogOpen()).toBe(true)
    dialog.click()
    expect(await second).toBe(false)
  })

  it('focuses Cancel unless told otherwise', async () => {
    void ask()
    expect(focused()).toBe('Cancel')
    await answerDialog('Cancel')
    void ask({ defaultButton: 'confirm' })
    expect(focused()).toBe('Go')
    await answerDialog('Cancel')
  })

  it('keeps every key from the page behind it, and lets go once answered', async () => {
    const page = vi.fn()
    document.addEventListener('keydown', page)
    void ask()
    key({ key: 'j' })
    key({ key: 's', metaKey: true })
    expect(page).not.toHaveBeenCalled()
    await answerDialog('Cancel')
    key({ key: 'j' })
    expect(page).toHaveBeenCalledOnce()
    document.removeEventListener('keydown', page)
  })

  it('answers only the one on top on Escape', async () => {
    const below = vi.fn()
    void ask({ message: 'below' }).then(below)
    const above = ask({ message: 'above' })
    key({ key: 'Escape' })
    expect(await above).toBe(false)
    expect(dialogMessage()).toBe('below')
    expect(below).not.toHaveBeenCalled()
    await answerDialog('Go')
    expect(below).toHaveBeenCalledWith(true)
  })

  it('shows markup as text', async () => {
    void ask({ title: '<b>t</b>', message: '<img src=x>' })
    expect(dialogMessage()).toBe('<img src=x>')
    await answerDialog('Cancel')
  })
})

describe('alertDialog', () => {
  it('has one button and resolves when it is dismissed', async () => {
    const done = alertDialog('It broke.')
    expect(dialogButtons().map((b) => b.textContent)).toEqual(['OK'])
    key({ key: 'Escape' })
    await expect(done).resolves.toBeUndefined()
  })
})
