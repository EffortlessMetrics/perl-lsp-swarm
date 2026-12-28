import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import { writeFakeTool } from './fakeToolFixture';

// Keep startup pending through the assertions. Stopping the mock lets the
// lifecycle release its real startup deadline during teardown (#17955).
let settleStart: (() => void) | undefined;
const mockLanguageClientStart = jest.fn(
  () =>
    new Promise<void>((resolve) => {
      settleStart = resolve;
    }),
);
const mockLanguageClientStop = jest.fn(async () => {
  settleStart?.();
  settleStart = undefined;
});
const mockLanguageClientDispose = jest.fn(async () => undefined);
const mockLanguageClientSetTrace = jest.fn(async () => undefined);
const mockLanguageClientOnDidChangeState = jest.fn(() => ({ dispose: jest.fn() }));
const mockLanguageClientOnNotification = jest.fn(() => ({ dispose: jest.fn() }));

jest.mock('vscode-languageclient/node', () => ({
  LanguageClient: jest.fn().mockImplementation(() => ({
    initializeResult: { capabilities: {} },
    onDidChangeState: mockLanguageClientOnDidChangeState,
    onNotification: mockLanguageClientOnNotification,
    setTrace: mockLanguageClientSetTrace,
    start: mockLanguageClientStart,
    stop: mockLanguageClientStop,
    dispose: mockLanguageClientDispose,
  })),
  Trace: { Off: 'off', Messages: 'messages', Verbose: 'verbose' },
  TransportKind: { stdio: 0 },
}));

import { activate, deactivate } from '../extension';
// Language-server startup is demand-driven (#8180): activation alone no longer
// starts a client, so these scheduling tests supply the demand a real
// `onLanguage:perl` activation carries.
import { openPerlDocument } from './serverDemandDocuments';

function delay(ms: number): { promise: Promise<'timeout'>; cancel: () => void } {
  let handle: NodeJS.Timeout | undefined;
  const promise = new Promise<'timeout'>((resolve) => {
    handle = setTimeout(() => resolve('timeout'), ms);
  });
  return {
    promise,
    cancel: () => {
      if (handle !== undefined) {
        clearTimeout(handle);
        handle = undefined;
      }
    },
  };
}

async function waitUntil(condition: () => boolean, timeoutMs: number): Promise<void> {
  const startedAt = Date.now();
  while (!condition()) {
    if (Date.now() - startedAt > timeoutMs) {
      throw new Error('condition not met before timeout');
    }
    await new Promise((resolve) => {
      setTimeout(resolve, 10);
    });
  }
}

function makeContext(extensionPath: string): vscode.ExtensionContext {
  const state = {
    get: jest.fn(() => undefined),
    update: jest.fn(async () => undefined),
  };

  return {
    extension: {
      packageJSON: {
        publisher: 'EffortlessMetrics',
        name: 'perl-lsp-rs',
        version: '0.16.0',
      },
    },
    extensionMode: vscode.ExtensionMode.Production,
    extensionPath,
    globalState: state,
    subscriptions: [],
    workspaceState: state,
  } as unknown as vscode.ExtensionContext;
}

describe('extension activation startup scheduling (#3159)', () => {
  const originalSkipStartup = process.env.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP;
  let restoreDocuments: (() => void) | undefined;

  beforeEach(() => {
    restoreDocuments = openPerlDocument();
  });

  afterEach(async () => {
    if (originalSkipStartup === undefined) {
      delete process.env.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP;
    } else {
      process.env.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP = originalSkipStartup;
    }

    await deactivate();
    restoreDocuments?.();
    restoreDocuments = undefined;
    jest.clearAllMocks();
  });

  test('activation resolves even when language client start is still pending', async () => {
    process.env.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP = '0';
    const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-activation-'));
    const serverPath = path.join(
      extensionRoot,
      process.platform === 'win32' ? 'perl-lsp.exe' : 'perl-lsp',
    );
    writeFakeTool(serverPath);

    (vscode.workspace.getConfiguration as jest.Mock).mockImplementation(() => ({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'serverPath') {
          return serverPath;
        }
        if (key === 'autoDownload') {
          return false;
        }
        return defaultValue;
      }),
      has: jest.fn(() => false),
      inspect: jest.fn(),
      update: jest.fn(async () => undefined),
    }));

    const activation = activate(makeContext(extensionRoot));

    const activationTimeout = delay(5_000);
    try {
      await expect(
        Promise.race([activation.then(() => 'activated' as const), activationTimeout.promise]),
      ).resolves.toBe('activated');
    } finally {
      activationTimeout.cancel();
    }
    await waitUntil(() => mockLanguageClientStart.mock.calls.length > 0, 5_000);

    expect(mockLanguageClientStart).toHaveBeenCalledTimes(1);
    expect(mockLanguageClientStop).not.toHaveBeenCalled();
    expect(settleStart).toBeDefined();

    await deactivate();
    expect(mockLanguageClientStop).toHaveBeenCalledTimes(1);
    expect(mockLanguageClientDispose).toHaveBeenCalledTimes(1);
  });
});
