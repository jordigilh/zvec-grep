# Design documents (DDs)

A DD is the bounded spec of record for one slice of work — context,
requirements, design decisions (each with rationale and declined
alternatives), acceptance cells, probes, gates, and residuals — nothing
else. It is ratified by the owner on the slice's issue; iteration notes and
round transcripts never live here.

- Naming: `<short-slug>-<issue-number>-<YYYYMMDD>.md`
- Format: DD-NNN header table (issue, status, spec of record, branch, date),
  then numbered sections mirroring `mtime-writeback-177-20261228.md`
  (DD-001): Context → Requirements → Design decisions → Acceptance cells →
  Probes → Gates → Residuals → Rollout (when operationally relevant) →
  References.
- One DD per issue or PR-sized slice; amend in place when a review round
  changes the design, and note the amendment on the ratifying issue.
- Long-lived architectural decisions with rationale go to an ADR-style note
  in `docs/` instead; a DD references it rather than duplicating it.
