# Rich-editor checks

These checks answer one question: can the shipped page code edit the *named*
rich editor — a mail composer or one notebook cell — read the result back, send
a key to it, and leave its neighbors alone?

They run the real engine the plugin targets. `run.sh` starts a disposable
headless LibreWolf with a temporary profile and temp HOME, opens two local
fixtures, and drives Marionette. `emit.mjs` loads `librewolf/extension/background.js`
in a Node VM and calls its own `structureCode`, `typeCode`, `fieldValueCode` and
`keyCode`, so the scripts executed in the page are the scripts the extension
would inject — not a copy written for the test. A named Marionette sandbox keeps
the document nonce and ref table alive between calls, as the content script's own
global does in the browser.

```bash
bash tests/librewolf/rich-editor/run.sh
```

Requirements: `librewolf` (or `firefox`) and `node` on `PATH`; override with
`LIBREWOLF_BIN` and `NODE`. No installed extension, native host, operator
profile, network or desktop is used. The browser writes only inside its
temporary directory.

## Fixtures

- `fixtures/gmail.html` — draft-name, To and Subject inputs, a rich body, a rich
  signature, an unnamed rich draft preview and a ghost hint. Body and signature
  are sibling contenteditables, so "find an editor and write" shows up as a
  changed neighbor.
- `fixtures/notebook.html` — a filename, two CodeMirror-shaped cell editors under
  group wrappers, outputs, and a keydown handler that sets edit mode on input,
  leaves it on Escape and runs the cell on Ctrl+Enter.

## What is checked

- `structure` exposes the rich editors, and a contenteditable's own text is not
  used as its outline name.
- `type` on the body and on cell 2 runs `execCommand:insertText`, preserves
  multiline text, reports `text_equal`, `connected`, `focused` and the page's
  `input` events; the value reads back through `field_value`.
- The selection readback names its basis (`text-content` for the editor, `value`
  for an input), is collapsed at the caret and is within the edited editor.
- Filename, subject, signature, neighbor cell, outputs and the draft preview are
  unchanged after the edit and after the keys.
- `key` reaches the focused editor, is reported `synthetic: true` /
  `event_trusted: false`, and the page's handler sees `isTrusted === false`.
  Escape leaves edit mode; Ctrl+Enter reaches cell 2 only and sends one keydown,
  not separate modifier events. A key aimed at an unfocused cell is refused;
  `focus_first` focuses the named one.
- A wrapper holding one contenteditable can be edited; a wrapper holding two is
  refused as ambiguous and writes nothing.

## What is not checked, and what is not claimed

- The extension's native port, the host's request/document binding, the toolbar
  click and the `activeTab` grant are covered (or not) by other harnesses; this
  one stops at the page code.
- A synthetic key is not a person's keystroke. The notebook fixture *accepts* an
  untrusted keydown so the dispatch path can be observed; Gmail or a real
  CodeMirror instance may ignore one. The tool answers say `synthetic` and
  `event_trusted: false` for that reason.
- The fixtures are shaped like the real editors, not the real editors. A rich
  editor with its own model may re-render or reject either insertion path, and
  ghost text may or may not be part of `innerText`.
- `text_equal` is the immediate read-back, not proof that the page kept the text
  through a later render, normalization or save.
