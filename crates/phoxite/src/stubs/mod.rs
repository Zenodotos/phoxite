//! Built-in declarations from the bundled
//! [phpstorm-stubs](https://github.com/JetBrains/phpstorm-stubs): `strlen`,
//! `ArrayIterator`, `PHP_EOL` and the rest of PHP and its extensions.
//!
//! - **What ships:** the pinned release's extension folders (only their
//!   `.php` files, plus `LICENSE` and `README.md`) are checked in as one
//!   deflated archive, `crates/phoxite/stubs/phpstorm-stubs.zip`, and
//!   embedded in the binary with `include_bytes!`. That follows how the repo
//!   bundles other third-party assets (the Lombok jar is checked in too) and
//!   keeps builds offline. `scripts/php-stubs.sh` rebuilds it from the
//!   pinned tag ([`STUBS_TAG`], [`STUBS_COMMIT`]).
//! - **Why sources, not summaries:** the summary format changes with almost
//!   every phase ([`crate::summary::SCHEMA_VERSION`]), and hover and goto
//!   definition need the stub text anyway (descriptions are not kept in
//!   summaries). So the archive holds the PHP sources, and
//!   [`BundledStubs::get`] unpacks, parses and summarises them once per
//!   process, in parallel, into the ready-made set every project filters.
//! - **Filtering** ([`BundledStubs::summaries`] with a [`StubFilter`]):
//!   - by extension: each top-level folder is a stub set (`standard`,
//!     `SPL`, `Zend OPcache`, …), compared with
//!     [`crate::base::settings::stub_key`]; a project's sets come from
//!     [`PhpConfig::stub_sets`];
//!   - by PHP version ([`PhpConfig::language_level`], else
//!     [`PhpVersion::LATEST`]): a declaration or parameter whose
//!     `#[PhpStormStubsElementAvailable(from, to)]` range excludes the
//!     version is dropped, and in the sets bundled with PHP (the
//!     [defaults](crate::base::settings::default_stub_sets)) so is one whose
//!     docblock says `@since` a later version or `@removed` in an earlier
//!     one (other extensions use `@since` for their own versions);
//!   - `#[LanguageLevelTypeAware(['8.0' => 'T', …], default: 'D')]` picks the
//!     type for the version: the entry with the highest version not above it,
//!     else the default (`''` for no type).
//!
//! Stub paths are relative to the archive root and use `/`
//! (`standard/standard_1.php`); [`STUB_ROOT`] is the logical folder they are
//! parsed under.

mod rules;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::base::settings::PhpConfig;
use rayon::prelude::*;

use crate::summary::{
    ClassLike, ConstantDecl, DocBlock, DocParam, DocTemplate, DocType, FileSummary, FunctionDecl, Loc, Param, TypeHint,
    Variance,
};
use crate::syntax::ParsedFile;
use crate::syntax::stack::PARSER_THREAD_STACK;
use rules::Rules;

/// The phpstorm-stubs release in `stubs/phpstorm-stubs.zip`.
pub const STUBS_TAG: &str = "v2026.3";
/// The commit [`STUBS_TAG`] points at.
pub const STUBS_COMMIT: &str = "912ae721089fc48534d3a5795997ee8a2802b8cd";
/// The logical folder stub files are parsed under.
pub const STUB_ROOT: &str = "phpstorm-stubs";

static ARCHIVE: &[u8] = include_bytes!("../../stubs/phpstorm-stubs.zip");

/// A PHP language level: major and minor version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhpVersion {
    pub major: u8,
    pub minor: u8,
}

impl PhpVersion {
    /// The newest version the bundled stubs describe; the level when a
    /// project names none.
    pub const LATEST: Self = Self::new(8, 6);

    pub const fn new(major: u8, minor: u8) -> Self {
        Self { major, minor }
    }

    /// `8`, `8.1`, `8.1.0`, `v8.1`; anything after the minor version is
    /// ignored. `None` when it does not start with a number.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches(['v', 'V']);
        let mut parts = text.split('.');
        let number = |part: &str| -> Option<u8> {
            let digits = &part[..part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len())];
            digits.parse().ok()
        };
        let major = number(parts.next()?)?;
        let minor = parts.next().and_then(number).unwrap_or(0);
        Some(Self { major, minor })
    }
}

