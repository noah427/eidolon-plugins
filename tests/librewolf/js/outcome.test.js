"use strict";

// The shipped extension's action-outcome code, run against a fake DOM with no
// browser and no network. `background.js` is loaded whole into a Node VM, with a
// chainable fake `browser`; the code strings it would inject are then evaluated in
// that same VM against the document a test sets up. So what is under test is the
// shipped page code — the observation is real, only the DOM is small.
//
// What this pins, and why each is a separate check:
//   * a click that changes an observed fact says `changed` (target, focus, dialog,
//     document or mutation);
//   * a click that changes none says `changed: false` / `unchanged`, and still says
//     `dispatched: true` — no observed change is not a claim of failure;
//   * a disabled control is `unavailable` and nothing is dispatched — distinct from
//     `unchanged`;
//   * a submit whose form refuses validation is `unavailable` /
//     `constraint_validation`, where a prevented default is `blocked`;
//   * a submit that fires and is not cancelled says the navigation/request is
//     possible, without claiming it was seen;
//   * a stale ref or a snapshot mismatch is an error and nothing runs.

const fs = require("fs");
const path = require("path");
const vm = require("vm");

const SOURCE = fs.readFileSync(
    path.join(__dirname, "../../../librewolf/extension/background.js"),
    "utf8",
);

let checks = 0;
function ok(condition, what) {
    checks += 1;
    if (!condition) throw new Error("FAILED: " + what);
}
function eq(actual, expected, what) {
    ok(
        JSON.stringify(actual) === JSON.stringify(expected),
        what + " (got " + JSON.stringify(actual) + ", want " + JSON.stringify(expected) + ")",
    );
}

// ---- a small DOM ------------------------------------------------------------

class FakeMutationObserver {
    constructor(callback) {
        this.callback = callback;
        this.active = false;
        this.owner = null;
    }
    observe(target) {
        this.active = true;
        this.owner = target;
    }
    takeRecords() {
        if (!this.active) return [];
        const n = this.owner && this.owner.__pending_mutations ? this.owner.__pending_mutations : 0;
        this.owner.__pending_mutations = 0;
        return Array.from({ length: n }, () => ({}));
    }
    disconnect() {
        this.active = false;
    }
}

class FakeElement {
    constructor(tag, props) {
        this.tagName = tag.toUpperCase();
        this.localName = tag.toLowerCase();
        this.attributes = {};
        this.innerText = "";
        this.labels = [];
        this.isConnected = true;
        this.checked = false;
        this.disabled = false;
        this.open = false;
        this.selectedIndex = -1;
        this.options = [];
        this._listeners = [];
        this._act = null;
        Object.assign(this, props || {});
    }
    getAttribute(name) {
        if (name === "type" && typeof this.type === "string") return this.type;
        return Object.prototype.hasOwnProperty.call(this.attributes, name)
            ? this.attributes[name]
            : null;
    }
    hasAttribute(name) {
        return Object.prototype.hasOwnProperty.call(this.attributes, name);
    }
    setAttribute(name, value) {
        this.attributes[name] = String(value);
    }
    matches(selector) {
        if (selector === ":disabled") return this.disabled === true;
        return false;
    }
    scrollIntoView() {}
    addEventListener(type, fn) {
        this._listeners.push({ type, fn });
    }
    removeEventListener(type, fn) {
        this._listeners = this._listeners.filter((l) => !(l.type === type && l.fn === fn));
    }
    emit(event) {
        for (const l of this._listeners.filter((l) => l.type === event.type)) l.fn(event);
    }
    click() {
        if (this.disabled) return; // the browser does not dispatch on one
        const doc = this._document;
        if (this.type === "checkbox" || this.type === "radio") {
            if (this.type === "radio") {
                if (doc) doc.activeElement = this;
            } else {
                this.checked = !this.checked;
                if (doc) doc.activeElement = this;
            }
        }
        if (this.focuses && doc) doc.activeElement = this;
        if (this._act) this._act();
    }
    requestSubmit() {
        if (this._mode === "invalid") {
            const ev = { type: "invalid", defaultPrevented: false };
            this.emit(ev);
            return;
        }
        this.emit({ type: "submit", defaultPrevented: false });
        // The form's own default action is a navigation/request: possible, not seen.
        if (this._mutations) {
            const owner = this._document;
            owner.__pending_mutations += this._mutations;
        }
    }
}

