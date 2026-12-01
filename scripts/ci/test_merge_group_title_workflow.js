'use strict';

// Execute the real actions/github-script body with synthetic API responses.
// This deliberately reads no policy copy and performs no network access.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;

async function loadWorkflowScript(workflowFile) {
  const workflow = fs.readFileSync(
    path.join(__dirname, '..', '..', '.github', 'workflows', workflowFile),
    'utf8',
  );
  const lines = workflow.split(/\r?\n/);
  const start = lines.indexOf('          script: |');
  assert.notEqual(start, -1, 'the workflow keeps its executable github-script body');
  // Keep blank lines inside the block and stop at the first non-empty line
  // that is not indented as script body. A filter would silently drop blank
  // lines and could keep lines after the block that share the indent.
  const body = [];
  for (const line of lines.slice(start + 1)) {
    if (line.trim() === '') {
      body.push('');
      continue;
    }
    if (!line.startsWith('            ')) break;
    body.push(line.slice(12));
  }
  return body.join('\n');
}

// Captured from native squash-queue run 43158183620. PR #19295 was open when
// this event ran; its current merged state is deliberately not replayed here.
const BASE_SHA = '5dfecf1602bbcd83494893840c0f8795dba492e0';
const GROUP_SHA = '3b7cb31996c2c75a6c96dc22d365a70aedd8d138';
const PR_HEAD_SHA = 'd1ea95fd0c2d7166c6943d9cd1f870e7bc304fb1';
const PR_NUMBER = 19295;
const HEAD_REF = `refs/heads/gh-readonly-queue/main/pr-${PR_NUMBER}-${BASE_SHA}`;

const title = (text, login = 'author') => ({ title: text, user: { login }, labels: [] });

function queuePr(overrides = {}) {
  return {
    number: PR_NUMBER,
    state: 'open',
    ...title('perf(release): reuse Domain6 listing object ids (#19262)'),
    ...overrides,
    base: { ref: 'main', sha: BASE_SHA, ...(overrides.base || {}) },
    head: { sha: PR_HEAD_SHA, ...(overrides.head || {}) },
  };
}

async function runQueue({ mergeGroup = {}, currentPr = queuePr(), pullsGet = null } = {}) {
  const failures = [];
  const readPrs = [];
  const legacyCalls = [];
  const infos = [];
  const github = {
    rest: {
      repos: {
        // The native control has one synthetic G commit and no associated PR.
        // The repaired path must neither call nor depend on these legacy APIs.
        compareCommitsWithBasehead: async () => {
          legacyCalls.push('compare');
          return {
            data: {
              status: 'ahead',
              total_commits: 1,
              commits: [{ sha: GROUP_SHA, parents: [{ sha: BASE_SHA }] }],
            },
          };
        },
        listPullRequestsAssociatedWithCommit: async () => {
          legacyCalls.push('association');
          return { data: [] };
        },
      },
      pulls: {
        get: async ({ pull_number: number }) => {
          readPrs.push(number);
          if (pullsGet) return pullsGet(number);
          if (!currentPr) throw new Error('PR not found');
          return { data: currentPr };
        },
      },
    },
  };
  const context = {
    eventName: 'merge_group',
    repo: { owner: 'owner', repo: 'repo' },
    payload: {
      merge_group: {
        base_sha: BASE_SHA,
        head_sha: GROUP_SHA,
        base_ref: 'refs/heads/main',
        head_ref: HEAD_REF,
        ...mergeGroup,
      },
    },
  };
  const core = {
    setFailed: (message) => failures.push(message),
    info: (message) => infos.push(message),
  };

  // actions/github-script invokes this exact body as an async function.
  const execute = new AsyncFunction('core', 'github', 'context', await loadWorkflowScript('merge-group-title-check.yml'));
  await execute(core, github, context);
  return { failures, readPrs, legacyCalls, infos };
}

