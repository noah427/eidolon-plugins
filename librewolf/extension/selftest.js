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
const port = { postMessage() {}, onMessage: { addListener() {} }, onDisconnect: { addListener() {} } };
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

if (failures > 0) {
    console.log("\n" + failures + " check(s) failed");
    process.exit(1);
}
console.log("\nall checks passed");
