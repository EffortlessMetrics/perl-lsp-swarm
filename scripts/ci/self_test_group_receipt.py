"""Publish the native leaf's checked-out group and attempt."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess


def subject(env):
    event = json.loads(Path(env['GITHUB_EVENT_PATH']).read_bytes())
    group = event['merge_group']
    base, head = group['base_sha'], group['head_sha']
    run, attempt = env['GITHUB_RUN_ID'], env['GITHUB_RUN_ATTEMPT']
    ref = env['GITHUB_REF']
    if not (env['GITHUB_EVENT_NAME'] == 'merge_group' and event['action'] == 'checks_requested'
            and group['base_ref'] == 'refs/heads/main' and group['head_ref'] == ref
            and ref.startswith('refs/heads/gh-readonly-queue/main/')
            and all(re.fullmatch('[0-9a-f]{40}', sha) and sha != '0' * 40 for sha in (base, head))
            and base != head and head == env['GITHUB_SHA']
            and all(re.fullmatch('[1-9][0-9]*', n) for n in (run, attempt))):
        raise ValueError('invalid native self-test subject')
    actual = subprocess.check_output(['git', 'rev-parse', '--verify', 'HEAD^{commit}'], text=True).strip()
    if actual != head:
        raise ValueError('self-tests ran on a different commit')
    return ':'.join((base, head, run, attempt))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--cell', help='Name of the host or version in a matrix')
    cell = parser.parse_args().cell
    if cell is not None and not re.fullmatch(r'[a-zA-Z0-9]+(?:[.-][a-zA-Z0-9]+)*', cell):
        parser.error('invalid matrix cell')
    key = 'subject' if cell is None else 'cell_' + re.sub(r'[.-]', '_', cell)
    value = subject(os.environ)
    with Path(os.environ['GITHUB_OUTPUT']).open('a', encoding='utf-8') as out:
        print(key + '=' + value, file=out)