// Execute the native PR script with current REST-shaped metadata. Every write
// is a tripwire; read-only forks must get the same title verdict as same-repo PRs.
function ordinaryPr(overrides = {}) {
  return {
    number: 7, id: 107, node_id: 'PR_fixture_7', state: 'open', merged: false, draft: false,
    ...title('feat: title transport (#18255)'),
    ...overrides,
    base: { ref: 'main', sha: BASE_SHA, repo: { id: 1, full_name: 'owner/repo' }, ...(overrides.base || {}) },
    head: { sha: PR_HEAD_SHA, ref: 'feature', repo: { id: 2, full_name: 'fork/repo' }, ...(overrides.head || {}) },
  };
}

async function runPr({
  pr = ordinaryPr(), currentPr, closingPr, actor = 'author', eventName = 'pull_request',
  payloadOverrides = {}, readFailureAt = 0, issueFailure = false, script = null,
  denyWrites = true, existingComments = [],
} = {}) {
  pr = ordinaryPr(pr);
  if (currentPr === undefined) currentPr = pr;
  if (closingPr === undefined) closingPr = currentPr;
  const failures = [], warnings = [], infos = [], reads = [], writes = [], issueReads = [];
  const outputs = {};
  const write = async (method, args) => {
    writes.push({ method, args });
    if (denyWrites) throw new Error('write forbidden on read-only token');
    return { data: {} };
  };
  const github = {
    rest: {
      pulls: {
        get: async (args) => {
          reads.push(args);
          if (reads.length === readFailureAt) throw new Error('metadata API unavailable');
          return { data: structuredClone(reads.length === 1 ? currentPr : closingPr) };
        },
        list: async () => { throw new Error('branch discovery must not supply title authority'); },
      },
      issues: {
        listComments: async () => ({ data: existingComments }),
        createComment: (args) => write('createComment', args),
        updateComment: (args) => write('updateComment', args),
        addLabels: (args) => write('addLabels', args),
        removeLabel: (args) => write('removeLabel', args),
        get: async (args) => {
          issueReads.push(args);
          if (issueFailure) throw new Error('unknown or inaccessible issue');
          return { data: {} };
        },
      },
    },
  };
  const context = {
    eventName, actor, repo: { owner: 'owner', repo: 'repo' },
    payload: {
      number: pr.number, pull_request: structuredClone(pr),
      repository: { id: 1, full_name: 'owner/repo' }, ...payloadOverrides,
    },
  };
  const core = {
    setFailed: (message) => failures.push(message), warning: (message) => warnings.push(message),
    info: (message) => infos.push(message), setOutput: (key, value) => { outputs[key] = value; },
  };
  const execute = new AsyncFunction('core', 'github', 'context', 'require',
    script === null ? await loadWorkflowScript('pr-title-check.yml') : script);
  await execute(core, github, context, require);
  return { failures, warnings, infos, reads, writes, issueReads, outputs };
}

