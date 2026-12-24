import * as os from 'os';
import * as path from 'path';

import type { BinaryIdentityResponseV1 } from '../binaryIdentityProtocol.generated';

jest.mock('vscode-languageclient/node', () => ({
  LanguageClient: class {},
  State: { Starting: 'starting', Running: 'running', Stopped: 'stopped' },
  Trace: { Off: 'off', Messages: 'messages', Verbose: 'verbose' },
  TransportKind: { stdio: 0 },
}));

import {
  SHOW_BINARY_IDENTITY_COMMAND,
  showBinaryIdentityStatus,
  type BinaryIdentityCommandHost,
  type BinaryIdentityRequestClient,
} from '../binaryIdentityCommand';
import {
  createBinaryIdentityCommand,
  createBinaryIdentityDialogShow,
  installedIdentityFromManifest,
  resolveSelectedBinaryRole,
} from '../extension';

function response(): BinaryIdentityResponseV1 {
  return {
    feature_version: 1,
    server: {
      schema_version: 'perl_lsp.binary_identity.v1',
      product: {
        name: 'perl-lsp',
        public_repository: 'EffortlessMetrics/perl-lsp',
        development_repository: 'EffortlessMetrics/perl-lsp-swarm',
      },
      binary: {
        executable: 'perllsp',
        cargo_package: 'perllsp',
        role: 'server',
        version: '0.17.0',
      },
      build: {
        source_revision: 'old',
        target: 'x86_64-unknown-linux-gnu',
        identity_state: 'exact',
      },
      artifact: { role: 'managed', candidate_identity: 'old' },
      compatibility: {
        expected_product_identity_version: 1,
        dap_posture: 'preview',
      },
    },
    expected_extension: {
      publisher: 'EffortlessMetrics',
      package_name: 'perl-lsp-rs',
      id: 'EffortlessMetrics.perl-lsp-rs',
      version: '0.18.0',
      candidate_identity: 'rc1',
      target: 'x86_64-unknown-linux-gnu',
      binary_artifact_role: 'managed',
      authority_identity: 'vsix:EffortlessMetrics.perl-lsp-rs',
    },
    server_instance_id: 'server-1',
    environment_snapshot_id: 'env-1',
    compatibility: 'mismatch',
    reasons: ['version_mismatch', 'candidate_mismatch'],
    redacted: true,
  };
}

