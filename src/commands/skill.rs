//! `muster skill`: the skills lifecycle.
//!
//! Own skills are authored in the config repo under `[agents.skills] source`
//! (default `skills/<name>/`); skills from external git repositories
//! (`[[agents.skills.remote]]`) are vendored there too, so `agents apply` and
//! fleet sync treat both alike. `skills.lock` pins each skill's origin,
//! upstream commit and content hash; `<state>/skills-status.json` remembers
//! this machine's last upstream check.
//!
//! Upstream changes are never applied on their own: `check` reports them and
//! `update` applies them on request. A skill removed upstream is kept until
//! someone runs `rm` (delete) or `rm --detach` (keep as an own skill). In team
//! mode only admins add, update or remove skills; members list and check.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};

use crate::context::Context;
use crate::errors::MusterError;
use crate::manifest::{self, Manifest, SkillRemote};
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::skills::lifecycle::{
    self, read_upstream, read_upstream_metadata, CheckFinding, CheckReport, CheckTarget,
    UpdateDiagnostic, UpdatePlan, UpdateSelection, UpstreamSkill,
};
use crate::skills::lock::{self, LockEntry, SkillsLock};
use crate::skills::upstream::{
    relative, Checkout, GitFetcher, SkillStatus, StatusCache, UpstreamFetcher,
};
pub use crate::skills::validate_skill_name;
use crate::skills::{contained, content_hash, parse_frontmatter, read_skill_files, write_skill};
use crate::team;

const DEFAULT_SOURCE: &str = "skills";

const fn param(
    name: &'static str,
    about: &'static str,
    kind: ParamKind,
    required: bool,
    positional: bool,
) -> ParamSpec {
    ParamSpec {
        name,
        about,
        kind,
        required,
        positional,
    }
}

pub const LIST: CommandSpec = CommandSpec {
    name: "skill.list",
    about: "List skills with origin, version and last known upstream status (offline)",
    params: &[],
    mutating: false,
    handler: list,
};

