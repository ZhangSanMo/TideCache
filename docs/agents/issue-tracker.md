# Issue Tracker (Local Markdown)

This repository tracks specs and work tickets as local Markdown files under `.scratch/`.

## Layout

- **Specs**: `.scratch/<feature-slug>/spec.md`
- **Tickets**: `.scratch/<feature-slug>/issues/<NN>-<slug>.md` (numbered `01`, `02`, ... in dependency order, blockers first; one ticket per file)

## Operations

- **Create a spec (`to-spec`)**: Write `.scratch/<feature-slug>/spec.md` with `Status: ready-for-agent` (or triage label metadata).
- **Create tickets (`to-tickets`)**: Write one file per ticket under `.scratch/<feature-slug>/issues/<NN>-<slug>.md` declaring `**Blocked by:**` (by ticket number/title, or `None (can start immediately)`) and `**Status:** ready-for-agent`.
- **Update status**: Edit the `**Status:**` field in the ticket file (e.g., `ready-for-agent` -> `in-progress` -> `done`).
- **Work the frontier**: Pick any ticket whose `Blocked by` tickets are all marked `done`.
