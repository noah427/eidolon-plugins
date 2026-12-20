"use strict";

// `node librewolf/extension/selftest.js` — a smoke test for the shipped browser half's
// *code-generating* functions, with no browser and no network.
//
// This is deliberately small and narrow. The full fake-browser harness the README names
// (`tests/librewolf/js/run.sh`) is where the click, the permission ask, navigation and the
// native port are driven; it is not in this checkout, so this file covers only what G4
// added and does so by running the real generated code against a minimal fake page:
//
//   * `regionOf` — the same region shapes the host refuses, refused here too;
//   * `viewportCode` — the viewport a region is checked against;
//   * `downloadTargetCode` — a ref resolved to an absolute http(s) URL on the document's
//     own origin, and another origin refused.
//
// It is evidence about strings and about those checks, and about nothing else: it does not
// prove the crop draws, the download starts, or the toolbar click enables anything.

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const SOURCE = fs.readFileSync(path.join(__dirname, "background.js"), "utf8");

let failures = 0;
const check = (name, cond, detail) => {
    if (cond) {
        console.log("ok   " + name);
    } else {
        failures += 1;
        console.log("FAIL " + name + (detail === undefined ? "" : ": " + detail));
    }
};

// The extension, with the browser APIs it touches at load time stubbed to do nothing.
const port = {
    sent: [],
    postMessage(m) {
        this.sent.push(m);
    },
    onMessage: { addListener() {} },
    onDisconnect: { addListener() {} },
};
const listener = { addListener() {} };
const browser = {
    runtime: { connectNative: () => port, lastError: undefined },
    browserAction: { onClicked: listener },
    tabs: {
        executeScript: async () => [],
        onUpdated: listener,
        onRemoved: listener,
        onCreated: listener,
        onDetached: listener,
        onAttached: listener,
        query: async () => [],
        get: async () => ({}),
    },
    permissions: { contains: async () => true, request: async () => true, remove: async () => true },
    webNavigation: { onCommitted: listener, onBeforeNavigate: listener },
    downloads: { download: async () => 1 },
};
const ctx = vm.createContext({
    browser,
    console: { debug() {}, log() {}, error() {} },
    setTimeout: () => 0,
    setInterval: () => 0,
    clearInterval: () => {},
    URL,
});
vm.runInContext(SOURCE, ctx, { filename: "background.js" });
const fn = (name) => vm.runInContext(name, ctx);

const ORIGIN = "https://example.test";
const entry = {
    tab_id: 7,
    url: ORIGIN + "/page",
    origin: ORIGIN,
    pattern: ORIGIN + "/*",
    nonce: "nonce-of-document",
    time_origin: 1,
};

// A page with one link, and the ref table `structure` would have left in the sandbox's own
// world. The element's href is a value the page holds; only its address crosses back.
function pageWith(href) {
    const el = {
        tagName: "A",
        localName: "a",
        href,
        isConnected: true,
        getAttribute: () => null,
    };
    return {
        URL,
        document: { title: "A page", body: null, documentElement: null },
        location: { href: entry.url },
        performance: { timeOrigin: entry.time_origin },
        window: {
            getComputedStyle: () => ({ display: "block", visibility: "visible", opacity: "1" }),
            innerWidth: 1280,
            innerHeight: 800,
            devicePixelRatio: 2,
        },
        __eidolon_doc_nonce: entry.nonce,
        __eidolon_refs: { nonce: entry.nonce, snapshot: "abcd1234", els: [el] },
    };
}

const ref = { index: 0, snapshot: "abcd1234" };
const resolve = (href) =>
    vm.runInNewContext(fn("downloadTargetCode")(entry, ref), pageWith(href));