impl fmt::Display for PhpVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Which stubs a project sees: its PHP version and its enabled stub sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubFilter {
    pub version: PhpVersion,
    /// Whether the project names its version (settings or `composer.json`);
    /// `false` when `version` is [`PhpVersion::LATEST`] for want of one.
    pub declared: bool,
    /// [`crate::base::settings::stub_key`]s of the enabled sets; `None` enables all.
    extensions: Option<HashSet<String>>,
}

impl StubFilter {
    /// The given stub sets (folder names such as `standard` or
    /// `Zend OPcache`, in any spelling [`crate::base::settings::stub_key`] accepts).
    pub fn new<S: AsRef<str>>(version: PhpVersion, extensions: impl IntoIterator<Item = S>) -> Self {
        let extensions = extensions.into_iter().map(|ext| crate::base::settings::stub_key(ext.as_ref())).collect();
        Self { version, declared: true, extensions: Some(extensions) }
    }

    /// Every bundled stub set.
    pub fn all_extensions(version: PhpVersion) -> Self {
        Self { version, declared: true, extensions: None }
    }

    /// The project's language level and stub sets from the configuration and
    /// its `composer.json`.
    pub fn from_config(root: &Path, config: &PhpConfig) -> Self {
        let declared = config.language_level(root).and_then(|level| PhpVersion::parse(&level));
        Self {
            declared: declared.is_some(),
            ..Self::new(declared.unwrap_or(PhpVersion::LATEST), config.stub_sets(root))
        }
    }

    /// Whether the stub set (a top-level folder) is enabled.
    pub fn includes_extension(&self, extension: &str) -> bool {
        self.extensions.as_ref().is_none_or(|enabled| enabled.contains(&crate::base::settings::stub_key(extension)))
    }
}

impl Default for StubFilter {
    /// Every stub set at the latest PHP version, which no project declared.
    fn default() -> Self {
        Self { declared: false, ..Self::all_extensions(PhpVersion::LATEST) }
    }
}

/// One stub file's declarations as a project sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubFile {
    /// Relative to the archive root, `/`-separated.
    pub path: String,
    /// The stub set: the top-level folder.
    pub extension: String,
    pub summary: FileSummary,
}

/// The built-in declarations for one [`StubFilter`].
#[derive(Clone, Debug, Default)]
pub struct StubSet {
    pub files: Vec<StubFile>,
}

impl StubSet {
    /// The function with this fully qualified name (case-insensitive).
    pub fn function(&self, fqn: &str) -> Option<(&StubFile, &FunctionDecl)> {
        self.files.iter().find_map(|file| Some((file, file.summary.function(fqn)?)))
    }

    /// The class-like with this fully qualified name (case-insensitive).
    pub fn class_like(&self, fqn: &str) -> Option<(&StubFile, &ClassLike)> {
        self.files.iter().find_map(|file| Some((file, file.summary.class_like(fqn)?)))
    }

    /// The constant with this fully qualified name (case-sensitive).
    pub fn constant(&self, fqn: &str) -> Option<(&StubFile, &ConstantDecl)> {
        let fqn = fqn.trim_start_matches('\\');
        self.files.iter().find_map(|file| Some((file, file.summary.constants.iter().find(|c| c.fqn == fqn)?)))
    }
}

/// Every bundled stub file, parsed and summarised, with the availability
/// rules needed to filter it.
pub struct BundledStubs {
    files: Vec<Entry>,
    by_path: HashMap<String, usize>,
}

struct Entry {
    path: String,
    extension: String,
    text: Arc<str>,
    summary: FileSummary,
    rules: Rules,
}

