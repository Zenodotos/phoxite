use super::*;
use crate::base::event::ServerStatus;
use crate::names::NameKind;

const WAIT: Duration = Duration::from_secs(30);

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    cache: PathBuf,
    events: Arc<Mutex<Vec<IdeEvent>>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let root = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        Self { _tmp: tmp, root, cache: base.join("cache").join(CACHE_SUBDIR), events: Arc::default() }
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn config(&self) -> EngineConfig {
        EngineConfig {
            cache_dir: self.cache.clone(),
            layout: LayoutConfig { root: self.root.clone(), ..LayoutConfig::default() },
            stubs: StubFilter::default(),
        }
    }

    fn open(&self) -> Arc<PhpEngine> {
        let events = self.events.clone();
        let sink: SharedSink = Arc::new(move |e: IdeEvent| events.lock().push(e));
        let engine = PhpEngine::open(self.config(), sink).unwrap();
        assert!(engine.wait_idle(WAIT));
        engine
    }

    fn take_events(&self) -> Vec<IdeEvent> {
        std::mem::take(&mut *self.events.lock())
    }
}

fn class(name: &str) -> String {
    let (ns, short) = name.rsplit_once('\\').unwrap();
    format!("<?php\nnamespace {ns};\n\nclass {short} {{}}\n")
}

fn has_class(engine: &PhpEngine, fqn: &str) -> bool {
    !engine.index().unwrap().declarations(NameKind::ClassLike, fqn).unwrap().is_empty()
}

/// The `(indexing, server status)` sequence of the events, in order.
fn summary(events: &[IdeEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            IdeEvent::IndexState { indexing, .. } => Some(format!("index:{indexing}")),
            IdeEvent::LanguageServer { status, name, .. } => {
                assert_eq!(name, SERVER_NAME);
                Some(format!("server:{status:?}"))
            }
            IdeEvent::LanguageServerRemoved { .. } => Some("server:removed".into()),
            _ => None,
        })
        .collect()
}

#[test]
fn indexes_a_php_project_and_reports_dumb_mode() {
    let f = Fixture::new();
    f.write("composer.json", r#"{"autoload":{"psr-4":{"App\\":"src/"}}}"#);
    f.write("src/Foo.php", &class("App\\Foo"));
    f.write("src/Bar.php", &class("App\\Bar"));
    let engine = f.open();

    let status = engine.status();
    assert_eq!(status.state, EngineState::Ready);
    assert_eq!(status.files, 2);
    assert_eq!(status.declarations, 2);
    assert!(status.persistent);
    assert!(f.cache.join(crate::index::FILE_NAME).is_file());
    assert!(has_class(&engine, "App\\Foo"));
    assert!(engine.layout().unwrap().has_composer());
    assert_eq!(
        summary(&f.take_events()),
        ["server:Starting", "index:true", "index:false", "server:Ready"],
        "dumb mode while indexing, then ready like a language server"
    );
    engine.shutdown();
    assert_eq!(engine.status().state, EngineState::Stopped);
    assert_eq!(summary(&f.take_events()), ["server:removed"]);
    engine.shutdown();
    assert!(f.take_events().is_empty(), "shutting down twice reports nothing");
}

#[test]
fn stays_inactive_without_php_until_a_php_file_appears() {
    let f = Fixture::new();
    f.write("README.md", "# no php here\n");
    let engine = f.open();
    assert_eq!(engine.status().state, EngineState::Inactive);
    assert!(engine.index().is_none());
    assert!(!f.cache.exists(), "no index is created for a project without PHP");
    assert!(f.take_events().is_empty(), "an inactive engine is invisible");

    // Other files changing don't wake it.
    let notes = f.write("notes.txt", "x");
    engine.files_changed(&[notes], &[]);
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.status().state, EngineState::Inactive);

    let path = f.write("index.php", "<?php\nfunction main() {}\n");
    engine.files_changed(&[path], &[]);
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.status().state, EngineState::Ready);
    assert_eq!(engine.status().files, 1);
    assert!(!engine.index().unwrap().declarations(NameKind::Function, "main").unwrap().is_empty());
    assert_eq!(summary(&f.take_events()), ["server:Starting", "index:true", "index:false", "server:Ready"]);
}

