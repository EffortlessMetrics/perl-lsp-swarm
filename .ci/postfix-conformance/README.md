# Evaluation and transfer rules for postfix statements

The semantic controller is [#4886](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/4886).
These [#13267](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/13267)
examples specify the observable behavior a lowering must preserve. Run the examples
from the repository root with `prove -v .ci/postfix-conformance/semantics.t`.
The observations below are bounded to Perl 5.40.1 on x86_64 Linux. The
[version conformance probe](../../docs/reference/POSTFIX_CONFORMANCE.md) has a
separate purpose and runtime envelope.

## Evaluation matrix

Each row describes ordinary operands that complete normally. Boolean tests give
a predicate call scalar context. “Inherited” describes a bare call in the body:
in an ordinary discarded statement it receives void context, and in final
position in a subroutine it receives the caller's void, scalar, or list context.
Operators inside a body can impose their own operand contexts.

| Source form | Predicate or iterator | Body call context | Entry, repetition and exit |
| --- | --- | --- | --- |
| `S if P` | Boolean, once | Inherited | Evaluate P first. True runs S once, false skips S. |
| `S unless P` | Boolean, once | Inherited | Evaluate P first. False runs S once, true skips S. |
| `S while P` | Boolean, before each ordinary iteration | Inherited | True enters S, false exits. An initially false P executes S zero times. |
| `S until P` | Boolean, before each ordinary iteration | Inherited | False enters S, true exits. An initially true P executes S zero times. |
| `S for LIST` | List context, one evaluation of the list expression | Void | Visit each element in order with localized, aliased `$_`. Empty list skips S. |
| `S foreach LIST` | List context, one evaluation of the list expression | Void | The separately executed spelling has the same order, empty case and alias behavior. |

For ordinary predicate loops, N completed bodies entail N+1 tests on normal
exit. In `do { S } while P` and `do { S } until P`, the first body precedes
the first test. On normal exit, N completed bodies entail N tests, even when
the first test stops the loop. A terminal body can bypass the test entirely.
This corrects the blanket statement-first rule in #4886. Body call context
also does not specify the implicit return value of a sub ending in a loop.
See [perlsyn](https://perldoc.perl.org/5.40.1/perlsyn#Statement-Modifiers)
and [perlsub](https://perldoc.perl.org/5.40.1/perlsub#DESCRIPTION).

## Transfers and labels

A source label before a modified statement belongs to the whole statement.
Whether it names a runtime destination depends on the form. Compiling a
labelled transfer establishes syntax acceptance only. Execute it and observe
which body resumes, which element is current and whether execution falls through.
In the parser this prefix is a `LabeledStatement` around the modified statement.

| Modified statement | Unlabelled `next`, `last`, `redo` from its body | Explicit label |
| --- | --- | --- |
| `if`, `unless` | When the guard admits the transfer, resolve in the enclosing active loop. A skipped transfer has no effect. | A label on the modified statement supplies no loop target. An enclosing loop's label selects that loop. |
| `while`, `until`, including `do BLOCK` | Repetition alone supplies no loop-control target. Resolve in the enclosing active loop. | Same rule as the conditional forms. |
| `for`, `foreach` | The iterator is a target. `next` advances, `last` leaves it, `redo` repeats the current body with the same element. | A label on this iterator targets it. A named enclosing loop can be selected across it. |

If an executed transfer cannot resolve a target, Perl raises a runtime error.
Source labels and the destinations of next, last and redo therefore need
distinct representation. A `return` leaves the enclosing subroutine and a
`die` unwinds to its handler. Neither takes a normal successor through the
modifier. Dynamic localization of the topic ends when the iterator is left,
including on unwind. Earlier writes through the alias remain in the source
element. An empty iterator or skipped guard cannot make those writes.

## Obligations for compiler consumers

Preserve the sequence and multiplicity of predicate, iterable and body effects.
Each side-effecting test consumes the state left by the previous operation,
including the final test on normal loop exit. Keep the current element's storage
identity, writes and topic restoration on outgoing edges. Resolve transfers to
the appropriate destination with the state at the transfer. Do not invent a
test, iteration or fallthrough after an exit. The representation and verifier
belong to the PIR owners under #4886.

On the observed main revision, body HIR resolves transfers outward across all
postfix modifiers. That loses the iterator target for both iteration spellings.
Body PIR counts postfix statements as unsupported and walks both predicate
loop forms statement-first. That traversal cannot certify the runtime order.
The target and CFG owners can use the same fixture to discriminate these cases.
See the [HIR lowerer](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/c0f1524410e458fc11ecfcec447d89f3155cb3bd/crates/perl-parser-core/src/hir/lower.rs#L4395-L4417)
and the [PIR lowerer](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/c0f1524410e458fc11ecfcec447d89f3155cb3bd/crates/perl-parser-core/src/pir/lower.rs#L1210-L1230).

Unproven cases require separate evidence before admission: magic and tied
operands, overloaded truth, input-operator conditions, mutation of the iterable's
shape during iteration, read-only elements, implicit loop return values, dynamic labels, cross-sub
loop transfers, `goto` and process termination. Conditionally modified
declarations can have undefined behavior. Chained grammar and diagnostics
belong to #13274. #13273 owns the multi-version envelope. These examples do
not qualify a compiler, provider, or capability.
