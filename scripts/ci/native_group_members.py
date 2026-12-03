"""Resolve the first native squash-queue canary. Incomplete or multi-member evidence refuses."""
from datetime import datetime
import json
import re
import subprocess
from urllib.parse import quote

from scripts.ci.hosted_queue_admission import API, REPO

REPO_ID = 1244101844
NODE = 'R_kgDOSid81A'
PREFIX = '/repos/' + REPO
WORKFLOW = '.github/workflows/ci-group.yml'
# The incumbent NativeQueueGroup reader supplies the ordered, complete entry
# connection and nested backlink. Read queue settings in the same observation.
QUERY = '''query NativeQueueGroup {
  repository(owner:"EffortlessMetrics", name:"perl-lsp-swarm") {
    id databaseId nameWithOwner
    mergeQueue(branch:"main") {
      id configuration { maximumEntriesToBuild maximumEntriesToMerge minimumEntriesToMerge mergeMethod mergingStrategy }
      entries(first:100) { totalCount pageInfo { hasNextPage } nodes {
        id position state enqueuedAt baseCommit { oid } headCommit { oid } mergeQueue { id }
        pullRequest { id number state isDraft headRefOid baseRefName headRepository { id }
          isInMergeQueue mergeQueueEntry { id position state enqueuedAt baseCommit { oid } headCommit { oid } mergeQueue { id } }
        }
      } }
    }
  }
}'''

HISTORY = """query GroupMemberRefHistory($n:Int!, $since:DateTime!) {
  repository(owner:"EffortlessMetrics", name:"perl-lsp-swarm") {
    id pullRequest(number:$n) {
      id number headRefOid baseRefName reviewDecision
      timelineItems(first:1, since:$since, itemTypes:[HEAD_REF_FORCE_PUSHED_EVENT, HEAD_REF_DELETED_EVENT,
        HEAD_REF_RESTORED_EVENT, BASE_REF_CHANGED_EVENT, BASE_REF_FORCE_PUSHED_EVENT]) {
        totalCount filteredCount pageCount nodes { __typename } pageInfo { hasNextPage }
      }
    }
  }
}"""


def require(ok, why):
    if not ok:
        raise ValueError('Group membership NOT_PROVEN: ' + why)


def oid(value):
    return isinstance(value, str) and re.fullmatch('[0-9a-f]{40}', value) and value != '0' * 40


def positive(value):
    return type(value) is int and value > 0


def node(value):
    return isinstance(value, str) and re.fullmatch(r'[A-Za-z0-9_=-]{1,512}', value)


def timestamp(value):
    require(isinstance(value, str) and re.fullmatch(
        r'[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,6})?(?:Z|[+-][0-9]{2}:[0-9]{2})', value),
        'missing or ambiguous native timestamp')
    return datetime.fromisoformat(value.replace('Z', '+00:00'))


class GroupReader(API):
    @staticmethod
    def _read(query, variables):
        require(query in (QUERY, HISTORY), 'unsupported native read')
        result = subprocess.run(['gh', 'api', '--hostname', 'github.com', 'graphql', '--input', '-'],
                                input=json.dumps({'query': query, 'variables': variables}).encode(),
                                check=True, capture_output=True, timeout=30)
        require(len(result.stdout) <= 1024 * 1024, 'queue response exceeds bound')
        data = json.loads(result.stdout)
        require('errors' not in data, 'GraphQL returned errors')
        return data['data']['repository']

    def queue(self):
        return self._read(QUERY, {})

    def ref_history(self, number, since):
        require(positive(number), 'invalid timeline PR number')
        timestamp(since)
        return self._read(HISTORY, {'n': number, 'since': since})