test('the captured native squash group passes even when its synthetic commit has no associated PR', async () => {
  assert.notEqual(PR_HEAD_SHA, GROUP_SHA, 'the native PR head and synthetic group head differ');
  const result = await runQueue({
    mergeGroup: { head_ref: HEAD_REF.replace(/^refs\/heads\//, '') },
  });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
  assert.deepEqual(result.legacyCalls, []);
  const passed = result.infos.find((line) => line.includes('title validation passed'));
  assert.ok(passed, 'expected a success log line');
  assert.match(passed, /#19295/);
});

test('the canonical full queue ref form is accepted', async () => {
  const result = await runQueue();
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
  assert.deepEqual(result.legacyCalls, []);
});

test('a queued PR keeps its recorded base SHA when the group builds on an earlier synthetic commit', async () => {
  const result = await runQueue({
    mergeGroup: {
      base_sha: GROUP_SHA,
      head_ref: `refs/heads/gh-readonly-queue/main/pr-${PR_NUMBER}-${GROUP_SHA}`,
    },
    currentPr: queuePr({ base: { sha: BASE_SHA } }),
  });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
  assert.deepEqual(result.legacyCalls, []);
});

test('a base branch with regex metacharacters is matched literally', async () => {
  const baseRef = 'release/1.0';
  const result = await runQueue({
    mergeGroup: {
      base_ref: `refs/heads/${baseRef}`,
      head_ref: `refs/heads/gh-readonly-queue/${baseRef}/pr-${PR_NUMBER}-${BASE_SHA}`,
    },
    currentPr: queuePr({ base: { ref: baseRef } }),
  });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
});

test('missing, malformed, ambiguous, and contradictory queue identities fail before a PR read', async (t) => {
  const queuePrefix = 'refs/heads/gh-readonly-queue/main';
  const cases = [
    ['missing head_ref', { head_ref: null }],
    ['missing base_sha', { base_sha: null }],
    ['missing head_sha', { head_sha: null }],
    ['missing base_ref', { base_ref: null }],
    ['malformed base_sha', { base_sha: 'base' }],
    ['malformed head_sha', { head_sha: 'group' }],
    ['double ref prefix', { head_ref: `refs/heads/${HEAD_REF}` }],
    ['missing PR number', { head_ref: `${queuePrefix}/pr--${BASE_SHA}` }],
    ['zero PR number', { head_ref: `${queuePrefix}/pr-0-${BASE_SHA}` }],
    ['unsafe PR number', { head_ref: `${queuePrefix}/pr-9007199254740992-${BASE_SHA}` }],
    ['multiple PR components', { head_ref: `${queuePrefix}/pr-19295-pr-19296-${BASE_SHA}` }],
    ['trailing data', { head_ref: `${HEAD_REF}-extra` }],
    ['base branch contradiction', { head_ref: `refs/heads/gh-readonly-queue/other/pr-${PR_NUMBER}-${BASE_SHA}` }],
    ['base SHA contradiction', { head_ref: `${queuePrefix}/pr-${PR_NUMBER}-${GROUP_SHA}` }],
    ['regex is not a base branch wildcard', {
      base_ref: 'refs/heads/release/1.0',
      head_ref: `refs/heads/gh-readonly-queue/release/1x0/pr-${PR_NUMBER}-${BASE_SHA}`,
    }],
  ];
  for (const [name, mergeGroup] of cases) {
    await t.test(name, async () => {
      const result = await runQueue({ mergeGroup });
      assert.equal(result.failures.length, 1);
      assert.match(result.failures[0], /merge_group/);
      assert.deepEqual(result.readPrs, []);
      assert.deepEqual(result.legacyCalls, []);
    });
  }
});

test('an absent PR fails closed instead of producing a zero-member success', async () => {
  const result = await runQueue({ currentPr: null });
  assert.equal(result.failures.length, 1);
  assert.match(result.failures[0], /#19295.*could not re-read current title/);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
  assert.deepEqual(result.legacyCalls, []);
});

test('contradictory current PR identity fails closed', async (t) => {
  const cases = [
    ['wrong number', queuePr({ number: PR_NUMBER + 1 })],
    ['closed state', queuePr({ state: 'closed' })],
    ['edited base branch', queuePr({ base: { ref: 'other' } })],
    ['missing current head SHA', queuePr({ head: { sha: null } })],
    ['malformed current head SHA', queuePr({ head: { sha: 'head' } })],
  ];
  for (const [name, currentPr] of cases) {
    await t.test(name, async () => {
      const result = await runQueue({ currentPr });
      assert.equal(result.failures.length, 1);
      assert.match(result.failures[0], /#19295.*changed state, base, or identity/);
      assert.deepEqual(result.readPrs, [PR_NUMBER]);
      assert.deepEqual(result.legacyCalls, []);
    });
  }
});

test('a title edited after an earlier green validation fails the next run', async () => {
  const beforeEdit = await runQueue();
  assert.deepEqual(beforeEdit.failures, []);

  const afterEdit = await runQueue({
    currentPr: queuePr(title('edited to remove the issue reference')),
  });
  assert.equal(afterEdit.failures.length, 1);
  assert.match(afterEdit.failures[0], /#19295: no issue reference/);
  assert.deepEqual(afterEdit.readPrs, [PR_NUMBER]);
});

test('a dependabot lookalike author gets no exemption', async () => {
  const result = await runQueue({
    currentPr: queuePr(title('no issue reference', 'not-dependabot-person')),
  });
  assert.equal(result.failures.length, 1);
  assert.match(result.failures[0], /#19295: no issue reference/);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
});

test('the exact dependabot identity remains exempt', async () => {
  const result = await runQueue({
    currentPr: queuePr(title('dependency: automated update', 'dependabot[bot]')),
  });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.readPrs, [PR_NUMBER]);
});

test('a PR-event placeholder passes without comment or label authority', async () => {
  const result = await runPr({ pr: title('feat: pending issue (#0000)') });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.writes, []);
  assert.equal(result.outputs.title_disposition, 'placeholder');
  assert.match(result.warnings[0], /format only/);
});

test('an existing placeholder comment and advisory label do not require reconciliation writes', async () => {
  const result = await runPr({
    pr: { ...title('feat: pending issue (#0000)'), labels: [{ name: 'needs-issue-link' }] },
    existingComments: [{ id: 42, user: { type: 'Bot' }, body: '<!-- pr-title-check-bot -->old' }],
  });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.writes, []);
  assert.equal(result.outputs.title_disposition, 'placeholder');
});

const PR_POLICY_CASES = [
  ['missing issue', title('feat: no issue'), false, ''],
  ['empty title', title(''), false, ''],
  ['whitespace title', title('  '), false, ''],
  ['real reference', title('feat: fix (#42)'), true, 'issue', 42],
  ['reference at start', title('#42 fix'), true, 'issue', 42],
  ['embedded word is not reference', title('fix#42'), false, ''],
  ['placeholder zero', title('feat: fix (#0)'), true, 'placeholder'],
  ['placeholder padded', title('feat: fix (#0000)'), true, 'placeholder'],
  ['multiple placeholders', title('feat: fix (#0, #0000)'), true, 'placeholder'],
  ['placeholder then real', title('feat: fix (#0000, #42)'), true, 'issue', 42],
  ['first real reference', title('feat: fix (#11, #42)'), true, 'issue', 11],
  ['padded real reference', title('feat: fix (#0042)'), true, 'issue', 42],
  ['release stamp', title('v1.2.3'), true, 'exempt'],
  ['trimmed bare release', title('  1.2.3  '), true, 'exempt'],
  ['prerelease without issue', title('v1.2.3-rc1'), false, ''],
  ['release prose without issue', title('release v1.2.3'), false, ''],
  ['exact Dependabot author', title('dependency update', 'dependabot[bot]'), true, 'exempt'],
  ['lookalike author', title('dependency update', 'not-dependabot-person'), false, ''],
  ['string exemption label', { ...title('no issue'), labels: ['skip-title-check'] }, true, 'exempt'],
  ['object exemption label', { ...title('no issue'), labels: [{ name: 'skip-title-check' }] }, true, 'exempt'],
  ['lookalike label', { ...title('no issue'), labels: ['skip-title-check-extra'] }, false, ''],
  ['backstop label is not exemption', { ...title('no issue'), labels: ['needs-issue-link'] }, false, ''],
  ['real ref with stale feedback label', { ...title('fix (#42)'), labels: ['needs-issue-link'] }, true, 'issue', 42],
];

test('native PR admission preserves every installed title-policy branch without writes', async (t) => {
  for (const [name, pr, ok, kind, issueNumber] of PR_POLICY_CASES) {
    await t.test(name, async () => {
      const result = await runPr({ pr });
      assert.equal(result.failures.length, ok ? 0 : 1);
      assert.deepEqual(result.writes, []);
      assert.deepEqual(result.reads, Array(2).fill({ owner: 'owner', repo: 'repo', pull_number: 7 }));
      if (ok) assert.equal(result.outputs.title_disposition, kind);
      else assert.deepEqual(result.outputs, {});
      assert.deepEqual(result.issueReads.map((call) => call.issue_number), issueNumber ? [issueNumber] : []);
    });
  }
});

test('the exact Dependabot actor OR author remains exempt; actor lookalikes do not', async () => {
  const actor = await runPr({ pr: title('human-authored no-issue title'), actor: 'dependabot[bot]' });
  assert.deepEqual(actor.failures, []);
  assert.match(actor.infos[0], /dependabot actor/);
  assert.equal(actor.reads.length, 2, 'actor exemption must still close the metadata observation');
  const lookalike = await runPr({ pr: title('no issue'), actor: 'not-dependabot-person' });
  assert.equal(lookalike.failures.length, 1);
});

test('unknown or inaccessible issue lookup stays warning-only, distinct from metadata API failure', async () => {
  const result = await runPr({ issueFailure: true });
  assert.deepEqual(result.failures, []);
  assert.match(result.warnings[0], /was not found/);
  assert.equal(result.reads.length, 2);
  assert.deepEqual(result.writes, []);
});

test('manual, target and group events cannot become ordinary PR authority', async (t) => {
  for (const eventName of ['workflow_dispatch', 'pull_request_target', 'merge_group']) {
    await t.test(eventName, async () => {
      const result = await runPr({ eventName });
      assert.match(result.failures[0], /genuine pull_request/);
      assert.deepEqual(result.reads, []);
      assert.deepEqual(result.outputs, {});
    });
  }
});

test('incomplete or contradictory event identity fails before API access', async (t) => {
  const pr = ordinaryPr();
  const cases = [
    ['missing PR', { pull_request: null }],
    ['missing top-level number', { number: null }],
    ['wrong number', { number: 8 }],
    ['missing repository', { repository: null }],
    ['foreign repository', { repository: { id: 1, full_name: 'other/repo' } }],
    ['missing head', { pull_request: { ...pr, head: {} } }],
    ['malformed head', { pull_request: { ...pr, head: { sha: '--help' } } }],
    ['missing event node identity', { pull_request: { ...pr, node_id: '' } }],
  ];
  for (const [name, payloadOverrides] of cases) {
    await t.test(name, async () => {
      const result = await runPr({ payloadOverrides });
      assert.equal(result.failures.length, 1);
      assert.deepEqual(result.reads, []);
      assert.deepEqual(result.outputs, {});
    });
  }
});

test('current exact PR metadata must be complete and match the event head and repository', async (t) => {
  const cases = [
    ['absent PR', null, /PR identity/],
    ['wrong PR', ordinaryPr({ number: 8 }), /PR identity/],
    ['wrong numeric identity', ordinaryPr({ id: 108 }), /PR identity/],
    ['wrong node identity', ordinaryPr({ node_id: 'PR_other' }), /PR identity/],
    ['closed', ordinaryPr({ state: 'closed' }), /not open/],
    ['merged', ordinaryPr({ merged: true }), /not open/],
    ['missing merged state', ordinaryPr({ merged: undefined }), /not open/],
    ['moved head', ordinaryPr({ head: { sha: 'a'.repeat(40) } }), /head differs/],
    ['missing head', ordinaryPr({ head: { sha: null } }), /head differs/],
    ['wrong base branch', ordinaryPr({ base: { ref: 'elsewhere' } }), /base or repository/],
    ['wrong base repository', ordinaryPr({ base: { repo: { id: 2, full_name: 'owner/repo' } } }), /base or repository/],
    ['wrong base repository name', ordinaryPr({ base: { repo: { id: 1, full_name: 'other/repo' } } }), /base or repository/],
    ['missing base SHA', ordinaryPr({ base: { sha: null } }), /base or repository/],
    ['missing title', ordinaryPr({ title: undefined }), /metadata is incomplete/],
    ['missing author', ordinaryPr({ user: null }), /metadata is incomplete/],
    ['missing draft', ordinaryPr({ draft: undefined }), /metadata is incomplete/],
    ['missing labels', ordinaryPr({ labels: undefined }), /metadata is incomplete/],
    ['malformed label', ordinaryPr({ labels: [{}] }), /metadata is incomplete/],
  ];
  for (const [name, currentPr, message] of cases) {
    await t.test(name, async () => {
      const result = await runPr({ currentPr });
      assert.equal(result.failures.length, 1);
      assert.match(result.failures[0], message);
      assert.equal(result.reads.length, 1);
      assert.deepEqual(result.outputs, {});
      assert.deepEqual(result.writes, []);
    });
  }
});

test('metadata API failures at either read cannot publish a success receipt', async (t) => {
  for (const readFailureAt of [1, 2]) {
    await t.test(`read ${readFailureAt}`, async () => {
      const result = await runPr({ readFailureAt });
      assert.match(result.failures[0], /metadata API unavailable/);
      assert.equal(result.reads.length, readFailureAt);
      assert.deepEqual(result.outputs, {});
    });
  }
});

test('closing read rejects metadata movement even between two otherwise valid verdicts', async (t) => {
  const pr = ordinaryPr();
  const cases = [
    ['valid title changed', ordinaryPr({ title: 'different valid title (#42)' })],
    ['head moved', ordinaryPr({ head: { sha: 'f'.repeat(40) } })],
    ['draft changed', ordinaryPr({ draft: true })],
    ['author changed', ordinaryPr({ user: { login: 'different' } })],
    ['base moved', ordinaryPr({ base: { sha: 'e'.repeat(40) } })],
    ['exemption added', ordinaryPr({ labels: ['skip-title-check'] })],
    ['closed', ordinaryPr({ state: 'closed' })],
    ['PR swapped', ordinaryPr({ number: 8 })],
  ];
  for (const [name, closingPr] of cases) {
    await t.test(name, async () => {
      const result = await runPr({ pr, closingPr });
      assert.equal(result.failures.length, 1);
      assert.equal(result.reads.length, 2);
      assert.deepEqual(result.outputs, {});
    });
  }
  const exempt = ordinaryPr({ title: 'no issue', labels: ['skip-title-check'] });
  const removed = await runPr({ pr: exempt, closingPr: { ...exempt, labels: [] } });
  assert.match(removed.failures[0], /metadata changed/);
  const bot = ordinaryPr({ title: 'no issue', user: { login: 'dependabot[bot]' } });
  const changedAuthor = await runPr({ pr: bot, closingPr: { ...bot, user: { login: 'human' } } });
  assert.match(changedAuthor.failures[0], /metadata changed/);
});

test('unrelated label changes do not make advisory feedback an authority', async () => {
  const result = await runPr({ closingPr: ordinaryPr({ labels: ['needs-issue-link', 'documentation'] }) });
  assert.deepEqual(result.failures, []);
  assert.deepEqual(result.writes, []);
});

test('fork, same-repository and Draft PRs use only read access', async (t) => {
  for (const [name, pr] of [
    ['fork', ordinaryPr()],
    ['same repository', ordinaryPr({ head: { repo: { id: 1, full_name: 'owner/repo' } } })],
    ['Draft', ordinaryPr({ draft: true })],
  ]) {
    await t.test(name, async () => {
      const result = await runPr({ pr, denyWrites: true });
      assert.deepEqual(result.failures, []);
      assert.deepEqual(result.writes, []);
      assert.equal(result.outputs.head_sha, PR_HEAD_SHA);
    });
  }
});

test('same-SHA invalid-to-valid repair reevaluates current metadata and changes the title digest', async () => {
  const old = ordinaryPr({ title: 'first valid (#1)' });
  const initial = await runPr({ pr: old });
  const invalid = await runPr({ pr: old, currentPr: ordinaryPr({ title: 'invalid' }) });
  const fixed = ordinaryPr({ title: 'corrected title (#42)' });
  const repaired = await runPr({ pr: old, currentPr: fixed });
  assert.deepEqual(initial.failures, []);
  assert.equal(invalid.failures.length, 1);
  assert.deepEqual(repaired.failures, []);
  assert.equal(initial.outputs.head_sha, repaired.outputs.head_sha);
  assert.notEqual(initial.outputs.title_digest, repaired.outputs.title_digest);
  assert.equal(repaired.outputs.title_digest, require('node:crypto').createHash('sha256').update(fixed.title).digest('hex'));
});

test('two PRs sharing H cannot exchange metadata even with opposite title results', async () => {
  const first = ordinaryPr();
  const other = ordinaryPr({ number: 8, id: 108, node_id: 'PR_fixture_8', title: 'no issue' });
  assert.equal(first.head.sha, other.head.sha);
  assert.deepEqual((await runPr({ pr: first })).failures, []);
  assert.equal((await runPr({ pr: other })).failures.length, 1);
  const wrong = await runPr({ pr: other, currentPr: first });
  assert.match(wrong.failures[0], /PR identity/);
  assert.deepEqual(wrong.outputs, {});
});