pub const ADD: CommandSpec = CommandSpec {
    name: "skill.add",
    about: "Scaffold an own skill, or subscribe to a git repository (owner/repo, owner/repo@skill, or --url)",
    params: &[
        param(
            "name",
            "Name of a new own skill, or GitHub shorthand (owner/repo or owner/repo@skill)",
            ParamKind::String,
            false,
            true,
        ),
        param(
            "description",
            "Description of a new own skill (SKILL.md frontmatter)",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "url",
            "Git URL or owner/repo shorthand of an external skills repository to subscribe to",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "ref",
            "Branch or tag to follow (default: the remote's default branch)",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "path",
            "Directory of the repository holding one directory per skill",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "include",
            "Only vendor these skills (repeatable or comma-separated)",
            ParamKind::List,
            false,
            false,
        ),
        param(
            "rename",
            "Vendor an upstream skill under another local name, as upstream=local (repeatable or comma-separated)",
            ParamKind::List,
            false,
            false,
        ),
        param(
            "source-name",
            "Id of the source in muster.toml and skills.lock (default: from the URL)",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "list",
            "List available skills in the remote repository without installing anything",
            ParamKind::Bool,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: add,
};

pub const IMPORT: CommandSpec = CommandSpec {
    name: "skill.import",
    about: "Import skills found in an agent's skills folder (subscribes when the upstream repository is known, else as own skills)",
    params: &[
        param(
            "name",
            "Name of the skill folder to import (omit with --all)",
            ParamKind::String,
            false,
            true,
        ),
        param(
            "all",
            "Import every importable unmanaged skill in one run",
            ParamKind::Bool,
            false,
            false,
        ),
        param(
            "adapter",
            "Agent whose skills folder holds it (default: the only one that has it)",
            ParamKind::String,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: import,
};

pub const AUTO_UPDATE: CommandSpec = CommandSpec {
    name: "skill.auto-update",
    about: "Turn unattended updates of subscribed skills during `muster sync` on or off",
    params: &[
        param(
            "state",
            "on or off (true/false also accepted)",
            ParamKind::String,
            false,
            true,
        ),
        param(
            "enabled",
            "Enable or disable auto-update (true or false)",
            ParamKind::String,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: auto_update_cmd,
};

pub const CUSTOMIZE: CommandSpec = CommandSpec {
    name: "skill.customize",
    about: "Customize a skill at render time: append text to its SKILL.md or override frontmatter keys (upstream stays untouched)",
    params: &[
        param("name", "Skill to customize", ParamKind::String, true, true),
        param(
            "append",
            "Markdown appended to SKILL.md after a divider",
            ParamKind::String,
            false,
            false,
        ),
        param(
            "frontmatter",
            "Set a top-level SKILL.md frontmatter key, as key=value (repeatable; true/false and numbers are typed, anything else is text)",
            ParamKind::List,
            false,
            false,
        ),
        param(
            "unset-frontmatter",
            "Drop a frontmatter override by key (repeatable)",
            ParamKind::List,
            false,
            false,
        ),
        param(
            "clear",
            "Remove the customization of this skill",
            ParamKind::Bool,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: customize_cmd,
};

pub const PIN: CommandSpec = CommandSpec {
    name: "skill.pin",
    about: "Approve the current contents of an own skill in skills.lock",
    params: &[param(
        "name",
        "Own skill to pin",
        ParamKind::String,
        true,
        true,
    )],
    mutating: true,
    handler: pin,
};

pub const CHECK: CommandSpec = CommandSpec {
    name: "skill.check",
    about: "Fetch upstream sources and report updates, deprecations and removals",
    params: &[param(
        "name",
        "Only check this skill",
        ParamKind::String,
        false,
        true,
    )],
    mutating: false,
    handler: check,
};

pub const UPDATE: CommandSpec = CommandSpec {
    name: "skill.update",
    about: "Apply upstream changes to subscribed skills (never removes; see `skill rm`)",
    params: &[
        param("name", "Skill to update", ParamKind::String, false, true),
        param(
            "all",
            "Update every subscribed skill",
            ParamKind::Bool,
            false,
            false,
        ),
        param(
            "force",
            "Overwrite local modifications",
            ParamKind::Bool,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: update,
};

pub const RM: CommandSpec = CommandSpec {
    name: "skill.rm",
    about: "Remove a skill, or with --detach keep a subscribed skill as an own skill",
    params: &[
        param("name", "Skill name", ParamKind::String, true, true),
        param(
            "detach",
            "Keep the files as an own skill and stop following its source",
            ParamKind::Bool,
            false,
            false,
        ),
    ],
    mutating: true,
    handler: rm,
};

pub const FILE_GET: CommandSpec = CommandSpec {
    name: "skill.file.get",
    about: "Read a UTF-8 file inside a skill",
    params: &[
        param("name", "Skill name", ParamKind::String, true, true),
        param(
            "path",
            "Relative file path inside the skill",
            ParamKind::String,
            true,
            false,
        ),
    ],
    mutating: false,
    handler: file_get,
};

pub const FILE_SET: CommandSpec = CommandSpec {
    name: "skill.file.set",
    about: "Write a UTF-8 file inside a skill (at most 256 KB)",
    params: &[
        param("name", "Skill name", ParamKind::String, true, true),
        param(
            "path",
            "Relative file path inside the skill",
            ParamKind::String,
            true,
            false,
        ),
        param(
            "content",
            "UTF-8 file content",
            ParamKind::String,
            true,
            false,
        ),
    ],
    mutating: true,
    handler: file_set,
};

pub const FILES_LIST: CommandSpec = CommandSpec {
    name: "skill.files",
    about: "List all files inside a skill with sizes",
    params: &[param("name", "Skill name", ParamKind::String, true, true)],
    mutating: false,
    handler: files_list,
};

pub const FILE_LIST: CommandSpec = CommandSpec {
    name: "skill.file.list",
    about: "List all files inside a skill with sizes",
    params: &[param("name", "Skill name", ParamKind::String, true, true)],
    mutating: false,
    handler: files_list,
};

const MAX_SKILL_FILE_BYTES: usize = 256 * 1024;

fn file_get(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let name = required_name(params)?;
    let rel = params
        .get_string("path")
        .ok_or_else(|| MusterError::Usage("path is required".into()))?;
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let target = contained_skill_file(&dir, &name, rel)?;
    let metadata = crate::platform::fs::symlink_metadata(&target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MusterError::Usage(format!("{rel:?} does not exist in skill '{name}'"))
        } else {
            io_error(&target, e)
        }
    })?;
    if metadata.file_type().is_symlink() {
        return Err(MusterError::Usage(
            "symlinks inside skills are forbidden".into(),
        ));
    }
    if metadata.len() as usize > MAX_SKILL_FILE_BYTES {
        return Err(MusterError::Usage(format!(
            "file exceeds maximum allowed size of {MAX_SKILL_FILE_BYTES} bytes"
        )));
    }
    let content = crate::platform::fs::read_to_string(&target).map_err(|e| io_error(&target, e))?;
    Ok(json!({ "name": name, "path": rel, "content": content, "size": metadata.len() }))
}

fn file_set(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let name = required_name(params)?;
    let rel = params
        .get_string("path")
        .ok_or_else(|| MusterError::Usage("path is required".into()))?;
    let content = params
        .get_string("content")
        .ok_or_else(|| MusterError::Usage("content is required".into()))?;
    if content.len() > MAX_SKILL_FILE_BYTES {
        return Err(MusterError::Usage(format!(
            "content exceeds maximum allowed size of {MAX_SKILL_FILE_BYTES} bytes"
        )));
    }
    ctx.confirm(&format!("Save {rel} in skill '{name}'?"))?;
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let target = contained_skill_file(&dir, &name, rel)?;
    // `symlink_metadata` also sees dangling symlinks, which `exists()` misses.
    if let Ok(meta) = crate::platform::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(MusterError::Usage("cannot overwrite symlinks".into()));
        }
    }
    if !ctx.dry_run {
        if let Some(parent) = target.parent() {
            crate::platform::fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        }
        crate::manifest::write_atomic(&target, content.as_bytes())
            .map_err(|e| io_error(&target, e))?;
        // Own skills follow their edits: re-pin so the next sync applies them.
        // Subscribed skills are left alone; an update would overwrite them.
        let mut lock = SkillsLock::load(&ctx.config_dir)?;
        if lock.get(&name).is_some_and(LockEntry::is_local) {
            let files = read_skill_files(&contained(&dir, &name, None)?)?;
            if let Some(entry) = lock.skills.iter_mut().find(|e| e.name == name) {
                entry.content_hash = content_hash(&files);
                entry.version = files
                    .get("SKILL.md")
                    .and_then(|text| parse_frontmatter(text))
                    .and_then(|m| m.version);
                entry.updated_at = now();
            }
            lock.save(&ctx.config_dir)?;
        } else if lock.get(&name).is_some() {
            ctx.diag(
                Diagnostic::new(
                    Severity::Info,
                    "subscribed_skill_modified",
                    format!(
                        "skill '{name}' is subscribed; direct edits mark it as modified and block \
                         upstream updates. To keep your changes without losing them on update, \
                         detach it as an own skill (`muster skill rm {name} --detach --yes`) or \
                         move additions to `muster skill customize {name} --append <text>` \
                         (then run `muster sync`)"
                    ),
                )
                .with_suggestion(format!(
                    "muster skill rm {name} --detach --yes  # or: muster skill customize {name} --append <text>"
                )),
            );
        }
        commit(
            ctx,
            actor.as_ref(),
            &format!("feat(skills): edit {name}/{rel}"),
        )?;
    }
    Ok(json!({ "name": name, "path": rel, "saved": !ctx.dry_run, "size": content.len() }))
}

fn files_list(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let name = required_name(params)?;
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let skill_dir = contained(&dir, &name, None)?;
    if !crate::platform::is_dir(&skill_dir) {
        return Err(MusterError::Usage(format!(
            "skill '{name}' does not exist on disk"
        )));
    }
    let files = read_skill_files(&skill_dir)?;
    let list: Vec<Value> = files
        .into_iter()
        .map(|(path, content)| json!({ "path": path, "size": content.len() }))
        .collect();
    Ok(json!({ "name": name, "files": list }))
}

pub fn contained_skill_file(
    skills_dir: &Path,
    name: &str,
    rel: &str,
) -> Result<PathBuf, MusterError> {
    let escape = || MusterError::Usage("path escapes the skill directory".into());
    let skill_dir = contained(skills_dir, name, None).map_err(|_| escape())?;
    let target = contained(skills_dir, name, Some(rel)).map_err(|_| escape())?;

    let canonical_root = match crate::platform::canonicalize(&skills_dir) {
        Ok(p) => p,
        // Nothing exists yet, so nothing can be redirected.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(target),
        Err(e) => return Err(io_error(skills_dir, e)),
    };
    // The skill directory itself must be a real directory inside the skills root.
    match crate::platform::fs::symlink_metadata(&skill_dir) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(escape()),
        Ok(_) => {
            let canonical_dir = skill_dir
                .canonicalize()
                .map_err(|e| io_error(&skill_dir, e))?;
            if !canonical_dir.starts_with(canonical_root.join(name)) {
                return Err(escape());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(target),
        Err(e) => return Err(io_error(&skill_dir, e)),
    }
    // Walk every component below the skill directory: none may be a symlink.
    let mut current = skill_dir;
    for component in Path::new(rel).components() {
        current.push(component);
        match crate::platform::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(escape()),
            Ok(_) => {}
            // The rest does not exist yet, so it cannot be a symlink.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return Err(escape()),
        }
    }
    Ok(target)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn required_name(params: &Params) -> Result<String, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("skill name is required".into()))?;
    validate_skill_name(name)
}

/// The skills directory of the config repo and its manifest-relative path.
fn skills_dir(ctx: &Context, manifest: &Manifest) -> Result<(PathBuf, String), MusterError> {
    let source = manifest
        .agents
        .as_ref()
        .and_then(|a| a.skills.as_ref())
        .map_or(DEFAULT_SOURCE, |s| s.source.as_str())
        .to_string();
    let rel =
        relative(&source, "agents.skills.source").map_err(|_| MusterError::InvalidConfig {
            message: format!(
                "skills source `{source}` must be a path inside the config repository"
            ),
            path: Some(format!("{}: agents.skills.source", manifest::FILE_NAME)),
        })?;
    Ok((ctx.config_dir.join(rel), source))
}

use crate::skills::lifecycle::remotes;

/// Team mode: skill changes are admin changes. Single-person mode: no actor.
fn admin(ctx: &Context, manifest: &Manifest) -> Result<Option<team::Actor>, MusterError> {
    if manifest.members.is_empty() {
        return Ok(None);
    }
    let actor = team::actor(manifest, &ctx.state_dir)?;
    if !actor.admin {
        return Err(MusterError::Security(format!(
            "only team admins can add, update or remove skills ('{}' is not an admin)",
            actor.member
        )));
    }
    Ok(Some(actor))
}

fn commit(
    ctx: &mut Context,
    actor: Option<&team::Actor>,
    summary: &str,
) -> Result<(), MusterError> {
    match actor {
        Some(actor) => team::commit(ctx, actor, summary),
        None => crate::trust::commit(ctx, summary).map(|_| ()),
    }
}

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn io_error(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

fn diag_for(ctx: &mut Context, name: &str, status: SkillStatus, reason: Option<&str>) {
    let diagnostic = match status {
        SkillStatus::UpdateAvailable => Diagnostic::new(
            Severity::Info,
            "skill_update_available",
            format!("a new upstream version of skill '{name}' is available"),
        )
        .with_suggestion(format!("muster skill update {name}")),
        SkillStatus::Deprecated => Diagnostic::new(
            Severity::Warning,
            "skill_deprecated",
            match reason.filter(|r| !r.is_empty()) {
                Some(reason) => format!("skill '{name}' is deprecated upstream: {reason}"),
                None => format!("skill '{name}' is deprecated upstream"),
            },
        )
        .with_suggestion(format!(
            "keep it, or remove it with `muster skill rm {name} --yes`"
        )),
        SkillStatus::UpstreamRemoved => Diagnostic::new(
            Severity::Warning,
            "skill_upstream_removed",
            format!("skill '{name}' was removed from its upstream source"),
        )
        .with_suggestion(format!(
            "keep it as an own skill with `muster skill rm {name} --detach --yes`, or delete it with `muster skill rm {name} --yes`"
        )),
        _ => return,
    };
    ctx.diag(diagnostic);
}

// ---------------------------------------------------------------------------
// muster.toml edits (toml_edit keeps the user's formatting and comments)
// ---------------------------------------------------------------------------

fn edit_manifest(
    ctx: &Context,
    edit: impl FnOnce(&mut Table) -> Result<(), MusterError>,
) -> Result<(), MusterError> {
    let path = ctx.config_dir.join(manifest::FILE_NAME);
    let text = crate::platform::fs::read_to_string(&path).map_err(|e| io_error(&path, e))?;
    let invalid = |message: String| MusterError::InvalidConfig {
        message,
        path: Some(path.display().to_string()),
    };
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(format!("{e}")))?;
    if !doc.contains_key("agents") {
        let mut agents = Table::new();
        agents.set_implicit(true);
        doc.insert("agents", Item::Table(agents));
    }
    let agents = doc["agents"]
        .as_table_mut()
        .ok_or_else(|| invalid("`agents` is not a table".into()))?;
    if !agents.contains_key("skills") {
        let mut skills = Table::new();
        skills.insert("source", toml_edit::value(DEFAULT_SOURCE));
        agents.insert("skills", Item::Table(skills));
    }
    let skills = agents["skills"]
        .as_table_mut()
        .ok_or_else(|| invalid("`agents.skills` is not a table".into()))?;
    edit(skills)?;
    let out = doc.to_string();
    Manifest::parse(&out, &path.display().to_string())?;
    crate::platform::fs::write(&path, out).map_err(|e| io_error(&path, e))
}

fn add_remote_entry(skills: &mut Table, remote: &SkillRemote) -> Result<(), MusterError> {
    if !skills.contains_key("remote") {
        skills.insert("remote", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let list =
        skills["remote"]
            .as_array_of_tables_mut()
            .ok_or_else(|| MusterError::InvalidConfig {
                message: "`agents.skills.remote` must be an array of tables".into(),
                path: Some(manifest::FILE_NAME.into()),
            })?;
    let mut table = Table::new();
    table.insert("name", toml_edit::value(remote.name.clone()));
    table.insert("url", toml_edit::value(remote.url.clone()));
    if let Some(r) = &remote.git_ref {
        table.insert("ref", toml_edit::value(r.clone()));
    }
    if let Some(p) = &remote.path {
        table.insert("path", toml_edit::value(p.clone()));
    }
    if !remote.include.is_empty() {
        let mut include = Array::new();
        for name in &remote.include {
            include.push(name.clone());
        }
        table.insert("include", toml_edit::value(include));
    }
    if !remote.rename.is_empty() {
        let mut rename = toml_edit::InlineTable::new();
        for (from, to) in &remote.rename {
            rename.insert(from, to.as_str().into());
        }
        table.insert("rename", toml_edit::value(rename));
    }
    list.push(table);
    Ok(())
}

/// Stop following upstream skill `skill` from source `origin`: drop it from
/// `include` and `rename`, or add it to `exclude` when the source is followed
/// as a whole, so an update does not bring it back. `remaining` are the
/// upstream names still locked from that source; with none, the whole source
/// is dropped.
fn forget_remote_skill(skills: &mut Table, origin: &str, skill: &str, remaining: &[String]) {
    let Some(list) = skills
        .get_mut("remote")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return;
    };
    let is_origin = |t: &Table| t.get("name").and_then(Item::as_str) == Some(origin);
    if remaining.is_empty() {
        list.retain(|t| !is_origin(t));
    } else if let Some(table) = list.iter_mut().find(|t| is_origin(t)) {
        match table.get_mut("include").and_then(Item::as_array_mut) {
            Some(include) if !include.is_empty() => {
                include.retain(|v| v.as_str() != Some(skill));
                if include.is_empty() {
                    // An empty `include` would mean every skill of the source.
                    include.extend(remaining.iter().map(String::as_str));
                }
                include.fmt();
            }
            _ => {
                let exclude = table
                    .entry("exclude")
                    .or_insert(toml_edit::value(Array::new()));
                if let Some(exclude) = exclude.as_array_mut() {
                    if !exclude.iter().any(|v| v.as_str() == Some(skill)) {
                        exclude.push(skill);
                    }
                    exclude.fmt();
                }
            }
        }
        let rename_empty = match table.get_mut("rename") {
            Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
                t.remove(skill);
                t.is_empty()
            }
            Some(Item::Table(t)) => {
                t.remove(skill);
                t.is_empty()
            }
            _ => false,
        };
        if rename_empty {
            table.remove("rename");
        }
    }
    if list.is_empty() {
        skills.remove("remote");
    }
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

fn skill_view(
    name: &str,
    entry: Option<&LockEntry>,
    disk: Option<&BTreeMap<String, String>>,
    cache: &StatusCache,
    disabled: bool,
    customized: bool,
) -> Value {
    let is_local = entry.is_none_or(LockEntry::is_local);
    let cached = cache.skills.get(name);
    let status = if is_local {
        SkillStatus::Local
    } else {
        cached.map_or(SkillStatus::Unknown, |c| c.status)
    };
    let modified = match (entry, disk) {
        (Some(e), Some(files)) => content_hash(files) != e.content_hash,
        _ => false,
    };
    let version = entry.and_then(|e| e.version.clone()).or_else(|| {
        disk.and_then(|f| f.get("SKILL.md"))
            .and_then(|md| parse_frontmatter(md))
            .and_then(|m| m.version)
    });
    json!({
        "name": name,
        "origin": entry.map_or(lock::LOCAL, |e| e.origin.as_str()),
        "upstream": entry.and_then(|e| e.upstream.clone()),
        "version": version,
        "commit": entry.and_then(|e| e.commit.clone()),
        "updated_at": entry.map(|e| e.updated_at.clone()),
        "status": status.as_str(),
        "reason": if is_local { None } else { cached.and_then(|c| c.reason.clone()) },
        "checked_at": if is_local { None } else { cached.map(|c| c.checked_at.clone()) },
        "modified": modified,
        "locked": entry.is_some(),
        "missing": disk.is_none(),
        "needs_attention": status.needs_attention(),
        "enabled": !disabled,
        "customized": customized,
    })
}

/// Names of the skill directories present in the skills source (non-hidden
/// directories). Opens none of their files.
fn disk_skill_names(dir: &Path) -> Result<BTreeSet<String>, MusterError> {
    let mut out = BTreeSet::new();
    let entries = match crate::platform::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(io_error(dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| io_error(dir, e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if crate::skills::is_ignored_skill_name(&name, true)
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        out.insert(name);
    }
    Ok(out)
}

/// The `SKILL.md` entry of [`read_skill_files`], without reading the rest of
/// the skill: only a regular file counts, not a symlink.
fn read_skill_md(skill_dir: &Path) -> Result<BTreeMap<String, String>, MusterError> {
    let path = skill_dir.join("SKILL.md");
    match crate::platform::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let text =
                crate::platform::fs::read_to_string(&path).map_err(|e| io_error(&path, e))?;
            Ok(BTreeMap::from([("SKILL.md".to_string(), text)]))
        }
        Ok(_) => Ok(BTreeMap::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(io_error(&path, e)),
    }
}

fn list(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let result = listing(ctx)?;
    Ok(super::text::human(ctx, result, super::text::skill_list))
}

/// The `skill list` JSON result, whatever the output format (`effective`
/// reads it too).
pub fn listing(ctx: &mut Context) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let (dir, source) = skills_dir(ctx, &manifest)?;
    let lock = SkillsLock::load(&ctx.config_dir)?;
    let cache = StatusCache::load(&ctx.state_dir);
    // Only a pinned skill needs all its files, to compare its content hash.
    let mut disk = BTreeMap::new();
    for name in disk_skill_names(&dir)? {
        let path = dir.join(&name);
        let files = if lock.get(&name).is_some() {
            read_skill_files(&path)?
        } else {
            read_skill_md(&path)?
        };
        disk.insert(name, files);
    }
    let layers = crate::engine::layer::global_layers(
        &ctx.config_dir,
        &manifest,
        crate::machine::load_name(&ctx.state_dir).as_deref(),
    );
    let merged = crate::engine::layer::merge(&layers);
    let names: BTreeSet<&String> = disk
        .keys()
        .chain(lock.skills.iter().map(|e| &e.name))
        .collect();
    let skills: Vec<Value> = names
        .iter()
        .map(|&name| {
            let disabled = merged.disabled("skill", name, "").is_some();
            let customized =
                crate::skills::is_customized(name, &merged.overlay_roots, &merged.customize);
            skill_view(
                name,
                lock.get(name),
                disk.get(name),
                &cache,
                disabled,
                customized,
            )
        })
        .collect();
    let attention = skills
        .iter()
        .filter(|s| s["needs_attention"] == true)
        .count();
    let sources: Vec<Value> = remotes(&manifest)
        .iter()
        .map(|r| json!({ "name": r.name, "url": r.url, "ref": r.git_ref, "path": r.path, "include": r.include, "rename": r.rename }))
        .collect();
    let managed: BTreeSet<&str> = names.iter().map(|n| n.as_str()).collect();
    let provenance = read_provenance(ctx);
    let unmanaged = unmanaged_skills(ctx, &merged.agents, &managed, &provenance);
    let auto_update = merged.agents.skills.as_ref().is_some_and(|s| s.auto_update);
    let result = json!({
        "auto_update": auto_update,
        "source": source,
        "skills": skills,
        "unmanaged": unmanaged,
        "sources": sources,
        "attention": attention,
        "checked_at": cache.checked_at,
    });
    Ok(result)
}

// ---------------------------------------------------------------------------
// add
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteTarget {
    url: String,
    inline_skill: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AddTarget {
    Local,
    Remote(RemoteTarget),
}

fn is_valid_github_ident(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with('-')
        && segment != "."
        && segment != ".."
        && !segment.contains("..")
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Parse `owner/repo` or `owner/repo@skill` into a GitHub HTTPS git URL and
/// optional inline skill selection. Rejects leading `-`, `..`, whitespace,
/// schemes, extra path segments, and invalid skill names.
fn parse_github_shorthand(raw: &str) -> Result<RemoteTarget, MusterError> {
    let invalid = |why: &str| {
        MusterError::Usage(format!(
            "invalid GitHub shorthand '{raw}': {why} (expected owner/repo or owner/repo@skill; use --url for full git URLs)"
        ))
    };
    if raw.is_empty() {
        return Err(invalid("value is empty"));
    }
    if raw.starts_with('-') {
        return Err(invalid("must not start with '-'"));
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must not contain whitespace or control characters"));
    }
    if raw.contains(':') {
        return Err(invalid("schemes and SSH URLs are not shorthand"));
    }
    let (repo_part, inline_skill) = match raw.split_once('@') {
        Some((left, skill)) => {
            let valid = validate_skill_name(skill).map_err(|_| {
                invalid(&format!(
                    "invalid skill name '{skill}' after '@' (use lowercase letters, digits and '-')"
                ))
            })?;
            (left, Some(valid))
        }
        None => (raw, None),
    };
    let mut parts = repo_part.split('/');
    let (Some(owner), Some(raw_repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid("must have exactly two segments owner/repo"));
    };
    let repo = raw_repo
        .strip_suffix(".git")
        .filter(|r| !r.is_empty())
        .unwrap_or(raw_repo);
    if !is_valid_github_ident(owner) || !is_valid_github_ident(repo) {
        return Err(invalid(
            "owner and repo must use letters, digits, '.', '_' or '-' without '..' or leading '-'",
        ));
    }
    Ok(RemoteTarget {
        url: format!("https://github.com/{owner}/{repo}.git"),
        inline_skill,
    })
}

/// Normalize `--url`: keep full git URLs (`https://`, `http://`, `ssh://`,
/// `file://`, `git@host:owner/repo`) and absolute local paths untouched, and
/// expand `owner/repo[@skill]` shorthand.
fn resolve_url_param(raw: &str) -> Result<RemoteTarget, MusterError> {
    if raw.is_empty() {
        return Err(MusterError::Usage("url must not be empty".into()));
    }
    if raw.starts_with('-') {
        return Err(MusterError::Usage(format!(
            "invalid url '{raw}': must not start with '-'"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(MusterError::Usage(
            "url must not contain control characters".into(),
        ));
    }
    if raw.contains("://") || raw.contains(':') || raw.starts_with('/') {
        return Ok(RemoteTarget {
            url: raw.to_string(),
            inline_skill: None,
        });
    }
    parse_github_shorthand(raw)
}

fn resolve_add_target(params: &Params) -> Result<AddTarget, MusterError> {
    match (params.get_string("name"), params.get_string("url")) {
        (Some(_), Some(_)) => Err(MusterError::Usage(
            "pass either a skill name/shorthand or --url, not both; \
             use --include to pick skills of the source"
                .into(),
        )),
        (None, Some(url)) => Ok(AddTarget::Remote(resolve_url_param(url)?)),
        (Some(pos), None) => {
            if pos.contains('/') || pos.contains('@') {
                Ok(AddTarget::Remote(parse_github_shorthand(pos)?))
            } else {
                Ok(AddTarget::Local)
            }
        }
        (None, None) => Err(MusterError::Usage(
            "pass a skill name, owner/repo shorthand, or --url to subscribe to a repository".into(),
        )),
    }
}

struct PreviewTempDir(PathBuf);

impl PreviewTempDir {
    fn new() -> Result<Self, MusterError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = crate::platform::process::id();
        for _ in 0..32 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = crate::platform::time::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = base.join(format!("muster-skill-preview-{pid}-{nanos}-{seq}"));
            let mut builder = crate::platform::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(MusterError::Operational(format!(
                        "cannot create preview dir {}: {e}",
                        dir.display()
                    )));
                }
            }
        }
        Err(MusterError::Operational(
            "cannot create unique temporary preview directory".into(),
        ))
    }
}

impl Drop for PreviewTempDir {
    fn drop(&mut self) {
        let _ = crate::platform::fs::remove_dir_all(&self.0);
    }
}

fn add(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    if params.get_bool("list") {
        // Preview uses an isolated temporary checkout so it never mutates or
        // races with the shared skill-sources cache used by installs/updates.
        let tmp = PreviewTempDir::new()?;
        let fetcher = GitFetcher {
            cache_dir: tmp.0.clone(),
        };
        return add_with(ctx, params, &fetcher);
    }
    let fetcher = GitFetcher::from_env()?;
    add_with(ctx, params, &fetcher)
}

fn add_with(
    ctx: &mut Context,
    params: &Params,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Value, MusterError> {
    let list_only = params.get_bool("list");
    let target = resolve_add_target(params)?;
    match (target, list_only) {
        (AddTarget::Local, true) => Err(MusterError::Usage(
            "--list only works with a remote repository (pass owner/repo or --url)".into(),
        )),
        (AddTarget::Remote(remote_target), true) => {
            list_remote(ctx, params, &remote_target, fetcher)
        }
        (AddTarget::Local, false) => {
            let manifest = Manifest::load(&ctx.config_dir)?;
            let actor = admin(ctx, &manifest)?;
            add_local(ctx, params, &manifest, actor.as_ref())
        }
        (AddTarget::Remote(remote_target), false) => {
            let manifest = Manifest::load(&ctx.config_dir)?;
            let actor = admin(ctx, &manifest)?;
            add_remote(
                ctx,
                params,
                &manifest,
                actor.as_ref(),
                &remote_target,
                fetcher,
            )
        }
    }
}

fn pin(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let name = required_name(params)?;
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    if lock.get(&name).is_some_and(|entry| !entry.is_local()) {
        return Err(MusterError::Usage(format!(
            "skill '{name}' is subscribed; to keep local edits as an own skill run \
             `muster skill rm {name} --detach --yes` (then `muster skill pin {name}`), \
             or use `muster skill customize {name} --append <text>` (then `muster sync`), \
             or use `muster skill update {name}` to pull upstream"
        )));
    }
    let entry = own_skill_pin(&dir, &name)?;
    let result = json!({"name": name, "origin": lock::LOCAL, "content_hash": entry.content_hash});
    if !ctx.dry_run {
        lock.upsert(entry);
        lock.save(&ctx.config_dir)?;
        edit_manifest(ctx, |_| Ok(()))?;
        commit(
            ctx,
            actor.as_ref(),
            &format!("feat(skills): pin skill {name}"),
        )?;
    }
    Ok(result)
}

/// The pin of own skill `name` as its files are now, after checking it is a
/// valid skill.
fn own_skill_pin(dir: &std::path::Path, name: &str) -> Result<LockEntry, MusterError> {
    let files = read_skill_files(&dir.join(name))?;
    let skill_md = files
        .get("SKILL.md")
        .ok_or_else(|| MusterError::Usage(format!("skill '{name}' has no SKILL.md")))?;
    let metadata = parse_frontmatter(skill_md).ok_or_else(|| {
        MusterError::Usage(format!(
            "invalid skill '{name}': missing name or description"
        ))
    })?;
    if metadata.name.as_deref() != Some(name) || metadata.description.is_none() {
        return Err(MusterError::Usage(format!(
            "invalid skill '{name}': SKILL.md needs a matching name and description"
        )));
    }
    Ok(LockEntry {
        name: name.to_owned(),
        origin: lock::LOCAL.into(),
        commit: None,
        upstream: None,
        content_hash: content_hash(&files),
        version: metadata.version,
        updated_at: now(),
    })
}

/// Own skills edited on this machine and not yet published are pinned as
/// they are, as `muster skill pin` would: an edit made here (by hand, by an
/// agent, committed with plain git) takes effect on the next sync instead
/// of being skipped. An edit that arrived from the remote without its pin
/// is left for review. Returns the skills pinned.
pub(crate) fn pin_local_edits(ctx: &mut Context) -> Result<Vec<String>, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let Ok(actor) = admin(ctx, &manifest) else {
        return Ok(Vec::new());
    };
    let (dir, source) = skills_dir(ctx, &manifest)?;
    if source.trim_end_matches('/') == DEFAULT_SOURCE
        && crate::engine::stat_cache::is_skills_clean(ctx)
    {
        return Ok(Vec::new());
    }
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    let local_pins: Vec<(String, String)> = lock
        .skills
        .iter()
        .filter(|entry| entry.is_local())
        .map(|entry| (entry.name.clone(), entry.content_hash.clone()))
        .collect();
    if local_pins.is_empty() {
        return Ok(Vec::new());
    }
    let check_mismatched = |(name, expected_hash): &(String, String)| -> Option<String> {
        let files = read_skill_files(&dir.join(name)).ok()?;
        if files.is_empty() || content_hash(&files) == *expected_hash {
            return None;
        }
        Some(name.clone())
    };
    #[cfg(feature = "native")]
    let mismatched: Vec<String> = {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(1)
            .min(local_pins.len());
        if workers <= 1 || local_pins.len() < 8 {
            local_pins.iter().filter_map(check_mismatched).collect()
        } else {
            let chunk_size = local_pins.len().div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = local_pins
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let check_mismatched = &check_mismatched;
                        s.spawn(move || {
                            chunk
                                .iter()
                                .filter_map(check_mismatched)
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("skill pin check worker panicked"))
                    .collect()
            })
        }
    };
    #[cfg(not(feature = "native"))]
    let mismatched: Vec<String> = local_pins.iter().filter_map(check_mismatched).collect();

    let mut pinned = Vec::new();
    for name in mismatched {
        let rel = format!("{}/{name}", source.trim_end_matches('/'));
        if crate::git::differs_from_upstream(&ctx.config_dir, &rel)? != Some(true) {
            continue;
        }
        let Ok(entry) = own_skill_pin(&dir, &name) else {
            continue;
        };
        lock.upsert(entry);
        pinned.push(name);
    }
    if pinned.is_empty() {
        return Ok(pinned);
    }
    lock.save(&ctx.config_dir)?;
    edit_manifest(ctx, |_| Ok(()))?;
    commit(
        ctx,
        actor.as_ref(),
        &format!(
            "feat(skills): pin own skill edits made on this machine: {}",
            pinned.join(", ")
        ),
    )?;
    Ok(pinned)
}

fn add_local(
    ctx: &mut Context,
    params: &Params,
    manifest: &Manifest,
    actor: Option<&team::Actor>,
) -> Result<Value, MusterError> {
    let name = required_name(params).map_err(|e| match params.get_string("name") {
        None => {
            MusterError::Usage("pass a skill name, or --url to subscribe to a repository".into())
        }
        Some(_) => e,
    })?;
    let (dir, source) = skills_dir(ctx, manifest)?;
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    let skill_dir = dir.join(&name);
    if crate::platform::exists(&skill_dir) || lock.get(&name).is_some() {
        return Err(MusterError::Usage(format!("skill '{name}' already exists")));
    }
    let description = params
        .get_string("description")
        .map(|d| d.replace(['\n', '\r'], " "))
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| format!("Describe when to use the {name} skill"));
    let skill_md = format!(
        "---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nInstructions for the agent.\n"
    );
    let files = BTreeMap::from([("SKILL.md".to_string(), skill_md)]);
    let entry = LockEntry {
        name: name.clone(),
        origin: lock::LOCAL.into(),
        commit: None,
        upstream: None,
        content_hash: content_hash(&files),
        version: None,
        updated_at: now(),
    };
    let result = json!({
        "name": name,
        "origin": lock::LOCAL,
        "path": format!("{source}/{name}/SKILL.md"),
    });
    if ctx.dry_run {
        return Ok(result);
    }
    write_skill(&dir, &name, &files)?;
    lock.upsert(entry);
    lock.save(&ctx.config_dir)?;
    edit_manifest(ctx, |_| Ok(()))?;
    commit(ctx, actor, &format!("feat(skills): add skill {name}"))?;
    Ok(result)
}

// ---------------------------------------------------------------------------
// import: skills installed directly in agent folders
// ---------------------------------------------------------------------------

/// A skill folder found in an enabled agent's user-scope skills directory.
struct OnDisk {
    adapter: &'static str,
    /// Canonical directory holding the skill's files.
    dir: PathBuf,
}

/// Skill folders (symlinks to folders included) in the enabled agents' user
/// skills directories that Muster neither manages nor ships built in, by name.
/// Paths never leave this module: callers choose an adapter id, not a path.
fn find_on_disk(
    config_dir: &Path,
    agents: &crate::manifest::AgentsConfig,
    managed: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Vec<OnDisk>>, MusterError> {
    let enabled = crate::engine::enabled_adapters(Some(agents))?;
    find_in(config_dir, &enabled, managed)
}

/// Unmanaged skill folders in the skills folders of `enabled`.
fn find_in(
    config_dir: &Path,
    enabled: &[&'static crate::adapters::Adapter],
    managed: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Vec<OnDisk>>, MusterError> {
    let roots = crate::engine::Roots::from_env()?;
    let dirs = crate::commands::effective::skill_roots(config_dir, enabled, &roots, None)?;
    let mut found: BTreeMap<String, Vec<OnDisk>> = BTreeMap::new();
    for (adapter, root) in dirs {
        let Ok(entries) = crate::platform::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if crate::skills::is_ignored_skill_name(&name, true)
                || crate::skills::builtin::is_builtin(&name)
                || managed.contains(name.as_str())
                || !lock::is_valid_name(&name)
            {
                continue;
            }
            // Follows a symlink; only one that lands on a directory counts.
            let Ok(dir) = crate::platform::canonicalize(&entry.path()) else {
                continue;
            };
            if crate::platform::is_dir(&dir) {
                found.entry(name).or_default().push(OnDisk { adapter, dir });
            }
        }
    }
    Ok(found)
}

/// Why a skill's files cannot be imported, or `None` when they can.
fn import_problem(name: &str, files: &BTreeMap<String, String>) -> Option<String> {
    let Some(skill_md) = files.get("SKILL.md") else {
        return Some("missing SKILL.md".into());
    };
    let metadata = parse_frontmatter(skill_md);
    match metadata {
        Some(m) if m.description.is_some() && m.name.as_deref() == Some(name) => None,
        Some(m) if m.name.is_some() && m.description.is_some() => Some(format!(
            "SKILL.md name `{}` does not match the folder name `{name}`",
            m.name.unwrap_or_default()
        )),
        _ => Some("SKILL.md needs frontmatter with a name and a description".into()),
    }
}

/// Best-effort skill counts for `GET /api/onboarding`: whether any managed
/// skill exists in the config repo and how many unmanaged skills exist on disk.
pub(crate) fn onboarding_skill_stats(
    config_dir: &Path,
    state_dir: &Path,
    manifest: &Manifest,
) -> (bool, usize) {
    let source = manifest
        .agents
        .as_ref()
        .and_then(|a| a.skills.as_ref())
        .map(|s| s.source.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SOURCE);
    let dir = relative(source, "agents.skills.source")
        .map(|rel| config_dir.join(rel))
        .unwrap_or_else(|_| config_dir.join(DEFAULT_SOURCE));
    let lock = SkillsLock::load(config_dir).unwrap_or_default();
    let names: BTreeSet<String> = disk_skill_names(&dir)
        .unwrap_or_default()
        .into_iter()
        .chain(lock.skills.into_iter().map(|e| e.name))
        .collect();
    let has_managed = !names.is_empty();
    let managed: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let layers = crate::engine::layer::global_layers(
        config_dir,
        manifest,
        crate::machine::load_name(state_dir).as_deref(),
    );
    let merged = crate::engine::layer::merge(&layers);
    let unmanaged_count = find_on_disk(config_dir, &merged.agents, &managed)
        .map(|found| found.len())
        .unwrap_or(0);
    (has_managed, unmanaged_count)
}

/// Unmanaged skills for the dashboard: one entry per name, listing every
/// agent that has it. Best effort: an unreadable HOME just yields none.
fn unmanaged_skills(
    ctx: &Context,
    agents: &crate::manifest::AgentsConfig,
    managed: &BTreeSet<&str>,
    provenance: &BTreeMap<String, Provenance>,
) -> Vec<Value> {
    let Ok(found) = find_on_disk(&ctx.config_dir, agents, managed) else {
        return Vec::new();
    };
    found
        .into_iter()
        .map(|(name, places)| {
            let checked: Vec<_> = places
                .iter()
                .map(|place| {
                    let md = place.dir.join("SKILL.md");
                    let files = crate::platform::fs::read_to_string(&md)
                        .ok()
                        .filter(|_| md.is_file())
                        .map(|text| BTreeMap::from([("SKILL.md".to_string(), text)]))
                        .unwrap_or_default();
                    let problem = import_problem(&name, &files);
                    let description = files
                        .get("SKILL.md")
                        .and_then(|text| parse_frontmatter(text))
                        .and_then(|m| m.description);
                    (place.adapter, problem, description)
                })
                .collect();
            let best = checked
                .iter()
                .find(|(_, problem, _)| problem.is_none())
                .or(checked.first());
            json!({
                "name": name,
                "adapters": checked.iter().map(|c| c.0).collect::<Vec<_>>(),
                "adapter": best.map(|c| c.0),
                "valid": best.is_some_and(|c| c.1.is_none()),
                "problem": best.and_then(|c| c.1.clone()),
                "description": best.and_then(|c| c.2.clone()),
                "source": provenance.get(&name).map(Provenance::view),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// provenance: `npx skills` lock (`~/.agents/.skill-lock.json`)
// ---------------------------------------------------------------------------

/// Where an on-disk skill was installed from, according to the `npx skills`
/// CLI's lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Provenance {
    /// Human label, e.g. `mattpocock/skills`.
    label: String,
    url: String,
    /// Directory of the repository that holds one directory per skill.
    path: Option<String>,
}

impl Provenance {
    fn view(&self) -> Value {
        json!({ "name": self.label, "url": self.url, "path": self.path })
    }
}

fn provenance_from_entry(name: &str, entry: &Value) -> Option<Provenance> {
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let url = text("sourceUrl")?;
    let skill_path = text("skillPath")?.trim_matches('/');
    let skill_dir = skill_path
        .strip_suffix("SKILL.md")
        .map_or(skill_path, |d| d.trim_end_matches('/'));
    let (parent, last) = match skill_dir.rsplit_once('/') {
        Some((parent, last)) => (Some(parent), last),
        None => (None, skill_dir),
    };
    if last != name {
        return None;
    }
    if let Some(parent) = parent {
        relative(parent, "path").ok()?;
    }
    let label = text("source")
        .map(str::to_owned)
        .unwrap_or_else(|| source_name_from_url(url));
    Some(Provenance {
        label,
        url: url.to_string(),
        path: parent.map(str::to_owned),
    })
}

/// Provenance by skill name from `~/.agents/.skill-lock.json`. A missing file
/// means no provenance; an unreadable one is reported and ignored.
fn read_provenance(ctx: &mut Context) -> BTreeMap<String, Provenance> {
    let Ok(roots) = crate::engine::Roots::from_env() else {
        return BTreeMap::new();
    };
    let path = roots
        .base(crate::adapters::Base::Home)
        .join(".agents/.skill-lock.json");
    let text = match crate::platform::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(e) => {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_lock_unreadable",
                format!(
                    "cannot read {}: {e}; skills are treated as own",
                    path.display()
                ),
            ));
            return BTreeMap::new();
        }
    };
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_lock_unreadable",
                format!(
                    "cannot parse {}: {e}; skills are treated as own",
                    path.display()
                ),
            ));
            return BTreeMap::new();
        }
    };
    parsed
        .get("skills")
        .and_then(Value::as_object)
        .map(|skills| {
            skills
                .iter()
                .filter_map(|(name, entry)| {
                    provenance_from_entry(name, entry).map(|p| (name.clone(), p))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let c = if c.is_ascii_alphanumeric() {
            c.to_ascii_lowercase()
        } else {
            '-'
        };
        if c != '-' || !out.ends_with('-') {
            out.push(c);
        }
    }
    out.trim_matches('-').to_string()
}

/// Deterministic id for a new source: `<owner>-<repo>[-<last path segment>]`,
/// numbered when already taken.
fn remote_name_for(prov: &Provenance, taken: &BTreeSet<String>) -> String {
    let mut base = slugify(&prov.label);
    if base.is_empty() {
        base = source_name_from_url(&prov.url);
    }
    if let Some(last) = prov.path.as_deref().and_then(|p| p.rsplit('/').next()) {
        let last = slugify(last);
        if !last.is_empty() {
            base = format!("{base}-{last}");
        }
    }
    if base == lock::LOCAL {
        base = "local-source".into();
    }
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("{base}-{n}");
        n += 1;
    }
    name
}

fn same_url(a: &str, b: &str) -> bool {
    let norm = |u: &str| {
        let u = u.trim().trim_end_matches('/');
        u.strip_suffix(".git").unwrap_or(u).to_string()
    };
    norm(a) == norm(b)
}

fn same_path(a: Option<&str>, b: Option<&str>) -> bool {
    let norm = |p: Option<&str>| {
        p.map(|p| p.trim_matches('/').to_string())
            .filter(|p| !p.is_empty() && p != ".")
    };
    norm(a) == norm(b)
}

/// Add `names` to the `include` of remote `remote`. A remote without
/// `include` already covers every skill under its path.
fn extend_remote_include(skills: &mut Table, remote: &str, names: &[String]) {
    let Some(list) = skills
        .get_mut("remote")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return;
    };
    let Some(table) = list
        .iter_mut()
        .find(|t| t.get("name").and_then(Item::as_str) == Some(remote))
    else {
        return;
    };
    if let Some(include) = table.get_mut("include").and_then(Item::as_array_mut) {
        for name in names {
            if !include.iter().any(|v| v.as_str() == Some(name)) {
                include.push(name.clone());
            }
        }
        include.fmt();
    }
    // Importing a skill again undoes its earlier removal.
    let exclude_empty = table
        .get_mut("exclude")
        .and_then(Item::as_array_mut)
        .is_some_and(|exclude| {
            exclude.retain(|v| !names.iter().any(|n| v.as_str() == Some(n)));
            exclude.fmt();
            exclude.is_empty()
        });
    if exclude_empty {
        table.remove("exclude");
    }
}

// ---------------------------------------------------------------------------
// import
// ---------------------------------------------------------------------------

/// A validated on-disk skill ready to import.
struct Prepared {
    adapter: &'static str,
    files: BTreeMap<String, String>,
}

fn prepare_import(
    name: &str,
    mut places: Vec<OnDisk>,
    adapter: Option<&str>,
    dir: &Path,
    lock: &SkillsLock,
    screen_secrets: bool,
) -> Result<Prepared, MusterError> {
    if crate::platform::exists(&dir.join(name)) || lock.get(name).is_some() {
        return Err(MusterError::Usage(format!("skill '{name}' already exists")));
    }
    if crate::skills::builtin::is_builtin(name) {
        return Err(MusterError::Usage(format!(
            "'{name}' is a built-in skill and cannot be imported"
        )));
    }
    if let Some(wanted) = adapter {
        places.retain(|p| p.adapter == wanted);
        if places.is_empty() {
            return Err(MusterError::Usage(format!(
                "skill '{name}' was not found in the skills folder of agent '{wanted}'"
            )));
        }
    } else if places.is_empty() {
        return Err(MusterError::Usage(format!(
            "skill '{name}' was not found in any enabled agent's skills folder"
        )));
    }
    let mut candidates = Vec::new();
    for place in &places {
        candidates.push((place.adapter, read_skill_files(&place.dir)?));
    }
    let (adapter, files) = candidates.remove(0);
    if let Some((other, _)) = candidates
        .iter()
        .find(|(_, other)| content_hash(other) != content_hash(&files))
    {
        return Err(MusterError::Usage(format!(
            "skill '{name}' differs between agents ({adapter}, {other}); pass --adapter to choose one"
        )));
    }
    if let Some(problem) = import_problem(name, &files) {
        return Err(MusterError::Usage(format!(
            "cannot import '{name}': {problem}"
        )));
    }
    if screen_secrets {
        if let Some(file) = files
            .iter()
            .find(|(file, text)| {
                if file.ends_with(".md") {
                    crate::importers::agents::text_has_secret(text)
                } else {
                    crate::importers::agents::data_has_secret(text)
                }
            })
            .map(|(file, _)| file)
        {
            return Err(MusterError::Usage(format!(
                "cannot import '{name}': {file} contains what looks like a credential; \
                 remove it and import again"
            )));
        }
    }
    Ok(Prepared { adapter, files })
}

/// One source the import subscribes to: an existing `[[remote]]` or a new one.
struct RemotePlan {
    remote: SkillRemote,
    is_new: bool,
    /// Skills of this run to add to an existing remote's `include`.
    names: Vec<String>,
}

fn import(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    import_from(ctx, params, None)
}

/// `skill import --all` over the skills folders of `agents` (adapter ids),
/// whether or not they are enabled. Used by `muster import agents`.
pub(crate) fn import_unmanaged(ctx: &mut Context, agents: &[&str]) -> Result<Value, MusterError> {
    let adapters: Vec<&'static crate::adapters::Adapter> = agents
        .iter()
        .filter_map(|id| crate::adapters::find(id))
        .collect();
    let mut params = Params::default();
    params.set("all", Value::Bool(true));
    import_from(ctx, &params, Some(&adapters))
}

fn import_from(
    ctx: &mut Context,
    params: &Params,
    only: Option<&[&'static crate::adapters::Adapter]>,
) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let all = params.get_bool("all");
    let single = match (params.get_string("name"), all) {
        (Some(_), true) => {
            return Err(MusterError::Usage(
                "pass a skill name or --all (not both)".into(),
            ))
        }
        (None, false) => {
            return Err(MusterError::Usage("pass a skill name or --all".into()));
        }
        (Some(_), false) => Some(required_name(params)?),
        (None, true) => None,
    };
    let (dir, source) = skills_dir(ctx, &manifest)?;
    let lock = SkillsLock::load(&ctx.config_dir)?;
    let layers = crate::engine::layer::global_layers(
        &ctx.config_dir,
        &manifest,
        crate::machine::load_name(&ctx.state_dir).as_deref(),
    );
    let merged = crate::engine::layer::merge(&layers);
    let managed: BTreeSet<String> = if all {
        disk_skill_names(&dir)?
            .into_iter()
            .chain(lock.skills.iter().map(|e| e.name.clone()))
            .collect()
    } else {
        BTreeSet::new()
    };
    let managed_refs: BTreeSet<&str> = managed.iter().map(String::as_str).collect();
    let mut found = match only {
        Some(adapters) => find_in(&ctx.config_dir, adapters, &managed_refs)?,
        None => find_on_disk(&ctx.config_dir, &merged.agents, &managed_refs)?,
    };
    let wanted: Vec<String> = match &single {
        Some(name) => vec![name.clone()],
        None => found.keys().cloned().collect(),
    };
    let provenance = read_provenance(ctx);

    let mut prepared: Vec<(String, Prepared)> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for name in wanted {
        let places = found.remove(&name).unwrap_or_default();
        // `import agents` copies whole folders unattended: refuse credentials.
        let screen = only.is_some();
        match prepare_import(
            &name,
            places,
            params.get_string("adapter"),
            &dir,
            &lock,
            screen,
        ) {
            Ok(p) => prepared.push((name, p)),
            Err(e) if all => {
                ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "skill_import_skipped",
                    format!("skipped '{name}': {e}"),
                ));
                skipped.push(json!({ "name": name, "reason": e.to_string() }));
            }
            Err(e) => return Err(e),
        }
    }

    // Resolve a source for every skill with provenance, one fetch per source.
    let mut plans: Vec<RemotePlan> = Vec::new();
    let mut taken: BTreeSet<String> = remotes(&manifest).iter().map(|r| r.name.clone()).collect();
    let mut existing = remotes(&manifest);
    let mut subscribed: Vec<(usize, String, Prepared, Provenance)> = Vec::new();
    let mut own: Vec<(String, Prepared)> = Vec::new();
    for (name, prep) in prepared {
        let Some(prov) = provenance.get(&name).cloned() else {
            own.push((name, prep));
            continue;
        };
        let index = match plans.iter().position(|p| {
            same_url(&p.remote.url, &prov.url)
                && same_path(p.remote.path.as_deref(), prov.path.as_deref())
                && p.remote.git_ref.is_none()
        }) {
            Some(i) => i,
            None => {
                let (remote, is_new) = match existing.iter().position(|r| {
                    same_url(&r.url, &prov.url)
                        && same_path(r.path.as_deref(), prov.path.as_deref())
                        && r.git_ref.is_none()
                }) {
                    Some(i) => (existing.remove(i), false),
                    None => {
                        let remote_name = remote_name_for(&prov, &taken);
                        taken.insert(remote_name.clone());
                        (
                            SkillRemote {
                                name: remote_name,
                                url: prov.url.clone(),
                                git_ref: None,
                                path: prov.path.clone(),
                                include: Vec::new(),
                                exclude: Vec::new(),
                                rename: Default::default(),
                            },
                            true,
                        )
                    }
                };
                plans.push(RemotePlan {
                    remote,
                    is_new,
                    names: Vec::new(),
                });
                plans.len() - 1
            }
        };
        let plan = &mut plans[index];
        plan.names.push(name.clone());
        if plan.is_new {
            plan.remote.include.push(name.clone());
        }
        subscribed.push((index, name, prep, prov));
    }

    // Fetch every source once; nothing is written when one fails.
    let mut checkouts: Vec<Checkout> = Vec::new();
    if !plans.is_empty() {
        let fetcher = GitFetcher::from_env()?;
        let remotes = plans.iter().map(|p| p.remote.clone()).collect();
        let origins: Vec<&str> = plans.iter().map(|p| p.remote.name.as_str()).collect();
        let mut sources = lifecycle::Sources::from_remotes(remotes, &fetcher);
        sources.prefetch_parallel(&origins, &fetcher);
        for plan in &plans {
            let (_, checkout) = sources.checkout(&plan.remote.name).map_err(|e| {
                MusterError::Operational(format!(
                    "cannot fetch upstream {} for skill(s) {}: {e}; nothing was imported \
                     (the on-disk copy is not used as a fallback)",
                    plan.remote.url,
                    plan.names.join(", ")
                ))
            })?;
            checkouts.push(checkout);
        }
    }

    struct Vendored {
        name: String,
        adapter: &'static str,
        plan: usize,
        skill: UpstreamSkill,
        replaced: bool,
        prov: Provenance,
    }
    let mut vendored: Vec<Vendored> = Vec::new();
    for (plan, name, prep, prov) in subscribed {
        match read_upstream(&checkouts[plan], &plans[plan].remote, &name)? {
            Some(skill) => {
                let replaced = skill.hash != content_hash(&prep.files);
                vendored.push(Vendored {
                    name,
                    adapter: prep.adapter,
                    plan,
                    skill,
                    replaced,
                    prov,
                });
            }
            None => {
                let message = format!(
                    "skill '{name}' was not found upstream at {} ({})",
                    plans[plan].remote.url,
                    plans[plan]
                        .remote
                        .path
                        .as_deref()
                        .unwrap_or("repository root")
                );
                if !all {
                    return Err(MusterError::Usage(message));
                }
                ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "skill_import_skipped",
                    format!("skipped '{name}': {message}"),
                ));
                skipped.push(json!({ "name": name, "reason": message }));
            }
        }
    }

    let mut imported: Vec<Value> = Vec::new();
    for v in &vendored {
        imported.push(json!({
            "name": v.name,
            "origin": plans[v.plan].remote.name,
            "adapter": v.adapter,
            "path": format!("{source}/{}/SKILL.md", v.name),
            "files": v.skill.files.len(),
            "source": v.prov.view(),
            "commit": checkouts[v.plan].commit,
            "version": v.skill.version,
            "replaced_local_copy": v.replaced,
            "new_remote": plans[v.plan].is_new,
        }));
    }
    for (name, prep) in &own {
        imported.push(json!({
            "name": name,
            "origin": lock::LOCAL,
            "adapter": prep.adapter,
            "path": format!("{source}/{name}/SKILL.md"),
            "files": prep.files.len(),
            "source": Value::Null,
        }));
    }
    imported.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let result_for = |imported: Vec<Value>, skipped: Vec<Value>, dry_run: bool| match &single {
        Some(_) => imported.into_iter().next().unwrap_or(Value::Null),
        None => json!({ "imported": imported, "skipped": skipped, "dry_run": dry_run }),
    };
    if ctx.dry_run || (vendored.is_empty() && own.is_empty()) {
        return Ok(result_for(imported, skipped, ctx.dry_run));
    }

    let mut lock = lock;
    let updated_at = now();
    let mut cache = StatusCache::load(&ctx.state_dir);
    for v in &vendored {
        write_skill(&dir, &v.name, &v.skill.files)?;
        lock.upsert(LockEntry {
            name: v.name.clone(),
            origin: plans[v.plan].remote.name.clone(),
            commit: Some(checkouts[v.plan].commit.clone()),
            upstream: None,
            content_hash: v.skill.hash.clone(),
            version: v.skill.version.clone(),
            updated_at: updated_at.clone(),
        });
        let status = lifecycle::observe(
            &mut cache,
            &v.name,
            &v.skill.hash,
            &v.skill.upstream(),
            v.skill.deprecated.clone(),
            Some(checkouts[v.plan].commit.clone()),
            &updated_at,
        );
        diag_for(ctx, &v.name, status, v.skill.deprecated.as_deref());
    }
    for (name, prep) in &own {
        write_skill(&dir, name, &prep.files)?;
        lock.upsert(LockEntry {
            name: name.clone(),
            origin: lock::LOCAL.into(),
            commit: None,
            upstream: None,
            content_hash: content_hash(&prep.files),
            version: prep
                .files
                .get("SKILL.md")
                .and_then(|text| parse_frontmatter(text))
                .and_then(|m| m.version),
            updated_at: updated_at.clone(),
        });
    }
    lock.save(&ctx.config_dir)?;
    // Only remotes that gained a skill are touched.
    let used: BTreeSet<usize> = vendored.iter().map(|v| v.plan).collect();
    edit_manifest(ctx, |skills| {
        for (i, plan) in plans.iter().enumerate().filter(|(i, _)| used.contains(i)) {
            if plan.is_new {
                let mut remote = plan.remote.clone();
                remote
                    .include
                    .retain(|n| vendored.iter().any(|v| &v.name == n && v.plan == i));
                add_remote_entry(skills, &remote)?;
            } else {
                extend_remote_include(skills, &plan.remote.name, &plan.names);
            }
        }
        Ok(())
    })?;
    if !vendored.is_empty() {
        if let Err(e) = cache.save(&ctx.state_dir) {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_status_cache",
                format!("cannot record skill status: {e}"),
            ));
        }
    }
    let names: Vec<&str> = vendored
        .iter()
        .map(|v| v.name.as_str())
        .chain(own.iter().map(|(n, _)| n.as_str()))
        .collect();
    let summary = if single.is_some() && vendored.len() == 1 {
        format!(
            "feat(skills): subscribe to {} ({})",
            plans[vendored[0].plan].remote.name, vendored[0].name
        )
    } else {
        format!("feat(skills): import skill(s) {}", names.join(", "))
    };
    commit(ctx, actor.as_ref(), &summary)?;
    Ok(result_for(imported, skipped, false))
}

