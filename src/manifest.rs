//! `muster.toml`: the manifest model and its JSON Schema.
//!
//! Validation is strict: unknown top-level keys are rejected unless they start
//! with `x-` (free extension space, preserved but ignored by Muster).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::adapters::config::{
    AgentsConfig, AiProvider, McpServer, SkillCustomization, SkillRemote, SkillsConfig,
};
use crate::engine::layer;
use crate::errors::MusterError;

pub const FILE_NAME: &str = "muster.toml";
const EXTENSION_PREFIX: &str = "x-";

/// Muster manifest (`muster.toml`). Top-level keys starting with `x-` are free extensions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(
    deny_unknown_fields,
    extend("patternProperties" = { "^x-": {} })
)]
pub struct Manifest {
    /// Manifest format version.
    pub version: u32,
    /// Limit undeclared vault groups to active admins, recovery and explicit Cloud grants.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_readers: bool,
    /// age recipients removed by `muster revoke`. Vault encryption and
    /// enrollment refuse them, so a stale reader list cannot re-grant access.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_recipients: Vec<String>,
    /// Signing keys of machines removed by `muster revoke` or `muster member
    /// rm`. Signed governance: a machine with one of these keys can never be
    /// enrolled again, and the list only shrinks with the full admin quorum.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_signing_keys: Vec<String>,
    /// Offline recovery key: its public recipient is added to every secret group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
    /// Fleet machines, keyed by machine name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, Machine>,
    /// Team members, keyed by member name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub members: BTreeMap<String, Member>,
    /// Secret groups, keyed by group name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Group>,
    /// Agent configuration profiles, keyed by profile name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, Profile>,
    /// Agent configuration: enabled adapters, shared instructions, hooks,
    /// permissions. In team mode this is the approved team profile (the
    /// lowest-precedence layer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<AgentsConfig>,
    /// Declared MCP servers (stdio and remote), keyed by server name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpServer>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(rename = "providers")]
    pub ai_providers: BTreeMap<String, AiProvider>,
    /// Managed dotfiles, keyed by target path relative to `$HOME`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, ManagedDotfile>,
    /// Per-secret agent access, keyed by secret reference
    /// (`native://app/api`, `env://VAR`, ...). Deny by default: a reference
    /// with no `allow` entry reaches no agent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretPolicy>,
    /// Configuration for the built-in MCP server (`muster mcp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<McpServerConfig>,
    /// Ids of remote agent identities (`claude-web`, `openclaw-ventas`) that
    /// connect to `muster mcp --http` or Muster Cloud. An id here may appear
    /// in `[secrets."<ref>"] allow` like an adapter id. Credentials never live
    /// in the manifest: `muster remote-agent add` keeps only a token hash in
    /// the local state of the machine that serves them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_agents: Vec<String>,
    /// Team governance settings (`[team]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<TeamConfig>,
    /// Muster Cloud as a declared reader of some vault groups (`[cloud]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudReader>,
    // Later tickets add members, groups and profiles.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

/// Team governance settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TeamConfig {
    /// Distinct admins that must approve a machine enrollment or a member
    /// before it takes effect (>= 1). The recovery key always counts as a
    /// full approval (break-glass).
    #[serde(default = "default_required_approvals")]
    #[schemars(range(min = 1))]
    pub required_approvals: u32,
}

fn default_required_approvals() -> u32 {
    1
}

/// Public half of the offline recovery key. The secret half is never stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    /// age x25519 recipient (`age1...`).
    pub recipient: String,
    /// Ed25519 signing key (`musterpk1...`) derived from the recovery key, so
    /// the break-glass path can sign fleet state and approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<String>,
}

/// A whole file Muster writes under `$HOME` (`muster sync`), with its
/// contents stored in the config repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedDotfile {
    /// Path of the contents inside the config repo (e.g. `files/.gitconfig`).
    pub source: String,
    /// Written with mode 0600 and never shown in diffs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    /// Written executable (0755, or 0700 when private).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

