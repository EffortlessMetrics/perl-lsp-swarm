#!/usr/bin/env bash
# Install, upgrade and roll back the command-line release with scripts/install.sh
# (#5903). Every step runs the whole installer; only `curl` is replaced, by one
# that serves local release directories.
#
# By default the two releases are small stand-ins and the v0.17.0 installer is
# imitated by the `cp` it performs. To run the real transition, name the files:
#
#   PERL_LSP_TRANSITION_PRIOR_DIR      public v0.17.0 archive and SHA256SUMS
#   PERL_LSP_TRANSITION_PRIOR_INSTALLER  scripts/install.sh at tag v0.17.0
#   PERL_LSP_TRANSITION_CANDIDATE_DIR  candidate archive and SHA256SUMS
#   PERL_LSP_TRANSITION_CANDIDATE      candidate version, default 0.18.0
#
# The real run also starts each installed server and requires its LSP handshake
# to report the installed version.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALLER="$ROOT/scripts/install.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

OLD=0.17.0
NEW="${PERL_LSP_TRANSITION_CANDIDATE:-0.18.0}"
REAL=0
if [ -n "${PERL_LSP_TRANSITION_PRIOR_DIR:-}${PERL_LSP_TRANSITION_CANDIDATE_DIR:-}${PERL_LSP_TRANSITION_PRIOR_INSTALLER:-}" ]; then
    REAL=1
    : "${PERL_LSP_TRANSITION_PRIOR_DIR:?the real transition needs all three inputs}"
    : "${PERL_LSP_TRANSITION_CANDIDATE_DIR:?the real transition needs all three inputs}"
    : "${PERL_LSP_TRANSITION_PRIOR_INSTALLER:?the real transition needs all three inputs}"
fi

PASS=0
FAIL=0
pass() {
    printf 'PASS  %s\n' "$1"
    PASS=$((PASS + 1))
}
fail_case() {
    printf 'FAIL  %s\n%s\n' "$1" "$2" >&2
    FAIL=$((FAIL + 1))
}

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$@"; }
else
    sha256() { shasum -a 256 "$@"; }
fi

TARGET="$(env -u VERSION -u INSTALL_DIR bash "$INSTALLER" --print-target)"
RELEASES="$TMP/releases"
mkdir -p "$RELEASES" "$TMP/tools"

stand_in_release() {
    local version="$1" name stage member
    name="perllsp-${version}-${TARGET}"
    stage="$TMP/stage/$name"
    mkdir -p "$stage" "$RELEASES/v$version"
    for member in perllsp perl-dap; do
        printf '#!/bin/sh\necho "%s %s"\n' "$member" "$version" > "$stage/$member"
        chmod 755 "$stage/$member"
    done
    for member in README.md LICENSE-APACHE LICENSE-MIT; do
        printf '%s\n' "$member" > "$stage/$member"
    done
    (cd "$stage" && sha256 perllsp perl-dap > SHA256SUMS.txt)
    tar -czf "$RELEASES/v$version/$name.tar.gz" -C "$TMP/stage" "$name"
    (cd "$RELEASES/v$version" && sha256 "$name.tar.gz" > SHA256SUMS)
}

if [ "$REAL" = 1 ]; then
    ln -s "$(cd "$PERL_LSP_TRANSITION_PRIOR_DIR" && pwd)" "$RELEASES/v$OLD"
    ln -s "$(cd "$PERL_LSP_TRANSITION_CANDIDATE_DIR" && pwd)" "$RELEASES/v$NEW"
else
    stand_in_release "$OLD"
    stand_in_release "$NEW"
fi

cat > "$TMP/tools/curl" <<'EOF'
#!/usr/bin/env bash
url="" out=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift ;;
        https://*) url="$1" ;;
    esac
    shift
done
file="$RELEASES/${url##*/releases/download/}"
[ -f "$file" ] || exit 22
if [ "${CUT_ARCHIVE_SHORT:-0}" = 1 ] && [ "${url##*/}" != SHA256SUMS ]; then
    head -c 100 "$file" > "$out"
else
    cp "$file" "$out"
fi
EOF
chmod 755 "$TMP/tools/curl"
export RELEASES

STATUS=0
OUTPUT=""
run() {
    set +e
    OUTPUT="$("$@" 2>&1)"
    STATUS=$?
    set -e
}

install_with() {
    local installer="$1" version="$2"
    run env HOME="$USER_HOME" PATH="$TMP/tools:${EXTRA_PATH:-}$PATH" \
        VERSION="v$version" INSTALL_DIR="$BIN" bash "$installer"
}
install_version() { install_with "$INSTALLER" "$1"; }

install_with_v017_installer() {
    if [ "$REAL" = 1 ]; then
        install_with "$PERL_LSP_TRANSITION_PRIOR_INSTALLER" "$OLD"
        return
    fi
    mkdir -p "$BIN"
    run cp "$TMP/stage/perllsp-${OLD}-${TARGET}/perllsp" "$TMP/stage/perllsp-${OLD}-${TARGET}/perl-dap" "$BIN/"
}

