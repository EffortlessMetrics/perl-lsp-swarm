#!/usr/bin/env python3
"""Check the #7661 symbol-slot controls offline against the #13534 Git pin.

Run from the perl-lsp repository: python3 scripts/ci/test2_target_slot_oracle.py PATH_TO_TEST_MORE
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

COMMIT = "9545e6eebffc1662d50414bf1ed6c09fb229206d"
TREE = "6fdc85855f78c6b630cf4183232be0eb88ef2290"
VERSION = "1.302225"

# Empty slots mean absence. A present null scalar is the imported, undefined $TODO.
NAMES = ("CLASS", "pkg", "other", "Foo", "Widget", "Gadget", "TODO", "ok", "is")
INVOKE = ("CLASS", "pkg", "other", "Foo")
DEFAULTS = {"ok": {"code": True}, "is": {"code": True}}

CASES = [
    ("v0-scalar", "use Test2::V0 -target => 'Foo';",
     {"CLASS": {"code": "Foo", "scalar": "Foo"}, "Foo": {}, **DEFAULTS}),
    ("v0-named", "use Test2::V0 -target => {pkg => 'Widget', other => 'Gadget'};",
     {"pkg": {"code": "Widget", "scalar": "Widget"}, "other": {"code": "Gadget", "scalar": "Gadget"},
      "Widget": {}, "Gadget": {}, "CLASS": {}, **DEFAULTS}),
    ("v0-following-import", "use Test2::V0 -target => 'Foo', ok;",
     {"CLASS": {"code": "Foo", "scalar": "Foo"}, "Foo": {}, **DEFAULTS, "is": {}}),
    ("v0-false", "use Test2::V0 -target => '0';", {"CLASS": {}, **DEFAULTS}),
    ("v0-plain", "use Test2::V0;", {"CLASS": {}, "Foo": {}, **DEFAULTS}),
    ("v0-local-sub", "use Test2::V0 -target => 'Foo'; sub Foo { 'local' }",
     {"CLASS": {"code": "Foo", "scalar": "Foo"}, "Foo": {"code": "local"}, **DEFAULTS}),
    ("exporter-function", "use Local::Exporter qw(Foo);", {"Foo": {"code": "exported"}}),
    ("test-more-todo", "use Test::More;", {"TODO": {"scalar": None, "test_more_alias": True}, **DEFAULTS}),
    ("v0-missing-package", "use Test2::V0 -target => 'OracleFixture::MissingTarget';", None),
]

FIXTURES = {name + ".pm": f"package {name}; 1;\n" for name in ("Foo", "Widget", "Gadget")}
FIXTURES["Local/Exporter.pm"] = (
    "package Local::Exporter; use Exporter 'import'; our @EXPORT_OK = qw(Foo); "
    "sub Foo { 'exported' } 1;\n"
)

# B::GV::SV inspects slot existence without allocating the scalar slot on a code-only glob.
PROBE = r"""
use strict;
use warnings;
use B;
use Config;
use JSON::PP;
use Scalar::Util qw(refaddr);
my $request = decode_json(do { local $/; <STDIN> });
# A fresh source file starts without strict; the tested use statement may enable it.
my $loaded;
{
    no strict;
    no warnings;
    $loaded = eval "package SlotFixture; $request->{source}\n1;";
}
my $error = $@;
my %slots;
if ($loaded) {
    for my $name (@{$request->{names}}) {
        my %seen;
        if (exists $SlotFixture::{$name}) {
            no strict 'refs';
            my $glob = B::svref_2object(\*{"SlotFixture::$name"});
            if (ref($glob->CV) eq 'B::CV') {
                $seen{code} = $request->{invoke}{$name}
                    ? &{"SlotFixture::$name"}() : JSON::PP::true;
            }
            unless (ref($glob->SV) eq 'B::SPECIAL') {
                my $scalar = $glob->SV->object_2svref;
                $seen{scalar} = $$scalar;
                if ($name eq 'TODO' && exists $INC{'Test/More.pm'}) {
                    my $original = B::svref_2object(\*{"Test::More::$name"})->SV;
                    $seen{test_more_alias} = JSON::PP::false;
                    $seen{test_more_alias} = JSON::PP::true if ref($original) ne 'B::SPECIAL'
                        && refaddr($scalar) == refaddr($original->object_2svref);
                }
            }
        }
        $slots{$name} = \%seen;
    }
}
my %modules;
for my $file (qw(Test2/V0.pm Test2/Util.pm Test2/Tools/Target.pm Test2/Util/Importer.pm Test/More.pm)) {
    next unless exists $INC{$file};
    (my $package = $file) =~ s/\.pm$//;
    $package =~ s{/}{::}g;
    $modules{$file} = {path => $INC{$file}, version => $package->VERSION};
}
print encode_json({perl => $Config{version}, arch => $Config{archname}, modules => \%modules,
                   slots => $loaded ? \%slots : undef, error => $error});
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


