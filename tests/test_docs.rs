//! Guards that keep documentation, generated references, `llms.txt`,
//! `llms-full.txt`, and `README.md` synchronized with the code.
//!
//! Run `MUSTER_BLESS=1 cargo test --test integration test_docs::` to regenerate
//! `docs/reference/cli.md` and `llms-full.txt`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use muster::adapters;
use muster::registry::{CommandSpec, ParamKind, COMMANDS};
use regex::Regex;

const BLESS_CMD: &str = "MUSTER_BLESS=1 cargo test --test integration test_docs::";
const CLI_REF_REL: &str = "docs/reference/cli.md";
const LLMS_FULL_REL: &str = "llms-full.txt";
const RAW_MAIN_PREFIX: &str = "https://raw.githubusercontent.com/oliveralerubio/muster/main/";

/// Ordered versioned sources concatenated into `llms-full.txt`.
const LLMS_FULL_SOURCES: &[&str] = &[
    "README.md",
    "docs/reference/overview.md",
    CLI_REF_REL,
    "docs/reference/installation.md",
    "docs/reference/import.md",
    "docs/reference/skills.md",
    "docs/reference/subagents.md",
    "docs/reference/providers.md",
    "docs/reference/effective.md",
    "docs/reference/toggles.md",
    "docs/reference/usage.md",
    "docs/agents/muster-for-agents.md",
    "docs/guides/team-mode.md",
    "docs/guides/add-a-machine.md",
    "docs/guides/cloud.md",
    "docs/guides/remote-agents.md",
    "docs/security/verification.md",
    "docs/security/server-isolation.md",
    "docs/security/network.md",
    "docs/security/session-usage.md",
];

/// Sibling-lane guides included in `llms-full.txt` when present on disk.
const LLMS_FULL_OPTIONAL_SOURCES: &[&str] =
    &["docs/guides/updating.md", "docs/guides/releasing.md"];

/// Internal pages under `docs/` that do not need to be linked from `llms.txt`.
const LLMS_TXT_EXEMPT: &[&str] = &[
    "docs/agents/domain.md",
    "docs/agents/issue-tracker.md",
    "docs/agents/triage-labels.md",
    "docs/research/session-transcripts.md",
    "docs/research/agent-credential-brokers.md",
];

static BLESSED: OnceLock<()> = OnceLock::new();

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bless_enabled() -> bool {
    std::env::var_os("MUSTER_BLESS").as_deref() == Some(OsStr::new("1"))
}

/// Regenerate both generated docs once before any test reads them when
/// `MUSTER_BLESS=1` is set, so tests succeed in any order even if generated
/// files were deleted beforehand.
fn maybe_bless_generated_docs() {
    if !bless_enabled() {
        return;
    }
    BLESSED.get_or_init(|| {
        let cli_ref = render_cli_reference();
        write_repo_file(CLI_REF_REL, &cli_ref);
        let llms_full = render_llms_full(&cli_ref);
        write_repo_file(LLMS_FULL_REL, &llms_full);
    });
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {rel}: {e}"))
}

fn write_repo_file(rel: &str, contents: &str) {
    let path = repo_root().join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("failed to create parent directory for {rel}: {e}"));
    }
    fs::write(&path, contents).unwrap_or_else(|e| panic!("failed to write {rel}: {e}"));
}

fn param_kind_label(kind: ParamKind) -> &'static str {
    match kind {
        ParamKind::String => "string",
        ParamKind::Bool => "bool",
        ParamKind::Int => "int",
        ParamKind::List => "list",
        ParamKind::Secret => "secret",
    }
}