fn strip_git_suffix(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".git") {
        &s[..bytes.len() - 4]
    } else {
        s
    }
}

fn is_generic_fs_root(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "tmp" | "var" | "home" | "root" | "users" | "mnt" | "opt" | "srv" | "private"
    )
}

/// Default source id from a git URL or shorthand: `<owner>-<repo>` (or full
/// namespace path for multi-level git hosts like GitLab subgroups) normalized
/// to a valid source name, preventing collisions like `anthropics/skills` vs
/// `mattpocock/skills`.
fn source_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "upstream".into();
    }
    let is_local_path = trimmed.starts_with("file://") || trimmed.starts_with('/');
    let path = if let Some(rest) = trimmed.strip_prefix("file://") {
        rest.strip_prefix("localhost/").unwrap_or(rest)
    } else if let Some((_, rest)) = trimmed.split_once("://") {
        match rest.split_once('/') {
            Some((_, path)) => path,
            None => "",
        }
    } else if let Some((_, rest)) = trimmed.split_once(':') {
        rest
    } else {
        trimmed
    };

    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return "upstream".into();
    }
    let last_raw = segments.pop().unwrap_or("");
    let repo = slugify(strip_git_suffix(last_raw));

    if !is_local_path {
        let mut parts: Vec<String> = segments
            .into_iter()
            .map(slugify)
            .filter(|s| !s.is_empty())
            .collect();
        if !repo.is_empty() {
            parts.push(repo);
        }
        return if parts.is_empty() {
            "upstream".into()
        } else {
            parts.join("-")
        };
    }

    let owner = segments.pop().and_then(|parent| {
        let only_generic_roots =
            is_generic_fs_root(parent) && segments.iter().all(|s| is_generic_fs_root(s));
        if only_generic_roots {
            None
        } else {
            let s = slugify(parent);
            (!s.is_empty()).then_some(s)
        }
    });

    match (owner, repo.is_empty()) {
        (Some(o), false) => format!("{o}-{repo}"),
        (None, false) => repo,
        (Some(o), true) => o,
        (None, true) => "upstream".into(),
    }
}

