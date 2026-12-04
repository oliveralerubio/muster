//! In-memory git for the WebAssembly build (see [`crate::platform`]).
//!
//! `crate::git` drives the real `git` binary with `git -C <dir> <args>` and
//! reads its exit status and output. Here the same argument lists are
//! interpreted against an in-memory object store, so every function in
//! `crate::git` (commit, pull with fast-forward or rebase, push, history
//! queries) runs unchanged. Working trees are directories of the in-memory
//! filesystem; a repository is a directory with a `.git` entry. Remotes are
//! named by URL (`mem://<name>`) and shared by every simulated machine.
//!
//! Only the subcommands and options `crate::git` uses are understood;
//! anything else fails like an unknown git command would.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::fs;

/// Exit status of an emulated command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus(i32);

impl ExitStatus {
    pub fn success(&self) -> bool {
        self.0 == 0
    }
    pub fn code(&self) -> Option<i32> {
        Some(self.0)
    }
}

/// `std::process::Output` of an emulated command.
#[derive(Debug, Clone)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

type Tree = BTreeMap<String, Vec<u8>>;

#[derive(Debug, Clone)]
struct Commit {
    tree: Tree,
    parents: Vec<String>,
    message: String,
    author: String,
    time: i64,
}

#[derive(Debug, Clone)]
enum Head {
    Branch(String),
    Detached(String),
}

#[derive(Debug, Clone)]
struct Repo {
    head: Head,
    /// `refs/heads/*`, `refs/remotes/*` and other refs, by full name.
    refs: BTreeMap<String, String>,
    remotes: BTreeMap<String, String>,
    config: BTreeMap<String, String>,
    index: Tree,
    upstream: BTreeMap<String, String>,
}

#[derive(Default)]
struct Store {
    objects: BTreeMap<String, Commit>,
    repos: BTreeMap<PathBuf, Repo>,
    /// Bare remotes by URL: branch name -> commit.
    remotes: BTreeMap<String, BTreeMap<String, String>>,
    clock: i64,
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::default());
}

/// Forget every repository and remote.
pub fn reset() {
    STORE.with(|s| *s.borrow_mut() = Store::default());
}

/// Commits of the branch `branch` of the remote at `url`, newest first, as
/// `(id, subject)`.
pub fn remote_log(url: &str, branch: &str) -> Vec<(String, String)> {
    STORE.with(|s| {
        let store = s.borrow();
        let Some(tip) = store.remotes.get(url).and_then(|r| r.get(branch)) else {
            return Vec::new();
        };
        first_parent(&store.objects, tip)
            .into_iter()
            .map(|id| {
                let subject = store.objects[&id]
                    .message
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                (id, subject)
            })
            .collect()
    })
}

/// Files at the tip of branch `branch` of the remote at `url`.
pub fn remote_tree(url: &str, branch: &str) -> BTreeMap<String, Vec<u8>> {
    STORE.with(|s| {
        let store = s.borrow();
        store
            .remotes
            .get(url)
            .and_then(|r| r.get(branch))
            .map(|tip| store.objects[tip].tree.clone())
            .unwrap_or_default()
    })
}

fn ok(stdout: impl Into<Vec<u8>>) -> Output {
    Output {
        status: ExitStatus(0),
        stdout: stdout.into(),
        stderr: Vec::new(),
    }
}

fn fail(code: i32, stderr: impl Into<String>) -> Output {
    Output {
        status: ExitStatus(code),
        stdout: Vec::new(),
        stderr: stderr.into().into_bytes(),
    }
}

fn fatal(message: impl Into<String>) -> Output {
    fail(128, format!("fatal: {}", message.into()))
}

/// Ancestors of `tip` along first parents, newest first.
fn first_parent(objects: &BTreeMap<String, Commit>, tip: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = Some(tip.to_owned());
    while let Some(id) = at {
        let Some(commit) = objects.get(&id) else {
            break;
        };
        at = commit.parents.first().cloned();
        out.push(id);
    }
    out
}

/// Every ancestor of `tip` (itself included).
fn ancestors(objects: &BTreeMap<String, Commit>, tip: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![tip.to_owned()];
    while let Some(id) = stack.pop() {
        if let Some(commit) = objects.get(&id) {
            if seen.insert(id) {
                stack.extend(commit.parents.iter().cloned());
            }
        }
    }
    seen
}

