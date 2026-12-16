//! Walking a project's files, skipping what `.gitignore` and the excluded
//! globs leave out.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Excluded-file globs, relative to a base folder. A pattern without `/`
/// matches at any depth (`node_modules`); a leading `/` anchors it at the base.
#[derive(Clone, Debug)]
pub struct ExcludeMatcher {
    set: GlobSet,
}

impl ExcludeMatcher {
    pub fn new(patterns: &[String]) -> Self {
        let mut builder = GlobSetBuilder::new();
        for raw in patterns {
            let pattern = raw.trim().trim_end_matches('/');
            if pattern.is_empty() {
                continue;
            }
            let anchored = pattern.starts_with('/');
            let pattern = pattern.trim_start_matches("./").trim_start_matches('/');
            if pattern.is_empty() {
                continue;
            }
            let mut variants = vec![pattern.to_owned()];
            if !anchored && !pattern.contains('/') {
                variants.push(format!("**/{pattern}"));
            }
            for v in variants {
                match Glob::new(&v) {
                    Ok(glob) => {
                        builder.add(glob);
                    }
                    Err(e) => tracing::warn!("invalid exclude pattern {raw:?}: {e}"),
                }
            }
        }
        let set = builder.build().unwrap_or_else(|e| {
            tracing::warn!("invalid exclude patterns: {e}");
            GlobSet::empty()
        });
        Self { set }
    }

    /// Whether `rel` itself matches (ancestors are not consulted).
    pub fn is_match(&self, rel: &Path) -> bool {
        !self.set.is_empty() && self.set.is_match(rel)
    }

    /// Whether `rel` (relative to the base) or one of its folders is excluded.
    pub fn is_excluded(&self, rel: &Path) -> bool {
        if self.set.is_empty() {
            return false;
        }
        rel.ancestors().filter(|p| !p.as_os_str().is_empty()).any(|p| self.set.is_match(p))
    }
}

fn inside_git_repo(dir: &Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists() || d.join(".jj").exists())
}

/// Calls `visit` (from several threads) with every file below `root` that
/// neither `.gitignore` nor `excludes` leaves out. `.git` is skipped.
pub fn walk_files(root: &Path, excludes: &[String], visit: impl Fn(&Path) + Send + Sync) {
    let excludes = Arc::new(ExcludeMatcher::new(excludes));
    let base = root.to_path_buf();
    let mut builder = ignore::WalkBuilder::new(root);
    builder.hidden(false).require_git(inside_git_repo(root)).follow_links(false);
    builder.filter_entry(move |entry| {
        if entry.depth() > 0 && entry.file_name() == ".git" {
            return false;
        }
        match entry.path().strip_prefix(&base) {
            Ok(rel) if !rel.as_os_str().is_empty() => !excludes.is_match(rel),
            _ => true,
        }
    });
    let visit = &visit;
    builder.build_parallel().run(|| {
        Box::new(move |result| {
            match result {
                Ok(entry) => {
                    let is_file = match entry.file_type() {
                        Some(ft) if ft.is_file() => true,
                        Some(ft) if ft.is_symlink() => entry.path().is_file(),
                        _ => false,
                    };
                    if is_file {
                        visit(entry.path());
                    }
                }
                Err(e) => tracing::debug!("walk: {e}"),
            }
            ignore::WalkState::Continue
        })
    });
}

/// What the walk's ignore files leave out (`.ignore`, `.gitignore`,
/// `.git/info/exclude` and Git's global excludes), asked one path at a time.
/// Editors report every file their watcher sees, these too: a framework's
/// compiled templates and caches are written while the project is edited.
/// The ignore files read are kept: make one for a batch of paths.
pub struct IgnoreRules {
    root: PathBuf,
    /// The repository root (where parent ignore files stop), else `root`.
    top: PathBuf,
    /// `.ignore` and `.gitignore` of each folder read so far.
    dirs: HashMap<PathBuf, [Option<Gitignore>; 2]>,
    exclude: Option<Gitignore>,
    global: Option<Gitignore>,
}

impl IgnoreRules {
    pub fn new(root: &Path) -> Self {
        let repo = root.ancestors().find(|d| d.join(".git").exists() || d.join(".jj").exists());
        let exclude = repo.and_then(|repo| ignore_file(repo, &repo.join(".git").join("info").join("exclude")));
        let (global, _) = Gitignore::global();
        Self {
            root: root.to_path_buf(),
            top: repo.unwrap_or(root).to_path_buf(),
            dirs: HashMap::new(),
            exclude,
            global: (!global.is_empty()).then_some(global),
        }
    }

    /// Whether [`walk_files`] from the root leaves out `path`, a file below
    /// it: it or one of its folders is ignored, or inside `.git`.
    pub fn is_ignored(&mut self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else { return false };
        let count = rel.components().count();
        let mut current = self.root.clone();
        for (i, component) in rel.components().enumerate() {
            current.push(component);
            if component.as_os_str() == ".git" || self.ignores(&current, i + 1 < count) {
                return true;
            }
        }
        false
    }

    /// Whether the ignore files say `path` itself is ignored. The deepest
    /// rule of each kind decides for that kind, and `.ignore` beats
    /// `.gitignore`, which beats the repository's and the global excludes.
    fn ignores(&mut self, path: &Path, is_dir: bool) -> bool {
        let mut found: [Option<bool>; 2] = [None, None];
        for dir in path.ancestors().skip(1) {
            if !dir.starts_with(&self.top) || found.iter().all(Option::is_some) {
                break;
            }
            let files = self
                .dirs
                .entry(dir.to_path_buf())
                .or_insert_with(|| [ignore_file(dir, &dir.join(".ignore")), ignore_file(dir, &dir.join(".gitignore"))]);
            for (slot, file) in found.iter_mut().zip(files.iter()) {
                if slot.is_none() {
                    *slot = file.as_ref().and_then(|file| decision(file.matched(path, is_dir)));
                }
            }
        }
        let rest = [&self.exclude, &self.global].into_iter().flatten().map(|file| decision(file.matched(path, is_dir)));
        found.into_iter().chain(rest).flatten().next().unwrap_or(false)
    }
}

/// `Some(true)` for ignored, `Some(false)` for re-included (`!pattern`).
fn decision<T>(m: ignore::Match<T>) -> Option<bool> {
    if m.is_none() { None } else { Some(m.is_ignore()) }
}

/// The rules of the ignore file `file` (relative to `dir`), if it has any.
fn ignore_file(dir: &Path, file: &Path) -> Option<Gitignore> {
    if !file.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    if let Some(e) = builder.add(file) {
        tracing::debug!("{}: {e}", file.display());
    }
    builder.build().ok().filter(|rules| !rules.is_empty())
}
