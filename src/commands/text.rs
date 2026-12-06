//! Human `--format text` renderings of command results.
//!
//! A handler builds its JSON result as usual and passes it through [`human`]:
//! with `--format json` (and always for MCP and the web API, which force
//! JSON) the result is returned untouched; in text mode it becomes the
//! concise summary below. Renderers never print secret values: they show
//! names, references and counts only.

use serde_json::Value;

use crate::context::Context;
use crate::output::Format;

/// The result itself in JSON mode, its human summary in text mode.
pub(crate) fn human(ctx: &Context, result: Value, render: impl FnOnce(&Value) -> String) -> Value {
    if ctx.format == Format::Text {
        Value::String(render(&result))
    } else {
        result
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn list(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn count(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

fn yes_no(v: &Value) -> &'static str {
    if v.as_bool() == Some(true) {
        "yes"
    } else {
        "no"
    }
}

/// `2026-11-29T11:41:26.16Z` as `2026-11-29 11:41`.
fn short_time(v: &Value) -> String {
    let t = s(v);
    match (t.get(..10), t.get(11..16)) {
        (Some(day), Some(clock)) => format!("{day} {clock}"),
        _ => t.to_string(),
    }
}

/// A URL without the credential it may embed. HTTP(S) user-info is dropped
/// whole (`https://token@host/x` becomes `https://host/x`: tokens are often
/// passed as the user name); other schemes keep the user name and drop only
/// a password (`ssh://git:pw@host/x` becomes `ssh://git@host/x`). scp-like
/// `git@host:path` remotes and plain paths carry no secret and are kept.
pub(crate) fn display_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return url.to_string();
    };
    let (userinfo, host) = (&rest[..at], &rest[at + 1..]);
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return format!("{scheme}://{host}");
    }
    let user = userinfo.split(':').next().unwrap_or_default();
    format!("{scheme}://{user}@{host}")
}

/// [`display_url`] without the query and fragment, where tokens also travel
/// (`https://host/mcp?token=...`). For endpoints shown for reading only.
fn endpoint_url(url: &str) -> String {
    let shown = display_url(url);
    match shown.find(['?', '#']) {
        Some(cut) => format!("{}?…", &shown[..cut]),
        None => shown,
    }
}

