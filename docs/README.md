# Muster Documentation

Welcome to the Muster documentation directory. Below is the index of available documentation, specifications, guides, and architectural decision records:

## Guides

- [Updating Muster](guides/updating.md). `muster self update`, the opt-in scheduled update, what is verified and how to go back to an older version.
- [Connect a machine to Muster Cloud](guides/cloud.md). Account login, linking, verified sync, export and local cleanup (CLI side only).
- [Guía del Modo Equipo (Team Mode)](guides/team-mode.md) — Guía paso a paso para configurar repositorios compartidos, flujos de invitación, enrolamiento de máquinas, quórum de administradores, revocación y rotación de secretos.

## Security

- [Security verification](security/verification.md) — Property tests, fuzzing, Kani proofs and the TLA+ team-revocation model.

## Research


## Specifications & Concepts

- [Muster Specification](SPEC.md) — The comprehensive product and design specification.
- [Glossary](../GLOSSARY.md) — Ubiquitous language and domain vocabulary.

## Agent Documentation

- [Muster for Agents](agents/muster-for-agents.md) — Operating Muster from CLI, automation scripts, or MCP tools.
- [Issue Tracker Guidelines](agents/issue-tracker.md) — Conventions for filing and managing issues.
- [Triage Labels](agents/triage-labels.md) — Issue labeling scheme.
- [Domain Terminology Guide](agents/domain.md) — Domain model guidelines for coding agents.

## Architecture Decision Records

- [ADR 0001: Single Command Registry](adr/0001-single-command-registry.md)
- [ADR 0002: Skills Vendoring and Lockfile](adr/0002-skills-vendoring-and-lockfile.md)
- [ADR 0006: Self-update](adr/0006-self-update.md)
