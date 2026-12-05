# Audit TODO

Follow-ups from the code and `shotgun_api3` audit. Preserve the reference
server's observable behavior, including fault text, validation order, and
transaction side effects. Do not treat the client's documented behavior as
proof that every server supports it. Use synthetic data for tests and avoid
changing the reference site without an explicitly isolated test setup.

## Reliability and compatibility

### Follow operations under write contention

`follow` and `unfollow` in [follow.rs](src/shotgun_api/follow.rs) start
deferred transactions, read records, and then write. In a synthetic test,
`follow` failed immediately with a client `ProtocolError` while another
connection held a write transaction; the same request succeeded after the
lock was released. This has not been compared under load with the reference
server.

- [ ] Use an appropriate write-transaction and busy-wait policy, consistent
  with the immediate transactions used by ordinary mutations, without
  changing follow permissions, results, or fault precedence.
- [ ] Add a deterministic contention regression test: hold a competing write
  lock, start a follow operation, release the lock, and verify that the
  operation completes and its result persists. Cover `unfollow` as well.
- [ ] Verify idempotency, concurrent follow ordering, and existing retirement,
  revival, and automatic-follow behavior with the related tests in
  [test_follow_subscriptions.py](python_tests/test_follow_subscriptions.py).

### Subscription behavior on the reference server

The configured reference server returned `Not Found` for
`user_subscriptions_read`. The current
[implementation](src/shotgun_api/subscriptions.rs) instead returns locally
stored subscriptions, while [COMPATIBILITY.md](COMPATIBILITY.md) marks both
subscription methods as supported. The audit did not probe subscription
creation on the reference server.

- [ ] Record the read fault and its response shape in a sanitized reference
  fixture. Determine whether behavior depends on server configuration.
- [ ] Investigate `user_subscriptions_create` separately in an isolated
  environment; do not assume its behavior from the read result.
- [ ] Make the default behavior match the applicable reference server.
  If local subscription storage remains useful, make that intentional
  alternative explicit and opt-in rather than silently presenting it as
  reference behavior.
- [ ] Test both the reference-compatible behavior and any opt-in mode through
  `shotgun_api3`, including fault shape and stored-state behavior.
- [ ] Correct the compatibility table and related documentation to distinguish
  observed server behavior from the client's documented contract.

### Surface preference storage errors

[SitePreferences::load](src/preferences.rs) currently ignores several SQLite,
row-decoding, and JSON errors and substitutes missing values or defaults. A
synthetic malformed `api_max_entities_per_page` entry made `info()` report
5000 instead of the stored value of 7 without reporting an error.

- [ ] Distinguish genuinely absent optional or legacy preference tables and
  entries from malformed data and database failures. Keep the existing
  legacy and missing-preference defaults where they are intentional.
- [ ] Propagate or explicitly report unexpected storage and decoding errors,
  including through preference consumers and URL-option loading, rather
  than returning successful-looking defaults.
- [ ] Add focused tests for malformed JSON and a database read failure, as
  well as absent legacy tables and legitimate missing preferences. Verify
  that `info()` and preference-dependent reads and writes behave correctly.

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

- [ ] Split these modules incrementally along cohesive boundaries, reusing
  existing [read validation](src/shotgun_api/read/validate.rs) and dotted
  path handling rather than duplicating behavior.
- [ ] Keep transaction ownership, request and fault ordering, batch rollback,
  ID allocation, permissions, relationship handling, and event side effects
  unchanged. Avoid moving logic solely to shorten files.
- [ ] Run focused reference replay and integration tests after each extraction;
  include reads, standalone and batch mutations, links, permissions, and
  scheduling as applicable.

### Organize integration tests around behavior

- [ ] Split large test modules such as [test_find.py](python_tests/test_find.py)
  by coherent behavior while retaining shared fixtures and the existing
  sanitized reference replays.
- [ ] Keep tests for faults, ordering, side effects, and interaction between
  features alongside the relevant behavior; do not replace reference checks
  with tests that only assert fake-sg's current implementation.

## Client coverage and documented gaps

- [ ] Add `get_auth_cookie_handler` to the `shotgun_api3` quick reference in
  [COMPATIBILITY.md](COMPATIBILITY.md), noting that it is a client-side helper
  used for authenticated downloads and documenting any relevant server
  limitations.
- [ ] Investigate the documented lack of cloned follow relationships; determine
  whether they can be copied accurately and add reference-backed tests before
  changing clone behavior. Until then, retain the explicit limitation.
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
