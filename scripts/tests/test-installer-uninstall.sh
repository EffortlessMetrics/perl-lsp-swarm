#!/usr/bin/env bash
# Owned-state uninstall proof for scripts/install.sh (#8372).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALLER="$ROOT/scripts/install.sh"
HELPER="$ROOT/scripts/standalone_uninstall.py"
TMP="$(mktemp -d)"
trap 'rm -rf "${TMP:?}"' EXIT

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

if ! command -v python3 >/dev/null 2>&1; then
    echo "NOT PROVEN  python3 is required for owned-state uninstall tests" >&2
    exit 1
fi

PERL_LSP_INSTALLER_LIBRARY_ONLY=1
# shellcheck source=scripts/install.sh
source "$INSTALLER"

BIN_NAME="perllsp"
DAP_BIN_NAME="perl-dap"

stage_pair() {
    local dest="$1" server_payload="$2" dap_payload="$3"
    rm -rf "${dest:?}"
    mkdir -p "$dest"
    printf '%s\n' "$server_payload" > "${dest}/${BIN_NAME}"
    chmod 755 "${dest}/${BIN_NAME}"
    printf '%s\n' "$dap_payload" > "${dest}/${DAP_BIN_NAME}"
    chmod 755 "${dest}/${DAP_BIN_NAME}"
}

setup_case() {
    CASE_ROOT="$TMP/run"
    rm -rf "${CASE_ROOT:?}"
    mkdir -p "$CASE_ROOT/install" "$CASE_ROOT/stage"
    INSTALL_DIR="$CASE_ROOT/install"
    EXTRACT_DIR="$CASE_ROOT/stage"
}

run_uninstall() {
    local _status=0 _out
    set +e
    _out="$(python3 -I "$HELPER" uninstall --install-dir="$INSTALL_DIR" 2>&1)"
    _status=$?
    set -e
    LAST_OUT="$_out"
    LAST_STATUS="$_status"
}

STORE=""
MANIFEST=""

# Install release "a", then "b", through the production promotion path.
install_two_releases() {
    setup_case
    STORE="${INSTALL_DIR}/.perl-lsp"
    MANIFEST="${STORE}/owned_state.v1.json"
    stage_pair "$EXTRACT_DIR" "server-a" "dap-a"
    install_binaries release >/dev/null
    stage_pair "$EXTRACT_DIR" "server-b" "dap-b"
    install_binaries release >/dev/null
    CURRENT_DIR="${STORE}/$(readlink "${STORE}/current")"
    PREVIOUS_DIR="${STORE}/$(readlink "${STORE}/previous")"
}

# Every path with its type, link target, and content.
snapshot() {
    python3 -I - "$CASE_ROOT" <<'PY'
import hashlib, os, pathlib, sys
for path in sorted(pathlib.Path(sys.argv[1]).rglob("*")):
    if path.is_symlink():
        detail = "link " + os.readlink(path)
    elif path.is_dir():
        detail = "dir"
    else:
        detail = "file " + hashlib.sha256(path.read_bytes()).hexdigest()
    print(path, detail)
PY
}

# Run one Python statement against the recorded manifest `m`.
edit_manifest() {
    python3 -I - "$MANIFEST" "$1" <<'PY'
import json, pathlib, sys
path = pathlib.Path(sys.argv[1])
m = json.loads(path.read_text(encoding="utf-8"))
exec(sys.argv[2])
path.write_text(json.dumps(m), encoding="utf-8")
PY
}

expect_result() {
    local _name="$1" _status="$2" _needle="$3"
    if [ "$LAST_STATUS" -eq "$_status" ] && [[ "$LAST_OUT" == *"$_needle"* ]]; then
        pass "$_name"
    else
        fail_case "$_name" "want status=$_status needle=$_needle; got status=$LAST_STATUS output=$LAST_OUT"
    fi
}

# Uninstall must refuse with this reason and leave the whole tree untouched.
expect_refusal() {
    local _name="$1" _reason="$2" _before _after
    _before="$(snapshot)"
    run_uninstall
    _after="$(snapshot)"
    expect_result "$_name: refuses" 2 "reason=$_reason"
    if [[ "$LAST_OUT" != *"Nothing was removed."* ]]; then
        fail_case "$_name: message" "$LAST_OUT"
    fi
    if [ "$_before" = "$_after" ]; then
        pass "$_name: nothing changed"
    else
        fail_case "$_name: nothing changed" "$(diff <(printf '%s\n' "$_before") <(printf '%s\n' "$_after"))"
    fi
}

expect_exists() {
    if [ -e "$2" ] || [ -L "$2" ]; then pass "$1"; else fail_case "$1" "missing: $2"; fi
}

expect_gone() {
    if [ -e "$2" ] || [ -L "$2" ]; then fail_case "$1" "still present: $2"; else pass "$1"; fi
}