/// `word` quoted for a POSIX shell when it needs it, so a printed command
/// can be copied as is.
pub(crate) fn shell_word(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-~".contains(c));
    if safe {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

pub(crate) fn init(r: &Value) -> String {
    let agents = list(&r["detected_agents"]);
    if r["dry_run"] == true {
        return format!(
            "Dry run: would initialize machine '{}' with its config repo at {}. Nothing was \
             written.\n",
            s(&r["machine"]),
            s(&r["config_path"])
        );
    }
    let mut t = format!(
        "Initialized Muster on '{}' ({}).\n",
        s(&r["machine"]["name"]),
        s(&r["machine"]["platform"])
    );
    t.push_str(&format!("Config repo: {}\n", s(&r["config_path"])));
    if agents.is_empty() {
        t.push_str("Detected agents: none\n");
    } else {
        t.push_str(&format!("Detected agents: {}\n", agents.join(", ")));
    }
    if let Some(key) = r["recovery_key"].as_str() {
        t.push_str(
            "\nRecovery key. Muster shows it this once and never stores it. Keep it offline:\n",
        );
        t.push_str(&format!("  {key}\n"));
    } else if let Some(path) = r["recovery_key_file"].as_str() {
        t.push_str(&format!(
            "\nRecovery key written to {path}. Move it offline and delete the local file.\n"
        ));
    }
    t.push_str("\nNext steps:\n");
    t.push_str(
        "  muster sync --remote <git-url>   publish this setup and apply it to the agents\n",
    );
    t.push_str("  muster sync                      apply locally without a Git remote\n");
    t.push_str("  muster ui                        open the local web panel\n");
    t.push_str("\nFor manual control:\n");
    t.push_str("  muster agents apply              write the shared config into each agent\n");
    if !agents.is_empty() {
        t.push_str(
            "  muster skill import --all        import the skills your agents already have\n",
        );
    }
    t
}

// ---------------------------------------------------------------------------
// plan / agents apply
// ---------------------------------------------------------------------------

fn file_line(f: &Value) -> String {
    let mut line = format!("    {:<6} {}", s(&f["action"]), s(&f["path"]));
    if f["private"] == true {
        line.push_str("  (private, contents hidden)");
    }
    if f["drift"] == true {
        line.push_str("  (edited outside muster)");
    }
    line
}

fn changed_files(agent: &Value) -> Vec<&Value> {
    agent["files"]
        .as_array()
        .map(|files| files.iter().filter(|f| f["changed"] == true).collect())
        .unwrap_or_default()
}

/// Approvals, skipped skills and disabled items shared by `plan` and
/// `agents apply`.
fn plan_extras(r: &Value, t: &mut String, approve_with: &str) {
    if let Some(approvals) = r["approvals"].as_array().filter(|a| !a.is_empty()) {
        t.push_str(&format!(
            "Waiting for your approval ({}), review them with `{approve_with}` in a terminal:\n",
            approvals.len()
        ));
        for a in approvals {
            let detail = s(&a["detail"]);
            let detail = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            t.push_str(&format!("  {} {}{detail}\n", s(&a["kind"]), s(&a["name"])));
        }
    }
    let skipped = list(&r["skipped_skills"]);
    if !skipped.is_empty() {
        t.push_str(&format!("Skipped skills: {}\n", skipped.join(", ")));
    }
    if let Some(disabled) = r["disabled"].as_array().filter(|a| !a.is_empty()) {
        t.push_str("Disabled:\n");
        for d in disabled {
            t.push_str(&format!(
                "  {} {} for {} ({} layer)\n",
                s(&d["kind"]),
                s(&d["name"]),
                s(&d["agent"]),
                s(&d["layer"])
            ));
        }
    }
}

pub(crate) fn plan(r: &Value) -> String {
    let mut t = String::new();
    let changes = r["changes"].as_u64().unwrap_or_default();
    let has_approvals = count(&r["approvals"]) > 0;
    let agents = r["agents"].as_array().cloned().unwrap_or_default();
    let failed: Vec<&Value> = agents.iter().filter(|a| a["status"] == "failed").collect();
    if changes == 0 && !has_approvals && failed.is_empty() {
        t.push_str("No changes planned; already converged.\n");
    } else {
        let touched = agents.iter().filter(|a| a["status"] == "planned").count();
        t.push_str(&format!(
            "Planned: {changes} change(s) across {touched} agent(s). Nothing was written; \
             `muster sync` applies them.\n"
        ));
    }
    for install in r["installs"].as_array().into_iter().flatten() {
        t.push_str(&format!(
            "  install {} {}\n",
            s(&install["agent"]),
            s(&install["version"])
        ));
    }
    let mut diffs = Vec::new();
    let mut section = |title: String, files: Vec<&Value>, t: &mut String| {
        if files.is_empty() {
            return;
        }
        t.push_str(&format!("{title}\n"));
        for f in files {
            t.push_str(&format!("{}\n", file_line(f)));
            if f["private"] != true {
                if let Some(diff) = f["diff"].as_str().filter(|d| !d.is_empty()) {
                    diffs.push(diff.to_string());
                }
            }
        }
    };
    for agent in &agents {
        let files = changed_files(agent);
        section(
            format!("{}: {} file(s)", s(&agent["id"]), files.len()),
            files,
            &mut t,
        );
    }
    let dotfiles: Vec<&Value> = r["files"]
        .as_array()
        .map(|files| files.iter().filter(|f| f["changed"] == true).collect())
        .unwrap_or_default();
    section(
        format!("files: {} file(s)", dotfiles.len()),
        dotfiles,
        &mut t,
    );
    for agent in &failed {
        t.push_str(&format!(
            "{} failed: {}\n",
            s(&agent["id"]),
            s(&agent["error"])
        ));
    }
    plan_extras(r, &mut t, "muster sync");
    if let Some(explain) = r.get("explain").filter(|e| e.is_object()) {
        t.push_str(&format!(
            "Layer precedence (lowest first): {}\n",
            list(&explain["precedence"]).join(" < ")
        ));
        for layer in explain["layers"].as_array().into_iter().flatten() {
            let profile = layer["profile"]
                .as_str()
                .map(|p| format!(" (profile {p})"))
                .unwrap_or_default();
            t.push_str(&format!(
                "  {} {}{profile}\n",
                s(&layer["layer"]),
                s(&layer["name"])
            ));
        }
    }
    if !diffs.is_empty() {
        t.push_str("\nDiff (secret values redacted):\n");
        for diff in diffs {
            t.push_str(&diff);
            if !diff.ends_with('\n') {
                t.push('\n');
            }
        }
    }
    t
}

pub(crate) fn agents_apply(r: &Value) -> String {
    let mut t = String::new();
    let agents = r["agents"].as_array().cloned().unwrap_or_default();
    if r["applied"] == true {
        t.push_str(&format!(
            "Applied generation {}: {} change(s).\n",
            r["generation"].as_u64().unwrap_or_default(),
            r["changes"].as_u64().unwrap_or_default()
        ));
    } else if r["dry_run"] == true {
        t.push_str(&format!(
            "Dry run: {} change(s) would be applied. Nothing was written.\n",
            r["changes"].as_u64().unwrap_or_default()
        ));
    } else {
        t.push_str("Nothing to apply; already converged.\n");
    }
    for agent in &agents {
        let files = changed_files(agent);
        if agent["status"] == "failed" {
            t.push_str(&format!(
                "  {}: failed: {}\n",
                s(&agent["id"]),
                s(&agent["error"])
            ));
        } else if !files.is_empty() {
            t.push_str(&format!(
                "  {}: {} file(s) {}\n",
                s(&agent["id"]),
                files.len(),
                s(&agent["status"])
            ));
        }
    }
    plan_extras(r, &mut t, "muster agents apply");
    t
}

// ---------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------

/// `ran`: whether `--fix` ran the repairs (otherwise they are only offered).
pub(crate) fn doctor(r: &Value, ran: bool) -> String {
    let summary = &r["summary"];
    let errors = summary["errors"].as_u64().unwrap_or_default();
    let warnings = summary["warnings"].as_u64().unwrap_or_default();
    let mut t = format!(
        "Doctor: {} ({errors} error(s), {warnings} warning(s), {} info)\n",
        s(&r["status"]),
        summary["info"].as_u64().unwrap_or_default()
    );
    for check in r["checks"].as_array().into_iter().flatten() {
        t.push_str(&format!(
            "  {:<8} {}\n",
            s(&check["status"]),
            s(&check["name"])
        ));
    }
    let fixes = r["fixes"].as_array().cloned().unwrap_or_default();
    if !fixes.is_empty() {
        if ran {
            t.push_str("Repairs:\n");
        } else {
            t.push_str("Repairs available with `muster doctor --fix`:\n");
        }
        for f in &fixes {
            let kind = if f["destructive"] == true {
                "asks first"
            } else {
                "safe"
            };
            let outcome = if !ran {
                String::new()
            } else if let Some(e) = f["error"].as_str() {
                format!(", failed: {e}")
            } else if f["applied"] == true {
                ", done".into()
            } else {
                ", not applied".into()
            };
            t.push_str(&format!("  {} ({kind}{outcome})\n", s(&f["action"])));
        }
    }
    if errors + warnings > 0 {
        t.push_str("Each problem and its fix hint is listed below.\n");
    }
    t
}

// ---------------------------------------------------------------------------
// enroll / join / approve
// ---------------------------------------------------------------------------

pub(crate) fn enroll(r: &Value, has_remote: bool) -> String {
    let name = s(&r["machine"]);
    if r["dry_run"] == true {
        return format!(
            "Dry run: would create an enrollment request for '{name}'. Nothing was written.\n"
        );
    }
    let mut t = format!("Enrollment request created for '{name}' (pending approval).\n");
    let kept = r["approvals_preserved"].as_u64().unwrap_or_default();
    if kept > 0 {
        t.push_str(&format!(
            "Kept the existing request and its {kept} approval(s).\n"
        ));
    }
    if let Some(id) = r["proposal"].as_str() {
        t.push_str(&format!("Sent to Muster Cloud as proposal {id}.\n"));
    } else if r["pushed"] == true {
        t.push_str("Pushed to the fleet remote: yes\n");
    } else if has_remote {
        t.push_str(
            "Pushed to the fleet remote: no. The request is saved here; run `muster sync \
             --push` once the remote is reachable.\n",
        );
    } else {
        t.push_str(
            "Pushed to the fleet remote: no. This config repo has no remote, so the approving \
             machine cannot see the request yet.\n",
        );
    }
    t.push_str(&format!(
        "Next: run `muster approve {name}` on an enrolled machine, then `muster sync` here.\n"
    ));
    t
}

pub(crate) fn join(r: &Value) -> String {
    let name = s(&r["machine"]);
    let remote = display_url(s(&r["remote"]));
    if r["dry_run"] == true {
        return format!(
            "Dry run: would pull the fleet from {remote}, pin its signer and request enrollment \
             as '{name}'. Nothing was written.\n"
        );
    }
    let mut t = format!("Joined the fleet at {remote}.\n");
    if let Some(fp) = r["signer_fingerprint"].as_str() {
        t.push_str(&format!("Pinned fleet signer: {fp}\n"));
    }
    if r["status"] == "member" {
        t.push_str(&format!(
            "This machine is already the fleet member '{name}'; no enrollment request needed.\n"
        ));
    } else {
        t.push_str(&format!(
            "Enrollment request created for '{name}' (pending approval).\n"
        ));
        if r["pushed"] == true {
            t.push_str("Pushed to the fleet remote: yes\n");
        } else {
            t.push_str(
                "Pushed to the fleet remote: no. The request is saved here; run `muster sync \
                 --push` once the remote is reachable.\n",
            );
        }
    }
    for step in list(&r["next"]) {
        t.push_str(&format!("Next: {step}\n"));
    }
    t
}

/// `muster join <invitation link>` once the machine is approved and synced.
pub(crate) fn joined_by_invite(r: &Value) -> String {
    let member = s(&r["member"]);
    let machine = s(&r["machine"]);
    if r["status"] != "active" {
        return join(r);
    }
    let mut t = format!("Done. You are in the team as '{member}' on machine '{machine}'.\n");
    let agents = list(&r["agents"]);
    if agents.is_empty() {
        t.push_str("No agent needed changes.\n");
    } else {
        t.push_str(&format!("Agents configured: {}\n", agents.join(", ")));
    }
    let secrets = list(&r["secrets"]);
    if secrets.is_empty() {
        t.push_str("Secrets you can use: none yet\n");
    } else {
        t.push_str(&format!(
            "Secrets you can use ({}): {}\n",
            secrets.len(),
            secrets.join(", ")
        ));
    }
    t.push_str("Open your agent as usual; Muster keeps this machine in sync with `muster sync`.\n");
    t
}

/// `muster invite` result.
pub(crate) fn invite(r: &Value) -> String {
    let member = s(&r["member"]);
    let mut t = String::new();
    for machine in list(&r["approved"]) {
        t.push_str(&format!("✓ {member} joined with machine '{machine}'.\n"));
    }
    if count(&r["approved"]) == 0 {
        t.push_str(&format!(
            "Invitation for '{member}' is open until {}.\n",
            short_time(&r["expires_at"])
        ));
        if r["waited"] == true {
            t.push_str(
                "Nobody used it while this command waited. It still works: when they open it, \
                 any `muster sync` on this machine approves them.\n",
            );
        }
    }
    t
}

pub(crate) fn approve(r: &Value, dry_run: bool) -> String {
    let received = r["approvals_received"].as_u64().unwrap_or_default();
    let required = r["approvals_required"].as_u64().unwrap_or_default();
    if dry_run && r["status"] == "pending" {
        let name = s(&r["machine"]);
        return format!(
            "Dry run: your approval for '{name}' would make {received} of {required} required \
             approvals. Nothing was written.\n"
        );
    }
    if dry_run || r["dry_run"] == true {
        let groups = list(&r["groups"]);
        let groups = if groups.is_empty() {
            "no secret groups".to_string()
        } else {
            format!("secret groups {}", groups.join(", "))
        };
        return format!(
            "Dry run: would approve '{}' and re-encrypt {groups}. Nothing was written.\n",
            s(&r["machine"])
        );
    }
    if r["status"] == "pending" {
        let name = s(&r["machine"]);
        return format!(
            "Recorded your approval for '{name}': {received} of {required} required approvals.\n\
             Next: another admin runs `muster approve {name}`.\n"
        );
    }
    let name = s(&r["approved"]);
    if let Some(fingerprint) = r["signing_key_fingerprint"].as_str() {
        return format!(
            "Approved the signing key of '{name}' ({fingerprint}); it can now change the fleet.\n\
             Next: run `muster sync` on '{name}'.\n"
        );
    }
    let mut t = format!("Approved '{name}'; it is now an active fleet member.\n");
    if required > 1 {
        t.push_str(&format!("Approvals: {received} of {required}.\n"));
    }
    let groups = list(&r["reencrypted_groups"]);
    if groups.is_empty() {
        t.push_str("No secret groups needed re-encryption.\n");
    } else {
        t.push_str(&format!(
            "Re-encrypted secret groups for it: {}\n",
            groups.join(", ")
        ));
    }
    if r["break_glass"] == true {
        t.push_str("Approved with the recovery key.\n");
    }
    t.push_str(&format!("Next: run `muster sync` on '{name}'.\n"));
    t
}

// ---------------------------------------------------------------------------
// trust show
// ---------------------------------------------------------------------------

pub(crate) fn trust_show(r: &Value, remote: Option<&str>) -> String {
    let status = s(&r["status"]);
    let meaning = match status {
        "verified" => "the repo's signed fleet state checks out against this machine's pin",
        "pending_signatures" => "a governance change is waiting for admin co-signatures",
        "legacy_uninitialized" => "this repo has no signed fleet state yet",
        _ => "the signed fleet state did not verify; see the warning below",
    };
    let mut t = format!("Fleet trust: {status} ({meaning})\n");
    let state = &r["fleet_state"];
    let signer = state["signer_fingerprint"].as_str();
    if state.is_object() {
        t.push_str(&format!("  Epoch:          {}\n", state["epoch"]));
        t.push_str(&format!("  Signer:         {}\n", signer.unwrap_or("?")));
        if state["signature_valid"] != true {
            t.push_str("  Signature:      INVALID\n");
        }
    }
    let pin = &r["trust_pin"];
    if pin.is_object() {
        t.push_str(&format!(
            "  Pinned state:   {} (epoch {})\n",
            s(&pin["payload_hash"]),
            pin["epoch"]
        ));
        t.push_str(&format!(
            "  Admin keys:     {}\n",
            pin["admins"]
                .as_array()
                .map(|a| a.iter().map(|k| s(&k["fingerprint"])).collect::<Vec<_>>())
                .unwrap_or_default()
                .join(", ")
        ));
    } else {
        t.push_str("  Pinned state:   none (this machine has not pinned a fleet)\n");
    }
    match (remote, signer) {
        (Some(remote), Some(fp)) if status == "verified" => {
            t.push_str("\nTo add another machine to this fleet, run this on it:\n");
            t.push_str(&format!(
                "  muster join {} --expect-signer {fp}\n",
                shell_word(&display_url(remote))
            ));
        }
        (None, Some(_)) if status == "verified" => t.push_str(
            "\nThis fleet has no Git remote yet. Publish it with `muster sync --remote \
             <git-url>`, then run `muster trust show` again for the command that joins another \
             machine.\n",
        ),
        _ => {}
    }
    t
}

// ---------------------------------------------------------------------------
// skill list, history, schedule status, mcp-server list, profile list,
// provider list
// ---------------------------------------------------------------------------

pub(crate) fn skill_list(r: &Value) -> String {
    let skills = r["skills"].as_array().cloned().unwrap_or_default();
    let mut t = String::new();
    if skills.is_empty() {
        t.push_str(
            "No skills in the config repo yet. Add one with `muster skill add <path-or-url>`.\n",
        );
    } else {
        t.push_str(&format!("Skills ({}):\n", skills.len()));
        for sk in &skills {
            let mut flags = Vec::new();
            if sk["enabled"] != true {
                flags.push("disabled");
            }
            if sk["customized"] == true {
                flags.push("customized");
            }
            if sk["modified"] == true {
                flags.push("modified");
            }
            if sk["missing"] == true {
                flags.push("missing");
            }
            if sk["needs_attention"] == true {
                flags.push("needs attention");
            }
            let version = sk["version"]
                .as_str()
                .map(|v| format!(" {v}"))
                .unwrap_or_default();
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", flags.join(", "))
            };
            t.push_str(&format!(
                "  {}{version}  {}  from {}{flags}\n",
                s(&sk["name"]),
                s(&sk["status"]),
                s(&sk["origin"])
            ));
        }
    }
    let unmanaged = r["unmanaged"].as_array().cloned().unwrap_or_default();
    if !unmanaged.is_empty() {
        let names: Vec<&str> = unmanaged.iter().map(|u| s(&u["name"])).collect();
        t.push_str(&format!(
            "Found in agent folders but not managed: {} (import them with `muster skill import \
             --all`)\n",
            names.join(", ")
        ));
    }
    for source in r["sources"].as_array().into_iter().flatten() {
        t.push_str(&format!(
            "Source {}: {}\n",
            s(&source["name"]),
            display_url(s(&source["url"]))
        ));
    }
    t.push_str(&format!(
        "Auto-update: {}\n",
        if r["auto_update"] == true {
            "on"
        } else {
            "off"
        }
    ));
    t
}

pub(crate) fn history(r: &Value) -> String {
    const SHOWN: usize = 10;
    let mut t = String::new();
    let generations = r["generations"].as_array().cloned().unwrap_or_default();
    if generations.is_empty() {
        t.push_str("Generations: none yet (`muster sync` creates the first one).\n");
    } else {
        t.push_str("Generations (restore one with `muster rollback <n>`):\n");
        for g in generations.iter().rev().take(SHOWN) {
            let rollback = g["rollback_of"]
                .as_u64()
                .map(|n| format!(", rollback of {n}"))
                .unwrap_or_default();
            t.push_str(&format!(
                "  #{:<4} {}  {}{rollback}  {} file(s)\n",
                g["number"].as_u64().unwrap_or_default(),
                short_time(&g["created_at"]),
                s(&g["kind"]),
                count(&g["files"])
            ));
        }
    }
    let events = r["events"].as_array().cloned().unwrap_or_default();
    if events.is_empty() {
        t.push_str("Events: none recorded on this machine.\n");
    } else {
        t.push_str("Recent events:\n");
        for e in events.iter().rev().take(SHOWN) {
            let actor = e["actor"]
                .as_str()
                .map(|a| format!(" by {a}"))
                .unwrap_or_default();
            t.push_str(&format!(
                "  {}  {} {}{actor}\n",
                short_time(&e["at"]),
                s(&e["action"]),
                s(&e["subject"])
            ));
        }
    }
    let commits = r["commits"].as_array().cloned().unwrap_or_default();
    if commits.is_empty() {
        t.push_str("Config repo commits: none.\n");
    } else {
        t.push_str("Recent config repo commits:\n");
        for c in commits.iter().take(SHOWN) {
            // A commit trailer is only a claim until a signature verifies it.
            let actor = match (c["muster_actor"].as_str(), c["verified"] == true) {
                (Some(a), true) => format!(" (by {a}, verified)"),
                (Some(a), false) => format!(" (claims {a}, not verified)"),
                (None, _) => String::new(),
            };
            t.push_str(&format!(
                "  {}  {}  {}{actor}\n",
                s(&c["short_commit"]),
                short_time(&c["committed_at"]),
                s(&c["subject"])
            ));
        }
    }
    let hidden = generations.len().saturating_sub(SHOWN)
        + events.len().saturating_sub(SHOWN)
        + commits.len().saturating_sub(SHOWN);
    if hidden > 0 {
        t.push_str(&format!(
            "{hidden} older entries hidden; `muster history --format json` lists them all.\n"
        ));
    }
    t
}

pub(crate) fn schedule_status(r: &Value) -> String {
    if r["enabled"] != true {
        return "Scheduled sync is off. Turn it on with `muster schedule enable`.\n".into();
    }
    let interval = r["interval_minutes"]
        .as_i64()
        .map(|m| format!(", every {m} min"))
        .unwrap_or_default();
    let mut t = format!(
        "Scheduled sync is on ({}{interval}; pulls from the remote: {}).\n",
        s(&r["backend"]),
        yes_no(&r["pull"])
    );
    for f in list(&r["files"]) {
        t.push_str(&format!("  {f}\n"));
    }
    t
}

pub(crate) fn mcp_server_list(r: &Value) -> String {
    let servers = r["servers"].as_array().cloned().unwrap_or_default();
    if servers.is_empty() {
        return "No MCP servers configured. Add one with `muster mcp-server add <name> --command \
                <cmd>` (or `--url <url>`).\n"
            .into();
    }
    let mut t = format!("MCP servers ({}):\n", servers.len());
    for server in &servers {
        let def = &server["server"];
        // Arguments and URL queries can carry tokens: only the command
        // and the argument count, and the URL without its query.
        let target = match def["url"].as_str() {
            Some(url) => endpoint_url(url),
            None => match count(&def["args"]) {
                0 => s(&def["command"]).to_string(),
                n => format!("{} ({n} argument(s))", s(&def["command"])),
            },
        };
        // Only the names: a value may be a secret reference or, in a
        // hand-edited config, a literal.
        let keys = |field: &str| {
            def[field]
                .as_object()
                .filter(|m| !m.is_empty())
                .map(|m| m.keys().cloned().collect::<Vec<_>>().join(", "))
        };
        let mut extra = String::new();
        if let Some(env) = keys("env") {
            extra.push_str(&format!("  env: {env}"));
        }
        if let Some(headers) = keys("headers") {
            extra.push_str(&format!("  headers: {headers}"));
        }
        if server["enabled"] != true {
            extra.push_str("  [disabled]");
        }
        t.push_str(&format!(
            "  {}  {}  {target}{extra}\n",
            s(&server["name"]),
            s(&server["transport"])
        ));
    }
    t
}

pub(crate) fn profile_list(r: &Value) -> String {
    let profiles = r["profiles"].as_array().cloned().unwrap_or_default();
    if profiles.is_empty() {
        return "No profiles defined. Create one with `muster profile set <name> --toml \
                '<toml>'`.\n"
            .into();
    }
    let mut t = format!("Profiles ({}):\n", profiles.len());
    for p in &profiles {
        let used = &p["used_by"];
        let mut uses = Vec::new();
        for (field, label) in [
            ("machines", "machines"),
            ("members", "members"),
            ("groups", "groups"),
        ] {
            let names = list(&used[field]);
            if !names.is_empty() {
                uses.push(format!("{label} {}", names.join(", ")));
            }
        }
        let uses = if uses.is_empty() {
            "not assigned".to_string()
        } else {
            format!("used by {}", uses.join("; "))
        };
        t.push_str(&format!("  {}  {uses}\n", s(&p["name"])));
    }
    t
}

pub(crate) fn provider_list(r: &Value) -> String {
    let providers = r["providers"].as_array().cloned().unwrap_or_default();
    let mut t = String::new();
    if providers.is_empty() {
        t.push_str(
            "No AI providers configured. Add one with `muster provider add <id> --kind <kind>`.\n",
        );
    } else {
        t.push_str(&format!("AI providers ({}):\n", providers.len()));
        for p in &providers {
            let mut line = format!("  {}  {}", s(&p["id"]), s(&p["kind"]));
            if let Some(model) = p["default_model"].as_str() {
                line.push_str(&format!("  model {model}"));
            }
            if let Some(url) = p["base_url"].as_str() {
                line.push_str(&format!("  {}", endpoint_url(url)));
            }
            // `key` is a secret reference, never the key itself.
            if let Some(key) = p["key"].as_str() {
                line.push_str(&format!("  key {key}"));
            }
            let agents = list(&p["agents"]);
            if agents.is_empty() {
                line.push_str("  used by no agent");
            } else {
                line.push_str(&format!("  used by {}", agents.join(", ")));
            }
            t.push_str(&format!("{line}\n"));
        }
    }
    let subscriptions = r["subscriptions"].as_array().cloned().unwrap_or_default();
    if !subscriptions.is_empty() {
        t.push_str("Subscription sign-in:\n");
        for sub in &subscriptions {
            let state = if sub["installed"] != true {
                "not installed"
            } else {
                match sub["logged_in"].as_bool() {
                    Some(true) => "signed in",
                    Some(false) => "not signed in",
                    None => "sign-in state unknown",
                }
            };
            t.push_str(&format!("  {}  {state}\n", s(&sub["agent"])));
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_url_drops_user_info_only_from_scheme_urls() {
        assert_eq!(
            display_url("https://user:tok3n@example.com/fleet.git"),
            "https://example.com/fleet.git"
        );
        assert_eq!(
            display_url("https://tok3n@example.com/a@b"),
            "https://example.com/a@b"
        );
        assert_eq!(
            display_url("git@github.com:me/fleet.git"),
            "git@github.com:me/fleet.git"
        );
        assert_eq!(display_url("/srv/fleet.git"), "/srv/fleet.git");
        assert_eq!(
            display_url("ssh://git@host/fleet.git"),
            "ssh://git@host/fleet.git"
        );
        assert_eq!(
            display_url("ssh://git:pw@host/fleet.git"),
            "ssh://git@host/fleet.git"
        );
        assert_eq!(
            endpoint_url("https://example.com/mcp?token=tok3n"),
            "https://example.com/mcp?…"
        );
        // An `@` in the query or fragment is not user-info.
        for url in [
            "https://example.test?token=abc@sensitive",
            "https://example.test#token=abc@sensitive",
        ] {
            let shown = endpoint_url(url);
            assert_eq!(shown, "https://example.test?…", "{url}");
            assert!(!shown.contains("sensitive"), "{url}");
        }
    }

    #[test]
    fn shell_word_quotes_only_when_needed() {
        assert_eq!(shell_word("/srv/fleet.git"), "/srv/fleet.git");
        assert_eq!(shell_word("git@host:me/f.git"), "git@host:me/f.git");
        assert_eq!(shell_word("/tmp/my fleet.git"), "'/tmp/my fleet.git'");
        assert_eq!(shell_word("/tmp/it's"), "'/tmp/it'\\''s'");
    }

    #[test]
    fn approve_dry_run_never_claims_a_recorded_approval() {
        let r = serde_json::json!({
            "machine": "m2", "status": "pending",
            "approvals_received": 1, "approvals_required": 2,
        });
        let text = approve(&r, true);
        assert!(text.starts_with("Dry run:"), "{text}");
        assert!(!text.contains("Recorded"), "{text}");
        assert!(approve(&r, false).contains("Recorded your approval"));
    }

    #[test]
    fn history_marks_unverified_actor_claims() {
        let r = serde_json::json!({"generations": [], "events": [], "commits": [
            {"short_commit": "abc1234", "committed_at": "2026-01-01T00:00:00Z",
             "subject": "x", "muster_actor": "review", "verified": false}
        ]});
        let text = history(&r);
        assert!(text.contains("claims review, not verified"), "{text}");
        assert!(!text.contains(", verified)"), "{text}");
    }

    #[test]
    fn mcp_server_list_hides_arguments_and_url_queries() {
        let r = serde_json::json!({"servers": [
            {"name": "a", "transport": "stdio", "enabled": true,
             "server": {"command": "tool", "args": ["--token=tok3n"]}},
            {"name": "b", "transport": "remote", "enabled": true,
             "server": {"url": "https://example.com/mcp?token=tok3n"}}
        ]});
        let text = mcp_server_list(&r);
        assert!(!text.contains("tok3n"), "{text}");
        assert!(text.contains("tool (1 argument(s))"), "{text}");
    }

    #[test]
    fn plan_prints_real_multiline_diffs_and_hides_private_files() {
        let r = serde_json::json!({
            "changes": 2,
            "agents": [{"id": "claude", "status": "planned", "files": [
                {"path": "/h/a.md", "action": "add", "changed": true, "private": false,
                 "diff": "--- a/h/a.md\n+++ b/h/a.md\n@@ -0,0 +1 @@\n+hello\n"},
                {"path": "/h/s.json", "action": "add", "changed": true, "private": true,
                 "diff": "<private file added>\n"}
            ]}],
            "approvals": [], "skipped_skills": [], "disabled": [], "installs": [], "files": []
        });
        let text = plan(&r);
        assert!(text.contains("\n+hello\n"), "{text}");
        assert!(!text.contains("\\n"), "{text}");
        assert!(!text.contains("<private file added>"), "{text}");
        assert!(text.contains("(private, contents hidden)"), "{text}");
    }
}
