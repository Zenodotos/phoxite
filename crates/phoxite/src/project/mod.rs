//! Which files belong to a PHP project, and where its namespaces live.
//!
//! A [`ProjectLayout`] is worked out from:
//!
//! - **The project folder.** Every PHP file below it is the project's own
//!   code, whether or not an autoload rule names it (entry scripts, config
//!   files and templates use the project's classes too). The walk is the one
//!   the rest of the IDE indexes and searches with (`crate::project::walk::walk_files`):
//!   `.gitignore` and the excluded folders apply. The Composer vendor
//!   directory is left out of it.
//! - **The root `composer.json`.** `autoload` and `autoload-dev` (`psr-4`,
//!   `psr-0`, `classmap`, `files`) give the [`AutoloadMap`], and any of their
//!   paths outside the project folder (`../shared/src`) are project code too.
//!   `config.vendor-dir` moves the vendor directory.
//! - **`<vendor>/composer/installed.json`.** Each installed package
//!   contributes the files its own `autoload` names, minus its
//!   `exclude-from-classmap` patterns, so a package's tests and tooling stay
//!   out. Without the file nothing from the vendor directory is indexed.
//! - **Include paths** ([`PhpConfig::include_paths`]). Each is indexed whole.
//!   A `composer.json` at its top is read for its `autoload` sections, and so
//!   is the one beside an include path that is a Composer vendor directory
//!   (the project that installed it): the folders they name outside the
//!   include paths are indexed too. Manifests deeper inside are not read.
//!
//! The excluded folders apply to every file below the project folder, the
//! vendor directory included. [`LayoutConfig::from_config`] passes the
//! user's exclusions ([`PhpConfig::excludes`]), not auto-detected ones:
//! detection excludes `vendor`, which is exactly where the Composer libraries
//! are. Vendor files are reached through `installed.json` instead of the walk,
//! so `.gitignore` (which usually lists `vendor/`) does not hide them.
//!
//! [`ProjectLayout::files`] walks the disk; [`ProjectLayout::origin_of`]
//! answers for one path without walking (watcher batches), with the same
//! rules. Editors' watchers don't apply `.gitignore`: a Laravel app writes
//! its compiled views to the ignored `storage/framework/views` while the
//! project is edited, and those are not the project's code.

mod autoload;
pub(crate) mod composer;
#[cfg(test)]
mod tests;
pub mod walk;

pub use autoload::{AutoloadMap, AutoloadStandard, NamespaceRoot};
pub use walk::IgnoreRules;

use crate::base::settings::PhpConfig;
use crate::base::{CancellationToken, IdeError, IdeResult};
use composer::{Autoload, InstalledPackage, RootManifest};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
pub use walk::{ExcludeMatcher, walk_files};

/// File extensions treated as PHP (compared case-insensitively). The last
/// six are Drupal's (`node.module`, `system.install`, `olivero.theme`…) and
/// the `.inc` of older code. A file of such a name that isn't PHP has no
/// `<?php` and so declares nothing.
pub const PHP_EXTENSIONS: &[&str] =
    &["php", "phtml", "php3", "php4", "php5", "php7", "php8", "module", "install", "theme", "profile", "inc", "engine"];

/// The extensions the editor says are PHP too (VS Code's `files.associations`), lower
/// case. One list for the process: they are added, never taken back, so a file read as
/// PHP stays one until the server starts again.
static MORE_PHP_EXTENSIONS: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Reads the files with `extensions` as PHP too. Returns the ones that are new.
pub fn add_php_extensions(extensions: &[String]) -> Vec<String> {
    let mut known = MORE_PHP_EXTENSIONS.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut added = Vec::new();
    for extension in extensions {
        let extension = extension.trim().trim_start_matches('.').to_ascii_lowercase();
        let plain = !extension.is_empty()
            && extension.len() <= 16
            && extension.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if plain && !PHP_EXTENSIONS.contains(&extension.as_str()) && !known.contains(&extension) {
            known.push(extension.clone());
            added.push(extension);
        }
    }
    added
}

/// Why a file belongs to the project.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    /// The project's own code.
    Project,
    /// An installed Composer package (its name, `vendor/package`).
    Package(String),
    /// A folder from Settings › PHP › Include paths.
    IncludePath,
}

