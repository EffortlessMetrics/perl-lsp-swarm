"""Offline controls for the product-owned publication, title and final-read checks."""
import base64
from copy import deepcopy
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
ORG, PRODUCT = "/repos/EffortlessMetrics/.github", "/repos/EffortlessMetrics/perl-lsp-swarm"
MAIN, HEAD, CHANGE = (letter * 40 for letter in "123")


def git_oid(kind, body):
    return hashlib.sha1(kind + b" " + str(len(body)).encode() + b"\0" + body).hexdigest()


def content(path, body):
    return dict(type="file", path=path, size=len(body), sha=git_oid(b"blob", body),
                encoding="base64", content=base64.b64encode(body).decode())


def load_product():
    # The workflow checks out the org implementation separately. These tests isolate
    # product logic; the transition graph is exercised in the exact-pair integration replay.
    subject = SimpleNamespace(SOURCE=ORG, TARGET=PRODUCT, PRODUCT=PRODUCT[7:], POLICY_ID=1176803099,
                              PRODUCT_ID=1244101844, oid=lambda s: isinstance(s,str) and re.fullmatch("[a-f0-9]{40}", s),
                              number=lambda n: type(n) is int and n > 0)
    transition = SimpleNamespace(inventory=SimpleNamespace(git_oid=git_oid))
    spec = importlib.util.spec_from_file_location("transition_pr_title_fixture", Path(__file__).with_name("transition_pr_title.py"))
    module = importlib.util.module_from_spec(spec)
    with patch.dict(sys.modules, subject=subject, transition=transition), patch.object(sys, "path", sys.path.copy()):
        spec.loader.exec_module(module)
    return module


