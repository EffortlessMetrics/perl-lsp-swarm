"""Evaluate the existing title policy for a preapproved native transition PR."""
import base64
import hashlib
import json
import os
import shutil
from datetime import datetime
from pathlib import Path
import subprocess
import sys
from textwrap import dedent
from urllib.parse import urlencode

# The workflow supplies the immutable, independently reviewed transition implementation.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'policy-source/.github/queue-policy'))
import subject
import transition

WORKFLOW = '.github/workflows/transition-pr-title.yml'
MANIFEST = '.github/queue-policy/manifest.json'
TITLE = '.github/workflows/pr-title-check.yml'
TITLE_SHA256 = 'ccf085d5bf32880edd399b25915157fdd17bf63fafa4aca34ed41cb93c1d9fd0'
ORIGINAL = 'c0f1524410e458fc11ecfcec447d89f3155cb3bd'
HOSTING_HEAD = 'ba0accce6d672b9fa3112694cfcadda918e80d7a'


def require(ok, message):
    if not ok:
        raise ValueError(message)


def get(path):
    result = subprocess.run(['gh', 'api', '--hostname', 'github.com', '--method', 'GET', path],
                            check=True, capture_output=True, timeout=25)
    return json.loads(result.stdout)


def file_at(read, repo, path, sha):
    require(subject.oid(sha), 'invalid source ref')
    obj = read(f'{repo}/contents/{path}?ref={sha}')
    require(obj['type'] == 'file' and obj['path'] == path and obj['encoding'] == 'base64'
            and 0 < obj['size'] <= 65536, 'incomplete policy file')
    body = base64.b64decode(''.join(obj['content'].splitlines()), validate=True)
    require(len(body) == obj['size'] and transition.inventory.git_oid(b'blob', body) == obj['sha'], 'wrong policy blob')
    return body


def published_policy(read, opened):
    # main publishes data only. Independently verify the matching manifest on the
    # reviewed head of the merged policy PR, without executing code from main.
    repo = subject.SOURCE
    main = read(repo + '/branches/main')['commit']['sha']
    require(subject.oid(main), 'unresolved policy main')
    manifest = file_at(read, repo, MANIFEST, main)
    history = read(repo + '/commits?' + urlencode({'sha': main, 'path': MANIFEST, 'per_page': 1}))
    change = history[0]['sha']
    require(subject.oid(change), 'missing manifest commit')
    pulls = read(repo + f'/commits/{change}/pulls?per_page=100')
    require(len(pulls) < 100, 'incomplete policy PR history')
    matches = [p for p in pulls if p['merged_at'] and p['merge_commit_sha'] == change and
               p['base']['ref'] == 'main' and p['base']['repo']['id'] == subject.POLICY_ID]
    require(len(matches) == 1, 'policy manifest lacks a unique published PR')
    pr = matches[0]
    require(datetime.fromisoformat(pr['merged_at']) <= datetime.fromisoformat(opened),
            'policy published after product PR opened')
    h, n = pr['head']['sha'], pr['number']
    require(subject.number(n) and manifest == file_at(read, repo, MANIFEST, h), 'reviewed policy manifest differs')
    reviews = read(repo + f'/pulls/{n}/reviews?per_page=100')
    require(len(reviews) < 100, 'incomplete policy reviews')
    decisions = {}
    for r in reviews:
        if r['state'] in ('APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'):
            decisions[r['user']['id']] = r
    require(any(r['state'] == 'APPROVED' and r['commit_id'] == h and r['user']['id'] != pr['user']['id']
                and r['author_association'] in ('OWNER', 'MEMBER', 'COLLABORATOR') and r['submitted_at'] <= pr['merged_at']
                for r in decisions.values()) and all(r['state'] != 'CHANGES_REQUESTED' for r in decisions.values()),
            'policy source has no current independent exact-head approval')
    policy = json.loads(manifest)
    require(policy['schema'] == 2 and policy['product_id'] == subject.PRODUCT_ID, 'unexpected policy schema or product')
    return obj_digest(manifest), policy


def obj_digest(body):
    return hashlib.sha256(body).hexdigest()


def validate_title(read, base, pr, actor):
    # Same normalized pure JS and hash used by the installed Ready verifier.
    src = file_at(read, subject.TARGET, TITLE, base).decode()
    start = src.index('            const RELEASE_STAMP =')
    func = src.index('            const validateTitle =', start)
    end = '\n            };'
    pure = dedent(src[start:src.index(end, func) + len(end)])
    require(obj_digest(pure.encode()) == TITLE_SHA256, 'unknown protected title policy')
    fields = (pr['title'], pr['user']['login'], sorted(x['name'] for x in pr['labels']), actor)
    require(isinstance(fields[0], str) and fields[1] and actor, 'missing title metadata')
    code = pure + "\nconst [title,login,labels,actor]=JSON.parse(require('node:fs').readFileSync(0));\n" + \
           "process.exitCode=(actor==='dependabot[bot]' || validateTitle({title,user:{login},labels}).ok) ? 0 : 1;"
    result = subprocess.run([shutil.which('node') or 'node', '-e', code], input=json.dumps(fields), text=True, timeout=5, env={})
    require(result.returncode == 0, 'current title failed protected policy')
    return fields


