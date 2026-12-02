// A DOM small enough to run the extension's injected code against, and no smaller.
//
// The injected code is a string the extension hands to `tabs.executeScript`; these
// tests run that string in a `vm` context whose `window`, `document`, `location` and
// event constructors are this file. It is not a browser: it implements exactly the
// surface the injected code is allowed to touch — attributes, rendered text, computed
// style by explicit map, rects given as data, hit-testing against those rects, an
// event dispatch that bubbles, and a MutationObserver that records what the page
// does. A test that passes here says the *logic* of the outline, the single click and
// the pointer geometry is right; it says nothing about a real page's CSS or pointer.
"use strict";
const vm = require("node:vm");
const fs = require("node:fs");
const path = require("node:path");

const observers = [];

function notify(record) {
    for (const o of observers) {
        if (o.observing) o.records.push(record);
    }
}

class MutationObserver {
    constructor(cb) {
        this.cb = cb;
        this.records = [];
        this.observing = null;
        observers.push(this);
    }
    observe(target, options) {
        this.observing = { target, options };
    }
    takeRecords() {
        const r = this.records;
        this.records = [];
        return r;
    }
    disconnect() {
        this.observing = null;
        const i = observers.indexOf(this);
        if (i >= 0) observers.splice(i, 1);
    }
}

class Event {
    constructor(type, init) {
        this.type = type;
        Object.assign(this, init || {});
        this.defaultPrevented = false;
        this._stop = false;
        this.target = null;
    }
    get isTrusted() {
        return false;
    }
    preventDefault() {
        this.defaultPrevented = true;
    }
    stopPropagation() {
        this._stop = true;
    }
}
class MouseEvent extends Event {}
class PointerEvent extends MouseEvent {}

let document = null;
let window = null;
let location = { href: "https://example.test/page" };

class El {
    constructor(tag, spec, parent) {
        this.localName = String(tag).toLowerCase();
        this.attrs = Object.assign({}, (spec && spec.attrs) || {});
        this._style = Object.assign({ display: "block", visibility: "visible", opacity: "1", cursor: "auto" }, (spec && spec.style) || {});
        this._rect = (spec && spec.rect) || [0, 0, 0, 0];
        this._text = (spec && spec.text) || "";
        this._children = [];
        this.parentElement = parent || null;
        this._listeners = Object.create(null);
        this._connected = false;
        this._type = (spec && spec.type) || this.attrs.type || "text";
        this._options = ((spec && spec.options) || []).map((o, i) => ({
            index: i,
            selected: !!o.selected,
            text: String(o.text === undefined ? o.value : o.text),
            value: String(o.value === undefined ? "" : o.value),
        }));
        this._disabled = !!(spec && spec.disabled);
        this._checked = !!(spec && spec.checked);
        this._contentDocument = (spec && spec.contentDocument) || null;
        this._overlay = !!(spec && spec.overlay);
        this._focusable = !!(spec && (spec.focusable === true || this.attrs.tabindex !== undefined));
        for (const [type, fn] of Object.entries((spec && spec.on) || {})) this.addEventListener(type, fn);
    }
    get tagName() {
        return this.localName.toUpperCase();
    }
    get nodeType() {
        return 1;
    }
    getAttribute(name) {
        return Object.prototype.hasOwnProperty.call(this.attrs, name) ? String(this.attrs[name]) : null;
    }
    hasAttribute(name) {
        return Object.prototype.hasOwnProperty.call(this.attrs, name);
    }
    setAttribute(name, value) {
        this.attrs[name] = String(value);
        notify({ type: "attributes", target: this, attributeName: name });
    }
    get children() {
        return this._children;
    }
    appendChild(child) {
        child.parentElement = this;
        this._children.push(child);
        child._markConnected();
        notify({ type: "childList", target: this, addedNodes: [child], removedNodes: [] });
        return child;
    }
    removeChild(child) {
        const i = this._children.indexOf(child);
        if (i >= 0) this._children.splice(i, 1);
        child._markConnected();
        notify({ type: "childList", target: this, addedNodes: [], removedNodes: [child] });
        return child;
    }
    _markConnected() {
        if (this._root) this._connected = true;
        else this._connected = !!(this.parentElement && this.parentElement.isConnected);
        for (const c of this._children) c._markConnected();
    }
    get isConnected() {
        return this._connected;
    }
    get hidden() {
        return this.hasAttribute("hidden");
    }
    get style() {
        return this._style;
    }
    get innerText() {
        if (this.hidden || this._style.display === "none" || this._style.visibility === "hidden") return "";
        let out = this._text;
        for (const c of this._children) {
            const t = typeof c === "string" ? c : c.innerText;
            out += t;
            if (t && !/\s$/.test(out)) out += " ";
        }
        return out.replace(/\s+/g, " ").trim();
    }
    get outerHTML() {
        return "<" + this.localName + ">";
    }
    getBoundingClientRect() {
        const r = this._rect;
        return { left: r[0], top: r[1], width: r[2], height: r[3], right: r[0] + r[2], bottom: r[1] + r[3] };
    }
    matches(selector) {
        if (selector === ":disabled") return this._disabled === true;
        throw new Error("the shim implements only :disabled, not " + selector);
    }
    get disabled() {
        return this._disabled;
    }
    get readOnly() {
        return this.attrs.readonly !== undefined;
    }
    get required() {
        return this.attrs.required !== undefined;
    }
    get checked() {
        return this._checked;
    }
    get open() {
        return this.hasAttribute("open");
    }
    get options() {
        return this._options;
    }
    get multiple() {
        return this.hasAttribute("multiple");
    }
    get isContentEditable() {
        return this.hasAttribute("contenteditable");
    }
    get tabIndex() {
        if (this._focusable) return 0;
        return -1;
    }
    get labels() {
        return [];
    }
    get contentDocument() {
        return this._contentDocument;
    }
    get activeElement() {
        return document.activeElement;
    }
    focus() {
        document.activeElement = this;
    }
    contains(node) {
        let at = node;
        while (at) {
            if (at === this) return true;
            at = at.parentElement;
        }
        return false;
    }
    addEventListener(type, fn) {
        (this._listeners[type] = this._listeners[type] || []).push(fn);
    }
    dispatchEvent(ev) {
        ev.target = this;
        let at = this;
        let phase = true;
        while (at) {
            const list = at._listeners[ev.type] || [];
            for (const fn of list.slice()) fn.call(at, ev);
            if (!ev.bubbles) phase = false;
            if (!phase || ev._stop) break;
            at = at.parentElement;
        }
        return !ev.defaultPrevented;
    }
    click() {
        // HTMLElement.click(): a click event, then the inline handler the shim was
        // given. It runs no activation behaviour of its own; no test needs one.
        this.dispatchEvent(new Event("click", { bubbles: true, cancelable: true }));
        if (this._inlineClick) this._inlineClick.call(this, new Event("click"));
    }
}