/// What [`ProjectLayout::load`] needs besides the files on disk.
#[derive(Clone, Debug, Default)]
pub struct LayoutConfig {
    pub root: PathBuf,
    /// Absolute folders (Settings › PHP › Include paths).
    pub include_paths: Vec<PathBuf>,
    /// Exclude globs relative to `root`, as [`ExcludeMatcher`] reads them
    /// (`/var/cache` anchored, `*.tpl.php` at any depth).
    pub excludes: Vec<String>,
}

impl LayoutConfig {
    /// The project folder with the configured include paths and exclusions.
    pub fn from_config(root: &Path, config: &PhpConfig) -> Self {
        Self { root: root.to_path_buf(), include_paths: config.include_paths(root), excludes: config.excludes.clone() }
    }
}

/// A folder or file outside the project walk whose PHP files belong to the project.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LibraryRoot {
    /// Absolute and normalized.
    path: PathBuf,
    /// A `files` / `classmap` entry naming one file: it counts whatever its extension.
    is_file: bool,
    origin: Origin,
    /// The package directory `exclude_from_classmap` is relative to.
    base: PathBuf,
    exclude_from_classmap: Vec<String>,
}

/// The files of a PHP project and its namespace mapping. Cheap to clone.
#[derive(Clone, Debug)]
pub struct ProjectLayout {
    root: PathBuf,
    vendor_dir: PathBuf,
    has_manifest: bool,
    excludes: Vec<String>,
    matcher: ExcludeMatcher,
    libraries: Vec<LibraryRoot>,
    autoload: AutoloadMap,
    /// Where the `composer.json` of an include path is, or would be: the
    /// layout changes with these files too.
    manifests: Vec<PathBuf>,
}

impl ProjectLayout {
    /// The layout from the configured include paths and excluded folders.
    pub fn from_config(root: &Path, config: &PhpConfig) -> Self {
        Self::load(&LayoutConfig::from_config(root, config))
    }

    /// Reads `composer.json` and `installed.json`. Missing or broken manifests
    /// leave the project folder (and the include paths) as the only sources.
    pub fn load(config: &LayoutConfig) -> Self {
        let root = normalize(&config.root);
        let manifest = RootManifest::read(&root);
        let vendor_dir = normalize(&root.join(manifest.as_ref().map_or("vendor", |m| m.vendor_dir.as_str())));
        let mut layout = Self {
            root: root.clone(),
            vendor_dir: vendor_dir.clone(),
            has_manifest: manifest.is_some(),
            excludes: config.excludes.clone(),
            matcher: ExcludeMatcher::new(&config.excludes),
            libraries: Vec::new(),
            autoload: AutoloadMap::default(),
            manifests: Vec::new(),
        };
        if let Some(manifest) = &manifest {
            layout.add_autoload(&root, &manifest.autoload, false, Origin::Project, false);
            layout.add_autoload(&root, &manifest.autoload_dev, true, Origin::Project, false);
            for package in composer::installed_packages(&vendor_dir) {
                let InstalledPackage { name, dir, autoload, dev } = package;
                layout.add_autoload(&normalize(&dir), &autoload, dev, Origin::Package(name), true);
            }
        }
        let include_paths: Vec<PathBuf> = config
            .include_paths
            .iter()
            .map(|path| normalize(path))
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        for path in &include_paths {
            layout.push_library(LibraryRoot {
                path: path.clone(),
                is_file: path.is_file(),
                origin: Origin::IncludePath,
                base: path.clone(),
                exclude_from_classmap: Vec::new(),
            });
        }
        // After every include path is known: what one of them covers is not
        // walked a second time for a manifest's sake.
        for path in &include_paths {
            layout.add_include_manifests(path);
        }
        layout
    }

