<!--
Thanks for contributing to Paykit! Please fill in the sections below.
Keep the title imperative and <=72 chars (e.g. "Implement private list fetch API").
-->

## Summary

<!-- What does this PR do, and why? Describe the motivation. -->

## Protocol impact

<!--
Does this change the wire format, storage paths, message kinds, or scope
strings? Cite the specs/v0.2 sections it implements. Spec changes go in their
own PR first. Reference THESAURUS.md for domain terms.
Write "None" if this PR has no protocol impact.
-->

## Performance impact

<!--
Did any file under paykit-sdk/tests/request_counts/observed/ or the targets
table in paykit-sdk/tests/request_counts/targets.rs change? For each action,
say by how many requests and rounds it changed, and why.
Write "None" if no observed count or target changed.
-->

## Downstream bindings

<!--
Does this change any public struct, enum, error code, or scope string that
language bindings will consume? If so, list it so the bindings can follow.
Write "None" if not applicable.
-->

## Checklist

- [ ] `cargo fmt` passes
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings` is clean
- [ ] `cargo test` passes (unit + doc tests)
- [ ] `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` builds
- [ ] Added tests for new behaviour (at least one positive and one failure-path test for new protocol features)
- [ ] Public API changes include `///` docs and use THESAURUS.md vocabulary
- [ ] All Paykit vector tests in `specs/v0.2/vectors/` still pass
- [ ] `cargo test -p paykit-sdk --test request_counts` passes, and any changed count is explained under Performance impact
- [ ] No internal review IDs, process words or private reference code (see AGENTS.md)
- [ ] I reviewed this PR myself and asked an LLM to review it and check whether it can be simplified