impl BundledStubs {
    /// The embedded stubs, loaded on first use.
    pub fn get() -> &'static Self {
        static STUBS: OnceLock<BundledStubs> = OnceLock::new();
        // Parsed in parallel on a pool of its own, from a thread of its own
        //: the first caller may be a worker of the
        // global pool (Inspect Code, the Laravel model's parts), and a
        // global worker waiting here while the global pool parses (or
        // stealing a task that asks for the stubs again) would wait for
        // itself.
        STUBS.get_or_init(|| {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let pool = rayon::ThreadPoolBuilder::new()
                            .stack_size(PARSER_THREAD_STACK)
                            .build()
                            .expect("a thread pool for the stubs");
                        pool.install(|| Self::load(ARCHIVE))
                    })
                    .join()
                    .expect("loading the stubs")
            })
            .expect("the embedded phpstorm-stubs archive is valid")
        })
    }

    /// Unpacks an archive laid out like `stubs/phpstorm-stubs.zip` and
    /// summarises its `.php` files.
    pub fn load(archive: &[u8]) -> Result<Self, zip::result::ZipError> {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
        let mut sources = Vec::new();
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let path = entry.name()?.into_owned();
            let Some((extension, _)) = path.split_once('/') else { continue };
            if !entry.is_file() || !path.ends_with(".php") {
                continue;
            }
            let mut text = String::with_capacity(entry.size() as usize);
            entry.read_to_string(&mut text)?;
            sources.push((path.clone(), extension.to_owned(), text));
        }
        let core: HashSet<String> =
            crate::base::settings::default_stub_sets().iter().map(|set| crate::base::settings::stub_key(set)).collect();
        let files: Vec<Entry> = sources
            .into_par_iter()
            .map(|(path, extension, text)| {
                let parsed = ParsedFile::parse(&format!("{STUB_ROOT}/{path}"), text);
                let doc_versions = core.contains(&crate::base::settings::stub_key(&extension));
                Entry {
                    summary: FileSummary::extract(&parsed),
                    rules: rules::collect(&parsed, doc_versions),
                    text: parsed.shared_text(),
                    path,
                    extension,
                }
            })
            .collect();
        let by_path = files.iter().enumerate().map(|(i, file)| (file.path.clone(), i)).collect();
        Ok(Self { files, by_path })
    }

    /// The stub file paths, in archive order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|file| file.path.as_str())
    }

    /// The stub sets (top-level folders), sorted.
    pub fn extensions(&self) -> Vec<&str> {
        let mut extensions: Vec<&str> = self.files.iter().map(|file| file.extension.as_str()).collect();
        extensions.sort_unstable();
        extensions.dedup();
        extensions
    }

    /// The text of a stub file.
    pub fn source(&self, path: &str) -> Option<&str> {
        self.by_path.get(path).map(|&i| &*self.files[i].text)
    }

    /// The stub file's path on disk once [materialized](Self::materialize)
    /// below `dir`: `dir/<STUBS_TAG>/<path>`.
    pub fn stub_path(dir: &Path, path: &str) -> PathBuf {
        let mut out = dir.join(STUBS_TAG);
        out.extend(path.split('/'));
        out
    }

    /// Writes the bundled stub file `path` below `dir` (see
    /// [`stub_path`](Self::stub_path)) unless it is already there with the
    /// same length, so goto definition can open built-in declarations as
    /// ordinary read-only files. `None` for an unknown path or a write error.
    pub fn materialize(dir: &Path, path: &str) -> Option<PathBuf> {
        let text = Self::get().source(path)?;
        let target = Self::stub_path(dir, path);
        let current = std::fs::metadata(&target).ok().map(|m| m.len());
        if current != Some(text.len() as u64) {
            std::fs::create_dir_all(target.parent()?).ok()?;
            std::fs::write(&target, text).map_err(|e| tracing::warn!("php stubs {}: {e}", target.display())).ok()?;
        }
        Some(target)
    }

    /// The unfiltered summary of a stub file: every declaration, whatever
    /// its PHP version.
    pub fn raw_summary(&self, path: &str) -> Option<&FileSummary> {
        self.by_path.get(path).map(|&i| &self.files[i].summary)
    }

    /// The declarations a project with this filter sees.
    pub fn summaries(&self, filter: &StubFilter) -> StubSet {
        let files = self
            .files
            .par_iter()
            .filter(|file| filter.includes_extension(&file.extension))
            .map(|file| StubFile {
                path: file.path.clone(),
                extension: file.extension.clone(),
                summary: apply(&file.summary, &file.rules, filter.version),
            })
            .collect();
        StubSet { files }
    }
}