# ── clean install, upgrade, uninstall, repeat ─────────────────────────────────

setup_case
run_uninstall
expect_result "empty install dir reports already absent" 0 "result=already_absent_owned_state"

install_two_releases
expect_exists "install records the owned-state manifest" "$MANIFEST"
expect_exists "rollback release is present before uninstall" "$PREVIOUS_DIR/perllsp"
if python3 -c 'import jsonschema' >/dev/null 2>&1; then
    if python3 - "$ROOT/schemas/standalone_owned_state.v1.schema.json" "$MANIFEST" <<'PY'
import json, sys, jsonschema
schema, manifest = (json.load(open(path, encoding="utf-8")) for path in sys.argv[1:])
jsonschema.Draft202012Validator(schema).validate(manifest)
PY
    then
        pass "recorded manifest satisfies standalone_owned_state.v1"
    else
        fail_case "manifest schema" "recorded manifest is not schema-valid"
    fi
else
    printf 'NOT PROVEN  manifest schema (python jsonschema unavailable)\n'
fi
printf 'mine\n' > "${INSTALL_DIR}/other-tool"
run_uninstall
expect_result "recorded install is removed" 0 "result=removed"
expect_gone "store is removed" "$STORE"
expect_gone "perllsp link is removed" "${INSTALL_DIR}/perllsp"
expect_gone "perl-dap link is removed" "${INSTALL_DIR}/perl-dap"
expect_exists "unrelated command survives" "${INSTALL_DIR}/other-tool"
run_uninstall
expect_result "second uninstall reports already absent" 0 "result=already_absent_owned_state"

stage_pair "$EXTRACT_DIR" "server-a" "dap-a"
install_binaries release >/dev/null
run_uninstall
expect_result "reinstall after uninstall can be removed again" 0 "result=removed"

setup_case
stage_pair "$EXTRACT_DIR" "server-src" "unused"
install_binaries source >/dev/null
run_uninstall
expect_result "server-only source install is removed" 0 "result=removed"
expect_gone "server-only store is removed" "${INSTALL_DIR}/.perl-lsp"

# ── changed state: refuse before the first removal ────────────────────────────

for victim in CURRENT_DIR PREVIOUS_DIR; do
    install_two_releases
    printf 'edited\n' > "${!victim}/perllsp"
    expect_refusal "modified file in $victim" "identity_drift:candidates/"

    install_two_releases
    ln -s /nonexistent "${!victim}/added-link"
    expect_refusal "added symlink in $victim" "identity_drift:candidates/"

    install_two_releases
    mkdir "${!victim}/added-dir"
    expect_refusal "added directory in $victim" "identity_drift:candidates/"
done

install_two_releases
mv "$CURRENT_DIR/perllsp" "$CASE_ROOT/same-bytes"
ln -s "$CASE_ROOT/same-bytes" "$CURRENT_DIR/perllsp"
expect_refusal "member swapped for a link to the same bytes" "identity_drift:candidates/"

# The refusal's own advice must work.
mv "$CURRENT_DIR" "$CASE_ROOT/kept"
run_uninstall
expect_result "moving the changed directory away unblocks uninstall" 0 "result=removed"
expect_gone "nothing remains after following the advice" "$STORE"

install_two_releases
ln -sfn "candidates/elsewhere" "${STORE}/current"
expect_refusal "retargeted current" "identity_drift:current"

# ── missing or unacceptable records ───────────────────────────────────────────

install_two_releases
rm "${MANIFEST:?}"
expect_refusal "missing manifest" "install_store_without_record"

install_two_releases
printf '{' > "$MANIFEST"
expect_refusal "torn manifest" "unreadable_manifest"

while IFS='|' read -r name reason edit; do
    install_two_releases
    edit_manifest "$edit"
    expect_refusal "$name" "$reason"
done <<'CASES'
wrong schema|unsupported_schema_version|m["schema_version"] = "other"
different root|install_root_mismatch|m["install_root"]["absolute_path"] = "/elsewhere/.perl-lsp"
different installer|installer_mismatch|m["installer"]["kind"] = "cargo_binstall"
incomplete enumeration|incomplete_enumeration|m["enumeration"].update(complete=False, incomplete_reason="x")
user-modified row|unsupported_row|m["entries"][-1]["user_modified"] = True
running row|unsupported_row|m["entries"][-1]["process_refs"] = [{"kind": "pid", "value": "1"}]
foreign row|unsupported_row|m["entries"][-1]["ownership_class"] = "foreign_or_user_owned"
duplicate row|unsupported_row|m["entries"].append(m["entries"][-1])
unknown path|unsupported_row|m["entries"][-1]["relative_path"] = "attempts"
relative escape|manifest_path_escape|m["entries"][-1]["relative_path"] = "../outside"
absolute escape|manifest_path_escape|m["entries"][-1]["relative_path"] = "/tmp/outside"
no current row|missing_current_row|m["entries"] = [e for e in m["entries"] if e["relative_path"] != "current"]
CASES