def hosting_pr(read, ref):
    query = urlencode(dict(state='all', base='main', head='EffortlessMetrics:' + ref, per_page=2))
    history = read(subject.TARGET + '/pulls?' + query)
    require(isinstance(history, list) and len(history) == 1, 'hosting branch must have one historical PR')
    return history[0]


def require_precursor_landing(api, read, base, head):
    hosting_ref = 'codex/19326-native-queue-hosting-' + HOSTING_HEAD
    prior = transition.product_pr(api, hosting_pr(read, hosting_ref), hosting_ref)
    transition.merged(prior, base, ORIGINAL)
    landing = subject.commit(api, subject.TARGET, base)
    submitted = subject.commit(api, subject.TARGET, HOSTING_HEAD)
    installer = subject.commit(api, subject.TARGET, head)
    require(prior['head']['sha'] == HOSTING_HEAD and landing['tree'] == submitted['tree'] and
            [p['sha'] for p in landing['parents']] == [ORIGINAL] and
            [p['sha'] for p in submitted['parents']] == [ORIGINAL] and
            [p['sha'] for p in installer['parents']] == [base],
            'installer must directly follow the exact hosted precursor landing')


def observe(api, read, policy, event, env):
    pr = event['pull_request']
    base = pr['base']['sha']
    branch = api.get(subject.TARGET + '/branches/main')
    require(branch['name'] == 'main' and branch['protected'] is True and branch['commit']['sha'] == base, 'main moved')
    ids, pt, fork, ref = subject.pr_subject(api, event, env, base)
    head = ids['head']
    require(fork == subject.PRODUCT_ID and not pr['draft'] and env['GITHUB_WORKFLOW_SHA'] == ids['preview'] and
            env['GITHUB_WORKFLOW_REF'] == f'{subject.PRODUCT}/{WORKFLOW}@{ids["ref"]}', 'wrong preview workflow')
    trees = {k: subject.commit(api, subject.TARGET, sha)['tree']['sha'] for k, sha in [('base', base), ('head', head)]}
    require(trees['head'] == pt, 'PR preview differs from candidate')
    pin = policy['installation']
    if ref == 'codex/19326-native-queue-hosting-' + head:
        require(base == ORIGINAL == pin['base'] and head == pin['head'] and pt == pin['tree'] and
                trees['base'] == pin['base_tree'] and transition.inventory.fingerprint(api, head) == policy['steady_generation'],
                'unapproved first protected opening')
        prior = hosting_pr(read, ref)
        require(prior['id'] == pr['id'] and prior['node_id'] == pr['node_id'] and prior['number'] == ids['number'],
                'wrong hosting PR identity')
        mode = 'hosting'
    else:
        forward = ref == transition.branch_for('forward', head)
        require(forward or ref == transition.branch_for('rollback', head), 'wrong transition branch')
        s = dict(phase='pull_request', base=base, **ids, trees={**trees, 'preview': pt})
        edge = transition.coordinates(api, s, pin, policy['steady_generation'])
        if forward:
            require(edge is not None and edge[0] == 'forward', 'PR is not the preapproved forward edge')
            require_precursor_landing(api, read, base, head)
            mode = 'forward'
        else:
            require(edge is not None and edge[0] == 'rollback', 'PR is not the preapproved canonical inverse')
            mode = 'rollback'
    live = api.get(subject.TARGET + f'/pulls/{ids["number"]}')
    require(live['id'] == pr['id'] and live['node_id'] == pr['node_id'] and live['created_at'] == pr['created_at'] and live['state'] == 'open' and
            live['draft'] is False and live['base']['sha'] == base and live['head']['sha'] == head and
            live['head']['ref'] == ref and live['merge_commit_sha'] == ids['preview'], 'PR moved during title read')
    return mode, base, head, ids['preview'], pt, validate_title(read, base, live, env['GITHUB_ACTOR'])


def verify(api, read, event, env):
    require(env['GITHUB_EVENT_NAME'] == 'pull_request' and event['action'] == 'opened' and env['GITHUB_RUN_ATTEMPT'] == '1'
            and env['GITHUB_REPOSITORY'] == subject.PRODUCT == event['repository']['full_name'] and
            event['repository']['id'] == subject.PRODUCT_ID, 'wrong repository, event or attempt')
    opened = event['pull_request']['created_at']
    version, policy = published_policy(read, opened)
    first = observe(api, read, policy, event, env)
    require(observe(api, read, policy, event, env) == first and published_policy(read, opened)[0] == version,
            'transition, title metadata or approved source changed')
    print('Validated %s title on base %s, head %s, preview %s, tree %s' % first[:5])
    return first[:5]


if __name__ == '__main__':
    verify(subject.API(), get, json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_bytes()), os.environ)
