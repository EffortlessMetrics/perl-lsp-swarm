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
import json, subprocess, sys, threading
server = subprocess.Popen(["perllsp", "--stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
# Ends every wait below: a killed server closes its output.
deadline = threading.Timer(60, server.kill)
deadline.daemon = True
deadline.start()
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
if server.wait():
    sys.exit("the server did not stop cleanly")
print(version)
'"'"
}

# The user's shell runs `version`, as one pair, and the server itself agrees. The
# install before it must have succeeded, or failed if the third argument is `failed`.
expect_running() {
    local label="$1" version="$2" shown started="" result=succeeded
    [ "$STATUS" -eq 0 ] || result=failed
    shown="$(in_new_shell 'command -v perllsp; perllsp --version | sed -n 1p; perl-dap --version | sed -n 1p')" || true
    if [ "$REAL" = 1 ]; then
        started="$(server_reports 2>&1 || true)"
    fi
    if [ "$shown" = "$BIN/perllsp
perllsp $version
perl-dap $version" ] && [ "$result" = "${3:-succeeded}" ] && { [ "$REAL" = 0 ] || [ "$started" = "$version" ]; }; then
        pass "$label"
    else
        fail_case "$label" "wanted $version; new shell: $shown; server: $started; installer ($STATUS): $OUTPUT"
    fi
}

expect_previous() {
    local label="$1" version="$2" shown
    shown="$(for member in perllsp perl-dap; do
        "$BIN/.perl-lsp/previous/$member" --version || echo "$member failed"
    done 2>&1 | grep -E '^(perllsp|perl-dap) ')" || true
    if [ "$shown" = "perllsp $version
perl-dap $version" ]; then
        pass "$label"
    else
        fail_case "$label" "wanted $version; previous unit: $shown"
    fi
}

printf '=== install, upgrade and rollback: %s and %s (%s) ===\n' "$OLD" "$NEW" \
    "$([ "$REAL" = 1 ] && printf 'real releases' || printf 'stand-ins')"

new_user clean
install_version "$NEW"
expect_running "a clean install runs $NEW in a new shell" "$NEW"

new_user upgrader
install_with_v017_installer
expect_running "the v0.17.0 installer leaves $OLD running" "$OLD"

CUT_ARCHIVE_SHORT=1
export CUT_ARCHIVE_SHORT
install_version "$NEW"
unset CUT_ARCHIVE_SHORT
if [ "$STATUS" -ne 0 ] && [[ "$OUTPUT" == *"checksum mismatch"* ]]; then
    pass "a download that was cut short is refused"
else
    fail_case "a download that was cut short is refused" "status=$STATUS output=$OUTPUT"
fi
expect_running "the refused download leaves $OLD running" "$OLD" failed

install_version "$NEW"
expect_running "upgrading replaces both programs with $NEW" "$NEW"
expect_previous "upgrading keeps $OLD to go back to" "$OLD"
install_version "$NEW"
expect_running "installing $NEW again changes nothing" "$NEW"
expect_previous "installing $NEW again still keeps $OLD to go back to" "$OLD"

install_version "$OLD"
expect_running "going back with this installer runs $OLD" "$OLD"
install_version "$NEW"
expect_running "$NEW can be installed again after going back" "$NEW"

# The public v0.17.0 installer copies over the PATH names, which are links now.
install_with_v017_installer
expect_running "going back with the v0.17.0 installer runs $OLD" "$OLD"
install_version "$NEW"
expect_running "$NEW can be installed again after the v0.17.0 installer ran" "$NEW"
expect_previous "the copy made by the v0.17.0 installer is what to go back to" "$OLD"
install_version "$OLD"
expect_running "going back still works after that" "$OLD"

# Overwritten by the v0.17.0 installer, then left behind by an ordinary rollback.
install_version "$NEW"
install_with_v017_installer
install_version "$OLD"
expect_running "going back to $OLD twice, by either installer, runs $OLD" "$OLD"
install_version "$NEW"
expect_running "$NEW can be installed after both" "$NEW"

# A full disk: `cp` leaves a short file and fails. Only one copy per run is cut, so
# every copy the installer makes gets its turn.
cat > "$TMP/tools/cp" <<'EOF'
#!/bin/sh
PATH="${PATH#*:}"
if [ -n "${CUT_COPY:-}" ] && [ "$#" -eq 2 ]; then
    count=$(($(cat "$CUT_COUNT") + 1))
    echo "$count" > "$CUT_COUNT"
    if [ "$count" -eq "$CUT_COPY" ]; then
        head -c 12 "$1" > "$2"
        echo "cp: error writing '$2': No space left on device" >&2
        exit 1
    fi
fi
exec cp "$@"
EOF
chmod 755 "$TMP/tools/cp"
export CUT_COUNT="$TMP/cut-count"

# Try the install with each copy cut in turn, until a run makes fewer copies.
expect_survives_full_disk() {
    local label="$1" installed="$2" wanted="$3" copy shown problems=""
    for copy in 1 2 3 4 5 6 7 8 9; do
        rm -rf "$BIN"
        command cp -a "$TMP/saved" "$BIN"
        echo 0 > "$CUT_COUNT"
        export CUT_COPY="$copy"
        install_version "$wanted"
        unset CUT_COPY
        [ "$(cat "$CUT_COUNT")" -ge "$copy" ] || break
        shown="$(in_new_shell 'perllsp --version | sed -n 1p; perl-dap --version | sed -n 1p' 2>&1 || true)"
        if [ "$STATUS" -eq 0 ] || [ "$shown" != "perllsp $installed
perl-dap $installed" ]; then
            problems="$problems
copy $copy: status=$STATUS runs: $shown output: $OUTPUT"
        fi
    done
    if [ "$copy" -gt 2 ] && [ -z "$problems" ]; then
        pass "$label"
    else
        fail_case "$label" "copies tried: $((copy - 1))$problems"
    fi
    install_version "$wanted"
    expect_running "$label, and $wanted installs once there is room" "$wanted"
}
save_install() {
    rm -rf "$TMP/saved"
    command cp -a "$BIN" "$TMP/saved"
}

new_user full-disk
install_with_v017_installer
save_install
expect_survives_full_disk "a full disk during the upgrade leaves $OLD running" "$OLD" "$NEW"
rm -rf "$BIN"
install_version "$NEW"
save_install
expect_survives_full_disk "a full disk while going back leaves $NEW running" "$NEW" "$OLD"
install_version "$NEW"
install_with_v017_installer
save_install
expect_survives_full_disk "a full disk after the v0.17.0 installer leaves $OLD running" "$OLD" "$NEW"

# An interrupted copy by the v0.17.0 installer leaves a file that does not run.
new_user damaged
install_version "$OLD"
install_version "$NEW"
: > "$BIN/perllsp"
install_version "$NEW"
expect_running "installing over a damaged server repairs it" "$NEW"
expect_previous "a damaged server does not replace the version to go back to" "$OLD"

# A damaged manifest need not mean that either program changed. Rehoming the
# running pair under its own name must not remove it or replace the rollback pair.
new_user metadata
install_version "$OLD"
install_version "$NEW"
store="$BIN/.perl-lsp"
selections() {
    readlink "$store/current" && readlink "$store/previous" \
        && sha256 "$store/current/perllsp" "$store/current/perl-dap" \
            "$store/previous/perllsp" "$store/previous/perl-dap"
}
original="$(selections)"
save_install
cp "$store/current/product_unit.v1" "$TMP/manifest"
sed 's/^server_sha256=.*/server_sha256=damaged/' "$TMP/manifest" > "$store/current/product_unit.v1"
export PERL_LSP_INSTALL_FAULT=before_commit
install_version "$OLD"
unset PERL_LSP_INSTALL_FAULT
if [ "$STATUS" -ne 0 ] && [[ "$OUTPUT" == *"before_commit"* ]] \
    && [ "$(selections)" = "$original" ]; then
    pass "a failed rollback after manifest damage keeps both selections"
else
    fail_case "a failed rollback after manifest damage keeps both selections" "$OUTPUT"
fi
expect_running "the current pair still runs after a failed rollback" "$NEW" failed
install_version "$NEW"
if [ "$STATUS" -eq 0 ] && cmp -s "$TMP/manifest" "$store/current/product_unit.v1" \
    && [ "$(selections)" = "$original" ]; then
    pass "reinstall repairs the manifest and keeps the rollback pair"
else
    fail_case "reinstall repairs the manifest and keeps the rollback pair" "$OUTPUT"
fi

# Other retries must preserve both identities too. A missing adapter does not
# turn a pair into a historical server-only install. A banner followed by a
# failing exit status does not make a working program.
for damage in missing-manifest wrong-id missing-adapter failed-version \
    changed-server changed-adapter changed-server-no-record; do
    rm -rf "$BIN"
    command cp -a "$TMP/saved" "$BIN"
    case "$damage" in
        missing-manifest) rm "$store/current/product_unit.v1" ;;
        wrong-id) sed 's/^candidate_id=.*/candidate_id=bad/' "$TMP/manifest" > "$store/current/product_unit.v1" ;;
        missing-adapter) rm "$store/current/perl-dap" ;;
        # The banner still matches after a one-byte change to just one program.
        changed-server) printf '\n' >> "$store/current/perllsp" ;;
        changed-adapter) printf '\n' >> "$store/current/perl-dap" ;;
        changed-server-no-record)
            rm "$store/current/product_unit.v1"
            printf '\n' >> "$store/current/perllsp" ;;
        failed-version) printf '#!/bin/sh\necho "perllsp %s"\nexit 127\n' "$NEW" > "$store/current/perllsp" ;;
    esac
    install_version "$NEW"
    if [ "$STATUS" -eq 0 ] && cmp -s "$TMP/manifest" "$store/current/product_unit.v1" \
        && [ "$(selections)" = "$original" ]; then
        pass "reinstall after $damage preserves both pairs"
    else
        fail_case "reinstall after $damage preserves both pairs" "$OUTPUT"
    fi
