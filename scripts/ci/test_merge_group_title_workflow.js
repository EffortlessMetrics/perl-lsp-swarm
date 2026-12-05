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
const PREVIEW_SHA = 'a'.repeat(40);
const TREE_SHA = 'bb9f518257d60692b5b318a4fc3ffbcc06ad183d';
const PR_ID = 'pr-node';
const REPO_ID = 'repository-node';
const UPDATED = '2026-11-12T04:55:00Z';
const ENQUEUED = '2026-11-12T04:57:37Z';
const SOURCE_REF = 'openbot/19262-domain6-blob-oid';
const PUSH = { ref: `refs/heads/${SOURCE_REF}`, after: PR_HEAD_SHA, timestamp: '2026-11-12T03:53:32Z' };
const HEAD_REF = `refs/heads/gh-readonly-queue/main/pr-${PR_NUMBER}-${BASE_SHA}`;

const title = (text, login = 'author') => ({ title: text, user: { login }, labels: [] });

function queuePr(overrides = {}) {
  return {
    number: PR_NUMBER, body: null, node_id: PR_ID, updated_at: UPDATED, merge_commit_sha: PREVIEW_SHA,
    state: 'open', draft: false,
    ...title('perf(release): reuse Domain6 listing object ids (#19262)'),
    ...overrides,
    base: { ref: 'main', sha: BASE_SHA, ...(overrides.base || {}) },
    head: { sha: PR_HEAD_SHA, ref: SOURCE_REF, repo: { node_id: REPO_ID }, ...(overrides.head || {}) },
  };
}

function waitingEntry() {
  return { id: 'entry-2', position: 2, state: 'QUEUED', pullRequest: { number: PR_NUMBER + 1 },
    baseCommit: null, headCommit: null };
}

// The captured event above supplied G, B, H and the queue ref. These API
// objects are fixtures for independent native reads, not a hosted observation.
function queueObservation(currentPr) {
  const oid = value => ({ oid: value });
  return {
    id: REPO_ID,
    base: { target: oid(BASE_SHA) },
    group: { target: { oid: GROUP_SHA, tree: oid(TREE_SHA), committedDate: ENQUEUED,
      parents: { totalCount: 1, nodes: [oid(BASE_SHA)] } } },
    mergeQueue: {
      configuration: { maximumEntriesToBuild: 1, maximumEntriesToMerge: 1, mergeMethod: 'SQUASH' },
      entries: { totalCount: 1, pageInfo: { hasNextPage: false }, nodes: [
        { id: 'entry-1', position: 1, state: 'AWAITING_CHECKS', enqueuedAt: ENQUEUED,
          baseCommit: oid(BASE_SHA), headCommit: oid(GROUP_SHA), pullRequest: { number: PR_NUMBER } },
      ] },
    },
    pullRequest: { id: PR_ID, headRefName: SOURCE_REF, headRefOid: PR_HEAD_SHA, headRef: { target: oid(PR_HEAD_SHA) }, headRepository: { id: REPO_ID }, updatedAt: UPDATED, title: currentPr?.title,
      isInMergeQueue: true, mergeQueueEntry: { id: 'entry-1' },
      labels: { pageInfo: { hasNextPage: false }, nodes: [...(currentPr?.labels || [])] },
      potentialMergeCommit: { oid: PREVIEW_SHA, tree: oid(TREE_SHA),
        parents: { totalCount: 2, nodes: [oid(BASE_SHA), oid(PR_HEAD_SHA)] } } },
  };
}