def git(checkout, *args):
    return subprocess.check_output(["git", "--no-replace-objects", "-C", str(checkout), *args],
                                   env={"PATH": os.defpath, "LC_ALL": "C"})


def materialize_library(checkout, root):
    tree = git(checkout, "rev-parse", f"{COMMIT}^{{tree}}").decode().strip()
    if tree != TREE:
        raise ValueError(f"unexpected upstream tree {tree}")
    # Read blobs directly so local archive attributes cannot omit or rewrite modules.
    entries = git(checkout, "ls-tree", "-r", "-z", COMMIT, "--", "lib")
    for entry in entries.removesuffix(b"\0").split(b"\0"):
        header, name = entry.split(b"\t", 1)
        mode, kind, object_id = header.split()
        if mode != b"100644" or kind != b"blob":
            raise ValueError(f"unexpected pinned library entry {entry!r}")
        path = root / os.fsdecode(name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(git(checkout, "cat-file", "blob", object_id.decode("ascii")))


def run(checkout, root, perl):
    materialize_library(checkout, root)
    fixtures = root / "fixtures"
    for name, source in FIXTURES.items():
        path = fixtures / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="ascii")
    lib = root / "lib"
    if perl is None:
        raise ValueError("Perl 5.40.1 is required")
    command = [perl, f"-I{fixtures}", f"-I{lib}", "-e", PROBE]
    rows = []
    modules = {}
    for case, source, expected in CASES:
        if expected is not None:
            expected = {name: expected.get(name, {}) for name in NAMES}
        request = json.dumps({"source": source, "names": NAMES, "invoke": dict.fromkeys(INVOKE, True)})
        child = subprocess.run(command, cwd=root, input=request, text=True, capture_output=True,
                               timeout=15, env={"PATH": os.defpath, "LC_ALL": "C"}, check=True)
        observed = json.loads(child.stdout)
        if observed["perl"] != "5.40.1":
            raise ValueError(f"{case}: unsupported Perl {observed['perl']} (expected 5.40.1)")
        required = set()
        if case.startswith("v0-"):
            required.update(("Test2/V0.pm", "Test2/Util.pm", "Test2/Tools/Target.pm", "Test2/Util/Importer.pm"))
        elif case == "test-more-todo":
            required.add("Test/More.pm")
        if not required.issubset(observed["modules"]):
            raise ValueError(f"{case}: missing loaded module identities")
        for name, identity in observed["modules"].items():
            path = lib / name
            if Path(identity["path"]) != path or identity["version"] != VERSION:
                raise ValueError(f"{case}: wrong loaded {name}: {identity}")
            modules[name] = {"version": VERSION, "sha256": digest(path.read_bytes())}
        if expected is None:
            if "Can't locate OracleFixture/MissingTarget.pm in @INC" not in observed["error"]:
                raise ValueError(f"{case}: expected the named target load failure, saw {observed['error']}")
        elif observed["error"]:
            raise ValueError(f"{case}: unexpected compile/import failure: {observed['error']}")
        if observed["slots"] != expected:
            raise ValueError(f"{case}: expected {expected}, observed {observed['slots']}")
        rows.append({"id": case, "source": source, "source_sha256": digest(source.encode()),
                     "disposition": "target_load_failure" if expected is None else "imported",
                     "slots": observed["slots"], "modules": sorted(observed["modules"])})
    return {"oracle": "test2-target-slots/v1", "upstream_commit": COMMIT, "upstream_tree": TREE,
            "repository_head": git(Path(__file__).resolve().parent, "rev-parse", "HEAD").decode().strip(),
            "harness_sha256": digest(Path(__file__).read_bytes()), "modules": modules,
            "fixture_sha256": {k: digest(v.encode()) for k, v in FIXTURES.items()},
            "perl": observed["perl"], "arch": observed["arch"], "perl_sha256": digest(Path(perl).read_bytes()),
            "invocation": ["perl", "-I<fixtures>", "-I<pinned-lib>", "-e", "<embedded probe>"],
            "environment": {"PATH": os.defpath, "LC_ALL": "C"}, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_more", type=Path, help="local Git repository containing the source pin")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        print(json.dumps(run(args.test_more.resolve(), Path(temp), shutil.which("perl")), indent=2, sort_keys=True))
