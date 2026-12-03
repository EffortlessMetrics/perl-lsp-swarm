"""Native event, Git trees and queue connection are inert controlled responses."""
from copy import deepcopy
import json
import subprocess
from unittest.mock import patch
import unittest
from urllib.parse import quote

from scripts.ci import native_group_members as groups

B = '5dfecf1602bbcd83494893840c0f8795dba492e0'
H = 'd1ea95fd0c2d7166c6943d9cd1f870e7bc304fb1'
G = '3b7cb31996c2c75a6c96dc22d365a70aedd8d138'
P = 'd' * 40  # The historical PR preview and queue connection were not retained.
TREE = 'bb9f518257d60692b5b318a4fc3ffbcc06ad183d'


def entry(pos, number, pr_id, head, base=None, group=None):
    row = dict(id=f'ENTRY_{pos}', position=pos, enqueuedAt='2026-12-01T12:02:00Z', state='AWAITING_CHECKS' if group else 'QUEUED',
               baseCommit={'oid': base} if base else None, headCommit={'oid': group} if group else None,
               mergeQueue={'id': 'MQ_fixture'})
    row['pullRequest'] = dict(id=pr_id, number=number, state='OPEN', isDraft=False, headRefOid=head,
                              headRepository={'id': groups.NODE}, baseRefName='main', isInMergeQueue=True,
                              mergeQueueEntry=deepcopy(row))
    return row


class Fixture:
    def __init__(self, base=B, head=H, group=G, preview=P, ref=None, number=19295, pr_id='PR_fixture',
                 run_id=43158183620, attempt=1):
        ref = ref or f'refs/heads/gh-readonly-queue/main/pr-{number}-{base}'
        self.event = dict(action='checks_requested', repository=dict(id=groups.REPO_ID, node_id=groups.NODE,
                          full_name=groups.REPO), merge_group=dict(base_sha=base, head_sha=group, head_ref=ref,
                          base_ref='refs/heads/main'))
        self.env = dict(GITHUB_EVENT_NAME='merge_group', GITHUB_REPOSITORY=groups.REPO, GITHUB_SHA=group,
                        GITHUB_REF=ref, GITHUB_RUN_ID=str(run_id), GITHUB_RUN_ATTEMPT=str(attempt))
        self.subject = groups.event_subject(self.event, self.env)
        self.con = dict(totalCount=1, pageInfo={'hasNextPage': False}, nodes=[entry(1, number, pr_id, head, base, group)])
        self.config = dict(maximumEntriesToBuild=1, maximumEntriesToMerge=1, minimumEntriesToMerge=1,
                           mergeMethod='SQUASH', mergingStrategy='ALLGREEN')
        self.repo = dict(id=groups.NODE, databaseId=groups.REPO_ID, nameWithOwner=groups.REPO,
                         mergeQueue=dict(id='MQ_fixture', configuration=self.config, entries=self.con))
        self.run = dict(id=run_id, run_attempt=attempt, event='merge_group', workflow_id=12, path=groups.WORKFLOW,
                        status='in_progress', conclusion=None, created_at='2026-12-01T12:03:00Z', head_sha=group, head_branch=ref.removeprefix('refs/heads/'),
                        repository={'id': groups.REPO_ID}, head_repository={'id': groups.REPO_ID}, check_suite_id=48)
        self.pr = dict(number=number, node_id=pr_id, state='open', draft=False, merge_commit_sha=preview,
                       head={'sha': head, 'repo': {'id': groups.REPO_ID}},
                       base={'sha': base, 'ref': 'main', 'repo': {'id': groups.REPO_ID}})
        self.g = dict(sha=group, tree={'sha': TREE}, parents=[{'sha': base}])
        self.p = dict(sha=preview, tree={'sha': TREE}, parents=[{'sha': base}, {'sha': head}])
        self.rows = {groups.PREFIX + path: row for path, row in {
            '/actions/workflows/ci-group.yml': dict(id=12, path=groups.WORKFLOW, state='active'),
            f'/actions/runs/{run_id}': self.run, f'/actions/runs/{run_id}/attempts/{attempt}': deepcopy(self.run),
            '/check-suites/48': dict(id=48, app={'id': 15368}, head_sha=group), f'/pulls/{number}': self.pr,
            f'/git/commits/{group}': self.g, f'/git/commits/{preview}': self.p}.items()}
        for name, sha in (('refs/heads/main', base), (ref, group), (f'refs/pull/{number}/merge', preview)):
            self.rows[groups.PREFIX + '/git/ref/' + quote(name.removeprefix('refs/'), safe='')] = dict(
                ref=name, object={'type': 'commit', 'sha': sha})

    def get(self, path):
        return deepcopy(self.rows[path])

    def queue(self):
        return deepcopy(self.repo)


