# Installed Perl coverage fixture

Copy this directory to a temporary location and open `coverage.code-workspace`
with the installed extension. Both roots contain `t/price.t` and
`lib/Fixture/Shipment.pm`. The alpha and beta tests require their own root's
module and assert different prices for the same quantity.

## Baseline

In Test Explorer, expand alpha's `t/price.t` and select `alpha shipment price`.
Beta has a separate child named `beta shipment price`. Look for **Run With Coverage**.
If the installed extension offers the profile, run it for alpha and then both
roots. If the profile is unavailable, record that result for the installed
journey. To check the fixture's ordinary tests independently, run the following
from this directory. Both tests should pass.

```sh
prove -v alpha/t/price.t beta/t/price.t
```

| Root and source | What the baseline tests execute |
| --- | --- |
| `alpha/lib/Fixture/Shipment.pm` | `price(2)` takes the positive branch, calls `regular()` and returns 6. The assignment in the else branch is skipped. |
| `alpha/lib/Fixture/Rates.pm` | `regular()` returns 3. `adjustment()` is never called. |
| `beta/lib/Fixture/Shipment.pm` | `price(2)` returns 14. This module contains no conditional. |

Use the admitted Devel::Cover report for numeric totals. Versions and criteria
can count module setup as well as named subroutines. Match each Test Coverage
result to its root and source. A report with only file summaries can verify
those summaries. Individual line and branch details require an oracle that
actually reports them.

## Edit and failure controls

1. After a passing coverage run, change `return 3;` to
   `return 3 + adjustment();` in the copied `alpha/lib/Fixture/Rates.pm` and
   save it. Check that its previous projection is stale before rerunning. On
   rerun both tests still pass, and `adjustment()` now executes.
2. In a fresh fixture copy, replace `alpha/t/price.t` with
   `variants/price.t.fail` and run the workspace cohort. Alpha reaches the
   same source as the baseline and fails its assertion with actual 6,
   expected 7. Beta still passes. Check the ordinary test outcome and the
   correlated coverage outcome independently.
3. Remove and re-add beta as a workspace root. A result for its `price.t`
   or `Shipment.pm` belongs to beta even when alpha has the same relative path.
