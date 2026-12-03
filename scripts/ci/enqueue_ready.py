"""Join the installed controller's independent authority and the protected Ready result.

There is deliberately no mutation CLI. The serialized #10057 controller supplies
its own authority and owns recovery across process restarts. Only a new native
acknowledgment plus matching custody can confirm this particular request.
"""
from scripts.ci import native_queue
from scripts.ci import queue_eligibility


def enqueue_ready(adapter, api, root, base, ready_run_id, ready_attempt, *, authorize):
    subject = adapter.subject
    native_queue.require(subject.repository == queue_eligibility.REPO and subject.base_branch == "main"
                         and native_queue.oid(base) and base != subject.expected_head,
                         "unsupported Ready subject")
    original = None

    def read_current(observed):
        native_queue.require(observed["review_decision"] in (None, "APPROVED") and observed["queue_enabled"]
                             and not observed["draft"] and observed["stack_id"] is None,
                             "current native queue or review decision is ineligible")
        witness = queue_eligibility.verify_current(
            api, root, subject.pr, base, subject.expected_head, ready_run_id, ready_attempt)
        native_queue.require(witness["repository_id"] == queue_eligibility.REPO_ID
                             and witness["repository_node_id"] == subject.repository_node_id
                             and witness["pr_node_id"] == observed["pr_id"]
                             and witness["number"] == subject.pr and witness["base"] == base
                             and witness["head"] == subject.expected_head
                             and witness["ready_run_id"] == ready_run_id
                             and witness["ready_attempt"] == ready_attempt,
                             "Ready receipt and native transaction subjects differ")
        return witness

    def establish(selected, observed):
        # A missing GitHub reviewDecision is legitimate with zero required
        # counted approvals. verify_current independently verifies the exact
        # substantive review, its author, history and thread resolution.
        return callable(authorize) and authorize(selected, observed) is True

    def before_submit(_selected, observed):
        nonlocal original
        original = read_current(observed)
        return True

    result = adapter._enqueue(authorize=establish, before_submit=before_submit)
    result["admission_result"] = "NOT_PROVEN"
    if not result["mutation_attempted"]:
        return result
    if (result["status"] != "QUEUE_ENTRY_OBSERVED" or not result.get("acknowledged_entry_id")
            or result["acknowledged_entry_id"] != result["entry"]["id"]
            or result["entry"]["state"] == "UNMERGEABLE"):
        result["next_action"] = "Read current custody and disposition with the owner before any further write."
        return result
    # The native CAS binds H only. A late race or unreadable provider must
    # leave custody visible for disposition, even when this request got an ACK.
    try:
        unchanged = original is not None and read_current(result) == original
    except Exception:
        unchanged = False
    if unchanged:
        result.update(admission_result="CURRENT_READY_ENQUEUE_CONFIRMED",
                      ready_receipt_sha256=original["receipt_sha256"])
    else:
        result["next_action"] = "Eligibility changed or could not be verified after submission. Reconcile this entry."
    return result