function fakeDocument() {
    const doc = {
        title: "",
        activeElement: null,
        body: null,
        __pending_mutations: 0,
        __dialogs: [],
        querySelectorAll(selector) {
            if (String(selector).indexOf("dialog") !== -1) return this.__dialogs;
            return [];
        },
    };
    doc.body = new FakeElement("body");
    doc.body._document = doc;
    doc.activeElement = doc.body;
    return doc;
}

function load() {
    const document = fakeDocument();
    const any = new Proxy(function () {}, {
        get(target, prop) {
            if (prop === Symbol.toPrimitive) return undefined;
            return any;
        },
        apply() {
            return any;
        },
    });
    const sandbox = {
        console: { debug() {}, log() {}, error() {} },
        setTimeout() { return 0; },
        clearInterval() {},
        setInterval() { return 0; },
        browser: any,
        document,
        location: { href: "http://example.test/page" },
        performance: { timeOrigin: 1000 },
        MutationObserver: FakeMutationObserver,
        URL,
        JSON,
        Array,
        Object,
        String,
        Number,
        Math,
        Date,
        RegExp,
        Error,
        Promise,
    };
    sandbox.globalThis = sandbox;
    sandbox.window = sandbox;
    const context = vm.createContext(sandbox);
    vm.runInContext(SOURCE, context, { filename: "background.js" });
    return { context, document, sandbox };
}

// An entry, a page document and a ref that all name the same thing.
function scene(options) {
    const { context, document, sandbox } = load();
    const opts = options || {};
    const element = new FakeElement(opts.tag || "button", opts.props || {});
    element._document = document;
    if (opts.act) element._act = opts.act;
    sandbox.__eidolon_doc_nonce = "n1";
    sandbox.__eidolon_refs = { nonce: "n1", snapshot: opts.snapshot || "s1", els: [element] };
    const entry = { nonce: "n1", time_origin: 1000, tab_id: 1, url: "http://example.test/page" };
    const ref = { index: 0, snapshot: opts.refSnapshot || "s1" };
    return { context, document, sandbox, element, entry, ref };
}

function run(context, code) {
    return vm.runInContext(code, context, { filename: "injected.js" });
}

function click(s) {
    return run(s.context, vm.runInContext(
        "clickCode(" + JSON.stringify(s.entry) + "," + JSON.stringify(s.ref) + ")",
        s.context,
    ));
}

function submit(s) {
    return run(s.context, vm.runInContext(
        "submitCode(" + JSON.stringify(s.entry) + "," + JSON.stringify(s.ref) + ")",
        s.context,
    ));
}

// ---- click -----------------------------------------------------------------

{
    const s = scene({ tag: "input", props: { type: "checkbox" } });
    const r = click(s);
    eq(r.dispatched, true, "click: a checkbox click is dispatched");
    eq(r.outcome, "changed", "click: a checkbox that toggles is a changed outcome");
    eq(r.observed.target.before.checked, false, "click: the checkbox was unchecked before");
    eq(r.observed.target.after.checked, true, "click: the checkbox is checked after");
    eq(r.observed.target.changed, true, "click: the target facet changed");
    eq(r.observed.focus.changed, true, "click: focus moved to the clicked control");
    eq(r.observed.focus.after.name, "", "click: an unnamed input has no invented name");
    eq(r.observed.dialogs.appeared, false, "click: no dialog appeared");
}

{
    const s = scene({ tag: "button", props: { attributes: { "aria-label": "Do nothing" } } });
    const r = click(s);
    eq(r.dispatched, true, "click: a click that changes nothing is still dispatched");
    eq(r.outcome, "unchanged", "click: no observed change is 'unchanged', not failure");
    eq(r.observed.target.changed, false, "click: the target's state did not change");
    eq(r.observed.facets.submit, false, "click: there is no submit facet");
}

{
    const s = scene({ tag: "button", props: { disabled: true } });
    const r = click(s);
    eq(r.dispatched, false, "click: a disabled control is not dispatched");
    eq(r.outcome, "unavailable", "click: a disabled control is 'unavailable'");
    eq(r.reason, "disabled", "click: the reason names the disabled control");
}

{
    const s = scene({
        tag: "button",
        act: () => { s.document.__pending_mutations += 2; },
    });
    const r = click(s);
    eq(r.outcome, "changed", "click: a mutation inside the handler is observed");
    eq(r.observed.mutations.available, true, "click: the mutation observer was available");
    eq(r.observed.mutations.count, 2, "click: both mutations are counted");
    eq(r.observed.mutations.changed, true, "click: mutations count as change");
    eq(r.observed.mutations.capped, false, "click: two mutations are not capped");
}

