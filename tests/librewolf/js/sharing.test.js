"use strict";

// The shipped extension's *sharing* flow, with no browser and no network.
// `librewolf/extension/background.js` is loaded whole into a Node VM with a fake
// `browser`; the events a browser would dispatch are dispatched here, and the
// page action's click is the only way sharing is allowed to start or an origin
// is allowed to be approved.
//
// What this pins:
//   * a tab the toolbar click enabled does not follow anything until its page
//     action is clicked;
//   * clicking the page action on the shared tab approves that tab's own exact
//     origin for its children; a same-origin child is attached;
//   * a child opened by a tab that is enabled but not sharing is not attached;
//   * a tab with no opener is never attached;
//   * a cross-origin child — a distinct subdomain is a distinct origin — is not
//     attached, is not probed or injected, and waits with the page action as the
//     prompt; approving it asks Firefox for exactly that host's pattern, inside
//     the click's gesture, and then attaches it;
//   * a descendant that leaves its approved origin is revoked, and the tabs it
//     opened are revoked with it;
//   * stopping sharing revokes the whole tree but leaves the shared tab enabled;
//   * disabling the shared tab revokes the tree too.
//
// It does NOT prove that LibreWolf accepts a `permissions.request` from a page
// action click, that the page action is visible in every window, or that the
// opener record is present for every kind of popup. No live browser is used.

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const SOURCE = fs.readFileSync(
    path.join(__dirname, "../../../librewolf/extension/background.js"),
    "utf8",
);

let checks = 0;
function ok(condition, what, detail) {
    checks += 1;
    if (!condition) {
        throw new Error("FAILED: " + what + (detail === undefined ? "" : " :: " + detail));
    }
}
function eq(actual, expected, what) {
    ok(
        JSON.stringify(actual) === JSON.stringify(expected),
        what + " (got " + JSON.stringify(actual) + ", want " + JSON.stringify(expected) + ")",
    );
}

function settle() {
    let p = Promise.resolve();
    for (let i = 0; i < 300; i += 1) p = p.then(() => undefined);
    return p;
}

