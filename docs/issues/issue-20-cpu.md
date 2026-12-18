# Issue #20: phoxite-lsp CPU usage in OpenIDEA

Tracks the causes found by reproducing #20 locally and the fixes planned for each,
in Phoxite and in OpenIDEA. Check an item off when its fix is merged; note the commit.

## Issues and pull requests

| Project | Issue | Items | How a pull request names it |
|---|---|---|---|
| Phoxite | [samehelhawary/phoxite#20](https://github.com/samehelhawary/phoxite/issues/20) | P1–P6 | `Part of #20` in each PR; `Fixes #20` in the last one, after the reporter confirms |
| OpenIDEA | [l0ng-ai/openidea#11339](https://github.com/l0ng-ai/openidea/issues/11339) | O1–O4, all merged; the issue closed on 2026-12-18 (O5 is fixed by P4 in Phoxite) | `Part of #11339` in each PR (sent from a fork: we have read access only); `Fixes #11339` in the last |
| OpenIDEA | [l0ng-ai/openidea#6626](https://github.com/l0ng-ai/openidea/issues/6626) | — | The reporter's original OpenIDEA report; #11339 links to it, so don't link PRs to it |

On 2026-12-18 the OpenIDEA maintainer guessed that ignored files reach the server, or that a Windows path mismatch skips the ignore filter ([comment](https://github.com/l0ng-ai/openidea/issues/11339#issuecomment-7840882307)). We replied with the two real ways in (O1, O2), the cause of the transient opens (O3) and the planned PRs ([reply](https://github.com/l0ng-ai/openidea/issues/11339#issuecomment-7841695926)).

Record each PR next to its item below as `PR: <repo>#<n>`.

## Summary

The CPU the reporter still sees on 0.16.2 does not come from Phoxite's indexing. A
running Laravel app writes logs, sessions, cache files and compiled views. Each write
makes **OpenIDEA** re-request code lenses, usage counts and gutter markers for every
open editor, even though no PHP file changed. **Phoxite** then answers each round
from scratch:

- a whole-project `references` search for the usage count, ~1.6 CPU-seconds on a
  15k-file project;
- the gutter's transient opens and closes of supertype files drop all its caches.

**One line written to `storage/logs/laravel.log` cost Phoxite 1.6 CPU-seconds. Ten
session files in 20 s cost 21 CPU-seconds.** Editing and branch switches add to
this, but they are bursts with a natural end.

## Reproduction setup (2026-12-18)

- **OpenIDEA:** `main` at 76b9b056a (dev build, `pnpm tauri dev`), driven through the
  Tauri MCP bridge.
- **Phoxite:** 0.16.2 release build, behind a pass-through wrapper that logs every LSP
  message (time, direction, method, size). OpenIDEA keeps a server's stderr only in
  memory (O2), so the wrapper also saved stderr.
- **Project:** Monica (Laravel 12) from `php-corpus`, cloned with vendor. 15,178 PHP
  files (Phoxite indexes 14,571); the reporter's has 10,271. A `feature` branch differs
  in 300 PHP files, `composer.json` and `.gitignore`.
- **Open files:** 8 PHP files: 7 Eloquent models and a controller.
- **Machine:** 16 logical CPUs. Task Manager shows a process's CPU as a share of all
  cores, so the reporter's "17%" is about 2.7 cores busy.

## Measurements

| Scenario | Wall time | Phoxite CPU | What the traffic shows |
|---|---|---|---|
| 1. Idle after indexing | 120 s | 0.00 s | No messages. Startup scan: 14,571 files unchanged, 378 ms. |
| 2. Typing a method signature in `Contact.php`, 51 keystrokes | ~20 s | 6.6 s | All 8 open files republished twice; one gutter pass (14 opens and closes). |
| 2b. Autosave of the edited file (`didSave`) | ~5 s | 4.3 s | 16 code lenses, 2 `references` (Contact: 1,486 usages), one gutter pass. |
| 3. `git checkout feature` (301 files) | 45 s | 11.8 s | One `didChangeWatchedFiles` with 301 changes, one rescan (`composer.json`), 300 parsed in 1.4 s, then two gutter passes and lenses. |
| 4. 120 compiled views written to `storage/framework/views` | 40 s | 11.0 s | 5 watcher batches (ignored, 0 ms in the engine), but 40 code lenses, 5 `references`, 42 opens and closes. |
| 4b. 40 PHP files written to `public/build` (ignored by the root `.gitignore`) | 15 s | 4.1 s | Same pattern. |
| 4c. 10 appends to `storage/logs/laravel.log` | 25 s | 14.5 s | 80 code lenses, 10 `references`. No watcher event reaches Phoxite. |
| 4d. 5 appends to `laravel.log`, 4 s apart | 24 s | 8.1 s | 5 `references` at ~225 ms each. Code lenses are cached (1 ms). |
| 4e. 10 new session files in `storage/framework/sessions` | 25 s | 21.3 s | 80 code lenses, 10 `references`, 146 opens and closes. |
| 5. Exit OpenIDEA | 5 s | — | `openidea.exe` and Phoxite both exit. |

## Issues

### OpenIDEA

- [x] **O1 (l0ng-ai/openidea#11339): an idle `indexState` from a content-only write re-requests every editor's code lenses and usage counts.** *Main cause of #20.*
  - **Evidence:** one `laravel.log` append emits two `indexState {indexing:false}`. In the same millisecond the navigation providers are invalidated, then 8 `codeLens` and one `references` go out (probe on `onNavigationProvidersChanged`, 4c/4d).
  - **Cause:**
    - `src/features/jinja/index.ts:24` calls `forgetTemplates()` on every idle `indexState`, in every project, PHP included.
    - `forgetTemplates()` (`src/features/jinja/templates.ts:93`) calls `invalidateNavigationProviders()`.
    - `src/editor/lsp/codeLens.ts:370` and `src/editor/lsp/serverCodeLens.ts:68` answer that by dropping their caches and asking again.
    - The index emits `indexState` after every update batch (`crates/ide-index/src/worker.rs:1416`), even when only ignored files' contents changed (the comment at `src/features/settings/languages/statusAvailability.ts:62` notes this).
  - **Fix:**
    - Jinja forgets its templates only when its template list may have changed: a `templates/` path in `fsChanged`, or an `indexState` whose file count changed. It invalidates navigation providers only if the project has Jinja templates and the cache was filled.
    - The index skips the idle `indexState` when a batch changed no indexed file's symbols and the file count is unchanged.
  - **Tests:**
    - Vitest: an idle `indexState` with an unchanged file count leaves navigation providers valid.
    - `ide-index`: an update of an ignored file's content emits no `IndexState`.
  - **Status:** PR [l0ng-ai/openidea#11432](https://github.com/l0ng-ai/openidea/pull/11432), `fix(jinja,django): forget names only when the indexed file list changes`. Merged 2026-12-18 as [`3de74dcee`](https://github.com/l0ng-ai/openidea/commit/3de74dcee).
    - Django had the same handler (`src/features/django/index.ts`: `forgetUrlNames()` always invalidated navigation), so it is fixed in the same branch.
    - New `src/platform/indexState.ts` `onIndexListChanged(fn)`: fires when a scan ends or the file count moves, not for idle reports that list the same files. Jinja and Django use it.
    - `forgetTemplates()` and `forgetUrlNames()` invalidate navigation only if their names were read since the last forget.
    - The index-side change (no idle `indexState` for content-only batches) was not needed: with the frontend change, 5 `laravel.log` lines cost 0 ms of Phoxite CPU, with no `codeLens` or `references` sent (was ~1.6 s per line).
    - Tests: `src/platform/indexState.test.ts`, `src/features/jinja/index.test.ts`, two cases in `templates.test.ts`, one in `django/urls.test.ts`; each failed before the change. typecheck, oxlint, oxfmt and knip pass.

- [x] **O2 (l0ng-ai/openidea#11339): a write inside an ignored folder reports that folder as modified, and editors treat it as a source change.**
  - **Evidence:** writing `public/build/q1.php` emits `fsChanged {modified:[".../public/build"]}` and `excludedDirsChanged`. A session file emits `fsChanged {modified:[".../storage/framework/sessions"]}`. Each is followed by 8 code lenses, a `references` search and a gutter pass (4b, 4e).
  - **Cause:**
    - `crates/ide-vfs/src/watch.rs:1147-1157`: a directory that matches an ignore rule itself (`self_excluded`) is passed through for any change. On Windows, creating a file also reports a *modify* of its folder.
    - `storage/framework/sessions` is ignored only from inside, by its own `.gitignore` (`*`), so the folder itself is not ignored and its modify passes too.
    - In the frontend, `touchesSource` (`src/editor/lsp/codeLens.ts:88-103`) counts an extensionless path as source (`name.lastIndexOf(".") <= 0`). `affectsMarkers` (`src/editor/navigation/implementationGutter.ts:108`) accepts any path outside a short list of output folders.
  - **Fix:**
    - For an excluded or ignored folder, the watcher reports only `Created`/`Removed`, not `Modified`. Drop a folder's `Modified` entirely when its entries are all ignored. On Windows a folder modify only reflects entries coming or going, and those are reported themselves.
    - `touchesSource` and `affectsMarkers` ignore paths that are directories, or that `excludedDirsChanged` names in the same batch.
  - **Tests:**
    - `ide-vfs`: creating a file in an ignored folder yields no `modified` entry for the folder.
    - Vitest: `touchesSource` returns false for a folder-only `fsChanged`.
  - **Status:** PR [l0ng-ai/openidea#11433](https://github.com/l0ng-ai/openidea/pull/11433), `fix(vfs): drop a folder's own modify events`. Merged 2026-12-18 as [`93d64c3d3`](https://github.com/l0ng-ai/openidea/commit/93d64c3d3).
    - `EventFilter::batch_detailed` drops a `Modify` event's paths that are folders, ignored or not, as the polled watcher already did (`is_dir_touch`). The entries that came or went carry the change, and the index still rescans their folder.
    - The frontend change to `touchesSource`/`affectsMarkers` was not needed: no folder reaches `fsChanged.modified` any more.
    - Measured with O1: 10 session files cost 0 ms of Phoxite CPU, with no `codeLens`, `references`, `didOpen` or `didChangeWatchedFiles` sent (was 21.3 s, 146 `didOpen`). A new `app/Models/*.php` still sends `didChangeWatchedFiles` and refreshes usage counts.
    - Test: `watch::tests::a_folder_modified_by_its_entries_is_not_reported` (failed before the change); all 104 `ide-vfs` tests, clippy and rustfmt pass.

- [x] **O3 (l0ng-ai/openidea#11339): the implementation gutter opens and closes every supertype file on every pass.**
  - **Evidence:** each pass on `Contact.php` sends 14 `didOpen` plus 14 `didClose`: `VCardResource`, `IDavResource`, Laravel's 73 KB `Model.php`, `Arrayable`, `Jsonable`, `UrlRoutable`, Phoxite's stubs `json.php` and `Core_c.php`, and others. A pass runs after edits, saves and every O1/O2 refresh (146 opens in 4e).
  - **Cause:** `markerDeps` (`src/editor/navigation/implementationGutter.ts:1112-1140`) calls `withDocument(path, …)` for supertypes, subtypes and outlines of files that aren't open. `withDocument` opens and closes them on the server.
  - **Fix:**
    - Keep the supertype answers and outlines across passes, keyed by path and version, and drop them on `fsChanged` for that path.
    - Ask `typeHierarchy/supertypes` with the item the server returned (that needs no open document) instead of reopening the file.
    - At minimum, keep transient documents open for the 3 s `TRANSIENT_GRACE` already in `crates/ide-lsp/src/server.rs:22`, so back-to-back passes reuse them.
  - **Test:** Vitest: two marker passes over an unchanged document open each supertype file at most once.
  - **Status:** PR [l0ng-ai/openidea#11434](https://github.com/l0ng-ai/openidea/pull/11434), `fix(navigation): keep gutter answers about closed files across passes`. Merged 2026-12-18 as [`ca619c455`](https://github.com/l0ng-ai/openidea/commit/ca619c455).
    - `implementationGutter.ts` `askClosedFile`: the outline and supertypes of a file no editor has open are kept across passes (up to 256 answers). Any `fsChanged` that `affectsMarkers`, a settled or removed server, or an `inheritance` refresh drops them. Subtypes are not kept: they depend on every file, unsaved buffers included.
    - In the app: typing in `Contact.php` sends 0 `didOpen`/`didClose` (was 14 per run).
    - Test: `lineMarkers.test.ts` "asks about a file no editor has open once across passes, again after a change on disk" (failed before the change). The 273 navigation tests, typecheck, oxlint, oxfmt and knip pass. `src/editor/refactor/refactorThis.test.ts` has 2 timeouts that fail on clean `origin/main` too.

- [x] **O4 (l0ng-ai/openidea#11339): the server's stderr is only in memory.**
  - **Evidence:** `push_stderr` keeps the last `STDERR_LINES` lines (`crates/ide-lsp/src/server.rs:1085`). They are shown only in a crash excerpt, so the reporter couldn't attach a log. `PHOXITE_LOG` set in the dev shell didn't reach the server either, because OpenIDEA builds the server's environment itself.
  - **Fix:**
    - Append each server's stderr to `logs/lsp/<server>.log` in the app's log directory, rotated.
    - Add "Open Server Log" in the language-servers popup.
  - **Test:** `ide-lsp`: stderr lines of a mock server land in its log file.
  - **Status:** PR [l0ng-ai/openidea#11435](https://github.com/l0ng-ai/openidea/pull/11435), `feat(lsp): save each language server's stderr to a log file` (closes l0ng-ai/openidea#11339). A failed rotation (the file held open by another window) keeps appending. Merged 2026-12-18 as [`846e2316c`](https://github.com/l0ng-ai/openidea/commit/846e2316c), with a maintainer follow-up ([`281b6ce`](https://github.com/l0ng-ai/openidea/commit/281b6ce)): the log is also moved to `.log.old` as soon as it passes 5 MiB during a session, not only at the next start, and the start line's time comes from `jiff`.
    - New `crates/ide-lsp/src/server_log.rs`: each server's stderr is appended to `<app log dir>/lsp/<server>.log` (ANSI codes stripped). Every start writes `=== <UTC time> <server> started in <root>`. A file past 5 MB is moved to `<server>.log.old` at the next start. The app sets the folder at startup (`src-tauri/src/logging.rs`, through `ide_host::set_language_server_log_dir`). The in-memory tail for crash excerpts is unchanged.
    - Not done: an "Open Server Log" action in the language-servers popup. The folder sits beside OpenIDEA's own log, which the app can already show; the action can follow in its own PR.
    - In the app: `%LOCALAPPDATA%\<identifier>\logs\lsp\phoxite.log` holds Phoxite's start lines, indexing and scan times.
    - Tests: 4 unit tests in `server_log.rs` (lines after a start line, ANSI stripped; rotation; a server name made a file name; dates). `ide-lsp` clippy passes; `ide-host` and the app crate build. Clippy over `ide-host` stops at a lint in `crates/ide-agent/src/node_runtime.rs:46` that is on `origin/main` too.

- [ ] **O5 (fixed by P4 in #20): references widening is never told what Phoxite covers.** *(Lower priority.)*
  - **Evidence:** Phoxite advertises neither `openidea.workspace.coveredRoots` nor `coveredFiles` (`crates/ide-lsp/src/scope.rs:36-38`). So widening may open up to `MAX_CANDIDATES` (300) files around a references search. In these runs the first answer already covered the candidates, so no extra opens were seen.
  - **Fix:** in Phoxite (see P4).
  - **Status:** nothing to change in OpenIDEA: `scope.rs` already asks `coveredFiles` when a server lists it. Fixed by P4.

### Phoxite

- [ ] **P1 (#20): a `references` search that repeats on unchanged state is computed from scratch.**
  - **Evidence:** the same `references` (the usage count of `Contact`, 1,486 usages) takes 205–243 ms of wall time and ~1.6 CPU-seconds each time, five times in a row with no change in between (4d).
  - **Cause:** `handlers.rs:575` `references` searches every file each time. Nothing keeps the answer.
  - **Fix:** cache reference results by (target symbol, `modification_count`, versions of open documents). Answer repeats from the cache. Also cache the usage counts that code lenses compute.
  - **Test:** an engine test where the second identical references query does no file search (counter or timing hook).
  - **Status:** PR [#24](https://github.com/samehelhawary/phoxite/pull/24). The answers also hold only for one disk generation, so a template or other file outside the index changing on disk drops them.
    - `navigate/references.rs` `UsageCache`: the last 64 answers, keyed by what is sought, from which file and `include_declaration`, for one (edit count, framework count). Any edit, watcher batch or moved declaration drops them. String-reference answers aren't cached (they return earlier).
    - Phoxite's code lenses don't count usages (OpenIDEA counts them with `references`), so nothing else to cache.
    - In the app: a `references` repeated on unchanged state takes 2 ms instead of ~220 ms. After an edit each is computed again, as it should be.
    - Test: `navigate::tests::references::references_repeated_on_unchanged_state_are_not_searched_again` (failed before the change). All 1,239 `phoxite` tests and the `phoxite-lsp` tests, clippy and rustfmt pass.

- [ ] **P2 (#20): opening or closing an unchanged document drops every cache.**
  - **Evidence:** each transient open and close from O3 is followed by a cold `references` and new diagnostics. Phoxite also inspects the opened file and publishes diagnostics for it (`VCardResource.php`, `Model.php`…), which OpenIDEA drops.
  - **Cause:**
    - `engine/mod.rs:975` `document_opened` bumps `modification` even when the text equals the file on disk.
    - `engine/mod.rs:1024` `document_closed` bumps it unconditionally.
    - `document_opened` schedules an inspection of the document.
  - **Fix:**
    - When the opened text equals the indexed file's contents, don't bump `modification`; the index already answers from that text. On close of a document that was never edited and matches the disk, don't bump either.
    - Delay the inspection of a newly opened document past the debounce, and skip it if the document closes first. The runner already cancels on close.
  - **Test:** an engine test where open then close of an unchanged file leaves `modification_count` unchanged.
  - **Status:** PR [#22](https://github.com/samehelhawary/phoxite/pull/22).
    - `document_opened` / `document_closed` don't bump `modification` when the buffer holds exactly what the index holds for the path (blake3 of the text equals the index record's hash), no other document has the path open, and (on close) it wasn't edited or embedded. Text the editor normalized from CRLF doesn't match the indexed bytes and still bumps: the offsets differ.
    - A newly opened document is first inspected after `OPENED_DELAY` (400 ms, `Runner::schedule_after`), not the 120 ms edit debounce; a close before that cancels it.
    - Tests: `engine::tests::opening_and_closing_an_unchanged_file_keep_the_caches` and `inspect::tests::a_document_closed_soon_after_opening_is_not_inspected` (both failed before the change). All 1,240 `phoxite` tests and the `phoxite-lsp` tests, clippy and rustfmt pass.

- [ ] **P3 (#20): an edit that changes declarations re-inspects every open document, keystroke by keystroke.**
  - **Evidence:** typing a method signature republished diagnostics for all 8 open files twice in 11 s. Typing 51 characters cost 6.6 CPU-seconds (2).
  - **Cause:** `settle_edits` (`engine/mod.rs:662`) bumps `modification` and calls `inspect_open_documents_but` (`engine/mod.rs:2721`) whenever the edited file's declarations differ. A half-typed method name is a different declaration on each keystroke.
  - **Fix:**
    - Schedule the other documents' inspections with a longer delay (~750 ms after the last edit) through a new `Runner::schedule_after`. The edited document keeps its 120 ms `DEBOUNCE`.
    - Re-inspect only documents that mention a name of the changed class or member.
  - **Test:** typing 10 characters into a method name inspects the other open documents once.
  - **Status:** PR [#27](https://github.com/samehelhawary/phoxite/pull/27), stacked on [#22](https://github.com/samehelhawary/phoxite/pull/22).
    - `inspect_open_documents_but` schedules the other documents with `REINSPECT_DELAY` (750 ms, `Runner::schedule_after`): typing postpones them until it pauses. The edited document keeps the 120 ms debounce.
    - Not done: re-inspecting only the documents that mention a changed name. The delay already makes it one run per pause.
    - In the app: the other open files are inspected about once per typing run (was 3).
    - Test: `inspect::tests::other_documents_are_inspected_again_once_edits_pause` (10 runs before the change, 1 after). All 1,241 `phoxite` tests and the `phoxite-lsp` tests, clippy and rustfmt pass.

- [ ] **P6 (#20): the edited document is inspected after every keystroke.**
  - **Evidence:** after O1–O3 and P1–P3, typing 51 characters of a signature still cost 6.3–6.6 CPU-seconds. `examples/typing_profile.rs` replays the typing against the engine with the same 8 files open, asking for completion and highlights after each keystroke:
    - typing a signature: 4.67 s; typing inside a method body (no declaration changes): 2.64 s;
    - one inspection of `Contact.php` takes ~25 ms, right after a keystroke or again; one completion takes 40–90 ms in a signature, the same when asked again.
  - **Cause:** the guess that `settle_edits` drops caches that each keystroke then rebuilds was wrong: repeated requests cost the same. The edit debounce (`inspect/runner.rs` `DEBOUNCE`, 120 ms) is shorter than the gap between keystrokes (~150 ms), so every keystroke starts an inspection that the next one cancels.
    - The signature's extra cost is completion at a type position: class names are filtered by prefix (`incomplete`), so each keystroke asks again. The editor waits for it, so it is kept.
  - **Fix:** `DEBOUNCE` is 300 ms (IntelliJ's default re-parse delay): the edited document is inspected once typing pauses.
  - **Status:** PR [#23](https://github.com/samehelhawary/phoxite/pull/23), stacked on [#27](https://github.com/samehelhawary/phoxite/pull/27); it adds `examples/typing_profile.rs`.
    - Engine profile: signature 4.67 s → 2.12 s (1.8 s of it completions), body 2.64 s → 0.36 s.
    - In the app with O1–O3: 4.5 s and 4.3 s per typing run (was 6.3–6.6 s); `Contact.php` is inspected about once per run.
    - Test: `inspect::tests::a_document_typed_into_is_inspected_once_typing_pauses` (10 runs before the change, 1 after). P2's `a_document_closed_soon_after_opening_is_not_inspected` now sleeps a fixed 200 ms instead of `DEBOUNCE` + 80 ms (changed in the P2 branch too). All 1,242 `phoxite` tests and the `phoxite-lsp` tests, clippy and rustfmt pass.

- [ ] **P4 (#20): advertise `openidea.workspace.coveredRoots`.** For O5.
  - **Fix:** answer the workspace roots (or `coveredFiles`: the candidates that are indexed). Then OpenIDEA never opens candidate files for a Phoxite references search.
  - **Test:** an LSP test where the command lists the folder's root.
  - **Status:** PR [#25](https://github.com/samehelhawary/phoxite/pull/25).
    - `openidea.workspace.coveredFiles` answers which of the candidate URIs the index holds (`PhpEngine::covers`). OpenIDEA then opens only the rest to widen a references search.
    - It is offered only when `clientInfo.name` is `OpenIDEA`: VS Code registers server commands as editor commands, and Phoxite's other server commands are `phoxite.server.*` for that reason.
    - `coveredRoots` is not offered: it would promise that every PHP file under a folder is indexed, which Blade templates (not in the PHP index in the same way) and ignored files break. OpenIDEA's word search for candidates still runs; it costs OpenIDEA, not Phoxite.
    - Test: `openidea_is_told_which_candidate_files_the_index_covers` (offered to OpenIDEA only; an indexed file, a missing one, a non-PHP file and one outside the project). All 1,238 `phoxite` tests, the 72 `phoxite-lsp` tests, clippy and rustfmt pass.

- [ ] **P5 (#20): a checkout that touches `composer.json` rescans the whole project.**
  - **Evidence:** 1.4 s, 300 parsed out of 14,571 (3). This is acceptable: the scan reuses unchanged files by hash.
  - **Fix:** optional. Rescan only when the autoload sections changed.
  - **Status:** PR [#26](https://github.com/samehelhawary/phoxite/pull/26). `Fixes #20` waits for the reporter to confirm.
    - `PhpEngine::apply` (`engine/mod.rs`): when a batch holds a manifest, the layout is loaded again and compared with the current one (`ProjectLayout::maps_files_as`: vendor folder, autoload map, library roots, include-path manifests, excludes). Only a different layout runs `scan()`. Otherwise the batch is an ordinary update of the files it names, and the open documents are inspected again, since the frameworks can follow from the manifest. `files_changed` already resets the Laravel model and framework detection for `composer.json`/`installed.json`, as before.
    - Measured: the test project's branches differ in `composer.json` `require` and 300 PHP files, with the same autoload. The server log (O4) shows `update: 300 parsed … 0 unchanged` instead of `scan: 300 parsed … 14,271 unchanged`. Server CPU for a checkout and back: 12.7 s and 13.0 s before, 7.2 s and 7.8 s after. What is left is parsing the 300 files and inspecting the open documents again.
    - Test: `engine::tests::a_manifest_change_that_keeps_the_autoload_is_not_a_rescan` (a `require` change with a new class in the same batch, the manifest alone, then a classmap added: only the last rescans). It fails without the fix. All 1,240 `phoxite` tests, the `phoxite-lsp` tests, clippy and rustfmt pass.

## Leads ruled out

- **Steady CPU while idle:** none. 0.00 s over 2 minutes with no traffic (1). Phoxite has no timers or polling.
- **Ignored files reaching the engine (the 0.16.2 fix):** holds. Ignored batches log `php engine update: 0 parsed … in 0 ms`.
- **One checkout delivered as many watcher batches:** not seen. OpenIDEA delivered the 301-file checkout as one batch (watcher debounce 100 ms, max 1 s: `crates/ide-vfs/src/watch.rs:32-34`). Coalescing in the engine stays useful for slower checkouts, but it isn't needed for #20.
- **A server outliving OpenIDEA:** not reproduced. On exit, `openidea.exe` and Phoxite were both gone within 5 s. The reporter's `check` log warned "index is in use" most likely because OpenIDEA was still running during the check.

## Order of work

1. O1 and O2 (OpenIDEA). They remove the refreshes a running Laravel app causes, which is what the reporter sees.
2. P1 and P2 (Phoxite). They make each remaining refresh cheap, in any editor.
3. O3 and P3: editing cost.
4. O4, P4 and O5: diagnosability, and safety for searches.

## Measurements after each step

| Step | Scenario | Phoxite CPU | Notes |
|---|---|---|---|
| Before | 1 `laravel.log` line | ~1.6 s | 8 `codeLens`, 1 `references` per line |
| Before | 10 session files in 25 s | 21.3 s | 146 `didOpen` |
| O1 | 5 `laravel.log` lines | 0 s | nothing sent to Phoxite |
| O1 | 10 session files | 17.4 s | O2 still open: 10 `references`, 146 `didOpen` |
| O1 + O2 | 5 `laravel.log` lines, 10 session files | 0 s, 0 s | nothing sent; a new `app/Models/*.php` still refreshes usage counts |
| O1 + O2, Phoxite 0.16.2 | typing 51 characters + 20 s | 7.3 s, 8.0 s | 14 transient `didOpen`/`didClose` (O3), 2 `references` |
| O1 + O2, P1 + P2 | typing 51 characters + 20 s | 6.7 s, 6.9 s | requests take ~1.4 s of it; the rest is inspections: each open file 3 times per run (P3) and the transient supertype files (O3), which the re-inspection of all open documents schedules at the 120 ms debounce |
| O1–O3, P1–P3 | typing 51 characters + 20 s | 6.3 s, 6.6 s | 0 transient opens, other files inspected about once; the rest was mostly P6 |
| O1–O3, P1–P3, P6 | typing 51 characters + 20 s | 4.5 s, 4.3 s | `Contact.php` inspected about once per run; completions (~1.4 s) and usage counts make most of the rest |
| P1–P3, P6 | checkout to `main` and back (300 files, `require` changed) | 12.7 s, 13.0 s | two `scan`s |
| P5 | same | 7.2 s, 7.8 s | two `update`s |

## Verification after the fixes

Repeat the measurements above with the same setup. The wrapper and scripts were in this
session's scratch folder, not in this repository: `wrapper/` (traffic logging), `drive.mjs`
(Tauri MCP client), `latency.mjs` (request times from the traffic log). Targets:

- 4c/4d/4e: under 0.2 CPU-seconds per log line or session file, with no `references` sent.
- 2: the other open files are inspected once per typing pause.
- 2b/3: one gutter pass, with no transient opens for files it already saw.
