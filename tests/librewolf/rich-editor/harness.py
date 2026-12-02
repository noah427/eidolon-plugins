#!/usr/bin/env python3
"""Rich-editor checks against a disposable headless LibreWolf.

The page code run here is not a re-implementation: emit.mjs loads the shipped
librewolf/extension/background.js in a Node VM and calls its own
structureCode/typeCode/fieldValueCode/keyCode generators. The resulting strings
are executed in the real Gecko page by Marionette, so what is checked is the
code the extension would inject, in the engine the plugin targets.

Fixtures:
  * gmail.html    -- a mail composer: name/to/subject fields, a rich body, a
                     rich signature and an unnamed rich draft, plus a ghost hint.
  * notebook.html -- a filename, two CodeMirror-shaped cell editors inside
                     group wrappers, outputs, and a cell keydown handler.

What is asserted: only the named editor changes; a multi-line value reads back;
the caret/selection readback names its basis; synthetic key events reach the
focused target and are reported as untrusted; Escape leaves edit mode; a chord
is delivered to the target, not to a sibling; a wrapper with one editor can be
used and a wrapper with two is refused.
"""
import json
import os
import re
import subprocess
import sys
import urllib.parse

from marionette import Marionette

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
BACKGROUND = os.path.join(ROOT, "librewolf", "extension", "background.js")
EMIT = os.path.join(HERE, "emit.mjs")
NODE = os.environ.get("NODE", "node")
PORT = int(os.environ.get("LW_MARIONETTE_PORT", "2828"))
NONCE = "nTEST0001"
SANDBOX = "eidolon-rich-editor"


class Checker:
    def __init__(self):
        self.failures = []

    def ok(self, name, condition, detail=""):
        print(("PASS  " if condition else "FAIL  ") + name + (("  -- " + detail) if detail and not condition else ""))
        if not condition:
            self.failures.append(name)

    def eq(self, name, got, want):
        self.ok(name, got == want, "got %r, wanted %r" % (got, want))

    def report(self):
        print()
        if self.failures:
            print("%d check(s) failed: %s" % (len(self.failures), ", ".join(self.failures)))
            return 1
        print("all checks passed")
        return 0


def emit_code(kind, **fields):
    request = {"kind": kind}
    request.update(fields)
    done = subprocess.run(
        [NODE, EMIT, BACKGROUND],
        input=json.dumps(request),
        text=True,
        capture_output=True,
        check=False,
    )
    if done.returncode != 0:
        raise RuntimeError("emit.mjs failed: " + done.stderr)
    return json.loads(done.stdout)["code"]


def ref_parts(ref):
    match = re.fullmatch(r"e(\d+)-([a-z0-9]{4,16})", ref or "")
    if not match:
        raise ValueError("not a ref: %r" % (ref,))
    return {"index": int(match.group(1)) - 1, "snapshot": match.group(2)}


def fixture_url(name):
    return "file://" + urllib.parse.quote(os.path.join(HERE, "fixtures", name))