#[test]
fn applies_watcher_batches() {
    let f = Fixture::new();
    let foo = f.write("src/Foo.php", &class("App\\Foo"));
    f.write("src/sub/Deep.php", &class("App\\Sub\\Deep"));
    f.write("src/sub/Deeper.php", &class("App\\Sub\\Deeper"));
    let engine = f.open();
    assert_eq!(engine.status().files, 3);
    f.take_events();
    let before = engine.modification_count();

    // Modified, created.
    std::fs::write(&foo, class("App\\Renamed")).unwrap();
    let baz = f.write("src/Baz.php", &class("App\\Baz"));
    engine.files_changed(&[foo.clone(), baz], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(engine.modification_count() > before, "batches bump the modification counter");
    assert!(!has_class(&engine, "App\\Foo"));
    assert!(has_class(&engine, "App\\Renamed"));
    assert!(has_class(&engine, "App\\Baz"));
    assert_eq!(engine.status().files, 4);

    // A removed folder takes its files along.
    let sub = f.root.join("src").join("sub");
    std::fs::remove_dir_all(&sub).unwrap();
    engine.files_changed(&[], &[sub]);
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "App\\Sub\\Deep"));
    assert!(!has_class(&engine, "App\\Sub\\Deeper"));
    assert_eq!(engine.status().files, 2);

    // A removed file.
    std::fs::remove_file(&foo).unwrap();
    engine.files_changed(&[], &[foo]);
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "App\\Renamed"));
    assert_eq!(engine.status().files, 1);

    // A folder moved in is walked.
    let moved = f.root.join("lib");
    std::fs::create_dir_all(moved.join("inner")).unwrap();
    std::fs::write(moved.join("inner").join("Moved.php"), class("Lib\\Moved")).unwrap();
    engine.files_changed(&[moved], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "Lib\\Moved"));

    assert!(summary(&f.take_events()).is_empty(), "small batches don't enter dumb mode");
}

/// A Laravel app compiles a view on each request after its template changed,
/// into the gitignored `storage/framework/views`: the editor reports it, and
/// nothing is indexed, dropped or inspected again for it (issue #20).
#[test]
fn gitignored_php_files_changing_change_nothing() {
    let f = Fixture::new();
    std::fs::create_dir(f.root.join(".git")).unwrap();
    f.write(".gitignore", "/storage/framework/views/*.php\n/bootstrap/cache/*.php\n");
    let user = f.write("app/User.php", &class("App\\User"));
    let engine = f.open();
    assert_eq!(engine.status().files, 1);
    let before = engine.modification_count();

    let view = f.write("storage/framework/views/0a1b2c.php", &class("Compiled\\View"));
    let cache = f.write("bootstrap/cache/packages.php", "<?php return [];\n");
    engine.files_changed(&[view.clone(), cache], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "Compiled\\View"));
    assert_eq!(engine.status().files, 1);
    assert_eq!(engine.modification_count(), before, "an ignored file drops no cache");

    // Removed again (the app clears its views): nothing either.
    std::fs::remove_file(&view).unwrap();
    engine.files_changed(&[], &[view]);
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.status().files, 1);

    // A project file touched without a change re-inspects nothing.
    std::fs::write(&user, class("App\\User")).unwrap();
    let before = engine.modification_count();
    engine.files_changed(std::slice::from_ref(&user), &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "App\\User"));
    assert!(engine.modification_count() <= before + 1, "only the batch's own bump");
}

#[test]
fn files_ignored_after_they_were_indexed_are_dropped() {
    let f = Fixture::new();
    std::fs::create_dir(f.root.join(".git")).unwrap();
    f.write("app/User.php", &class("App\\User"));
    let old = f.write("legacy/Old.php", &class("Legacy\\Old"));
    let engine = f.open();
    assert!(has_class(&engine, "Legacy\\Old"));

    f.write(".gitignore", "/legacy/\n");
    engine.files_changed(&[old], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "Legacy\\Old"));
    assert_eq!(engine.status().files, 1);
}