setup_case
printf 'from another tool\n' > "${INSTALL_DIR}/perllsp"
expect_refusal "command from another tool" "commands_without_install_store"

setup_case
ln -s /nonexistent "${INSTALL_DIR}/.perl-lsp"
expect_refusal "dangling store link" "install_store_is_not_a_directory"

# ── files the installer did not create ────────────────────────────────────────

install_two_releases
MISNAMED="${STORE}/candidates/$(printf 'c%.0s' {1..64})"
mkdir -p "${STORE}/candidates/personal-backup" "${STORE}/user-notes"
printf 'keep\n' > "${STORE}/candidates/personal-backup/notes.txt"
cp -R "$PREVIOUS_DIR" "$MISNAMED"
ln -sfn "${STORE}/current/../../elsewhere" "${INSTALL_DIR}/perl-dap"
record_owned_state_manifest >/dev/null
run_uninstall
expect_result "removal reports what it kept" 0 "personal-backup"
expect_exists "pre-existing directory beside releases survives" "${STORE}/candidates/personal-backup/notes.txt"
expect_exists "misnamed release copy is not claimed" "$MISNAMED/perllsp"
expect_exists "empty user directory survives" "${STORE}/user-notes"
expect_exists "foreign link at a command name survives" "${INSTALL_DIR}/perl-dap"
expect_gone "recorded release is still removed" "$CURRENT_DIR"

install_two_releases
rm "${INSTALL_DIR:?}/perl-dap"
printf 'my own adapter\n' > "${INSTALL_DIR}/perl-dap"
run_uninstall
expect_result "a user's own command file is kept" 0 "preserved_unrecorded=1"
expect_exists "user's perl-dap file survives" "${INSTALL_DIR}/perl-dap"
expect_gone "installer command link is still removed" "${INSTALL_DIR}/perllsp"

# ── install directory spellings and older layouts ─────────────────────────────

setup_case
printf 'server-flat\n' > "${INSTALL_DIR}/perllsp"
printf 'dap-flat\n' > "${INSTALL_DIR}/perl-dap"
stage_pair "$EXTRACT_DIR" "server-a" "dap-a"
install_binaries release >/dev/null
ln -s "$INSTALL_DIR" "$CASE_ROOT/alias"
set +e
LAST_OUT="$(cd "$CASE_ROOT" && python3 -I "$HELPER" uninstall --install-dir=alias 2>&1)"
LAST_STATUS=$?
set -e
expect_result "promoted flat layout is removed through a relative symlinked path" 0 "result=removed"
expect_gone "promoted flat layout leaves no store" "${INSTALL_DIR}/.perl-lsp"

# ── permissions ───────────────────────────────────────────────────────────────

install_two_releases
chmod 555 "$PREVIOUS_DIR"
if [ "$(id -u)" -ne 0 ]; then
    expect_refusal "unwritable release" "missing_write_permission"
elif command -v setpriv >/dev/null 2>&1; then
    # Root ignores mode bits, so ask as an unprivileged user.
    chmod 755 "$TMP"
    cp "$HELPER" "$TMP/helper.py"
    chown -R 65534:65534 "$CASE_ROOT"
    BEFORE="$(snapshot)"
    set +e
    LAST_OUT="$(setpriv --reuid=65534 --regid=65534 --clear-groups \
        python3 -I "$TMP/helper.py" uninstall --install-dir="$INSTALL_DIR" 2>&1)"
    LAST_STATUS=$?
    set -e
    expect_result "unwritable release: refuses" 2 "reason=missing_write_permission"
    if [ "$BEFORE" = "$(snapshot)" ]; then
        pass "unwritable release: nothing changed"
    else
        fail_case "unwritable release: nothing changed" "tree was mutated"
    fi
else
    printf 'NOT PROVEN  unwritable release (running as root without setpriv)\n'
fi
# The next case deletes this tree, which an ordinary user could not do.
chmod 755 "$PREVIOUS_DIR"

# ── interrupted removal resumes ───────────────────────────────────────────────

for stop in perllsp perl-dap product_unit.v1; do
    install_two_releases
    rm "${INSTALL_DIR:?}/perllsp" "${INSTALL_DIR:?}/perl-dap" "${STORE:?}/current"
    for member in perllsp perl-dap product_unit.v1; do
        rm "${CURRENT_DIR:?}/${member:?}"
        [ "$member" != "$stop" ] || break
    done
    run_uninstall
    expect_result "resumes after losing $stop" 0 "result=removed"
    expect_gone "resume after $stop finishes" "$STORE"
done

