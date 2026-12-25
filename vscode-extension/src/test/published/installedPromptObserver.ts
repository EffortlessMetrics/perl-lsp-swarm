import { createRequire } from 'module';
import * as path from 'path';
import * as vscode from 'vscode';

/** One message, picker or dialog the installed extension put in front of the user. */
export interface ObservedPrompt {
  readonly kind: 'information' | 'warning' | 'error' | 'quickPick' | 'inputBox' | 'saveDialog';
  readonly message: string;
  /** Button or list labels offered with the prompt. */
  readonly choices: readonly string[];
}

export interface PromptObserver extends vscode.Disposable {
  readonly prompts: readonly ObservedPrompt[];
  /** Prompts shown since `mark`, a value `prompts.length` had earlier. */
  since: (mark: number) => readonly ObservedPrompt[];
}

/**
 * How a journey answers a prompt. Returning `undefined` leaves the prompt on screen exactly as the
 * extension raised it; returning a label, text or a file
 * presses that button, types that text or picks that file.
 */
export type PromptAnswer = (prompt: ObservedPrompt) => string | vscode.Uri | undefined;

type Raise = (...args: unknown[]) => Thenable<unknown>;

function labelOf(item: unknown): string | undefined {
  if (typeof item === 'string') return item;
  if (typeof item === 'object' && item !== null) {
    const { label, title } = item as { label?: unknown; title?: unknown };
    if (typeof label === 'string') return label;
    if (typeof title === 'string') return title;
  }
  return undefined;
}

/**
 * The `vscode` object the installed extension uses. VS Code gives each extension its own, and
 * requiring `vscode` from the extension's directory returns that one.
 */
export function extensionApi(extension: vscode.Extension<unknown>): typeof vscode {
  const api = createRequire(path.join(extension.extensionPath, 'package.json'))(
    'vscode',
  ) as typeof vscode;
  if (api === vscode) {
    throw new Error('the installed extension must have its own vscode API object');
  }
  return api;
}

/**
 * Record what the installed extension shows the user (#17126).
 *
 * VS Code gives a test no way to read notifications, so the extension's own `window` calls are
 * recorded here. Unless `answer` replies, they then reach VS Code unchanged.
 */
export function observeExtensionPrompts(
  extension: vscode.Extension<unknown>,
  answer: PromptAnswer = () => undefined,
): PromptObserver {
  const target = extensionApi(extension).window as unknown as Record<string, Raise>;
  const prompts: ObservedPrompt[] = [];
  const restore: (() => void)[] = [];

  const wrap = (
    name: string,
    observe: (args: unknown[]) => Promise<{ prompt: ObservedPrompt; items: readonly unknown[] }>,
  ): void => {
    const original = target[name];
    if (original === undefined) throw new Error(`vscode.window.${name} is missing`);
    target[name] = async (...args: unknown[]) => {
      const { prompt, items } = await observe(args);
      prompts.push(prompt);
      const reply = answer(prompt);
      if (reply === undefined) return original.apply(target, args);
      if (typeof reply !== 'string' || prompt.kind === 'inputBox') return reply;
      const chosen = items.find((item) => labelOf(item) === reply);
      if (chosen === undefined) {
        throw new Error(`${JSON.stringify(prompt)} does not offer ${JSON.stringify(reply)}`);
      }
      return chosen;
    };
    restore.push(() => {
      target[name] = original;
    });
  };

  for (const [name, kind] of [
    ['showInformationMessage', 'information'],
    ['showWarningMessage', 'warning'],
    ['showErrorMessage', 'error'],
  ] as const) {
    wrap(name, async ([message, ...rest]) => {
      const items = rest.filter((item) => labelOf(item) !== undefined);
      const choices = items.map((item) => labelOf(item) ?? '');
      return { prompt: { kind, message: String(message), choices }, items };
    });
  }
  wrap('showQuickPick', async ([source, options]) => {
    const items = (await source) as readonly unknown[];
    const choices = items.map((item) => labelOf(item) ?? '');
    const message = (options as vscode.QuickPickOptions | undefined)?.placeHolder ?? '';
    return { prompt: { kind: 'quickPick', message, choices }, items };
  });
  wrap('showInputBox', async ([options]) => {
    const message = (options as vscode.InputBoxOptions | undefined)?.prompt ?? '';
    return { prompt: { kind: 'inputBox', message, choices: [] }, items: [] };
  });
  wrap('showSaveDialog', async ([options]) => {
    const message = (options as vscode.SaveDialogOptions | undefined)?.saveLabel ?? '';
    return { prompt: { kind: 'saveDialog', message, choices: [] }, items: [] };
  });

  return {
    prompts,
    since: (mark) => prompts.slice(mark),
    dispose: () => restore.forEach((undo) => undo()),
  };
}