/// One machine of the fleet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// age x25519 recipient (`age1...`) of the machine identity.
    pub recipient: String,
    /// Ed25519 public key (`musterpk1...`) the machine signs fleet state and
    /// approvals with. Absent in legacy manifests until the machine publishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<String>,
    /// `<os>-<arch>`, e.g. `linux-x86_64`.
    pub platform: String,
    /// Muster version that last wrote this entry.
    pub muster_version: String,
    /// Agent CLIs detected on the machine (`claude`, `codex`, `opencode`).
    #[serde(default)]
    pub agents: Vec<String>,
    /// SSH host alias or `user@host` used to reach this machine, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// RFC 3339 timestamp of the last successful sync, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<String>,
    /// Free-form role of the machine in the fleet (e.g. `workstation`, `server`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Agent configuration profile applied to the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Digest of the team-approved layers this machine last applied
    /// (written by `sync`/`agents apply`; compared by `status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_profile: Option<String>,
}

/// Team role of a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    #[default]
    Member,
}

/// Lifecycle of a member: invited (pending) until an admin approves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MemberStatus {
    #[default]
    Pending,
    Active,
}

/// A person of the team with one or more machines.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Member {
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub status: MemberStatus,
    /// Names of the member's machines (entries of `[machines]`, or names
    /// reserved for machines that have not enrolled yet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<String>,
    /// Personal agent profile (layered above group profiles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Member who invited this member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invited_by: Option<String>,
    /// Random nonce minted when the member was invited. Signed approvals are
    /// bound to it, so approvals of an earlier invitation never verify against
    /// a re-invitation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_nonce: Option<String>,
    /// Payload hash of the signed fleet state the invitation was created in;
    /// also bound into every approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invited_at_state: Option<String>,
    /// Admin who approved the invitation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    /// Admins who approved the invitation so far, while it waits for the
    /// team quorum (`[team] required_approvals`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<String>,
}

/// Muster Cloud as a reader of vault groups (`[cloud]`): the workspace's
/// public key is added to the recipients of every listed group, so the hosted
/// agent server can decrypt those groups, and only those. Marking is per
/// group because a group is one ciphertext. Signed governance: changing it
/// needs the same admin signatures as any reader change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudReader {
    /// Cloud workspace (UUID) whose key this is.
    pub workspace: String,
    /// The workspace's Cloud public key (`age1...`), fetched from Cloud.
    pub recipient: String,
    /// Vault groups Cloud reads (declared under `[groups]` or not). Empty
    /// keeps the workspace and its key pinned after the last group is unmarked.
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Whether `text` is a hyphenated UUID (8-4-4-4-12 hex digits).
fn is_uuid(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A secret group: one vault file encrypted for its readers (+ the recovery key).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Group {
    #[serde(default)]
    pub readers: Readers,
    /// Agent profile applied to the group's member readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// Readers of a secret group.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Readers {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// Other groups whose readers also read this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<String>,
    /// Raw age recipients (`age1...`) outside the fleet (e.g. CI keys).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<String>,
}

impl Readers {
    /// Remove `reader` from members, groups, machines and raw recipients.
    /// Returns true if any list changed.
    pub fn remove(&mut self, reader: &str) -> bool {
        let mut lists = [
            &mut self.members,
            &mut self.groups,
            &mut self.machines,
            &mut self.recipients,
        ];
        let mut removed = false;
        for list in &mut lists {
            let before = list.len();
            list.retain(|r| r != reader);
            removed |= list.len() != before;
        }
        removed
    }
}

/// A named agent configuration layer.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<AgentsConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpServer>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(rename = "providers")]
    pub ai_providers: BTreeMap<String, crate::adapters::config::AiProviderOverride>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self::new()
    }
}

/// Which agents may receive a secret (`[secrets."<reference>"]`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretPolicy {
    /// Agents allowed to receive the secret: an adapter id (`claude`) grants
    /// it everywhere; `agent@project` only inside that project (the project
    /// directory's name). Empty = no agent (the human CLI always can).
    /// `None` = no list declared; `Some([])` = explicit `allow = []` (deny all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub approval: SecretApproval,
    pub approval_ttl: Option<String>,
    /// A known service from the catalog (`github`, `slack`, `openai`, ...):
    /// `secret_fetch` takes its hosts, methods, paths and credential
    /// placement from there. Mutually exclusive with `fetch`. Required for a
    /// connection (`oauth://<id>`), where it names the OAuth provider; a
    /// provider outside the catalog then needs a `fetch` rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// A hand-written usage rule for `secret_fetch`, for services outside the
    /// catalog. Without `service` or `fetch`, `secret_fetch` refuses the secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch: Option<FetchRule>,
}