{
    const got = resolve(ORIGIN + "/report.pdf");
    check("a ref naming a same-origin link resolves to its absolute address", got.url === ORIGIN + "/report.pdf", JSON.stringify(got));
}
{
    const got = resolve("https://elsewhere.test/report.pdf");
    check(
        "a ref naming another origin is refused in the page, before any download",
        typeof got.error === "string" && got.error.indexOf("another origin") !== -1,
        JSON.stringify(got),
    );
}
{
    const got = resolve("javascript:alert(1)");
    check(
        "a ref naming a non-http(s) address is refused",
        typeof got.error === "string" && got.error.indexOf("only http(s)") !== -1,
        JSON.stringify(got),
    );
}
{
    const page = pageWith(ORIGIN + "/report.pdf");
    const got = vm.runInNewContext(fn("viewportCode")(), page);
    check(
        "the viewport is read from the document itself, with its device pixel ratio",
        got.width === 1280 && got.height === 800 && got.dpr === 2,
        JSON.stringify(got),
    );
}
{
    const regionOf = fn("regionOf");
    const good = regionOf({ x: 10, y: 20, w: 100, h: 50 });
    check("a well-formed region is taken as it stands", good.x === 10 && good.y === 20 && good.w === 100 && good.h === 50, JSON.stringify(good));
    check("no region is no region", regionOf(undefined) === null && regionOf(null) === null);
    for (const [name, bad] of [
        ["a zero-width", { x: 0, y: 0, w: 0, h: 5 }],
        ["a negative", { x: -1, y: 0, w: 5, h: 5 }],
        ["a fractional", { x: 0, y: 0, w: 1.5, h: 5 }],
    ]) {
        const got = regionOf(bad);
        check("regionOf refuses " + name + " region", got && typeof got.error === "string", JSON.stringify(got));
    }
    const notAnObject = regionOf("10,20,100,50");
    check("regionOf refuses a region that is not an object", notAnObject && typeof notAnObject.error === "string", JSON.stringify(notAnObject));
}

// ---- a ref is scrolled into view and measured against the viewport -------------
//
// `targetRectCode` is run as generated, against a fake page, so the checks it makes are the
// ones the browser half makes: a ref that is not this document's, an element that is not
// rendered or cannot be brought into view, an occluder, and the clipping to the viewport.

function targetPage(opts) {
    const o = opts || {};
    let rect = o.rect;
    const el = {
        localName: "div",
        isConnected: true,
        getBoundingClientRect: () => rect,
        scrollIntoView: (options) => {
            el.__scrolled = options;
            if (o.after) rect = o.after;
        },
        contains: (node) => node === el,
    };
    return {
        el,
        URL,
        document: {
            elementFromPoint: (px, py) => (o.hit ? o.hit(px, py, el) : el),
        },
        location: { href: entry.url },
        performance: { timeOrigin: entry.time_origin },
        window: {
            innerWidth: o.vw || 1280,
            innerHeight: o.vh || 800,
            devicePixelRatio: o.dpr || 2,
            getComputedStyle: () => ({ display: o.display || "block", visibility: "visible", opacity: "1", pointerEvents: o.pointerEvents || "auto" }),
        },
        __eidolon_doc_nonce: entry.nonce,
        __eidolon_refs: { nonce: entry.nonce, snapshot: "abcd1234", els: [el] },
    };
}

function runTarget(opts, scroll, refOverride) {
    const page = targetPage(opts);
    const code = fn("targetRectCode")(entry, refOverride || ref, scroll);
    const got = vm.runInNewContext(code, page);
    return { got, page };
}