fn build_remote_request(
    params: &Params,
    target: &RemoteTarget,
) -> Result<(SkillRemote, Option<String>), MusterError> {
    let source_name = match params.get_string("source-name") {
        Some(name) => validate_skill_name(name)
            .map_err(|_| MusterError::Usage(format!("invalid source name '{name}'")))?,
        None => source_name_from_url(&target.url),
    };
    let explicit_path = params.get_string("path").map(str::to_owned);
    if let Some(p) = &explicit_path {
        relative(p, "--path")?;
    }
    let mut include: Vec<String> = Vec::new();
    for item in params.get_list("include") {
        for name in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let name = validate_skill_name(name)?;
            if !include.contains(&name) {
                include.push(name);
            }
        }
    }
    if let Some(inline) = &target.inline_skill {
        if !include.is_empty() {
            return Err(MusterError::Usage(
                "cannot combine '@skill' shorthand with --include; pass one or the other".into(),
            ));
        }
        include.push(inline.clone());
    }
    let git_ref = params.get_string("ref").map(str::to_owned);
    if let Some(reference) = &git_ref {
        crate::adapters::config::validate_git_ref(reference).map_err(MusterError::Usage)?;
    }
    let mut rename = BTreeMap::new();
    for item in params.get_list("rename") {
        for pair in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((from, to)) = pair.split_once('=') else {
                return Err(MusterError::Usage(format!(
                    "--rename `{pair}` must be upstream=local (for example teach=aprender)"
                )));
            };
            let (from, to) = (
                validate_skill_name(from.trim())?,
                validate_skill_name(to.trim())?,
            );
            if rename.insert(from.clone(), to).is_some() {
                return Err(MusterError::Usage(format!(
                    "--rename names upstream skill `{from}` twice"
                )));
            }
        }
    }
    let remote = SkillRemote {
        name: source_name,
        url: target.url.clone(),
        git_ref,
        path: explicit_path.clone(),
        include,
        exclude: Vec::new(),
        rename,
    };
    Ok((remote, explicit_path))
}