class MemberTests(unittest.TestCase):
    def test_singleton_and_later_unbuilt_fifo_entry(self):
        f = Fixture()
        receipt = groups.read_members(f, f.subject)
        self.assertEqual(receipt['members'], [dict(number=19295, head=H, preview=P, enqueued_at='2026-12-01T12:02:00Z', entry_id='ENTRY_1', pr_id='PR_fixture')])
        f.con['nodes'].insert(0, entry(2, 19301, 'PR_other', '7'*40))
        f.con['totalCount'] = 2
        self.assertEqual(groups.read_members(f, f.subject), receipt)

    def test_different_preceding_group_even_if_its_tree_contribution_is_empty(self):
        f = Fixture()
        f.con['nodes'] = [entry(1, 19301, 'PR_other', H, B, '7'*40), entry(2, 19295, 'PR_fixture', H, B, G)]
        f.con['totalCount'] = 2
        with self.assertRaisesRegex(ValueError, 'first entry'):
            groups.read_members(f, f.subject)

    def test_competing_anchor_and_unresolved_tail(self):
        for base, group in ((B, G), (None, G), (B, None), (B, 'e' * 40)):
            f = Fixture()
            f.con['nodes'].append(entry(2, 91, 'PR_other', H, base, group))
            f.con['totalCount'] = 2
            with self.subTest(base=base, group=group), self.assertRaisesRegex(ValueError, 'unproven'):
                groups.read_members(f, f.subject)

    def test_truncation_and_position_gaps(self):
        for field, value in (('pageInfo', {'hasNextPage': True}), ('totalCount', 2), ('totalCount', True), ('nodes', [])):
            f = Fixture()
            f.con[field] = value
            with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                groups.read_members(f, f.subject)
        f = Fixture()
        f.con['nodes'].append(entry(3, 91, 'PR_other', H))
        f.con['totalCount'] = 2
        with self.assertRaisesRegex(ValueError, 'ordering'):
            groups.read_members(f, f.subject)

    def test_attested_base_and_group_and_real_preview_must_agree(self):
        for field, wrong in [('p', {'parents': [{'sha': H}, {'sha': B}]}), ('g', {'parents': [{'sha': H}]}),
                             ('p', {'tree': {'sha': 'f'*40}}), ('pr', {'merge_commit_sha': 'e'*40}),
                             ('pr', {'node_id': 'PR_other'}), ('run', {'run_attempt': 8}), ('run', {'event':'pull_request'}),
                             ('run', {'head_sha': H}), ('run', {'status': 'completed'}), ('run', {'path': '.github/workflows/ci.yml'}),
                             ('config', {'maximumEntriesToMerge': 2}), ('config', {'maximumEntriesToBuild': 2}),
                             ('config', {'mergeMethod':'MERGE'}), ('config', {'mergingStrategy':'HEADGREEN'})]:
            f = Fixture()
            getattr(f, field).update(wrong)
            with self.subTest(field=field, wrong=wrong), self.assertRaises(ValueError):
                groups.read_members(f, f.subject)
        f = Fixture()
        f.con['nodes'][0]['pullRequest']['headRefOid'] = 'e'*40
        with self.assertRaisesRegex(ValueError, 'current PR'):
            groups.read_members(f, f.subject)

    def test_queue_ref_and_backlinks_are_checked(self):
        for key in ('id','position','baseCommit','headCommit','mergeQueue'):
            f = Fixture()
            f.con['nodes'][0]['pullRequest']['mergeQueueEntry'][key] = None
            with self.subTest(key=key), self.assertRaises(ValueError):
                groups.read_members(f, f.subject)
        f = Fixture()
        ref = f.subject['head_ref']
        f.rows[groups.PREFIX + '/git/ref/' + quote(ref.removeprefix('refs/'), safe='')]['object']['sha'] = H
        with self.assertRaisesRegex(ValueError, 'ref moved'):
            groups.read_members(f, f.subject)

    def test_member_must_precede_both_native_run_creation_reads(self):
        for wrong in (None, '', '2026-12-01T12:02:00', '2026-13-01T12:02:01Z', '2026-12-01T12:02:00.0000000Z',
                      '2026-12-01T12:03:01Z'):
            f = Fixture()
            row = f.con['nodes'][0]
            row['enqueuedAt'] = row['pullRequest']['mergeQueueEntry']['enqueuedAt'] = wrong
            with self.subTest(value=wrong), self.assertRaises(ValueError):
                groups.read_members(f, f.subject)
        for path in ('/actions/runs/43158183620', '/actions/runs/43158183620/attempts/1'):
            f = Fixture()
            f.rows[groups.PREFIX + path]['created_at'] = '2026-12-01T12:01:59Z'
            with self.subTest(run=path), self.assertRaisesRegex(ValueError, 'after group creation'):
                groups.read_members(f, f.subject)
        f = Fixture()
        del f.run['created_at']
        with self.assertRaisesRegex(ValueError, 'timestamp'):
            groups.read_members(f, f.subject)

    def test_missing_changed_or_replaced_entry_time(self):
        f = Fixture()
        first = groups.read_members(f, f.subject)
        row = f.con['nodes'][0]
        del row['pullRequest']['mergeQueueEntry']['enqueuedAt']
        with self.assertRaises(ValueError):
            groups.read_members(f, f.subject)
        row['pullRequest']['mergeQueueEntry']['enqueuedAt'] = '2026-12-01T12:02:01Z'
        with self.assertRaises(ValueError):
            groups.read_members(f, f.subject)
        row['enqueuedAt'] = '2026-12-01T12:02:01Z'
        self.assertNotEqual(first, groups.read_members(f, f.subject))
        del row['enqueuedAt'], row['pullRequest']['mergeQueueEntry']['enqueuedAt']
        with self.assertRaisesRegex(ValueError, 'timestamp'):
            groups.read_members(f, f.subject)

    def test_only_fixed_read_queries_and_exact_variables_leave_transport(self):
        reader = groups.GroupReader()
        response = subprocess.CompletedProcess([], 0, b'{"data":{"repository":{"id":"R"}}}')
        with patch.object(groups.subprocess, 'run', return_value=response) as cli:
            self.assertEqual(reader.queue(), {'id':'R'})
            self.assertEqual(reader.ref_history(19295, '2026-12-01T12:01:00Z'), {'id':'R'})
            calls = [json.loads(c.kwargs['input']) for c in cli.call_args_list]
            self.assertEqual(calls, [{'query':groups.QUERY, 'variables':{}},
                             {'query':groups.HISTORY, 'variables':{'n':19295, 'since':'2026-12-01T12:01:00Z'}}])
            for query in (groups.QUERY, groups.HISTORY):
                self.assertTrue(query.startswith('query '))
            for args in ((True,'2026-12-01T12:01:00Z'), (19295,'2026-12-01T12:01:00')):
                with self.assertRaises(ValueError):
                    reader.ref_history(*args)
            with self.assertRaises(ValueError):
                reader._read('unknown operation', {})
            self.assertEqual(cli.call_count, 2)

    def test_actual_merge_group_event_only(self):
        f = Fixture()
        for changes in ({'GITHUB_EVENT_NAME': 'workflow_dispatch'}, {'GITHUB_SHA': H}, {'GITHUB_REF':'refs/heads/main'},
                        {'GITHUB_RUN_ATTEMPT':'0'}, {'GITHUB_REPOSITORY':'owner/fork'}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                groups.event_subject(f.event, f.env | changes)