fn merge_base(objects: &BTreeMap<String, Commit>, a: &str, b: &str) -> Option<String> {
    let of_b = ancestors(objects, b);
    first_parent(objects, a)
        .into_iter()
        .find(|id| of_b.contains(id))
        .or_else(|| {
            ancestors(objects, a)
                .into_iter()
                .find(|id| of_b.contains(id))
        })
}

fn object_id(commit: &Commit) -> String {
    let mut text = String::new();
    for (path, bytes) in &commit.tree {
        text.push_str(path);
        text.push('\0');
        text.push_str(&crate::hash::sha256_hex(bytes));
        text.push('\n');
    }
    text.push_str(&commit.parents.join(","));
    text.push('\n');
    text.push_str(&commit.message);
    text.push_str(&commit.time.to_string());
    crate::hash::sha256_hex(text.as_bytes())[..40].to_owned()
}

/// Paths matching git pathspecs (`.`, exact files, directory prefixes).
fn matches(path: &str, specs: &[String]) -> bool {
    specs.is_empty()
        || specs.iter().any(|spec| {
            let spec = spec.trim_end_matches('/');
            spec == "." || spec.is_empty() || path == spec || path.starts_with(&format!("{spec}/"))
        })
}

fn restrict(tree: &Tree, specs: &[String]) -> Tree {
    tree.iter()
        .filter(|(p, _)| matches(p, specs))
        .map(|(p, b)| (p.clone(), b.clone()))
        .collect()
}

/// The working tree of `root` (every file except `.git`).
fn worktree(root: &Path) -> Tree {
    fs::snapshot(root)
        .into_iter()
        .filter(|(rel, _)| !rel.starts_with(".git"))
        .map(|(rel, bytes)| (rel.to_string_lossy().into_owned(), bytes))
        .collect()
}

/// Rewrites the working tree from `from` (the tracked files before) to `to`.
fn checkout_tree(root: &Path, from: &Tree, to: &Tree) {
    for path in from.keys().filter(|p| !to.contains_key(*p)) {
        let full = root.join(path);
        let _ = fs::remove_file(&full);
        // Remove directories left empty, like git does.
        let mut dir = full.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == root || fs::remove_dir(&d).is_err() {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    for (path, bytes) in to {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&full, bytes);
    }
}

struct Ctx<'a> {
    store: &'a mut Store,
    root: PathBuf,
}

