"""Exercise the same provider verifier used before and after the four product checks."""
from copy import deepcopy
import unittest

from scripts.ci.verify_bootstrap_pr import ID, INSTALL, INSTALL_BRANCH, REPO, STOCK, ROUTES, verify


class Bootstrap(unittest.TestCase):
    def fixture(self, subsequent=False, head_ref=None):
        n = INSTALL + 1 if subsequent else INSTALL
        b, h, p = ("b" * 40 if subsequent else STOCK), "a" * 40, "c" * 40
        ref = f"refs/pull/{n}/merge"
        head_ref = head_ref or ("feature/second-pr" if subsequent else INSTALL_BRANCH)
        repo = {"id": ID, "full_name": REPO}
        user = {"login": "maintainer"}
        label = {"name": f"boot-{p}-cafe", "id": 33}
        pr = {"state": "open", "draft": False, "number": n, "labels": [label],
              "head": {"ref": head_ref, "repo": repo, "sha": h},
              "base": {"ref": "main", "repo": repo, "sha": b}, "merge_commit_sha": p}
        env = dict(GITHUB_ACTOR="maintainer", GITHUB_TRIGGERING_ACTOR="maintainer", GITHUB_SHA=p,
                   GITHUB_EVENT_NAME="pull_request", GITHUB_REPOSITORY=REPO, GITHUB_REPOSITORY_ID=str(ID),
                   GITHUB_RUN_ATTEMPT="1", GITHUB_REF=ref, GITHUB_HEAD_REF=head_ref, GITHUB_BASE_REF="main", GITHUB_WORKFLOW_SHA=p, GITHUB_RUN_ID="987",
                   GITHUB_WORKFLOW_REF=f"{REPO}/.github/workflows/ci.yml@{ref}")
        event = dict(action="labeled", number=n, pull_request=pr, label=label, repository=repo, sender=user)
        api = {
            f"collaborators/{user['login']}/permission": {"user": user, "permission": "write", "role_name": "maintain"},
            f"issues/{n}/events?per_page=100&page=1": [{"event":"labeled","label":label,"actor":user,"id":202}],
            "branches/main": {"name": "main", "protected": True, "commit": {"sha": b}},
            f"git/ref/heads/{head_ref}": {"ref": f"refs/heads/{head_ref}", "object": {"type":"commit", "sha":h}},
            f"git/ref/pull/{n}/merge": {"ref": ref, "object": {"type": "commit", "sha": p}},
            "git/commits/" + p: {"sha": p, "parents": [{"sha": b}, {"sha": h}]}, f"pulls/{n}": deepcopy(pr),
        }
        return env,event,api

    def test_all_three_workflow_identities(self):
        env, ev, api = self.fixture()
        for source in ROUTES:
            env["GITHUB_WORKFLOW_REF"] = f"{REPO}/.github/workflows/{source}@{env['GITHUB_REF']}"
            receipt = verify(env,ev,api.__getitem__)
            self.assertEqual(receipt.split(":"), [ev["pull_request"]["base"]["sha"],
                ev["pull_request"]["head"]["sha"], env["GITHUB_SHA"],"987","1"])


    def test_stale_inputs_before_or_after_work(self):
        for mutation in ("base","head","preview","parents","permission","changed-label","withdrawn",
                         "rerun","sender","protected","foreign","draft","old-label","ready","wrong-workflow"):
            with self.subTest(mutation=mutation):
                env, ev, api = self.fixture()
                n,p = ev["number"],env["GITHUB_SHA"]
                live = api[f"pulls/{n}"]
                if mutation=="base": api["branches/main"]["commit"]["sha"]="0"*40
                if mutation=="head": live["head"]["sha"]="f"*40
                if mutation=="preview": api[f"git/ref/pull/{n}/merge"]["object"]["sha"]="e"*40
                if mutation=="parents": api["git/commits/"+p]["parents"].reverse()
                if mutation=="permission": api["collaborators/maintainer/permission"]["role_name"]="write"
                if mutation=="changed-label": live["labels"][0]["id"] += 1
                if mutation=="withdrawn": live["labels"]=[]
                if mutation=="rerun": env["GITHUB_RUN_ATTEMPT"]="2"
                if mutation=="sender": env["GITHUB_TRIGGERING_ACTOR"]="other"
                if mutation=="protected": api["branches/main"]["protected"]=False
                if mutation=="foreign": live["head"]["repo"]["id"]=0
                if mutation=="draft": live["draft"]=True
                if mutation=="old-label": ev["label"]["name"]="bootstrap-"+"f"*40
                if mutation=="ready": ev["action"]="ready_for_review"
                if mutation=="wrong-workflow": env["GITHUB_WORKFLOW_SHA"]="f"*40
                with self.assertRaises(ValueError):verify(env,ev,api.__getitem__)


    def test_withdrawal_and_reattachment_reject_all_attempts_using_the_same_nonce(self):
        for who in ("triage-user", "maintainer"):
            env, event, api = self.fixture()
            events = api["issues/19705/events?per_page=100&page=1"]
            first = deepcopy(events[0])
            events.extend([dict(first, id=203, event="unlabeled"), dict(first, id=204, actor={"login":who})])
            with self.assertRaises(ValueError):
                verify(env, event, api.__getitem__)

    def test_subsequent_product_pr_and_rollback_require_their_own_live_authority(self):
        for head_ref in ("feature/second-pr", "ci/19705-restore-ordinary-qualification"):
            with self.subTest(head_ref=head_ref):
                env, event, api = self.fixture(True, head_ref=head_ref)
                self.assertEqual(verify(env, event, api.__getitem__).split(":")[:3],
                                 [event["pull_request"]["base"]["sha"], event["pull_request"]["head"]["sha"], env["GITHUB_SHA"]])
                # A rename, changed live tip, or fork on the same-named ref cannot inherit this request.
                for mutation in ("renamed", "tip", "fork", "base", "preview", "invalid-nonce", "withdrawal", "rerun"):
                    with self.subTest(mutation=mutation):
                        ce, cv, cp = deepcopy((env, event, api))
                        current = cp[f"pulls/{cv['number']}"]
                        if mutation == "renamed": current["head"]["ref"] += "-renamed"
                        if mutation == "tip": cp[f"git/ref/heads/{head_ref}"]["object"]["sha"] = "f" * 40
                        if mutation == "fork": current["head"]["repo"]["id"] = 1
                        if mutation == "base": cp["branches/main"]["commit"]["sha"] = STOCK
                        if mutation == "preview": current["merge_commit_sha"] = "e" * 40
                        if mutation == "invalid-nonce": cv["label"]["name"] = f"boot-{ce['GITHUB_SHA']}-nope"
                        if mutation == "withdrawal": current["labels"] = []
                        if mutation == "rerun": ce["GITHUB_RUN_ATTEMPT"] = "2"
                        with self.assertRaises(ValueError): verify(ce, cv, cp.__getitem__)

    def test_stock_is_reserved_for_the_published_installer_pr_and_branch(self):
        for mutation in ("different-pr", "different-branch"):
            env, event, api = self.fixture()
            if mutation == "different-pr":
                event["number"] += 1
            else:
                event["pull_request"]["head"]["ref"] = env["GITHUB_HEAD_REF"] = "other"
            with self.assertRaises(ValueError): verify(env, event, api.__getitem__)