{
    const s = scene({
        tag: "button",
        act: () => { s.document.title = "Order confirmed"; },
    });
    const r = click(s);
    eq(r.outcome, "changed", "click: a title change is an observed document change");
    eq(r.observed.document.changed, true, "click: the document facet changed");
    eq(r.observed.document.title_after, "Order confirmed", "click: the new title is reported");
    eq(r.observed.document.url_after, "http://example.test/page", "click: the url is unchanged");
}

{
    const s = scene({
        tag: "button",
        act: () => { s.document.__pending_mutations += 100; },
    });
    const r = click(s);
    eq(r.outcome, "changed", "click: many mutations are still a changed outcome");
    eq(r.observed.mutations.count, 64, "click: the mutation count is bounded at 64");
    eq(r.observed.mutations.capped, true, "click: a capped count says so");
}

{
    const dialog = new FakeElement("dialog", { attributes: { "aria-label": "Confirm order" } });
    const s = scene({
        tag: "button",
        act: () => { s.document.__dialogs = [dialog]; s.document.activeElement = dialog; },
    });
    const r = click(s);
    eq(r.outcome, "changed", "click: opening a dialog is a changed outcome");
    eq(r.observed.dialogs.appeared, true, "click: the dialog appearing is observed");
    eq(r.observed.dialogs.after.count, 1, "click: one dialog is open after");
    eq(r.observed.dialogs.after.first[0].name, "Confirm order", "click: the dialog's name is reported, not its text");
    eq(r.observed.focus.after.role, "dialog", "click: focus moved into the dialog");
}

{
    const s = scene({ tag: "button" });
    const r = run(s.context, vm.runInContext(
        "clickCode(" + JSON.stringify(s.entry) + ",{index:0,snapshot:\"other1\"})",
        s.context,
    ));
    ok(/not this document's current one/.test(r.error), "click: a ref from another snapshot is refused");
    eq(r.count, undefined, "click: a refused ref returns no observation");
}

// ---- submit ----------------------------------------------------------------

{
    const s = scene({ tag: "form", props: { _mode: "valid", _mutations: 1 } });
    const r = submit(s);
    eq(r.dispatched, true, "submit: a valid form's requestSubmit is dispatched");
    eq(r.outcome, "changed", "submit: an uncancelled submit is a changed outcome");
    eq(r.observed.submit.event_fired, true, "submit: the submit event fired");
    eq(r.observed.submit.default_prevented, false, "submit: the default was not prevented");
    eq(r.observed.submit.navigation_possible, true, "submit: the default action is possible, not observed");
    eq(r.observed.mutations.count, 1, "submit: a mutation the default action made is counted");
}

{
    const s = scene({ tag: "form", props: { _mode: "invalid" } });
    const r = submit(s);
    eq(r.dispatched, false, "submit: an invalid form dispatches no submit");
    eq(r.outcome, "unavailable", "submit: constraint validation is 'unavailable'");
    eq(r.reason, "constraint_validation", "submit: the reason names constraint validation");
    eq(r.observed.submit.event_fired, false, "submit: no submit event fired");
    eq(r.observed.submit.invalid_events, 1, "submit: the invalid event is observed");
}

{
    const s = scene({ tag: "form", props: { _mode: "valid" } });
    s.element.addEventListener("submit", (ev) => { ev.defaultPrevented = true; });
    const r = submit(s);
    eq(r.dispatched, true, "submit: a prevented submit was still delivered");
    eq(r.outcome, "blocked", "submit: a prevented default is 'blocked'");
    eq(r.reason, "submit_handler_prevented", "submit: the reason names the page handler");
    eq(r.observed.submit.default_prevented, true, "submit: the prevented default is observed");
    eq(r.observed.submit.navigation_possible, false, "submit: no navigation is possible");
}

{
    const s = scene({ tag: "form", props: { _mode: "valid" } });
    s.element.requestSubmit = undefined;
    const r = submit(s);
    eq(r.outcome, "unavailable", "submit: a form without requestSubmit is 'unavailable'");
    eq(r.reason, "no_request_submit", "submit: the reason names the missing requestSubmit");
    eq(r.dispatched, false, "submit: nothing was dispatched");
}

console.log("librewolf action outcomes: " + checks + " checks passed (no browser, no network)");
