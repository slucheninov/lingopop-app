# Clipboard entry actions

## Intent

Capturing the selection sometimes fails (Translate, Fix grammar, Magic do nothing), yet the selected
text still lands on the clipboard and shows up in the clipboard history. The user wants to run every
text operation of the app on a clipboard history entry, with the same popup a hotkey opens.

## Goals

- Every text operation (`Translate`, `GrammarFix`, `Rewrite`, `Explain`, `Magic`, `CondensePrompt`)
  can run on a clipboard history entry.
- The result appears in the normal popup at the cursor, as for a hotkey.
- Available from the tray menu and from the Clipboard History window.

## Non-goals

- Screen Translate (needs an image, not text).
- Actions on the translation History (`hist:` rows / History window).

## Anti-goals

- Replace must never paste into an arbitrary app: a clipboard run has no source window.
- No Accessibility prompt, keystroke, focus change or clipboard write to start such a run.

## Approaches

1. **Tray submenu per entry + context menu in the window, one orchestrator entry point** (picked).
   Native tray menus have no right-click on items on either OS, so a submenu is the closest match.
2. Right-click only in the Clipboard History window: leaves the fast tray path out.
3. A "use clipboard" variant of each hotkey: does not let the user pick an older entry.

The user picked 1 and asked to hide Replace.

## Design (decided)

- **Orchestrator**: `Orchestrator::trigger_on_text(operation, text)` starts a new generation and runs
  the text flow from the point after capture (max-input check, detection, target language, Loading,
  `OperationRunner::run` with fallback, history / usage, presentation). The capture gate job is
  replaced by a gate job that only reads cursor and monitors. Session `target = None` and Replace is
  disabled for the whole session (also after Rewrite / Explain / Retranslate / Retry in the same
  popup): reuse `Session.replace_disabled`. `ScreenTranslate` passed here is ignored (logged).
- **Tray**: each `clip:<id>` row becomes a submenu: `Copy`, separator, the six text operations
  (labels = existing operation menu labels, WITHOUT hotkey accelerators / chord text: the hotkey acts
  on the selection, not on this entry, and a duplicate key equivalent would be ambiguous). Ids
  `clip:<id>` (copy) and `clipop:<raw>:<id>`. A click clones only the selected entry's text and calls
  `trigger_on_text`.
- **Clipboard History window**: a left click on a row still copies. Right-click and a `…` button
  (keyboard / screen reader) open a menu (`role="menu"`): Copy, the six operations. A new async IPC
  command `clipboard_history_run(id, operation)` looks the entry up by id in Rust (the webview never
  sends the text) and calls `trigger_on_text`; unknown id / non-text operation = catalog error.
- **i18n**: new literals into the shared catalogs (pl / uk / de).

## Left to the builder

- Exact menu-component structure in Svelte (reuse ActionRow menu patterns where possible).
- Whether the window hides after starting an operation (default: it stays; the popup is a
  non-activating panel and appears at the cursor).

## Tests

Orchestrator fakes (no capture calls, no Accessibility request, Replace hidden through actions,
history persisted), tray menu builder / id parsing, shell command lookup, Vitest for the window menu.
