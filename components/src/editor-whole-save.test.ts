/**
 * The question asked before a save that has to rewrite the whole note
 * (`editor-minimal-diff.ts` could not keep the untouched blocks as authored).
 * It is a dialog of our own, so unlike `window.confirm` it does not stop the
 * page: a second Save has to be held off while it is open.
 */
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { answerDialog, dialogMessage } from './dialog.test-support.js';
import { openEditor } from './editor-crepe.js';

const saver = vi.hoisted(() => ({ body: '' }));

vi.mock('./editor-core.js', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./editor-core.js')>()),
  createBodySaver: () => ({
    body: () => ({ body: saver.body, whole: true }),
    rewritten: { ifEdited: [], onSave: [{ start: 2, end: 3 }] },
  }),
}));

let posts: string[];
let modal: HTMLElement;
const save = () => modal.querySelector<HTMLButtonElement>('.mbr-editor-save')!;
const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

beforeEach(async () => {
  posts = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (_url: string, init?: RequestInit) => {
      if (init?.method === 'POST') posts.push(JSON.parse(String(init.body)).content);
      return new Response('one\n', { status: 200, headers: { 'X-MBR-Content-Hash': 'h' } });
    }),
  );
  saver.body = 'one\n';
  await openEditor({ rawUrl: '/raw', saveUrl: '/edit', filePath: 'n.md', onClose: () => {} });
  modal = document.querySelector<HTMLElement>('.mbr-editor-modal')!;
  saver.body = 'one, edited\n';
});

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.innerHTML = '';
});

it('asks once, however often Save is pressed, and saves once', async () => {
  save().click();
  save().click();
  await tick();
  expect(document.querySelectorAll('[data-mbr-dialog]')).toHaveLength(1);
  expect(dialogMessage()).toContain('rewrites the whole note');
  expect(posts).toEqual([]);

  await answerDialog('Save anyway');
  expect(posts).toEqual(['one, edited\n']);
});

it('saves nothing on Cancel, and Save works again', async () => {
  save().click();
  await tick();
  await answerDialog('Cancel');
  expect(posts).toEqual([]);
  expect(modal.querySelector('.status')?.textContent).toBe('Not saved.');

  save().click();
  await tick();
  expect(dialogMessage()).not.toBeNull();
});

it('keeps Escape from closing the editor behind the question', async () => {
  save().click();
  await tick();
  document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  await tick();
  expect(dialogMessage()).toBeNull();
  expect(document.querySelector('.mbr-editor-modal')).not.toBeNull();
  expect(document.querySelector('.mbr-picker-backdrop')).toBeNull();
});
