# Clipboard Entry Actions Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Run every text operation on a clipboard history entry from the tray submenu or the Clipboard History window, with the normal popup and no Replace.

**Architecture:** A new `Orchestrator::trigger_on_text` reuses the text flow after the capture step (one gate job reads only cursor and monitors). The shell resolves an entry id to its text in Rust (tray `clipop:` ids and the `clipboard_history_run` command) and calls it. The window gets a per-row menu.

**Tech Stack:** Rust (orchestrator, Tauri 2 shell), Svelte 5 + Vitest.

**Spec:** `docs/superpowers/specs/2026-12-06-clipboard-entry-actions-design.md`

## Global Constraints

- Text operations = `AIOperation::ALL` without `ScreenTranslate` (Translate, GrammarFix, Rewrite, Explain, Magic, CondensePrompt).
- No Accessibility request, keystroke, foreground change or clipboard write when starting from an entry.
- Replace hidden for the whole session (`Session.replace_disabled = true`).
- The webview never sends entry text; only the uppercase id and the raw operation value.
- Submenu operation items carry no accelerator and no chord text.
- New UI literals go into `i18n/catalogs/{pl,uk,de}.json` (shared), same commit.

## Review Focus

- An entry longer than `max_input_chars` -> the usual max-input error popup (test in Task 1).
- An entry removed between menu build and click -> nothing runs, `log::warn` fixed text; command returns the update-error key (Task 2).
- An unknown / `screenTranslate` operation string in the command -> `Invalid operation.` key error, nothing runs (Task 2).
- Rewrite / Explain after an entry run still hides Replace (Task 1).
- Right-click in the window must not also trigger the row's copy (Task 3).

---

### Task 1: `Orchestrator::trigger_on_text`

**Files:**
- Modify: `crates/lingopop-orchestrator/src/orchestrator.rs` (split `text_flow` after capture into `run_text(generation, operation, text, target, replace_disabled)`)
- Test: `crates/lingopop-orchestrator/tests/orchestrator_text.rs`

**Interfaces:**
- Produces: `pub async fn trigger_on_text(&self, operation: AIOperation, text: String)`; `ScreenTranslate` is logged `trigger_on_text: unsupported operation` and ignored.

- [ ] Tests: `entry_text_runs_without_capture` (FakeKeys records no copy, FakePermissions no request, popup shows Result with `showReplace == false`, history gets one entry with `original == text`); `entry_text_rewrite_keeps_replace_hidden`; `entry_text_over_max_input_shows_error`.
- [ ] Implement: gate job for cursor + monitors (same as capture job, no permission), store them, then the shared tail of `text_flow` with `target_window: None`, `replace_disabled: true`.
- [ ] `cargo test -p lingopop-orchestrator --locked` passes; commit.

### Task 2: Shell — tray submenu and `clipboard_history_run`

**Files:**
- Modify: `app/src-tauri/src/clipboard_history.rs`, `app/src-tauri/src/tray.rs`, `app/src-tauri/src/lib.rs` (command registration)
- Test: `app/src-tauri/src/clipboard_history_tests.rs`, tray tests in `tray.rs`

**Interfaces:**
- Produces: `pub fn entry_operations() -> impl Iterator<Item = AIOperation>` (tray.rs, ALL minus ScreenTranslate); `pub fn clip_op_id(op, id) -> String` = `clipop:<raw>:<UUID>`; `pub fn parse_clip_op_id(&str) -> Option<(AIOperation, Uuid)>` (rejects ScreenTranslate); `pub async fn run(state: &ShellState, id: Uuid, op: AIOperation) -> Result<(), String>` (looks up text, spawns `trigger_on_text`); command `clipboard_history_run(id: String, operation: String)`.
- [ ] Tests: id roundtrip, bad ids rejected, ScreenTranslate rejected; `run` with unknown id = error key.
- [ ] Tray: each clip row is a `Submenu` (label = row text) with `Copy` (id `clip:<id>`), separator, one item per entry operation (`t(op.english_name())`, no accelerator). Click handler: `clipop:` -> parse -> `run`, failure `log::warn!("clipboard history run failed")`.
- [ ] `cargo test -p lingopop-app --locked`, clippy; commit.

### Task 3: Clipboard History window menu

**Files:**
- Modify: `app/src/clipboard-history/ClipboardHistory.svelte`, `i18n/catalogs/{pl,uk,de}.json`
- Test: `app/src/clipboard-history/clipboardHistory.test.ts`

- [ ] Tests: right-click a row opens `role="menu"` with Copy + six operations and does not invoke copy; picking Translate invokes `clipboard_history_run` with `{ id, operation: 'translate' }`; the `…` button (aria-label `More actions`, `aria-haspopup="menu"`) opens the same menu; Escape closes it.
- [ ] Implement: one open-menu state (row id), `oncontextmenu` preventDefault, items through `t()` operation English names, error line `Couldn't start the operation.` on rejection.
- [ ] `npm test --prefix app`, `npm run check --prefix app`, `python3 scripts/gen-localizations.py check`; commit.

### Task 4: Docs

- [ ] `AGENTS.md` (clipboard history bullet, tray ids, orchestrator), `CHANGELOG.md` Unreleased, `docs/settings.md` tray / clipboard history sections; commit.