done

restore_saved() {
    rm -rf "$BIN"
    command cp -a "$TMP/saved" "$BIN"
}

restore_saved
rm "$store/current/product_unit.v1"
install_version "$OLD"
expect_running "going back without a record runs $OLD" "$OLD"
expect_previous "going back without a record keeps $NEW to return to" "$NEW"

restore_saved
rm "$store/current/product_unit.v1"
mkdir "$store/current/product_unit.v1"
install_version "$OLD"
expect_running "going back over a record that is a directory runs $OLD" "$OLD"

# The v0.17.0 installer replaced the server and stopped before the debugger.
restore_saved
cp "$TMP/saved/.perl-lsp/previous/perllsp" "$BIN/perllsp"
install_version "$NEW"
expect_running "installing over a half-replaced pair repairs it" "$NEW"
expect_previous "a half-replaced pair does not replace the version to go back to" "$OLD"

# The same, for two builds of one version, and with the next install failing too.
restore_saved
printf '\n' >> "$store/current/perllsp"
export PERL_LSP_INSTALL_FAULT=before_commit
install_version "$OLD"
unset PERL_LSP_INSTALL_FAULT
expect_previous "a failed install over a mixed pair keeps the version to go back to" "$OLD"
if [ "$(readlink "$store/previous")" = "$(readlink "$TMP/saved/.perl-lsp/previous")" ]; then
    pass "a failed install over a mixed pair changes no selection"