class TitleChecks(unittest.TestCase):
    def setUp(self):
        self.check = load_product()
        self.opened = "2001-01-01T01:00:00Z"
        self.pin = dict(schema=2, product_id=1244101844, steady_generation="c"*64, installation={"head":HEAD})
        self.manifest = json.dumps(self.pin).encode()
        self.approved = dict(state="APPROVED", commit_id=HEAD, user={"id":22}, author_association="MEMBER",
                             submitted_at="2001-01-01T00:01:00Z")
        pr = dict(number=17, merged_at="2001-01-01T00:02:00Z", merge_commit_sha=CHANGE,
                  base={"ref":"main", "repo":{"id":1176803099}}, head={"sha":HEAD}, user={"id":11})
        self.rows = {ORG+"/branches/main":{"commit":{"sha":MAIN}},
                     ORG+f"/commits?sha={MAIN}&path=.github%2Fqueue-policy%2Fmanifest.json&per_page=1":[{"sha":CHANGE}],
                     ORG+f"/commits/{CHANGE}/pulls?per_page=100":[pr],
                     ORG+"/pulls/17/reviews?per_page=100":[self.approved]}
        for c in (MAIN,HEAD):
            self.rows[f"{ORG}/contents/{self.check.MANIFEST}?ref={c}"] = content(self.check.MANIFEST, self.manifest)

    def test_published_manifest_needs_a_current_independent_review(self):
        self.assertIn(self.pin, self.check.published_policy(self.rows.__getitem__, self.opened))
        key = ORG+"/pulls/17/reviews?per_page=100"
        for explanation, reviews in (
                ("missing", []), ("different head", [dict(self.approved, commit_id=CHANGE)]),
                ("self approval", [dict(self.approved, user={"id":11})]),
                ("dismissed", [self.approved, dict(self.approved, state="DISMISSED")]),
                ("after merge", [dict(self.approved, submitted_at="2001-01-02T00:01:00Z")])):
            with self.subTest(explanation), patch.dict(self.rows,{key:reviews}), self.assertRaises(ValueError):
                self.check.published_policy(self.rows.__getitem__, self.opened)
        key=f"{ORG}/contents/{self.check.MANIFEST}?ref={HEAD}"
        with patch.dict(self.rows,{key:content(self.check.MANIFEST,b"{}")}), self.assertRaises(ValueError):
            self.check.published_policy(self.rows.__getitem__, self.opened)

    def test_cannot_publish_policy_after_product_pr_opening(self):
        with self.assertRaisesRegex(ValueError, "published after"):
            self.check.published_policy(self.rows.__getitem__, "2001-01-01T00:01:00Z")

    def test_valid_digest_name_alone_cannot_authorize_a_rollback(self):
        b, h, p, tree = MAIN, HEAD, CHANGE, "4"*40
        ref = "codex/19326-native-queue-rollback-" + h
        native_ref = "refs/pull/3/merge"
        pr = dict(number=3, id=3, node_id="PR_3", state="open", draft=False, created_at=self.opened,
                  title="Restore queue (#19326)", labels=[], user={"login":"maintainer"},
                  base={"sha":b}, head={"sha":h,"ref":ref}, merge_commit_sha=p)
        rows = {PRODUCT+"/branches/main":{"name":"main","protected":True,"commit":{"sha":b}}, PRODUCT+"/pulls/3":pr}
        api = SimpleNamespace(get=rows.__getitem__)
        ids = dict(number=3, head=h, preview=p, ref=native_ref)
        self.check.subject.pr_subject = Mock(return_value=(ids,tree,1244101844,ref))
        self.check.subject.commit = Mock(return_value={"tree":{"sha":tree}})
        self.check.transition.branch_for = lambda mode, sha: "codex/19326-native-queue-" + (
            "bootstrap-" if mode == "forward" else "rollback-") + sha
        self.check.transition.coordinates = Mock(return_value=None)
        env = dict(GITHUB_WORKFLOW_SHA=p, GITHUB_WORKFLOW_REF=f"{PRODUCT[7:]}/{self.check.WORKFLOW}@{native_ref}",
                   GITHUB_ACTOR="maintainer")
        def observe():
            title = (ROOT/self.check.TITLE).read_bytes()
            read = {f"{PRODUCT}/contents/{self.check.TITLE}?ref={b}":content(self.check.TITLE,title)}
            return self.check.observe(api,read.__getitem__,self.pin,{"pull_request":pr},env)
        with self.assertRaisesRegex(ValueError, "canonical inverse"):
            observe()
        self.check.transition.coordinates.return_value=("rollback",{})
        self.assertEqual(observe()[:5],("rollback",b,h,p,tree))
        env["GITHUB_WORKFLOW_SHA"] = h
        with self.assertRaisesRegex(ValueError, "wrong preview workflow"):
            observe()

    def test_installer_must_directly_follow_the_hosting_squash(self):
        check = self.check
        repo = SimpleNamespace()
        b, h, original, hosting = MAIN, HEAD, check.ORIGINAL, check.HOSTING_HEAD
        ref = "codex/19326-native-queue-hosting-" + hosting
        prior = {"head": {"sha": hosting}}
        history = lambda _: [prior]
        check.transition.product_pr = Mock(return_value=prior)
        check.transition.merged = Mock()
        def commit(tree, parent):
            return {"tree":{"sha":tree}, "parents":[{"sha":parent}]}
        objects = {b:commit(CHANGE, original), hosting:commit(CHANGE, original), h:commit(HEAD,b)}
        check.subject.commit = lambda _api, _repo, sha: objects[sha]
        check.require_precursor_landing(repo, history, b, h)
        check.transition.merged.assert_called_once_with(prior, b, original)
        check.transition.product_pr.assert_called_once_with(repo, prior, ref)
        for key, replacement in ((b,commit(HEAD,original)), (b,commit(CHANGE,h)),
                                 (h,commit(HEAD,original)), (hosting,commit(CHANGE,b))):
            with self.subTest(key=key), patch.dict(objects,{key:replacement}), self.assertRaises(ValueError):
                check.require_precursor_landing(repo, history, b, h)
        with self.assertRaisesRegex(ValueError, "one historical PR"):
            check.require_precursor_landing(repo, lambda _: [prior, prior], b, h)

    def test_title_uses_pinned_javascript_and_live_metadata(self):
        src = (ROOT/self.check.TITLE).read_bytes()
        pr = dict(title="ci: restore queue checks (#19326)", user={"login":"contributor"},labels=[])
        def run(body, pull):
            read = {f"{PRODUCT}/contents/{self.check.TITLE}?ref={MAIN}":content(self.check.TITLE,body)}
            return self.check.validate_title(read.__getitem__, MAIN, pull, "contributor")
        self.assertEqual(run(src, pr)[0], pr["title"])
        with self.assertRaisesRegex(ValueError,"title failed"):
            run(src, dict(pr,title="No issue linked"))
        with self.assertRaisesRegex(ValueError,"unknown protected title policy"):
            run(src.replace(b"const labels = pr.labels || [];", b"const labels = [];"), pr)

    def test_publication_and_live_metadata_are_checked_again(self):
        event = {"action":"opened","repository":{"id":1244101844,"full_name":"EffortlessMetrics/perl-lsp-swarm"},
                 "pull_request":{"created_at":"2001-01-01T01:00:00Z"}}
        env={"GITHUB_EVENT_NAME":"pull_request","GITHUB_RUN_ATTEMPT":"1","GITHUB_REPOSITORY":"EffortlessMetrics/perl-lsp-swarm"}
        current=("rollback", MAIN, HEAD, CHANGE, "4"*40, ("A (#1)","contributor",[],"contributor"))
        def check(first, second, disposition=None):
            def observe(*unused):
                value=first if observer.call_count==1 else second
                if observer.call_count==2 and disposition:
                    self.rows[ORG+"/pulls/17/reviews?per_page=100"]=[dict(self.approved,state=disposition)]
                return deepcopy(value)
            with patch.object(self.check,"observe",side_effect=observe) as observer:
                return self.check.verify(None,self.rows.__getitem__,event,env)
        self.assertEqual(check(current,current),current[:5])
        with self.assertRaises(ValueError):
            check(current,current[:5]+(("B (#2)","contributor",[],"contributor"),))
        with self.assertRaises(ValueError):
            check(current,current,"DISMISSED")