def event_subject(event, env):
    group = event['merge_group']
    repo = event['repository']
    ref, base, head = group['head_ref'], group['base_sha'], group['head_sha']
    require(event['action'] == 'checks_requested' and env['GITHUB_EVENT_NAME'] == 'merge_group'
            and repo['full_name'] == env['GITHUB_REPOSITORY'] == REPO
            and repo['id'] == REPO_ID and repo['node_id'] == NODE, 'wrong repository or event')
    require(group['base_ref'] == 'refs/heads/main' and oid(base) and oid(head) and base != head
            and head == env['GITHUB_SHA'] and ref == env['GITHUB_REF'] and isinstance(ref, str)
            and re.fullmatch(r'refs/heads/gh-readonly-queue/main/[A-Za-z0-9_.-]{1,160}', ref)
            and '..' not in ref, 'wrong group base, head or queue ref')
    rid, attempt = env['GITHUB_RUN_ID'], env['GITHUB_RUN_ATTEMPT']
    require(all(isinstance(x, str) and re.fullmatch(r'[1-9][0-9]{0,19}', x) for x in (rid, attempt)),
            'invalid run or attempt')
    return dict(repository_id=REPO_ID, repo_node_id=NODE, base_sha=base, head_sha=head,
                head_ref=ref, run_id=int(rid), run_attempt=int(attempt))


def ref_oid(api, ref):
    row = api.get(PREFIX + '/git/ref/' + quote(ref.removeprefix('refs/'), safe=''))
    require(row['ref'] == ref and row['object']['type'] == 'commit' and oid(row['object']['sha']),
            'unresolved native ref')
    return row['object']['sha']


def verify_run(api, subject):
    rid, attempt, head = subject['run_id'], subject['run_attempt'], subject['head_sha']
    workflow = api.get(PREFIX + '/actions/workflows/ci-group.yml')
    require(workflow['path'] == WORKFLOW and workflow['state'] == 'active' and positive(workflow['id']),
            'unknown native group workflow')
    url = PREFIX + f'/actions/runs/{rid}'
    suite_ids = set()
    creation_times = []
    for path in (url, f'{url}/attempts/{attempt}'):
        run = api.get(path)
        require(run['id'] == rid and run['run_attempt'] == attempt and run['event'] == 'merge_group'
                and run['workflow_id'] == workflow['id'] and run['path'] == WORKFLOW
                and run['status'] == 'in_progress' and run['conclusion'] is None
                and run['head_sha'] == head and run['head_branch'] == subject['head_ref'].removeprefix('refs/heads/')
                and run['repository']['id'] == run['head_repository']['id'] == REPO_ID
                and positive(run['check_suite_id']), 'stale or unrelated group attempt')
        suite_ids.add(run['check_suite_id'])
        creation_times.append(timestamp(run.get('created_at')))
    require(len(suite_ids) == 1, 'ambiguous native check suite')
    suite_id = suite_ids.pop()
    suite = api.get(PREFIX + f'/check-suites/{suite_id}')
    require(suite['id'] == suite_id and suite['app']['id'] == 15368 and suite['head_sha'] == head,
            'unexpected native check suite')
    return min(creation_times)