fn no_skills_error(source_name: &str, explicit_path: Option<&str>) -> MusterError {
    match explicit_path {
        Some(p) => MusterError::Usage(format!("source '{source_name}' has no skills under {p}")),
        None => MusterError::Usage(format!(
            "source '{source_name}' has no skills under its root (also checked skills/, .agents/skills/, .claude/skills/, and root SKILL.md)"
        )),
    }
}

fn fetch_and_discover(
    ctx: &mut Context,
    remote: &mut SkillRemote,
    explicit_path: Option<&str>,
    fetcher: &dyn UpstreamFetcher,
) -> Result<(Checkout, Vec<String>), MusterError> {
    let checkout = fetcher.fetch(remote)?;
    let discovered = checkout.discover_skills(remote)?;
    if !discovered.alternatives.is_empty() {
        ctx.diag(
            Diagnostic::new(
                Severity::Info,
                "skill_path_selected",
                format!(
                    "multiple skill directories found in source '{}'; using '{}' (also found: {})",
                    remote.name,
                    discovered.path.as_deref().unwrap_or("."),
                    discovered.alternatives.join(", "),
                ),
            )
            .with_suggestion("pass --path <dir> to select a different directory"),
        );
    }
    remote.path = discovered.path;
    let available = discovered.names;
    let wanted: Vec<String> = if remote.include.is_empty() {
        available.clone()
    } else {
        if available.is_empty() {
            return Err(no_skills_error(&remote.name, explicit_path));
        }
        if let Some(missing) = remote.include.iter().find(|n| !available.contains(n)) {
            return Err(MusterError::Usage(format!(
                "skill '{missing}' is not in source '{}' (available: {})",
                remote.name,
                available.join(", ")
            )));
        }
        remote.include.clone()
    };
    if let Some(missing) = remote.rename.keys().find(|n| !wanted.contains(n)) {
        return Err(MusterError::Usage(format!(
            "--rename: skill '{missing}' is not vendored from source '{}' (available: {})",
            remote.name,
            wanted.join(", ")
        )));
    }
    remote
        .validate_rename()
        .map_err(|e| MusterError::Usage(format!("--{e}")))?;
    Ok((checkout, wanted))
}

