//! What typing costs the engine, as an editor drives it:
//! `cargo run --release -p phoxite --example typing_profile -- <app dir> <file> [other open files…]`
//! opens the engine on a Laravel application (its index cached in
//! `target/typing-profile`), opens the files, waits for their inspections,
//! then types 51 characters into `<file>` one every 150 ms, asking for
//! completion and highlights after each keystroke the way OpenIDEA does, and
//! waits 20 s more. Twice: a method signature after the first `const` line
//! (each keystroke changes the declarations), then a comment at the end of
//! the first `return` line (none does). It prints the process's CPU time,
//! the completions' summed wall time and the inspections published.
//! Windows only: the CPU time comes from `Get-Process`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use phoxite::base::{CancellationToken, DocId, IdeEvent, Pos, SharedSink};
use phoxite::engine::{CACHE_SUBDIR, EngineConfig, PhpEngine};
use phoxite::project::LayoutConfig;
use phoxite::stubs::StubFilter;

const WAIT: Duration = Duration::from_secs(600);
const TYPED: &str = "public function displayLabel(string $prefix): string";
const KEYSTROKE: Duration = Duration::from_millis(150);
const SETTLE: Duration = Duration::from_secs(20);

fn cpu_seconds() -> f64 {
    let script = format!("(Get-Process -Id {}).TotalProcessorTime.TotalSeconds", std::process::id());
    let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().replace(',', ".").parse().unwrap_or(f64::NAN)
}

fn utf16(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

struct Scenario {
    name: &'static str,
    /// The line typed at the end of (0-based), and what goes before the typed text.
    line: usize,
    prefix: &'static str,
}

fn type_into(
    engine: &PhpEngine,
    doc: DocId,
    version: &mut u32,
    original: &str,
    scenario: &Scenario,
    published: &AtomicUsize,
) {
    let lines: Vec<&str> = original.split('\n').collect();
    let base_line = lines[scenario.line];
    let (caret_line, start_col, head) = if scenario.prefix.starts_with('\n') {
        (scenario.line as u32 + 1, utf16(&scenario.prefix[1..]), format!("{base_line}{}", scenario.prefix))
    } else {
        (scenario.line as u32, utf16(base_line) + utf16(scenario.prefix), format!("{base_line}{}", scenario.prefix))
    };
    let before = lines[..scenario.line].join("\n");
    let after = lines[scenario.line + 1..].join("\n");
    let published_before = published.load(Ordering::SeqCst);
    let cpu_before = cpu_seconds();
    let started = Instant::now();
    let mut completing = Duration::ZERO;
    for (k, _) in TYPED.char_indices().chain(std::iter::once((TYPED.len(), ' '))).skip(1) {
        let tick = Instant::now();
        let text = format!("{before}\n{head}{}\n{after}", &TYPED[..k]);
        *version += 1;
        engine.document_changed(doc, *version, &text);
        let pos = Pos::new(caret_line, start_col + utf16(&TYPED[..k]));
        let asked = Instant::now();
        let _ = engine.completion(doc, pos, None, &CancellationToken::new());
        completing += asked.elapsed();
        let _ = engine.string_highlights(doc, pos);
        std::thread::sleep(KEYSTROKE.saturating_sub(tick.elapsed()));
    }
    let typing = started.elapsed();
    std::thread::sleep(SETTLE);
    let cpu = cpu_seconds() - cpu_before;
    println!(
        "{:<10} cpu {cpu:>6.2} s  (typing {:.1} s + {} s)  completions {:>5} ms  published {}",
        scenario.name,
        typing.as_secs_f64(),
        SETTLE.as_secs(),
        completing.as_millis(),
        published.load(Ordering::SeqCst) - published_before,
    );
    // Back to the file as it was, settled before the next scenario.
    *version += 1;
    engine.document_changed(doc, *version, original);
    engine.modification_count();
    assert!(engine.wait_inspections(WAIT));
    std::thread::sleep(Duration::from_secs(5));
}

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [root, file, others @ ..] = args.as_slice() else {
        eprintln!("usage: typing_profile <app dir> <file> [other open files…]");
        std::process::exit(2);
    };
    let root = dunce::canonicalize(root).unwrap();
    let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/typing-profile");
    let published = Arc::new(AtomicUsize::new(0));
    let sink: SharedSink = {
        let published = published.clone();
        Arc::new(move |e: IdeEvent| {
            if matches!(e, IdeEvent::Diagnostics { ref items, .. } if !items.is_empty()) {
                published.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    let config = EngineConfig {
        cache_dir: cache.join(CACHE_SUBDIR),
        layout: LayoutConfig { root: root.clone(), ..LayoutConfig::default() },
        stubs: StubFilter::default(),
    };
    let engine = PhpEngine::open(config, sink).expect("engine opens");
    assert!(engine.wait_idle(WAIT));

    let mut next = 1u32;
    let mut open = |path: &Path| {
        let path = root.join(path);
        let text = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
        let doc = DocId(next);
        next += 1;
        engine.document_opened(doc, &path, 1, &text);
        (doc, text)
    };
    for other in others {
        open(other);
    }
    let (doc, original) = open(file);
    assert!(engine.wait_inspections(WAIT));
    std::thread::sleep(Duration::from_secs(3));

    let line_of = |needle: &str| original.split('\n').position(|l| l.trim_start().starts_with(needle)).unwrap();
    let scenarios = [
        Scenario { name: "signature", line: line_of("public const"), prefix: "\n    " },
        Scenario { name: "body", line: line_of("return "), prefix: " // " },
    ];
    let mut version = 1;
    if std::env::var_os("TYPING_COSTS").is_some() {
        costs(&engine, doc, &mut version, &original, &scenarios);
        return;
    }
    for scenario in &scenarios {
        type_into(&engine, doc, &mut version, &original, scenario, &published);
    }
}

/// One inspection and one completion of `doc`, timed: warm, then right after
/// one keystroke of each scenario.
fn costs(engine: &PhpEngine, doc: DocId, version: &mut u32, original: &str, scenarios: &[Scenario]) {
    let time = |label: &str, pos: Pos| {
        let cpu = cpu_seconds();
        let t = Instant::now();
        engine.inspect(doc, &CancellationToken::new());
        let inspect = t.elapsed();
        let cpu_inspect = cpu_seconds() - cpu;
        let t = Instant::now();
        let _ = engine.completion(doc, pos, None, &CancellationToken::new());
        let complete = t.elapsed();
        println!(
            "{label:<28} inspect {:>5} ms (cpu {:>5.2} s)  completion {:>5} ms",
            inspect.as_millis(),
            cpu_inspect,
            complete.as_millis()
        );
    };
    let lines: Vec<&str> = original.split('\n').collect();
    for scenario in scenarios {
        for k in [10, 11, 12] {
            let before = lines[..scenario.line].join("\n");
            let after = lines[scenario.line + 1..].join("\n");
            let text = format!("{before}\n{}{}{}\n{after}", lines[scenario.line], scenario.prefix, &TYPED[..k]);
            *version += 1;
            engine.document_changed(doc, *version, &text);
            let line = scenario.line as u32 + u32::from(scenario.prefix.starts_with('\n'));
            let col = if scenario.prefix.starts_with('\n') {
                utf16(&scenario.prefix[1..])
            } else {
                utf16(lines[scenario.line]) + utf16(scenario.prefix)
            } + utf16(&TYPED[..k]);
            time(&format!("{} keystroke {k}", scenario.name), Pos::new(line, col));
            time(&format!("{} again", scenario.name), Pos::new(line, col));
        }
    }
}
