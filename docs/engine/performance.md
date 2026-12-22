# PHP engine performance budgets

## Status

Final verification (phase 9.8, 2026-11-11, `cargo bench -p phoxite --bench engine` with the corpora and `LARAVEL_APP_DIR` on Monica):

- **Fixed:** `php_laravel/completion_after_keystroke` had grown to 473 ms and `hover_after_keystroke` to 73 ms (budget 50 ms; 5.7 ms and 2.1 ms in the table below). Every PHPDoc type and docblock parse went through `parser_stack`, which maps a fresh 64 MB stack segment on a thread with a default 2 MB stack (each request's), about a millisecond for one method's parameters. Phase 8.29 added that guard and 9.4.b moved batch work to big-stack threads, but requests still paid it. `phpdoc_stack` now gives the parse only as much stack as its text can nest (64 KB for each `<({[|&?:-!`), so most parses stay where they are. Now 13 ms and 4.1 ms; `php_fixture` completion went from 5.2 ms to 0.8 ms.
- **Fixed in 9.8.b:** `php_laravel_real/model_warm_start` was 155 ms against 150 ms (129 ms in 9.4); now 97 ms. See [Warm start (phase 9.8.b)](#warm-start-phase-98b).
- Everything else is within budget: Monica's Inspect Code takes 6.3 s (budget 20 s), its cold model 231 ms (400 ms), Laravel's cold index 1.8 s.
- Memory (`memory` test, laravel/framework): the engine uses 179 MB after requests (peak 180 MB), Intelephense 333 MB.

The budgets are in `crates/phoxite/benches/shared/workload.rs`. `crates/phoxite/tests/budgets.rs` times each operation and fails when its median is over the budget; CI runs it on every pull request, allowing three times the budget on its shared machines:

```text
cargo test -p phoxite --release --test budgets -- --ignored --nocapture
```

<!-- bench:budgets:start -->
| Measure | Budget | Median |
| --- | --- | --- |
| `php_fixture/cold_index` | 500 ms | 14 ms |
| `php_fixture/warm_start` | 200 ms | 6.7 ms |
| `php_fixture/hover_after_keystroke` | 50 ms | 0.5 ms |
| `php_fixture/completion_after_keystroke` | 50 ms | 0.7 ms |
| `php_fixture/diagnostics_after_edit` | 300 ms | 126 ms |
| `php_laravel/cold_index` | 30.0 s | 1.5 s |
| `php_laravel/warm_start` | 2.0 s | 59 ms |
| `php_laravel/hover_after_keystroke` | 50 ms | 2.3 ms |
| `php_laravel/completion_after_keystroke` | 50 ms | 7.2 ms |
| `php_laravel/diagnostics_after_edit` | 300 ms | 216 ms |

Medians of `tests/budgets.rs` on fixtures/php-library and laravel/framework, release build, 2026-11-17, Windows x86_64, 16 threads.
<!-- bench:budgets:end -->

laravel/framework is the pinned corpus from `scripts/php-corpus.sh`; without the corpus its rows are skipped. A third workload, `php_magento` (the `magento` corpus, `Catalog/Model/ProductRepository.php`), is timed when that corpus is there, which is the nightly run and not the one of each push: 16.2 s cold, 557 ms warm, 2.8 ms hover, 3.5 ms completion and 172 ms diagnostics on 2026-11-26 (Windows x86_64), against budgets of 120 s, 5 s, 50 ms, 50 ms and 300 ms. `node scripts/bench_report.mjs` runs the test and the memory test below and rewrites both tables. The criterion benches in `crates/phoxite/benches/engine.rs` time the same operations (`cargo bench -p phoxite --bench engine`) with their distributions, and the Laravel support budgets, which no test enforces yet.

What the benches measure:

- **Cold index / warm start:** `PhpEngine::open` until `wait_idle` reports the indexes up to date.
- **Hover and completion after a keystroke:** a statement is typed in the open file first (`Eloquent/Builder.php`, 2.5k lines, or the fixture's `Library.php`), so the parse and the type cache are stale, which is the slower case. The background inspection of that edit finishes before the clock starts. Criterion reports means.
- **Diagnostics after an edit:** from `document_changed` until the background run has inspected the new version. This includes the 120 ms debounce and every built-in inspection.

## What it took

Diagnostics after an edit on `Eloquent/Builder.php` took 2.75 s at first. Timing each inspection showed where the time went:

- Function and class lookups that miss the index (`Illuminate\Database\Eloquent\array_merge` before the global `array_merge`, for example) fell back to scanning the open buffers. Any buffer that mentioned the name, as the file being inspected always does, was summarised again (`FileSummary::extract`) for every lookup. `PhpEngine::summary` of an open file did the same. Open documents now keep their summary per version (`PhpEngine::open_summary`), and lookups use it without copying (`shared_summary`).
- Each inspection family (members, variables, calls, control flow) and the deprecation check, through semantic spans, built its own `ExprTypes`, so every function's flow graph was built five times. `InspectionContext` now carries one `ExprTypes`, built in `run_inspections`, together with the names and summary it was built on.
- The unused-parameter check listed every subtype of the class again for each public method. It now does that once per class.

After these changes the inspections on `Builder.php` take about 80 ms.

## Laravel model and Inspect Code (phase 9.4)

The Laravel benches (`php_laravel_app/*` on the fixture app, `php_laravel_real/*` on the application in `LARAVEL_APP_DIR`) are described in [laravel.md](laravel.md#performance-phase-821). Phase 9.4 tightened and added these budgets for the real application (Monica):

| Bench                               | Budget | Monica (2026-11-11)          |
| ----------------------------------- | ------ | ---------------------------- |
| `php_laravel_real/model_cold`       | 400 ms | 230 ms (542 ms in 8.29)      |
| `php_laravel_real/model_warm_start` | 150 ms | 97 ms (155 ms in 9.8; 9.8.b) |
| `php_laravel_real/inspect_code`     | 20 s   | 5.7 s (24.3 s in 9.4; 9.4.b) |

- **Cold model:** `laravel_model()` after `forget_laravel_model()`, which also drops the parts stored in the index database. The regression since 8.23 was per-provider work (every provider file parsed again by each part, one after another) and a second read of the configuration for Jetstream's computed route path. The parts of many files are now read in parallel (`PartReader::parts_of`), independent parts of the model are built at the same time, and the configuration is read once.
- **Warm start:** a new engine on the cache of an earlier session. The per-file parts (configuration keys, translations, routes, provider registrations) are stored in the index database with the content hash, size and modification time of their text, so the new session neither reads nor parses the files that didn't change.
- **Inspect Code:** `PhpEngine::inspect_files` inspects the scope's files in parallel (rayon) after building what they share, reports each as it finishes and stops on cancellation. The host's Inspect Code (`ops::analysis::inspect_code`) uses it. The bench runs every built-in inspection over the application's own PHP files and Blade templates (not `vendor/`).

`cargo run --release -p phoxite --example model_profile -- <app>` prints the time of each part of the model, cold and in a new session.

### Warm start (phase 9.8.b)

In 9.8 Monica's `model_warm_start` took 155 ms. `model_profile` showed it wasn't the stored parts: all ~750 were taken from the index database, and their decoding was a few milliseconds. The time went into work no part stores, done one step after another before anything else could start:

| Step (new session, every part stored)                              | 9.8      | 9.8.b                 |
| ------------------------------------------------------------------ | -------- | --------------------- |
| `LaravelProject::load_with` (JSON, `ide.json`, aliases, providers) | 53–64 ms | ~25 ms                |
| the resolver's Laravel facts (summaries of the files with facts)   | 11–15 ms | built during the load |
| Artisan commands (240 command classes, each file read)             | 48–57 ms | 18 ms                 |

- `installed.json` (735 KB in Monica) was parsed four times, by the load, the class aliases, package discovery and the autoload rules discovery builds (two of them also cloned its package array), and `composer.lock` (717 KB) once more. The load now parses `composer.lock` and `installed.json` at the same time and passes the parsed `installed.json` to the others (`providers::discover`, `class_aliases`, `composer::installed_packages_in`).
- `IdeJson::load` (a walk of `vendor/*/*`), the class aliases (`config/app.php` parsed) and provider discovery don't need each other: they run at the same time once the modules are known.
- `PhpEngine::laravel()` builds the resolver's facts while the project loads, when the project has an `artisan` file (or Laravel support is forced on), and the facts and Symfony facts decode their summaries in parallel.
- Artisan builds its command classes' models and reads their files in parallel, in the same order as before.

Monica, release build, 2026-11-11, `cargo bench -p phoxite --bench engine` with `LARAVEL_APP_DIR` (the machine was busy with other processes, so `model_profile` varied between 113 and 128 ms):

| Bench                               | Budget | 9.8    | 9.8.b  |
| ----------------------------------- | ------ | ------ | ------ |
| `php_laravel_real/model_warm_start` | 150 ms | 155 ms | 97 ms  |
| `php_laravel_real/model_cold`       | 400 ms | 231 ms | 205 ms |
| `php_laravel_real/model_warm`       | 200 ms | —      | 50 ms  |

### Inspect Code scaling (phase 9.4.b)

In 9.4 Inspect Code over Monica took 24.3 s on 16 threads and 74 s on one, scaling only about 3×. `cargo run --release -p phoxite --example inspect_profile -- <app> [threads…]` runs the batch in pools of each thread count and sums the time of each file, which shows how much the files slow each other down. With timers around each stage, the index database's reads (declaration lookups and summary decoding) took 2 s of the 72 s. Even parsing, which shares nothing between threads, ran 8× slower on 16 threads. The cause was the parser's stack guard (`syntax::stack::parser_stack`, from 8.29). Every Mago parse (each file, each docblock, each PHPDoc type) needs 40 MB of free stack for Mago's 512-level limit. A rayon worker has 2 MB, so each parse mapped a new 64 MB stack segment and unmapped it afterwards, and those calls serialize threads on the process's address space. The engine's threads now have stacks of that size (`PARSER_THREAD_STACK`, reserved address space, not committed memory): the worker, the background inspections, and a pool of its own (`on_parser_stacks`) for the batch and the index scan. Callers already on such threads keep their pool.

Monica's own code, 896 files, release build, i7-10875H (8 cores, 16 threads), `inspect_profile`, 2026-11-11:

| Threads | Before (2 MB stacks) | After  | Files' time summed, after |
| ------- | -------------------- | ------ | ------------------------- |
| 1       | 73.2 s               | 32.8 s | 31.5 s                    |
| 4       | 29.2 s               | 11.4 s | 38.6 s                    |
| 16      | 22.3 s               | 5.7 s  | 90.5 s                    |

The bench `php_laravel_real/inspect_code` measures 5.7 s. The rest of the slow-down at 16 threads comes from hyper-threading, since the machine has 8 cores.

## Server CPU in VS Code (2026-12-22)

A replay of what VS Code sends, on a PHP application of 13,624 files that was indexed already, showed three costs:

- **Two scans at the start.** The client pushes the `phoxite` section without `editor`, so `editor.exclude` disappeared and came back with the `workspace/configuration` answer, and each change of the excludes rescans. `State::apply_settings` keeps the last `editor` when the settings have none.
- **Stubs parsed on 2 MB stacks.** The pool that loads the bundled stubs had rayon's default stacks, the cause described in [Inspect Code scaling](#inspect-code-scaling-phase-94b). It now has `PARSER_THREAD_STACK`.
- **Summaries decoded per use.** `PhpEngine::function` and `project_declaration` decoded the whole `FileSummary` of the declaring file each time, once per name in semantic tokens and again in the inspections. `PhpIndex::shared_summary` keeps those read last decoded, by content hash, in two generations of about 2 MB of encoded summaries each; semantic tokens look each name up once per request.

Server CPU time, two runs each, release build without LTO, Windows x86_64:

| Step                                                                   | Before        | After        |
| ---------------------------------------------------------------------- | ------------- | ------------ |
| Start, nothing changed                                                 | 6.8 / 7.9 s   | 3.1 / 3.2 s  |
| Open a file of 25,700 lines                                            | 1.7 / 2.1 s   | 0.7 / 0.7 s  |
| Type 12 characters in it, with tokens, hints and lenses asked for each | 11.1 / 11.9 s | 3.8 / 3.7 s  |
| The same in a file of 1,700 lines                                      | 2.2 / 2.5 s   | 1.0 / 1.3 s  |

## Memory against Intelephense

`cargo test -p phoxite --release --test memory -- --ignored --nocapture` (needs the corpora and `npm i -g intelephense`) indexes laravel/framework from an empty cache with both:

<!-- bench:memory:start -->
|  | Index time | Working set |
| --- | --- | --- |
| Phoxite | 1.5 s | 78 MB when ready; 179 MB after hover, completion and the inspections on `Builder.php` (the bundled stubs load on first use), peak 180 MB |
| Intelephense 1.18.5 | 4.1 s | 324 MB after `indexingEnded`, peak 324 MB |

laravel/framework v13.40.0, 3,177 PHP files, 2026-11-17, Windows x86_64, 16 threads.
<!-- bench:memory:end -->

The engine figure is this test process's whole working set, which starts at 5 MB. The Intelephense figure is its `node` process, started directly so that no shell is measured.