impl Ctx<'_> {
    fn repo(&mut self) -> &mut Repo {
        self.store
            .repos
            .get_mut(&self.root)
            .expect("repository exists")
    }

    fn repo_ref(&self) -> &Repo {
        &self.store.repos[&self.root]
    }

    fn head_id(&self) -> Option<String> {
        let repo = self.repo_ref();
        match &repo.head {
            Head::Branch(b) => repo.refs.get(&format!("refs/heads/{b}")).cloned(),
            Head::Detached(id) => Some(id.clone()),
        }
    }

    fn head_tree(&self) -> Tree {
        self.head_id()
            .map(|id| self.store.objects[&id].tree.clone())
            .unwrap_or_default()
    }

    fn set_head(&mut self, id: &str) {
        let repo = self.repo();
        match repo.head.clone() {
            Head::Branch(b) => {
                repo.refs.insert(format!("refs/heads/{b}"), id.to_owned());
            }
            Head::Detached(_) => repo.head = Head::Detached(id.to_owned()),
        }
    }

    fn current_branch(&self) -> Option<String> {
        match &self.repo_ref().head {
            Head::Branch(b) => Some(b.clone()),
            Head::Detached(_) => None,
        }
    }

    /// Resolves a revision: `HEAD`, a full ref, a branch, `origin/x`,
    /// `@{upstream}`, `FETCH_HEAD`, or a (prefix of a) commit id.
    fn resolve(&self, rev: &str) -> Option<String> {
        let repo = self.repo_ref();
        if rev == "HEAD" {
            return self.head_id();
        }
        if rev == "@{upstream}" || rev == "@{u}" {
            let branch = self.current_branch()?;
            let upstream = repo.upstream.get(&branch)?;
            return repo.refs.get(&format!("refs/remotes/{upstream}")).cloned();
        }
        for name in [
            rev.to_owned(),
            format!("refs/heads/{rev}"),
            format!("refs/remotes/{rev}"),
            format!("refs/{rev}"),
        ] {
            if let Some(id) = repo.refs.get(&name) {
                return Some(id.clone());
            }
        }
        if rev.len() >= 4 && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
            let found: Vec<&String> = self
                .store
                .objects
                .keys()
                .filter(|id| id.starts_with(rev))
                .collect();
            if found.len() == 1 {
                return Some(found[0].clone());
            }
        }
        None
    }

    fn new_commit(
        &mut self,
        tree: Tree,
        parents: Vec<String>,
        message: &str,
        author: &str,
    ) -> String {
        self.store.clock += 1;
        let commit = Commit {
            tree,
            parents,
            message: message.to_owned(),
            author: author.to_owned(),
            time: self.store.clock,
        };
        let id = object_id(&commit);
        self.store.objects.insert(id.clone(), commit);
        id
    }

    fn author(&self, overrides: &BTreeMap<String, String>) -> String {
        let get = |key: &str| {
            overrides
                .get(key)
                .or_else(|| self.repo_ref().config.get(key))
                .cloned()
                .unwrap_or_default()
        };
        format!("{} <{}>", get("user.name"), get("user.email"))
    }

    /// Commits reachable from HEAD (newest first) touching `specs`.
    fn log(&self, specs: &[String]) -> Vec<String> {
        let Some(head) = self.head_id() else {
            return Vec::new();
        };
        first_parent(&self.store.objects, &head)
            .into_iter()
            .filter(|id| {
                if specs.is_empty() {
                    return true;
                }
                let commit = &self.store.objects[id];
                let parent = commit
                    .parents
                    .first()
                    .map(|p| restrict(&self.store.objects[p].tree, specs))
                    .unwrap_or_default();
                restrict(&commit.tree, specs) != parent
            })
            .collect()
    }

    fn status_lines(&self, specs: &[String], untracked: bool) -> Vec<(String, String)> {
        let head = restrict(&self.head_tree(), specs);
        let index = restrict(&self.repo_ref().index, specs);
        let work = restrict(&worktree(&self.root), specs);
        let mut paths: BTreeSet<&String> = head.keys().chain(index.keys()).collect();
        if untracked {
            paths.extend(work.keys());
        }
        let mut out = Vec::new();
        for path in paths {
            let (h, i, w) = (head.get(path), index.get(path), work.get(path));
            if h.is_none() && i.is_none() {
                if untracked && w.is_some() {
                    out.push(("??".to_owned(), path.clone()));
                }
                continue;
            }
            let x = match (h, i) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some(a), Some(b)) if a != b => 'M',
                _ => ' ',
            };
            let y = match (i, w) {
                (Some(_), None) => 'D',
                (Some(a), Some(b)) if a != b => 'M',
                _ => ' ',
            };
            if x != ' ' || y != ' ' {
                out.push((format!("{x}{y}"), path.clone()));
            }
        }
        out
    }
}

/// `git -C dir <args>`.
pub fn run(dir: &Path, args: &[&str]) -> Output {
    // Leading `-c key=value` and `--no-optional-locks`.
    let mut overrides = BTreeMap::new();
    let mut rest: Vec<&str> = Vec::new();
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.peek().copied() {
        if arg == "-c" {
            iter.next();
            if let Some((k, v)) = iter.next().and_then(|kv| kv.split_once('=')) {
                overrides.insert(k.to_owned(), v.to_owned());
            }
        } else if arg == "--no-optional-locks" {
            iter.next();
        } else {
            break;
        }
    }
    rest.extend(iter);
    let Some((&command, rest)) = rest.split_first() else {
        return fatal("no command");
    };
    let dir = super::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    STORE.with(|s| {
        let mut store = s.borrow_mut();
        if command == "init" {
            return init(&mut store, &dir, rest);
        }
        // The repository containing `dir`.
        let Some(root) = dir
            .ancestors()
            .find(|d| store.repos.contains_key(*d) && fs::exists(d.join(".git")).unwrap_or(false))
            .map(Path::to_path_buf)
        else {
            return fatal("not a git repository (or any of the parent directories): .git");
        };
        let mut ctx = Ctx {
            store: &mut store,
            root,
        };
        dispatch(&mut ctx, command, rest, &overrides)
    })
}

