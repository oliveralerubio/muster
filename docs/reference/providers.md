# AI providers

Declare endpoints once and sync their settings to your machines:

```toml
[providers.work]
kind = "openai-compatible"
base_url = "https://gateway.example/v1"
default_model = "team-model"
key = "native://app/gateway"

[agents.providers]
codex = "work"
opencode = "work"

[secrets."native://app/gateway"]
allow = ["codex", "opencode"]
```

Use `muster provider add`, `provider list`, `provider rm`, and `provider use work --agent codex` (or add `--clear` to unset the selection). `provider add --key native://app/gateway --value-stdin --allow codex ...` stores a piped key in the vault; avoid `--value`, which exposes it in shell history and process arguments. The panel's **AI providers** view lists key references, receiving agents and endpoint settings, with add/remove actions. Profile overrides merge individual provider fields; `muster plan --explain` shows their sources. Explicit `[agents.models]` choices win over provider defaults.

Claude Code, Codex and OpenCode receive native settings; unsupported adapters warn only when selected for a provider. Codex accepts OpenAI-compatible kinds; Anthropic and Google endpoints are skipped with a warning. The assumed Codex wire format is `chat` for `openai`, `openai-compatible` and `ollama`; verify compatibility with your installed Codex release. The installed CLI help does not document this mapping. Keys are protected in the repository, but resolved keys can live in the agent's configuration on each machine, like MCP secrets. Codex and OpenCode `env://` keys keep environment references in settings; export the variable in the agent's environment.

Claude providers can use `api_key_helper = true` to resolve keys at runtime. Set `approval = "each"` and `approval_ttl = "15m"` on the secret to require a human lease for the helper or MCP. Review `muster secret requests`, approve from a terminal or the panel, and revoke with `muster secret revoke <id>`. `--yes` alone cannot approve without a terminal. Delivered keys may remain cached after revocation. See [runtime secret approvals](../agents/muster-for-agents.md#runtime-secret-approvals) for the commands and trust limits.

**Subscription logins are one command per agent per machine**, not synced credentials: run `muster provider login claude` or `muster provider login codex` on each machine. Muster delegates to the native login; it never copies OAuth refresh tokens, `auth.json`, `.credentials.json` or Keychain entries. See the [agent guide](../agents/muster-for-agents.md#ai-providers) for commands and surface restrictions. `muster doctor --offline` checks local keys and required logins; network key checks require explicit `--check-keys`.