def main():
    check = Checker()
    browser = Marionette(port=PORT)
    try:
        browser.command("WebDriver:NewSession", {"capabilities": {}})

        def page(kind, **fields):
            if "ref" in fields and isinstance(fields["ref"], str):
                fields["ref"] = ref_parts(fields["ref"])
            return browser.script("return (" + emit_code(kind, **fields) + ");", sandbox=SANDBOX)

        def prepare(name):
            browser.navigate(fixture_url(name))
            browser.script("globalThis.__eidolon_doc_nonce = %s; return 0;" % json.dumps(NONCE), sandbox=SANDBOX)

        def nodes():
            return page("structure", max_nodes=400)["nodes"]

        def named(all_nodes, name, role=None):
            found = [n for n in all_nodes if n.get("name") == name and (role is None or n.get("role") == role)]
            if len(found) != 1:
                raise RuntimeError("expected one %r node, got %r" % (name, [(n.get("role"), n.get("name"), n.get("ref")) for n in all_nodes]))
            return found[0]["ref"]

        def value(ref):
            return page("field_value", ref=ref)

        # ---------------------------------------------------------------- Gmail
        prepare("gmail.html")
        all_nodes = nodes()
        body = named(all_nodes, "Message Body", "textbox")
        signature = named(all_nodes, "Signature", "textbox")
        draft = [n for n in all_nodes if n.get("role") == "textbox" and n.get("name") == ""]
        check.ok("gmail: the unnamed rich draft is in the outline with an empty name", len(draft) == 1)
        draft_ref = draft[0]["ref"] if draft else None
        filename = named(all_nodes, "Draft name", "input:text")
        to = named(all_nodes, "To", "input:text")
        subject = named(all_nodes, "Subject", "input:text")

        check.ok("gmail: the outline did not use the draft's text as its name",
                 all("confidential" not in (n.get("name") or "") for n in all_nodes))

        before = {name: value(ref)["value"] for name, ref in
                  [("filename", filename), ("to", to), ("subject", subject),
                   ("signature", signature), ("draft", draft_ref)]}

        body_text = "Hi Ada,\n\nHere are the Q3 numbers.\nThanks,\nNoah"
        typed = page("type", ref=body, text=body_text)
        check.eq("gmail: type ran the browser editing command", typed.get("method"), "execCommand:insertText")
        check.eq("gmail: multiline text reads back equal", typed.get("text_equal"), True)
        check.eq("gmail: line count includes the blank line", typed.get("lines"), 5)
        check.eq("gmail: the editor is connected after the edit", typed.get("connected"), True)
        check.eq("gmail: the editor holds the focus after the edit", typed.get("focused"), True)
        check.ok("gmail: the page saw a trusted input event from the editing command",
                 any(e.get("trusted") is True for e in typed.get("events", [])))
        check.eq("gmail: the body reads back the multiline text", value(body)["value"], body_text)
        selection = value(body).get("selection") or {}
        check.eq("gmail: the selection readback names its basis", selection.get("basis"), "text-content")
        check.eq("gmail: the caret is collapsed after the edit", selection.get("collapsed"), True)
        check.eq("gmail: the selection is within the edited editor", selection.get("within"), True)
        # The fixture's editor is white-space: pre-wrap, so its multiline insert is
        # literal newline characters and the text-content offset is the whole text.
        # The basis is named rather than assumed; the notebook check reads a plain
        # field's value basis too.
        check.eq("gmail: the selection offset counts the text-content characters",
                 selection.get("start"), len(body_text))
        check.eq("gmail: the selection end matches its start", selection.get("end"), selection.get("start"))

        for name, ref in [("filename", filename), ("to", to), ("subject", subject),
                          ("signature", signature), ("draft", draft_ref)]:
            after = value(ref)
            check.eq("gmail: neighbor %s is unchanged" % name, after["value"], before[name])
            check.ok("gmail: neighbor %s is not focused by the edit" % name, after.get("focused") is False)

        # A key to the focused body: Smart Compose's Tab is canceled by the page's
        # listener. The answer must say it is synthetic and must not claim the editor
        # accepted anything.
        tabbed = page("key", ref=body, key="Tab")
        check.eq("gmail: Tab was dispatched", tabbed.get("dispatched"), True)
        check.eq("gmail: the answer says the key is synthetic", tabbed.get("synthetic"), True)
        check.eq("gmail: the answer says the event is untrusted", tabbed.get("event_trusted"), False)
        check.eq("gmail: the page canceled Tab", tabbed.get("default_prevented"), True)
        check.eq("gmail: Tab did not change the body text", tabbed.get("text_changed"), False)
        check.eq("gmail: the page's Tab listener ran", browser.script("return window.__smartComposeAccepted === true;"), True)
        last_event = browser.script("return window.__events[window.__events.length - 1] || null;")
        check.eq("gmail: the delivered key event is isTrusted false", last_event.get("trusted"), False)
        check.eq("gmail: the delivered key is Tab", last_event.get("key"), "Tab")

        escaped = page("key", ref=body, key="Escape")
        check.eq("gmail: Escape was canceled by the page", escaped.get("default_prevented"), True)
        check.eq("gmail: Escape left edit mode", browser.script("return window.__bodyEditing === false;"), True)
        check.eq("gmail: Escape did not change the body", escaped.get("text_changed"), False)

        for name, ref in [("filename", filename), ("to", to), ("subject", subject),
                          ("signature", signature), ("draft", draft_ref)]:
            check.eq("gmail: neighbor %s is still unchanged after keys" % name, value(ref)["value"], before[name])

        # The outline after the edit still must not turn the editor's contents into a name.
        all_nodes = nodes()
        check.ok("gmail: the post-edit outline did not name the editor with its text",
                 all("Hi Ada" not in (n.get("name") or "") for n in all_nodes))
        check.ok("gmail: the post-edit outline still has an unnamed rich draft",
                 any(n.get("role") == "textbox" and n.get("name") == "" for n in all_nodes))

        # ------------------------------------------------------------- Notebook
        prepare("notebook.html")
        all_nodes = nodes()
        cell1 = named(all_nodes, "Cell 1 code", "textbox")
        cell2 = named(all_nodes, "Cell 2 code", "textbox")
        wrap2 = named(all_nodes, "Cell 2", "group")
        cells = named(all_nodes, "Notebook cells", "group")
        nb_filename = named(all_nodes, "Notebook name", "input:text")
        named(all_nodes, "Cell 1 output", "status")
        named(all_nodes, "Cell 2 output", "status")

        nb_before = {name: value(ref)["value"] for name, ref in
                     [("filename", nb_filename), ("cell1", cell1), ("cell2", cell2)]}
        outputs_before = browser.script("return [document.getElementById('out1').innerText, document.getElementById('out2').innerText];", sandbox=SANDBOX)
        check.eq("notebook: cell 2 starts as the fixture wrote it", nb_before["cell2"], "print(2)")

        code_text = "import math\n\nprint(math.pi)\nprint('done')"
        nb_typed = page("type", ref=cell2, text=code_text)
        check.eq("notebook: the cell edit ran the browser editing command", nb_typed.get("method"), "execCommand:insertText")
        check.eq("notebook: the cell reads back the multiline code", nb_typed.get("text_equal"), True)
        check.eq("notebook: the edited cell is connected", nb_typed.get("connected"), True)
        check.eq("notebook: the edited cell took input", browser.script("return window.__modes.cell2;"), "edit")
        check.eq("notebook: cell 2 holds the new code", value(cell2)["value"], code_text)
        for name, ref in [("filename", nb_filename), ("cell1", cell1)]:
            check.eq("notebook: neighbor %s is unchanged" % name, value(ref)["value"], nb_before[name])
        check.eq("notebook: the outputs are unchanged",
                 browser.script("return [document.getElementById('out1').innerText, document.getElementById('out2').innerText];", sandbox=SANDBOX),
                 outputs_before)
        check.ok("notebook: the filename was not edited",
                 value(nb_filename)["value"] == "hw1.ipynb")

        # Leave edit mode with a key sent to the cell, then verify the cell and its
        # neighbor without touching the filename.
        escaped = page("key", ref=cell2, key="Escape")
        check.eq("notebook: Escape reached the cell", escaped.get("default_prevented"), True)
        check.eq("notebook: Escape left edit mode", browser.script("return window.__modes.cell2;"), "command")
        check.eq("notebook: Escape did not change the code", escaped.get("text_changed"), False)
        check.eq("notebook: cell 1 still holds its code", value(cell1)["value"], "print(1)")
        check.eq("notebook: cell 2 still holds the new code", value(cell2)["value"], code_text)
        check.eq("notebook: the filename is still its own", value(nb_filename)["value"], "hw1.ipynb")

        # Ctrl+Enter to the cell, which is not focused after Escape: focus_first moves
        # the focus, and the chord goes to the cell, not to a sibling.
        ran = page("key", ref=cell2, key="Enter", mods=["ctrl"], focus_first=True)
        check.eq("notebook: the run chord was dispatched", ran.get("dispatched"), True)
        check.eq("notebook: the run chord was canceled by the page", ran.get("default_prevented"), True)
        check.eq("notebook: the run chord reached the intended cell",
                 browser.script("return window.__runs.join(',');"), "cell2")
        chord_events = browser.script("return window.__events.filter(e => e.where === 'cell2' && e.key === 'Enter').length;")
        check.eq("notebook: one chord keydown, not separate modifier keydowns", chord_events, 1)
        check.eq("notebook: the run chord did not change the code", ran.get("text_changed"), False)
        check.eq("notebook: cell 1 is unchanged after the chord", value(cell1)["value"], "print(1)")

        # A key aimed at a different, unfocused cell is refused rather than delivered
        # somewhere else.
        wrong = page("key", ref=cell1, key="a")
        check.ok("notebook: a key for an unfocused cell is refused",
                 "not the focused element" in (wrong.get("error") or ""), repr(wrong))
        check.eq("notebook: the refused key changed nothing", value(cell1)["value"], "print(1)")

        focused = page("key", ref=cell1, key="a", focus_first=True)
        check.eq("notebook: focus_first focuses the named cell", focused.get("dispatched"), True)
        check.eq("notebook: the key went to cell 1", focused.get("target", {}).get("ref"), cell1)
        sent = browser.script("return window.__events.filter(e => e.where === 'cell1').slice(-1)[0] || null;")
        check.eq("notebook: the cell saw an untrusted key event", sent.get("trusted"), False)
        check.eq("notebook: the cell saw the key it was sent", sent.get("key"), "a")
        check.eq("notebook: the plain key changed no text", focused.get("text_changed"), False)

        # A shifted character is a key too: the event must carry the Shift flag and the
        # character, while the answer still says it is no person's keystroke.
        shifted = page("key", ref=cell1, key="!")
        check.eq("notebook: a shifted character implies Shift", shifted.get("mods"), ["shift"])
        check.eq("notebook: the shifted character is the key", shifted.get("key"), "!")
        shifted_event = browser.script("return window.__events.filter(e => e.where === 'cell1').slice(-1)[0] || null;")
        check.eq("notebook: the shifted event carries Shift", shifted_event.get("shift"), True)
        check.eq("notebook: the shifted event is untrusted", shifted_event.get("trusted"), False)

        # A group with exactly one editor is a usable target; its sibling does not move.
        wrapped = page("type", ref=wrap2, text="wrapped\nvalue")
        check.eq("notebook: a one-editor wrapper was edited", wrapped.get("text_equal"), True)
        check.eq("notebook: the wrapper's editor holds the text", value(cell2)["value"], "wrapped\nvalue")
        check.eq("notebook: the wrapper's sibling is unchanged", value(cell1)["value"], "print(1)")
        check.eq("notebook: the wrapper edit left the filename alone", value(nb_filename)["value"], "hw1.ipynb")

        # A wrapper holding two editors is ambiguous and refuses without writing.
        ambiguous = page("type", ref=cells, text="should not land")
        check.ok("notebook: a two-editor wrapper is refused as ambiguous",
                 "ambiguous" in (ambiguous.get("error") or ""), repr(ambiguous))
        check.eq("notebook: the ambiguous refusal changed cell 1", value(cell1)["value"], "print(1)")
        check.eq("notebook: the ambiguous refusal changed cell 2", value(cell2)["value"], "wrapped\nvalue")

        # Readback on a plain field names the value basis.
        filename_read = value(nb_filename)
        check.eq("notebook: the filename selection uses the value basis",
                 (filename_read.get("selection") or {}).get("basis"), "value")
        check.eq("notebook: an unfocused input is reported unfocused", filename_read.get("focused"), False)

        return check.report()
    finally:
        browser.close()


if __name__ == "__main__":
    sys.exit(main())