async function runQueue({ mergeGroup = {}, currentPr = queuePr(), pullsGet = null,
    changeObservation = () => {}, activity = [PUSH], runtime = {}, action = 'checks_requested' } = {}) {
  const failures = [];
  const readPrs = [];
  const legacyCalls = [];
  const infos = [];
  const github = {
    request: async (route, params) => {
      assert.equal(route, 'GET /repos/{owner}/{repo}/activity');
      assert.deepEqual(params, { owner: 'owner', repo: 'repo', ref: `refs/heads/${SOURCE_REF}`,
        direction: 'desc', per_page: 1, headers: { 'X-GitHub-Api-Version': '2022-11-28' } });
      return { data: activity };
    },
    graphql: async (query, vars) => {
      assert.match(query, /mergeQueue\(branch: \$branch\)/);
      assert.match(query, /potentialMergeCommit/);
      assert.deepEqual(vars, { owner: 'owner', repo: 'repo', member: PR_NUMBER,
        branch: currentPr.base.ref, base: `refs/heads/${currentPr.base.ref}`, group: context.ref });
      const repository = queueObservation(currentPr);
      changeObservation(repository);
      return { repository };
    },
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
    eventName: 'merge_group', sha: GROUP_SHA,
    ref: typeof mergeGroup.head_ref === 'string'
      ? `refs/heads/${mergeGroup.head_ref.replace(/^refs\/heads\//, '')}` : HEAD_REF,
    ...runtime,
    repo: { owner: 'owner', repo: 'repo' },
    payload: {
      action, repository: { node_id: REPO_ID },
      merge_group: {
        base_sha: BASE_SHA,
        head_sha: GROUP_SHA,
        base_ref: 'refs/heads/main',
        head_ref: HEAD_REF,
        ...mergeGroup,
      },
    },
  };
  const outputs = {};
  const core = {
    setOutput: (name, value) => { outputs[name] = value; },
    setFailed: (message) => failures.push(message),
    info: (message) => infos.push(message),
  };

  // actions/github-script invokes this exact body as an async function.
  const execute = new AsyncFunction('core', 'github', 'context', 'require', 'process', await loadWorkflowScript('merge-group-title-check.yml'));
  await execute(core, github, context, require, {env: {GITHUB_RUN_ID: '915', GITHUB_RUN_ATTEMPT: '2'}});
  if (failures.length) assert.deepEqual(outputs, {});
  return { failures, readPrs, legacyCalls, infos, outputs };
}

