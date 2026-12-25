//! Configuration layers and the single seam where they become desired state.
//!
//! Precedence (spec glossary): team -> group -> member -> machine -> project.
//! The team layer is the manifest's own `[agents]`/`[mcp]` (the approved team
//! profile); group, member and machine layers are `[profiles.<name>]` named by
//! `groups.<g>.profile` (groups the machine reads), `members.<m>.profile` (the
//! machine's owner) and `machines.<name>.profile`. The project layer lives in
//! `<project>/.muster/muster.toml` (spec story 29).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::adapters::config::{
    AgentsConfig, AiProvider, AiProviderOverride, McpServer, DEFAULT_INSTRUCTIONS_SOURCE,
};
use crate::errors::MusterError;
use crate::manifest::{self, Manifest, Profile};
use crate::team;

/// Fixed layer precedence, lowest first.
pub const PRECEDENCE: [&str; 5] = ["team", "group", "member", "machine", "project"];

/// Directory, inside a project, that holds its Muster layer.
pub const PROJECT_DIR: &str = ".muster";

/// One configuration layer. `dir` is where its relative paths (instructions
/// source) resolve.
#[derive(Debug, Clone)]
pub struct Layer {
    /// One of [`PRECEDENCE`].
    pub kind: &'static str,
    /// Group, member, machine or project the layer belongs to.
    pub name: String,
    /// Profile providing the layer, if any.
    pub profile: Option<String>,
    pub dir: PathBuf,
    pub agents: AgentsConfig,
    pub mcp: BTreeMap<String, McpServer>,
    pub ai_providers: BTreeMap<String, AiProviderOverride>,
}

impl Layer {
    pub fn from_manifest(
        kind: &'static str,
        name: impl Into<String>,
        dir: &Path,
        manifest: &Manifest,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            profile: None,
            dir: dir.to_path_buf(),
            agents: manifest.agents.clone().unwrap_or_default(),
            mcp: manifest.mcp.clone(),
            ai_providers: manifest
                .ai_providers
                .iter()
                .map(|(id, p)| (id.clone(), p.clone().into()))
                .collect(),
        }
    }

    fn from_profile(
        kind: &'static str,
        name: &str,
        profile: &str,
        dir: &Path,
        p: &Profile,
    ) -> Self {
        Self {
            kind,
            name: name.to_string(),
            profile: Some(profile.to_string()),
            dir: dir.to_path_buf(),
            agents: p.agents.clone().unwrap_or_default(),
            mcp: p.mcp.clone(),
            ai_providers: p.ai_providers.clone(),
        }
    }
}

