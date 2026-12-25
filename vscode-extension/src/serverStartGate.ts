import type * as vscode from 'vscode';
import type { LifecycleSnapshot } from './languageClientLifecycle';

/**
 * Holds editor requests that arrive while the language server is starting.
 *
 * The language client registers its providers before startup finishes, and VS
 * Code asks each of them at once. VS Code keeps the answer for that version of
 * the text, so an early "nothing" stays on screen until the next edit (#19883).
 */
export class ServerStartGate {
  private readonly waiters = new Set<() => void>();

  constructor(
    private readonly snapshot: () => Pick<LifecycleSnapshot, 'state' | 'generation'> | undefined,
  ) {}

  /** Call after every lifecycle transition. */
  public onStateChange(): void {
    for (const recheck of [...this.waiters]) {
      recheck();
    }
  }

  /**
   * Whether the server can answer now, waiting while the current start is still
   * under way. A stopped, failed or replaced server, or a cancelled request,
   * answers false. The lifecycle bounds how long the client may take to start.
   */
  public async ready(token: vscode.CancellationToken): Promise<boolean> {
    const generation = this.snapshot()?.generation;
    const pending = (): boolean => {
      const current = this.snapshot();
      return (
        !token.isCancellationRequested &&
        current?.generation === generation &&
        (current?.state === 'resolving' || current?.state === 'starting')
      );
    };
    if (pending()) {
      await new Promise<void>((resolve) => {
        const recheck = (): void => {
          if (!pending()) {
            this.waiters.delete(recheck);
            cancellation.dispose();
            resolve();
          }
        };
        this.waiters.add(recheck);
        const cancellation = token.onCancellationRequested(recheck);
      });
    }
    const settled = this.snapshot();
    return (
      !token.isCancellationRequested &&
      settled?.generation === generation &&
      settled?.state === 'running'
    );
  }
}