function makeWorld() {
    const listeners = {};
    const listen = (name) => ({
        addListener(fn) {
            (listeners[name] = listeners[name] || []).push(fn);
        },
    });

    const state = {
        tabs: new Map(),
        granted: new Set(),
        deny: new Set(),
        requests: [],
        removed: [],
        executions: [],
        posts: [],
        waiters: new Map(),
        inGesture: false,
        gestureViolations: [],
        actions: new Map(),
        nextCmd: 1,
        portListener: null,
    };

    function copy(t) {
        return Object.assign({}, t);
    }
    function addTab(id, url, opener, title) {
        const tab = {
            id: id,
            url: url,
            title: title || url,
            nonce: "nonce-of-" + id + "-0",
            time: 1000 + id,
        };
        if (typeof opener === "number") tab.openerTabId = opener;
        state.tabs.set(id, tab);
        return tab;
    }
    function navigate(id, url) {
        const tab = state.tabs.get(id);
        if (!tab) throw new Error("no tab " + id);
        tab.url = url;
        tab.nonce = "nonce-of-" + id + "-" + (Number(tab.nonce.split("-").pop()) + 1);
        tab.time += 1;
        return tab;
    }
    function action(tabId) {
        return state.actions.get(tabId) || { shown: false, title: "" };
    }

    const port = {
        postMessage(msg) {
            state.posts.push(msg);
            if (msg && msg.type === "result" && state.waiters.has(msg.id)) {
                const resolve = state.waiters.get(msg.id);
                state.waiters.delete(msg.id);
                resolve(msg);
            }
        },
        onMessage: { addListener: (fn) => { state.portListener = fn; } },
        onDisconnect: { addListener() {} },
    };

    const browser = {
        runtime: { connectNative: () => port, lastError: undefined },
        browserAction: { onClicked: listen("browserAction") },
        pageAction: {
            onClicked: listen("pageAction"),
            show(tabId) {
                const a = action(tabId);
                a.shown = true;
                state.actions.set(tabId, a);
                return Promise.resolve();
            },
            hide(tabId) {
                const a = action(tabId);
                a.shown = false;
                state.actions.set(tabId, a);
                return Promise.resolve();
            },
            setTitle(args) {
                const a = action(args.tabId);
                a.title = args.title;
                state.actions.set(args.tabId, a);
                return Promise.resolve();
            },
        },
        tabs: {
            onUpdated: listen("tabs.onUpdated"),
            onRemoved: listen("tabs.onRemoved"),
            onCreated: listen("tabs.onCreated"),
            onDetached: listen("tabs.onDetached"),
            onAttached: listen("tabs.onAttached"),
            query: async () => Array.from(state.tabs.values()).map(copy),
            get: async (id) => {
                if (!state.tabs.has(id)) throw new Error("no tab " + id);
                return copy(state.tabs.get(id));
            },
            executeScript: async (id) => {
                const t = state.tabs.get(id);
                if (!t) throw new Error("no tab " + id);
                state.executions.push(id);
                return [{ nonce: t.nonce, time_origin: t.time, href: t.url, title: t.title }];
            },
        },
        permissions: {
            contains: async (args) => (args.origins || []).every((p) => state.granted.has(p)),
            request: async (args) => {
                const origins = args.origins || [];
                state.requests.push({ origins: origins.slice(), inGesture: state.inGesture });
                if (!state.inGesture) state.gestureViolations.push(origins.join(","));
                const granted = !origins.some((p) => state.deny.has(p));
                if (granted) for (const p of origins) state.granted.add(p);
                return granted;
            },
            remove: async (args) => {
                const origins = args.origins || [];
                state.removed.push(origins.slice());
                for (const p of origins) state.granted.delete(p);
                return true;
            },
        },
        webNavigation: { onCommitted: listen("webNavigation.onCommitted"), onBeforeNavigate: listen("webNavigation.onBeforeNavigate") },
    };

    const sandbox = {
        browser,
        console: { debug() {}, log() {}, error() {} },
        setTimeout: () => 0,
        clearInterval() {},
        setInterval: () => 0,
        URL,
        Promise,
        JSON,
        Object,
        Array,
        String,
        Number,
        Math,
        Date,
        RegExp,
        Error,
    };
    const context = vm.createContext(sandbox);
    vm.runInContext(SOURCE, context, { filename: "background.js" });

    async function emit(name, ...args) {
        const fns = (listeners[name] || []).slice();
        state.inGesture = true;
        const results = [];
        for (const fn of fns) results.push(fn(...args));
        state.inGesture = false;
        await Promise.all(results.map((r) => Promise.resolve(r).catch(() => undefined)));
        await settle();
    }

    async function tabsOp() {
        const id = state.nextCmd++;
        const answer = new Promise((resolve) => state.waiters.set(id, resolve));
        state.portListener({ v: 2, type: "command", id: id, op: "tabs" });
        await settle();
        return answer;
    }

    function tabRecord(out, id) {
        const found = (out.result.tabs || []).find((t) => t.tab_id === id);
        ok(found, "tab " + id + " is in the inventory", JSON.stringify(out));
        return found;
    }

    function requestFor(pattern) {
        return state.requests.filter((r) => r.origins.indexOf(pattern) !== -1);
    }

    return {
        state,
        addTab,
        navigate,
        emit,
        tabsOp,
        tabRecord,
        requestFor,
        action,
        async enable(id) {
            await emit("browserAction", copy(state.tabs.get(id)));
        },
        async share(id) {
            await emit("pageAction", copy(state.tabs.get(id)));
        },
    };
}

