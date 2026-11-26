# burrow

Read `PLAN.md` before doing anything; it is the design and the milestone list.

- Rust (stable), TOML config, Alpine container. Work milestone by milestone
  (M0 first). Confirm the "Still open" decisions in PLAN.md with the user
  before the milestone that needs them.
- Hard requirement: clients never receive credentials (no keys, no reachable
  repo URL), and no secret ever appears on a command line on either machine.
  Tests must assert this.
- All borg invocation and output parsing lives in `src/borg/` behind the
  `BorgBackend` trait (V1 = borg 1.4, V2 = borg 2). Nothing else builds borg
  arguments.
- Every job must clean up on both machines on every exit path (success,
  error, cancel, daemon shutdown).
- Keep dependencies few; justify each new crate.
- Before `git commit`: `cargo fmt`, `cargo clippy -- -D warnings`,
  `cargo test`.
- Update PLAN.md when a decision is made or the design changes.
