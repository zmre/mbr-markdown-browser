/**
 * mbr's own `confirm` and `alert`.
 *
 * The browser's cannot be relied on: the Mac app's web view (wry) implements no
 * panel for them, so `window.confirm` answers "no" and `window.alert` shows
 * nothing, both at once and in silence. `native-dialogs.test.ts` keeps them from
 * coming back.
 *
 * A native `<dialog>` opened with `showModal()`: the browser puts it above
 * every z-index (the flashcard deck, the editor, a playing slide deck), makes
 * the page behind it inert, and gives the focus back when it closes. It sits in
 * a shadow root of its own on `<body>`, so neither Pico nor a repository's theme
 * restyles its buttons, while the `--pico-*` colours still inherit.
 *
 * Unlike the native calls these return a promise, so the page keeps running
 * while the question is open: re-check anything that may have changed after the
 * `await`.
 *
 * Stateless (what is open is read from the document), so any bundle may import it.
 */

const HOST_ATTRIBUTE = 'data-mbr-dialog'

export interface ConfirmOptions {
  readonly title?: string
  readonly message: string
  /** What saying yes does: "Reload", "Save anyway". */
  readonly confirmLabel: string
  readonly cancelLabel?: string
  /** Which button gets the focus, and so Enter. Cancel, unless saying yes is harmless. */
  readonly defaultButton?: 'confirm' | 'cancel'
}

/** Ask a yes/no question. Escape and a click outside mean no. */
export function confirmDialog(options: ConfirmOptions): Promise<boolean> {
  const { title, message, confirmLabel, cancelLabel = 'Cancel', defaultButton = 'cancel' } = options
  return open(title, message, [
    { label: cancelLabel, answer: false, focus: defaultButton === 'cancel' },
    { label: confirmLabel, answer: true, focus: defaultButton === 'confirm', primary: true },
  ])
}

/** Say something the reader has to see. Resolves when it is dismissed. */
export async function alertDialog(message: string, title?: string): Promise<void> {
  await open(title, message, [{ label: 'OK', answer: true, focus: true, primary: true }])
}

/**
 * Whether one of these dialogs is up. For the overlays that listen for keys on
 * `window` in the capture phase: a listener registered before the dialog's runs
 * first, and has to stand aside by itself.
 */
export function isDialogOpen(): boolean {
  return document.querySelector(`[${HOST_ATTRIBUTE}]`) !== null
}

interface Choice {
  readonly label: string
  readonly answer: boolean
  readonly focus: boolean
  readonly primary?: boolean
}

function open(title: string | undefined, message: string, choices: readonly Choice[]): Promise<boolean> {
  return new Promise((resolve) => {
    const host = document.createElement('div')
    host.setAttribute(HOST_ATTRIBUTE, '')
    const root = host.attachShadow({ mode: 'open' })
    const style = document.createElement('style')
    style.textContent = CSS
    const dialog = document.createElement('dialog')
    dialog.setAttribute('role', 'alertdialog')

    const text = document.createElement('p')
    text.id = 'message'
    text.textContent = message
    dialog.setAttribute('aria-describedby', text.id)
    if (title !== undefined) {
      const heading = document.createElement('h2')
      heading.id = 'title'
      heading.textContent = title
      dialog.setAttribute('aria-labelledby', heading.id)
      dialog.append(heading)
    } else {
      dialog.setAttribute('aria-label', 'mbr')
    }

    const finish = (answer: boolean): void => {
      window.removeEventListener('keydown', onKeydown, true)
      dialog.close()
      host.remove()
      resolve(answer)
    }

    const onKeydown = (e: KeyboardEvent): void => {
      // Two can be up when two writes fail at once; the last one is on top.
      if ([...document.querySelectorAll(`[${HOST_ATTRIBUTE}]`)].pop() !== host) return
      // The page's shortcuts would act on what is behind the dialog. Tab, Space
      // and Enter are the browser's own and still work.
      e.stopPropagation()
      if (e.key !== 'Escape') return
      e.preventDefault()
      finish(false)
    }

    const actions = document.createElement('div')
    actions.className = 'actions'
    const buttons = choices.map((choice) => {
      const button = document.createElement('button')
      button.type = 'button'
      button.textContent = choice.label
      button.classList.toggle('primary', choice.primary === true)
      button.addEventListener('click', () => finish(choice.answer))
      return button
    })
    actions.append(...buttons)
    dialog.append(text, actions)

    // Android's back gesture and the like reach a dialog only as `cancel`.
    dialog.addEventListener('cancel', (e) => {
      e.preventDefault()
      finish(false)
    })
    // The padding is on the contents, so only the backdrop is the dialog itself.
    dialog.addEventListener('click', (e) => {
      if (e.target === dialog) finish(false)
    })

    root.append(style, dialog)
    document.body.append(host)
    window.addEventListener('keydown', onKeydown, true)
    dialog.showModal()
    buttons[choices.findIndex((choice) => choice.focus)]?.focus()
  })
}

const CSS = `
  dialog {
    box-sizing: border-box;
    width: min(26rem, calc(100vw - 2rem));
    max-height: calc(100dvh - 2rem);
    padding: 0;
    overflow-y: auto;
    border: 1px solid var(--pico-muted-border-color, #ccc);
    border-radius: 10px;
    background: var(--pico-card-background-color, #fff);
    color: var(--pico-color, #333);
    box-shadow: 0 16px 48px -12px rgba(0, 0, 0, 0.5);
    font-family: var(--pico-font-family, system-ui, sans-serif);
    font-size: 0.95rem;
    line-height: 1.5;
    text-align: start;
  }

  dialog::backdrop {
    background: rgba(0, 0, 0, 0.45);
  }

  h2 {
    margin: 0;
    padding: 1.1rem 1.25rem 0;
    font-size: 1.05rem;
    font-weight: 600;
  }

  p {
    margin: 0;
    padding: 1.1rem 1.25rem 0;
    overflow-wrap: anywhere;
  }

  h2 + p {
    padding-top: 0.4rem;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: 0.5rem;
    padding: 1.1rem 1.25rem;
  }

  button {
    min-width: 5rem;
    padding: 0.4rem 0.9rem;
    border: 1px solid var(--pico-muted-border-color, #ccc);
    border-radius: 6px;
    background: transparent;
    color: inherit;
    font: inherit;
    font-size: 0.9rem;
    cursor: pointer;
  }

  button:hover {
    background: var(--mbr-control-hover-bg, rgba(127, 127, 127, 0.12));
  }

  button.primary {
    border-color: transparent;
    background: var(--pico-primary-background, #0172ad);
    color: var(--pico-primary-inverse, #fff);
  }

  button.primary:hover {
    background: var(--pico-primary-hover-background, #015887);
  }

  button:focus-visible {
    outline: 2px solid var(--pico-primary, #0172ad);
    outline-offset: 2px;
  }

  @media (max-width: 600px), (pointer: coarse) {
    button {
      min-height: 44px;
    }
  }
`