/// Where `secret_fetch` may send a secret and how it is attached
/// (`[secrets."<ref>".fetch]`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchRule {
    /// Allowed hosts: `api.example.com`, `*.example.com` (one or more labels),
    /// or `host:port` for a non-default port. HTTPS only, unless the
    /// destination is a private address and `private_network = true`.
    pub hosts: Vec<String>,
    /// Allowed methods (`GET`, `POST`, ...). Empty = any standard method.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    /// Allowed path patterns: `*` matches within one segment, `**` across
    /// segments (`/v1/**` for everything under `/v1/`). Empty = any path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Header that carries the credential (default `Authorization`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// Header value template with `{value}` (default `Bearer {value}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Send the credential as this query parameter instead of a header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Send HTTP Basic auth with this user name and the secret as password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basic_user: Option<String>,
    /// Allow loopback and private-network destinations (RFC 1918, CGNAT,
    /// unique local IPv6), over plain HTTP too. Link-local and cloud metadata
    /// addresses stay blocked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_network: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SecretApproval {
    #[default]
    None,
    Each,
}

impl SecretPolicy {
    /// The declared allow entries (empty when absent or explicitly empty).
    pub fn allow_list(&self) -> &[String] {
        self.allow.as_deref().unwrap_or(&[])
    }

    /// The allow entries joined for messages, `none` when there are none.
    pub fn allowed_text(&self) -> String {
        if self.allow_list().is_empty() {
            "none".to_owned()
        } else {
            self.allow_list().join(", ")
        }
    }

    /// Whether `agent` may receive the secret when rendering for `project`
    /// (`None` = user scope).
    pub fn allows(&self, agent: &str, project: Option<&str>) -> bool {
        self.allow_list()
            .iter()
            .any(|entry| match entry.split_once('@') {
                None => entry == agent,
                Some((a, p)) => a == agent && project == Some(p),
            })
    }
}

/// `agent` or `agent@project`, with `agent` a known adapter id.
pub fn validate_allow_entry(entry: &str) -> Result<(), String> {
    validate_allow_entry_in(entry, &[])
}

/// `agent` or `agent@project`, with `agent` a known adapter id or one of the
/// declared `remote_agents`. A near miss names the closest known id.
pub fn validate_allow_entry_in(entry: &str, remote_agents: &[String]) -> Result<(), String> {
    let (agent, project) = match entry.split_once('@') {
        Some((a, p)) => (a, Some(p)),
        None => (entry, None),
    };
    let declared = remote_agents.iter().any(|id| id == agent);
    if crate::adapters::find(agent).is_none() && !declared {
        let known: Vec<&str> = crate::adapters::ADAPTERS
            .iter()
            .map(|a| a.id)
            .chain(remote_agents.iter().map(String::as_str))
            .collect();
        let suggestion = closest(agent, &known)
            .map(|id| format!("; did you mean `{id}`?"))
            .unwrap_or_default();
        return Err(format!(
            "unknown agent `{agent}` in allow entry `{entry}` (known: {}){suggestion} A remote \
             agent must be declared first: `muster remote-agent add {agent}`",
            known.join(", ")
        ));
    }
    if project.is_some_and(|p| p.is_empty() || p.contains(['/', '\\', '@'])) {
        return Err(format!(
            "invalid allow entry `{entry}`: expected <agent> or <agent>@<project>"
        ));
    }
    Ok(())
}

/// The candidate closest to `input` when it looks like a typo of it.
pub(crate) fn closest<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    candidates
        .iter()
        .map(|c| (strsim::damerau_levenshtein(input, c), *c))
        .filter(|(distance, c)| *distance <= 2.max(c.len() / 4))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, c)| c)
}

/// A remote agent id: lowercase kebab-case, 1 to 63 characters, starting
/// with a letter, and not an adapter id or alias.
pub fn validate_remote_agent_id(id: &str) -> Result<(), String> {
    let mut chars = id.chars();
    let shaped = id.len() <= 63
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !id.ends_with('-')
        && !id.contains("--");
    if !shaped {
        return Err(format!(
            "invalid remote agent id `{id}`: use lowercase kebab-case such as `claude-web`"
        ));
    }
    if crate::adapters::resolve_agent_id(id).is_some() {
        return Err(format!(
            "`{id}` is a local agent id; pick a distinct name such as `{id}-web`"
        ));
    }
    Ok(())
}