# A removal failure keeps the record so the same command can finish the job.
install_two_releases
set +e
LAST_OUT="$(python3 -I - "$HELPER" "$INSTALL_DIR" <<'PY'
import pathlib, runpy, sys
helper = runpy.run_path(sys.argv[1])
def failing_rmdir(self):
    raise PermissionError(13, "injected", str(self))
pathlib.Path.rmdir = failing_rmdir
sys.exit(helper["execute_uninstall"](pathlib.Path(sys.argv[2])))
PY
)"
LAST_STATUS=$?
set -e
expect_result "removal failure is reported as partial" 1 "result=partial_failure"
expect_exists "partial failure keeps the record" "$MANIFEST"
run_uninstall
expect_result "retry after partial failure finishes" 0 "result=removed"
expect_gone "retry leaves nothing behind" "$STORE"

# ── installer command line and helper pinning ─────────────────────────────────

run_cli() {
    set +e
    LAST_OUT="$(INSTALL_DIR="$INSTALL_DIR" PERL_LSP_INSTALLER_LIBRARY_ONLY=0 bash "$@" 2>&1)"
    LAST_STATUS=$?
    set -e
}

install_two_releases
run_cli "$ROOT/install.sh" --uninstall --with-claude
expect_result "--uninstall rejects --with-claude" 1 "cannot be combined"
expect_exists "rejected combination removes nothing" "$CURRENT_DIR/perllsp"

COPY="$TMP/tampered"
mkdir -p "$COPY"
cp "$INSTALLER" "$COPY/install.sh"
{ cat "$HELPER"; printf 'print("TAMPERED HELPER RAN")\n'; } > "$COPY/standalone_uninstall.py"
for state in changed missing; do
    [ "$state" = "changed" ] || rm "${COPY:?}/standalone_uninstall.py"
    run_cli "$COPY/install.sh" --uninstall
    expect_result "$state helper is refused" 1 "nothing was removed"
    if [[ "$LAST_OUT" == *"TAMPERED HELPER RAN"* ]]; then
        fail_case "$state helper must not run" "$LAST_OUT"
    fi
    expect_exists "$state helper removes nothing" "$CURRENT_DIR/perllsp"
done

# Recording problems must not fail an install that already succeeded.
for broken in python helper; do
    setup_case
    stage_pair "$EXTRACT_DIR" "server-a" "dap-a"
    set +e
    LAST_OUT="$(
        set -e
        if [ "$broken" = "python" ]; then
            uninstall_python_is_usable() { return 1; }
        else
            STANDALONE_UNINSTALL_SHA256="mismatch"
        fi
        install_binaries release 2>&1
    )"
    LAST_STATUS=$?
    set -e
    expect_result "install succeeds without a usable $broken" 0 "install record not written"
    expect_exists "install without a usable $broken is complete" "${INSTALL_DIR}/perllsp"
    expect_gone "no record is claimed without a usable $broken" "${INSTALL_DIR}/.perl-lsp/owned_state.v1.json"
done

# The remote bootstrap must deliver a helper the verified installer accepts.
install_two_releases
mkdir -p "$TMP/fakebin"
cat > "$TMP/fakebin/curl" <<'CURL'
#!/usr/bin/env bash
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) out="$2"; shift 2 ;;
        https://*) url="$1"; shift ;;
        *) shift ;;
    esac
done
cp "$TEST_REPO/scripts/${url##*/scripts/}" "$out" && printf '200'
CURL
chmod +x "$TMP/fakebin/curl"
set +e
LAST_OUT="$(PATH="$TMP/fakebin:$PATH" TEST_REPO="$ROOT" INSTALL_DIR="$INSTALL_DIR" \
    PERL_LSP_INSTALLER_LIBRARY_ONLY=0 \
    PERL_LSP_INSTALLER_REF="$(printf 'a%.0s' {1..40})" \
    PERL_LSP_INSTALLER_SHA256="$(calculate_sha256 "$(select_sha256_tool)" "$INSTALLER")" \
    bash -s -- --uninstall < "$ROOT/install.sh" 2>&1)"
LAST_STATUS=$?
set -e
expect_result "remote bootstrap uninstalls with the fetched helper" 0 "result=removed"

install_two_releases
set +e
LAST_OUT="$(cd "$ROOT" && CDPATH=. INSTALL_DIR="$INSTALL_DIR" \
    PERL_LSP_INSTALLER_LIBRARY_ONLY=0 bash scripts/install.sh --uninstall 2>&1)"
LAST_STATUS=$?
set -e
expect_result "exported CDPATH does not hide the helper" 0 "result=removed"

install_two_releases
run_cli "$ROOT/install.sh" --uninstall
expect_result "install.sh --uninstall removes the install" 0 "result=removed"
expect_gone "command-line uninstall removes the store" "$STORE"

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