def singleton(api, subject, run_created):
    repo = api.queue()
    require(repo['id'] == NODE and repo['databaseId'] == REPO_ID and repo['nameWithOwner'] == REPO,
            'wrong native queue repository')
    queue = repo['mergeQueue']
    require(isinstance(queue, dict) and node(queue['id']), 'no native queue')
    config = queue['configuration']
    require(isinstance(config, dict) and all(type(config[k]) is int and config[k] == 1 for k in
            ('maximumEntriesToBuild', 'maximumEntriesToMerge', 'minimumEntriesToMerge'))
            and config['mergeMethod'] == 'SQUASH' and config['mergingStrategy'] == 'ALLGREEN',
            'unexpected queue configuration')
    con = queue['entries']
    rows = con['nodes']
    require(isinstance(rows, list) and positive(con['totalCount']) and len(rows) == con['totalCount'] <= 100
            and con['pageInfo']['hasNextPage'] is False, 'incomplete queue connection')
    positions, numbers, entries, prs = set(), set(), set(), set()
    first = None
    for row in rows:
        pos, pr = row['position'], row['pullRequest']
        nested = pr['mergeQueueEntry']
        require(positive(pos) and node(row['id']) and positive(pr['number']) and node(pr['id'])
                and pr['state'] == 'OPEN' and pr['isDraft'] is False and pr['isInMergeQueue'] is True
                and pr['baseRefName'] == 'main' and pr['headRepository']['id'] == NODE and oid(pr['headRefOid'])
                and row.get('enqueuedAt') == nested.get('enqueuedAt')
                and row['mergeQueue']['id'] == queue['id'] and all(row[k] == nested[k] for k in
                    ('id', 'position', 'state', 'baseCommit', 'headCommit', 'mergeQueue')),
                'entry, current PR and native queue disagree')
        require(pos not in positions and pr['number'] not in numbers and row['id'] not in entries
                and pr['id'] not in prs, 'duplicate queue position, PR or entry')
        positions.add(pos)
        numbers.add(pr['number'])
        entries.add(row['id'])
        prs.add(pr['id'])
        enqueued_at = timestamp(row.get('enqueuedAt'))
        if pos == 1:
            require(enqueued_at <= run_created, 'entry was enqueued after group creation')
            require(row['baseCommit'] == {'oid': subject['base_sha']} and row['headCommit'] == {'oid': subject['head_sha']}
                    and row['state'] in ('QUEUED', 'AWAITING_CHECKS', 'LOCKED', 'MERGEABLE')
                    and pr['headRefOid'] not in (subject['base_sha'], subject['head_sha']), 'first entry is not this G')
            first = dict(number=pr['number'], head=pr['headRefOid'], pr_id=pr['id'], entry_id=row['id'], enqueued_at=row['enqueuedAt'])
        else:
            # A later, still-unbuilt FIFO entry has no base or integration commit.
            # An existing build or a preceding anchor needs stronger group evidence.
            require(row['state'] == 'QUEUED' and row['baseCommit'] is None and row['headCommit'] is None,
                    'multi-entry build is unproven')
    require(positions == set(range(1, len(rows) + 1)) and first is not None, 'incomplete queue ordering')
    return queue['id'], first


def read_members(api, subject):
    """Reacquire this whole manifest at the terminal decision to detect races."""
    run_created = verify_run(api, subject)
    base, group = subject['base_sha'], subject['head_sha']
    require(ref_oid(api, 'refs/heads/main') == base and ref_oid(api, subject['head_ref']) == group,
            'base or queue ref moved')
    queue, member = singleton(api, subject, run_created)
    number, head = member['number'], member['head']
    pr = api.get(PREFIX + f'/pulls/{number}')
    require(pr['number'] == number and pr['node_id'] == member['pr_id'] and pr['state'] == 'open'
            and pr['draft'] is False and pr['base']['sha'] == base and pr['base']['ref'] == 'main'
            and pr['head']['sha'] == head and pr['base']['repo']['id'] == pr['head']['repo']['id'] == REPO_ID,
            'current PR differs from native entry')
    # GitHub produces the PR preview independently. Verify both ordered parents
    # and its immutable Git tree instead of treating a branch name as a member.
    preview = ref_oid(api, f'refs/pull/{number}/merge')
    require(pr['merge_commit_sha'] == preview and preview not in (base, head), 'PR preview unavailable or stale')
    p = api.get(PREFIX + f'/git/commits/{preview}')
    g = api.get(PREFIX + f'/git/commits/{group}')
    require(p['sha'] == preview and [r['sha'] for r in p['parents']] == [base, head]
            and g['sha'] == group and [r['sha'] for r in g['parents']] == [base]
            and oid(g['tree']['sha']) and g['tree']['sha'] == p['tree']['sha'],
            'native squash group differs from exact B/H integration')
    return {**subject, 'queue_id': queue, 'members': [{**member, 'preview': preview}]}