function build(spec, parent) {
    const el = new El(spec.tag || "div", spec, parent || null);
    if (typeof spec.onclick === "function") el._inlineClick = spec.onclick;
    for (const child of spec.children || []) {
        if (typeof child === "string") {
            el._text += child;
            continue;
        }
        el.appendChild(build(child, el));
    }
    return el;
}

function all(root, out) {
    out = out || [];
    for (const c of root.children || []) {
        if (c && c.localName) {
            out.push(c);
            all(c, out);
        }
    }
    return out;
}

/// A page: a body built from `spec.body` (a nested object), the document and window
/// the injected code sees, and the sandbox global. `sandbox` is reused by a caller
/// that wants two runs in one document; `freshPage` makes a second document.
function makePage(spec, sandbox) {
    const body = build(Object.assign({ tag: "body" }, spec.body || {}));
    const documentElement = new El("html", {});
    documentElement._root = true;
    document = {
        body,
        documentElement: Object.assign(documentElement, {
            clientWidth: spec.width === undefined ? 1024 : spec.width,
            clientHeight: spec.height === undefined ? 768 : spec.height,
        }),
        title: spec.title || "a page",
        activeElement: null,
        defaultView: null,
        getElementById(id) {
            for (const el of all(body)) if (el.attrs.id === id) return el;
            return null;
        },
        elementFromPoint(x, y) {
            const nodes = all(body);
            for (let i = nodes.length - 1; i >= 0; i--) {
                const el = nodes[i];
                const r = el._rect;
                if (el._style.pointerEvents === "none") continue;
                if (el.hidden || el._style.display === "none" || el._style.visibility === "hidden") continue;
                if (x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]) {
                    if (el._overlay) return el;
                    // the innermost element in document order is the last one built
                    // inside the point, which is what a browser would answer too
                    return el;
                }
            }
            return document.body;
        },
        querySelector() {
            return null;
        },
    };
    documentElement.appendChild(body);
    documentElement._connected = true;
    body._markConnected();
    window = {
        innerWidth: spec.width === undefined ? 1024 : spec.width,
        innerHeight: spec.height === undefined ? 768 : spec.height,
        scrollX: spec.scrollX || 0,
        scrollY: spec.scrollY || 0,
        devicePixelRatio: spec.dpr === undefined ? 1 : spec.dpr,
        getComputedStyle(el) {
            return el.style;
        },
    };
    document.defaultView = window;
    const href = spec.href || "https://example.test/page";
    location = { href: href, origin: new URL(href).origin };
    const ctx = vm.createContext(
        Object.assign(
            {
                window,
                document,
                location,
                performance: { timeOrigin: 1700000000000 },
                MutationObserver,
                Event,
                MouseEvent,
                PointerEvent,
                URL,
                console,
            },
            sandbox || {},
        ),
    );
    return { ctx, document, window, body, all: () => all(body) };
}

/// The background page, loaded only far enough to get the injected code builders: the
/// extension's own top level does not run, so its browser API is one stub that answers
/// anything with a no-op.
function background() {
    const stub = new Proxy(function () {}, {
        get(target, prop) {
            if (prop === "addListener" || prop === "removeListener") return () => {};
            if (prop === "then") return undefined;
            return stub;
        },
        apply() {
            return stub;
        },
    });
    // The extension's top level connects and arms a heartbeat; the timer is answered
    // with a number so that nothing keeps the test process alive.
    const ctx = vm.createContext({
        browser: stub,
        console,
        setTimeout,
        clearTimeout,
        setInterval: () => 0,
        clearInterval: () => {},
        Promise,
        URL,
    });
    const src = fs.readFileSync(path.join(__dirname, "..", "background.js"), "utf8");
    vm.runInContext(src, ctx, { filename: "background.js" });
    return ctx;
}

/// Run one injected code string in a page's sandbox and return what it answered.
function run(ctx, code) {
    return vm.runInContext(code, ctx);
}

module.exports = { makePage, background, run, El, Event, MouseEvent, PointerEvent, MutationObserver };