fn list_remote(
    ctx: &mut Context,
    params: &Params,
    target: &RemoteTarget,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Value, MusterError> {
    let (mut remote, explicit_path) = build_remote_request(params, target)?;
    let (checkout, wanted) =
        fetch_and_discover(ctx, &mut remote, explicit_path.as_deref(), fetcher)?;
    let mut listed = Vec::new();
    for name in &wanted {
        if validate_skill_name(name).is_err() {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_invalid",
                format!("upstream skill '{name}' has an invalid name; skipped"),
            ));
            continue;
        }
        let meta = read_upstream_metadata(&checkout, &remote, name)?.ok_or_else(|| {
            MusterError::Operational(format!("cannot read upstream skill '{name}'"))
        })?;
        listed.push(json!({
            "name": remote.local_name(name),
            "upstream": remote.rename.contains_key(name).then_some(name),
            "description": meta.description,
            "version": meta.version,
            "deprecated": meta.deprecated,
        }));
    }
    if listed.is_empty() {
        return Err(no_skills_error(&remote.name, explicit_path.as_deref()));
    }
    Ok(json!({
        "source": remote.name,
        "url": remote.url,
        "path": remote.path.as_deref().unwrap_or("."),
        "commit": checkout.commit,
        "skills": listed,
    }))
}

fn add_remote(
    ctx: &mut Context,
    params: &Params,
    manifest: &Manifest,
    actor: Option<&team::Actor>,
    target: &RemoteTarget,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Value, MusterError> {
    let (mut remote, explicit_path) = build_remote_request(params, target)?;
    let source_name = remote.name.clone();
    if remotes(manifest).iter().any(|r| r.name == source_name) {
        return Err(MusterError::Usage(format!(
            "skill source '{source_name}' is already subscribed; pass --source-name to add another"
        )));
    }
    if source_name == lock::LOCAL {
        return Err(MusterError::Usage(
            "'local' is reserved for own skills".into(),
        ));
    }

    let (checkout, wanted) =
        fetch_and_discover(ctx, &mut remote, explicit_path.as_deref(), fetcher)?;
    let (dir, _) = skills_dir(ctx, manifest)?;
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    // (local name, upstream name when renamed, files)
    let mut vendored: Vec<(String, Option<String>, _)> = Vec::new();
    for name in &wanted {
        if validate_skill_name(name).is_err() {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_invalid",
                format!("upstream skill '{name}' has an invalid name; skipped"),
            ));
            continue;
        }
        let local = remote.local_name(name).to_string();
        let renamed = (local != *name).then(|| name.clone());
        if crate::platform::exists(&dir.join(&local))
            || lock.get(&local).is_some()
            || vendored.iter().any(|(n, _, _)| *n == local)
        {
            let hint = if renamed.is_some() {
                format!("pick another --rename target for '{name}'")
            } else {
                format!("narrow --include or vendor it under another name with --rename {name}=<new-name>")
            };
            return Err(MusterError::Usage(format!(
                "skill '{local}' already exists in the config repo; remove it first or {hint}"
            )));
        }
        let skill = read_upstream(&checkout, &remote, name)?.ok_or_else(|| {
            MusterError::Operational(format!("cannot read upstream skill '{name}'"))
        })?;
        vendored.push((local, renamed, skill));
    }
    if vendored.is_empty() {
        return Err(no_skills_error(&source_name, explicit_path.as_deref()));
    }
    let result = json!({
        "source": source_name,
        "url": remote.url,
        "path": remote.path.as_deref().unwrap_or("."),
        "commit": checkout.commit,
        "skills": vendored.iter().map(|(n, u, s)| json!({ "name": n, "upstream": u, "version": s.version })).collect::<Vec<_>>(),
    });
    if ctx.dry_run {
        return Ok(result);
    }

    let updated_at = now();
    let mut cache = StatusCache::load(&ctx.state_dir);
    for (name, upstream, skill) in &vendored {
        write_skill(&dir, name, &skill.files)?;
        lock.upsert(LockEntry {
            name: name.clone(),
            origin: source_name.clone(),
            commit: Some(checkout.commit.clone()),
            upstream: upstream.clone(),
            content_hash: skill.hash.clone(),
            version: skill.version.clone(),
            updated_at: updated_at.clone(),
        });
        let status = lifecycle::observe(
            &mut cache,
            name,
            &skill.hash,
            &skill.upstream(),
            skill.deprecated.clone(),
            Some(checkout.commit.clone()),
            &updated_at,
        );
        diag_for(ctx, name, status, skill.deprecated.as_deref());
    }
    lock.save(&ctx.config_dir)?;
    edit_manifest(ctx, |skills| add_remote_entry(skills, &remote))?;
    if let Err(e) = cache.save(&ctx.state_dir) {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "skill_status_cache",
            format!("cannot record skill status: {e}"),
        ));
    }
    let names: Vec<&str> = vendored.iter().map(|(n, _, _)| n.as_str()).collect();
    commit(
        ctx,
        actor,
        &format!(
            "feat(skills): subscribe to {source_name} ({})",
            names.join(", ")
        ),
    )?;
    Ok(result)
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

fn check(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let fetcher = GitFetcher::from_env()?;
    check_inner(ctx, params, &fetcher, Some(&fetcher))
}

#[allow(dead_code)]
fn check_with(
    ctx: &mut Context,
    params: &Params,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Value, MusterError> {
    check_inner(ctx, params, fetcher, None)
}

fn check_inner(
    ctx: &mut Context,
    params: &Params,
    fetcher: &dyn UpstreamFetcher,
    parallel_fetcher: Option<&(dyn UpstreamFetcher + Sync)>,
) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let lock = SkillsLock::load(&ctx.config_dir)?;
    let target = match params.get_string("name") {
        Some(name) => CheckTarget::Named(validate_skill_name(name)?),
        None => CheckTarget::All,
    };
    let mut sources = lifecycle::Sources::new(&manifest, fetcher);
    if let (CheckTarget::All, Some(pf)) = (&target, parallel_fetcher) {
        sources.prefetch_followed(&lock, pf);
    }
    let report =
        lifecycle::check_with_sources(&target, &lock, &mut sources, &ctx.state_dir, &now())?;
    emit_check_findings(ctx, &report);
    Ok(check_json(&report))
}

fn emit_check_findings(ctx: &mut Context, report: &CheckReport) {
    for finding in &report.findings {
        match finding {
            CheckFinding::SourceUnreachable { origin, why } => unreachable(ctx, origin, why),
            CheckFinding::Status {
                name,
                status,
                reason,
            } => diag_for(ctx, name, *status, reason.as_deref()),
            CheckFinding::NewSkill { name, origin } => ctx.diag(
                Diagnostic::new(
                    Severity::Info,
                    "skill_new_available",
                    format!("source '{origin}' published a new skill '{name}'"),
                )
                .with_suggestion("muster skill update --all"),
            ),
        }
    }
}

fn check_json(report: &CheckReport) -> Value {
    let skills: Vec<Value> = report
        .skills
        .iter()
        .map(|s| {
            if s.status == SkillStatus::Local {
                return json!({ "name": s.name, "origin": s.origin, "status": "local" });
            }
            let mut view = json!({
                "name": s.name,
                "origin": s.origin,
                "status": s.status.as_str(),
                "reason": s.reason,
                "commit": s.commit,
                "upstream_commit": s.upstream_commit,
                "upstream_version": s.upstream_version,
            });
            if s.status == SkillStatus::Unknown {
                // The cache keeps the last known status; report it alongside.
                view["last_known"] = json!(s.last_known);
            }
            view
        })
        .collect();
    let new: Vec<Value> = report
        .findings
        .iter()
        .filter_map(|f| match f {
            CheckFinding::NewSkill { name, origin } => {
                Some(json!({ "name": name, "origin": origin }))
            }
            _ => None,
        })
        .collect();
    json!({ "checked_at": report.checked_at, "skills": skills, "new": new })
}

fn unreachable(ctx: &mut Context, origin: &str, why: &str) {
    ctx.diag(
        Diagnostic::new(
            Severity::Warning,
            "skill_source_unreachable",
            format!("cannot check skill source '{origin}': {why}"),
        )
        .with_suggestion("check the URL and network access; the last known status is kept"),
    );
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

fn update(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let fetcher = GitFetcher::from_env()?;
    update_inner(ctx, params, &fetcher, Some(&fetcher))
}

#[allow(dead_code)]
fn update_with(
    ctx: &mut Context,
    params: &Params,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Value, MusterError> {
    update_inner(ctx, params, fetcher, None)
}

fn update_inner(
    ctx: &mut Context,
    params: &Params,
    fetcher: &dyn UpstreamFetcher,
    parallel_fetcher: Option<&(dyn UpstreamFetcher + Sync)>,
) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let all = params.get_bool("all");
    let force = params.get_bool("force");
    let named = params
        .get_string("name")
        .map(validate_skill_name)
        .transpose()?;
    if named.is_some() == all {
        return Err(MusterError::Usage(
            "pass a skill name or --all (not both)".into(),
        ));
    }
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    let selection = match named {
        Some(name) => UpdateSelection::Named(name),
        None => UpdateSelection::All,
    };
    let mut sources = lifecycle::Sources::new(&manifest, fetcher);
    if let (UpdateSelection::All, Some(pf)) = (&selection, parallel_fetcher) {
        sources.prefetch_followed(&lock, pf);
    }
    let plan = lifecycle::plan_update_with_sources(&selection, force, &dir, &lock, &mut sources)?;
    emit_update_diagnostics(ctx, &plan);
    let result = update_json(ctx, &plan);
    if plan.planned.is_empty() || ctx.dry_run {
        return Ok(result);
    }
    let summary: Vec<String> = plan
        .planned
        .iter()
        .map(|p| {
            format!(
                "{}{} (+{} ~{} -{} files)",
                if p.new { "new " } else { "" },
                p.name,
                p.diff.added.len(),
                p.diff.changed.len(),
                p.diff.removed.len()
            )
        })
        .collect();
    ctx.confirm(&format!("Update skill(s) {}?", summary.join(", ")))?;
    apply_and_commit(ctx, &plan, &dir, &mut lock, actor.as_ref())?;
    Ok(result)
}

fn emit_update_diagnostics(ctx: &mut Context, plan: &UpdatePlan) {
    for d in &plan.diagnostics {
        match d {
            UpdateDiagnostic::SourceUnreachable { origin, why } => unreachable(ctx, origin, why),
            UpdateDiagnostic::SkillModified { name } => ctx.diag(
                Diagnostic::new(Severity::Warning, d.code(), d.message()).with_suggestion(format!(
                    "detach with `muster skill rm {name} --detach --yes`, move additions to \
                     `muster skill customize {name} --append <text>`, or discard edits with \
                     `muster skill update {name} --force`"
                )),
            ),
            UpdateDiagnostic::NewSkillNameTaken {
                upstream, origin, ..
            }
            | UpdateDiagnostic::NewSkillInvalid {
                name: upstream,
                origin,
                ..
            } => ctx.diag(
                Diagnostic::new(
                    // Keeping your own skill of that name is a valid end state.
                    if matches!(d, UpdateDiagnostic::NewSkillNameTaken { .. }) {
                        Severity::Info
                    } else {
                        Severity::Warning
                    },
                    d.code(),
                    d.message(),
                )
                .with_suggestion(format!(
                    "to stop seeing this, add '{upstream}' to `exclude` of source '{origin}' in muster.toml"
                )),
            ),
            UpdateDiagnostic::UpstreamRemoved { .. } => {
                ctx.diag(Diagnostic::new(Severity::Warning, d.code(), d.message()));
            }
        }
    }
}

fn update_json(ctx: &Context, plan: &UpdatePlan) -> Value {
    let updated: Vec<Value> = plan
        .planned
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "origin": p.origin,
                "commit": p.commit,
                "version": p.skill.version,
                "deprecated": p.skill.deprecated,
                "files": {
                    "added": p.diff.added,
                    "changed": p.diff.changed,
                    "removed": p.diff.removed,
                },
                "forced": p.forced,
                "new": p.new,
            })
        })
        .collect();
    let skipped: Vec<Value> = plan
        .skipped
        .iter()
        .map(|s| json!({ "name": s.name, "reason": s.reason.as_str() }))
        .collect();
    json!({ "updated": updated, "skipped": skipped, "dry_run": ctx.dry_run })
}