// PR-event path: the same body, driven by a pull_request payload. Records the
// mutations the placeholder branch is supposed to make so the non-blocking
// contract (pass, comment, label) is asserted rather than assumed.
async function runPr({ pr, existingComments = [], ref = 'refs/heads/main',
    inputs = {pr_number: String(pr.number), expected_head_sha: PR_HEAD_SHA},
    branch = {name: 'main', protected: true, commit: {sha: BASE_SHA}},
    changeOnRead = () => {}, failLabel = false, writes = [] }) {
  pr = {id: 707, state: 'open', base: {ref: 'main', repo: {id: 17}},
    head: {sha: PR_HEAD_SHA}, ...pr};
  let reads = 0;
  const failures = [];
  const warnings = [];
  const created = [];
  const updated = [];
  const addedLabels = [];
  const removedLabels = [];
  const github = {
    rest: {
      repos: { getBranch: async data => {
        assert.deepEqual(data, {owner:'owner', repo:'repo', branch:'main'});
        return {data: branch};
      }},
      pulls: {
        get: async ({pull_number}) => {
          assert.equal(pull_number, Number(inputs.pr_number));
          const fresh = structuredClone(pr);
          changeOnRead(fresh, ++reads);
          return {data:fresh};
        },
        list: async data => {
          assert.deepEqual(data, {owner:'owner',repo:'repo',state:'open',head:'owner:generated'});
          return {data:[pr]};
        },
      },
      issues: {
        listComments: async () => ({ data: existingComments }),
        createComment: async ({ body }) => {
          writes.push("comment");
          created.push(body);
          return { data: { id: 1 } };
        },
        updateComment: async ({ comment_id: id, body }) => {
          writes.push("comment");
          updated.push({ id, body });
          return { data: { id } };
        },
        addLabels: async ({ labels }) => {
          if (failLabel) throw Error("label write failed");
          writes.push("add");
          addedLabels.push(...labels);
          return { data: [] };
        },
        removeLabel: async ({ name }) => {
          if (failLabel) throw Error("label write failed");
          writes.push("remove");
          removedLabels.push(name);
          return { data: [] };
        },
        get: async () => ({ data: {} }),
      },
    },
  };
  const context = {
    eventName: 'workflow_dispatch', ref, sha: BASE_SHA,
    actor: 'author',
    repo: { owner: 'owner', repo: 'repo' },
    payload: { inputs, repository: { id: 17 } },
  };
  const core = {
    setFailed: (message) => failures.push(message),
    warning: (message) => warnings.push(message),
    info: () => {},
  };

  const execute = new AsyncFunction('core', 'github', 'context', await loadWorkflowScript('pr-title-check.yml'));
  await execute(core, github, context);
  return { failures, warnings, created, updated, addedLabels, removedLabels };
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

test('an unsupported synthetic predecessor fails closed', async () => {
  const predecessor = 'c'.repeat(40);
  const headRef = `refs/heads/gh-readonly-queue/main/pr-${PR_NUMBER}-${predecessor}`;
  const result = await runQueue({
    mergeGroup: { base_sha: predecessor, head_ref: headRef }, runtime: { ref: headRef },
    currentPr: queuePr({ base: { sha: BASE_SHA } }),
  });
  assert.equal(result.failures.length, 1);
  assert.deepEqual(result.infos, []);
});

test('a base branch with regex metacharacters is matched literally', async () => {
  const baseRef = 'release/1.0';
  const result = await runQueue({
    mergeGroup: {
      base_ref: `refs/heads/${baseRef}`,
      head_ref: `refs/heads/gh-readonly-queue/${baseRef}/pr-${PR_NUMBER}-${BASE_SHA}`,
    },
    runtime: { ref: `refs/heads/gh-readonly-queue/${baseRef}/pr-${PR_NUMBER}-${BASE_SHA}` },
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

test('a singleton build permits unbuilt FIFO successors', async () => {
  const result = await runQueue({ changeObservation: r => {
    r.mergeQueue.entries.totalCount++;
    r.mergeQueue.entries.nodes.push(waitingEntry());
  } });
  assert.deepEqual(result.failures, []);
});

test('the runtime group and event must match', async (t) => {
  for (const [name, args] of [
    ['wrong runtime ref', { runtime: { ref: 'refs/heads/main' } }],
    ['wrong runtime SHA', { runtime: { sha: PR_HEAD_SHA } }],
    ['wrong event', { runtime: { eventName: 'pull_request' } }],
    ['wrong action', { action: 'destroyed' }],
    ['group equals base', { runtime: { sha: BASE_SHA }, mergeGroup: { head_sha: BASE_SHA } }],
  ]) await t.test(name, async () => {
    const result = await runQueue(args);
    assert.equal(result.failures.length, 1);
    assert.deepEqual(result.readPrs, []);
    assert.deepEqual(result.infos, []);
  });
});

test('missing, contradictory or changed native evidence fails closed', async (t) => {
  const cases = [
    ['unavailable queue API', () => { throw new Error('forbidden'); }],
    ['repository mismatch', r => { r.id = 'other'; }],
    ['moved base ref', r => { r.base.target.oid = GROUP_SHA; }],
    ['moved group ref', r => { r.group.target.oid = PR_HEAD_SHA; }],
    ['group has multiple parents', r => { r.group.target.parents.totalCount = 2; }],
    ['group parent disagrees', r => { r.group.target.parents.nodes[0].oid = GROUP_SHA; }],
    ['empty queue', (r, e) => { e.totalCount = 0; e.nodes = []; }],
    ['incomplete queue page', (r, e) => { e.pageInfo.hasNextPage = true; }],
    ['missing queue row', (r, e) => { e.totalCount++; }],
    ['multi-build configuration', r => { r.mergeQueue.configuration.maximumEntriesToBuild = 2; }],
    ['entry is another PR', (r, e, first) => { first.pullRequest.number++; }],
    ['entry is another G', (r, e, first) => { first.headCommit.oid = PR_HEAD_SHA; }],
    ['entry lost B', (r, e, first) => { first.baseCommit = null; }],
    ['entry is a new enqueue', (r, e, first) => { first.enqueuedAt = '2026-11-13T00:00:00Z'; }],
    ['position gap', (r, e, first) => { first.position = 2; }],
    ['absent second-head field', (r, e) => {
      const row = waitingEntry(); delete row.headCommit; e.nodes.push(row); e.totalCount++;
    }],
    ['second built PR', (r, e) => {
      const row = waitingEntry(); row.headCommit = { oid: GROUP_SHA }; e.nodes.push(row); e.totalCount++;
    }],
    ['second PR started building', (r, e) => {
      const row = waitingEntry(); row.state = 'AWAITING_CHECKS'; e.nodes.push(row); e.totalCount++;
    }],
    ['duplicate PR', (r, e) => {
      const row = waitingEntry(); row.pullRequest.number = PR_NUMBER; e.nodes.push(row); e.totalCount++;
    }],
    ['deleted source ref', (r, e, first, pr) => { pr.headRef = null; }],
    ['moved head repository', (r, e, first, pr) => { pr.headRepository.id = 'fork'; }],
    ['renamed branch', (r, e, first, pr) => { pr.headRefName = 'other'; }],
    ['changed title exemption', (r, e, first, pr) => { pr.labels.nodes.push({name: 'skip-title-check'}); }],
    ['PR re-enqueued', (r, e, first, pr) => { pr.mergeQueueEntry.id = 'another-entry'; }],
    ['PR left queue', (r, e, first, pr) => { pr.isInMergeQueue = false; }],
    ['changed current PR head', (r, e, first, pr) => { pr.headRefOid = TREE_SHA; }],
    ['changed current title', (r, e, first, pr) => { pr.title = 'edited'; }],
    ['stale PR metadata', (r, e, first, pr) => { pr.updatedAt = null; }],
    ['absent PR preview', (r, e, first, pr) => { pr.potentialMergeCommit = null; }],
    ['preview moved', (r, e, first, pr) => { pr.potentialMergeCommit.oid = TREE_SHA; }],
    ['preview based on another base', (r, e, first, pr) => { pr.potentialMergeCommit.parents.nodes[0].oid = GROUP_SHA; }],
    ['preview built from former H', (r, e, first, pr) => { pr.potentialMergeCommit.parents.nodes[1].oid = GROUP_SHA; }],
    ['squash tree differs from preview', (r, e, first, pr) => { pr.potentialMergeCommit.tree.oid = PR_HEAD_SHA; }],
  ];
  for (const [name, change] of cases) await t.test(name, async () => {
    const result = await runQueue({ changeObservation: r =>
      change(r, r.mergeQueue.entries, r.mergeQueue.entries.nodes[0], r.pullRequest) });
    assert.equal(result.failures.length, 1);
    assert.deepEqual(result.infos, []);
  });
});

test('same-tree replacement and incomplete source activity fail closed', async t => {
  for (const [name, activity] of [
    ['missing recent activity', []],
    ['other source branch', [{ ...PUSH, ref: 'refs/heads/other' }]],
    ['stale tip', [{ ...PUSH, after: BASE_SHA }]],
    ['no activity timestamp', [{ ...PUSH, timestamp: null }]],
    ['ambiguous ordering within the enqueue second', [{ ...PUSH, timestamp: ENQUEUED }]],
  ]) await t.test(name, async () => {
    // The native entry G and preview tree still match; the ref activity must
    // independently prove that H was the source branch tip before enqueue.
    const result = await runQueue({ activity });
    assert.equal(result.failures.length, 1);
    assert.deepEqual(result.infos, []);
  });
});

test('a replacement H with the original squash tree cannot inherit the earlier admission', async () => {
  const replacement = 'c'.repeat(40);
  const result = await runQueue({
    currentPr: queuePr({ head: { sha: replacement } }),
    activity: [{ ...PUSH, after: replacement, timestamp: '2026-11-12T04:57:38Z' }],
    changeObservation: r => {
      r.pullRequest.headRefOid = replacement;
      r.pullRequest.headRef.target.oid = replacement;
      r.pullRequest.potentialMergeCommit.parents.nodes[1].oid = replacement;
    },
  });
  assert.equal(result.failures.length, 1);
  assert.deepEqual(result.infos, []);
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
    ['fork cannot use a local branch activity as its own', queuePr({ head: { repo: { node_id: 'fork' } } })],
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

test('a protected-main dispatch for a placeholder passes, comments, and labels needs-issue-link', async () => {
  const result = await runPr({
    pr: { number: 7, title: 'feat: pending issue (#0000)', user: { login: 'author' }, labels: [] },
  });
  assert.deepEqual(result.failures, []);
  assert.equal(result.created.length, 1);
  assert.match(result.created[0], /placeholder issue reference/);
  assert.match(result.created[0], /<!-- pr-title-check-bot -->/);
  assert.deepEqual(result.addedLabels, ['needs-issue-link']);
  assert.deepEqual(result.removedLabels, []);
});

test('a protected-main placeholder dispatch reuses the existing bot comment', async () => {
  const result = await runPr({
    pr: { number: 7, title: 'feat: pending issue (#0000)', user: { login: 'author' }, labels: [] },
    existingComments: [
      { id: 42, user: { type: 'Bot' }, body: '<!-- pr-title-check-bot -->\nold' },
    ],
  });
  assert.deepEqual(result.failures, []);
  assert.equal(result.created.length, 0);
  assert.equal(result.updated.length, 1);
  assert.equal(result.updated[0].id, 42);
  assert.deepEqual(result.addedLabels, ['needs-issue-link']);
});

test('only validated singleton titles export exact review identity, including exemptions', async () => {
  for (const fields of [{}, {title: 'release', labels: [{name: 'skip-title-check'}]},
                        {title: 'dependency refresh', user: {login: 'dependabot[bot]'}}]) {
    const currentPr = queuePr(fields);
    const result = await runQueue({currentPr});
    assert.deepEqual(result.failures, []);
    assert.deepEqual(result.outputs, {
      member_number: String(PR_NUMBER), member_head: PR_HEAD_SHA, base_sha: BASE_SHA,
      group_sha: GROUP_SHA, group_ref: HEAD_REF, group_subject: [BASE_SHA, GROUP_SHA, '915', '2'].join(':'),
      member_metadata_sha256: require('node:crypto').createHash('sha256').update(JSON.stringify([
        currentPr.title, currentPr.body, currentPr.labels.map(label => label.name)
      ])).digest('hex')
    });
  }
});

test('main dispatch clears the title label only from the exact caller-selected head', async () => {
  const pr = {number:7,title:'fix: real issue (#42)',user:{login:'author'},
    labels:[{name:'needs-issue-link'}]};
  assert.deepEqual((await runPr({pr})).removedLabels, ['needs-issue-link']);
  // The metadata writer can read product-owned PR metadata for a fork. This is
  // a feedback result, never a native title or entry check for that fork.
  assert.deepEqual((await runPr({pr:{...pr,head:{sha:PR_HEAD_SHA,repo:{id:23}}}})).removedLabels,
    ['needs-issue-link']);
  for (const change of [
    {inputs:{}}, {inputs:{pr_number:'7'}}, {inputs:{pr_number:'7',expected_head_sha:'0'.repeat(40)}},
    {inputs:{pr_number:'8',expected_head_sha:PR_HEAD_SHA}},
    {inputs:{pr_number:'7',expected_head_sha:'b'.repeat(40)}},
    {ref:'refs/heads/generated'}, {branch:{name:'main',protected:false,commit:{sha:BASE_SHA}}},
    {branch:{name:'main',protected:true,commit:{sha:'b'.repeat(40)}}},
    {changeOnRead(value) { value.state='closed'; }},
    {changeOnRead(value) { value.base.ref='release'; }},
    {changeOnRead(value) { value.base.repo.id=23; }},
    {changeOnRead(value,n) { if(n===2) value.head.sha='d'.repeat(40); }},
    {changeOnRead(value,n) { if(n===2) value.title='replacement (#0000)'; }},
    {changeOnRead(value,n) { if(n===2) value.labels.push({name:'skip-title-check'}); }},
    {failLabel:true},
  ]) {
    const writes=[];
    await assert.rejects(runPr({pr,writes,...change}));
    assert.deepEqual(writes,[]);
  }
  const writes=[];
  await assert.rejects(runPr({pr,writes,changeOnRead(value,n) {
    if(n===3) value.head.sha='d'.repeat(40);
  }}), /different head/);
  assert.deepEqual(writes,['remove'], 'a change during the REST write must be reported');
});

test('the generated-branch dispatch retains its own PR lookup and reconciliation', async () => {
  const pr = {number:7,title:'fix: generated (#0000)',user:{login:'bot'},labels:[]};
  const result=await runPr({pr,ref:'refs/heads/generated',inputs:{}});
  assert.deepEqual(result.addedLabels,['needs-issue-link']);
});

test('the title writer is manual, takes an exact head, and publishes feedback separately', () => {
  const source = fs.readFileSync(path.join(__dirname, '..', '..', '.github', 'workflows', 'pr-title-check.yml'), 'utf8');
  const trigger = source.split('\non:\n')[1].split('\npermissions:')[0];
  assert.deepEqual([...trigger.matchAll(/^  ([\w-]+):/gm)].map(m => m[1]), ['workflow_dispatch']);
  for (const input of ['pr_number', 'expected_head_sha']) {
    assert.ok(trigger.includes('      ' + input + ':'), input);
  }
  assert.match(source, /permissions:\n  contents: read\n  pull-requests: write\n\njobs:/);
  assert.match(source, /^    name: PR title feedback$/m);
});