#[test]
fn layout_changes_rescan() {
    let f = Fixture::new();
    f.write("src/Foo.php", &class("App\\Foo"));
    f.write("legacy/Old.php", &class("Legacy\\Old"));
    let outside = f.root.parent().unwrap().join("platform");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("Base.php"), class("Platform\\Base")).unwrap();
    let engine = f.open();
    assert!(has_class(&engine, "Legacy\\Old"));
    assert!(!has_class(&engine, "Platform\\Base"));
    f.take_events();

    // Excluded folders and include paths from the settings.
    engine.set_layout_config(LayoutConfig {
        root: f.root.clone(),
        include_paths: vec![outside.clone()],
        excludes: vec!["/legacy".into()],
    });
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "Legacy\\Old"));
    assert!(has_class(&engine, "Platform\\Base"));
    assert_eq!(summary(&f.take_events()), ["server:Busy", "index:true", "index:false", "server:Ready"]);

    // An excluded file changing is not indexed.
    let old = f.write("legacy/Old.php", &class("Legacy\\Older"));
    engine.files_changed(&[old], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(!has_class(&engine, "Legacy\\Older"));

    // A composer.json appearing reloads the layout: its classmap now counts.
    let vendorish = f.root.parent().unwrap().join("shared");
    std::fs::create_dir_all(&vendorish).unwrap();
    std::fs::write(vendorish.join("Shared.php"), class("Shared\\Thing")).unwrap();
    let manifest = f.write("composer.json", r#"{"autoload":{"classmap":["../shared/"]}}"#);
    engine.files_changed(&[manifest], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "Shared\\Thing"));

    // So does one appearing in an include path.
    let extra = f.root.parent().unwrap().join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(extra.join("Extra.php"), class("Extra\\Thing")).unwrap();
    assert!(!has_class(&engine, "Extra\\Thing"));
    let manifest = outside.join("composer.json");
    std::fs::write(&manifest, r#"{"autoload":{"psr-4":{"Extra\\":"../extra/"}}}"#).unwrap();
    engine.files_changed(&[manifest], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "Extra\\Thing"));
}

