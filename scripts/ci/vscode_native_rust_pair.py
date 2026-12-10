"""Share the reviewed Linux release pair between editor hosts of one native group."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess


# These files describe the other Pages lane, rollback instructions and derived
# cache inventory. The separate digest contains no commands or policy. Every
# other tracked byte/mode/path, including this code and the calling workflow,
# must match the reviewed build before editor-specific builds may be shared.
PROJECTION_FILE = 'scripts/ci/vscode_native_rust_pair.sha256'
EXCLUDED = {
    PROJECTION_FILE.encode('ascii'),
    b'.ci/ci-cache/cache-inventory.v1.json',
    b'.github/workflows/docs-deploy.yml',
    b'scripts/ci/pages_publish_intent.sh',
    b'scripts/ci/test_docs_pages_publication.py',
    b'docs/ci/rollback/README.md',
    b'docs/ci/rollback/legacy-pr-qualification.patch',
    b'docs/ci/rollback/withdraw-queue-shadow.patch',
}
COLD_MAIN = '92928657bd97896f741f4cd92971a79dfa70c7f8'
HELPER = 'scripts/ci/vscode_native_rust_pair.py'
WORKFLOW = '.github/workflows/vscode-current-source-linux-smoke.yml'
SUBJECT_FILE = 'native-subject.txt'
BINARIES = {'perllsp': 'perllsp_sha256', 'perl-dap': 'dap_sha256'}


def projection():
    tree = subprocess.check_output(['git', 'ls-tree', '-rz', '--full-tree', 'HEAD'])
    digest = hashlib.sha256()
    for record in tree.split(b'\0'):
        if record:
            path = record.split(b'\t', 1)[1]
            if path not in EXCLUDED:
                digest.update(record + b'\0')
    return digest.hexdigest() + '\n'


def controls(commit):
    records = subprocess.check_output(['git', 'ls-tree', '-z', '--full-tree', commit, '--',
                                       HELPER, PROJECTION_FILE, WORKFLOW])
    result = {}
    for record in records.split(b'\0'):
        if record:
            kind, name = record.split(b'\t', 1)
            result[name.decode('ascii')] = kind
    return result


def route():
    protected = subprocess.check_output(['git', 'rev-parse', '--verify',
                                        'refs/remotes/origin/main^{commit}'], text=True).strip()
    original, candidate = controls(protected), controls('HEAD')
    if (set(candidate) != {HELPER, PROJECTION_FILE, WORKFLOW} or
            not all(re.fullmatch(rb'100644 blob [0-9a-f]{40}', kind) for kind in candidate.values())):
        return 'per-cell'
    if protected == COLD_MAIN and HELPER not in original and PROJECTION_FILE not in original:
        # The stock main has no installed verifier. Only normal protected review
        # can approve these first-install bytes; the proposal is not prior policy.
        policy = 'HEAD'
    elif original == candidate:
        policy = protected
    else:
        return 'per-cell'
    reviewed = subprocess.check_output(['git', 'show', f'{policy}:{PROJECTION_FILE}'], text=True)
    return 'shared' if projection() == reviewed else 'per-cell'


def github_output(key, value):
    with Path(os.environ['GITHUB_OUTPUT']).open('a', encoding='utf-8') as output:
        print(f'{key}={value}', file=output)


def check_source(path, executable):
    if not stat.S_ISREG(path.lstat().st_mode) or path.stat().st_size == 0:
        raise ValueError(f'missing regular nonempty release binary: {path}')
    if executable and not os.access(path, os.X_OK):
        raise ValueError(f'non-executable release binary: {path}')
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def build_context():
    # perl-lsp-rs/build.rs embeds the exact tag at HEAD, falling back to the
    # abbreviated commit. Git tags can move even when checkout HEAD is fixed.
    tag = subprocess.run(['git', 'describe', '--tags', '--exact-match', 'HEAD'],
                         text=True, capture_output=True)
    revision = (['tag', tag.stdout.strip()] if tag.returncode == 0 else
                ['commit', subprocess.check_output(['git', 'rev-parse', '--short', 'HEAD'], text=True).strip()])
    report = {
        'revision': revision,
        'rustc': subprocess.check_output(['rustc', '-vV'], text=True),
        'cargo': subprocess.check_output(['cargo', '-V'], text=True),
        'git': subprocess.check_output(['git', '--version'], text=True),
        'tools': {name: shutil.which(name) for name in ('git', 'cargo', 'rustc', 'cc', 'gcc', 'ar', 'ld')},
        'environment': {name: os.environ.get(name) for name in (
            'ImageOS', 'ImageVersion', 'RUNNER_ARCH', 'RUNNER_TEMP', 'GITHUB_WORKSPACE',
            'RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'RUSTUP_TOOLCHAIN', 'CARGO_BUILD_TARGET',
            'RUSTC', 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CC', 'AR', 'CFLAGS',
        )},
    }
    if not all(report['environment'][name] for name in ('ImageOS', 'ImageVersion', 'RUNNER_ARCH')):
        raise ValueError('missing hosted image or architecture identity')
    if os.environ.get('FEATURES_TOML_OVERRIDE'):
        raise ValueError('external feature catalog has no shared native release identity')
    return hashlib.sha256(json.dumps(report, sort_keys=True).encode()).hexdigest()


def check_handoff():
    env = os.environ
    if (env['PRODUCER_RESULT'] != 'success' or env['EXPECTED_SUBJECT'] != env['PRODUCER_SUBJECT']
            or not env['EXPECTED_SUBJECT'] or env['PRODUCER_ROUTE'] != route()):
        raise ValueError('native Rust producer does not match this group and attempt')
    if env['PRODUCER_ROUTE'] == 'shared':
        if env['CONTEXT_SHA256'] != build_context():
            raise ValueError('producer and receiver compiler, revision or runner identity differs')
        if env['PROCESS_RESULT'] != 'success':
            raise ValueError('public process tests did not pass for this editor host')
        if (not re.fullmatch('[1-9][0-9]*', env['ARTIFACT_ID'])
                or any(not re.fullmatch('[0-9a-f]{64}', env[key.upper()]) for key in BINARIES.values())):
            raise ValueError('incomplete shared Rust release pair')


def install_pair(source, destination):
    if source.is_symlink() or {f.name for f in source.iterdir()} != {*BINARIES, SUBJECT_FILE}:
        raise ValueError('unexpected members of shared Rust release pair')
    stamp = source / SUBJECT_FILE
    expected = (os.environ['EXPECTED_SUBJECT'] + '\n').encode('ascii')
    if (not stat.S_ISREG(stamp.lstat().st_mode) or stamp.stat().st_size != len(expected)
            or stamp.read_bytes() != expected):
        raise ValueError('downloaded pair belongs to another native group or attempt')
    for name, key in BINARIES.items():
        if check_source(source / name, False) != os.environ[key.upper()]:
            raise ValueError(f'shared Rust binary digest mismatch: {name}')
    destination.mkdir(parents=True, exist_ok=False)
    for name in BINARIES:
        target = destination / name
        shutil.copyfile(source / name, target)
        target.chmod(0o755)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('route')
    commands.add_parser('check')
    commands.add_parser('hash').add_argument('source', type=Path)
    install = commands.add_parser('install')
    install.add_argument('source', type=Path)
    install.add_argument('destination', type=Path)
    args = parser.parse_args()
    if args.command == 'route':
        github_output('route', route())
    elif args.command == 'check':
        check_handoff()
    elif args.command == 'hash':
        hashes = {key: check_source(args.source / name, True) for name, key in BINARIES.items()}
        with (args.source / SUBJECT_FILE).open('x', encoding='ascii') as stamp:
            print(os.environ['EXPECTED_SUBJECT'], file=stamp)
        github_output('context_sha256', build_context())
        for key, value in hashes.items():
            github_output(key, value)
    else:
        install_pair(args.source, args.destination)