/// Vendor the plan, then record it as one commit (team actor in team mode).
fn apply_and_commit(
    ctx: &mut Context,
    plan: &UpdatePlan,
    skills_dir: &Path,
    lock: &mut SkillsLock,
    actor: Option<&team::Actor>,
) -> Result<(), MusterError> {
    let applied = lifecycle::apply_update(
        plan,
        skills_dir,
        &ctx.config_dir,
        &ctx.state_dir,
        lock,
        &now(),
    )?;
    if let Some(e) = &applied.cache_error {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "skill_status_cache",
            format!("cannot record skill status: {e}"),
        ));
    }
    let names = |new: bool| {
        plan.planned
            .iter()
            .filter(|p| p.new == new)
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let summary: Vec<String> = [("add", names(true)), ("update", names(false))]
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(verb, names)| format!("{verb} {names}"))
        .collect();
    commit(ctx, actor, &format!("feat(skills): {}", summary.join("; ")))
}

// ---------------------------------------------------------------------------
// customize
// ---------------------------------------------------------------------------

/// `key=value` of `--frontmatter`: a TOML literal (boolean, number, quoted
/// string, array) keeps its type; anything else is plain text.
fn parse_frontmatter_arg(arg: &str) -> Result<(String, serde_json::Value), MusterError> {
    let Some((key, raw)) = arg.split_once('=') else {
        return Err(MusterError::Usage(format!(
            "--frontmatter `{arg}` must be key=value"
        )));
    };
    let key = key.trim().to_string();
    let typed = toml::from_str::<toml::Table>(&format!("v = {raw}"))
        .ok()
        .and_then(|mut t| t.remove("v"))
        .and_then(|v| serde_json::to_value(v).ok())
        .filter(|v| crate::adapters::config::validate_frontmatter_value(&key, v).is_ok());
    let value = typed.unwrap_or_else(|| serde_json::Value::String(raw.to_string()));
    crate::adapters::config::validate_frontmatter_key(&key)
        .and_then(|()| crate::adapters::config::validate_frontmatter_value(&key, &value))
        .map_err(MusterError::Usage)?;
    Ok((key, value))
}

fn toml_edit_value(value: &serde_json::Value) -> toml_edit::Value {
    use serde_json::Value;
    match value {
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.into(),
            None => n.as_f64().unwrap_or_default().into(),
        },
        Value::Array(items) => {
            let mut array = Array::new();
            for item in items {
                array.push(toml_edit_value(item));
            }
            array.into()
        }
        Value::String(text) => text.as_str().into(),
        other => other.to_string().into(),
    }
}

fn customize_cmd(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("skill name required".into()))?
        .to_owned();
    if !crate::adapters::config::is_valid_item_name(&name) {
        return Err(MusterError::Usage(format!("invalid skill name `{name}`")));
    }
    let clear = params.get_bool("clear");
    let append = params.get_string("append").map(str::to_owned);
    let set = params
        .get_list("frontmatter")
        .iter()
        .map(|arg| parse_frontmatter_arg(arg))
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let unset = params.get_list("unset-frontmatter");
    for key in &unset {
        crate::adapters::config::validate_frontmatter_key(key).map_err(MusterError::Usage)?;
        if set.contains_key(key) {
            return Err(MusterError::Usage(format!(
                "frontmatter key `{key}` is both set and unset"
            )));
        }
    }
    let changes = append.is_some() || !set.is_empty() || !unset.is_empty();
    if clear == changes {
        return Err(MusterError::Usage(
            "pass --append <text>, --frontmatter key=value or --unset-frontmatter <key>, or --clear alone"
                .into(),
        ));
    }
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let result = json!({
        "name": name,
        "cleared": clear,
        "append": append,
        "frontmatter": set,
        "unset_frontmatter": unset,
        "dry_run": ctx.dry_run,
        "sync_required": !ctx.dry_run,
    });
    if ctx.dry_run {
        return Ok(result);
    }
    ctx.confirm(&if clear {
        format!("Remove the customization of skill `{name}`?")
    } else {
        format!("Customize skill `{name}` with the given changes?")
    })?;
    edit_manifest(ctx, |skills| {
        if !skills.contains_key("customize") {
            let mut t = Table::new();
            t.set_implicit(true);
            skills.insert("customize", Item::Table(t));
        }
        let custom = skills["customize"]
            .as_table_mut()
            .ok_or_else(|| MusterError::Usage("`agents.skills.customize` is not a table".into()))?;
        if clear {
            custom.remove(&name);
        } else {
            if !custom.contains_key(&name) {
                custom.insert(&name, Item::Table(Table::new()));
            }
            let entry = custom[name.as_str()].as_table_like_mut().ok_or_else(|| {
                MusterError::Usage(format!("`agents.skills.customize.{name}` is not a table"))
            })?;
            if let Some(text) = &append {
                entry.insert("append", toml_edit::value(text.as_str()));
            }
            if !set.is_empty() || !unset.is_empty() {
                if !entry.contains_key("frontmatter") {
                    entry.insert(
                        "frontmatter",
                        toml_edit::value(toml_edit::InlineTable::new()),
                    );
                }
                let fm = entry
                    .get_mut("frontmatter")
                    .and_then(Item::as_table_like_mut)
                    .ok_or_else(|| {
                        MusterError::Usage(format!(
                            "`agents.skills.customize.{name}.frontmatter` is not a table"
                        ))
                    })?;
                for (key, value) in &set {
                    fm.insert(key, toml_edit::value(toml_edit_value(value)));
                }
                for key in &unset {
                    fm.remove(key);
                }
                if fm.is_empty() {
                    entry.remove("frontmatter");
                }
            }
            if entry.is_empty() {
                custom.remove(&name);
            }
        }
        if custom.is_empty() {
            skills.remove("customize");
        }
        Ok(())
    })?;
    commit(
        ctx,
        actor.as_ref(),
        &format!(
            "feat(skills): {} customization of {name}",
            if clear { "clear" } else { "set" }
        ),
    )?;
    ctx.diag(
        Diagnostic::new(
            Severity::Info,
            "sync_required",
            format!(
                "customization for skill '{name}' saved in muster.toml; run `muster sync` \
                 (or `muster agents apply`) to render it into agent skill files"
            ),
        )
        .with_suggestion("muster sync"),
    );
    Ok(result)
}

// ---------------------------------------------------------------------------
// auto-update
// ---------------------------------------------------------------------------

fn auto_update_cmd(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let raw = params
        .get_string("enabled")
        .or_else(|| params.get_string("state"))
        .ok_or_else(|| {
            MusterError::Usage("state must be `on` or `off` (or --enabled true|false)".into())
        })?;
    let enabled = match raw.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "enable" | "enabled" => true,
        "off" | "false" | "no" | "0" | "disable" | "disabled" => false,
        _ => return Err(MusterError::Usage("state must be `on` or `off`".into())),
    };
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let result = json!({ "auto_update": enabled, "dry_run": ctx.dry_run });
    if ctx.dry_run {
        return Ok(result);
    }
    if enabled {
        ctx.confirm(
            "Apply upstream updates of subscribed skills automatically during `muster sync`?",
        )?;
    }
    edit_manifest(ctx, |skills| {
        if enabled {
            skills.insert("auto_update", toml_edit::value(true));
        } else {
            skills.remove("auto_update");
        }
        Ok(())
    })?;
    commit(
        ctx,
        actor.as_ref(),
        &format!(
            "feat(skills): turn skill auto-update {}",
            if enabled { "on" } else { "off" }
        ),
    )?;
    Ok(result)
}

/// Unattended skill updates for `muster sync`: when `auto_update` is on, check
/// and update every subscribed skill without confirmation. Locally modified
/// skills are skipped (never forced), a non-admin team member does nothing,
/// and any failure (network, git) is a warning: sync carries on. Returns the
/// names of the skills that were updated.
pub fn auto_update_in_sync(ctx: &mut Context) -> Vec<Value> {
    let fetcher = match GitFetcher::from_env() {
        Ok(fetcher) => fetcher,
        Err(e) => {
            auto_update_warning(ctx, &e.to_string());
            return Vec::new();
        }
    };
    match auto_update_with_sync(ctx, &fetcher) {
        Ok(updated) => updated.into_iter().map(Value::String).collect(),
        Err(e) => {
            auto_update_warning(ctx, &e.to_string());
            Vec::new()
        }
    }
}

fn auto_update_warning(ctx: &mut Context, why: &str) {
    ctx.diag(Diagnostic::new(
        Severity::Warning,
        "skill_auto_update_failed",
        format!("skill auto-update did not complete: {why}"),
    ));
}

fn auto_update_with_sync(
    ctx: &mut Context,
    fetcher: &(dyn UpstreamFetcher + Sync),
) -> Result<Vec<String>, MusterError> {
    auto_update_inner(ctx, fetcher, Some(fetcher))
}

#[allow(dead_code)]
fn auto_update_with(
    ctx: &mut Context,
    fetcher: &dyn UpstreamFetcher,
) -> Result<Vec<String>, MusterError> {
    auto_update_inner(ctx, fetcher, None)
}

fn auto_update_inner(
    ctx: &mut Context,
    fetcher: &dyn UpstreamFetcher,
    parallel_fetcher: Option<&(dyn UpstreamFetcher + Sync)>,
) -> Result<Vec<String>, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let layers = crate::engine::layer::global_layers(
        &ctx.config_dir,
        &manifest,
        crate::machine::load_name(&ctx.state_dir).as_deref(),
    );
    let merged = crate::engine::layer::merge(&layers);
    if !merged.agents.skills.as_ref().is_some_and(|s| s.auto_update) {
        return Ok(Vec::new());
    }
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    if !lock.skills.iter().any(|e| !e.is_local())
        && !remotes(&manifest).iter().any(SkillRemote::follows_all)
    {
        return Ok(Vec::new());
    }
    let actor = match admin(ctx, &manifest) {
        Ok(actor) => actor,
        Err(e) => {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "skill_auto_update_skipped",
                format!("skill auto-update skipped: {e}"),
            ));
            return Ok(Vec::new());
        }
    };
    // Share one `Sources` across `check` and `plan_update`, prefetching all
    // unique upstream repos in parallel instead of fetching every repo twice sequentially.
    let mut sources = lifecycle::Sources::new(&manifest, fetcher);
    if let Some(pf) = parallel_fetcher {
        sources.prefetch_followed(&lock, pf);
    }
    let report = lifecycle::check_with_sources(
        &CheckTarget::All,
        &lock,
        &mut sources,
        &ctx.state_dir,
        &now(),
    )?;
    emit_check_findings(ctx, &report);
    let (dir, _) = skills_dir(ctx, &manifest)?;
    // Never forced: locally modified skills are skipped with a warning.
    // Reuses `sources` already fetched above (zero duplicate git fetches).
    let plan = lifecycle::plan_update_with_sources(
        &UpdateSelection::All,
        false,
        &dir,
        &lock,
        &mut sources,
    )?;
    emit_update_diagnostics(ctx, &plan);
    let names: Vec<String> = plan.planned.iter().map(|p| p.name.clone()).collect();
    if plan.planned.is_empty() || ctx.dry_run {
        return Ok(names);
    }
    apply_and_commit(ctx, &plan, &dir, &mut lock, actor.as_ref())?;
    Ok(names)
}

// ---------------------------------------------------------------------------
// rm
// ---------------------------------------------------------------------------

fn rm(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = required_name(params)?;
    let detach = params.get_bool("detach");
    let manifest = Manifest::load(&ctx.config_dir)?;
    let actor = admin(ctx, &manifest)?;
    let (dir, _) = skills_dir(ctx, &manifest)?;
    let skill_dir = dir.join(&name);
    let mut lock = SkillsLock::load(&ctx.config_dir)?;
    let entry = lock.get(&name).cloned();
    if entry.is_none() && !crate::platform::exists(&skill_dir) {
        return Err(MusterError::Usage(format!("skill '{name}' does not exist")));
    }
    let origin = entry
        .as_ref()
        .map_or(lock::LOCAL.to_string(), |e| e.origin.clone());
    let external = origin != lock::LOCAL;
    // `include` and `rename` in muster.toml use the upstream name.
    let upstream_name = entry
        .as_ref()
        .map_or(name.clone(), |e| e.upstream_name().to_string());
    if detach && !external {
        return Err(MusterError::Usage(format!(
            "skill '{name}' is already an own skill; --detach only applies to subscribed skills"
        )));
    }
    let remaining: Vec<String> = lock
        .skills
        .iter()
        .filter(|e| e.origin == origin && e.name != name)
        .map(|e| e.upstream_name().to_string())
        .collect();
    let source_unused = external && remaining.is_empty();

    if detach {
        ctx.confirm(&format!(
            "Keep skill '{name}' as an own skill and stop following '{origin}'?"
        ))?;
        let result = json!({ "detached": name, "origin": origin, "source_removed": source_unused });
        if ctx.dry_run {
            return Ok(result);
        }
        let mut files = read_skill_files(&skill_dir)?;
        if upstream_name != name {
            // An own skill is rendered as is: its frontmatter `name` must now
            // be the local name the rename used to supply at render time.
            if let Some(md) = files.get_mut("SKILL.md") {
                *md = crate::skills::set_frontmatter(
                    md,
                    &[("name", crate::skills::yaml_value(&json!(name)))],
                );
                let path = contained(&dir, &name, Some("SKILL.md"))?;
                crate::platform::fs::write(&path, md.as_bytes()).map_err(|e| io_error(&path, e))?;
            }
        }
        lock.upsert(LockEntry {
            name: name.clone(),
            origin: lock::LOCAL.into(),
            commit: None,
            upstream: None,
            content_hash: content_hash(&files),
            version: entry.and_then(|e| e.version),
            updated_at: now(),
        });
        lock.save(&ctx.config_dir)?;
        edit_manifest(ctx, |skills| {
            forget_remote_skill(skills, &origin, &upstream_name, &remaining);
            Ok(())
        })?;
        forget_status(ctx, &name);
        commit(
            ctx,
            actor.as_ref(),
            &format!("feat(skills): keep {name} as an own skill (detached from {origin})"),
        )?;
        return Ok(result);
    }

    ctx.confirm(&format!("Delete skill '{name}' and its files?"))?;
    let result = json!({ "removed": name, "origin": origin, "source_removed": source_unused });
    if ctx.dry_run {
        return Ok(result);
    }
    if crate::platform::exists(&skill_dir) {
        crate::platform::fs::remove_dir_all(&skill_dir).map_err(|e| io_error(&skill_dir, e))?;
    }
    if lock.remove(&name).is_some() {
        lock.save(&ctx.config_dir)?;
    }
    if external {
        edit_manifest(ctx, |skills| {
            forget_remote_skill(skills, &origin, &upstream_name, &remaining);
            Ok(())
        })?;
    }
    forget_status(ctx, &name);
    commit(
        ctx,
        actor.as_ref(),
        &format!("feat(skills): remove skill {name}"),
    )?;
    Ok(result)
}