    /// The `composer.json` an include path brings: its own, and, when it is
    /// a Composer vendor directory (it has `composer/installed.json`), the
    /// one of the project that installed it. What they autoload from outside
    /// the include paths is indexed with them, and their namespaces are known.
    fn add_include_manifests(&mut self, path: &Path) {
        if path.is_file() {
            return;
        }
        let mut dirs = vec![path.to_path_buf()];
        let owner = path.parent().filter(|_| path.join("composer").join("installed.json").is_file());
        if let Some(owner) = owner {
            dirs.push(owner.to_path_buf());
        }
        for dir in dirs {
            let file = dir.join("composer.json");
            // The project's own manifest is read already.
            if dir == self.root || self.manifests.contains(&file) {
                continue;
            }
            let manifest = RootManifest::read(&dir);
            let is_owner = dir != path;
            if is_owner && manifest.as_ref().is_some_and(|m| normalize(&dir.join(&m.vendor_dir)) != path) {
                // The folder above keeps its packages elsewhere: this one isn't its vendor directory.
                continue;
            }
            self.manifests.push(file);
            if let Some(manifest) = manifest {
                self.add_autoload(&dir, &manifest.autoload, false, Origin::IncludePath, false);
                self.add_autoload(&dir, &manifest.autoload_dev, true, Origin::IncludePath, false);
            }
        }
    }

    /// Whether the files below `path` (or `path` itself, a PHP file) are
    /// found without a library root of their own: by the project walk, or
    /// below an include path.
    fn is_covered(&self, path: &Path) -> bool {
        self.in_project_walk(path)
            || self.libraries.iter().any(|library| {
                library.origin == Origin::IncludePath && !library.is_file && path.starts_with(&library.path)
            })
    }

    /// Records one autoload section of the package in `base`.
    fn add_autoload(&mut self, base: &Path, autoload: &Autoload, dev: bool, origin: Origin, use_excludes: bool) {
        let package = match &origin {
            Origin::Package(name) => Some(name.clone()),
            _ => None,
        };
        let excludes: Vec<String> = if use_excludes { autoload.exclude_from_classmap.clone() } else { Vec::new() };
        let library = |layout: &mut Self, rel: &str, is_file: bool| {
            let path = normalize(&base.join(rel));
            // The project's own paths inside the walk are already covered by
            // it, except a `files` entry the walk skips for its extension.
            let covered = match origin {
                Origin::Project => layout.in_project_walk(&path),
                Origin::IncludePath => layout.is_covered(&path),
                Origin::Package(_) => false,
            };
            if covered && (!is_file || is_php_path(&path)) {
                return;
            }
            layout.push_library(LibraryRoot {
                path,
                is_file,
                origin: origin.clone(),
                base: base.to_path_buf(),
                exclude_from_classmap: excludes.clone(),
            });
        };
        for (standard, rules) in [(AutoloadStandard::Psr4, &autoload.psr4), (AutoloadStandard::Psr0, &autoload.psr0)] {
            for (prefix, dirs) in rules {
                for dir in dirs {
                    self.autoload.push(NamespaceRoot {
                        prefix: prefix.clone(),
                        dir: normalize(&base.join(dir)),
                        standard,
                        dev,
                        package: package.clone(),
                    });
                    library(self, dir, false);
                }
            }
        }
        for entry in &autoload.classmap {
            let is_file = base.join(entry).is_file();
            library(self, entry, is_file);
        }
        for file in &autoload.files {
            library(self, file, true);
            // thecodingmachine/safe's `generated/filesystem.php` only
            // `require_once`s `generated/8.3/filesystem.php`, which declares
            // the functions.
            if package.is_some() {
                let package_dir = normalize(base);
                for required in required_files(&normalize(&base.join(file))) {
                    if let Ok(rel) = required.strip_prefix(&package_dir) {
                        library(self, &rel.to_string_lossy(), true);
                    }
                }
            }
        }
    }

    fn push_library(&mut self, library: LibraryRoot) {
        if !self.libraries.contains(&library) {
            self.libraries.push(library);
        }
    }

    /// The project folder (normalized).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The Composer vendor directory (normalized; it need not exist).
    pub fn vendor_dir(&self) -> &Path {
        &self.vendor_dir
    }

    /// Whether the project has a readable root `composer.json`.
    pub fn has_composer(&self) -> bool {
        self.has_manifest
    }

    /// The namespace ⇄ directory mapping.
    pub fn autoload(&self) -> &AutoloadMap {
        &self.autoload
    }

    /// Whether a change to `path` changes the layout itself, so it must be
    /// loaded again: the root `composer.json` or `installed.json`, or the
    /// `composer.json` of an include path.
    pub fn is_manifest(&self, path: &Path) -> bool {
        let path = normalize(path);
        path == self.root.join("composer.json")
            || path == self.vendor_dir.join("composer").join("installed.json")
            || self.manifests.contains(&path)
    }