/// Merged layers: what the adapters render.
#[derive(Debug, Clone)]
pub struct Merged {
    pub agents: AgentsConfig,
    pub toggles: Vec<(&'static str, crate::adapters::config::Toggles)>,
    pub mcp: BTreeMap<String, McpServer>,
    pub ai_providers: BTreeMap<String, AiProvider>,
    /// Directory the instructions source resolves against (the layer that
    /// declared `[agents.instructions]`, else the first layer).
    pub instructions_dir: PathBuf,
    /// Directory the skills source resolves against (the layer that declared
    /// `[agents.skills]`, else the first layer).
    pub skills_dir: PathBuf,
    /// Directory the subagents source resolves against (the layer that
    /// declared `[agents.subagents]`, else the first layer).
    pub subagents_dir: PathBuf,
    /// `[agents.skills.customize.*]` merged by skill name across layers.
    pub customize: BTreeMap<String, crate::adapters::config::SkillCustomization>,
    /// Layer directories (deduplicated, lowest precedence first) whose
    /// `skill-overlays/<name>/` folders overlay skills.
    pub overlay_roots: Vec<PathBuf>,
}

/// The groups that add a layer (their profile is declared), with the recipients
/// that read each one. Expanding a group's readers costs far more than the rest
/// of the selection, so callers that go through the whole fleet build this once.
pub struct GroupProfiles<'m>(Vec<(&'m str, &'m Option<String>, BTreeSet<String>)>);

impl<'m> GroupProfiles<'m> {
    pub fn new(manifest: &'m Manifest) -> Self {
        Self(
            manifest
                .groups
                .iter()
                .filter(|(_, group)| {
                    group
                        .profile
                        .as_ref()
                        .is_some_and(|p| manifest.profiles.contains_key(p))
                })
                .map(|(name, group)| {
                    let readers = team::group_recipients(manifest, name);
                    (name.as_str(), &group.profile, readers.into_iter().collect())
                })
                .collect(),
        )
    }
}

/// Layers rendered into `machine`'s user-scope files, lowest precedence
/// first: team, then the profiles of its groups, member and machine.
/// Profiles not declared under `[profiles]` are skipped (`status` reports them).
pub fn global_layers(config_dir: &Path, manifest: &Manifest, machine: Option<&str>) -> Vec<Layer> {
    global_layers_in(config_dir, manifest, &GroupProfiles::new(manifest), machine)
}

/// [`global_layers`] with the groups of `manifest` already expanded.
pub fn global_layers_in(
    config_dir: &Path,
    manifest: &Manifest,
    groups: &GroupProfiles,
    machine: Option<&str>,
) -> Vec<Layer> {
    let mut layers = vec![Layer::from_manifest("team", "team", config_dir, manifest)];
    let Some((machine, entry)) = machine.and_then(|m| manifest.machines.get_key_value(m)) else {
        return layers;
    };
    let mut push = |kind, name: &str, profile: &Option<String>| {
        if let Some((pname, p)) = profile
            .as_ref()
            .and_then(|p| manifest.profiles.get_key_value(p))
        {
            layers.push(Layer::from_profile(kind, name, pname, config_dir, p));
        }
    };
    for (name, profile, readers) in &groups.0 {
        if readers.contains(&entry.recipient) {
            push("group", name, profile);
        }
    }
    if let Some(member) = team::owner_of(manifest, machine) {
        let profile = manifest
            .members
            .get(&member)
            .and_then(|m| m.profile.clone());
        push("member", &member, &profile);
    }
    push("machine", machine, &entry.profile);
    layers
}

/// Effective user-scope configuration for this machine.
pub fn global_merge(config_dir: &Path, state_dir: &Path, manifest: &Manifest) -> Merged {
    merge(&global_layers(
        config_dir,
        manifest,
        crate::machine::load_name(state_dir).as_deref(),
    ))
}

/// Fingerprint of everything the team approved for `machine` (its merged
/// layers and the shared instructions). Stable across versions and platforms
/// (FNV-1a over canonical JSON), so machines compare digests through the repo.
pub fn digest(config_dir: &Path, manifest: &Manifest, machine: &str) -> String {
    digest_in(config_dir, manifest, &GroupProfiles::new(manifest), machine)
}

/// [`digest`] with the groups of `manifest` already expanded.
pub fn digest_in(
    config_dir: &Path,
    manifest: &Manifest,
    groups: &GroupProfiles,
    machine: &str,
) -> String {
    let merged = merge(&global_layers_in(
        config_dir,
        manifest,
        groups,
        Some(machine),
    ));
    let instructions = merged
        .instructions_path()
        .ok()
        .and_then(|(path, _)| crate::platform::fs::read_to_string(path).ok());
    let mut canonical = serde_json::json!({
        "agents": merged.agents,
        "toggles": merged.toggles,
        "mcp": merged.mcp,
        "providers": merged.ai_providers,
        "instructions": instructions,
    });
    if manifest.registers_builtin_mcp() && !merged.mcp.contains_key(super::BUILTIN_MCP_NAME) {
        canonical["register_builtin_mcp"] = serde_json::Value::Bool(true);
    }
    let hash = canonical
        .to_string()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

/// `plan --explain`: the fixed precedence and the layers that apply.
pub fn explain(layers: &[Layer]) -> serde_json::Value {
    let mut ai_providers = BTreeMap::new();
    for layer in layers {
        let source = serde_json::json!({ "layer": layer.kind, "name": layer.name, "profile": layer.profile });
        for (id, provider) in &layer.ai_providers {
            let fields = ai_providers.entry(id).or_insert_with(BTreeMap::new);
            for (field, present) in [
                ("kind", provider.kind.is_some()),
                ("base_url", provider.base_url.is_some()),
                ("default_model", provider.default_model.is_some()),
                ("key", provider.key.is_some()),
                ("api_key_helper", provider.api_key_helper.is_some()),
            ] {
                if present {
                    fields.insert(field, source.clone());
                }
            }
        }
    }
    let layers: Vec<_> = layers
        .iter()
        .map(|l| serde_json::json!({ "layer": l.kind, "name": l.name, "profile": l.profile }))
        .collect();
    serde_json::json!({ "precedence": PRECEDENCE, "layers": layers, "providers": ai_providers })
}

/// The project layer. Agents read user-scope and project-scope files
/// themselves, so project files hold only this layer.
pub fn project_layers(project: &Path) -> Result<Vec<Layer>, MusterError> {
    let dir = project.join(PROJECT_DIR);
    let path = dir.join(manifest::FILE_NAME);
    let text = crate::platform::fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MusterError::Operational(format!(
                "no project configuration: {} does not exist",
                path.display()
            ))
        } else {
            MusterError::Operational(format!("{}: {e}", path.display()))
        }
    })?;
    let manifest = Manifest::parse(&text, &path.display().to_string())?;
    Ok(vec![Layer::from_manifest(
        "project",
        project.display().to_string(),
        &dir,
        &manifest,
    )])
}