{
    const { got, page } = runTarget(
        { rect: { left: 10, top: 3000, right: 130, bottom: 3080, width: 120, height: 80 },
          after: { left: 10, top: 100, right: 130, bottom: 180, width: 120, height: 80 } },
        true,
    );
    check("a ref below the fold is scrolled into view, centred", page.el.__scrolled && page.el.__scrolled.block === "center", JSON.stringify(page.el.__scrolled));
    check(
        "the rectangle is the element's after the scroll, in whole CSS pixels",
        got.rect && got.rect.x === 10 && got.rect.y === 100 && got.rect.w === 120 && got.rect.h === 80,
        JSON.stringify(got),
    );
    check("the viewport and its dpr come back with the rectangle", got.viewport && got.viewport.width === 1280 && got.viewport.height === 800 && got.viewport.dpr === 2, JSON.stringify(got.viewport));
    check("an unoccluded target is not reported as occluded", got.occluded === false && got.visible_fraction === 1, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: -50, top: -20, right: 90, bottom: 40, width: 140, height: 60 } },
        false,
    );
    check(
        "a target hanging off the viewport is clipped to the visible part",
        got.rect && got.rect.x === 0 && got.rect.y === 0 && got.rect.w === 90 && got.rect.h === 40,
        JSON.stringify(got),
    );
}
{
    const { got, page } = runTarget(
        { rect: { left: 0, top: 300, right: 120, bottom: 3020, width: 120, height: 2720 },
          after: { left: 0, top: 0, right: 120, bottom: 2720, width: 120, height: 2720 } },
        true,
    );
    check("a target taller than the viewport is aligned to its top, not centred", page.el.__scrolled && page.el.__scrolled.block === "start", JSON.stringify(page.el.__scrolled));
    check("and the visible part is the top screenful", got.rect && got.rect.y === 0 && got.rect.h === 800, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: 10, top: 900, right: 130, bottom: 980, width: 120, height: 80 } },
        false,
    );
    check("a target outside the viewport without scrolling is refused", typeof got.error === "string" && got.error.indexOf("outside the viewport") !== -1, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: 10, top: 100, right: 130, bottom: 180, width: 120, height: 80 }, display: "none" },
        false,
    );
    check("a target that is not rendered is refused", typeof got.error === "string" && got.error.indexOf("not rendered") !== -1, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: 10, top: 100, right: 130, bottom: 180, width: 120, height: 80 },
          hit: () => ({ localName: "aside", contains: () => false }) },
        false,
    );
    check("a target covered at its centre is refused, not captured under its name", typeof got.error === "string" && got.error.indexOf("covered at its centre") !== -1, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: 0, top: 100, right: 100, bottom: 200, width: 100, height: 100 },
          // The left two columns of the 5x5 sample grid are covered; the centre is not.
          hit: (px, py, el) => (px < 40 ? { localName: "aside", contains: () => false } : el) },
        false,
    );
    check(
        "a target partly covered is reported with the share of sampled points that hit it",
        got.occluded === true && Math.abs(got.visible_fraction - 0.6) < 1e-9,
        JSON.stringify(got),
    );
}
{
    const { got } = runTarget(
        { rect: { left: 10, top: 100, right: 130, bottom: 180, width: 120, height: 80 }, pointerEvents: "none" },
        false,
    );
    check("pointer-events: none makes occlusion unverifiable, and that is said as null, not faked", got.occluded === null && got.visible_fraction === null, JSON.stringify(got));
}
{
    const { got } = runTarget(
        { rect: { left: 10, top: 100, right: 130, bottom: 180, width: 120, height: 80 } },
        false,
        { index: 0, snapshot: "deadbeef" },
    );
    check("a ref from another outline is refused before anything is measured", typeof got.error === "string" && got.error.indexOf("not this document's current one") !== -1, JSON.stringify(got));
}

// ---- download targets: credentials are not an origin ---------------------------
{
    const got = resolve("https://user:secret@example.test/report.pdf");
    check(
        "a ref naming a url with embedded credentials is refused in the page",
        typeof got.error === "string" && got.error.indexOf("username or password") !== -1,
        JSON.stringify(got),
    );
}
{
    const got = resolve("//elsewhere.test/report.pdf");
    check("a protocol-relative address to another host is refused", typeof got.error === "string" && got.error.indexOf("another origin") !== -1, JSON.stringify(got));
}

// ---- the inventory note tells the truth about windows --------------------------
// The query has no windowId filter, so it already covers every window. The old note said a
// popup that was not listed was `in another window`, which was false and sent a reader to
// look for a window that was never the reason.
check("the inventory queries every window", /browser\.tabs\.query\(\{\}\)/.test(SOURCE));
check("the inventory note does not claim an absent popup is in another window", SOURCE.indexOf("not in this list is in another window") === -1);
check("the inventory note names a hidden toolbar as the reason the click may not exist", /toolbar=no/.test(SOURCE));