fn init(store: &mut Store, dir: &Path, args: &[&str]) -> Output {
    if fs::create_dir_all(dir.join(".git")).is_err() {
        return fatal(format!("cannot create {}", dir.display()));
    }
    if store.repos.contains_key(dir) {
        return ok("");
    }
    let branch = args
        .iter()
        .find_map(|a| a.strip_prefix("--initial-branch="))
        .unwrap_or("master");
    store.repos.insert(
        dir.to_path_buf(),
        Repo {
            head: Head::Branch(branch.to_owned()),
            refs: BTreeMap::new(),
            remotes: BTreeMap::new(),
            config: BTreeMap::new(),
            index: Tree::new(),
            upstream: BTreeMap::new(),
        },
    );
    ok("")
}

/// Splits `args` into options and the pathspecs after `--`.
fn split_paths<'a>(args: &'a [&'a str]) -> (Vec<&'a str>, Vec<String>) {
    match args.iter().position(|a| *a == "--") {
        Some(i) => (
            args[..i].to_vec(),
            args[i + 1..].iter().map(|s| s.to_string()).collect(),
        ),
        None => (args.to_vec(), Vec::new()),
    }
}

fn dispatch(
    ctx: &mut Ctx,
    command: &str,
    args: &[&str],
    overrides: &BTreeMap<String, String>,
) -> Output {
    let (opts, specs) = split_paths(args);
    let flag = |f: &str| opts.contains(&f);
    let positional: Vec<&str> = opts
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();
    match command {
        "rev-parse" => {
            if flag("--git-dir") {
                return ok(".git\n");
            }
            if let Some(i) = opts.iter().position(|a| *a == "--git-path") {
                let name = opts.get(i + 1).copied().unwrap_or("");
                return ok(format!(".git/{name}\n"));
            }
            let Some(rev) = positional.first() else {
                return fatal("needed a single revision");
            };
            match ctx.resolve(rev) {
                Some(id) => ok(format!("{id}\n")),
                None if flag("--quiet") => fail(1, ""),
                None => fatal(format!("ambiguous argument '{rev}': unknown revision")),
            }
        }
        "symbolic-ref" => {
            if positional.len() >= 2 {
                let target = positional[1]
                    .strip_prefix("refs/heads/")
                    .unwrap_or(positional[1]);
                ctx.repo().head = Head::Branch(target.to_owned());
                return ok("");
            }
            match ctx.current_branch() {
                Some(b) if flag("--short") => ok(format!("{b}\n")),
                Some(b) => ok(format!("refs/heads/{b}\n")),
                None if flag("-q") => fail(1, ""),
                None => fatal("ref HEAD is not a symbolic ref"),
            }
        }
        "ls-files" => {
            if flag("--unmerged") {
                return ok("");
            }
            let sep = if flag("-z") { "\0" } else { "\n" };
            let mut files: BTreeSet<String> = BTreeSet::new();
            let others = flag("--others");
            let cached = flag("--cached") || !others;
            if cached {
                files.extend(restrict(&ctx.repo_ref().index, &specs).into_keys());
            }
            if others {
                let index = ctx.repo_ref().index.clone();
                files.extend(
                    restrict(&worktree(&ctx.root), &specs)
                        .into_keys()
                        .filter(|p| !index.contains_key(p)),
                );
            }
            let mut out = String::new();
            for f in files {
                out.push_str(&f);
                out.push_str(sep);
            }
            ok(out)
        }
        "add" => {
            let work = worktree(&ctx.root);
            let repo = ctx.repo();
            if flag("-A") || flag("--all") || specs.is_empty() && positional.contains(&".") {
                repo.index = work;
            } else {
                let paths: Vec<String> = if specs.is_empty() {
                    positional.iter().map(|s| s.to_string()).collect()
                } else {
                    specs.clone()
                };
                repo.index
                    .retain(|p, _| !matches(p, &paths) || work.contains_key(p));
                for (p, b) in restrict(&work, &paths) {
                    repo.index.insert(p, b);
                }
            }
            ok("")
        }
        "rm" => {
            let cached = flag("--cached");
            let paths: Vec<String> = if specs.is_empty() {
                positional.iter().map(|s| s.to_string()).collect()
            } else {
                specs.clone()
            };
            let removed: Vec<String> = restrict(&ctx.repo_ref().index, &paths)
                .into_keys()
                .collect();
            for p in &removed {
                ctx.repo().index.remove(p);
                if !cached {
                    let _ = fs::remove_file(ctx.root.join(p));
                }
            }
            if removed.is_empty() && !flag("--ignore-unmatch") {
                return fatal("pathspec did not match any files");
            }
            ok("")
        }
        "diff" => {
            let name_only = flag("--name-only");
            let (left, right) = if flag("--cached") || flag("--staged") {
                (
                    restrict(&ctx.head_tree(), &specs),
                    restrict(&ctx.repo_ref().index, &specs),
                )
            } else if let Some(rev) = positional.first() {
                let Some(id) = ctx.resolve(rev) else {
                    return fatal("bad revision");
                };
                let tracked = ctx.repo_ref().index.clone();
                let work: Tree = worktree(&ctx.root)
                    .into_iter()
                    .filter(|(p, _)| tracked.contains_key(p))
                    .collect();
                (
                    restrict(&ctx.store.objects[&id].tree, &specs),
                    restrict(&work, &specs),
                )
            } else {
                let index = restrict(&ctx.repo_ref().index, &specs);
                let work: Tree = restrict(&worktree(&ctx.root), &specs)
                    .into_iter()
                    .filter(|(p, _)| index.contains_key(p))
                    .collect();
                (index, work)
            };
            let changed: Vec<&String> = left
                .keys()
                .chain(right.keys())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|p| left.get(*p) != right.get(*p))
                .collect();
            if name_only {
                let mut out = String::new();
                for p in changed {
                    out.push_str(p);
                    out.push('\n');
                }
                return ok(out);
            }
            if changed.is_empty() {
                ok("")
            } else {
                fail(1, "")
            }
        }
        "commit" => {
            let message = opts
                .iter()
                .position(|a| *a == "-m")
                .and_then(|i| opts.get(i + 1))
                .copied()
                .unwrap_or("");
            let index = ctx.repo_ref().index.clone();
            let parent = ctx.head_id();
            if parent.is_some() && ctx.head_tree() == index && !flag("--allow-empty") {
                return fail(1, "nothing to commit, working tree clean");
            }
            let author = ctx.author(overrides);
            let id = ctx.new_commit(index, parent.into_iter().collect(), message, &author);
            ctx.set_head(&id);
            ok("")
        }
        "config" => {
            if let Some(i) = opts.iter().position(|a| *a == "--get") {
                let key = opts.get(i + 1).copied().unwrap_or("");
                return match ctx.repo_ref().config.get(key) {
                    Some(v) => ok(format!("{v}\n")),
                    None => fail(1, ""),
                };
            }
            if positional.len() == 2 {
                ctx.repo()
                    .config
                    .insert(positional[0].to_owned(), positional[1].to_owned());
                return ok("");
            }
            fail(1, "")
        }
        "remote" => {
            let words: Vec<&str> = opts.iter().copied().filter(|a| *a != "--").collect();
            match words.as_slice() {
                ["get-url", name] => match ctx.repo_ref().remotes.get(*name) {
                    Some(url) => ok(format!("{url}\n")),
                    None => fail(2, format!("error: No such remote '{name}'")),
                },
                ["add", name, url] => {
                    if ctx.repo_ref().remotes.contains_key(*name) {
                        return fail(3, format!("error: remote {name} already exists."));
                    }
                    ctx.repo()
                        .remotes
                        .insert((*name).to_owned(), (*url).to_owned());
                    ok("")
                }
                ["set-url", name, url] => {
                    if !ctx.repo_ref().remotes.contains_key(*name) {
                        return fail(2, format!("error: No such remote '{name}'"));
                    }
                    ctx.repo()
                        .remotes
                        .insert((*name).to_owned(), (*url).to_owned());
                    ok("")
                }
                _ => fail(129, "usage: git remote"),
            }
        }
        "fetch" => {
            let Some(name) = positional.first() else {
                return fatal("no remote");
            };
            let Some(url) = ctx.repo_ref().remotes.get(*name).cloned() else {
                return fatal(format!("'{name}' does not appear to be a git repository"));
            };
            if !url.starts_with("mem://") {
                return fatal(format!(
                    "unable to access '{url}': no network in this build"
                ));
            }
            let branches = ctx.store.remotes.get(&url).cloned().unwrap_or_default();
            let repo = ctx.repo();
            repo.refs
                .retain(|r, _| !r.starts_with(&format!("refs/remotes/{name}/")));
            for (branch, id) in branches {
                repo.refs
                    .insert(format!("refs/remotes/{name}/{branch}"), id);
            }
            ok("")
        }
        "push" => {
            let Some(name) = positional.first() else {
                return fatal("no remote");
            };
            let Some(url) = ctx.repo_ref().remotes.get(*name).cloned() else {
                return fatal(format!("'{name}' does not appear to be a git repository"));
            };
            if !url.starts_with("mem://") {
                return fatal(format!(
                    "unable to access '{url}': no network in this build"
                ));
            }
            let spec = positional.get(1).copied().unwrap_or("HEAD");
            let (src, dst) = spec.split_once(':').unwrap_or((spec, spec));
            let Some(id) = ctx.resolve(src) else {
                return fatal(format!("src refspec {src} does not match any"));
            };
            let branch = dst.strip_prefix("refs/heads/").unwrap_or(dst).to_owned();
            let remote = ctx.store.remotes.entry(url.clone()).or_default();
            if let Some(old) = remote.get(&branch).cloned() {
                if !ancestors(&ctx.store.objects, &id).contains(&old) {
                    return fail(
                        1,
                        format!(
                            "To {url}\n ! [rejected]        {src} -> {branch} (fetch first)\nerror: failed to push some refs to '{url}'\nhint: Updates were rejected because the remote contains work that you do not\nhint: have locally."
                        ),
                    );
                }
            }
            ctx.store
                .remotes
                .entry(url)
                .or_default()
                .insert(branch.clone(), id.clone());
            let repo = ctx.repo();
            repo.refs
                .insert(format!("refs/remotes/{name}/{branch}"), id);
            if flag("-u") || flag("--set-upstream") {
                if let Head::Branch(local) = repo.head.clone() {
                    repo.upstream.insert(local, format!("{name}/{branch}"));
                }
            }
            ok("")
        }
        "for-each-ref" => {
            let prefix = positional.first().copied().unwrap_or("refs/");
            let mut out = String::new();
            for r in ctx.repo_ref().refs.keys().filter(|r| r.starts_with(prefix)) {
                out.push_str(r);
                out.push('\n');
            }
            ok(out)
        }
        "reset" => {
            if flag("--merge") {
                return ok("");
            }
            let rev = positional.first().copied().unwrap_or("HEAD");
            let Some(id) = ctx.resolve(rev) else {
                return fatal(format!("ambiguous argument '{rev}'"));
            };
            let target = ctx.store.objects[&id].tree.clone();
            let before: Tree = {
                let mut t = ctx.head_tree();
                t.extend(ctx.repo_ref().index.clone());
                t
            };
            ctx.set_head(&id);
            ctx.repo().index = target.clone();
            if flag("--hard") {
                let root = ctx.root.clone();
                checkout_tree(&root, &before, &target);
            }
            ok("")
        }
        "merge-base" => {
            if flag("--is-ancestor") {
                let (Some(a), Some(b)) = (
                    positional.first().and_then(|r| ctx.resolve(r)),
                    positional.get(1).and_then(|r| ctx.resolve(r)),
                ) else {
                    return fatal("not a valid object name");
                };
                return if ancestors(&ctx.store.objects, &b).contains(&a) {
                    ok("")
                } else {
                    fail(1, "")
                };
            }
            let (Some(a), Some(b)) = (
                positional.first().and_then(|r| ctx.resolve(r)),
                positional.get(1).and_then(|r| ctx.resolve(r)),
            ) else {
                return fatal("not a valid object name");
            };
            match merge_base(&ctx.store.objects, &a, &b) {
                Some(id) => ok(format!("{id}\n")),
                None => fail(1, ""),
            }
        }
        "update-ref" => {
            if flag("-d") {
                let Some(name) = positional.first() else {
                    return fatal("usage");
                };
                if *name == "HEAD" {
                    if let Head::Branch(b) = ctx.repo_ref().head.clone() {
                        ctx.repo().refs.remove(&format!("refs/heads/{b}"));
                    }
                } else {
                    ctx.repo().refs.remove(*name);
                }
                return ok("");
            }
            let (Some(name), Some(rev)) = (positional.first(), positional.get(1)) else {
                return fatal("usage");
            };
            let Some(id) = ctx.resolve(rev) else {
                return fatal("not a valid SHA1");
            };
            if *name == "HEAD" {
                ctx.set_head(&id);
            } else {
                ctx.repo().refs.insert((*name).to_owned(), id);
            }
            ok("")
        }
        "rebase" => {
            if flag("--abort") {
                return fatal("No rebase in progress?");
            }
            let Some(upstream) = positional.first().and_then(|r| ctx.resolve(r)) else {
                return fatal("invalid upstream");
            };
            let Some(head) = ctx.head_id() else {
                return fatal("no HEAD");
            };
            let objects = &ctx.store.objects.clone();
            if ancestors(objects, &upstream).contains(&head) {
                // Fast-forward.
                let (from, to) = (objects[&head].tree.clone(), objects[&upstream].tree.clone());
                ctx.set_head(&upstream);
                ctx.repo().index = to.clone();
                let root = ctx.root.clone();
                checkout_tree(&root, &from, &to);
                return ok("");
            }
            if ancestors(objects, &head).contains(&upstream) {
                return ok("");
            }
            let base = merge_base(objects, &head, &upstream);
            let upstream_since: BTreeSet<String> = ancestors(objects, &upstream);
            let mut local: Vec<String> = first_parent(objects, &head)
                .into_iter()
                .take_while(|id| !upstream_since.contains(id) && Some(id) != base.as_ref())
                .collect();
            local.reverse();
            let base_tree = base
                .as_ref()
                .map(|b| objects[b].tree.clone())
                .unwrap_or_default();
            let upstream_tree = objects[&upstream].tree.clone();
            let mut tip = upstream.clone();
            let mut tree = upstream_tree.clone();
            for id in &local {
                let commit = objects[id].clone();
                let parent_tree = commit
                    .parents
                    .first()
                    .map(|p| objects[p].tree.clone())
                    .unwrap_or_default();
                let paths: BTreeSet<&String> =
                    commit.tree.keys().chain(parent_tree.keys()).collect();
                for path in paths {
                    let (old, new) = (parent_tree.get(path), commit.tree.get(path));
                    if old == new {
                        continue;
                    }
                    let theirs = upstream_tree.get(path);
                    if theirs != base_tree.get(path) && theirs != new {
                        return fail(
                            1,
                            format!("CONFLICT (content): Merge conflict in {path}\nerror: could not apply {}", &id[..7]),
                        );
                    }
                    match new {
                        Some(bytes) => tree.insert(path.clone(), bytes.clone()),
                        None => tree.remove(path),
                    };
                }
                tip = ctx.new_commit(
                    tree.clone(),
                    vec![tip.clone()],
                    &commit.message,
                    &commit.author,
                );
            }
            let before = ctx.head_tree();
            ctx.set_head(&tip);
            ctx.repo().index = tree.clone();
            let root = ctx.root.clone();
            checkout_tree(&root, &before, &tree);
            ok("")
        }
        "checkout" | "restore" => checkout(ctx, command, &opts, &specs),
        "branch" => {
            if let Some(i) = opts.iter().position(|a| *a == "--set-upstream-to") {
                let upstream = opts.get(i + 1).copied().unwrap_or("");
                if let Some(b) = ctx.current_branch() {
                    ctx.repo().upstream.insert(b, upstream.to_owned());
                }
                return ok("");
            }
            fail(129, "usage: git branch")
        }
        "status" => {
            let untracked = !opts
                .iter()
                .any(|a| *a == "--untracked-files=no" || *a == "-uno");
            let z = flag("-z");
            let mut out = String::new();
            for (code, path) in ctx.status_lines(&specs, untracked) {
                out.push_str(&format!("{code} {path}"));
                out.push(if z { '\0' } else { '\n' });
            }
            ok(out)
        }
        "rev-list" => {
            // `--left-right --count A...B`
            let Some(range) = positional.first() else {
                return fatal("usage");
            };
            let Some((a, b)) = range.split_once("...") else {
                return fatal("usage");
            };
            let (Some(a), Some(b)) = (ctx.resolve(a), ctx.resolve(b)) else {
                return fatal(format!("ambiguous argument '{range}'"));
            };
            let (left, right) = (
                ancestors(&ctx.store.objects, &a),
                ancestors(&ctx.store.objects, &b),
            );
            ok(format!(
                "{}\t{}\n",
                left.difference(&right).count(),
                right.difference(&left).count()
            ))
        }
        "show" | "cat-file" => {
            let spec = positional.first().copied().unwrap_or("");
            let Some((rev, path)) = spec.split_once(':') else {
                return fatal("usage");
            };
            let content = if rev.is_empty() || rev == "0" {
                // `:0:path`, the index copy.
                let path = path.strip_prefix("0:").unwrap_or(path);
                ctx.repo_ref().index.get(path).cloned()
            } else {
                ctx.resolve(rev)
                    .and_then(|id| ctx.store.objects[&id].tree.get(path).cloned())
            };
            match content {
                Some(bytes) if command == "show" => ok(bytes),
                Some(_) => ok(""),
                None => fatal(format!("path '{path}' does not exist in '{rev}'")),
            }
        }
        "log" => {
            let mut ids = ctx.log(&specs);
            if let Some(n) = opts
                .iter()
                .find_map(|a| a.strip_prefix("-n"))
                .and_then(|n| n.parse::<usize>().ok())
            {
                ids.truncate(n);
            }
            if flag("--reverse") {
                ids.reverse();
            }
            let format = opts
                .iter()
                .find_map(|a| a.strip_prefix("--format="))
                .unwrap_or("%H");
            let mut out = String::new();
            for id in ids {
                let commit = &ctx.store.objects[&id];
                if format == "%H" {
                    out.push_str(&id);
                    out.push('\n');
                    continue;
                }
                let subject = commit.message.lines().next().unwrap_or("");
                let actor: Vec<&str> = commit
                    .message
                    .lines()
                    .filter_map(|l| l.strip_prefix("Muster-Actor:").map(str::trim))
                    .collect();
                let date = time::OffsetDateTime::from_unix_timestamp(1_700_000_000 + commit.time)
                    .ok()
                    .and_then(|t| {
                        t.format(&time::format_description::well_known::Rfc3339)
                            .ok()
                    })
                    .unwrap_or_default();
                let line = format
                    .replace("%H", &id)
                    .replace("%x1f", "\x1f")
                    .replace("%x1e", "\x1e")
                    .replace("%cI", &date)
                    .replace("%an <%ae>", &commit.author)
                    .replace("%s", subject)
                    .replace(
                        "%(trailers:key=Muster-Actor,valueonly,separator=; )",
                        &actor.join("; "),
                    );
                out.push_str(&line);
                out.push('\n');
            }
            ok(out)
        }
        "revert" | "merge" | "am" | "cherry-pick" => fatal("no operation in progress"),
        _ => fail(
            1,
            format!("git: '{command}' is not a git command in this build."),
        ),
    }
}

