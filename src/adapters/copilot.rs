//! GitHub Copilot adapter for instructions, MCP, skills and custom agents.

use super::{
    markdown_block, push_skills, push_subagents_raw, render_json_mcp, Adapter, Base, Capability,
    Current, Desired, FileFormat, ManagedFile, RenderPlan, RenderedFile, Scope, SHARED_PROJECT_MCP,
};
use crate::errors::MusterError;

const MCP: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".copilot/mcp-config.json",
    project: Some(SHARED_PROJECT_MCP),
    scope: Scope::User,
    format: FileFormat::Json,
    purpose: "GitHub Copilot MCP servers",
};

const INSTRUCTIONS: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".copilot/copilot-instructions.md",
    project: Some(".github/copilot-instructions.md"),
    scope: Scope::User,
    format: FileFormat::Markdown,
    purpose: "GitHub Copilot instructions",
};

const SKILLS_DIR: &str = ".copilot/skills";
const PROJECT_SKILLS_DIR: &str = ".github/skills";
const AGENTS_DIR: &str = ".copilot/agents";
const PROJECT_AGENTS_DIR: &str = ".github/agents";

pub static ADAPTER: Adapter = Adapter {
    id: "copilot",
    name: "GitHub Copilot",
    binary: "copilot",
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
        project_skills: PROJECT_SKILLS_DIR,
        subagents: Some(AGENTS_DIR),
        project_subagents: Some(PROJECT_AGENTS_DIR),
    },
    shared_project_instructions: false,
    render_project: Some(render_project),
    render: Some(render),
};

fn render(desired: &Desired, current: &Current, plan: &mut RenderPlan) -> Result<(), MusterError> {
    render_json_mcp(&ADAPTER, &MCP, Some("http"), desired, current, plan)?;
    if let Some(text) = desired.instructions {
        plan.files.push(RenderedFile {
            file: &INSTRUCTIONS,
            contents: markdown_block(current.get(INSTRUCTIONS.path), text),
        });
    }
    push_skills(desired, Base::Home, SKILLS_DIR, PROJECT_SKILLS_DIR, plan);
    push_subagents_raw(
        desired,
        Base::Home,
        AGENTS_DIR,
        PROJECT_AGENTS_DIR,
        ".agent.md",
        plan,
    );
    Ok(())
}

fn render_project(
    desired: &Desired,
    current: &Current,
    overlay: Option<&str>,
    plan: &mut RenderPlan,
) {
    if let Some(overlay) = overlay {
        let body = ADAPTER.instruction_text(desired.instructions, Some(overlay), false, 1);
        if let Some(body) = body {
            plan.files.retain(|file| file.file != &INSTRUCTIONS);
            plan.files.push(RenderedFile {
                file: &INSTRUCTIONS,
                contents: markdown_block(current.get(INSTRUCTIONS.path), &body),
            });
        }
    }
}