async function test() {
    const w = makeWorld();
    const { state } = w;

    // The shared tab: an ordinary page the operator enables with the toolbar button.
    w.addTab(7, "https://www.fau.edu/index.html", null, "FAU");
    await w.enable(7);

    let out = await w.tabsOp();
    let root = w.tabRecord(out, 7);
    eq(root.enabled, true, "toolbar click enables the tab");
    eq(root.sharing, false, "enabling a tab does not start sharing");
    eq(root.shared_root, null, "the enabled tab is not in a sharing tree");
    eq(w.action(7).shown, true, "the page action is offered on an enabled tab");
    ok(/click to opt in/.test(w.action(7).title), "the page action says the opt-in is a click", w.action(7).title);
    eq(w.requestFor("https://www.fau.edu/*").length, 1, "the toolbar click asked for the tab's own origin");
    eq(state.gestureViolations, [], "the click's permission ask ran inside the gesture");

    // A page may already have opened a child before the operator opts in. It is
    // not attached while the tab is merely enabled, and it is found by the scan
    // the opt-in runs.
    w.addTab(5, "https://www.fau.edu/already-open", 7, "Already open");
    await w.emit("tabs.onCreated", { id: 5, openerTabId: 7, url: "https://www.fau.edu/already-open" });
    await w.emit("tabs.onUpdated", 5, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 5).enabled, false, "a child opened before the opt-in is not attached by the enablement");
    eq(w.tabRecord(out, 5).awaiting_approval, null, "and nothing is waiting before sharing starts");

    // Opt in: only the page action click does this.
    await w.share(7);
    out = await w.tabsOp();
    root = w.tabRecord(out, 7);
    eq(root.enabled, true, "opting in keeps the shared tab enabled");
    eq(root.sharing, true, "the page action click starts sharing");
    ok(/following/.test(w.action(7).title), "the page action now offers stopping", w.action(7).title);
    eq(w.tabRecord(out, 5).enabled, true, "a same-origin child opened before the opt-in is attached by the scan");
    eq(w.tabRecord(out, 5).shared_root, 7, "it belongs to the tree");

    // A same-origin child: the shared tab's own origin was approved by the opt-in.
    w.addTab(8, "https://www.fau.edu/popup", 7, "FAU popup");
    await w.emit("tabs.onCreated", { id: 8, openerTabId: 7, url: "https://www.fau.edu/popup" });
    await w.emit("tabs.onUpdated", 8, { status: "complete" });
    out = await w.tabsOp();
    const child = w.tabRecord(out, 8);
    eq(child.enabled, true, "a same-origin child is attached");
    eq(child.shared_from, 7, "the child names the tab it came from");
    eq(child.shared_root, 7, "the child names the shared root");
    eq(child.awaiting_approval, null, "an attached child is not waiting");
    eq(w.action(8).shown, false, "an attached child has no page action control");

    // An unrelated tab: no opener, so sharing never touches it.
    w.addTab(9, "https://www.fau.edu/ordinary", null, "Ordinary");
    await w.emit("tabs.onCreated", { id: 9, url: "https://www.fau.edu/ordinary" });
    await w.emit("tabs.onUpdated", 9, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 9).enabled, false, "a tab with no opener is not attached");
    eq(w.tabRecord(out, 9).awaiting_approval, null, "a tab with no opener does not wait for approval");

    // An enabled tab that is not sharing does not pass anything to its child.
    w.addTab(20, "https://example.test/page", null, "Another enabled tab");
    await w.enable(20);
    w.addTab(21, "https://example.test/child", 20, "Child of an unshared tab");
    await w.emit("tabs.onCreated", { id: 21, openerTabId: 20, url: "https://example.test/child" });
    await w.emit("tabs.onUpdated", 21, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 21).enabled, false, "a child of an enabled but unshared tab is not attached");
    eq(w.tabRecord(out, 21).awaiting_approval, null, "it is not a descendant of a shared tree at all");

    // A distinct subdomain is a distinct origin: not approved, not attached, not probed.
    const beforeExec = state.executions.filter((id) => id === 11).length;
    w.addTab(11, "https://idp.fau.edu/login", 7, "FAU identity");
    await w.emit("tabs.onCreated", { id: 11, openerTabId: 7, url: "https://idp.fau.edu/login" });
    await w.emit("tabs.onUpdated", 11, { status: "complete" });
    out = await w.tabsOp();
    const waiting = w.tabRecord(out, 11);
    eq(waiting.enabled, false, "an unapproved cross-origin child is not attached");
    eq(waiting.awaiting_approval.root, 7, "the waiting tab names the shared root");
    eq(waiting.awaiting_approval.origin, "https://idp.fau.edu", "the waiting tab names its exact origin");
    eq(state.executions.filter((id) => id === 11).length, beforeExec, "nothing was injected into the waiting tab");
    eq(w.requestFor("https://idp.fau.edu/*").length, 0, "no permission was asked for without a click");
    eq(state.granted.has("https://idp.fau.edu/*"), false, "www.fau.edu's approval does not cover idp.fau.edu");
    eq(w.action(11).shown, true, "the waiting tab has a page action prompt");
    ok(/idp\.fau\.edu/.test(w.action(11).title), "the prompt names the exact origin", w.action(11).title);

    // A tab opened by a tab that is itself only waiting is not a descendant: the
    // chain does not pass through an attached member.
    w.addTab(13, "https://idp.fau.edu/child", 11, "Child of a waiting tab");
    await w.emit("tabs.onCreated", { id: 13, openerTabId: 11, url: "https://idp.fau.edu/child" });
    await w.emit("tabs.onUpdated", 13, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 13).enabled, false, "a tab opened by a waiting tab is not attached");
    eq(w.tabRecord(out, 13).awaiting_approval, null, "and it does not become a waiting tab of the tree");

    // A toolbar click on a waiting tab is the ordinary enablement: it makes the tab
    // independent, not a member of the tree, and clears the wait.
    w.addTab(14, "https://login.fau.edu/sso", 7, "FAU SSO");
    await w.emit("tabs.onCreated", { id: 14, openerTabId: 7, url: "https://login.fau.edu/sso" });
    await w.emit("tabs.onUpdated", 14, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 14).awaiting_approval.origin, "https://login.fau.edu", "a second distinct subdomain waits separately");
    await w.enable(14);
    out = await w.tabsOp();
    const independent = w.tabRecord(out, 14);
    eq(independent.enabled, true, "the toolbar click enables the waiting tab on its own");
    eq(independent.shared_from, null, "the independently enabled tab is not a descendant");
    eq(independent.shared_root, null, "the independently enabled tab is not in the tree");
    eq(independent.awaiting_approval, null, "the toolbar click clears the wait");

    // Approving is a click on the waiting tab's page action: one exact host pattern,
    // requested inside the gesture.
    await w.share(11);
    const asks = w.requestFor("https://idp.fau.edu/*");
    eq(asks.length, 1, "approval asked for exactly the waiting origin's pattern");
    eq(asks[0].inGesture, true, "the approval ask ran inside the click's gesture");
    eq(state.gestureViolations, [], "no permission ask ran outside a gesture");
    out = await w.tabsOp();
    const approved = w.tabRecord(out, 11);
    eq(approved.enabled, true, "the approved child is attached");
    eq(approved.shared_root, 7, "the approved child belongs to the same tree");
    eq(approved.awaiting_approval, null, "it no longer waits");
    eq(state.granted.has("https://idp.fau.edu/*"), true, "the exact subdomain's permission was granted");

    // A grandchild through the attached child, on an approved origin.
    w.addTab(12, "https://idp.fau.edu/inside", 11, "Grandchild");
    await w.emit("tabs.onCreated", { id: 12, openerTabId: 11, url: "https://idp.fau.edu/inside" });
    await w.emit("tabs.onUpdated", 12, { status: "complete" });
    out = await w.tabsOp();
    const grandchild = w.tabRecord(out, 12);
    eq(grandchild.enabled, true, "a descendant of an attached descendant is attached");
    eq(grandchild.shared_from, 11, "the grandchild names its own opener");
    eq(grandchild.shared_root, 7, "the grandchild names the shared root");

    // The intermediate child leaves its approved origin: it and its subtree end;
    // the root keeps sharing.
    w.navigate(11, "https://elsewhere.test/");
    await w.emit("tabs.onUpdated", 11, { url: "https://elsewhere.test/", status: "loading" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 11).enabled, false, "a shared child that leaves its origin is revoked");
    eq(w.tabRecord(out, 12).enabled, false, "the subtree below it is revoked with it");
    eq(w.tabRecord(out, 7).sharing, true, "the shared tab is still sharing");
    eq(w.tabRecord(out, 8).enabled, true, "a sibling is untouched");

    // Stopping sharing: the whole tree is revoked, the shared tab stays enabled.
    await w.share(7);
    out = await w.tabsOp();
    root = w.tabRecord(out, 7);
    eq(root.enabled, true, "stopping sharing leaves the shared tab itself enabled");
    eq(root.sharing, false, "the tree is no longer sharing");
    eq(w.tabRecord(out, 8).enabled, false, "every attached descendant is revoked when sharing stops");
    ok(!state.granted.has("https://idp.fau.edu/*"), "the approval's site permission was released");
    ok(state.granted.has("https://www.fau.edu/*"), "the shared tab still needs its own site permission");
    ok(/click to opt in/.test(w.action(7).title), "the page action offers the opt-in again", w.action(7).title);

    // Disabling the shared tab, if it were sharing, also revokes the tree.
    await w.share(7);
    w.addTab(30, "https://www.fau.edu/again", 7, "Again");
    await w.emit("tabs.onCreated", { id: 30, openerTabId: 7, url: "https://www.fau.edu/again" });
    await w.emit("tabs.onUpdated", 30, { status: "complete" });
    out = await w.tabsOp();
    eq(w.tabRecord(out, 30).enabled, true, "a new same-origin child attaches to the new share");
    await w.enable(7); // the toolbar click on an enabled tab: revoke
    out = await w.tabsOp();
    eq(w.tabRecord(out, 7).enabled, false, "the toolbar click disables the shared tab");
    eq(w.tabRecord(out, 30).enabled, false, "disabling the shared tab revokes its tree");

    eq(state.gestureViolations, [], "every permission ask in the whole test ran inside a gesture");

    console.log(
        "librewolf tab sharing: " + checks + " checks passed (no browser, no network)",
    );
}

test().catch((e) => {
    console.error(e && e.stack ? e.stack : String(e));
    process.exit(1);
});