/// Escape raw HTML-like angle brackets (and table pipes when requested) outside
/// inline backtick spans so placeholders like `<agent>@<project>` render
/// literally in Markdown instead of being stripped as HTML tags.
fn escape_markdown_inline(text: &str, escape_pipes: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let ticks = i - start;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let close_start = i;
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                    if i - close_start == ticks {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if closed {
                let span = &text[start..i];
                if escape_pipes {
                    out.push_str(&span.replace('\n', " ").replace('|', "\\|"));
                } else {
                    out.push_str(span);
                }
            } else {
                out.push_str(&text[start..start + ticks]);
                i = start + ticks;
            }
        } else {
            let ch = text[i..].chars().next().expect("valid utf8");
            match ch {
                '\n' if escape_pipes => out.push(' '),
                '|' if escape_pipes => out.push_str("\\|"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
            i += ch.len_utf8();
        }
    }
    out
}

/// Generate `docs/reference/cli.md` from `muster::registry::COMMANDS`.
fn render_cli_reference() -> String {
    let mut groups: BTreeMap<&str, Vec<&CommandSpec>> = BTreeMap::new();
    for spec in COMMANDS {
        let top = spec.name.split('.').next().unwrap_or(spec.name);
        groups.entry(top).or_default().push(spec);
    }
    for cmds in groups.values_mut() {
        cmds.sort_by_key(|c| c.name);
    }

    let mut out = String::new();
    out.push_str("# CLI reference\n\n");
    out.push_str(
        "Generated from `muster::registry::COMMANDS`. Run `MUSTER_BLESS=1 cargo test --test integration test_docs::` to regenerate this file after changing commands.\n\n",
    );
    out.push_str(
        "Every ordinary command accepts the global options `--config <PATH>`, `--format text|json`, `--yes`, `--dry-run`, `--quiet`, `--verbose`, `--expect-signer <KEY>`, and `--expect-state <SHA256>`.\n",
    );

    for (group, cmds) in groups {
        out.push_str(&format!("\n## `{group}`\n"));
        for spec in cmds {
            let typed = spec.name.replace('.', " ");
            out.push_str(&format!("\n### `muster {typed}`\n\n"));
            let about = escape_markdown_inline(spec.about.trim(), false);
            out.push_str(&about);
            if !about.ends_with('.') {
                out.push('.');
            }
            out.push_str("\n\n");
            let state = if spec.mutating { "yes" } else { "no" };
            out.push_str(&format!("Changes state: {state}.\n"));

            if spec.params.is_empty() {
                out.push_str("\nParameters: none.\n");
            } else {
                out.push_str("\n| Parameter | Kind | Required | Description |\n");
                out.push_str("|---|---|---|---|\n");
                for param in spec.params {
                    let display = match param.kind {
                        ParamKind::Secret => format!("`{}` (stdin/body)", param.name),
                        _ if param.positional => format!("`<{}>`", param.name),
                        _ => format!("`--{}`", param.name),
                    };
                    let kind = param_kind_label(param.kind);
                    let required = if param.required { "yes" } else { "no" };
                    let desc = escape_markdown_inline(param.about.trim(), true);
                    out.push_str(&format!("| {display} | `{kind}` | {required} | {desc} |\n"));
                }
            }
        }
    }

    out
}

/// Rewrite relative Markdown link targets in `content` (from repo-relative file
/// `source_rel`) so they resolve from the repository root (where `llms-full.txt`
/// lives), skipping fenced and inline code.
fn rewrite_relative_links_to_root(content: &str, source_rel: &str) -> String {
    let root = repo_root();
    let base_dir = root
        .join(source_rel)
        .parent()
        .expect("source has parent")
        .to_path_buf();

    let mut out = String::with_capacity(content.len());
    let mut in_fence: Option<char> = None;

    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(ch) = in_fence {
            if trimmed.starts_with(&ch.to_string().repeat(3)) {
                in_fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            out.push_str(line);
            continue;
        }

        out.push_str(&rewrite_line_links_outside_code(
            line, &base_dir, &root, source_rel,
        ));
    }

    out
}

fn rewrite_link_target(raw_target: &str, base_dir: &Path, root: &Path, source_rel: &str) -> String {
    let trimmed = raw_target.trim();
    let (url_part, rest_suffix) = if trimmed.starts_with('<') && trimmed.ends_with('>') {
        (&trimmed[1..trimmed.len() - 1], "")
    } else if let Some(idx) = trimmed.find(char::is_whitespace) {
        (&trimmed[..idx], &trimmed[idx..])
    } else {
        (trimmed, "")
    };
    if url_part.is_empty()
        || url_part.starts_with("http://")
        || url_part.starts_with("https://")
        || url_part.starts_with("mailto:")
    {
        return raw_target.to_owned();
    }
    if url_part.starts_with('#') {
        return format!("{source_rel}{url_part}{rest_suffix}");
    }
    let (path_part, frag_part) = match url_part.find('#') {
        Some(idx) => (&url_part[..idx], &url_part[idx..]),
        None => (url_part, ""),
    };
    let resolved = normalize_path(&base_dir.join(path_part));
    if let Ok(rel) = resolved.strip_prefix(root) {
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        format!("{rel_posix}{frag_part}{rest_suffix}")
    } else {
        raw_target.to_owned()
    }
}

fn skip_inline_code_at(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'`') {
        return None;
    }
    let mut i = start;
    while i < bytes.len() && bytes[i] == b'`' {
        i += 1;
    }
    let ticks = i - start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let close_start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - close_start == ticks {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn rewrite_line_links_outside_code(
    line: &str,
    base_dir: &Path,
    root: &Path,
    source_rel: &str,
) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = skip_inline_code_at(bytes, i) {
                out.push_str(&line[i..end]);
                i = end;
                continue;
            }
        }
        if bytes[i] == b'[' {
            // Scan label allowing inline code spans like [`install.sh`].
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b']' && bytes[j] != b'\n' {
                if bytes[j] == b'`' {
                    if let Some(end) = skip_inline_code_at(bytes, j) {
                        j = end;
                        continue;
                    }
                }
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b']' && bytes.get(j + 1) == Some(&b'(') {
                let target_start = j + 2;
                let mut k = target_start;
                while k < bytes.len() && bytes[k] != b')' && bytes[k] != b'\n' {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b')' {
                    out.push_str(&line[i..target_start]);
                    let rewritten =
                        rewrite_link_target(&line[target_start..k], base_dir, root, source_rel);
                    out.push_str(&rewritten);
                    out.push(')');
                    i = k + 1;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Generate `llms-full.txt` by concatenating ordered versioned docs under `# <path>` separators.
fn render_llms_full(cli_ref: &str) -> String {
    let root = repo_root();
    let mut sources: Vec<&str> = LLMS_FULL_SOURCES.to_vec();
    for optional in LLMS_FULL_OPTIONAL_SOURCES {
        if root.join(optional).is_file() {
            sources.push(optional);
        }
    }

    let mut out = String::new();
    out.push_str(
        "<!-- Generated by tests/test_docs.rs. Run `MUSTER_BLESS=1 cargo test --test integration test_docs::` to regenerate. -->\n",
    );

    for (idx, rel) in sources.iter().enumerate() {
        let raw_body = if *rel == CLI_REF_REL {
            cli_ref.to_owned()
        } else {
            read_repo_file(rel)
        };
        let body = rewrite_relative_links_to_root(&raw_body, rel);
        if idx > 0 {
            out.push_str("\n---\n");
        }
        out.push_str(&format!("\n# {rel}\n\n"));
        out.push_str(body.trim());
        out.push('\n');
    }

    out
}

fn first_diff_summary(expected: &str, actual: &str) -> String {
    let exp_lines: Vec<&str> = expected.lines().collect();
    let act_lines: Vec<&str> = actual.lines().collect();
    for (i, (e, a)) in exp_lines.iter().zip(act_lines.iter()).enumerate() {
        if e != a {
            return format!(
                "first difference at line {}:\n  expected: {:?}\n  actual:   {:?}",
                i + 1,
                e,
                a
            );
        }
    }
    format!(
        "line count differs: expected {} lines, actual {} lines",
        exp_lines.len(),
        act_lines.len()
    )
}

fn check_or_bless(rel: &str, expected: &str) {
    maybe_bless_generated_docs();
    let path = repo_root().join(rel);
    let actual = fs::read_to_string(&path).ok();
    if actual.as_deref() == Some(expected) {
        return;
    }
    let detail = match actual {
        Some(existing) => first_diff_summary(expected, &existing),
        None => format!("{rel} does not exist"),
    };
    panic!("{rel} is out of date ({detail}).\nRun `{BLESS_CMD}` to regenerate it.");
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_markdown_files(&path, out);
        } else if path.extension().and_then(OsStr::to_str) == Some("md") {
            out.push(path);
        }
    }
}

/// Remove inline code spans (`...`) from a single non-fenced Markdown line.
fn strip_inline_code(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let ticks = i - start;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let close_start = i;
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                    if i - close_start == ticks {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                out.push_str(&line[start..]);
                break;
            }
        } else {
            let ch = line[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Extract Markdown link targets from `content`, skipping fenced and inline code.
fn extract_markdown_links(content: &str) -> Vec<(usize, String)> {
    let re = Regex::new(r"\[[^\]]*\]\(([^)\n]+)\)").expect("valid link regex");
    let mut links = Vec::new();
    let mut in_fence: Option<char> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if let Some(ch) = in_fence {
            if trimmed.starts_with(&ch.to_string().repeat(3)) {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }

        let clean = strip_inline_code(raw_line);
        for cap in re.captures_iter(&clean) {
            let mut target = cap[1].trim();
            if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
                target = &target[1..target.len() - 1];
            } else if let Some((url_part, _title)) = target.split_once(char::is_whitespace) {
                target = url_part;
            }
            if !target.is_empty() {
                links.push((idx + 1, target.to_owned()));
            }
        }
    }
    links
}

/// Compute GitHub-style heading anchors for a Markdown document.
fn extract_heading_anchors(content: &str) -> BTreeSet<String> {
    let link_re = Regex::new(r"\[([^\]]*)\]\([^)]*\)").expect("valid heading link regex");
    let mut anchors = BTreeSet::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut in_fence: Option<char> = None;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(ch) = in_fence {
            if trimmed.starts_with(&ch.to_string().repeat(3)) {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }

        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if hashes == 0 || hashes > 6 || trimmed.as_bytes().get(hashes) != Some(&b' ') {
            continue;
        }
        let heading = trimmed[hashes..].trim().trim_end_matches('#').trim();
        let plain = link_re.replace_all(heading, "$1");
        let mut slug = String::new();
        for ch in plain.chars() {
            if ch == '`' || ch == '*' {
                continue;
            }
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                for lower in ch.to_lowercase() {
                    slug.push(lower);
                }
            } else if ch == ' ' {
                slug.push('-');
            }
        }
        let seen = counts.entry(slug.clone()).or_insert(0);
        let anchor = if *seen == 0 {
            slug
        } else {
            format!("{slug}-{seen}")
        };
        *seen += 1;
        anchors.insert(anchor);
    }

    anchors
}

/// Extract standalone shell command lines from fenced code blocks and inline
/// backtick spans in a Markdown document.
fn extract_code_commands(content: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_fence: Option<char> = None;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if let Some(ch) = in_fence {
            if trimmed.starts_with(&ch.to_string().repeat(3)) {
                in_fence = None;
            } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                commands.push(trimmed.to_owned());
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }

        let bytes = raw_line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let ticks = i - start;
                let inner_start = i;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        let close_start = i;
                        while i < bytes.len() && bytes[i] == b'`' {
                            i += 1;
                        }
                        if i - close_start == ticks {
                            let span = raw_line[inner_start..close_start].trim();
                            if !span.is_empty() {
                                commands.push(span.to_owned());
                            }
                            closed = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    break;
                }
            } else {
                let ch = raw_line[i..].chars().next().expect("valid utf8");
                i += ch.len_utf8();
            }
        }
    }

    commands
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn repo_rel_string(path: &Path) -> String {
    let root = repo_root();
    let rel = path
        .strip_prefix(&root)
        .unwrap_or_else(|_| panic!("path {} is outside repo root", path.display()));
    rel.to_string_lossy().replace('\\', "/")
}

fn parse_install_command() -> String {
    let script = read_repo_file("install.sh");
    let mut lines = script.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed == "# Usage:" {
            for next in lines.by_ref() {
                let Some(comment) = next.trim_start().strip_prefix('#') else {
                    break;
                };
                let cmd = comment.trim();
                if !cmd.is_empty() {
                    return cmd.to_owned();
                }
            }
        }
    }
    panic!("could not find `# Usage:` command in install.sh");
}

#[test]
fn cli_reference_is_up_to_date() {
    let expected = render_cli_reference();
    check_or_bless(CLI_REF_REL, &expected);
}

#[test]
fn llms_full_is_up_to_date() {
    let cli_ref = render_cli_reference();
    let expected = render_llms_full(&cli_ref);
    check_or_bless(LLMS_FULL_REL, &expected);
}

#[test]
fn markdown_links_resolve() {
    maybe_bless_generated_docs();
    let root = repo_root();
    let mut files = vec![
        root.join("README.md"),
        root.join("GLOSSARY.md"),
        root.join("llms.txt"),
        root.join(LLMS_FULL_REL),
    ];
    collect_markdown_files(&root.join("docs"), &mut files);

    let mut anchor_cache: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
    let mut broken = Vec::new();

    for file in files {
        let rel_file = repo_rel_string(&file);
        let content =
            fs::read_to_string(&file).unwrap_or_else(|e| panic!("failed to read {rel_file}: {e}"));
        let base_dir = file.parent().expect("file has parent");

        for (line_no, target) in extract_markdown_links(&content) {
            let (resolved, fragment) = if let Some(rest) = target.strip_prefix(RAW_MAIN_PREFIX) {
                if rel_file != "llms.txt" {
                    continue;
                }
                let (path_part, frag) = match rest.split_once('#') {
                    Some((p, f)) => (p, Some(f)),
                    None => (rest, None),
                };
                (normalize_path(&root.join(path_part)), frag)
            } else if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
            {
                continue;
            } else if let Some(frag) = target.strip_prefix('#') {
                (file.clone(), Some(frag))
            } else {
                let without_query = target.split('?').next().unwrap_or(&target);
                let (path_part, frag) = match without_query.split_once('#') {
                    Some((p, f)) => (p, Some(f)),
                    None => (without_query, None),
                };
                if path_part.is_empty() {
                    continue;
                }
                (normalize_path(&base_dir.join(path_part)), frag)
            };

            if !resolved.starts_with(&root) || !resolved.exists() {
                broken.push(format!("{rel_file}:{line_no}: broken link `{target}`"));
                continue;
            }

            if let Some(frag) = fragment.filter(|f| !f.is_empty()) {
                if resolved.is_file() {
                    let anchors = anchor_cache.entry(resolved.clone()).or_insert_with(|| {
                        let target_text = fs::read_to_string(&resolved).unwrap_or_else(|e| {
                            panic!("failed to read {}: {e}", resolved.display())
                        });
                        extract_heading_anchors(&target_text)
                    });
                    if !anchors.contains(&frag.to_ascii_lowercase()) {
                        broken.push(format!(
                            "{rel_file}:{line_no}: broken anchor `{target}` (no heading matching `#{frag}`)"
                        ));
                    }
                }
            }
        }
    }

    assert!(
        broken.is_empty(),
        "found broken documentation links:\n{}",
        broken.join("\n")
    );
}

#[test]
fn docs_index_lists_every_page_and_has_no_empty_headings() {
    maybe_bless_generated_docs();
    let root = repo_root();
    let docs_dir = root.join("docs");
    let index_path = docs_dir.join("README.md");
    let index_text = read_repo_file("docs/README.md");

    let mut linked: BTreeSet<String> = BTreeSet::new();
    for (_line_no, target) in extract_markdown_links(&index_text) {
        if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with("mailto:")
            || target.starts_with('#')
        {
            continue;
        }
        let path_part = target.split('#').next().unwrap_or(&target);
        let resolved = normalize_path(&docs_dir.join(path_part));
        if resolved.starts_with(&root) {
            linked.insert(repo_rel_string(&resolved));
        }
    }

    let mut all_docs = Vec::new();
    collect_markdown_files(&docs_dir, &mut all_docs);
    let mut missing = Vec::new();
    for doc in all_docs {
        if doc == index_path {
            continue;
        }
        let rel = repo_rel_string(&doc);
        if !linked.contains(&rel) {
            missing.push(rel);
        }
    }
    assert!(
        missing.is_empty(),
        "docs/README.md is missing links to:\n{}",
        missing.join("\n")
    );

    // Every heading in docs/README.md must have non-blank content before the
    // next heading of the same or higher level (or end of file).
    let mut empty_headings = Vec::new();
    let mut current: Option<(usize, usize, String, bool)> = None;
    for (idx, line) in index_text.lines().enumerate() {
        let trimmed = line.trim();
        let heading_level = trimmed.chars().take_while(|c| *c == '#').count();
        let is_heading = heading_level > 0
            && heading_level <= 6
            && trimmed.as_bytes().get(heading_level) == Some(&b' ');
        if is_heading {
            if let Some((prev_line, prev_level, prev_title, has_body)) = current.take() {
                if !has_body && heading_level <= prev_level {
                    empty_headings.push(format!("docs/README.md:{prev_line}: `{prev_title}`"));
                }
            }
            current = Some((idx + 1, heading_level, trimmed.to_owned(), false));
        } else if !trimmed.is_empty() {
            if let Some(entry) = current.as_mut() {
                entry.3 = true;
            }
        }
    }
    if let Some((prev_line, _level, prev_title, has_body)) = current {
        if !has_body {
            empty_headings.push(format!("docs/README.md:{prev_line}: `{prev_title}`"));
        }
    }

    assert!(
        empty_headings.is_empty(),
        "docs/README.md has headings with empty bodies:\n{}",
        empty_headings.join("\n")
    );
}

#[test]
fn llms_txt_links_user_facing_docs() {
    maybe_bless_generated_docs();
    let root = repo_root();
    let llms_text = read_repo_file("llms.txt");
    let mut linked: BTreeSet<String> = BTreeSet::new();

    for (_line_no, target) in extract_markdown_links(&llms_text) {
        if let Some(rest) = target.strip_prefix(RAW_MAIN_PREFIX) {
            let path_part = rest.split('#').next().unwrap_or(rest);
            linked.insert(path_part.to_owned());
        } else if !target.starts_with("http://")
            && !target.starts_with("https://")
            && !target.starts_with("mailto:")
            && !target.starts_with('#')
        {
            let path_part = target.split('#').next().unwrap_or(&target);
            let resolved = normalize_path(&root.join(path_part));
            if resolved.starts_with(&root) {
                linked.insert(repo_rel_string(&resolved));
            }
        }
    }

    let exempt: BTreeSet<&str> = LLMS_TXT_EXEMPT.iter().copied().collect();
    let mut all_docs = Vec::new();
    collect_markdown_files(&root.join("docs"), &mut all_docs);

    let mut missing = Vec::new();
    for doc in all_docs {
        let rel = repo_rel_string(&doc);
        if rel == "docs/README.md" || exempt.contains(rel.as_str()) {
            continue;
        }
        if !linked.contains(&rel) {
            missing.push(rel);
        }
    }

    assert!(
        missing.is_empty(),
        "llms.txt is missing links to user-facing docs:\n{}",
        missing.join("\n")
    );
}

#[test]
fn install_command_matches_install_script() {
    maybe_bless_generated_docs();
    let expected = parse_install_command();
    let install_pipe_re = Regex::new(r"install\.sh\s*\|").expect("valid install pipe regex");

    for rel in ["README.md", "llms.txt", LLMS_FULL_REL] {
        let text = read_repo_file(rel);
        let commands = extract_code_commands(&text);
        assert!(
            commands.iter().any(|cmd| cmd == &expected),
            "{rel} does not contain the exact install command from install.sh: `{expected}`"
        );
        for cmd in &commands {
            let looks_like_install = ((cmd.starts_with("curl ") || cmd.starts_with("wget "))
                && cmd.contains("install.sh"))
                || install_pipe_re.is_match(cmd);
            // The same command with an invite (second machine) or without setup (agent recipe).
            let env_form = expected.strip_suffix(" sh").is_some_and(|pipe| {
                ["MUSTER_INVITE=mj1...", "MUSTER_NO_SETUP=1"]
                    .iter()
                    .any(|env| cmd == &format!("{pipe} {env} sh"))
            });
            if looks_like_install && !env_form {
                assert_eq!(
                    cmd, &expected,
                    "{rel} contains mismatched install command `{cmd}`; expected `{expected}` from install.sh"
                );
            }
        }
    }
}

#[test]
fn readme_supported_agents_table_lists_all_stable_adapters() {
    let readme = read_repo_file("README.md");
    let mut in_section = false;
    let mut table_rows = Vec::new();
    for line in readme.lines() {
        if line.starts_with("## Supported agents") {
            in_section = true;
            continue;
        }
        if in_section && line.starts_with("## ") {
            break;
        }
        if in_section && line.trim_start().starts_with('|') {
            table_rows.push(line);
        }
    }

    assert!(
        table_rows.len() >= 3,
        "README.md is missing a table under `## Supported agents`"
    );

    let split_cells = |row: &str| -> Vec<String> {
        let trimmed = row.trim();
        let inner = trimmed
            .strip_prefix('|')
            .unwrap_or(trimmed)
            .strip_suffix('|')
            .unwrap_or(trimmed);
        let bytes = inner.as_bytes();
        let mut cells = Vec::new();
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'`' {
                if let Some(end) = skip_inline_code_at(bytes, i) {
                    i = end;
                    continue;
                }
            }
            if bytes[i] == b'|' {
                cells.push(inner[start..i].trim().to_owned());
                i += 1;
                start = i;
                continue;
            }
            let ch = inner[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
        }
        cells.push(inner[start..].trim().to_owned());
        cells
    };

    let headers = split_cells(table_rows[0]);
    let id_col = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("id"))
        .expect("README.md `## Supported agents` table must have an `ID` column");

    let table_ids: BTreeSet<String> = table_rows[2..]
        .iter()
        .filter_map(|row| split_cells(row).get(id_col).cloned())
        .collect();

    let missing: Vec<&str> = adapters::default_enabled()
        .into_iter()
        .filter(|id| !table_ids.contains(&format!("`{id}`")))
        .collect();

    assert!(
        missing.is_empty(),
        "README.md `## Supported agents` table ID column is missing stable adapter id(s): {}",
        missing.join(", ")
    );
}