    /// Whether `other` takes in the same files with the same namespaces: a
    /// manifest changed (a branch's `require` versions, scripts) but what
    /// it autoloads didn't, so the files need not be walked again.
    pub fn maps_files_as(&self, other: &Self) -> bool {
        self.root == other.root
            && self.vendor_dir == other.vendor_dir
            && self.has_manifest == other.has_manifest
            && self.excludes == other.excludes
            && self.libraries == other.libraries
            && self.autoload == other.autoload
            && self.manifests == other.manifests
    }

    /// Whether `path` is below the project folder, outside the vendor directory.
    fn in_project_walk(&self, path: &Path) -> bool {
        path.starts_with(&self.root) && !path.starts_with(&self.vendor_dir)
    }

    /// Whether the excluded folders or patterns rule out `path`.
    fn is_excluded(&self, path: &Path) -> bool {
        match path.strip_prefix(&self.root) {
            Ok(rel) if !rel.as_os_str().is_empty() => self.matcher.is_excluded(rel),
            _ => false,
        }
    }

    /// Why `path` belongs to the project, or `None` when it doesn't. The
    /// project itself wins over a package, and a package over an include path.
    pub fn origin_of(&self, path: &Path) -> Option<Origin> {
        self.origin_with(path, &mut self.ignore_rules())
    }

    /// The ignore files of the project walk, for [`origin_with`](Self::origin_with).
    pub fn ignore_rules(&self) -> IgnoreRules {
        IgnoreRules::new(&self.root)
    }

    /// [`origin_of`](Self::origin_of) for one path of a batch, reading each
    /// ignore file once for the batch.
    pub fn origin_with(&self, path: &Path, ignores: &mut IgnoreRules) -> Option<Origin> {
        let path = normalize(path);
        if self.is_excluded(&path) {
            return None;
        }
        if self.in_project_walk(&path) && is_php_path(&path) && !ignores.is_ignored(&path) {
            return Some(Origin::Project);
        }
        self.libraries.iter().filter(|library| library.contains(&path)).map(|library| library.origin.clone()).min()
    }

    /// Every file of the project with its [`Origin`], sorted by path. Stops
    /// with `Cancelled` between folders once `cancel` is cancelled.
    pub fn files(&self, cancel: &CancellationToken) -> IdeResult<Vec<(PathBuf, Origin)>> {
        let mut found: BTreeMap<PathBuf, Origin> = BTreeMap::new();
        if self.root.is_dir() {
            let mut excludes = self.excludes.clone();
            if let Ok(rel) = self.vendor_dir.strip_prefix(&self.root)
                && !rel.as_os_str().is_empty()
            {
                excludes.push(format!("/{}", rel.to_string_lossy().replace('\\', "/")));
            }
            let collected = Mutex::new(Vec::new());
            crate::project::walk::walk_files(&self.root, &excludes, |path| {
                if !cancel.is_cancelled() && is_php_path(path) {
                    collected.lock().push(normalize(path));
                }
            });
            for path in collected.into_inner() {
                found.insert(path, Origin::Project);
            }
        }
        for library in &self.libraries {
            if cancel.is_cancelled() {
                return Err(IdeError::cancelled());
            }
            for path in library.walk() {
                if self.is_excluded(&path) {
                    continue;
                }
                found
                    .entry(path)
                    .and_modify(|origin| *origin = origin.clone().min(library.origin.clone()))
                    .or_insert_with(|| library.origin.clone());
            }
        }
        if cancel.is_cancelled() {
            return Err(IdeError::cancelled());
        }
        Ok(found.into_iter().collect())
    }
}

impl LibraryRoot {
    fn contains(&self, path: &Path) -> bool {
        let inside = if self.is_file { path == self.path } else { path.starts_with(&self.path) && is_php_path(path) };
        inside && !self.excluded_from_classmap(path)
    }