new_user() {
    USER_HOME="$TMP/user-$1"
    BIN="$USER_HOME/.local/bin"
    mkdir -p "$USER_HOME"
    # The line the installer tells the user to add to their startup file.
    printf 'export PATH="$PATH:%s"\n' "$BIN" > "$USER_HOME/.bash_profile"
}

# What a new login shell runs, with nothing inherited from this process.
in_new_shell() {
    env -i HOME="$USER_HOME" PATH=/usr/bin:/bin bash -lc "$1"
}

server_reports() {
    [ "$REAL" = 1 ] || return 0
    in_new_shell 'python3 -I -c '"'"'
import json, subprocess, sys
server = subprocess.Popen(["perllsp", "--stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
def send(message):
    body = json.dumps(dict(message, jsonrpc="2.0")).encode()
    server.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    server.stdin.flush()
def answer(request):
    while True:
        length = 0
        while (line := server.stdout.readline().strip()):
            name, value = line.split(b":", 1)
            if name.lower() == b"content-length":
                length = int(value)
        if not length:
            sys.exit("the server closed its output")
        message = json.loads(server.stdout.read(length))
        if message.get("id") == request and "method" not in message:
            return message
send({"id": 1, "method": "initialize", "params": {"processId": None, "rootUri": None, "capabilities": {}}})
version = answer(1)["result"]["serverInfo"]["version"]
send({"method": "initialized", "params": {}})
send({"id": 2, "method": "shutdown"})
answer(2)
send({"method": "exit"})
server.wait(20)
print(version)
'"'"
}

# The user's shell runs `version`, as one pair, and the server itself agrees.
expect_running() {
    local label="$1" version="$2" shown started=""
    shown="$(in_new_shell 'command -v perllsp; perllsp --version | sed -n 1p; perl-dap --version | sed -n 1p')" || true
    if [ "$REAL" = 1 ]; then
        started="$(server_reports 2>&1 || true)"
    fi
    if [ "$shown" = "$BIN/perllsp
perllsp $version
perl-dap $version" ] && { [ "$REAL" = 0 ] || [ "$started" = "$version" ]; }; then
        pass "$label"
    else
        fail_case "$label" "wanted $version; new shell: $shown; server: $started; installer ($STATUS): $OUTPUT"
    fi
}

previous_server() {
    "$BIN/.perl-lsp/previous/perllsp" --version | sed -n 1p
}

expect_previous() {
    local label="$1" version="$2" shown
    shown="$(previous_server 2>&1 || true)"
    if [ "$shown" = "perllsp $version" ]; then
        pass "$label"
    else
        fail_case "$label" "wanted $version; previous unit: $shown"
    fi
}

S=; rec() { printf '%s\n' "$S/current/product_unit.v1"; }
links() { printf '%s,%s' "$(readlink "$S/current")" "$(readlink "$S/previous")"; }
new_user damage; S="$BIN/.perl-lsp"
install_version "$OLD"; install_version "$NEW"; good="$(links)"
command cp -pR "$BIN" "$TMP/saved"
for d in wrong empty garbage missing directory; do for a in reinstall rollback failed-rollback; do
    rm -rf "$BIN"; command cp -pR "$TMP/saved" "$BIN"
    case "$d" in
        wrong) echo bad > "$(rec)" ;;
        empty) : > "$(rec)" ;;
        garbage) head -c 300 /dev/urandom > "$(rec)" ;;
        missing) rm "$(rec)" ;;
        directory) rm "$(rec)"; mkdir "$(rec)" ;;
    esac
    want="$NEW"; v="$NEW"
    case "$a" in rollback) v="$OLD"; want="$OLD" ;; failed-rollback) v="$OLD"; export PERL_LSP_INSTALL_FAULT=before_commit ;; esac
    install_version "$v"; unset PERL_LSP_INSTALL_FAULT
    code=$STATUS; expect_running "$d record, $a runs $want" "$want"
    echo "      status=$code previous=$(previous_server 2>&1 | head -1)"
    if [ "$a" = failed-rollback ]; then
        [ "$code" -ne 0 ] && [ "$(links)" = "$good" ] && pass "$d record, $a changes no selection" || fail_case "$d record, $a changes no selection" "$(links)"
    fi
done; done
for d in wrong missing; do
    rm -rf "$BIN"; command cp -pR "$TMP/saved" "$BIN"
    install_with_v017_installer; expect_running "v0.17.0 installer over $NEW, before damage" "$OLD"
    if [ "$d" = wrong ]; then echo bad > "$(rec)"; else rm "$(rec)"; fi
    PERL_LSP_INSTALL_FAULT=before_commit; export PERL_LSP_INSTALL_FAULT; install_version "$NEW"; unset PERL_LSP_INSTALL_FAULT
    echo "      status=$STATUS now=$(in_new_shell 'perllsp --version; perl-dap --version' 2>&1 | grep -E '^(perllsp|perl-dap) ' | tr '\n' ' ')"
    install_version "$NEW"; expect_running "$d record after the v0.17.0 installer, upgrade runs $NEW" "$NEW"
    echo "      previous=$(previous_server 2>&1 | head -1)"
done
printf 'damage summary: PASS=%d FAIL=%d\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