fn forget_status(ctx: &mut Context, name: &str) {
    let mut cache = StatusCache::load(&ctx.state_dir);
    if cache.skills.remove(name).is_some() {
        let _ = cache.save(&ctx.state_dir);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn contained_skill_file_prevents_escape_and_symlinks() {
        let root = tempfile::TempDir::new().unwrap();
        let skills = root.path().join("skills");
        let my_skill = skills.join("test-skill");
        std::fs::create_dir_all(&my_skill).unwrap();
        std::fs::write(my_skill.join("SKILL.md"), "name: test-skill").unwrap();

        // Safe relative path works
        assert!(contained_skill_file(&skills, "test-skill", "SKILL.md").is_ok());
        assert!(contained_skill_file(&skills, "test-skill", "sub/file.txt").is_ok());

        // Traversal attempts fail
        assert!(contained_skill_file(&skills, "test-skill", "../other.txt").is_err());
        assert!(contained_skill_file(&skills, "test-skill", "/etc/passwd").is_err());
        assert!(contained_skill_file(&skills, "test-skill", "sub/../../escape.txt").is_err());

        // Symlink pointing outside escapes
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        #[cfg(unix)]
        {
            let sym = my_skill.join("link_outside");
            std::os::unix::fs::symlink(&outside, &sym).unwrap();
            assert!(contained_skill_file(&skills, "test-skill", "link_outside").is_err());
        }
    }
    use super::*;

    #[cfg(unix)]
    #[test]
    fn contained_skill_file_rejects_symlinked_skill_dirs_and_dangling_links() {
        let root = tempfile::TempDir::new().unwrap();
        let skills = root.path().join("skills");
        let skill = skills.join("my-skill");
        std::fs::create_dir_all(&skill).unwrap();
        // A skill directory that is a symlink to `/` must not make everything pass.
        std::os::unix::fs::symlink("/", skills.join("esc")).unwrap();
        for rel in ["etc/passwd", "nonexistent-file"] {
            let err = contained_skill_file(&skills, "esc", rel).unwrap_err();
            assert!(matches!(err, MusterError::Usage(_)), "{rel}: {err:?}");
        }
        // A dangling leaf symlink is refused too.
        std::os::unix::fs::symlink("/nonexistent", skill.join("dangling")).unwrap();
        let err = contained_skill_file(&skills, "my-skill", "dangling").unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");
        // An intermediate directory symlink is refused.
        std::os::unix::fs::symlink("/", skill.join("dir")).unwrap();
        let err = contained_skill_file(&skills, "my-skill", "dir/etc/passwd").unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");
        // Traversal to a nonexistent target is a usage error, not an I/O error.
        let err = contained_skill_file(&skills, "my-skill", "../../nope").unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");
    }

    #[test]
    fn write_skill_refuses_paths_outside_the_skills_dir() {
        let root = tempfile::TempDir::new().unwrap();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        let ok = BTreeMap::from([("refs/a.md".to_string(), "x".to_string())]);
        for name in ["../escape", "a/b", "..", ""] {
            assert!(write_skill(&skills, name, &ok).is_err(), "{name:?}");
        }
        for rel in ["../../escape.md", "/etc/passwd", "a/../../b", "a\\b", ""] {
            let files = BTreeMap::from([(rel.to_string(), "x".to_string())]);
            assert!(write_skill(&skills, "good", &files).is_err(), "{rel:?}");
        }
        assert!(!root.path().join("escape.md").exists());
        // A rejected file set leaves an existing skill untouched.
        assert!(!skills.join("good").exists());
        write_skill(&skills, "good", &ok).unwrap();
        assert_eq!(
            std::fs::read_to_string(skills.join("good/refs/a.md")).unwrap(),
            "x"
        );
    }

    #[test]
    fn source_name_defaults_from_url() {
        assert_eq!(
            source_name_from_url("https://github.com/anthropics/skills.git"),
            "anthropics-skills"
        );
        assert_eq!(
            source_name_from_url("https://github.com/mattpocock/skills"),
            "mattpocock-skills"
        );
        assert_eq!(
            source_name_from_url("git@github.com:org/My_Skills"),
            "org-my-skills"
        );
        assert_eq!(
            source_name_from_url("ssh://git@github.com/vercel-labs/agent-skills.git"),
            "vercel-labs-agent-skills"
        );
        assert_eq!(
            source_name_from_url("https://gitlab.com/org-a/team/skills.git"),
            "org-a-team-skills"
        );
        assert_eq!(
            source_name_from_url("https://gitlab.com/org-b/team/skills.git"),
            "org-b-team-skills"
        );
        assert_eq!(
            source_name_from_url("anthropics/skills"),
            "anthropics-skills"
        );
        assert_eq!(
            source_name_from_url("file:///tmp/work/org-a/skills"),
            "org-a-skills"
        );
        assert_eq!(
            source_name_from_url("file:///tmp/work/org-b/skills"),
            "org-b-skills"
        );
        assert_eq!(source_name_from_url("file:///tmp/.tmpAbC"), "tmpabc");
        assert_eq!(source_name_from_url("file:///tmp/caféabc"), "caf-abc");
        assert_eq!(source_name_from_url("file:///tmp/café.GIT"), "caf");
        assert_eq!(
            source_name_from_url("/tmp/upstream/local-skill-repo"),
            "upstream-local-skill-repo"
        );
        assert_eq!(
            source_name_from_url("https://example.com/skills.git"),
            "skills"
        );
        assert_eq!(source_name_from_url(""), "upstream");
    }

    #[test]
    fn parse_github_shorthand_expands_valid_inputs_and_rejects_unsafe_ones() {
        assert_eq!(
            parse_github_shorthand("anthropics/skills").unwrap(),
            RemoteTarget {
                url: "https://github.com/anthropics/skills.git".into(),
                inline_skill: None,
            }
        );
        assert_eq!(
            parse_github_shorthand("owner/repo.git").unwrap(),
            RemoteTarget {
                url: "https://github.com/owner/repo.git".into(),
                inline_skill: None,
            }
        );
        assert_eq!(
            parse_github_shorthand("owner/repo@pdf").unwrap(),
            RemoteTarget {
                url: "https://github.com/owner/repo.git".into(),
                inline_skill: Some("pdf".into()),
            }
        );
        assert_eq!(
            parse_github_shorthand("My_Org.1/Agent_Skills@my-skill-2").unwrap(),
            RemoteTarget {
                url: "https://github.com/My_Org.1/Agent_Skills.git".into(),
                inline_skill: Some("my-skill-2".into()),
            }
        );

        for bad in [
            "",
            "plain",
            "../evil",
            "owner/../evil",
            "./repo",
            "-flag/repo",
            "owner/-repo",
            "owner/repo@../bad",
            "owner/repo@-bad",
            "owner/repo@",
            "owner/repo@BadUpper",
            "a/b/c",
            "owner/repo with space",
            "https://github.com/owner/repo",
            "git@github.com:owner/repo",
            "file:///tmp/repo",
            "only@skill",
        ] {
            let err = parse_github_shorthand(bad).unwrap_err();
            assert!(
                matches!(err, MusterError::Usage(_)),
                "{bad:?} must be rejected as usage error, got {err:?}"
            );
        }
    }

    #[test]
    fn resolve_url_param_preserves_full_urls_and_normalizes_shorthand() {
        assert_eq!(
            resolve_url_param("owner/repo").unwrap(),
            RemoteTarget {
                url: "https://github.com/owner/repo.git".into(),
                inline_skill: None,
            }
        );
        assert_eq!(
            resolve_url_param("owner/repo@skill").unwrap(),
            RemoteTarget {
                url: "https://github.com/owner/repo.git".into(),
                inline_skill: Some("skill".into()),
            }
        );
        for full in [
            "https://github.com/anthropics/skills.git",
            "http://example.com/skills.git",
            "ssh://git@github.com/anthropics/skills.git",
            "git@github.com:anthropics/skills.git",
            "file:///tmp/my-repo",
            "/tmp/upstream/local-skill-repo",
        ] {
            assert_eq!(
                resolve_url_param(full).unwrap(),
                RemoteTarget {
                    url: full.into(),
                    inline_skill: None,
                }
            );
        }
        for bad in ["", "-flag/repo", "--upload-pack=evil", "../evil", "a/b/c"] {
            assert!(resolve_url_param(bad).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn shorthand_at_skill_dry_run_expands_url_and_include_without_network() {
        use std::sync::Mutex;

        struct RecordingFetcher {
            seen: Mutex<Vec<SkillRemote>>,
            checkout_dir: PathBuf,
        }

        impl UpstreamFetcher for RecordingFetcher {
            fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError> {
                self.seen.lock().unwrap().push(remote.clone());
                Ok(Checkout {
                    dir: self.checkout_dir.clone(),
                    commit: "deadbeef123456".into(),
                })
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("muster.toml"), "version = 1\n").unwrap();

        let repo_dir = tmp.path().join("fake-checkout");
        let skill_dir = repo_dir.join("skills/skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: skill\ndescription: A skill\nversion: 1.0.0\n---\nBody\n",
        )
        .unwrap();

        let fetcher = RecordingFetcher {
            seen: Mutex::new(Vec::new()),
            checkout_dir: repo_dir,
        };

        let mut ctx = Context::new(crate::context::Globals {
            config: Some(config_dir.clone()),
            dry_run: true,
            quiet: true,
            ..Default::default()
        })
        .unwrap();
        ctx.state_dir = state_dir;
        ctx.is_tty = false;

        let mut params = Params::default();
        params.set("name", Value::from("owner/repo@skill"));
        let result = add_with(&mut ctx, &params, &fetcher).unwrap();

        let seen = fetcher.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].name, "owner-repo");
        assert_eq!(seen[0].url, "https://github.com/owner/repo.git");
        assert_eq!(seen[0].include, vec!["skill".to_string()]);

        assert_eq!(result["source"], "owner-repo");
        assert_eq!(result["url"], "https://github.com/owner/repo.git");
        assert_eq!(result["path"], "skills");
        assert_eq!(result["skills"][0]["name"], "skill");
        assert!(!config_dir.join("skills/skill").exists());
        assert!(!config_dir.join("skills.lock").exists());

        // Combining @skill with --include is rejected.
        let mut conflict = Params::default();
        conflict.set("name", Value::from("owner/repo@skill"));
        conflict.set("include", json!(["other"]));
        let err = add_with(&mut ctx, &conflict, &fetcher).unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn preview_temp_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PreviewTempDir::new().unwrap();
        let mode = std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "preview temp dir must be 0700, got {mode:o}");
        let path = dir.0.clone();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn forget_remote_skill_narrows_include_then_drops_source() {
        let mut doc: DocumentMut =
            "[[remote]]\nname = \"a\"\nurl = \"u\"\ninclude = [\"x\", \"y\"]\n"
                .parse()
                .unwrap();
        forget_remote_skill(doc.as_table_mut(), "a", "x", &["y".into()]);
        assert!(doc.to_string().contains("include = [\"y\"]"), "{doc}");
        forget_remote_skill(doc.as_table_mut(), "a", "y", &[]);
        assert!(!doc.to_string().contains("remote"), "{doc}");
    }

    #[test]
    fn forget_remote_skill_never_widens_the_subscription() {
        // `include` lagged behind the lock: emptying it would follow everything.
        let mut doc: DocumentMut = "[[remote]]\nname = \"a\"\nurl = \"u\"\ninclude = [\"x\"]\n"
            .parse()
            .unwrap();
        forget_remote_skill(doc.as_table_mut(), "a", "x", &["z".into()]);
        assert!(doc.to_string().contains("include = [\"z\"]"), "{doc}");
    }

    #[test]
    fn whole_source_removal_is_excluded_until_imported_again() {
        let mut doc: DocumentMut = "[[remote]]\nname = \"a\"\nurl = \"u\"\n".parse().unwrap();
        for _ in 0..2 {
            forget_remote_skill(doc.as_table_mut(), "a", "x", &["y".into()]);
            assert!(doc.to_string().contains("exclude = [\"x\"]"), "{doc}");
        }
        extend_remote_include(doc.as_table_mut(), "a", &["x".into()]);
        assert!(!doc.to_string().contains("exclude"), "{doc}");
        assert!(!doc.to_string().contains("include"), "{doc}");
    }
}
