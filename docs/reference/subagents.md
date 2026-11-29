# Subagents and Pi packages

## Subagents

Declare a subagents folder in `muster.toml` (`[agents.subagents] source = "subagents"`), one Markdown file per subagent (`<name>.md`) with YAML frontmatter (`name` and `description` required, optional `tools` and `model`) and the body as the system prompt. The frontmatter is parsed as YAML (block scalars, quoted strings and list-form `tools` all work). `name` must match `[a-z0-9][a-z0-9._-]*` (no `/`, `\`, `..` or leading dot) and equal the file stem. Muster installs the file byte for byte where that is the agent's native format, and translates it where it differs:

| Agent | User scope | Project scope |
|---|---|---|
| Claude Code | `~/.claude/agents/<name>.md` | `.claude/agents/<name>.md` |
| Codex | `~/.codex/agents/<name>.toml` | `.codex/agents/<name>.toml` |
| OpenCode | `$XDG_CONFIG_HOME/opencode/agents/<name>.md` | `.opencode/agents/<name>.md` |
| Antigravity CLI | `~/.gemini/antigravity-cli/agents/<name>.md` | `.agents/agents/<name>.md` |
| Pi | `~/.pi/agent/agents/<name>.md` | `.pi/agents/<name>.md` |
| Cursor | `~/.cursor/agents/<name>.md` | `.cursor/agents/<name>.md` |
| GitHub Copilot | `~/.copilot/agents/<name>.agent.md` | `.github/agents/<name>.agent.md` |

Pi has no built-in subagents: its subagent extension (for example Pi's official example) discovers these files, so install it with `[agents.packages]` (below). Codex gets a TOML custom-agent file (`developer_instructions`); OpenCode gets a Markdown agent file with `mode: subagent` (the file name is the agent name); generated frontmatter is serialized as proper YAML/TOML, so descriptions with colons, quotes or line breaks stay valid. Fields a target cannot express (`tools`, and any other non-canonical frontmatter key, for Codex and OpenCode) are skipped with a `subagent_field_untranslated` warning. Subagents removed from the source are deleted on the next apply; files you add by hand are left alone. A file without valid frontmatter (missing fields or malformed YAML) is skipped with a `subagent_invalid` warning.

## Pi packages

Only Pi supports `[agents.packages]`. List package sources per adapter id:

```toml
[agents.packages]
pi = ["npm:some-extension@1.0.0", "git:github.com/acme/ext@v1", "./pi/my-ext"]
```

Muster writes them to the `packages` array of Pi's `settings.json` (`~/.pi/agent/settings.json`, or `.pi/settings.json` in a project). Entries starting with `./` or `../` are resolved against the config repository and written as absolute paths; everything else is written as-is. Empty entries are rejected. While `[agents.packages].pi` is declared, Muster owns the whole `packages` list, so packages added with `pi install` are replaced on the next apply; remove the declaration and the key is removed. Declaring packages for an agent that does not support them gives an `unsupported_feature` warning.