    fn excluded_from_classmap(&self, path: &Path) -> bool {
        if self.exclude_from_classmap.is_empty() {
            return false;
        }
        let Ok(rel) = path.strip_prefix(&self.base) else {
            return false;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        self.exclude_from_classmap.iter().any(|pattern| {
            let pattern = pattern.replace('\\', "/");
            let pattern = pattern.trim_start_matches("./").trim_start_matches('/');
            !pattern.is_empty() && prefix_glob(pattern.as_bytes(), rel.as_bytes())
        })
    }

    /// The files of this root on disk. Library folders are walked without
    /// ignore files (a vendor package's `.gitignore` describes its own
    /// repository, not what's installed); symlinked folders, which Composer
    /// path repositories install, are followed.
    fn walk(&self) -> Vec<PathBuf> {
        if self.is_file {
            return if self.path.is_file() && !self.excluded_from_classmap(&self.path) {
                vec![self.path.clone()]
            } else {
                Vec::new()
            };
        }
        if !self.path.is_dir() {
            return Vec::new();
        }
        let collected = Mutex::new(Vec::new());
        let mut builder = ignore::WalkBuilder::new(&self.path);
        builder.standard_filters(false).follow_links(true);
        builder.filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
        builder.build_parallel().run(|| {
            Box::new(|result| {
                match result {
                    Ok(entry) if entry.file_type().is_some_and(|ft| ft.is_file()) => {
                        let path = normalize(entry.path());
                        if self.contains(&path) {
                            collected.lock().push(path);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!("php layout walk: {e}"),
                }
                ignore::WalkState::Continue
            })
        });
        collected.into_inner()
    }
}

/// Whether `path` has one of the [`PHP_EXTENSIONS`], or one the editor added
/// ([`add_php_extensions`]).
pub fn is_php_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else { return false };
    if PHP_EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(ext)) {
        return true;
    }
    let more = MORE_PHP_EXTENSIONS.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    more.iter().any(|known| known.eq_ignore_ascii_case(ext))
}

/// The existing PHP files `file` loads with `require`/`include` (`_once` or
/// not) of a path written as `__DIR__ . '/…'` or `dirname(__FILE__) . '/…'`,
/// and the ones those load in turn, a few levels deep. Composer loads a
/// package's `files` entries; what they load is the package's code too.
fn required_files(file: &Path) -> Vec<PathBuf> {
    const DEPTH: usize = 3;
    let mut out: Vec<PathBuf> = Vec::new();
    let mut todo = vec![(file.to_path_buf(), 0)];
    while let Some((file, depth)) = todo.pop() {
        let (Some(dir), Ok(text)) = (file.parent(), std::fs::read_to_string(&file)) else { continue };
        for statement in text.split(';') {
            let lower = statement.to_ascii_lowercase();
            if !lower.contains("require") && !lower.contains("include") {
                continue;
            }
            let Some(at) = ["__DIR__", "dirname(__FILE__)"].iter().find_map(|base| {
                let at = statement.find(base)?;
                Some(at + base.len())
            }) else {
                continue;
            };
            let rest = statement[at..].trim_start();
            let Some(rest) = rest.strip_prefix('.').map(str::trim_start) else { continue };
            let Some(quote) = rest.chars().next().filter(|c| matches!(c, '\'' | '"')) else { continue };
            let Some(end) = rest[1..].find(quote) else { continue };
            let rel = &rest[1..1 + end];
            if rel.contains(['$', '{']) {
                continue;
            }
            let path = normalize(&dir.join(rel.trim_start_matches(['/', '\\'])));
            if is_php_path(&path) && path.is_file() && path != file && !out.contains(&path) {
                out.push(path.clone());
                if depth + 1 < DEPTH {
                    todo.push((path, depth + 1));
                }
            }
        }
    }
    out
}

/// Composer's `exclude-from-classmap` match: `**` is anything, `*` anything
/// but `/`, and the pattern only has to match the start of the path (Composer
/// turns it into an unanchored-at-the-end regex the same way).
fn prefix_glob(pattern: &[u8], path: &[u8]) -> bool {
    match pattern {
        [] => true,
        [b'*', b'*', rest @ ..] => (0..=path.len()).any(|i| prefix_glob(rest, &path[i..])),
        [b'*', rest @ ..] => {
            for i in 0..=path.len() {
                if prefix_glob(rest, &path[i..]) {
                    return true;
                }
                if path.get(i) == Some(&b'/') {
                    break;
                }
            }
            false
        }
        [c, rest @ ..] => path.first() == Some(c) && prefix_glob(rest, &path[1..]),
    }
}

/// Removes `.` components and folds `..` into their parent, without touching
/// the disk (the paths may not exist, and symlinks must stay as written).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}