/// Merge layers, lowest precedence first: later scalars and lists replace
/// earlier ones; maps (models, packages, hooks, MCP servers) merge by key.
pub fn merge(layers: &[Layer]) -> Merged {
    let mut agents = AgentsConfig::default();
    let mut mcp = BTreeMap::new();
    let mut ai_providers = BTreeMap::new();
    let mut instructions_dir = layers.first().map(|l| l.dir.clone()).unwrap_or_default();
    let mut skills_dir = instructions_dir.clone();
    let mut subagents_dir = instructions_dir.clone();
    let mut customize: BTreeMap<String, crate::adapters::config::SkillCustomization> =
        BTreeMap::new();
    let mut overlay_roots = Vec::new();
    for layer in layers {
        let over = &layer.agents;
        if over.enabled.is_some() {
            agents.enabled = over.enabled.clone();
        }
        if over.skip_instructions.is_some() {
            agents.skip_instructions = over.skip_instructions.clone();
        }
        if over.instructions.is_some() {
            agents.instructions = over.instructions.clone();
            instructions_dir = layer.dir.clone();
        }
        if let Some(skills) = &over.skills {
            for (name, custom) in &skills.customize {
                let entry = customize.entry(name.clone()).or_default();
                if custom.append.is_some() {
                    entry.append = custom.append.clone();
                }
                // Frontmatter keys merge one by one: a later layer replaces a key.
                entry.frontmatter.extend(custom.frontmatter.clone());
            }
            // A layer with only `customize` entries has no source of its own.
            if !skills.source.is_empty() {
                agents.skills = over.skills.clone();
                skills_dir = layer.dir.clone();
            }
        }
        if !overlay_roots.contains(&layer.dir) {
            overlay_roots.push(layer.dir.clone());
        }
        if over.subagents.is_some() {
            agents.subagents = over.subagents.clone();
            subagents_dir = layer.dir.clone();
        }
        if over.permissions.is_some() {
            agents.permissions = over.permissions.clone();
        }
        agents.models.extend(over.models.clone());
        agents.packages.extend(over.packages.clone());
        agents.ai_providers.extend(over.ai_providers.clone());
        agents.hooks.extend(over.hooks.clone());
        for (adapter, values) in &over.settings {
            agents
                .settings
                .entry(adapter.clone())
                .or_default()
                .extend(values.clone());
        }
        mcp.extend(layer.mcp.clone());
        for (id, provider) in &layer.ai_providers {
            if let Some(current) = ai_providers.get_mut(id) {
                provider.merge_into(current);
            } else if let Some(declared) = provider.declared() {
                ai_providers.insert(id.clone(), declared);
            }
        }
    }
    Merged {
        agents,
        toggles: layers
            .iter()
            .filter_map(|l| l.agents.toggles.clone().map(|t| (l.kind, t)))
            .collect(),
        mcp,
        ai_providers,
        instructions_dir,
        skills_dir,
        subagents_dir,
        customize,
        overlay_roots,
    }
}

