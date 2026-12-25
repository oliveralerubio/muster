//! Keeping the last cached answer after a sync that only changed text.
//!
//! The stat cache ([`super::stat_cache`]) holds what a full plan of a
//! converged machine answered. An apply makes it stale, and the next run
//! plans everything again. When all an apply did was write new text into files
//! Muster already managed, that plan can only give the last answer once more,
//! for the new generation. This module checks exactly that and nothing else:
//!
//! - every change is the text of a skill or subagent file, or of the one
//!   managed block of a Markdown file. Files merged with other settings, new or
//!   removed files, dotfiles and everything else do not count;
//! - no file had drifted or stopped being managed, which an apply settles;
//! - the applied plan with nothing left to do is equal to the last answer, and
//!   the sync reported the same diagnostics, so no answer is ever made up;
//! - each written file holds the planned text, and the only difference in the
//!   manifest is the applied profile this machine records;
//! - nothing the plan read is, or links to, a file the sync wrote afterwards.
//!
//! In any other case nothing is kept and the next run computes a full plan.

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::{dotfiles, stat_cache, Action, Entry, Plan};
use crate::adapters::{self, FileFormat};
use crate::context::Context;
use crate::manifest::{self, Manifest};

/// The last answer, still true after an apply. Saved by [`Repeated::save`].
pub(crate) struct Repeated {
    generation: u64,
    /// SHA-256 of the metadata this process wrote for it.
    metadata: [u8; 32],
    answer: stat_cache::FastHit,
    targets: Vec<PathBuf>,
    declared_sources: Vec<PathBuf>,
    agent_files: Vec<super::agent_files::OwnedKeys>,
    started: stat_cache::Started,
    manifest: Manifest,
}

impl Entry {
    /// New text that rendering again leaves as it is.
    fn is_text_edit(&self) -> bool {
        let settles = match (self.format, self.after.as_deref()) {
            (FileFormat::Text, _) => self.agents != [dotfiles::OWNER],
            (FileFormat::Markdown, Some(after)) => {
                self.agents.len() == 1 && adapters::has_one_markdown_block(after)
            }
            _ => false,
        };
        settles && self.managed && self.action() == Action::Modify
    }
}

impl Plan {
    /// `generation`: the one this plan, applied without failures, recorded,
    /// and the SHA-256 of its metadata.
    pub(super) fn repeated(
        mut self,
        ctx: &Context,
        generation: u64,
        metadata: [u8; 32],
    ) -> Option<Repeated> {
        // An apply takes note of a drifted or released file, and the next plan
        // no longer reports it: that answer is a new one.
        let settled = |e: &Entry| e.managed && !e.drift;
        let only_text =
            |e: &Entry| settled(e) && (e.action() == Action::Unchanged || e.is_text_edit());
        if !self.cacheable_inputs || !self.entries.iter().all(only_text) {
            return None;
        }
        let mut started = self.started.take()?;
        let mut answer = stat_cache::last_answer(ctx, self.base_generation()?, &started)?;
        answer.plan_json["generation"] = generation.into();
        let diagnostics = ctx.diagnostics();
        if answer.plan_diagnostics != diagnostics.get(self.diag_start..self.diag_end)?
            || answer.apply_diagnostics != diagnostics[self.diag_end..]
        {
            return None;
        }
        for entry in &mut self.entries {
            if entry.action() != Action::Unchanged {
                let text = entry.after.as_deref()?;
                if !started.wrote(&entry.path, Sha256::digest(text).into()) {
                    return None;
                }
                entry.before.clone_from(&entry.after);
            }
        }
        if self.to_json(false, false, Some(generation)) != answer.plan_json {
            return None;
        }
        Some(Repeated {
            generation,
            metadata,
            answer,
            targets: self.entries.into_iter().map(|e| e.path).collect(),
            declared_sources: self.declared_sources,
            agent_files: self.agent_files,
            started,
            manifest: self.manifest,
        })
    }
}

impl Repeated {
    /// Runs after `team::record_applied`, which rewrites the manifest.
    pub(crate) fn save(mut self, ctx: &Context) {
        if self.accept_bookkeeping(ctx).is_some() {
            let _ = stat_cache::save(
                ctx,
                self.generation,
                &self.answer.plan_json,
                &self.answer.plan_diagnostics,
                &self.answer.apply_diagnostics,
                &self.targets,
                &self.declared_sources,
                &self.agent_files,
                &self.started,
            );
        }
    }

    /// Accept what the sync itself changed after planning: its generation, and
    /// when this machine last applied its profile (kept in the manifest).
    fn accept_bookkeeping(&mut self, ctx: &Context) -> Option<()> {
        let generation = super::store::metadata_path(&ctx.state_dir, self.generation);
        let path = ctx.config_dir.join(manifest::FILE_NAME);
        let manifest = stat_cache::read_regular(&path)?;
        let text = std::str::from_utf8(&manifest).ok()?;
        let mut current = Manifest::parse(text, manifest::FILE_NAME).ok()?;
        if current != self.manifest {
            let own = crate::machine::load_name(&ctx.state_dir)?;
            let planned = self.manifest.machines.get(&own)?;
            let recorded = current.machines.get_mut(&own)?;
            recorded
                .applied_profile
                .clone_from(&planned.applied_profile);
            recorded.last_sync.clone_from(&planned.last_sync);
        }
        let accepted = current == self.manifest
            && self.started.wrote(&generation, self.metadata)
            && self.started.wrote(&path, Sha256::digest(&manifest).into())
            && self.started.kept_names(&ctx.config_dir);
        accepted.then_some(())
    }
}