describe('binary identity command', () => {
  test('exports the stable command identifier', () => {
    expect(SHOW_BINARY_IDENTITY_COMMAND).toBe('perl-lsp.showBinaryIdentity');
  });

  test('requests canonical method and routes managed repair', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const repairManagedPair = jest.fn().mockResolvedValue(undefined);
    const host: BinaryIdentityCommandHost = {
      show: jest.fn().mockResolvedValue('repair_managed_pair'),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair,
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };
    const client: BinaryIdentityRequestClient = { sendRequest: request };

    const presentation = await showBinaryIdentityStatus(client, host, {
      extensionVersion: '0.18.0',
      extensionCandidate: 'rc1',
      expectedTarget: 'x86_64-unknown-linux-gnu',
      selectedRole: 'managed',
      expectedServerInstanceId: 'server-1',
      expectedEnvironmentSnapshotId: 'env-1',
    });

    expect(request).toHaveBeenCalledWith(
      'perl/binaryIdentity',
      expect.objectContaining({
        feature_version: 1,
        expected_extension: expect.objectContaining({
          id: 'EffortlessMetrics.perl-lsp-rs',
          version: '0.18.0',
          // The packaged authority token is version-independent (#10307).
          authority_identity: 'vsix:EffortlessMetrics.perl-lsp-rs',
          candidate_identity: 'rc1',
          target: 'x86_64-unknown-linux-gnu',
        }),
      }),
    );
    expect(presentation.state).toBe('update_or_repair_required');
    expect(repairManagedPair).toHaveBeenCalledTimes(1);
  });

  test('copy action receives only the redacted support packet', async () => {
    const copySupportPacket = jest.fn().mockResolvedValue(undefined);
    const host: BinaryIdentityCommandHost = {
      show: jest.fn().mockResolvedValue('copy_support_packet'),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket,
    };
    const client: BinaryIdentityRequestClient = {
      sendRequest: jest.fn().mockResolvedValue(response()),
    };

    await showBinaryIdentityStatus(client, host, {
      extensionVersion: '0.18.0',
      selectedRole: 'managed',
    });

    expect(copySupportPacket).toHaveBeenCalledTimes(1);
    expect(copySupportPacket.mock.calls[0][0]).toContain('"redacted": true');
  });

  test('production composition delegates the registered command to the identity adapter', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const show = jest.fn().mockResolvedValue(undefined);
    const client: BinaryIdentityRequestClient = { sendRequest: request };
    const host: BinaryIdentityCommandHost = {
      show,
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };

    const command = createBinaryIdentityCommand(
      () => client,
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
    );
    const result = await command();

    expect(request).toHaveBeenCalledWith(
      'perl/binaryIdentity',
      expect.objectContaining({
        expected_extension: expect.objectContaining({
          authority_identity: 'vsix:EffortlessMetrics.perl-lsp-rs',
          version: '0.18.0',
        }),
      }),
    );
    expect(show).toHaveBeenCalledTimes(1);
    expect(result).toEqual(expect.objectContaining({ state: 'update_or_repair_required' }));
  });

  test('installed candidate and target resolve per invocation and omit when unavailable', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const client: BinaryIdentityRequestClient = { sendRequest: request };
    const host: BinaryIdentityCommandHost = {
      show: jest.fn().mockResolvedValue(undefined),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };

    let installed: { candidate: string; target: string } | undefined = {
      candidate: 'rc1',
      target: 'x86_64-unknown-linux-gnu',
    };
    const command = createBinaryIdentityCommand(
      () => client,
      () => ({
        extensionVersion: '0.18.0',
        selectedRole: 'managed' as const,
        ...(installed === undefined
          ? {}
          : { extensionCandidate: installed.candidate, expectedTarget: installed.target }),
      }),
      host,
    );

    await command();
    expect(request).toHaveBeenCalledWith(
      'perl/binaryIdentity',
      expect.objectContaining({
        expected_extension: expect.objectContaining({
          candidate_identity: 'rc1',
          target: 'x86_64-unknown-linux-gnu',
        }),
      }),
    );

    // After a reinstall or on a user-supplied install the manifest is gone;
    // the request omits the expectations instead of carrying stale ones.
    installed = undefined;
    await command();
    const second = request.mock.calls[1][1] as {
      expected_extension: Record<string, unknown>;
    };
    expect(second.expected_extension).not.toHaveProperty('candidate_identity');
    expect(second.expected_extension).not.toHaveProperty('target');
  });

  test('installed identity carries the release-tag token, not the hash-derived cache id', () => {
    // The server compares `candidate_identity` against its build-embedded
    // release tag (`PERL_LSP_CANDIDATE_ID`), so the manifest's `subject.release`
    // — the same tag — is the only comparable value. The manifest's hash-derived
    // `candidate_id` is a local managed-cache key that can never match it.
    const manifest = {
      schema_version: 'managed_candidate_manifest.v1' as const,
      candidate_id: `candidate-${'a'.repeat(64)}`,
      subject: {
        release: 'v0.18.0',
        version: 'v0.18.0',
        target: 'x86_64-unknown-linux-gnu',
        topology_digest: 'sha256:0'.padEnd(71, '0'),
        perllsp_digest: 'sha256:0'.padEnd(71, '0'),
        perl_dap_digest: null,
      },
      verification: {
        perllsp: 'verified' as const,
        perl_dap: 'not_present' as const,
        topology: 'verified' as const,
        provenance: 'verified' as const,
      },
    };
    expect(installedIdentityFromManifest(manifest)).toEqual({
      candidate: 'v0.18.0',
      target: 'x86_64-unknown-linux-gnu',
    });
  });

  test('installed identity omits the expectations for a missing or mistyped subject', () => {
    expect(installedIdentityFromManifest(null)).toBeUndefined();
    expect(installedIdentityFromManifest({})).toBeUndefined();
    expect(
      installedIdentityFromManifest({
        schema_version: 'managed_candidate_manifest.v1',
        candidate_id: `candidate-${'a'.repeat(64)}`,
        subject: { release: 'v0.18.0' },
      }),
    ).toBeUndefined();
    expect(
      installedIdentityFromManifest({
        schema_version: 'managed_candidate_manifest.v1',
        candidate_id: `candidate-${'a'.repeat(64)}`,
        subject: { release: 'v0.18.0', target: 42 },
      }),
    ).toBeUndefined();
    expect(
      installedIdentityFromManifest({
        schema_version: 'managed_candidate_manifest.v1',
        candidate_id: `candidate-${'a'.repeat(64)}`,
        subject: { release: 7, target: 'x86_64-unknown-linux-gnu' },
      }),
    ).toBeUndefined();
  });

  test('production dialog maps the selected action to the governed callback', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const repairManagedPair = jest.fn().mockResolvedValue(undefined);
    const refreshIdentity = jest.fn().mockResolvedValue(undefined);
    const showMessage = jest.fn().mockResolvedValue('Repair managed binary');
    const host: BinaryIdentityCommandHost = {
      show: createBinaryIdentityDialogShow(showMessage),
      refreshIdentity,
      repairManagedPair,
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };

    await createBinaryIdentityCommand(
      () => ({ sendRequest: request }),
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
    )();

    expect(showMessage).toHaveBeenCalledWith(
      expect.stringContaining('repair required'),
      'Repair managed binary',
      'Copy support packet',
    );
    expect(repairManagedPair).toHaveBeenCalledTimes(1);
    expect(refreshIdentity).not.toHaveBeenCalled();
  });

  test('dismissing the production dialog dispatches no action', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const repairManagedPair = jest.fn().mockResolvedValue(undefined);
    const copySupportPacket = jest.fn().mockResolvedValue(undefined);
    const showMessage = jest.fn().mockResolvedValue(undefined);
    const host: BinaryIdentityCommandHost = {
      show: createBinaryIdentityDialogShow(showMessage),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair,
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket,
    };

    await createBinaryIdentityCommand(
      () => ({ sendRequest: request }),
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
    )();

    expect(showMessage).toHaveBeenCalledTimes(1);
    expect(repairManagedPair).not.toHaveBeenCalled();
    expect(copySupportPacket).not.toHaveBeenCalled();
  });

  test('quiet exact-match presentation offers no buttons', async () => {
    const request = jest.fn().mockResolvedValue({
      ...response(),
      compatibility: 'exact_match',
      reasons: ['exact_identity_match'],
    });
    const showMessage = jest.fn().mockResolvedValue(undefined);
    const host: BinaryIdentityCommandHost = {
      show: createBinaryIdentityDialogShow(showMessage),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };

    await createBinaryIdentityCommand(
      () => ({ sendRequest: request }),
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
    )();

    expect(showMessage).toHaveBeenCalledWith(expect.stringContaining('identity verified'));
  });

  test('reports an identity request failure instead of returning unsupported', async () => {
    const reportError = jest.fn();
    const host: BinaryIdentityCommandHost = {
      show: jest.fn().mockResolvedValue(undefined),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };
    const client: BinaryIdentityRequestClient = {
      sendRequest: jest.fn().mockRejectedValue(new Error('method not found')),
    };

    const result = await createBinaryIdentityCommand(
      () => client,
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
      reportError,
    )();

    expect(result).toEqual({ status: 'error', message: 'method not found' });
    expect(reportError).toHaveBeenCalledWith('method not found');
  });

  function recordingHost(action?: string): BinaryIdentityCommandHost & {
    show: jest.Mock;
    repairManagedPair: jest.Mock;
  } {
    return {
      show: jest.fn().mockResolvedValue(action),
      refreshIdentity: jest.fn().mockResolvedValue(undefined),
      repairManagedPair: jest.fn().mockResolvedValue(undefined),
      inspectConfiguredBinary: jest.fn().mockResolvedValue(undefined),
      copySupportPacket: jest.fn().mockResolvedValue(undefined),
    };
  }

  test('a dormant server is started before identity is read', async () => {
    const request = jest.fn().mockResolvedValue(response());
    const client: BinaryIdentityRequestClient = { sendRequest: request };
    let started = false;
    const ensureServer = jest.fn(async () => {
      started = true;
    });
    const host = recordingHost();

    const result = await createBinaryIdentityCommand(
      () => (started ? client : undefined),
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      host,
      () => undefined,
      ensureServer,
    )();

    expect(ensureServer).toHaveBeenCalledTimes(1);
    expect(request).toHaveBeenCalledTimes(1);
    expect(result).toEqual(expect.objectContaining({ state: 'update_or_repair_required' }));
  });

  test('no resolved managed binary after a start attempt offers governed repair', async () => {
    const host = recordingHost('repair_managed_pair');

    const result = await createBinaryIdentityCommand(
      () => undefined,
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed', serverBinaryResolved: false }),
      host,
      () => undefined,
      async () => undefined,
    )();

    expect(result).toEqual(expect.objectContaining({ state: 'managed_binary_missing' }));
    expect(host.show).toHaveBeenCalledTimes(1);
    expect(host.repairManagedPair).toHaveBeenCalledTimes(1);
  });

  test('no server for a configured binary is shown as not_proven, never silently dropped', async () => {
    const host = recordingHost();

    const result = await createBinaryIdentityCommand(
      () => undefined,
      () => ({
        extensionVersion: '0.18.0',
        selectedRole: 'user_supplied',
        serverBinaryResolved: false,
      }),
      host,
    )();

    expect(result).toEqual(expect.objectContaining({ state: 'not_proven', action: 'none' }));
    expect(host.show).toHaveBeenCalledTimes(1);
    expect(host.repairManagedPair).not.toHaveBeenCalled();
  });

  test('a server without the identity handler (-32601) is unsupported, not an error', async () => {
    const reportError = jest.fn();
    const error = Object.assign(new Error('Unhandled method perl/binaryIdentity'), {
      code: -32601,
    });
    const client: BinaryIdentityRequestClient = {
      sendRequest: jest.fn().mockRejectedValue(error),
    };

    const result = await createBinaryIdentityCommand(
      () => client,
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      recordingHost(),
      reportError,
    )();

    expect(result).toEqual(
      expect.objectContaining({ state: 'unsupported', quiet: true, action: 'none' }),
    );
    expect(reportError).not.toHaveBeenCalled();
  });

  test('a malformed identity response is projected as not_proven, not thrown', async () => {
    const client: BinaryIdentityRequestClient = {
      sendRequest: jest.fn().mockResolvedValue({ feature_version: 1 }),
    };
    const reportError = jest.fn();

    const result = await createBinaryIdentityCommand(
      () => client,
      () => ({ extensionVersion: '0.18.0', selectedRole: 'managed' }),
      recordingHost(),
      reportError,
    )();

    expect(result).toEqual(expect.objectContaining({ state: 'not_proven' }));
    expect(reportError).not.toHaveBeenCalled();
  });

  test('an unattributed binary is requested as role unknown, never as managed', async () => {
    const request = jest.fn().mockResolvedValue(response());
    await createBinaryIdentityCommand(
      () => ({ sendRequest: request }),
      () => ({ extensionVersion: '0.18.0', selectedRole: 'unknown' }),
      recordingHost(),
    )();
    const sent = request.mock.calls[0][1] as { expected_extension: Record<string, unknown> };
    expect(sent.expected_extension.binary_artifact_role).toBe('unknown');
  });

  describe('selected binary role attribution', () => {
    const managedPath = path.resolve('/managed/perl-lsp/0.18.0/perllsp');
    const userPath = path.resolve('/opt/wrappers/perllsp-wrapper');

    test('the configured path that actually resolved is user-supplied, whatever its name', () => {
      expect(
        resolveSelectedBinaryRole({
          configuredPath: ` ${userPath} `,
          resolvedPath: userPath,
          managedManifestPresent: false,
          workspaceRoot: undefined,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'user_supplied', serverBinaryResolved: true });
    });

    test('a managed manifest beside the resolved binary is managed', () => {
      expect(
        resolveSelectedBinaryRole({
          configuredPath: undefined,
          resolvedPath: managedPath,
          managedManifestPresent: true,
          workspaceRoot: undefined,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'managed', serverBinaryResolved: true });
    });

    test('a configured path that did not win does not make the resolved binary user-supplied', () => {
      expect(
        resolveSelectedBinaryRole({
          configuredPath: userPath,
          resolvedPath: managedPath,
          managedManifestPresent: true,
          workspaceRoot: undefined,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'managed', serverBinaryResolved: true });
    });

    test('a PATH or bundled binary without a manifest is unknown, not managed', () => {
      expect(
        resolveSelectedBinaryRole({
          configuredPath: '',
          resolvedPath: path.resolve('/usr/local/bin/perllsp'),
          managedManifestPresent: false,
          workspaceRoot: undefined,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'unknown', serverBinaryResolved: true });
    });

    test('nothing resolved after a failed start marks the binary unresolved', () => {
      for (const [configuredPath, selectedRole] of [
        [undefined, 'managed'],
        [userPath, 'user_supplied'],
      ] as const) {
        expect(
          resolveSelectedBinaryRole({
            configuredPath,
            workspaceRoot: undefined,
            resolvedPath: null,
            managedManifestPresent: false,
            resolutionFailed: true,
          }),
        ).toEqual({ selectedRole, serverBinaryResolved: false });
      }
    });

    test('nothing resolved without a failed start (untrusted, dormant) claims no absence', () => {
      const role = resolveSelectedBinaryRole({
        configuredPath: undefined,
        workspaceRoot: undefined,
        resolvedPath: null,
        managedManifestPresent: false,
        resolutionFailed: false,
      });
      expect(role).toEqual({ selectedRole: 'managed' });
      expect(role).not.toHaveProperty('serverBinaryResolved');
    });

    test('home-relative and workspace-relative configured paths are user-supplied', () => {
      const workspaceRoot = path.resolve('/work/project');
      expect(
        resolveSelectedBinaryRole({
          configuredPath: 'tools/perllsp',
          workspaceRoot,
          resolvedPath: path.join(workspaceRoot, 'tools', 'perllsp'),
          managedManifestPresent: true,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'user_supplied', serverBinaryResolved: true });
      expect(
        resolveSelectedBinaryRole({
          configuredPath: '~/bin/perllsp',
          workspaceRoot,
          resolvedPath: path.join(os.homedir(), 'bin', 'perllsp'),
          managedManifestPresent: false,
          resolutionFailed: false,
        }),
      ).toEqual({ selectedRole: 'user_supplied', serverBinaryResolved: true });
    });
  });
});