impl Merged {
    pub(super) fn mcp_disabled(
        &self,
        name: &str,
        adapter: &crate::adapters::Adapter,
        shared_readers: &[&str],
    ) -> Option<&'static str> {
        self.disabled("mcp", name, adapter.id).or_else(|| {
            if adapter.reads_shared_project_mcp() {
                shared_readers
                    .iter()
                    .find_map(|id| self.disabled("mcp", name, id))
            } else {
                None
            }
        })
    }

    pub fn disabled(&self, kind: &str, name: &str, agent: &str) -> Option<&'static str> {
        let mut disabled = None;
        for (layer, toggles) in &self.toggles {
            for scoped in [false, true] {
                for (items, value) in [(&toggles.disable, true), (&toggles.enable, false)] {
                    for item in items {
                        let Ok((k, n, a)) = crate::adapters::config::parse_toggle(item) else {
                            continue;
                        };
                        if k == kind
                            && n == name
                            && a.is_some() == scoped
                            && a.is_none_or(|a| a == agent)
                        {
                            disabled = value.then_some(*layer);
                        }
                    }
                }
            }
        }
        disabled
    }

    /// Path of the canonical instructions and whether it was declared.
    pub fn instructions_path(&self) -> Result<(PathBuf, bool), MusterError> {
        let declared = self.agents.instructions.as_ref();
        let source = declared.map_or(DEFAULT_INSTRUCTIONS_SOURCE, |i| i.source.as_str());
        let relative = inside_repo(source, "instructions")?;
        Ok((self.instructions_dir.join(relative), declared.is_some()))
    }

    /// Path of the skills directory, when `[agents.skills]` is declared.
    pub fn skills_path(&self) -> Result<Option<PathBuf>, MusterError> {
        match &self.agents.skills {
            Some(skills) => Ok(Some(
                self.skills_dir.join(inside_repo(&skills.source, "skills")?),
            )),
            None => Ok(None),
        }
    }

    /// Path of the subagents directory, when `[agents.subagents]` is declared.
    pub fn subagents_path(&self) -> Result<Option<PathBuf>, MusterError> {
        match &self.agents.subagents {
            Some(subagents) => Ok(Some(
                self.subagents_dir
                    .join(inside_repo(&subagents.source, "subagents")?),
            )),
            None => Ok(None),
        }
    }
}