else
    fail_case "a failed install over a mixed pair changes no selection" "$(readlink "$store/previous")"
fi

restore_saved
install_with_v017_installer
rm "$store/current/product_unit.v1"
export PERL_LSP_INSTALL_FAULT=before_commit
install_version "$NEW"
unset PERL_LSP_INSTALL_FAULT
expect_running "a failed upgrade over $OLD without a record leaves $OLD running" "$OLD" failed

new_user shadowed
mkdir -p "$USER_HOME/older"
printf '#!/bin/sh\necho "perllsp %s"\n' "$OLD" > "$USER_HOME/older/perllsp"
chmod 755 "$USER_HOME/older/perllsp"
EXTRA_PATH="$USER_HOME/older:$BIN:"
install_version "$NEW"
if [ "$STATUS" -eq 0 ] && [[ "$OUTPUT" == *"another perllsp comes first in PATH"*"$USER_HOME/older/perllsp"* ]]; then
    pass "an older copy earlier in PATH is named"
else
    fail_case "an older copy earlier in PATH is named" "status=$STATUS output=$OUTPUT"
fi
rm "$USER_HOME/older/perllsp"
install_version "$NEW"
EXTRA_PATH=""
if [ "$STATUS" -eq 0 ] && [[ "$OUTPUT" == *"is in PATH"* ]] && [[ "$OUTPUT" != *"comes first in PATH"* ]]; then
    pass "a healthy PATH gets no warning"
else
    fail_case "a healthy PATH gets no warning" "status=$STATUS output=$OUTPUT"
fi

printf 'summary: PASS=%d FAIL=%d\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