/// Built-in MCP server configuration (`muster mcp`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Register the built-in MCP server in enabled agents' global configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register: Option<bool>,
    /// Secret references explicitly allowed to be revealed through MCP.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reveal: Vec<String>,
}

/// Which age recipients the vault may encrypt to / expect on existing groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultPolicy {
    /// Recipients revoked by `muster revoke`: never encrypted to.
    pub revoked: std::collections::BTreeSet<String>,
    /// Enrolled machines, group `readers.recipients` and the recovery key.
    pub authorized: std::collections::BTreeSet<String>,
}

impl Manifest {
    pub fn new() -> Self {
        Self {
            version: 1,
            explicit_readers: false,
            revoked_recipients: Vec::new(),
            revoked_signing_keys: Vec::new(),
            recovery: None,
            machines: BTreeMap::new(),
            members: BTreeMap::new(),
            groups: BTreeMap::new(),
            profiles: BTreeMap::new(),
            agents: None,
            mcp: BTreeMap::new(),
            ai_providers: BTreeMap::new(),
            files: BTreeMap::new(),
            secrets: BTreeMap::new(),
            mcp_server: None,
            remote_agents: Vec::new(),
            team: None,
            cloud: None,
            extensions: BTreeMap::new(),
        }
    }

    /// Load and validate `<config_dir>/muster.toml`. A missing file is an
    /// operational error (the repo is not initialized).
    pub fn load(config_dir: &Path) -> Result<Self, MusterError> {
        let path = config_dir.join(FILE_NAME);
        let text = match crate::platform::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(MusterError::Operational(format!(
                    "not initialized: {} does not exist; run `muster init` (new fleet) or `muster join <url>` (join an existing fleet; same as `muster sync --remote <url> --pull` then `muster enroll`)",
                    path.display()
                ))
                .with_diagnostic("not_initialized", Some("muster init".into())))
            }
            Err(e) => return Err(MusterError::Operational(format!("{}: {e}", path.display()))),
        };
        Self::parse(&text, &path.display().to_string())
    }

    /// The recipient policy of `<config_dir>/muster.toml` for the vault, read
    /// leniently so a manifest that is broken elsewhere does not hide the
    /// vault. `None` when there is no manifest; an unparsable one fails closed.
    pub fn vault_policy(config_dir: &Path) -> Result<Option<VaultPolicy>, MusterError> {
        let path = config_dir.join(FILE_NAME);
        let text = match crate::platform::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(MusterError::Operational(format!("{}: {e}", path.display()))),
        };
        let table: toml::Table = text.parse().map_err(|e| MusterError::InvalidConfig {
            message: format!("cannot read recipient policy: {e}"),
            path: Some(path.display().to_string()),
        })?;
        let strings = |value: Option<&toml::Value>| -> Vec<String> {
            value
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        let mut policy = VaultPolicy::default();
        policy
            .revoked
            .extend(strings(table.get("revoked_recipients")));
        let recipient = |value: &toml::Value| {
            value
                .get("recipient")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        };
        policy
            .authorized
            .extend(table.get("recovery").and_then(recipient));
        policy
            .authorized
            .extend(table.get("cloud").and_then(recipient));
        for machine in table
            .get("machines")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|t| t.values())
        {
            policy.authorized.extend(recipient(machine));
        }
        for group in table
            .get("groups")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|t| t.values())
        {
            policy.authorized.extend(strings(
                group.get("readers").and_then(|r| r.get("recipients")),
            ));
        }
        Ok(Some(policy))
    }

    pub(crate) fn registers_builtin_mcp(&self) -> bool {
        self.mcp_server.as_ref().and_then(|config| config.register) == Some(true)
    }

    /// Write `<config_dir>/muster.toml`.
    pub fn save(&self, config_dir: &Path) -> Result<(), MusterError> {
        let path = config_dir.join(FILE_NAME);
        self.validate_explicit_readers(&path.display().to_string())?;
        let text = toml::to_string_pretty(self)
            .map_err(|e| MusterError::Operational(format!("cannot serialize manifest: {e}")))?;
        write_atomic(&path, text.as_bytes())
            .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))
    }

    /// Parse and validate manifest text; `path` is only used in diagnostics.
    pub fn parse(text: &str, path: &str) -> Result<Self, MusterError> {
        let invalid = |message: String| MusterError::InvalidConfig {
            message,
            path: Some(path.to_string()),
        };
        let manifest: Self = toml::from_str(text).map_err(|e| invalid(e.message().to_string()))?;
        if let Some(key) = manifest
            .extensions
            .keys()
            .find(|k| !k.starts_with(EXTENSION_PREFIX))
        {
            return Err(invalid(format!(
                "unknown key `{key}` (extension keys must start with `{EXTENSION_PREFIX}`)"
            )));
        }
        for (id, key) in manifest
            .ai_providers
            .iter()
            .map(|(id, p)| (id, &p.key))
            .chain(
                manifest
                    .profiles
                    .values()
                    .flat_map(|p| p.ai_providers.iter().map(|(id, p)| (id, &p.key))),
            )
        {
            crate::machine::validate_name(id)
                .map_err(|_| invalid(format!("invalid provider id `{id}`")))?;
            if let Some(key) = key {
                crate::secrets::SecretRef::parse(key).map_err(|_| {
                    invalid(format!(
                        "providers.{id}.key must be a valid secret reference"
                    ))
                })?;
            }
        }
        let declared_ai_providers: std::collections::BTreeSet<_> = manifest
            .ai_providers
            .keys()
            .chain(manifest.profiles.values().flat_map(|profile| {
                profile
                    .ai_providers
                    .iter()
                    .filter_map(|(id, provider)| provider.kind.is_some().then_some(id))
            }))
            .collect();
        for profile in manifest.profiles.values() {
            for (id, provider) in &profile.ai_providers {
                if provider.kind.is_none() && !declared_ai_providers.contains(id) {
                    return Err(invalid(format!(
                        "providers.{id}: kind required on first declaration"
                    )));
                }
            }
        }
        // Validate actual layer order, not just the union of profile names. Only
        // a profile provider without `kind` can fail this, so the layers of the
        // whole fleet are built only when there is one.
        if manifest
            .profiles
            .values()
            .flat_map(|p| p.ai_providers.values())
            .any(|provider| provider.kind.is_none())
        {
            let groups = layer::GroupProfiles::new(&manifest);
            for machine in manifest.machines.keys() {
                let layers =
                    layer::global_layers_in(Path::new("."), &manifest, &groups, Some(machine));
                let mut declared = std::collections::BTreeSet::new();
                for layer in layers {
                    for (id, provider) in layer.ai_providers {
                        if provider.kind.is_none() && !declared.contains(&id) {
                            return Err(invalid(format!(
                                "providers.{id}: kind required on first declaration"
                            )));
                        }
                        declared.insert(id);
                    }
                }
            }
        }
        for agents in manifest
            .agents
            .iter()
            .chain(manifest.profiles.values().filter_map(|p| p.agents.as_ref()))
        {
            if let Some(toggles) = &agents.toggles {
                for item in toggles.disable.iter().chain(&toggles.enable) {
                    crate::adapters::config::parse_toggle(item).map_err(invalid)?;
                }
            }
            if let Some(skills) = &agents.skills {
                for remote in &skills.remote {
                    remote.validate_rename().map_err(|e| {
                        invalid(format!("agents.skills.remote `{}`: {e}", remote.name))
                    })?;
                }
                for (name, custom) in &skills.customize {
                    for (key, value) in &custom.frontmatter {
                        crate::adapters::config::validate_frontmatter_key(key)
                            .and_then(|()| {
                                crate::adapters::config::validate_frontmatter_value(key, value)
                            })
                            .map_err(|e| invalid(format!("agents.skills.customize.{name}: {e}")))?;
                    }
                }
            }
            for (agent, entries) in &agents.packages {
                if entries.iter().any(|e| e.trim().is_empty()) {
                    return Err(invalid(format!(
                        "agents.packages.{agent}: package entries must not be empty"
                    )));
                }
            }
            for (agent, values) in &agents.settings {
                if crate::adapters::find(agent).is_none() {
                    return Err(invalid(format!("agents.settings.{agent}: unknown agent")));
                }
                if agent == "claude" {
                    for key in values.keys() {
                        if crate::adapters::config::CLAUDE_RESERVED_SETTINGS.contains(&key.as_str())
                        {
                            return Err(invalid(format!(
                                "agents.settings.claude.{key}: managed by Muster; use its dedicated config"
                            )));
                        }
                    }
                }
                if agent == "codex" {
                    for key in values.keys() {
                        if crate::adapters::config::CODEX_RESERVED_SETTINGS.contains(&key.as_str())
                        {
                            return Err(invalid(format!(
                                "agents.settings.codex.{key}: managed by Muster; use its dedicated config"
                            )));
                        }
                    }
                }
            }
            for (agent, id) in &agents.ai_providers {
                let known = manifest.ai_providers.contains_key(id)
                    || manifest
                        .profiles
                        .values()
                        .any(|p| p.ai_providers.contains_key(id));
                if crate::adapters::find(agent).is_none() || !known {
                    return Err(invalid(format!(
                        "agents.providers.{agent}: unknown agent or provider id `{id}`"
                    )));
                }
            }
        }
        for (reference, policy) in &manifest.secrets {
            if let Some(ttl) = &policy.approval_ttl {
                crate::secret_leases::parse_ttl(ttl)
                    .map_err(|e| invalid(format!("secrets.\"{reference}\".approval_ttl: {e}")))?;
            }
            crate::secrets::SecretRef::parse(reference)
                .map_err(|e| invalid(format!("secrets: {e}")))?;
            if let Some(service) = &policy.service {
                if !crate::secrets::is_name(service) {
                    return Err(invalid(format!(
                        "secrets.\"{reference}\".service: invalid service id `{service}`"
                    )));
                }
            } else if crate::connections::connection_id(reference).is_some() {
                return Err(invalid(format!(
                    "secrets.\"{reference}\": a connection needs `service = \"<provider id>\"`"
                )));
            }
            for entry in policy.allow_list() {
                validate_allow_entry_in(entry, &manifest.remote_agents)
                    .map_err(|e| invalid(format!("secrets.\"{reference}\".allow: {e}")))?;
            }
            // A connection's provider may be one this machine added outside
            // the broker's catalog: it then needs its own `fetch` rule.
            let custom_provider = crate::connections::connection_id(reference).is_some()
                && policy
                    .service
                    .as_deref()
                    .is_some_and(|s| crate::broker::services::find(s).is_none());
            let checked = if custom_provider {
                &SecretPolicy {
                    service: None,
                    ..policy.clone()
                }
            } else {
                policy
            };
            crate::broker::rule::validate_policy(checked)
                .map_err(|e| invalid(format!("secrets.\"{reference}\": {e}")))?;
        }
        let mut seen = std::collections::BTreeSet::new();
        for id in &manifest.remote_agents {
            validate_remote_agent_id(id).map_err(|e| invalid(format!("remote_agents: {e}")))?;
            if !seen.insert(id) {
                return Err(invalid(format!("remote_agents: `{id}` is declared twice")));
            }
        }
        if let Some(cloud) = &manifest.cloud {
            if !is_uuid(&cloud.workspace) {
                return Err(invalid(format!(
                    "cloud.workspace `{}` is not a workspace UUID",
                    cloud.workspace
                )));
            }
            if cloud.recipient.parse::<age::x25519::Recipient>().is_err() {
                return Err(invalid(
                    "cloud.recipient must be an age x25519 recipient (age1...)".to_string(),
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            for group in &cloud.groups {
                // The vault's own rule for group names, so every group the
                // vault holds can be marked.
                crate::vault::validate_segment("group", group)
                    .map_err(|_| invalid(format!("cloud.groups: invalid group name `{group}`")))?;
                if !seen.insert(group) {
                    return Err(invalid(format!("cloud.groups: `{group}` is listed twice")));
                }
            }
        }
        if manifest.required_approvals() == 0 {
            return Err(invalid(
                "`team.required_approvals` must be at least 1".to_string(),
            ));
        }
        manifest.validate_explicit_readers(path)?;
        Ok(manifest)
    }

    fn validate_explicit_readers(&self, path: &str) -> Result<(), MusterError> {
        if self.explicit_readers
            && !self
                .members
                .values()
                .any(|m| m.role == Role::Admin && m.status == MemberStatus::Active)
        {
            return Err(MusterError::InvalidConfig {
                message: "`explicit_readers` requires an explicit active admin in `[members]`"
                    .into(),
                path: Some(path.to_string()),
            });
        }
        Ok(())
    }

    /// Whether Muster Cloud is a declared reader of vault group `group`.
    pub fn cloud_reads(&self, group: &str) -> bool {
        self.cloud
            .as_ref()
            .is_some_and(|c| c.groups.iter().any(|g| g == group))
    }

    /// Distinct admin approvals a sensitive team change needs (default 1).
    pub fn required_approvals(&self) -> u32 {
        self.team.as_ref().map_or(1, |t| t.required_approvals)
    }
}

/// JSON Schema of `muster.toml`, as exported by `muster schema`.
pub fn json_schema() -> Value {
    serde_json::to_value(schemars::schema_for!(Manifest)).expect("schema serializes")
}

/// Write `contents` to `path` atomically: a sibling `<path>.tmp.<pid>` is
/// written, synced to disk and renamed over `path`, so readers never observe a
/// truncated file and a crash leaves the previous version intact.
pub fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", crate::platform::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = crate::platform::fs::File::create(&tmp)?;
        if let Ok(meta) = crate::platform::fs::metadata(path) {
            // Keep the existing file mode (e.g. a private manifest).
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        crate::platform::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = crate::platform::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOUD_WS: &str = "6f1c2a52-8d0e-4b8a-9a43-2f1e8d5c7b10";

    fn cloud_manifest(body: &str) -> Result<Manifest, MusterError> {
        Manifest::parse(&format!("version = 1\n[cloud]\n{body}\n"), "muster.toml")
    }

    #[test]
    fn cloud_reader_parses_and_is_strictly_validated() {
        let recipient = crate::identity::Identity::generate().recipient();
        let m = cloud_manifest(&format!(
            "workspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = [\"work\"]"
        ))
        .unwrap();
        let cloud = m.cloud.as_ref().unwrap();
        assert_eq!(cloud.workspace, CLOUD_WS);
        assert_eq!(cloud.recipient, recipient);
        assert_eq!(cloud.groups, ["work"]);
        assert!(m.cloud_reads("work") && !m.cloud_reads("personal"));
        // Every name the vault accepts for a group, and no group at all
        // (a pinned key after the last group is unmarked).
        for groups in ["[\"work_api\", \"team.prod\"]", "[]"] {
            cloud_manifest(&format!(
                "workspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = {groups}"
            ))
            .unwrap_or_else(|e| panic!("refused {groups}: {e}"));
        }
        // Round-trips through save's serializer.
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(Manifest::parse(&text, "muster.toml").unwrap(), m);

        let bad = [
            format!("workspace = \"not-a-uuid\"\nrecipient = \"{recipient}\"\ngroups = []"),
            format!("workspace = \"{CLOUD_WS}\"\nrecipient = \"age1nope\"\ngroups = []"),
            format!(
                "workspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = [\"a\", \"a\"]"
            ),
            format!("workspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = [\"../x\"]"),
            format!(
                "workspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = []\nextra = 1"
            ),
        ];
        for body in bad {
            assert!(cloud_manifest(&body).is_err(), "accepted: {body}");
        }
    }

    #[test]
    fn explicit_readers_requires_an_active_admin() {
        let legacy = Manifest::parse("version = 1\n", FILE_NAME).unwrap();
        let off = Manifest::parse("version = 1\nexplicit_readers = false\n", FILE_NAME).unwrap();
        assert_eq!(legacy, off);
        assert!(!toml::to_string_pretty(&off)
            .unwrap()
            .contains("explicit_readers"));

        for members in [
            "",
            "[members.owner]\nrole = 'admin'\nstatus = 'pending'\n",
            "[members.owner]\nrole = 'member'\nstatus = 'active'\n",
        ] {
            let err = Manifest::parse(
                &format!("version = 1\nexplicit_readers = true\n{members}"),
                FILE_NAME,
            )
            .unwrap_err();
            assert!(err.to_string().contains("explicit active admin"));
        }
        let on = Manifest::parse(
            "version = 1\nexplicit_readers = true\n[members.owner]\nrole = 'admin'\nstatus = 'active'\n",
            FILE_NAME,
        )
        .unwrap();
        assert!(on.explicit_readers);
        let text = toml::to_string_pretty(&on).unwrap();
        assert_eq!(Manifest::parse(&text, FILE_NAME).unwrap(), on);
        assert!(Manifest::parse(&text.replace("= true", "= 'true'"), FILE_NAME).is_err());
    }

    #[test]
    fn vault_policy_authorizes_the_cloud_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let recipient = crate::identity::Identity::generate().recipient();
        std::fs::write(
            dir.path().join(FILE_NAME),
            format!(
                "version = 1\n[cloud]\nworkspace = \"{CLOUD_WS}\"\nrecipient = \"{recipient}\"\ngroups = [\"work\"]\n"
            ),
        )
        .unwrap();
        let policy = Manifest::vault_policy(dir.path()).unwrap().unwrap();
        assert!(policy.authorized.contains(&recipient));
    }

    #[test]
    fn provider_runtime_helper_round_trips_and_profiles_can_disable_it() {
        let text = "version = 1\n[providers.gateway]\nkind = 'anthropic'\napi_key_helper = true\n[profiles.work.providers.gateway]\napi_key_helper = false\n";
        let manifest = Manifest::parse(text, "muster.toml").unwrap();
        let serialized = toml::to_string(&manifest).unwrap();
        let restored = Manifest::parse(&serialized, "muster.toml").unwrap();
        let mut provider = restored.ai_providers["gateway"].clone();
        assert_eq!(provider.api_key_helper, Some(true));
        restored.profiles["work"].ai_providers["gateway"].merge_into(&mut provider);
        assert_eq!(provider.api_key_helper, Some(false));
        provider.api_key_helper = None;
        assert!(!toml::to_string(&provider)
            .unwrap()
            .contains("api_key_helper"));
    }

    #[test]
    fn accepts_version_and_extension_keys() {
        let m = Manifest::parse("version = 1\nx-team = \"core\"\n", "muster.toml").unwrap();
        assert_eq!(m.version, 1);
        assert!(m.extensions.contains_key("x-team"));
    }

    #[test]
    fn rejects_unknown_keys_as_invalid_config() {
        let err = Manifest::parse("version = 1\nbogus = true\n", "muster.toml").unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn team_required_approvals_defaults_to_one_and_rejects_zero() {
        let m = Manifest::parse("version = 1\n[team]\n", "muster.toml").unwrap();
        assert_eq!(m.required_approvals(), 1);
        let m = Manifest::parse(
            "version = 1\n[team]\nrequired_approvals = 2\n",
            "muster.toml",
        )
        .unwrap();
        assert_eq!(m.required_approvals(), 2);
        let err = Manifest::parse(
            "version = 1\n[team]\nrequired_approvals = 0\n",
            "muster.toml",
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn secret_allow_is_deny_by_default_and_scopes_agent_at_project() {
        let m = Manifest::parse(
            "version = 1\n[secrets.\"env://A\"]\nallow = [\"claude\", \"codex@repo\"]\n[secrets.\"env://B\"]\n",
            "muster.toml",
        )
        .unwrap();
        let a = &m.secrets["env://A"];
        assert!(a.allows("claude", None) && a.allows("claude", Some("other")));
        assert!(!a.allows("codex", None) && !a.allows("codex", Some("other")));
        assert!(a.allows("codex", Some("repo")));
        assert!(!m.secrets["env://B"].allows("claude", None));
        for bad in [
            "version = 1\n[secrets.\"env://A\"]\nallow = [\"nobody\"]\n",
            "version = 1\n[secrets.\"env://A\"]\nallow = [\"claude@\"]\n",
            "version = 1\n[secrets.GLOBAL]\nallow = [\"claude\"]\n",
        ] {
            assert_eq!(
                Manifest::parse(bad, "muster.toml").unwrap_err().exit_code(),
                3,
                "{bad}"
            );
        }
    }

    #[test]
    fn rejects_missing_version() {
        let err = Manifest::parse("", "muster.toml").unwrap_err();
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn machines_round_trip_through_toml() {
        let mut m = Manifest::new();
        m.recovery = Some(Recovery {
            recipient: "age1recovery".into(),
            signing_key: None,
        });
        m.machines.insert(
            "laptop".into(),
            Machine {
                recipient: "age1laptop".into(),
                signing_key: None,
                platform: "linux-x86_64".into(),
                muster_version: "0.1.0".into(),
                agents: vec!["claude".into()],
                host: Some("laptop.local".into()),
                last_sync: None,
                role: Some("workstation".into()),
                profile: None,
                applied_profile: None,
            },
        );
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(Manifest::parse(&text, "muster.toml").unwrap(), m);
    }
}