/// `source` as a relative path that cannot leave the config repository.
fn inside_repo<'s>(source: &'s str, key: &str) -> Result<&'s Path, MusterError> {
    let relative = Path::new(source);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(MusterError::InvalidConfig {
            message: format!("{key} source `{source}` must be a path inside the config repository"),
            path: Some(format!("{}: agents.{key}.source", manifest::FILE_NAME)),
        });
    }
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::config::Hook;
    use crate::manifest::{MemberStatus, Role};

    fn layer(name: &str, toml: &str) -> Layer {
        let m = Manifest::parse(toml, "muster.toml").unwrap();
        Layer::from_manifest("team", name, Path::new(name), &m)
    }

    #[test]
    fn later_layers_win_and_maps_merge_by_key() {
        let base = layer(
            "base",
            "version = 1\n[agents]\nenabled = [\"claude\"]\n[agents.models]\nclaude = \"a\"\ncodex = \"c\"\n[mcp.one]\ncommand = \"x\"\n",
        );
        let top = layer(
            "top",
            "version = 1\n[agents.models]\nclaude = \"b\"\n[agents.hooks.stop]\ncommand = \"s\"\n[agents.instructions]\nsource = \"I.md\"\n[mcp.two]\nurl = \"https://e\"\n",
        );
        let merged = merge(&[base, top]);
        assert_eq!(merged.agents.enabled, Some(vec!["claude".to_string()]));
        assert_eq!(merged.agents.models["claude"], "b");
        assert_eq!(merged.agents.models["codex"], "c");
        assert_eq!(
            merged.agents.hooks["stop"],
            Hook {
                command: "s".into(),
                matcher: None
            }
        );
        assert_eq!(merged.mcp.keys().collect::<Vec<_>>(), vec!["one", "two"]);
        assert_eq!(merged.instructions_dir, PathBuf::from("top"));
    }

    /// Layer selection as it was before [`GroupProfiles`]: it expands every
    /// group for every machine.
    fn reference_layers(manifest: &Manifest, machine: Option<&str>) -> Vec<Layer> {
        let dir = Path::new(".");
        let mut layers = vec![Layer::from_manifest("team", "team", dir, manifest)];
        let Some((machine, entry)) = machine.and_then(|m| manifest.machines.get_key_value(m))
        else {
            return layers;
        };
        let mut push = |kind, name: &str, profile: &Option<String>| {
            if let Some((pname, p)) = profile
                .as_ref()
                .and_then(|p| manifest.profiles.get_key_value(p))
            {
                layers.push(Layer::from_profile(kind, name, pname, dir, p));
            }
        };
        for (name, group) in &manifest.groups {
            if team::group_recipients(manifest, name).contains(&entry.recipient) {
                push("group", name, &group.profile);
            }
        }
        if let Some(member) = team::owner_of(manifest, machine) {
            push(
                "member",
                &member,
                &manifest
                    .members
                    .get(&member)
                    .and_then(|m| m.profile.clone()),
            );
        }
        push("machine", machine, &entry.profile);
        layers
    }

    /// What `Manifest::parse` refused before: the provider checks (the union of
    /// profiles, then the layers of every machine), then `explicit_readers`.
    fn reference_error(manifest: &Manifest) -> Option<String> {
        let required = |id: &str| {
            Some(format!(
                "providers.{id}: kind required on first declaration"
            ))
        };
        let declared: BTreeSet<_> = manifest
            .ai_providers
            .keys()
            .chain(manifest.profiles.values().flat_map(|p| {
                p.ai_providers
                    .iter()
                    .filter(|(_, o)| o.kind.is_some())
                    .map(|(id, _)| id)
            }))
            .collect();
        for profile in manifest.profiles.values() {
            for (id, provider) in &profile.ai_providers {
                if provider.kind.is_none() && !declared.contains(id) {
                    return required(id);
                }
            }
        }
        for machine in
            std::iter::once(None).chain(manifest.machines.keys().map(|m| Some(m.as_str())))
        {
            let mut declared = BTreeSet::new();
            for layer in reference_layers(manifest, machine) {
                for (id, provider) in layer.ai_providers {
                    if provider.kind.is_none() && !declared.contains(&id) {
                        return required(&id);
                    }
                    declared.insert(id);
                }
            }
        }
        let admin = manifest
            .members
            .values()
            .any(|m| m.role == Role::Admin && m.status == MemberStatus::Active);
        (manifest.explicit_readers && !admin).then(|| {
            "`explicit_readers` requires an explicit active admin in `[members]`".to_string()
        })
    }

    /// A manifest from random choices: nested and cyclic groups, readers and
    /// profiles that do not exist, members with several machines, machines
    /// sharing a key, revoked keys, and providers with and without `kind`.
    fn random_manifest(mut pick: impl FnMut(usize) -> usize) -> String {
        use std::fmt::Write;
        fn names(pick: &mut impl FnMut(usize) -> usize, kind: &str, max: usize) -> String {
            let picked: Vec<_> = (0..pick(max))
                .map(|_| format!("\"{kind}{}\"", pick(5)))
                .collect();
            format!("[{}]", picked.join(", "))
        }
        // `p3` and `p4` are never declared.
        fn profile(pick: &mut impl FnMut(usize) -> usize) -> String {
            match pick(6) {
                5 => String::new(),
                n => format!("profile = \"p{n}\"\n"),
            }
        }
        let mut t = String::from("version = 1\n");
        if pick(4) == 0 {
            t += "explicit_readers = true\n";
        }
        writeln!(t, "revoked_recipients = {}", names(&mut pick, "key", 3)).unwrap();
        if pick(3) == 0 {
            // A recovery key that is also a machine's key reads every group.
            writeln!(t, "[recovery]\nrecipient = \"key{}\"", pick(9)).unwrap();
        }
        for id in 0..2 {
            if pick(3) == 0 {
                writeln!(t, "[providers.ai{id}]\nkind = \"openai-compatible\"\nbase_url = \"https://t.invalid\"").unwrap();
            }
        }
        for p in 0..3 {
            writeln!(t, "[profiles.p{p}.agents.models]\nclaude = \"m{p}\"").unwrap();
            for id in 0..2 {
                match pick(5) {
                    0 | 1 => writeln!(t, "[profiles.p{p}.providers.ai{id}]\nkind = \"openai-compatible\"\nbase_url = \"https://p{p}.invalid\"").unwrap(),
                    2 => writeln!(t, "[profiles.p{p}.providers.ai{id}]\ndefault_model = \"d\"").unwrap(),
                    _ => {}
                }
            }
        }
        for m in 0..pick(5) {
            let key = if pick(5) == 0 { pick(5) } else { m };
            write!(t, "[machines.box{m}]\nrecipient = \"key{key}\"\nplatform = \"x\"\nmuster_version = \"0\"\n{}", profile(&mut pick)).unwrap();
        }
        for m in 0..pick(4) {
            let status = ["active", "active", "pending"][pick(3)];
            let role = ["admin", "member"][pick(2)];
            let machines = names(&mut pick, "box", 4);
            write!(t, "[members.who{m}]\nrole = \"{role}\"\nstatus = \"{status}\"\nmachines = {machines}\n{}", profile(&mut pick)).unwrap();
        }
        for g in 0..pick(6) {
            write!(
                t,
                "[groups.g{g}]\n{}[groups.g{g}.readers]\n",
                profile(&mut pick)
            )
            .unwrap();
            for (field, kind) in [
                ("members", "who"),
                ("groups", "g"),
                ("machines", "box"),
                ("recipients", "key"),
            ] {
                writeln!(t, "{field} = {}", names(&mut pick, kind, 3)).unwrap();
            }
        }
        t
    }

    #[test]
    fn selection_and_validation_match_expanding_every_group_for_every_machine() {
        use proptest::prelude::*;
        use std::cell::Cell;
        let (accepted, refused, grouped) = (Cell::new(0), Cell::new(0), Cell::new(0));
        proptest!(ProptestConfig::with_cases(4096), |(choices in prop::collection::vec(any::<usize>(), 160))| {
            let mut choices = choices.into_iter();
            let text = random_manifest(|n| choices.next().unwrap_or(0) % n);
            let manifest: Manifest = toml::from_str(&text).unwrap();

            let parsed = Manifest::parse(&text, "muster.toml").map_err(|e| e.to_string());
            let expected = reference_error(&manifest).map(|message| {
                MusterError::InvalidConfig { message, path: Some("muster.toml".into()) }.to_string()
            });
            let count = if expected.is_some() { &refused } else { &accepted };
            count.set(count.get() + 1);
            prop_assert_eq!(parsed.err(), expected, "{}", text);

            let groups = GroupProfiles::new(&manifest);
            for machine in [None, Some("absent")]
                .into_iter()
                .chain(manifest.machines.keys().map(|m| Some(m.as_str())))
            {
                let old = format!("{:?}", reference_layers(&manifest, machine));
                grouped.set(grouped.get() + usize::from(old.contains("kind: \"group\"")));
                let dir = Path::new(".");
                prop_assert_eq!(&format!("{:?}", global_layers(dir, &manifest, machine)), &old, "{}", text);
                prop_assert_eq!(&format!("{:?}", global_layers_in(dir, &manifest, &groups, machine)), &old, "{}", text);
            }
        });
        // The generator must reach both outcomes and real group layers.
        assert!(
            accepted.get() > 400 && refused.get() > 400 && grouped.get() > 400,
            "{accepted:?} {refused:?} {grouped:?}"
        );
    }

    #[test]
    fn reader_groups_are_expanded_once_and_only_when_they_add_a_layer() {
        let expansions = |f: &mut dyn FnMut()| {
            let before = team::EXPANSIONS.with(std::cell::Cell::get);
            f();
            team::EXPANSIONS.with(std::cell::Cell::get) - before
        };
        let fleet = |profile: &str, provider: &str| {
            let mut t =
                format!("version = 1\n[profiles.dev.agents.models]\nclaude = \"m\"\n{provider}");
            for i in 0..20 {
                t += &format!("[machines.box{i}]\nrecipient = \"key{i}\"\nplatform = \"x\"\nmuster_version = \"0\"\napplied_profile = \"old\"\n");
            }
            for g in 0..6 {
                t += &format!("[groups.g{g}]\n{profile}[groups.g{g}.readers]\nmachines = [\"box1\", \"box{g}\"]\n");
            }
            t
        };
        let kindless = "[providers.gw]\nkind = \"openai-compatible\"\nbase_url = \"https://t.invalid\"\n[profiles.dev.providers.gw]\ndefault_model = \"d\"\n";
        let dir = tempfile::tempdir().unwrap();
        // (group profile, provider override, expansions to load, to compare the fleet)
        for (profile, provider, load, compare) in [
            ("", "", 0, 0),
            ("profile = \"missing\"\n", kindless, 0, 0),
            ("profile = \"dev\"\n", "", 0, 6),
            ("profile = \"dev\"\n", kindless, 6, 6),
        ] {
            let text = fleet(profile, provider);
            let mut manifest = None;
            let loaded =
                expansions(&mut || manifest = Some(Manifest::parse(&text, "muster.toml").unwrap()));
            let compared =
                expansions(&mut || drop(team::drift(dir.path(), manifest.as_ref().unwrap())));
            assert_eq!((loaded, compared), (load, compare), "{profile}{provider}");
        }
    }
}
