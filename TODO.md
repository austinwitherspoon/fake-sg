# Audit TODO

Follow-ups from the code and `shotgun_api3` audit. Preserve the reference
server's observable behavior, including fault text, validation order, and
transaction side effects. Do not treat the client's documented behavior as
proof that every server supports it. Use synthetic data for tests and avoid
changing the reference site without an explicitly isolated test setup.

## Reliability and compatibility

### Remove full-database copies from rejected-credential handling

[argument_fault_or_denied and scratch_copy](src/shotgun_api.rs) run requests
on a `VACUUM INTO` copy to reproduce Shotgun's parameter-fault precedence.
Each applicable rejected credential therefore incurs database-sized temporary
I/O and can fail if the temporary copy cannot be created.

- [ ] Extract reusable, side-effect-free parameter validation from request
  execution where possible, and use it for rejected credentials without
  copying the whole database. Preserve any necessary database-dependent
  validation; do not replace observed behavior with a generic auth fault.
- [ ] Preserve the method-specific order: missing credentials and methods
  that authenticate first, rejected credentials versus parameter faults,
  and later CRUD or nested-batch faults. Preserve exact response envelopes
  and fault text.
- [ ] Test valid and invalid parameters with rejected credentials across
  representative read, mutation, batch, schema, and session methods.
  Verify that validation never persists records, schema changes, event logs,
  sequence changes, uploaded files, or other side effects.
- [ ] Verify the new path does not require a database-sized temporary copy,
  and update the authentication notes in [COMPATIBILITY.md](COMPATIBILITY.md).

## Code organization

### Separate read and write responsibilities

[write.rs](src/shotgun_api/write.rs) combines transaction orchestration,
validation, CRUD, links, scheduling, uploads, and entity-specific side
effects. [read.rs](src/shotgun_api/read.rs) combines request processing,
filter compilation, SQL, sorting, and result projection. Their size and
cross-module dependencies make changes harder to review.

- [x] Split these modules incrementally along cohesive boundaries, reusing
  existing [read validation](src/shotgun_api/read/validate.rs) and dotted
  path handling rather than duplicating behavior.
- [x] Keep transaction ownership, request and fault ordering, batch rollback,
  ID allocation, permissions, relationship handling, and event side effects
  unchanged. Avoid moving logic solely to shorten files.
- [x] Run focused reference replay and integration tests after each extraction;
  include reads, standalone and batch mutations, links, permissions, and
  scheduling as applicable.
  (`write.rs` now delegates to `write/{values,links,retire,booking,upload}.rs`
  and `read.rs` to `read/{filter,project,sort}.rs`. Each extraction moved code
  unchanged apart from imports and visibility; `cargo test` ran after each, and
  the full pytest suite, including reference replays, passed on the result.
  Transaction orchestration, CRUD, and Task scheduling remain in `write.rs`.)

### Organize integration tests around behavior

- [ ] Split large test modules such as [test_find.py](python_tests/test_find.py)
  by coherent behavior while retaining shared fixtures and the existing
  sanitized reference replays.
- [ ] Keep tests for faults, ordering, side effects, and interaction between
  features alongside the relevant behavior; do not replace reference checks
  with tests that only assert fake-sg's current implementation.

## Client coverage and documented gaps

- [x] Add `get_auth_cookie_handler` to the `shotgun_api3` quick reference in
  [COMPATIBILITY.md](COMPATIBILITY.md), noting that it is a client-side helper
  used for authenticated downloads and documenting any relevant server
  limitations.
- [x] Investigate the documented lack of cloned follow relationships; determine
  whether they can be copied accurately and add reference-backed tests before
  changing clone behavior. Until then, retain the explicit limitation.
  (Captured `follow_queries` against the reference site and implemented cloning
  of observable follows and `followers()` order via `following()` and
  `followers()`, documenting the remaining Shotgun API limitation that follows
  hidden by pre-clone retirement cannot be observed or restored on revival.)
- [ ] Evaluate direct cloud and multipart upload support against the real
  server and client protocol. Keep the existing direct-upload behavior and
  advertised capabilities consistent unless the complete alternative flow is
  implemented and tested; retain documented storage limits and limitations.
- [ ] Continue comparing public client methods and options against sanitized
  reference outcomes. Mark unverified or intentionally different behavior
  accurately rather than calling it fully supported.

## Verification

- [ ] Add focused regression tests for each behavior change and update related
  documentation. Use captured reference responses where available.
- [ ] Run the relevant targeted tests during each change, then run `cargo test`
  and `uv run --no-sync pytest python_tests` for the integrated changes.
- [ ] Run `cargo fmt --check` and the applicable Clippy commands from
  [README.md](README.md) when Rust code changes.