#[test]
fn readme_landing_page_structure() {
    let readme = read_repo_file("README.md");
    let lines: Vec<&str> = readme.lines().collect();

    let install_line = lines
        .iter()
        .position(|l| l.starts_with("## Install"))
        .map(|i| i + 1)
        .expect("README.md must have `## Install`");
    let quick_start_line = lines
        .iter()
        .position(|l| l.starts_with("## Quick start"))
        .map(|i| i + 1)
        .expect("README.md must have `## Quick start`");
    let license_line = lines
        .iter()
        .position(|l| l.starts_with("## License"))
        .map(|i| i + 1)
        .expect("README.md must have `## License`");

    assert!(
        install_line <= 60,
        "README.md `## Install` starts at line {install_line}; expected <= 60"
    );
    assert!(
        quick_start_line <= 60,
        "README.md `## Quick start` starts at line {quick_start_line}; expected <= 60"
    );
    assert!(
        lines.len() <= 200,
        "README.md has {} lines; expected <= 200",
        lines.len()
    );

    let headings_after_license: Vec<&str> = lines[license_line..]
        .iter()
        .copied()
        .filter(|l| l.starts_with("## "))
        .collect();
    assert!(
        headings_after_license.is_empty(),
        "README.md has headings after `## License`: {}",
        headings_after_license.join(", ")
    );
}