#[test]
fn a_manifest_change_that_keeps_the_autoload_is_not_a_rescan() {
    let f = Fixture::new();
    f.write("composer.json", r#"{"require":{"php":"^7.2"},"autoload":{"psr-4":{"App\\":"src/"}}}"#);
    f.write("src/Foo.php", &class("App\\Foo"));
    let shared = f.root.parent().unwrap().join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("Util.php"), class("Shared\\Util")).unwrap();
    let engine = f.open();
    f.take_events();

    // A checkout bringing other versions and a new class: the class is
    // indexed without walking the project again.
    let manifest =
        f.write("composer.json", r#"{"require":{"php":"^7.3","acme/x":"^2"},"autoload":{"psr-4":{"App\\":"src/"}}}"#);
    let bar = f.write("src/Bar.php", &class("App\\Bar"));
    engine.files_changed(&[manifest.clone(), bar], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "App\\Bar"));
    assert!(!has_class(&engine, "Shared\\Util"));
    assert_eq!(engine.status().files, 2);
    assert!(summary(&f.take_events()).is_empty(), "no rescan");

    // The manifest alone.
    engine.files_changed(std::slice::from_ref(&manifest), &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(summary(&f.take_events()).is_empty(), "no rescan");

    // Autoloading another folder walks the project again.
    let manifest = f.write("composer.json", r#"{"autoload":{"psr-4":{"App\\":"src/"},"classmap":["../shared/"]}}"#);
    engine.files_changed(&[manifest], &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(has_class(&engine, "Shared\\Util"));
    assert_eq!(summary(&f.take_events()), ["server:Busy", "index:true", "index:false", "server:Ready"]);
}

#[test]
fn open_documents_override_the_disk() {
    let f = Fixture::new();
    let foo = f.write("src/Foo.php", &class("App\\Foo"));
    let engine = f.open();
    let names = |engine: &PhpEngine| -> Vec<String> {
        engine.summary(&foo).unwrap().unwrap().class_likes.iter().map(|c| c.fqn.clone()).collect()
    };
    assert_eq!(names(&engine), ["App\\Foo"]);

    let doc = DocId::next();
    let before = engine.modification_count();
    engine.document_opened(doc, &foo, 1, &class("App\\Open"));
    assert_eq!(names(&engine), ["App\\Open"]);
    engine.document_changed(doc, 3, &class("App\\Edited"));
    assert_eq!(names(&engine), ["App\\Edited"]);
    // A late, older version doesn't win.
    engine.document_changed(doc, 2, &class("App\\Stale"));
    assert_eq!(names(&engine), ["App\\Edited"]);
    assert_eq!(engine.open_document(&foo).unwrap().version, 3);
    assert!(engine.parsed_document(doc).is_some());
    assert!(engine.modification_count() >= before + 2, "edits bump the modification counter");

    engine.document_closed(doc);
    assert!(engine.open_document(&foo).is_none());
    assert!(engine.parsed_document(doc).is_none());
    assert_eq!(names(&engine), ["App\\Foo"], "closed: the file on disk counts again");
}

/// An editor opening a file to read it (OpenIDEA's implementation gutter
/// opens each supertype's file) changes nothing the index answers: the
/// caches stay.
#[test]
fn opening_and_closing_an_unchanged_file_keep_the_caches() {
    let f = Fixture::new();
    let text = class("App\\Foo");
    let foo = f.write("src/Foo.php", &text);
    let engine = f.open();

    let before = engine.modification_count();
    let doc = DocId::next();
    engine.document_opened(doc, &foo, 1, &text);
    assert_eq!(engine.modification_count(), before, "opened as indexed");
    engine.document_closed(doc);
    assert_eq!(engine.modification_count(), before, "closed as indexed");

    // Other text than the index's, a file the index doesn't have, and an
    // edit (even one back to the indexed text) all count.
    engine.document_opened(doc, &foo, 1, &class("App\\Open"));
    assert!(engine.modification_count() > before);
    engine.document_closed(doc);
    let before = engine.modification_count();
    engine.document_opened(doc, &f.root.join("src/Fresh.php"), 1, &class("App\\Fresh"));
    assert!(engine.modification_count() > before, "a file the index doesn't have");
    engine.document_closed(doc);
    let before = engine.modification_count();
    engine.document_opened(doc, &foo, 1, &text);
    engine.document_changed(doc, 2, &class("App\\Edited"));
    engine.document_changed(doc, 3, &text);
    engine.document_closed(doc);
    assert!(engine.modification_count() > before, "edited while open");

    // Line endings the editor normalized aren't the indexed text: offsets differ.
    let crlf = f.write("src/Crlf.php", "<?php\r\nnamespace App;\r\n\r\nclass Crlf {}\r\n");
    engine.files_changed(std::slice::from_ref(&crlf), &[]);
    assert!(engine.wait_idle(WAIT));
    let before = engine.modification_count();
    engine.document_opened(doc, &crlf, 1, "<?php\nnamespace App;\n\nclass Crlf {}\n");
    assert!(engine.modification_count() > before, "normalized line endings");
    engine.document_closed(doc);
}

#[test]
fn declarations_only_an_open_buffer_has_follow_its_edits() {
    let f = Fixture::new();
    f.write("src/Foo.php", &class("App\\Foo"));
    let engine = f.open();
    let fresh = f.root.join("src/Fresh.php");
    let doc = DocId::next();
    engine.document_opened(doc, &fresh, 1, &class("App\\Fresh"));
    assert!(engine.class_like("App\\Fresh").is_some(), "a new, unsaved file");
    assert!(engine.class_like("App\\Renamed").is_none());

    // The buffer's summary is extracted once per version.
    let document = engine.open_document(&fresh).unwrap();
    assert!(Arc::ptr_eq(&engine.open_summary(&document), &engine.open_summary(&document)));

    engine.document_changed(doc, 2, &class("App\\Renamed"));
    assert!(engine.class_like("App\\Fresh").is_none(), "the old version's summary isn't used");
    assert!(engine.class_like("App\\Renamed").is_some());

    engine.document_closed(doc);
    assert!(engine.class_like("App\\Renamed").is_none());
    assert!(engine.class_like("App\\Foo").is_some());
}

#[test]
fn restart_reuses_the_persistent_index() {
    let f = Fixture::new();
    f.write("src/Foo.php", &class("App\\Foo"));
    let engine = f.open();
    assert_eq!(engine.status().files, 1);
    drop(engine);

    let engine = f.open();
    assert_eq!(engine.status().state, EngineState::Ready);
    assert_eq!(engine.status().files, 1);
    assert!(has_class(&engine, "App\\Foo"));
    let index = engine.index().unwrap();
    // Nothing changed on disk: the restart parsed nothing.
    let stats = index.sync(&[f.root.join("src").join("Foo.php")], &CancellationToken::new()).unwrap();
    assert_eq!(stats.parsed, 0);
}

#[test]
fn shutdown_during_a_scan_leaves_dumb_mode() {
    let f = Fixture::new();
    for i in 0..600 {
        f.write(&format!("src/C{i}.php"), &class(&format!("App\\C{i}")));
    }
    let events = f.events.clone();
    let sink: SharedSink = Arc::new(move |e: IdeEvent| events.lock().push(e));
    let engine = PhpEngine::open(f.config(), sink).unwrap();
    engine.shutdown();
    assert_eq!(engine.status().state, EngineState::Stopped);
    let seen = summary(&f.take_events());
    // Either the scan never began, or it ended (finished or cancelled) and
    // dumb mode was left before the engine went away.
    if let Some(last_index) = seen.iter().rposition(|s| s.starts_with("index:")) {
        assert_eq!(seen[last_index], "index:false", "{seen:?}");
    }
    if !seen.is_empty() {
        assert_eq!(seen.last().unwrap(), "server:removed", "{seen:?}");
    }
    assert!(seen.iter().all(|s| s != &format!("server:{:?}", ServerStatus::Crashed)), "{seen:?}");
}

#[test]
fn a_file_whose_scan_panics_is_left_out() {
    let f = Fixture::new();
    f.write("src/Foo.php", &class("App\\Foo"));
    f.write(&format!("src/{}", crate::index::PANICKING_FILE), &class("App\\Broken"));
    f.write("src/Bar.php", &class("App\\Bar"));
    let engine = f.open();

    assert_eq!(engine.status().state, EngineState::Ready);
    assert_eq!(engine.status().files, 2);
    assert!(has_class(&engine, "App\\Foo") && has_class(&engine, "App\\Bar"));
    assert!(!has_class(&engine, "App\\Broken"));
    assert_eq!(summary(&f.take_events()), ["server:Starting", "index:true", "index:false", "server:Ready"]);
}

#[test]
fn a_scan_that_panics_fails_and_the_next_one_recovers() {
    let f = Fixture::new();
    f.write("src/Foo.php", &class("App\\Foo"));
    let marker = f.write(PANICKING_PROJECT, "");
    let engine = f.open();

    // Those waiting for the worker aren't left waiting (`open` returned),
    // and dumb mode ended. The scan ran twice before the engine gave up.
    let EngineState::Failed(message) = engine.status().state else { panic!("{:?}", engine.status().state) };
    assert!(message.contains("indexing panicked"), "{message}");
    assert_eq!(
        summary(&f.take_events()),
        ["server:Starting", "index:true", "index:false", "server:Busy", "index:true", "index:false", "server:Crashed"]
    );

    std::fs::remove_file(marker).unwrap();
    engine.rescan();
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.status().state, EngineState::Ready);
    assert!(has_class(&engine, "App\\Foo"));
    assert_eq!(summary(&f.take_events()), ["server:Busy", "index:true", "index:false", "server:Ready"]);
}

#[test]
fn resolved_types_are_dropped_on_edit() {
    use crate::types::Type;
    let f = Fixture::new();
    f.write(
        "src/a.php",
        "<?php\nnamespace App;\nfunction a() { return b(); }\nfunction len() { return strlen('x'); }\n",
    );
    let b = f.write("src/b.php", "<?php\nnamespace App;\nfunction b() { return 1; }\n");
    let engine = f.open();

    assert_eq!(engine.resolver().function_return(r"App\a"), Some(Type::Int));
    // Built-in functions come from the bundled stubs (`@return int<0,max>`).
    assert_eq!(engine.resolver().function_return(r"App\len"), Some(Type::int_range(Some(0), None)));
    assert!(engine.cached_types() >= 3);

    // An edit bumps the modification counter, which drops the cache.
    let doc = DocId::next();
    engine.document_opened(doc, &b, 1, "<?php\nnamespace App;\nfunction b() { return 'one'; }\n");
    assert_eq!(engine.cached_types(), 0);
    assert_eq!(engine.resolver().function_return(r"App\a"), Some(Type::string()));
    engine.document_changed(doc, 2, "<?php\nnamespace App;\nfunction b() { return new \\ArrayIterator([]); }\n");
    assert_eq!(engine.resolver().function_return(r"App\a"), Some(Type::named("ArrayIterator")));
    engine.document_closed(doc);
    assert_eq!(engine.resolver().function_return(r"App\a"), Some(Type::Int));
}

const SHOP: &str = "<?php\nnamespace App;\n\nclass Shop\n{\n    public function open(): void\n    {\n        $a = 1;\n    }\n\n    public function close(): int { return 1; }\n}\n";

/// The line of method `name` of `App\Shop` in the current class model.
fn method_line(engine: &PhpEngine, name: &str) -> u32 {
    let model = engine.class_model("App\\Shop").unwrap();
    model.method(name).unwrap().declared().unwrap().name_loc.range.start.line
}

#[test]
fn edits_inside_bodies_keep_the_caches() {
    let f = Fixture::new();
    let shop = f.write("src/Shop.php", SHOP);
    f.write("src/Bank.php", "<?php\nnamespace App;\n\nclass Bank { public function pay(): int { return 1; } }\n");
    let engine = f.open();
    let doc = DocId::next();
    engine.document_opened(doc, &shop, 1, SHOP);
    assert_eq!(method_line(&engine, "close"), 10);
    let bank = engine.class_model(r"App\Bank").unwrap();
    let before = engine.modification_count();

    // Typing inside a body: the declarations are the same, the caches stay.
    let typed = SHOP.replace("$a = 1;", "$a = 1;\n        $b = $this->");
    engine.document_changed(doc, 2, &typed);
    assert_eq!(engine.modification_count(), before, "a body edit leaves the count alone");
    assert!(Arc::ptr_eq(&bank, &engine.class_model(r"App\Bank").unwrap()), "other classes stay cached");
    // The class's own model is built again: its members moved down a line.
    assert_eq!(method_line(&engine, "close"), 11);

    // A changed signature is seen everywhere.
    engine.document_changed(doc, 3, &typed.replace("close(): int", "close(): string"));
    assert!(engine.modification_count() > before, "a signature edit moves the count");
    assert!(!Arc::ptr_eq(&bank, &engine.class_model(r"App\Bank").unwrap()));
    engine.document_closed(doc);
}

#[test]
fn edits_changing_an_inferred_return_count() {
    let f = Fixture::new();
    let text = "<?php\nnamespace App;\n\nclass User\n{\n    public function posts()\n    {\n        return $this->hasMany(Post::class);\n    }\n}\n";
    let user = f.write("src/User.php", text);
    let engine = f.open();
    let doc = DocId::next();
    engine.document_opened(doc, &user, 1, text);
    let before = engine.modification_count();
    // A relation's target is read from its body: other files see it.
    engine.document_changed(doc, 2, &text.replace("Post::class", "Comment::class"));
    assert!(engine.modification_count() > before, "the method's inferred return changed");
    engine.document_closed(doc);
}

#[test]
fn edits_of_scripts_always_count() {
    let f = Fixture::new();
    let routes = f.write("src/routes.php", "<?php\nfoo(function () { return 1; });\n");
    let engine = f.open();
    let doc = DocId::next();
    engine.document_opened(doc, &routes, 1, "<?php\nfoo(function () { return 1; });\n");
    let before = engine.modification_count();
    engine.document_changed(doc, 2, "<?php\nfoo(function () { return 2; });\n");
    assert!(engine.modification_count() > before, "routes, config and translations are read as text");
    engine.document_closed(doc);
}

#[test]
fn saving_an_open_buffer_keeps_the_caches() {
    let f = Fixture::new();
    let shop = f.write("src/Shop.php", SHOP);
    let engine = f.open();
    let doc = DocId::next();
    let typed = SHOP.replace("$a = 1;", "$a = 2;");
    engine.document_opened(doc, &shop, 1, SHOP);
    engine.document_changed(doc, 2, &typed);
    assert_eq!(method_line(&engine, "close"), 10);
    let before = engine.modification_count();

    // The editor saves: the watcher reports the file with the buffer's text.
    std::fs::write(&shop, &typed).unwrap();
    engine.files_changed(std::slice::from_ref(&shop), &[]);
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.modification_count(), before, "a save changes nothing the engine answers from");

    // Saved with Windows line endings: the buffer's are `\n` whatever the
    // file's are, and it is still the same text.
    std::fs::write(&shop, typed.replace('\n', "\r\n")).unwrap();
    engine.files_changed(std::slice::from_ref(&shop), &[]);
    assert!(engine.wait_idle(WAIT));
    assert_eq!(engine.modification_count(), before, "a save with CRLF line endings is a save too");

    // Written by something else: the file on disk differs from the buffer.
    std::fs::write(&shop, SHOP.replace("Shop", "Store")).unwrap();
    engine.files_changed(std::slice::from_ref(&shop), &[]);
    assert!(engine.wait_idle(WAIT));
    assert!(engine.modification_count() > before);
    engine.document_closed(doc);
}

#[test]
fn expression_type_at_a_position() {
    use crate::types::Type;
    let f = Fixture::new();
    f.write("src/repo.php", "<?php\nnamespace App;\nclass Repo { public function find(): ?Book { return null; } }\n");
    f.write("src/book.php", "<?php\nnamespace App;\nclass Book { public string $title = ''; }\n");
    let main = f.write("src/main.php", "<?php\n");
    let engine = f.open();

    let doc = DocId::next();
    let text = "<?php\nnamespace App;\n$book = (new Repo)->find();\n$book?->title;\n$len = strlen('x');\n";
    engine.document_opened(doc, &main, 1, text);
    // `$book` on line 3, across files.
    assert_eq!(engine.type_at(doc, Pos::new(3, 2)), Some(Type::named(r"App\Book").nullable()));
    // The nullsafe access, at its end.
    assert_eq!(engine.type_at(doc, Pos::new(3, 13)), Some(Type::string().nullable()));
    // A built-in function from the stubs.
    assert_eq!(engine.type_at(doc, Pos::new(4, 3)), Some(Type::int_range(Some(0), None)));
    // Not an expression.
    assert_eq!(engine.type_at(doc, Pos::new(1, 3)), None);
    assert_eq!(engine.type_at(DocId::next(), Pos::new(0, 0)), None);
}

#[test]
fn a_function_declared_twice_resolves_to_the_documented_one() {
    use crate::types::{Declarations, Type};
    let f = Fixture::new();
    // WordPress: `wp-admin/includes/noop.php` sorts before `wp-includes/l10n.php`.
    f.write("a/noop.php", "<?php\n/** @ignore */\nfunction __() {}\n");
    f.write("b/l10n.php", "<?php\n/** @return string */\nfunction __($text, $domain = 'default') { return $text; }\n");
    let main = f.write("main.php", "<?php\n");
    let engine = f.open();
    assert_eq!(engine.function("__").unwrap().params.len(), 2);
    let doc = DocId::next();
    engine.document_opened(doc, &main, 1, "<?php\n$msg = __('Hi');\n");
    assert_eq!(engine.type_at(doc, Pos::new(1, 2)), Some(Type::string()));
    let hover = engine.hover(doc, Pos::new(1, 8)).unwrap();
    assert!(hover.markdown.contains("function __($text"), "{}", hover.markdown);
}

#[test]
fn generic_types_with_the_bundled_stubs() {
    use crate::types::Type;
    let f = Fixture::new();
    f.write(
        "src/list.php",
        "<?php\nnamespace App;\nuse ArrayIterator, IteratorAggregate;\n/**\n * @template T\n * @implements IteratorAggregate<int, T>\n */\nclass Items implements IteratorAggregate {\n  /** @param list<T> $items */\n  public function __construct(private array $items = []) {}\n  /** @return ArrayIterator<int, T> */\n  public function getIterator(): ArrayIterator { return new ArrayIterator($this->items); }\n}\nclass Book {}\n",
    );
    let main = f.write("src/main.php", "<?php\n");
    let engine = f.open();

    let doc = DocId::next();
    let text = "<?php\nnamespace App;\n$items = new Items([new Book()]);\nforeach ($items as $book) {}\nforeach ($items->getIterator() as $it) {}\n";
    engine.document_opened(doc, &main, 1, text);
    let book = Some(Type::named(r"App\Book"));
    // Inferred from the constructor.
    assert_eq!(engine.type_at(doc, Pos::new(2, 2)), Some(Type::generic(r"App\Items", vec![Type::named(r"App\Book")])));
    // `foreach` over `IteratorAggregate<int, T>` (stub interfaces), and over
    // the stubs' `ArrayIterator<int, T>`.
    assert_eq!(engine.type_at(doc, Pos::new(3, 22)), book);
    assert_eq!(engine.type_at(doc, Pos::new(4, 37)), book);
}

#[test]
fn array_functions_keep_the_types_of_their_elements() {
    let f = Fixture::new();
    f.write("src/book.php", "<?php\nnamespace App;\nclass Book {}\nclass Title {}\n/** @return list<Book> */\nfunction load(): array { return []; }\n");
    let main = f.write("src/main.php", "<?php\n");
    let engine = f.open();

    let text = "<?php
namespace App;
$books = load();
$titles = array_map(fn($b) => new Title(), $books);
array_map(fn($mapped) => $mapped, $books);
usort($books, function ($left, $right) { return $left <=> $right; });
$sorted = $books;
$kept = array_filter($books, fn($filtered) => $filtered !== null);
$values = array_values($kept);
$found = array_find($books, fn($sought) => $sought !== null);
$slice = array_slice(array_reverse(array_unique($books)), 1);
";
    let doc = DocId::next();
    engine.document_opened(doc, &main, 1, text);
    // The type at the last `$name` of the text.
    let ty = |name: &str| {
        let at = text.rfind(name).unwrap_or_else(|| panic!("{name}"));
        let line = text[..at].matches('\n').count() as u32;
        let col = text[..at].rsplit('\n').next().unwrap_or_default().len() as u32;
        engine.type_at(doc, Pos::new(line, col + 1)).map(|ty| ty.to_string()).unwrap_or_default()
    };
    // A closure's parameters are the array's elements.
    assert_eq!(ty("$mapped"), r"App\Book");
    assert_eq!(ty("$left"), r"App\Book");
    assert_eq!(ty("$filtered"), r"App\Book");
    assert_eq!(ty("$sought"), r"App\Book");
    // What comes back has them, or what the callback makes of them.
    assert_eq!(ty("$titles"), r"array<non-negative-int, App\Title>");
    assert_eq!(ty("$kept"), r"array<non-negative-int, App\Book>");
    assert_eq!(ty("$values"), r"list<App\Book>");
    assert_eq!(ty("$found"), r"?App\Book");
    assert_eq!(ty("$slice"), r"array<non-negative-int, App\Book>");
    // Sorting an array leaves it the array it was.
    assert_eq!(ty("$sorted"), r"list<App\Book>");
}
#[test]
fn phpstorm_meta_from_the_project() {
    use crate::meta::{CallTarget, MetaValue};
    use crate::types::{Context, Type};
    let f = Fixture::new();
    f.write(
        "src/Factory.php",
        "<?php\nnamespace App;\nclass Clock {}\nclass Factory { public function make(string $id): object { return new \\stdClass(); } }\n",
    );
    let meta = f.write(
        ".phpstorm.meta.php",
        r"<?php
namespace PHPSTORM_META;
override(\App\Factory::make(0), map(['clock' => \App\Clock::class]));
expectedArguments(\App\Factory::make(), 0, 'clock');
",
    );
    // A file inside a `.phpstorm.meta.php` directory counts too.
    f.write(
        "lib/.phpstorm.meta.php/more.php",
        r"<?php
namespace PHPSTORM_META;
expectedArguments(\App\Factory::make(), 0, 'timer');
",
    );
    let main = f.write("src/main.php", "<?php\n");
    let engine = f.open();
    assert_eq!(engine.index().unwrap().meta_files().unwrap().len(), 2);

    let factory = Type::named(r"App\Factory");
    let target = CallTarget::Method { receiver: &factory, name: "make" };
    let resolver = engine.resolver();
    let expected = engine.meta().expected_arguments(target, 0, &resolver, &Context::default());
    assert_eq!(expected, [MetaValue::String("clock".into()), MetaValue::String("timer".into())]);

    let doc = DocId::next();
    engine.document_opened(doc, &main, 1, "<?php\nnamespace App;\n(new Factory)->make('clock');\n");
    assert_eq!(engine.type_at(doc, Pos::new(2, 16)), Some(Type::named(r"App\Clock")));

    // Editing the meta file (an open buffer) takes effect at once.
    let meta_doc = DocId::next();
    engine.document_opened(
        meta_doc,
        &meta,
        1,
        r"<?php
namespace PHPSTORM_META;
override(\App\Factory::make(0), map(['clock' => \App\Factory::class]));
",
    );
    assert_eq!(engine.type_at(doc, Pos::new(2, 16)), Some(Type::named(r"App\Factory")));
    engine.document_closed(meta_doc);
    assert_eq!(engine.type_at(doc, Pos::new(2, 16)), Some(Type::named(r"App\Clock")));
}

#[test]
fn laravel_bindings_come_from_the_index_and_open_buffers() {
    use crate::types::Type;
    let f = Fixture::new();
    f.write("lib/Application.php", "<?php\nnamespace Illuminate\\Foundation;\nclass Application {}\n");
    f.write("src/Clock.php", "<?php\nnamespace App;\nclass Clock {}\nclass Timer {}\n");
    f.write(
        "src/AppServiceProvider.php",
        "<?php\nnamespace App;\nclass AppServiceProvider { function register() { $this->app->singleton('clock', Clock::class); } }\n",
    );
    let main = f.write("src/main.php", "<?php\n");
    let added = f.root.join("src/TimerProvider.php");
    let engine = f.open();
    assert_eq!(engine.index().unwrap().laravel_files().unwrap().len(), 1);

    let doc = DocId::next();
    engine.document_opened(doc, &main, 1, "<?php\napp('clock');\napp('timer');\n");
    assert_eq!(engine.type_at(doc, Pos::new(1, 1)), Some(Type::named(r"App\Clock")));
    assert_eq!(engine.type_at(doc, Pos::new(2, 1)), Some(Type::Mixed));

    // A provider only open in the editor counts too.
    let provider = DocId::next();
    engine.document_opened(
        provider,
        &added,
        1,
        "<?php\nnamespace App;\nclass TimerProvider { function register() { $this->app->bind('timer', fn () => new Timer()); } }\n",
    );
    assert_eq!(engine.type_at(doc, Pos::new(2, 1)), Some(Type::named(r"App\Timer")));
}
