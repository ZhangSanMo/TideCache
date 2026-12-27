# Domain Docs

This repository uses a **single-context** domain documentation layout:

- **Glossary**: `GLOSSARY.md` at the repository root. Contains canonical domain terminology only, devoid of implementation details.
- **Architecture Decision Records (ADRs)**: `docs/adr/<NNNN>-<slug>.md`. Created sparingly only when a decision is hard to reverse, surprising without context, and the result of a real trade-off.

## Consumer Rules

- Read `GLOSSARY.md` and relevant ADRs in `docs/adr/` before designing, writing specs, splitting tickets, or modifying code.
- Use canonical terms from `GLOSSARY.md` consistently across specs, tickets, code, and docs.
- Update `GLOSSARY.md` inline whenever a domain term is added, sharpened, or retired.