// ---- open: the new-tab path ------------------------------------------------
// The target check is pure; the auto-share path is driven against the same stub
// browser, with a tab that is immediately complete and a permission that is
// either held or not.
{
    const target = fn("openTarget")("https://example.test/a?b=1");
    check(
        "openTarget normalises an absolute http(s) url with its origin and pattern",
        target.url === "https://example.test/a?b=1" &&
            target.origin === "https://example.test" &&
            target.pattern === "https://example.test/*",
        JSON.stringify(target),
    );
}
{
    const target = fn("openTarget")("file:///etc/passwd");
    check(
        "openTarget refuses a non-http(s) address",
        typeof target.error === "string" && target.error.indexOf("http(s)") !== -1,
        JSON.stringify(target),
    );
}
{
    const target = fn("openTarget")("/relative");
    check("openTarget refuses a relative address", typeof target.error === "string", JSON.stringify(target));
}
{
    const target = fn("openTarget")("   ");
    check("openTarget refuses an empty url", typeof target.error === "string", JSON.stringify(target));
}

(async () => {
    const runOpen = fn("runOpen");
    const created = [];
    const pages = new Map();
    const resultFor = (id) =>
        port.sent.filter((m) => m.type === "result" && m.id === id).slice(-1)[0];
    const stateNow = () => port.sent.filter((m) => m.type === "state").slice(-1)[0];

    browser.tabs.create = async (opts) => {
        const id = 90 + created.length;
        created.push(opts);
        pages.set(id, {
            id,
            url: opts.url,
            status: "complete",
            title: "Opened page " + id,
            openerTabId: undefined,
        });
        return { id, url: opts.url };
    };
    browser.tabs.get = async (id) => {
        const t = pages.get(id);
        if (!t) throw new Error("no such tab");
        return t;
    };
    browser.tabs.executeScript = async (id) => {
        const t = pages.get(id);
        return [{ href: t.url, time_origin: 42, nonce: "nonce-open-" + id }];
    };
    browser.permissions.contains = async () => true;

    await runOpen(701, { url: "https://example.test/opened" });
    const r1 = resultFor(701);
    check(
        "open creates a tab at the url and shares it when the origin permission is already held",
        r1 && r1.ok === true && r1.result.shared === true && r1.result.tab_id === 90 &&
            created[0] && created[0].url === "https://example.test/opened",
        JSON.stringify(r1),
    );
    const s1 = stateNow();
    check(
        "the auto-shared tab is announced as enabled with its origin",
        s1 && s1.tabs.some((t) => t.tab_id === 90 && t.origin === "https://example.test" && t.confirmed === true),
        JSON.stringify(s1),
    );

    browser.permissions.contains = async () => false;
    await runOpen(702, { url: "https://other.test/x" });
    const r2 = resultFor(702);
    check(
        "without the site permission the tab is opened but left unshared, with the reason",
        r2 && r2.ok === true && r2.result.opened === true && r2.result.shared === false &&
            r2.result.needs_permission === "https://other.test/*" &&
            r2.result.tab_id === 91,
        JSON.stringify(r2),
    );
    const s2 = stateNow();
    check(
        "an unshared opened tab is not in the enabled set",
        s2 && !s2.tabs.some((t) => t.tab_id === 91),
        JSON.stringify(s2),
    );

    const before = created.length;
    await runOpen(703, { url: "javascript:alert(1)" });
    const r3 = resultFor(703);
    check(
        "an invalid url is refused before any tab is created",
        r3 && r3.ok === false && created.length === before,
        JSON.stringify(r3),
    );

    if (failures > 0) {
        console.log("\n" + failures + " check(s) failed");
        process.exit(1);
    }
    console.log("\nall checks passed");
})();
