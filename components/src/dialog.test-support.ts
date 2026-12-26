/** Test helpers for `dialog.ts`: what the dialog on top says, and answering it. */

const topDialog = (): HTMLDialogElement | null =>
  [...document.querySelectorAll('[data-mbr-dialog]')].pop()?.shadowRoot?.querySelector('dialog') ?? null

/** The dialog's message, or `null` when none is up. */
export function dialogMessage(): string | null {
  return topDialog()?.querySelector('p')?.textContent ?? null
}

export function dialogButtons(): HTMLButtonElement[] {
  return [...(topDialog()?.querySelectorAll('button') ?? [])]
}

/** Press the button labelled `label`, and let whoever asked carry on. */
export async function answerDialog(label: string): Promise<void> {
  const button = dialogButtons().find((b) => b.textContent === label)
  if (!button) throw new Error(`no "${label}" button on a dialog`)
  button.click()
  await new Promise((resolve) => setTimeout(resolve, 0))
}