fn checkout(ctx: &mut Ctx, command: &str, opts: &[&str], specs: &[String]) -> Output {
    let positional: Vec<&str> = opts
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();
    let source = opts
        .iter()
        .find_map(|a| a.strip_prefix("--source="))
        .map(str::to_owned);
    if !specs.is_empty() {
        // `checkout <rev> -- paths` / `restore --source=<rev> --staged --worktree -- paths`.
        let rev = source
            .or_else(|| positional.first().map(|s| s.to_string()))
            .unwrap_or_else(|| "HEAD".into());
        let Some(id) = ctx.resolve(&rev) else {
            return fatal(format!("invalid reference: {rev}"));
        };
        let tree = restrict(&ctx.store.objects[&id].tree, specs);
        let old: Tree = restrict(&ctx.repo_ref().index, specs);
        let root = ctx.root.clone();
        checkout_tree(&root, &old, &tree);
        let repo = ctx.repo();
        repo.index.retain(|p, _| !matches(p, specs));
        repo.index.extend(tree);
        return ok("");
    }
    if command == "restore" {
        return fatal("you must specify path(s) to restore");
    }
    let create = opts.iter().any(|a| *a == "-b" || *a == "-B");
    let Some(target) = positional.first().copied() else {
        return fatal("usage");
    };
    let before = ctx.head_tree();
    if create {
        let id = ctx.head_id();
        let repo = ctx.repo();
        if let Some(id) = id {
            repo.refs.insert(format!("refs/heads/{target}"), id);
        }
        repo.head = Head::Branch(target.to_owned());
        return ok("");
    }
    if ctx
        .repo_ref()
        .refs
        .contains_key(&format!("refs/heads/{target}"))
    {
        ctx.repo().head = Head::Branch(target.to_owned());
    } else if let Some(id) = ctx.resolve(target) {
        ctx.repo().head = Head::Detached(id);
    } else {
        return fail(
            1,
            format!("error: pathspec '{target}' did not match any file(s) known to git"),
        );
    }
    let after = ctx.head_tree();
    ctx.repo().index = after.clone();
    let root = ctx.root.clone();
    checkout_tree(&root, &before, &after);
    ok("")
}
