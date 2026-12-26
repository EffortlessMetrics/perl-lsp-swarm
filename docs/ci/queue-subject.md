# Native queue identity and title checks

[The metadata contract](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/18255)
is one input to [native admission](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17900)
and [qualification on the actual group](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/10063).
Run [queue_subject.py](../../scripts/ci/queue_subject.py) from the checkout of
`GITHUB_SHA` with the Actions event variables and a read-only `GH_TOKEN`.
The CLI needs Git, Python 3.11+ and GitHub CLI. It calls no product tools.

| Event | Git identity | Additional required evidence |
| --- | --- | --- |
| `pull_request` | The preview P has exactly two parents. Its first parent is the scope base and its second is the PR head H. Checkout depth 2 is sufficient. | Fresh PR read agrees on open state, target repository and branch, source repository ID and H. A fork has its own source ID. The recorded PR base SHA can lag the preview, and main may advance without a rebase. |
| `merge_group` | The event identifies B, G and the native ref. Every commit in B..G must be a squash directly on the previous commit. Use full history. | For each proposed PR, its live queue entry must bind that exact parent and commit. The script verifies queue order, current H, title and the tree of H merged onto that parent. It reads the entries and ref again before returning. |

The terminal `(#N)` on each squash identifies the PR to query. The GraphQL
[merge queue entry](https://docs.github.com/en/graphql/reference/pulls#mergequeueentry)
supplies the independent commit, parent, PR and entry identities. A single-PR
lookup is made for each edge. No paginated list is sampled. If a fork head is
missing locally, Git fetches its public `refs/pull/N/head` from this repository
without the workflow token. Deleted, moved, reordered or incomplete input
causes refusal. An upstream synthetic commit may itself be the event base.
The membership claim covers B..G only, even if GitHub lands several entries
together.

The CLI prints one JSON object on success. Compare the entire object from
fresh reads before and after selected work. Its top-level `head` is P or G,
`tree` identifies the checked-out commit's tree, and `members[].head` is H.
Each group member also carries `queue_entry`, `commit`, `enqueued_at` and the
native admission run, attempt and job. Read-only Actions and Checks access
links the Result on H with the latest `started_at` no later than `enqueued_at`
to its job, suite, workflow path, PR number and source repository. The latest
start must be unique. Check IDs and listing order do not break ties. Completion
must fall between start and enqueue, inclusive. If that Result failed or was
unfinished at entry, an older success never replaces it.
A Result that started after entry, such as one from a label,
title or body event on a queued PR, is ignored. The live metadata reads still
apply to that edit. An incomplete check listing or a missing or invalid
timestamp prevents qualification. The queue API
returns the proposed merge commit, so reproducing a tree alone cannot prove
a source identity. A change to H with
the same tree changes the identity. A digest captures the current title,
author and exemption label without logging untrusted title text.

## Title policy

Require a standalone issue reference. Dependabot's exact bot login, the
`skip-title-check` label and a bare release version with optional `v` prefix
remain exempt. Under [the placeholder decision](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/724),
an all-zero issue reference is a warning at admission and must be repaired
before landing. As with drafts, it produces `queue_eligible: false` at
admission and refuses group qualification. A nonzero reference is a syntactic
check. Issue existence and relevance remain review concerns. The check never
posts comments or applies labels.

## Verification boundary

`queue_eligible` covers only the observed metadata. The separate enqueue
operation binds the reviewed H. GitHub owns protection and landing. The reads
reduce the stale-metadata window but cannot make a title edit atomic with
landing. A missing API field, failed tool or inconsistent subject cannot
produce a partial success. Manual dispatch is unsupported.

Each GitHub read gets at most three attempts and ten seconds of waiting. Only
timeouts, network errors before a response, HTTP 5xx and a 403 or 429 with a short `Retry-After`
are retried. Any other answer, including 404 or malformed JSON, is final. A
failure reports the HTTP status and GitHub request ID, never the payload. When
the response headers show no remaining requests, the failure names the quota and
its reset time and is not retried. A response with a further page is refused. The
enqueue mutation does not use this path and is sent once.

Run `python3 scripts/ci/test_queue_subject.py` to exercise real Git histories
against fixture API responses. The controls include a shallow preview, a fork
fetch, an invalid predecessor behind a valid tip, changed metadata on the same
H, a replacement H with the same tree, a changed or retired queue entry,
admissions around the enqueue time, and transient and definite read failures.
Hosted event reachability and protected landing require separate native evidence.
