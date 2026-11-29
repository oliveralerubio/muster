//! Cursor adapter for user rules, project instructions, MCP, skills and subagents.

use std::path::Path;

use super::{
    markdown_block, push_skills, push_subagents_raw, render_json_mcp, Adapter, Base, Capability,
    Current, Desired, FileFormat, ManagedFile, RenderPlan, RenderedFile, Scope,
};
use crate::errors::MusterError;

const MCP: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".cursor/mcp.json",
    project: Some(".cursor/mcp.json"),
    scope: Scope::User,
    format: FileFormat::Json,
    purpose: "Cursor MCP servers",
};

const INSTRUCTIONS: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".cursor/rules/muster.mdc",
    project: Some("AGENTS.md"),
    scope: Scope::User,
    format: FileFormat::Markdown,
    purpose: "Cursor instructions",
};

const SKILLS_DIR: &str = ".cursor/skills";
const AGENTS_DIR: &str = ".cursor/agents";
const FRONTMATTER: &str = "---\nalwaysApply: true\n---\n";

pub(crate) fn is_generated_rule_header(path: &Path, contents: &str) -> bool {
    path.ends_with(INSTRUCTIONS.path) && contents == FRONTMATTER
}

pub static ADAPTER: Adapter = Adapter {
    id: "cursor",
    name: "Cursor",
    binary: "cursor",
    experimental: false,
    platforms: &["linux", "macos", "windows"],
    min_version: "0.0.0",
    capabilities: &[
        Capability::Instructions,
        Capability::McpStdio,
        Capability::McpRemote,
        Capability::Skills,
        Capability::Subagents,
    ],
    files: &[MCP, INSTRUCTIONS],
    provider_kinds: &[],
    runtime_key_helper: false,
    login_kind: None,
    provider_diagnostics: |_, _| Vec::new(),
    sensitive_values: |_, _| Default::default(),
    context_roots: super::ContextRoots {
        base: Base::Home,
        skills: SKILLS_DIR,
        project_skills: SKILLS_DIR,
        subagents: Some(AGENTS_DIR),
        project_subagents: Some(AGENTS_DIR),
    },
    shared_project_instructions: true,
    render_project: Some(render_project),
    render: Some(render),
};

fn render(desired: &Desired, current: &Current, plan: &mut RenderPlan) -> Result<(), MusterError> {
    render_json_mcp(&ADAPTER, &MCP, None, desired, current, plan)?;
    if let Some(text) = desired.instructions {
        let existing = current.get(INSTRUCTIONS.path);
        let mut contents = markdown_block(existing, text);
        let has_frontmatter = existing.is_some_and(|existing| {
            let mut lines = existing.lines();
            lines.next() == Some("---") && lines.any(|line| line == "---")
        });
        if !has_frontmatter {
            contents.insert_str(0, FRONTMATTER);
        }
        plan.files.push(RenderedFile {
            file: &INSTRUCTIONS,
            contents,
        });
    }
    push_skills(desired, Base::Home, SKILLS_DIR, SKILLS_DIR, plan);
    push_subagents_raw(desired, Base::Home, AGENTS_DIR, AGENTS_DIR, ".md", plan);
    Ok(())
}

fn render_project(desired: &Desired, current: &Current, _: Option<&str>, plan: &mut RenderPlan) {
    if let Some(text) = desired.instructions {
        if let Some(file) = plan.files.iter_mut().find(|f| f.file == &INSTRUCTIONS) {
            file.contents = markdown_block(current.get(INSTRUCTIONS.path), text);
        }
    }
}
