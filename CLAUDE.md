# burrow

Read `PLAN.md` before doing anything; it is the design and the milestone list.

- Work milestone by milestone (M0 first). Check the "Open decisions" section
  and confirm any still open with the user before starting M1.
- Hard requirement: clients never receive credentials (no keys, no reachable
  repo URL), and no secret ever appears on a command line on either machine.
  Tests must assert this.
- Keep all borg invocation in one module so borg 1.x/2.x differences stay
  contained.
- Update PLAN.md when a decision is made or the design changes.
