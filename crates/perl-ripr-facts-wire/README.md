# perl-ripr-facts-wire

Dependency-light typed authority for the `ripr-perl-facts-v2` wire contract.

The crate owns the v2 envelope, subject, identity, range, coverage, fact-family,
semantic-boundary, operational-limitation, and digest surface types. Its JSON
Schema is generated from those Rust types rather than hand-maintained as a
second authority.

This crate does **not** parse Perl, walk filesystems, run tests, execute Git,
own ProjectModel/workspace state, implement canonical packet serialization, or
migrate the production producer. Those are later producer/consumer issues.
