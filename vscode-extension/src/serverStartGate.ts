import type * as vscode from 'vscode';
import type { LifecycleSnapshot } from './languageClientLifecycle';

/** Longer than the lifecycle's 30 second start limit, so only a stuck start reaches it. */
const MAX_WAIT_MS = 60_000;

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

  /** Whether a start is under way, so a request would have to wait. */
  public get starting(): boolean {
    const state = this.snapshot()?.state;
    return state === 'resolving' || state === 'starting';
  }

  /**
   * Whether the server can answer now, waiting while the current start is still
   * under way. A stopped, failed or replaced server, or a cancelled request,
   * answers false. So does a start that never settles, because callers of
   * `vscode.execute*Provider` commands cannot cancel.
   */
  public async ready(token: vscode.CancellationToken): Promise<boolean> {
    const generation = this.snapshot()?.generation;
    const pending = (): boolean => {
      return (
        !token.isCancellationRequested &&
        this.snapshot()?.generation === generation &&
        this.starting
      );
    };
    if (pending()) {
      await new Promise<void>((resolve) => {
        const release = (): void => {
          clearTimeout(limit);
          this.waiters.delete(recheck);
          cancellation.dispose();
          resolve();
        };
        const recheck = (): void => {
          if (!pending()) {
            release();
          }
        };
        const limit = setTimeout(release, MAX_WAIT_MS);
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