/// Removes the top-level `false` of a docblock type when the native type
/// `hint` (a stub's, after its version rules) can't be `false`.
fn drop_false(doc: &mut DocType, hint: &Option<TypeHint>) {
    fn allows_false(hint: &TypeHint) -> bool {
        match hint {
            TypeHint::Builtin(name) => matches!(name.as_str(), "false" | "bool" | "mixed"),
            TypeHint::Nullable(inner) => allows_false(inner),
            TypeHint::Union(members) => members.iter().any(allows_false),
            _ => false,
        }
    }
    let Some(hint) = hint else { return };
    if allows_false(hint) {
        return;
    }
    let mut members = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in doc.0.char_indices() {
        match c {
            '<' | '(' | '{' | '[' => depth += 1,
            '>' | ')' | '}' | ']' => depth -= 1,
            '|' if depth == 0 => {
                members.push(&doc.0[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    members.push(&doc.0[start..]);
    let kept: Vec<&str> = members.iter().copied().filter(|m| !m.trim().eq_ignore_ascii_case("false")).collect();
    if !kept.is_empty() && kept.len() < members.len() {
        doc.0 = kept.join("|");
    }
}

/// A function of PHP whose stub says `array` and `callable` where its
/// elements have types: its templates (with their bounds), the types of the
/// parameters that have one, and what it returns.
struct GenericFunction {
    name: &'static str,
    templates: &'static [(&'static str, Option<&'static str>)],
    params: &'static [(&'static str, &'static str)],
    returns: Option<&'static str>,
}

const KEY: (&str, Option<&str>) = ("K", Some("array-key"));
const VALUE: (&str, Option<&str>) = ("T", None);

/// The array functions that keep the types of the elements they are given,
/// as PHPStan knows them: a closure passed to one has its parameters typed
/// by the array (`array_map(fn ($user) => …, $users)`), and what comes back
/// has the elements' type.
///
/// `array_filter()`'s callback is given the value: with
/// `ARRAY_FILTER_USE_KEY` it is given the key, which the signature can't say.
const GENERIC_FUNCTIONS: &[GenericFunction] = &[
    GenericFunction {
        name: "array_map",
        templates: &[KEY, VALUE, ("U", None)],
        params: &[("callback", "(callable(T): U)|null"), ("array", "array<K, T>")],
        returns: Some("array<K, U>"),
    },
    GenericFunction {
        name: "array_filter",
        templates: &[KEY, VALUE],
        params: &[("array", "array<K, T>"), ("callback", "(callable(T, K): mixed)|null")],
        returns: Some("array<K, T>"),
    },
    GenericFunction {
        name: "array_find",
        templates: &[KEY, VALUE],
        params: &[("array", "array<K, T>"), ("callback", "callable(T, K): mixed")],
        returns: Some("T|null"),
    },
    GenericFunction {
        name: "usort",
        templates: &[VALUE],
        params: &[("array", "array<T>"), ("callback", "callable(T, T): int")],
        returns: None,
    },
    GenericFunction {
        name: "uasort",
        templates: &[VALUE],
        params: &[("array", "array<T>"), ("callback", "callable(T, T): int")],
        returns: None,
    },
    GenericFunction {
        name: "array_values",
        templates: &[VALUE],
        params: &[("array", "array<T>")],
        returns: Some("list<T>"),
    },
    GenericFunction {
        name: "array_reverse",
        templates: &[KEY, VALUE],
        params: &[("array", "array<K, T>")],
        returns: Some("array<K, T>"),
    },
    GenericFunction {
        name: "array_slice",
        templates: &[KEY, VALUE],
        params: &[("array", "array<K, T>")],
        returns: Some("array<K, T>"),
    },
    GenericFunction {
        name: "array_unique",
        templates: &[KEY, VALUE],
        params: &[("array", "array<K, T>")],
        returns: Some("array<K, T>"),
    },
];

/// Gives `function` the signature [`GENERIC_FUNCTIONS`] has for it.
fn generic_signature(function: &mut FunctionDecl) {
    let Some(generic) = GENERIC_FUNCTIONS.iter().find(|generic| generic.name == function.fqn) else { return };
    let doc = function.doc.get_or_insert_default();
    doc.templates = generic
        .templates
        .iter()
        .map(|(name, bound)| DocTemplate {
            name: (*name).to_owned(),
            variance: Variance::default(),
            bound: bound.map(|bound| DocType(bound.to_owned())),
            default: None,
        })
        .collect();
    for (name, ty) in generic.params {
        let Some(param) = function.params.iter().find(|param| param.name == *name) else { continue };
        let ty = DocType((*ty).to_owned());
        match doc.params.iter_mut().find(|doc| doc.name == *name) {
            Some(doc) => doc.ty = ty,
            None => doc.params.push(DocParam {
                name: (*name).to_owned(),
                ty,
                by_ref: param.by_ref,
                variadic: param.variadic,
            }),
        }
    }
    if let Some(returns) = generic.returns {
        doc.return_type = Some(DocType(returns.to_owned()));
    }
}

/// The summary as seen at `version`: unavailable declarations and
/// parameters dropped, version-dependent types chosen.
fn apply(summary: &FileSummary, rules: &Rules, version: PhpVersion) -> FileSummary {
    let keep = |loc: &Loc| rules.get(&loc.start).is_none_or(|rule| rule.available(version));
    let retype = |loc: &Loc, hint: &mut Option<TypeHint>| {
        if let Some(ty) = rules.get(&loc.start).and_then(|rule| rule.ty.as_ref()) {
            *hint = ty.at(version);
        }
    };
    let params = |params: &mut Vec<Param>| {
        params.retain(|param| keep(&param.name_loc));
        for param in params {
            retype(&param.name_loc, &mut param.type_hint);
        }
    };

    // A docblock written for every version (`@return string|false` on
    // `substr()`, "FALSE prior PHP 8.0") loses the `false` the version's
    // type no longer has; a PHPDoc type the attribute gives for the version
    // (`explode()`'s `['8.0' => 'string[]']`, which no native hint holds)
    // replaces the `@return`.
    let doc_types = |name: &Loc, doc: &mut Option<Box<DocBlock>>, return_type: &Option<TypeHint>, params: &[Param]| {
        let phpdoc = rules
            .get(&name.start)
            .and_then(|rule| rule.ty.as_ref())
            .filter(|ty| ty.at(version).is_none() && !ty.text_at(version).is_empty())
            .map(|ty| ty.text_at(version).to_owned());
        if let Some(text) = phpdoc {
            doc.get_or_insert_default().return_type = Some(DocType(text));
        }
        let Some(doc) = doc else { return };
        if let Some(ty) = &mut doc.return_type {
            drop_false(ty, return_type);
        }
        for param in &mut doc.params {
            if let Some(hint) = params.iter().find(|p| p.name == param.name).map(|p| &p.type_hint) {
                drop_false(&mut param.ty, hint);
            }
        }
    };

    // Deprecated from a later version on: not yet.
    let undeprecate = |loc: &Loc, attributes: &mut Vec<String>| {
        let later = rules.get(&loc.start).and_then(|rule| rule.deprecated_since).is_some_and(|since| version < since);
        if later {
            attributes.retain(|attribute| {
                !attribute.rsplit('\\').next().is_some_and(|name| name.eq_ignore_ascii_case("Deprecated"))
            });
        }
    };

    let mut out = summary.clone();
    out.functions.retain(|function| keep(&function.name_loc));
    for function in &mut out.functions {
        undeprecate(&function.name_loc, &mut function.attributes);
        retype(&function.name_loc, &mut function.return_type);
        params(&mut function.params);
        doc_types(&function.name_loc, &mut function.doc, &function.return_type, &function.params);
        generic_signature(function);
    }
    out.constants.retain(|constant| keep(&constant.name_loc));
    out.class_likes.retain(|class| keep(&class.name_loc));
    for class in &mut out.class_likes {
        undeprecate(&class.name_loc, &mut class.attributes);
        class.methods.retain(|method| keep(&method.name_loc));
        for method in &mut class.methods {
            undeprecate(&method.name_loc, &mut method.attributes);
            retype(&method.name_loc, &mut method.return_type);
            params(&mut method.params);
            doc_types(&method.name_loc, &mut method.doc, &method.return_type, &method.params);
        }
        class.properties.retain(|property| keep(&property.name_loc));
        for property in &mut class.properties {
            retype(&property.name_loc, &mut property.type_hint);
        }
        class.constants.retain(|constant| keep(&constant.name_loc));
        for constant in &mut class.constants {
            retype(&constant.name_loc, &mut constant.type_hint);
        }
        class.cases.retain(|case| keep(&case.name_loc));
    }
    out
}
