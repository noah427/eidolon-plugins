"use strict";

// The librewolf bridge, browser side. The README beside this file is the whole
// picture; this is the half that runs inside the browser.
//
// What this half owns, and what it deliberately does not:
//
//   * A tab is enabled in one of two ways, and only two. A person clicks the
//     toolbar button on an existing tab — that click is the only way an
//     *existing* tab is ever enabled, and it is also the only place a tab's own
//     site permission is asked for, inside the person's gesture. Or the
//     assistant asks `op: "open"` to open a *new* tab; that verb creates exactly
//     one tab and auto-shares only that tab, and only when the site permission
//     for the origin it landed on is already held (Firefox refuses a permission
//     ask with no user gesture behind it). Without that permission the new tab
//     stays open and unshared. No message, command or API enables any other tab.
//     Clicking the toolbar button on an enabled tab revokes it. Each tab is
//     enabled independently and a browser restart enables nothing: this page's
//     state is memory, and a memory dies with its browser.
//   * A second, explicit gesture — a click on the page action shown on an enabled
//     tab — opts that tab into following the tabs it opens (see "sharing" below).
//     A descendant is attached only when its exact origin was approved for that
//     tree: the root's own origin at opt-in, and any other origin only after the
//     person clicks the page action on the waiting tab and grants Firefox's site
//     permission for *that* host. A distinct subdomain is a distinct origin and
//     gets its own prompt. A waiting tab is not read, probed or injected.
//     Stopping sharing revokes the whole tree, and so does revoking any tab in it.
//   * The inventory (`op: "tabs"`) lists every tab with its title, url and
//     whether it is enabled. It is metadata and nothing else: the op never
//     injects into any tab and never enables one.
//   * Every request names a tab id *and* the document it was issued for. The
//     document's identity is a nonce kept in the content script's own world; it
//     is created the first time this extension looks at a document, so a reload
//     at the same URL gets a fresh one, whatever the clock reads and whether or
//     not a revocation event arrived. Read-only ops compare it; the ops that
//     *act* compare it inside the same injected run that acts, so a stale
//     request can never move a mouse or type into a replacement document.
//   * Control continues across a same-origin navigation and stops at a
//     cross-origin one. A same-origin navigation loads a new document, which is
//     why the identity — and every ref taken from the old document — dies with
//     it, while the tab stays enabled and the site permission stays in force. A
//     cross-origin navigation ends the enablement before any read or action,
//     and a new enablement needs another click.
//   * Refs are an index into an element table kept on the sandbox's own global,
//     next to the document nonce. Nothing is written into the page — not even a
//     marker attribute — so the page cannot see the table, and the table dies
//     with the document that made it.
//   * Page text is data. Nothing read from a page is interpreted, stored,
//     marked up, or put back into a page.
//   * Secrets are what this must not carry out of a page. The outline names
//     elements; it never contains a form control's *value*, and an element that
//     is not rendered is not in it at all. See `structureCode`.

const HOST_NAME = "eidolon_librewolf";
const ADDON_ID = "librewolf-bridge@eidolon.local";
const EXT_VERSION = "0.4.0";

// The wire between this half and the host. The two ship together, and the host
// refuses a hello that does not name this version rather than guessing at a
// different shape of `state`.
const PROTOCOL_V = 2;

const DEFAULT_MAX_CHARS = 8000;
const MAX_CHARS = 200000;
const DEFAULT_MAX_NODES = 400;
const MAX_NODES = 4000;

let port = null;
let heartbeat = null;
let reconnectDelayMs = 2000;

/// tab_id -> {tab_id, url, title, origin, pattern, generation, nonce,
/// time_origin, confirmed, enabled_at_ms}. The whole of what a click bought, and
/// nothing that outlives this background page. `confirmed` is false from the
/// moment the browser says the tab is loading something until a probe has read
/// the new document's identity: an unconfirmed tab has no usable document, and
/// `nonce`/`time_origin` are then only what the last one had.
const enabled = new Map();
const observerEpochs = new Map();

/// tab_id -> {root, origins:Set<string>, patterns:Set<string>, since_ms}. A tab
/// whose operator opted in, with the page action, to following the tabs it
/// opens. `origins` are exact scheme/host/port strings approved for *this* tree;
/// nothing else is ever attached without a fresh click on the page action of the
/// tab that is waiting. The whole record dies when sharing stops.
const sharing = new Map();

/// tab_id -> {tab_id, root, opener, url, origin, pattern, title, refused_at_ms,
/// needs_permission}. A descendant of a sharing root whose origin the operator
/// has not approved for this flow. It is not enabled, not read, not probed and
/// not injected: it is a title and an id, and the page action on it is the
/// prompt. See `considerDerived`.
const awaiting = new Map();

// Per-tab chains for deciding what a tab that is not enabled means for a sharing
// tree. A new tab produces `onCreated` and several `onUpdated` events, and two
// decisions about the same tab must not interleave their probes.
const derivedChains = new Map();

/// Tabs the browser says were opened from another tab. They are the only tabs a
/// navigation event can turn into a descendant; keeping this small set is what
/// lets `onUpdated` avoid a `tabs.get` for every unrelated tab in the browser.
const derivedCandidates = new Set();
/// Monotonic; every enablement, every re-identification of a tab's document and
/// every step into "loading, not identified yet" takes the next value. A request
/// that names an older one is refused, which is how a same-origin navigation
/// invalidates everything issued before it — refs included, because a ref is
/// only meaningful in the document that handed it out.
let generation = 0;

// Bumped by every click and by everything that ends one. A confirmation still
// awaiting an answer belongs to a consent that may since have been replaced or
// withdrawn, and it must not enable anything when it comes back: see the click
// listener. One counter covers all of it, because "this consent is no longer the
// newest one" and "something has since been withdrawn" have the same answer.
let consentSeq = 0;

// The click whose probes are in flight, if any: {tab_id, seq}. The revocation
// listeners have to know about it, because a tab whose *click* is still being
// confirmed is not yet enabled — and a navigation while a probe is out would
// otherwise let both probes run in the replacement document and enable that.
let pendingClick = null;

// Per-tab refresh chains. A navigation produces several `onUpdated` events and
// they must not interleave their probes: each refresh reads the tab and the
// document, decides, and records, in that order, one tab at a time.
const refreshChains = new Map();

/// Withdraw the click being confirmed, if it is on `tabId` (or on any tab when
/// `tabId` is null). Returns whether anything was withdrawn.
function cancelPendingClick(tabId, reason) {
    if (!pendingClick) return false;
    if (tabId !== null && pendingClick.tab_id !== tabId) return false;
    consentSeq += 1;
    log("withdrawing the click on tab", pendingClick.tab_id, "because", reason);
    pendingClick = null;
    return true;
}

/// Let go of the record of a click, when its own confirmation concludes.
function concludePendingClick(seq) {
    if (pendingClick && pendingClick.seq === seq) pendingClick = null;
}

function log(...args) {
    console.debug("librewolf bridge:", ...args);
}

function isHttp(url) {
    return /^https?:\/\//.test(String(url || ""));
}

function originOf(url) {
    try {
        return new URL(url).origin;
    } catch (e) {
        return null;
    }
}

/// The narrowest match pattern the origin of `url` needs. Firefox match patterns
/// cannot carry a port (bug 1362809), so a pattern names a host and covers every
/// port on it; the per-tab boundary is this file's own record, and the site
/// permission is only the floor `executeScript` needs.
function patternOf(url) {
    try {
        const u = new URL(url);
        if (u.protocol !== "http:" && u.protocol !== "https:") return null;
        return u.protocol + "//" + u.hostname + "/*";
    } catch (e) {
        return null;
    }
}

/// The target of `op: "open"`: an absolute http(s) url, normalised, with the
/// exact origin and the match pattern the site permission needs.
function openTarget(url) {
    if (typeof url !== "string" || url.trim().length === 0) {
        return { error: "open needs a url: an absolute http(s) address to open in a new tab" };
    }
    let parsed;
    try {
        parsed = new URL(url.trim());
    } catch (e) {
        return { error: "open needs an absolute http(s) url; " + JSON.stringify(url) + " could not be parsed as one" };
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
        return { error: "open only opens http(s) addresses; " + JSON.stringify(url) + " is not one" };
    }
    const href = parsed.href;
    const origin = originOf(href);
    const pattern = patternOf(href);
    if (!origin || !pattern) {
        return { error: "the url " + JSON.stringify(url) + " could not be read as an origin" };
    }
    return { url: href, origin: origin, pattern: pattern };
}

// ---- the native port -------------------------------------------------------

function connect() {
    if (port) return port;
    try {
        port = browser.runtime.connectNative(HOST_NAME);
    } catch (e) {
        log("connectNative failed:", e && e.message);
        port = null;
        scheduleReconnect();
        return null;
    }
    port.onMessage.addListener(onCommand);
    port.onDisconnect.addListener(() => {
        const err = browser.runtime.lastError;
        log("the native host is gone", err && err.message);
        port = null;
        // Without the host there is nowhere for a read to go, so every
        // enablement is over as far as the assistant is concerned, whatever the
        // browser still thinks it granted. The site permissions are released
        // with them: nothing here is worth holding open for a host that is not
        // there.
        const was = list();
        const trees = Array.from(sharing.values());
        const waiting = Array.from(awaiting.keys());
        sharing.clear();
        awaiting.clear();
        derivedChains.clear();
        derivedCandidates.clear();
        enabled.clear();
        cancelPendingClick(null, "the native host is gone");
        for (const entry of was) { stopObserver(entry); releaseOrigin(entry.pattern); hideAction(entry.tab_id); }
        for (const tree of trees) for (const pattern of tree.patterns) releaseOrigin(pattern);
        for (const tabId of waiting) hideAction(tabId);
        scheduleReconnect();
    });
    // The host serves one add-on and checks this id as well as the one the
    // browser put on its command line.
    send({ v: PROTOCOL_V, type: "hello", addon: ADDON_ID, ext_version: EXT_VERSION });
    // The host treats our silence as the browser's death — end of stream is not a
    // reliable signal, and this is: this page and the browser go together. Thirty
    // seconds of quiet ends the host, so say something well inside that.
    if (heartbeat === null) heartbeat = setInterval(() => send({ v: PROTOCOL_V, type: "heartbeat" }), 5000);
    return port;
}

function scheduleReconnect() {
    const wait = reconnectDelayMs;
    reconnectDelayMs = Math.min(reconnectDelayMs * 2, 60000);
    setTimeout(connect, wait);
}

function send(msg) {
    if (!port) return false;
    try {
        port.postMessage(msg);
        reconnectDelayMs = 2000;
        return true;
    } catch (e) {
        log("post failed:", e && e.message);
        port = null;
        scheduleReconnect();
        return false;
    }
}

function list() {
    return Array.from(enabled.values());
}

/// Push the whole enablement map, so the host never has to patch a record from a
/// diff. `revoked` says why the last change happened, when one just did.
function announce(revoked) {
    send({ v: PROTOCOL_V, type: "state", tabs: list(), revoked: revoked || null });
}

/// A click that enabled nothing, with the reason. It is not a revocation —
/// nothing was enabled — but the host's "why is nothing there" answer is exactly
/// where this belongs.
function refuse(tabId, reason, url) {
    log("refusing tab", tabId, ":", reason);
    announce({ tab_id: tabId, reason: reason, url: url || null });
}

async function holdsOrigin(pattern) {
    try {
        return await browser.permissions.contains({ origins: [pattern] });
    } catch (e) {
        return false;
    }
}

/// Let go of a site permission once no enabled tab needs it any more. Best
/// effort: a failure here leaves a permission the operator granted, which the
/// next click on that host reuses without a prompt.
function releaseOrigin(pattern) {
    if (!pattern) return;
    for (const entry of enabled.values()) if (entry.pattern === pattern) return;
    // A sharing tree holds the site permission for every origin it has approved,
    // so a descendant opened later on that origin attaches without asking again.
    // Stopping the tree drops the approval and this releases the permission.
    for (const tree of sharing.values()) if (tree.patterns.has(pattern)) return;
    try {
        Promise.resolve(browser.permissions.remove({ origins: [pattern] })).catch((e) =>
            log("could not release", pattern, ":", e && e.message),
        );
    } catch (e) {
        log("could not release", pattern, ":", e && e.message);
    }
}

// ---- the page action: sharing, and the prompt for an unapproved origin -----

/// Best-effort page action calls. A browser without the API (the test stubs, an
/// older engine) makes these no-ops rather than load-time failures; the sharing
/// record itself does not depend on the icon being drawn.
function pageAction(method, args) {
    try {
        const api = browser.pageAction;
        if (!api || typeof api[method] !== "function") return;
        Promise.resolve(api[method](args)).catch((e) =>
            log("page action", method, "failed:", e && e.message),
        );
    } catch (e) {
        log("page action", method, "failed:", e && e.message);
    }
}

function hideAction(tabId) {
    pageAction("hide", tabId);
}

/// The page action on an enabled tab that is not sharing: click to opt in.
function showOptIn(tabId) {
    pageAction("show", tabId);
    pageAction("setTitle", {
        tabId: tabId,
        title: "eidolon: share the tabs this tab opens (click to opt in)",
    });
}

/// The page action on a sharing root: click to stop and revoke the tree.
function showStop(tabId) {
    pageAction("show", tabId);
    pageAction("setTitle", {
        tabId: tabId,
        title: "eidolon: following the tabs this tab opens; click to stop and revoke them",
    });
}

/// The page action on a waiting descendant. Clicking it is the user gesture that
/// lets Firefox ask for exactly this origin's site permission. The title names
/// the origin and the shared tab, so a distinct subdomain cannot be mistaken for
/// one already approved.
function showApprove(pending) {
    const title = pending.retry
        ? "eidolon: " +
          pending.origin +
          " could not be confirmed for shared tab " +
          pending.root +
          " — click to try again"
        : "eidolon: " +
          pending.origin +
          " is not approved for shared tab " +
          pending.root +
          " — " +
          (pending.refused_at_ms
              ? "the ask was declined; click to ask again"
              : pending.needs_permission
                ? "Firefox no longer holds this site's permission; click to ask again"
                : "click to approve this site for the shared tab");
    pageAction("show", pending.tab_id);
    pageAction("setTitle", { tabId: pending.tab_id, title: title });
}

// ---- what a tab that is not enabled means for a sharing tree ---------------

/// Whether `entry` is attached to the tree rooted at `rootId`. The root is a
/// member of its own tree; a descendant carries the root id.
function inTree(entry, rootId) {
    if (!entry) return false;
    if (entry.tab_id === rootId) return entry.share_root === true;
    return entry.shared_root === rootId;
}

/// Whether `entry` was attached under `ancestorId` (the opener chain, bounded
/// against a malformed record).
function isUnder(entry, ancestorId) {
    let cur = entry.shared_from;
    for (let guard = 0; cur !== null && cur !== undefined && guard < 256; guard += 1) {
        if (cur === ancestorId) return true;
        const parent = enabled.get(cur);
        if (!parent) return false;
        cur = parent.shared_from;
    }
    return false;
}

function dropAwaiting(tabId) {
    if (!awaiting.has(tabId)) return false;
    awaiting.delete(tabId);
    hideAction(tabId);
    return true;
}

/// Start following the tabs `rootId` opens. This runs *only* from a click on the
/// page action (a user gesture) on a tab the toolbar click enabled, and it
/// approves the shared tab's own exact origin for its children — the site the
/// person is looking at and just clicked. Every other origin is a prompt.
function startSharing(rootId, entry) {
    if (sharing.has(rootId)) return false;
    if (!entry || entry.share_root === true || entry.shared_root != null) return false;
    const tree = {
        root: rootId,
        origins: new Set([entry.origin]),
        patterns: new Set([entry.pattern]),
        since_ms: Date.now(),
    };
    sharing.set(rootId, tree);
    entry.share_root = true;
    showStop(rootId);
    log("tab", rootId, "now shares the tabs it opens; approved origins:", entry.origin);
    announce(null);
    // A page may already have opened children before the person opted in. They
    // are descendants by the browser's own opener record, and each is attached
    // only if its exact origin is approved; the rest become prompts.
    scanDerived(tree);
    return true;
}

/// Stop sharing a tree: its approvals are forgotten, every descendant is
/// revoked, every waiting tab stops waiting, and the site permissions the tree
/// held are released unless an enabled tab still needs one.
function stopSharing(rootId, reason) {
    const tree = sharing.get(rootId);
    if (!tree) return false;
    sharing.delete(rootId);
    const attached = list().filter((e) => e.shared_root === rootId);
    for (const e of attached) {
        revoke(e.tab_id, "the shared tab it was opened from stopped sharing (" + reason + ")", e.url);
    }
    for (const [tabId, p] of Array.from(awaiting.entries())) {
        if (p.root === rootId) {
            awaiting.delete(tabId);
            hideAction(tabId);
        }
    }
    const rootEntry = enabled.get(rootId);
    if (rootEntry) {
        rootEntry.share_root = false;
        showOptIn(rootId);
    }
    for (const pattern of tree.patterns) releaseOrigin(pattern);
    log("tab", rootId, "stopped sharing:", reason);
    announce(null);
    return true;
}

/// Revoke every attached descendant of `tabId`, and every wait that hung off it.
function revokeDescendants(tabId, rootId, reason) {
    for (const e of list()) {
        if (e.shared_root === rootId && e.tab_id !== tabId && isUnder(e, tabId)) {
            revoke(e.tab_id, reason, e.url);
        }
    }
    for (const [id, p] of Array.from(awaiting.entries())) {
        if (p.root === rootId && (p.opener === tabId || isUnder({ shared_from: p.opener }, tabId))) {
            awaiting.delete(id);
            hideAction(id);
        }
    }
}

/// Decide what a tab that is not enabled means for a sharing tree: a descendant
/// whose exact origin is approved is attached, a descendant on any other origin
/// becomes a prompt, and anything else is left alone. It never reads or injects
/// into a tab that is not already approved and about to be attached.
async function considerDerived(tabId) {
    if (enabled.has(tabId)) {
        derivedCandidates.delete(tabId);
        dropAwaiting(tabId);
        return;
    }
    let tab;
    try {
        tab = await browser.tabs.get(tabId);
    } catch (e) {
        derivedCandidates.delete(tabId);
        dropAwaiting(tabId);
        return;
    }
    if (!tab || typeof tab.id !== "number") return;
    const openerId = typeof tab.openerTabId === "number" ? tab.openerTabId : null;
    const opener = openerId === null ? null : enabled.get(openerId);
    if (!opener || (opener.share_root !== true && opener.shared_root == null)) {
        // No opener, or an opener that is not part of a sharing tree: provenance
        // alone never makes a tab a descendant of a shared one.
        derivedCandidates.delete(tabId);
        dropAwaiting(tabId);
        return;
    }
    const rootId = opener.share_root === true ? opener.tab_id : opener.shared_root;
    const tree = sharing.get(rootId);
    if (!tree) {
        derivedCandidates.delete(tabId);
        dropAwaiting(tabId);
        return;
    }
    const url = typeof tab.url === "string" ? tab.url : "";
    if (!isHttp(url)) {
        // about:blank, a popup that has not navigated yet, a privileged page:
        // there is no origin to approve. It is reconsidered when a URL arrives.
        dropAwaiting(tabId);
        return;
    }
    const origin = originOf(url);
    const pattern = patternOf(url);
    if (!origin || !pattern) {
        derivedCandidates.delete(tabId);
        dropAwaiting(tabId);
        return;
    }
    if (tree.origins.has(origin) && (await holdsOrigin(pattern))) {
        const attached = await attachDerived(tabId, tree, opener, url, origin, pattern);
        if (attached) {
            derivedCandidates.delete(tabId);
            return;
        }
        // The document moved, or the opener left the tree, while this was being
        // decided. The approval is not a reason to attach a document nobody
        // confirmed: offer a retry on the page action, or let the event for a new
        // address decide.
        let now = null;
        try {
            now = await browser.tabs.get(tabId);
        } catch (e) {
            derivedCandidates.delete(tabId);
            dropAwaiting(tabId);
            return;
        }
        if (!now || !isHttp(now.url) || originOf(now.url) !== origin) {
            scheduleDerived(tabId, "its address changed while it was being attached");
            return;
        }
        const had = awaiting.get(tabId);
        if (had && had.root === rootId && had.origin === origin) return;
        const retry = {
            tab_id: tabId,
            root: rootId,
            opener: opener.tab_id,
            url: url,
            origin: origin,
            pattern: pattern,
            title: tab.title || "",
            refused_at_ms: null,
            needs_permission: false,
            retry: true,
        };
        awaiting.set(tabId, retry);
        showApprove(retry);
        announce(null);
        return;
    }
    const had = awaiting.get(tabId);
    if (
        had &&
        had.root === rootId &&
        had.origin === origin &&
        had.opener === opener.tab_id &&
        had.url === url
    ) {
        return;
    }
    const pending = {
        tab_id: tabId,
        root: rootId,
        opener: opener.tab_id,
        url: url,
        origin: origin,
        pattern: pattern,
        title: tab.title || "",
        refused_at_ms: null,
        needs_permission: tree.origins.has(origin) && !(await holdsOrigin(pattern)),
        retry: false,
    };
    awaiting.set(tabId, pending);
    showApprove(pending);
    log("tab", tabId, "is a descendant of shared tab", rootId, "but", origin, "is not approved; it waits");
    announce(null);
}

function scheduleDerived(tabId, why) {
    const prev = derivedChains.get(tabId) || Promise.resolve();
    const next = prev
        .then(() => considerDerived(tabId, why))
        .catch((e) => log("deciding tab", tabId, "failed:", e && e.message));
    derivedChains.set(tabId, next);
    next.then(() => {
        if (derivedChains.get(tabId) === next) derivedChains.delete(tabId);
    });
}

/// Look at every tab that a member of this tree opened and decide about it.
function scanDerived(tree) {
    let tabs;
    try {
        tabs = browser.tabs.query({});
    } catch (e) {
        return;
    }
    Promise.resolve(tabs)
        .then((all) => {
            if (sharing.get(tree.root) !== tree) return;
            for (const t of all || []) {
                if (!t || typeof t.id !== "number" || enabled.has(t.id)) continue;
                const openerId = typeof t.openerTabId === "number" ? t.openerTabId : null;
                if (openerId !== null && inTree(enabled.get(openerId), tree.root)) {
                    scheduleDerived(t.id, "it is a descendant of shared tab " + tree.root);
                }
            }
        })
        .catch((e) => log("listing descendants failed:", e && e.message));
}

/// Attach one descendant: two reads of the same document identity, and only
/// while the opener it names is still attached to the same tree. The entry is an
/// ordinary enablement from here on — its own document, its own exact origin,
/// the same navigation and revocation rules as a clicked tab.
async function attachDerived(tabId, tree, opener, url, origin, pattern) {
    if (sharing.get(tree.root) !== tree) return false;
    const existing = enabled.get(tabId);
    if (existing) return existing.shared_root === tree.root;
    if (!opener || enabled.get(opener.tab_id) !== opener || !inTree(opener, tree.root)) return false;
    let tab;
    try {
        tab = await browser.tabs.get(tabId);
    } catch (e) {
        return false;
    }
    if (!tab || tab.openerTabId !== opener.tab_id) return false;
    if (!isHttp(tab.url) || originOf(tab.url) !== origin) return false;
    if (!(await holdsOrigin(pattern))) return false;
    const first = await probe(tabId);
    if (!first || typeof first.href !== "string" || originOf(first.href) !== origin) return false;
    const again = await probe(tabId);
    if (
        !again ||
        again.href !== first.href ||
        again.nonce !== first.nonce ||
        again.time_origin !== first.time_origin ||
        originOf(again.href) !== origin
    ) {
        return false;
    }
    if (sharing.get(tree.root) !== tree || enabled.has(tabId) || enabled.get(opener.tab_id) !== opener) {
        return false;
    }
    generation += 1;
    enabled.set(tabId, {
        tab_id: tabId,
        url: again.href || url,
        title: tab.title || "",
        origin: origin,
        pattern: pattern,
        generation: generation,
        nonce: again.nonce,
        time_origin: again.time_origin,
        confirmed: true,
        enabled_at_ms: Date.now(),
        opener_tab_id: opener.tab_id,
        share_root: false,
        shared_from: opener.tab_id,
        shared_root: tree.root,
    });
    awaiting.delete(tabId);
    hideAction(tabId);
    log("attached tab", tabId, "to shared tab", tree.root, "through", opener.tab_id, "on approved", origin);
    announce(null);
    // This tab may already have opened children of its own before it was attached.
    scanDerived(tree);
    return true;
}

/// The page action was clicked on a waiting tab. `permissions.request` is called
/// *synchronously* here, while the click is still the user's gesture: MDN's "User
/// actions" lists a page action click as one, and says a handler that awaits a
/// promise first loses that status. A site prompt that appears later is not the
/// person's act. The origin asked for is exactly the one the page action named —
/// a subdomain gets its own prompt.
function approveWaiting(tabId, pending) {
    const tree = sharing.get(pending.root);
    if (!tree) {
        dropAwaiting(tabId);
        return;
    }
    if (pending.tab_id !== tabId || awaiting.get(tabId) !== pending) {
        return;
    }
    let asked;
    try {
        asked = browser.permissions.request({ origins: [pending.pattern] });
    } catch (e) {
        log("the approval ask failed:", e && e.message);
        asked = Promise.resolve(false);
    }
    Promise.resolve(asked)
        .then((granted) => finishApproval(tabId, pending, granted))
        .catch((e) => log("the approval ask failed:", e && e.message));
}

async function finishApproval(tabId, pending, granted) {
    const tree = sharing.get(pending.root);
    if (!tree) {
        // Sharing stopped while the prompt was up. The permission was asked for
        // by this click but nothing is waiting for it now.
        if (granted) releaseOrigin(pending.pattern);
        return;
    }
    if (!granted) {
        if (awaiting.get(tabId) === pending) {
            pending.refused_at_ms = Date.now();
            showApprove(pending);
            announce(null);
        }
        return;
    }
    // The person approved an origin, not whatever the tab happens to be showing
    // by the time the prompt closes.
    let tab = null;
    try {
        tab = await browser.tabs.get(tabId);
    } catch (e) {
        dropAwaiting(tabId);
        return;
    }
    if (!tab || !isHttp(tab.url) || originOf(tab.url) !== pending.origin) {
        // The tab moved while the prompt was up. The grant is for the origin the
        // click named; whether it is still needed is decided against the tab's
        // current address on its next event.
        scheduleDerived(tabId, "its address changed while an approval was being granted");
        return;
    }
    if (awaiting.get(tabId) !== pending || sharing.get(pending.root) !== tree) return;
    tree.origins.add(pending.origin);
    tree.patterns.add(pending.pattern);
    awaiting.delete(tabId);
    const opener = enabled.get(pending.opener);
    if (!opener || !inTree(opener, tree.root)) {
        dropAwaiting(tabId);
        return;
    }
    const attached = await attachDerived(tabId, tree, opener, pending.url, pending.origin, pending.pattern);
    if (!attached && awaiting.get(tabId) !== pending) {
        // The approval stays with the tree; the tab is reconsidered and, if it is
        // still a descendant on this origin, it will attach on the next event or
        // be offered the prompt again.
        scheduleDerived(tabId, "it was approved but could not be attached in this pass");
    }
    // Other tabs of the same tree waiting on the same exact origin are covered by
    // this approval too. They were each clicked into waiting by this person's act;
    // the approval is of the origin, and it is exact.
    for (const [id, p] of Array.from(awaiting.entries())) {
        if (id !== tabId && p.root === tree.root && p.origin === pending.origin) {
            scheduleDerived(id, "its origin was just approved for this tree");
        }
    }
}

if (browser.pageAction && browser.pageAction.onClicked && browser.pageAction.onClicked.addListener) {
    browser.pageAction.onClicked.addListener((tab) => {
        if (!tab || typeof tab.id !== "number") return;
        const pending = awaiting.get(tab.id);
        if (pending) {
            approveWaiting(tab.id, pending);
            return;
        }
        const entry = enabled.get(tab.id);
        if (!entry) return;
        if (sharing.has(tab.id)) {
            stopSharing(tab.id, "the page action was clicked again on the shared tab");
            return;
        }
        if (entry.shared_root != null) return; // an attached descendant has no control here
        startSharing(tab.id, entry);
    });
}


browser.browserAction.onClicked.addListener(async (tab) => {
    if (!tab || typeof tab.id !== "number") return;
    const id = tab.id;
    const url = tab.url || "";

    const already = enabled.get(id);
    if (already) {
        // A second click on an enabled tab is a revocation, and it is the whole
        // of the toggle: the person's newest act on that tab is the one that
        // counts.
        revoke(id, "the toolbar button was clicked again on this tab", url);
        return;
    }

    if (!isHttp(url)) {
        refuse(id, "this is not an http(s) page, and the bridge reads http(s) pages only", url);
        return;
    }
    const pattern = patternOf(url);
    const origin = originOf(url);
    if (!pattern || !origin) {
        refuse(id, "this page's address could not be read as an origin", url);
        return;
    }

    // The permission ask comes first, while the click is still the operator's
    // gesture — `permissions.request` refuses a call that no gesture is behind.
    // The record of the click is in place first so that a click on another tab,
    // or on this one again, or the tab closing, all land as a withdrawal.
    const mine = ++consentSeq;
    pendingClick = { tab_id: id, seq: mine };
    let granted = false;
    try {
        granted = await browser.permissions.request({ origins: [pattern] });
    } catch (e) {
        log("the permission ask failed:", e && e.message);
        granted = false;
    }
    if (mine !== consentSeq) {
        concludePendingClick(mine);
        log("a later click or a revocation superseded this one; nothing enabled");
        return;
    }
    if (!granted) {
        concludePendingClick(mine);
        refuse(
            id,
            "the site permission for " + pattern + " was not granted, so nothing was enabled",
            url,
        );
        return;
    }

    const first = await probe(id);
    if (mine !== consentSeq) {
        concludePendingClick(mine);
        log("a later click or a revocation superseded this one; nothing enabled");
        return;
    }
    if (!first) {
        concludePendingClick(mine);
        refuse(id, "this page could not be read (a restricted or privileged page?)", url);
        return;
    }

    // Confirming the document. The probe's answer describes the document it ran
    // in, and an await is a window in which the tab can navigate — a same-URL
    // reload included — so the enablement may not be built on it unverified.
    // Two reads of the same identity with no await between the second and the
    // assignment is what this permission set can honestly offer; every path that
    // reads or acts checks the document again.
    const again = await probe(id);
    if (mine !== consentSeq) {
        concludePendingClick(mine);
        log("a later click or a revocation superseded this one; nothing enabled");
        return;
    }
    if (
        !again ||
        again.href !== first.href ||
        again.time_origin !== first.time_origin ||
        again.nonce !== first.nonce
    ) {
        concludePendingClick(mine);
        refuse(id, "the document changed while the click was being confirmed", again && again.href);
        return;
    }
    if (originOf(again.href) !== origin) {
        // The permission was asked for the origin that was clicked; a document
        // that arrived anywhere else is one nothing was granted for.
        concludePendingClick(mine);
        refuse(
            id,
            "the tab navigated away from " + origin + " while the click was being confirmed",
            again.href,
        );
        return;
    }
    concludePendingClick(mine);

    generation += 1;
    enabled.set(id, {
        tab_id: id,
        url: again.href || url,
        title: tab.title || "",
        origin: origin,
        pattern: pattern,
        generation: generation,
        nonce: again.nonce,
        time_origin: again.time_origin,
        confirmed: true,
        enabled_at_ms: Date.now(),
        // Provenance from the browser, not a grant: a popup or a target=_blank tab knows
        // which tab opened it, and the host says so in the tab's record. Nothing here
        // enables the opener, or the opener's origin, and no permission is inherited.
        opener_tab_id: typeof tab.openerTabId === "number" && tab.openerTabId !== id ? tab.openerTabId : null,
        // False until a click on this tab's page action opts it into following the
        // tabs it opens. A descendant carries the root it was attached under.
        share_root: false,
        shared_from: null,
        shared_root: null,
    });
    log("enabled tab", id, "on", origin, "as generation", generation);
    // A tab that was waiting for an approval and is now enabled by its own
    // toolbar click is an independent enablement, not a member of the tree: the
    // wait is over and nothing about the tree attaches it.
    if (awaiting.has(id)) {
        awaiting.delete(id);
        announce(null);
    }
    // The page action is the second, equally explicit gesture: click it to share
    // the tabs this one opens, or (on a waiting descendant) to approve its site.
    showOptIn(id);
    connect();
    announce(null);
});

/// End one tab's enablement, with the reason. Nothing is announced when there
/// was nothing to end, so the host's record of the last revocation stays a fact
/// about something that happened.
function revoke(tabId, reason, url) {
    const was = enabled.get(tabId) || null;
    const hadClick = cancelPendingClick(tabId, reason);
    if (!was && !hadClick) return false;
    // A shared tree ends with any of its members. The root takes the whole tree;
    // a descendant takes its own subtree, because the opener chain that made
    // those tabs descendants passes through the tab that just ended.
    if (was && was.share_root === true) {
        stopSharing(tabId, reason);
    } else if (was && was.shared_root != null) {
        revokeDescendants(
            tabId,
            was.shared_root,
            "the shared tab it was opened from ended (" + reason + ")",
        );
    }
    if (was) { enabled.delete(tabId); stopObserver(was); hideAction(tabId); }
    const why = reason + (url && url !== (was && was.url) ? ": " + url : "");
    if (was) log("ending tab", tabId, ":", why);
    announce({ tab_id: tabId, reason: why, url: url || (was && was.url) || null });
    if (was) releaseOrigin(was.pattern);
    return true;
}

// ---- revocation, and what a navigation does --------------------------------

// A new document being fetched changes what the enabled tab is showing: a
// reload, a same-origin link, a cross-origin jump, a redirect, a form post. Two
// things happen here, and the order matters.
//
//   * A URL the browser *reports* as leaving the origin ends the enablement on
//     the spot — latched, one way. A redirect that goes out to another origin
//     and comes back is a document no click enabled, and nothing here treats the
//     return as a fresh consent. When a hop is not reported at all the browser
//     gives us nothing to latch on; what is left is the check on every request
//     and on the tab's own URL, and the README says so.
//   * A tab that begins loading has no usable document until a probe has read
//     the new one, so the identity it had is withdrawn *now* rather than when
//     the probe comes back. Every request issued against it is refused from here
//     on, and so is every ref it handed out.
browser.tabs.onUpdated.addListener((tabId, changeInfo) => {
    const entry = enabled.get(tabId);
    if (
        entry &&
        typeof changeInfo.url === "string" &&
        originOf(changeInfo.url) !== entry.origin
    ) {
        cancelPendingClick(tabId, "the tab left " + entry.origin);
        revoke(tabId, "the tab left " + entry.origin + " (the browser reported " + changeInfo.url + ")", changeInfo.url);
        return;
    }
    const starting = changeInfo.status === "loading" || typeof changeInfo.url === "string";
    if (starting) {
        // The tab's *click* may still be being confirmed, with nothing enabled yet.
        cancelPendingClick(tabId, "its document began loading");
        unconfirm(tabId, "it began loading another document");
    }
    // `complete` on its own is not a navigation — a subframe can finish — but it
    // is the moment a settled document can be identified, so it refreshes.
    if (starting || changeInfo.status === "complete") {
        if (enabled.has(tabId)) scheduleRefresh(tabId, "its document changed");
    }
    if (
        !enabled.has(tabId) &&
        (awaiting.has(tabId) || derivedCandidates.has(tabId)) &&
        (starting || changeInfo.status === "complete")
    ) {
        scheduleDerived(tabId, "its address changed");
    }
});

// A tab the browser says was opened from another tab is the only kind that can
// become a descendant of a shared tab. It is recorded here and decided in
// `considerDerived`: nothing is attached until its exact origin is approved for
// that tree, and a tab with no opener is never a descendant.
browser.tabs.onCreated.addListener((tab) => {
    if (!tab || typeof tab.id !== "number") return;
    if (typeof tab.openerTabId === "number") derivedCandidates.add(tab.id);
    scheduleDerived(tab.id, "a tab was created");
});

// The commit is the one navigation signal a page cannot race: it is dispatched when
// a document becomes the tab's document, before that document's own script can
// navigate away. `tabs.onUpdated` carries the same URL for a committed document,
// but it can arrive *after* a fast page has already left again — measured in
// tests/librewolf/throwaway.sh: a 0-second meta-refresh chain out to another origin
// and back was latched in some runs and not in others, and the only event that
// arrived in every run was this one. A foreign commit ends the enablement on the
// spot, before any read or action can reach the replacement.
if (browser.webNavigation && browser.webNavigation.onCommitted) {
    browser.webNavigation.onCommitted.addListener((details) => {
        if (!details || details.frameId !== 0) return; // a frame is not the tab
        latchCommit(details.tabId, details.url);
    });
}

/// End an enablement whose tab has committed a document outside the origin the
/// click enabled.
///
/// The event's URL is the **only** evidence about which document committed: it
/// describes a moment that has passed, and a `tabs.get` taken afterwards cannot
/// reconstruct it — by the time such a call answers, a page that went out and came
/// straight back is home again, and the commit that crossed would read as
/// same-origin. So a commit whose URL is absent, or is not an http(s) address this
/// bridge works with, **fails closed**: control ends rather than continuing on a
/// document whose origin could not be verified. The cost of that direction is
/// stated rather than hidden: on a platform that dispatched commits with no URL, a
/// same-origin navigation would end control too.
function latchCommit(tabId, url) {
    const entry = enabled.get(tabId);
    if (!entry) return;
    cancelPendingClick(tabId, "the tab committed a document");
    if (typeof url !== "string" || !isHttp(url)) {
        revoke(
            tabId,
            "the tab committed a document whose origin could not be verified (the browser supplied " +
                (typeof url === "string" ? JSON.stringify(url) : "no url for the commit") +
                "), so its enablement ended rather than continuing on a document that cannot be checked",
            typeof url === "string" ? url : null,
        );
        return;
    }
    if (originOf(url) !== entry.origin) {
        revoke(tabId, "the tab left " + entry.origin + " (it committed " + url + ")", url);
    }
}

browser.tabs.onRemoved.addListener((tabId) => {
    cancelPendingClick(tabId, "the tab was closed");
    derivedCandidates.delete(tabId);
    derivedChains.delete(tabId);
    if (awaiting.has(tabId)) {
        awaiting.delete(tabId);
        announce(null);
    }
    if (enabled.has(tabId)) revoke(tabId, "the tab was closed", null);
});

/// Withdraw the document a tab was holding, before anything knows what the tab
/// is loading. The enablement (and the site permission) stay; the document does
/// not. Idempotent: a tab already unconfirmed is left as it is.
function unconfirm(tabId, why) {
    const entry = enabled.get(tabId);
    if (!entry || entry.confirmed === false) return false;
    generation += 1;
    enabled.set(tabId, Object.assign({}, entry, { confirmed: false, generation: generation }));
    log("tab", tabId, "has no identified document until a probe reads it:", why);
    announce(null);
    return true;
}

function scheduleRefresh(tabId, why) {
    const prev = refreshChains.get(tabId) || Promise.resolve();
    const next = prev
        .then(() => refreshTab(tabId, why))
        .catch((e) => log("refreshing tab", tabId, "failed:", e && e.message));
    refreshChains.set(tabId, next);
    next.then(() => {
        if (refreshChains.get(tabId) === next) refreshChains.delete(tabId);
    });
}

/// Re-read an enabled tab after a navigation and keep the record true: end the
/// enablement if the tab left the origin, keep it and take the new document's
/// identity if it did not. The exact origin — port included, because the site
/// permission Firefox asks for cannot name a port and is therefore wider than
/// the boundary this keeps.
async function refreshTab(tabId, why) {
    const entry = enabled.get(tabId);
    if (!entry) return;
    let tab = null;
    try {
        tab = await browser.tabs.get(tabId);
    } catch (e) {
        revoke(tabId, "the tab is gone", null);
        return;
    }
    const url = tab && typeof tab.url === "string" ? tab.url : "";
    if (!isHttp(url) || originOf(url) !== entry.origin) {
        revoke(tabId, why + " and left " + entry.origin, url);
        return;
    }
    const id = await probe(tabId);
    if (enabled.get(tabId) !== entry) return; // superseded while the probe was out
    if (!id) {
        revoke(tabId, why + " and the new document could not be identified", url);
        return;
    }
    if (originOf(id.href) !== entry.origin) {
        revoke(tabId, why + " and left " + entry.origin, id.href);
        return;
    }
    if (id.nonce === entry.nonce && id.time_origin === entry.time_origin) {
        // The same document: nothing was loaded after all (a subframe finished,
        // a pushState moved the address). It is usable again, and the generation
        // does not have to move because nothing about the document changed.
        if (entry.confirmed !== false && id.href === entry.url) return;
        enabled.set(tabId, Object.assign({}, entry, { url: id.href, confirmed: true }));
        if (entry.confirmed === false) announce(null);
        return;
    }
    // A new document at the origin the click enabled: control continues, the
    // identity does not. The generation moves, so every request issued against
    // the old document — and every ref taken from it — is refused from here on.
    generation += 1;
    enabled.set(
        tabId,
        Object.assign({}, entry, {
            url: id.href,
            title: (tab && tab.title) || entry.title,
            generation: generation,
            nonce: id.nonce,
            time_origin: id.time_origin,
            confirmed: true,
        }),
    );
    log("tab", tabId, "is still enabled on", entry.origin, "as generation", generation);
    announce(null);
}

// ---- commands from the host ------------------------------------------------

async function onCommand(msg) {
    if (!msg || msg.type !== "command") return;
    const id = msg.id;
    if (msg.v !== PROTOCOL_V) {
        reply(id, null, false, null, "this extension speaks protocol v" + PROTOCOL_V + "; the host asked in v" + msg.v);
        return;
    }
    const op = msg.op;

    // The inventory names no tab and grants none: it is a listing, and it runs
    // with nothing enabled. `open` names no existing tab either: it creates one.
    if (op === "tabs") return runTabs(id);
    if (op === "open") return runOpen(id, msg.args || {});

    const tabId = typeof msg.tab_id === "number" ? msg.tab_id : null;
    const entry = tabId === null ? null : enabled.get(tabId);
    if (!entry) {
        reply(
            id,
            null,
            false,
            null,
            "tab " + tabId + " is not enabled — the extension's toolbar button on that tab is what enables an existing tab, and nothing here can do it for you (librewolf_open can open a new tab and share it automatically when that origin's site permission is already held)",
        );
        return;
    }

    if (op === "detach") return runDetach(id, msg, entry);

    if (entry.confirmed === false) {
        reply(
            id,
            entry,
            false,
            null,
            "tab " + tabId + " is loading a new document: the document this tab had is not available any more, and the new one is identified when it settles. Nothing was read or acted on",
        );
        return;
    }

    if (
        msg.generation !== entry.generation ||
        msg.nonce !== entry.nonce ||
        msg.time_origin !== entry.time_origin
    ) {
        reply(
            id,
            entry,
            false,
            null,
            "this request was issued for a different document than the one this tab has now; nothing from the old document is returned",
        );
        return;
    }

    // The origin is checked against the browser's own record of where the tab
    // is, before anything is injected: a cross-origin navigation must end the
    // enablement *before* an action, not after one.
    let tab = null;
    try {
        tab = await browser.tabs.get(tabId);
    } catch (e) {
        revoke(tabId, "the tab is gone", null);
        reply(id, null, false, null, "tab " + tabId + " is gone");
        return;
    }
    const now = tab && typeof tab.url === "string" ? tab.url : "";
    if (!isHttp(now) || originOf(now) !== entry.origin) {
        revoke(tabId, "the tab left " + entry.origin, now);
        reply(id, null, false, null, "the tab is no longer on " + entry.origin + "; its enablement ended before anything ran");
        return;
    }
    if (enabled.get(tabId) !== entry) {
        // Something ended or re-identified this tab while the tab lookup was out.
        reply(id, null, false, null, "this tab's enablement changed while the request was being prepared; nothing ran");
        return;
    }

    if (op === "watch") return runWatch(id, entry, msg.args || {});
    if (op === "watch_sample") return runWatchSample(id, entry, msg.args || {});
    if (op === "read") return runRead(id, entry, msg.args || {});
    if (op === "structure") return runStructure(id, entry, msg.args || {});
    if (op === "prepare_pointer") return runPreparePointer(id, entry, msg.args || {});
    if (op === "field_value") return runFieldValue(id, entry, msg.args || {});
    if (op === "click") return runClick(id, entry, msg.args || {});
    if (op === "type") return runType(id, entry, msg.args || {});
    if (op === "key") return runKey(id, entry, msg.args || {});
    if (op === "select") return runSelect(id, entry, msg.args || {});
    if (op === "set_checked") return runSetChecked(id, entry, msg.args || {});
    if (op === "submit") return runSubmit(id, entry, msg.args || {});
    if (op === "screenshot") return runScreenshot(id, entry, msg.args || {});
    if (op === "download") return runDownload(id, entry, msg.args || {});
    if (op === "scroll") return runScroll(id, entry, msg.args || {});
    if (op === "navigate") return runNavigate(id, entry, msg.args || {});
    if (op === "back") return runBack(id, entry);
    reply(id, entry, false, null, "unknown op " + op);
}

async function runTabs(id) {
    let tabs;
    try {
        tabs = await browser.tabs.query({});
    } catch (e) {
        reply(id, null, false, null, "the browser would not list its tabs: " + (e && e.message ? e.message : e));
        return;
    }
    const listed = (tabs || [])
        .filter((t) => t && typeof t.id === "number")
        .map((t) => {
            const from = typeof t.openerTabId === "number" ? t.openerTabId : null;
            const entry = enabled.get(t.id) || null;
            const waiting = awaiting.get(t.id) || null;
            return {
                tab_id: t.id,
                title: t.title || "",
                enabled: entry !== null,
                // Where this tab came from, when the browser knows: a popup or a link that
                // opened a new tab. It is reported and nothing else — it enables nothing and
                // inherits nothing.
                opened_from: from,
                opened_from_enabled: from !== null && enabled.has(from),
                // Sharing, when this tab is part of a tree the operator opted into:
                // `sharing` marks the shared tab itself, `shared_from` and
                // `shared_root` say how a descendant was attached. `awaiting_approval`
                // is a descendant that is *not* enabled: its origin has not been
                // approved for this flow, and the page action on that tab is the ask.
                sharing: entry ? entry.share_root === true : false,
                shared_from: entry && entry.shared_from !== undefined ? entry.shared_from : null,
                shared_root: entry && entry.shared_root !== undefined ? entry.shared_root : null,
                awaiting_approval: waiting
                    ? {
                          root: waiting.root,
                          origin: waiting.origin,
                          note: "not enabled and nothing read: " + waiting.origin + " is not approved for the sharing flow of tab " + waiting.root + ". Click the extension's page action on this tab to ask Firefox for exactly that site.",
                      }
                    : null,
            };
        });
    reply(id, null, true, {
        tabs: listed,
        note: "an inventory of this browser's tabs — title and id, whether each one is enabled, and (opened_from) the tab a popup or a target=_blank link came from — and nothing more: listing a tab enables nothing, reads nothing, and grants nothing. A tab a page opened is its own tab: the opener's click, and the site permission that click asked for, do not extend to it. To enable it on its own, click the extension's toolbar button on the popup itself, when that popup has a toolbar showing the button. A shared tab (sharing: true) is one whose operator clicked its page action to follow the tabs it opens: a descendant is attached only when its exact origin was approved for that tree, and a descendant whose origin is not approved is listed with awaiting_approval — still not enabled, not read, not injected. This query already covers every window, so a popup that is absent from this list is not hidden in another one: it may have no toolbar (a window.open features string such as toolbar=no), it may be a private-window tab this extension is not allowed to see, or it may not exist any more.",
    });
}

/// Wait (bounded) for a newly created tab to settle on an http(s) document.
/// Returns {gone, settled, tab}: `gone` when the tab vanished, `settled` when
/// it is complete on an http(s) address, and the last tab read otherwise.
async function waitForTabSettled(tabId, timeoutMs) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
        let tab = null;
        try {
            tab = await browser.tabs.get(tabId);
        } catch (e) {
            return { gone: true, settled: false, tab: null };
        }
        if (!tab) return { gone: true, settled: false, tab: null };
        const settled = (!tab.status || tab.status === "complete") && isHttp(tab.url);
        if (settled) return { gone: false, settled: true, tab: tab };
        if (Date.now() >= deadline) return { gone: false, settled: false, tab: tab };
        await new Promise((resolve) => setTimeout(resolve, 100));
    }
}

/// Open a *new* tab at an http(s) url and auto-share that tab when the site
/// permission for the origin it actually lands on is already held.
///
/// This is the one path that enables a tab with no toolbar click, and it can
/// only ever enable the tab it just created. `permissions.request()` needs a
/// user gesture and this command has none: when the origin's permission is not
/// already held (by another enabled tab, or by the operator granting the
/// all-sites permission) the tab is left open and unshared, and the answer says
/// so — the toolbar click on it is how a person enables it.
async function runOpen(id, args) {
    const target = openTarget(args && args.url);
    if (target.error) return reply(id, null, false, null, target.error);

    let created = null;
    try {
        created = await browser.tabs.create({ url: target.url, active: true });
    } catch (e) {
        return reply(
            id,
            null,
            false,
            null,
            "the browser would not open a tab: " + (e && e.message ? e.message : e),
        );
    }
    if (!created || typeof created.id !== "number") {
        return reply(id, null, false, null, "the browser opened no tab this bridge can name");
    }
    const tabId = created.id;

    const waited = await waitForTabSettled(tabId, 15000);
    if (waited.gone) {
        return reply(id, null, false, null, "the new tab closed before it could be shared");
    }
    const tab = waited.tab;
    const title = (tab && tab.title) || "";
    const landed = tab && typeof tab.url === "string" ? tab.url : "";
    if (!waited.settled) {
        return reply(id, null, true, {
            opened: true,
            shared: false,
            tab_id: tabId,
            url: landed,
            title: title,
            reason:
                "the new tab did not finish loading within 15 seconds, so it was left unshared; when it has loaded, click the extension's toolbar button on it to enable it",
            untrusted: true,
        });
    }
    const origin = originOf(landed);
    const pattern = patternOf(landed);
    if (!isHttp(landed) || !origin || !pattern) {
        return reply(id, null, true, {
            opened: true,
            shared: false,
            tab_id: tabId,
            url: landed,
            title: title,
            reason:
                "the new tab landed on " +
                JSON.stringify(landed) +
                ", which is not an http(s) address the bridge can share; it is open and nothing was read or injected into it",
            untrusted: true,
        });
    }

    const already = enabled.get(tabId);
    if (already) {
        return reply(id, null, true, {
            opened: true,
            shared: true,
            tab_id: tabId,
            url: already.url,
            title: title || already.title || "",
            origin: already.origin,
            note: "this tab is already enabled",
            untrusted: true,
        });
    }

    // `permissions.request` needs a user gesture. This command has none, so the
    // permission has to be held already; asking here would be refused by the
    // browser, and a waiting prompt cannot be opened from a tool call.
    if (!(await holdsOrigin(pattern))) {
        return reply(id, null, true, {
            opened: true,
            shared: false,
            tab_id: tabId,
            url: landed,
            title: title,
            origin: origin,
            needs_permission: pattern,
            reason:
                "the site permission for " +
                pattern +
                " is not held, and the extension cannot ask for one without a person's click; the tab is open and unshared — click the extension's toolbar button on it to enable it",
            untrusted: true,
        });
    }

    // Two reads of the same document identity, exactly like the click path, and
    // no await between the second read and the record.
    const first = await probe(tabId);
    if (!first || typeof first.href !== "string" || originOf(first.href) !== origin) {
        return reply(id, null, true, {
            opened: true,
            shared: false,
            tab_id: tabId,
            url: landed,
            title: title,
            origin: origin,
            reason:
                "the opened tab's document could not be identified (a restricted or privileged page?), so it was left unshared; it is open and nothing was read or injected into it",
            untrusted: true,
        });
    }
    const again = await probe(tabId);
    if (
        !again ||
        again.href !== first.href ||
        again.time_origin !== first.time_origin ||
        again.nonce !== first.nonce ||
        originOf(again.href) !== origin
    ) {
        return reply(id, null, true, {
            opened: true,
            shared: false,
            tab_id: tabId,
            url: first.href || landed,
            title: title,
            origin: origin,
            reason:
                "the new tab's document changed while it was being shared, so it was left unshared; click the extension's toolbar button on it to enable it",
            untrusted: true,
        });
    }

    generation += 1;
    enabled.set(tabId, {
        tab_id: tabId,
        url: again.href || landed,
        title: title,
        origin: origin,
        pattern: pattern,
        generation: generation,
        nonce: again.nonce,
        time_origin: again.time_origin,
        confirmed: true,
        enabled_at_ms: Date.now(),
        opener_tab_id:
            typeof created.openerTabId === "number" && created.openerTabId !== tabId
                ? created.openerTabId
                : null,
        share_root: false,
        shared_from: null,
        shared_root: null,
    });
    if (awaiting.has(tabId)) awaiting.delete(tabId);
    showOptIn(tabId);
    log("enabled tab", tabId, "on", origin, "as generation", generation, "(opened by librewolf_open)");
    announce(null);
    reply(id, null, true, {
        opened: true,
        shared: true,
        tab_id: tabId,
        url: again.href || landed,
        title: title,
        origin: origin,
        pattern: pattern,
        note: "the new tab was opened and shared automatically; it is an ordinary enablement from here on, with the same navigation rules and the same toolbar-button detach as any other enabled tab",
        untrusted: true,
    });
}

function runDetach(id, msg, entry) {
    if (
        msg.generation !== entry.generation ||
        msg.nonce !== entry.nonce ||
        msg.time_origin !== entry.time_origin
    ) {
        // A detach aimed at a document this tab no longer has. Honouring it would
        // end a *newer* document's enablement, and that enablement is a later and
        // separate state: the command is refused, and nothing is ended.
        reply(
            id,
            entry,
            false,
            null,
            "that detach was issued for a document this tab no longer has; nothing was disabled",
        );
        return;
    }
    const was = entry.url;
    const tabId = entry.tab_id;
    revoke(tabId, "the assistant disabled the tab", was);
    reply(id, entry, true, { detached: true, tab_id: tabId, was: was });
}

async function runRead(id, entry, args) {
    const max = clampInt(args.max, DEFAULT_MAX_CHARS, MAX_CHARS);
    const got = await inject(entry, readCode(max), "read");
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (typeof got.page.text !== "string") {
        return reply(id, entry, false, null, "the page yielded nothing readable");
    }
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        url: got.page.href,
        title: got.page.title,
        text: got.page.text,
        truncated: !!got.page.truncated,
    });
}

async function runStructure(id, entry, args) {
    const maxNodes = clampInt(args.max_nodes, DEFAULT_MAX_NODES, MAX_NODES);
    const got = await inject(entry, structureCode(maxNodes), "structure");
    if (!got.ok) return reply(id, entry, false, null, got.error);
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        url: got.page.href,
        title: got.page.title,
        nodes: got.page.nodes || [],
        viewport: got.page.viewport || null,
        truncated: !!got.page.truncated,
    });
}

/// The value of one form control, or the reason it is redacted. The only verb that
/// returns a value; `structure` and every receipt carry none.
async function runFieldValue(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "field_value needs " + REF_HINT);
    }
    const got = await inject(entry, fieldValueCode(entry, ref), "field_value");
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    const out = {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        url: got.page.href,
        untrusted: true,
    };
    if (typeof got.page.redacted === "string") {
        // No value, no length, no digest: the redaction is the whole answer.
        out.redacted = got.page.redacted;
    } else if (Array.isArray(got.page.values)) {
        // A values array that is not all strings is refused rather than partly returned.
        if (!got.page.values.every((v) => typeof v === "string")) {
            return reply(
                id,
                entry,
                false,
                null,
                "the page yielded a values array that is not all strings; nothing is returned rather than a partial selection",
            );
        }
        out.values = got.page.values;
        out.multiple = true;
        out.truncated = got.page.truncated === true;
    } else if (typeof got.page.value === "string") {
        out.value = got.page.value;
        out.truncated = got.page.truncated === true;
    } else {
        // An answer that is neither a redaction nor a value is not "the field is empty":
        // missing data must not be read as a verified empty field.
        return reply(
            id,
            entry,
            false,
            null,
            "the page yielded no value for this control; nothing is returned rather than an empty field",
        );
    }
    if (got.page.selection && typeof got.page.selection === "object") {
        // A bounded, named shape: offsets and flags only, never page text.
        const raw = got.page.selection;
        const clean = {};
        if (Number.isFinite(raw.start)) clean.start = raw.start;
        if (Number.isFinite(raw.end)) clean.end = raw.end;
        if (typeof raw.collapsed === "boolean") clean.collapsed = raw.collapsed;
        if (typeof raw.within === "boolean") clean.within = raw.within;
        if (typeof raw.direction === "string") clean.direction = raw.direction.slice(0, 16);
        if (typeof raw.basis === "string") clean.basis = raw.basis.slice(0, 32);
        out.selection = clean;
    }
    if (typeof got.page.focused === "boolean") out.focused = got.page.focused;
    reply(id, entry, true, out);
}

/// A ref as the outline minted it: `e<index>-<snapshot>`. The snapshot id is
/// what keeps an index from aliasing another element after a later snapshot, so a
/// bare `e12` — the shape this deliberately no longer accepts — is refused.
function refOf(ref) {
    const m = /^e(\d+)-([a-z0-9]{4,16})$/.exec(String(ref === undefined || ref === null ? "" : ref));
    if (!m) return null;
    const n = Number(m[1]);
    if (!Number.isFinite(n) || n < 1 || n > MAX_NODES) return null;
    return { index: n - 1, snapshot: m[2] };
}

const REF_HINT = "a ref like e12-ab12cd34 from librewolf_structure for this tab, taken against its current document";

async function runClick(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "click needs " + REF_HINT + "; " + JSON.stringify(String(args.ref)) + " is not one");
    }
    const got = await inject(entry, clickCode(entry, ref), "click", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    const out = {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        url: got.page.href,
        // What the bridge did and what it saw across the dispatch, in this document and
        // this task only. `changed` is an observation of the named facts below;
        // `unchanged` is "none of them differed yet", not "nothing happened"; and
        // `unavailable` means nothing could be delivered. No answer here is a claim
        // that the click succeeded — its response may arrive after this run.
        dispatched: got.page.dispatched === true,
        outcome: got.page.outcome,
        observed: got.page.observed || { window: "same_task" },
        untrusted: true,
    };
    if (typeof got.page.reason === "string") out.reason = got.page.reason;
    reply(id, entry, true, out);
}

async function runPreparePointer(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "prepare_pointer needs " + REF_HINT + "; " + JSON.stringify(String(args.ref)) + " is not one");
    }
    const got = await inject(entry, preparePointerCode(entry, ref), "prepare_pointer");
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    const out = {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        url: got.page.href,
        tag: got.page.tag,
        rect: got.page.rect || null,
        point: got.page.point || null,
        in_viewport: got.page.in_viewport === true,
        hit: got.page.hit || null,
        occluded: got.page.occluded === true,
        ready: got.page.ready === true,
        reason: got.page.reason || null,
        viewport: got.page.viewport || null,
        // The point is in the content viewport's CSS pixels, never claimed to be a
        // screen coordinate: the desktop session has to add the content origin.
        coordinate_space: "viewport_css_px",
        device_px: got.page.device_px || null,
        handoff: got.page.handoff || null,
        // Nothing was activated, focused, scrolled or changed by this call.
        dispatched: false,
        untrusted: true,
    };
    if (got.page.by) out.by = got.page.by;
    reply(id, entry, true, out);
}

async function runType(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "type needs " + REF_HINT);
    }
    if (typeof args.text !== "string") {
        return reply(id, entry, false, null, "type needs text to type");
    }
    if (args.text.length > TYPE_MAX_CHARS) {
        return reply(
            id,
            entry,
            false,
            null,
            "type was given " + args.text.length + " characters; this bridge sends at most " + TYPE_MAX_CHARS + " in one call",
        );
    }
    const got = await inject(entry, typeCode(entry, ref, args.text), "type", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    // The events are the page's own report of what fired during the command, bounded
    // to four and reduced to type/inputType/isTrusted. They are evidence about the
    // dispatch, not a claim that the page kept the text.
    const events = Array.isArray(got.page.events)
        ? got.page.events.slice(0, 4).map((e) => ({
            type: String((e && e.type) || ""),
            input_type: String((e && e.inputType) || ""),
            trusted: !!(e && e.trusted),
        }))
        : [];
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        typed: args.text.length,
        lines: Number.isFinite(got.page.lines) ? got.page.lines : args.text.split(/\r\n?|\n/).length,
        // Which path actually ran: a plain value set, the browser's editing command,
        // or a DOM insertion confined to the same host. They are not interchangeable.
        method: String(got.page.method || ""),
        // The immediate read-back, computed in the page and reduced to booleans: the
        // value never leaves it. For a rich editor `text_equal` compares line text
        // (CRLF folded, one trailing newline tolerated); for a field it is exact.
        comparison: String(got.page.comparison || ""),
        text_equal: got.page.text_equal === true,
        connected: got.page.connected === true,
        focused: got.page.focused === true,
        events: events,
        url: got.page.href,
        untrusted: true,
    });
}

/// A key or chord sent to a focused target. The ref is optional: without one the page's
/// own focused element is the target. With one, the element must already be focused
/// unless `focus_first` says to focus it here. Every event is synthetic, and the answer
/// never pretends otherwise; `text_changed` is the target's own text before/after the
/// dispatch, absent when the target exposes no text.
async function runKey(id, entry, args) {
    if (typeof args.key !== "string" || args.key.length === 0) {
        return reply(id, entry, false, null, "key needs a key name, such as Return, Escape, Tab, a, or period");
    }
    const mods = normalizeMods(args.mods);
    if (mods === null) {
        return reply(
            id,
            entry,
            false,
            null,
            "key mods must be an array of ctrl, shift, alt, meta (or cmd/super) and altgr; got " + JSON.stringify(args.mods),
        );
    }
    // An uppercase single letter means Shift+that letter, as it does in a key name.
    if (args.key.length === 1 && /[A-Z]/.test(args.key) && !mods.includes("shift")) {
        mods.push("shift");
    }
    const spec = keySpec(args.key, mods);
    if (spec === null) {
        return reply(
            id,
            entry,
            false,
            null,
            "key does not understand " + JSON.stringify(args.key) + "; use a single character, a punctuation name (period, comma, slash), or a named key (Return, Escape, Tab, Backspace, Delete, ArrowLeft, Home, End, PageUp, PageDown, Space, F1-F12)",
        );
    }
    let ref = null;
    if (args.ref !== undefined && args.ref !== null && args.ref !== "") {
        ref = refOf(args.ref);
        if (ref === null) {
            return reply(id, entry, false, null, "key's ref is not " + REF_HINT + "; " + JSON.stringify(String(args.ref)) + " is not one");
        }
    }
    const repeat = clampInt(args.repeat, 1, 20);
    replyWithKey(await inject(entry, keyCode(entry, ref, {
        key: spec.key,
        code: spec.code,
        keyCode: spec.keyCode,
        charCode: spec.charCode,
        keypress: spec.keypress,
        mods: mods,
        repeat: repeat,
        focus_first: args.focus_first === true,
    }), "key", true), id, entry, args, spec, mods, repeat);
}

function replyWithKey(got, id, entry, args, spec, mods, repeat) {
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    const page = got.page;
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        ref: args.ref === undefined || args.ref === null || args.ref === "" ? null : String(args.ref),
        key: spec.key,
        code: spec.code,
        mods: mods,
        repeat: repeat,
        dispatched: page.dispatched === true,
        // Said in every answer, not only in the documentation: these are constructed
        // KeyboardEvents. No trusted key event is delivered, and no separate modifier
        // keydown/keyup is sent.
        synthetic: true,
        event_trusted: false,
        keydown: page.keydown || 0,
        keypress: page.keypress || 0,
        keyup: page.keyup || 0,
        // A listener canceled the event. That is not the same as an editor acting on it.
        default_prevented: page.default_prevented === true,
        // The target's own text before/after the dispatch, when it has text to read.
        // null means there was nothing to compare, not that nothing changed.
        text_changed: typeof page.text_changed === "boolean" ? page.text_changed : null,
        effect: page.effect === "text_changed" ? "text_changed" : "not_observed",
        target: page.target || null,
        connected: page.connected === true,
        url: page.href,
        untrusted: true,
    });
}

/// Selection is its own act, not typing and not a click: the caller says which option it
/// means, exactly one way, and the answer reports the selection as labels and indexes.
async function runSelect(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "select needs " + REF_HINT);
    }
    const single = args.option !== undefined && args.option !== null;
    const many = Array.isArray(args.options);
    if (single === many) {
        return reply(
            id,
            entry,
            false,
            null,
            "select needs exactly one of option (for a single select) or options (for a select multiple)",
        );
    }
    const selectorOf = (o) => {
        if (!o || typeof o !== "object") return null;
        const keys = ["index", "value", "label"].filter((k) => o[k] !== undefined && o[k] !== null);
        if (keys.length !== 1) return null;
        const k = keys[0];
        if (k === "index" && !Number.isInteger(o.index)) return null;
        if (k !== "index" && typeof o[k] !== "string") return null;
        const s = {};
        s[k] = o[k];
        return s;
    };
    let selectors;
    if (single) {
        const s = selectorOf(args.option);
        if (s === null) {
            return reply(id, entry, false, null, "select's option names exactly one of index, value or label");
        }
        selectors = [s];
    } else {
        // An empty options is allowed: it is the desired set with nothing in it, which
        // clears the selection.
        selectors = [];
        for (const o of args.options) {
            const s = selectorOf(o);
            if (s === null) {
                return reply(id, entry, false, null, "every selector in select's options names exactly one of index, value or label");
            }
            selectors.push(s);
        }
    }
    const got = await inject(
        entry,
        selectCode(entry, ref, { selectors: selectors, many: many }),
        "select",
        true,
    );
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        selected: Array.isArray(got.page.selected) ? got.page.selected : [],
        changed: got.page.changed === true,
        reached: got.page.reached === true,
        url: got.page.href,
        untrusted: true,
    });
}

/// Desired state, not a toggle.
async function runSetChecked(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "set_checked needs " + REF_HINT);
    }
    if (typeof args.checked !== "boolean") {
        return reply(
            id,
            entry,
            false,
            null,
            "set_checked needs checked: true or false — the state you want, not a toggle",
        );
    }
    const got = await inject(entry, setCheckedCode(entry, ref, args.checked), "set_checked", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        kind: got.page.kind,
        checked: got.page.checked === true,
        reached: got.page.reached === true,
        changed: got.page.changed === true,
        url: got.page.href,
        untrusted: true,
    });
}

/// The form's own requestSubmit, not a click that hopes to find its submit control.
async function runSubmit(id, entry, args) {
    const ref = refOf(args.ref);
    if (ref === null) {
        return reply(id, entry, false, null, "submit needs " + REF_HINT);
    }
    const got = await inject(entry, submitCode(entry, ref), "submit", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    const out = {
        tab_id: entry.tab_id,
        ref: String(args.ref),
        url: got.page.href,
        // `changed` includes a submit event that was delivered and not cancelled — the
        // form's default action (a navigation or a request) is then the browser's next
        // move, which this answer does not wait for or claim to have seen. A validation
        // refusal is `unavailable`; a prevented default is `blocked`. The observed block
        // carries the submit and invalid event counts and the same named facts as click.
        dispatched: got.page.dispatched === true,
        outcome: got.page.outcome,
        observed: got.page.observed || { window: "same_task" },
        untrusted: true,
    };
    if (typeof got.page.reason === "string") out.reason = got.page.reason;
    reply(id, entry, true, out);
}

/// A picture of the tab, taken the narrow way. `captureVisibleTab` captures the ACTIVE tab
/// of a window, so this refuses unless the enabled tab is the one its window is showing —
/// fronting a tab would change what the operator sees, and that is not this plugin's act.
/// A privileged call has no `actionCode` around it, so the guards every acting op gets are
/// repeated here by hand: the enablement, the window, the visible tab and the document are
/// each re-checked immediately before the capture and again before its picture is returned,
/// with every `stale()` re-run synchronously AFTER the last await rather than before it.
///
/// What these guards still cannot do, and do not claim: bind the capture atomically to the
/// surface it reads. `captureVisibleTab` has no "the tab I checked" argument, so a tab that
/// switches away and back to the same window between two samples is indistinguishable from
/// one that never moved (a same-window ABA), and the guard can only say the tab was visible
/// on both samples. The window is pinned so a MOVE cannot slip through; a same-window switch
/// is a residual, and it is written down rather than papered over.
async function runScreenshot(id, entry, args) {
    const region = regionOf(args.region);
    if (region && region.error) {
        return reply(id, entry, false, null, region.error);
    }
    // A ref is the other way to name what to capture: the element's own rectangle, after
    // scrolling it into view. One area, named one way — a region and a ref together would
    // leave the caller unsure which one the bytes are of.
    let ref = null;
    if (args.ref !== undefined && args.ref !== null && args.ref !== "") {
        ref = refOf(args.ref);
        if (ref === null) {
            return reply(id, entry, false, null, "screenshot's ref must be " + REF_HINT);
        }
    }
    if (region && ref) {
        return reply(id, entry, false, null, "screenshot names one area: a ref or a region, not both; nothing was captured");
    }
    const stale = () => enabled.get(entry.tab_id) !== entry;
    const activeIn = async (windowId) => {
        try {
            const tabs = await browser.tabs.query({ active: true, windowId: windowId });
            return (tabs || [])[0] || null;
        } catch (e) {
            return null;
        }
    };
    const sameDocument = async () => {
        const id = await probe(entry.tab_id);
        return id && id.nonce === entry.nonce && id.time_origin === entry.time_origin;
    };

    let tab = null;
    try {
        tab = await browser.tabs.get(entry.tab_id);
    } catch (e) {
        tab = null;
    }
    if (!tab || typeof tab.windowId !== "number") {
        return reply(id, entry, false, null, "tab " + entry.tab_id + " or its window is gone");
    }
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while the request was being prepared; nothing was captured");
    }
    // The EXACT window the tab is in, not whatever window happens to be current: a tab
    // captured from another window's id would be the wrong tab entirely.
    const visible = await activeIn(tab.windowId);
    if (!visible || visible.id !== entry.tab_id) {
        return reply(
            id,
            entry,
            false,
            null,
            "tab " + entry.tab_id + " is not the tab its window is showing, and a tab can only be captured while it is the visible one; bring it to the front yourself, because this will not switch it",
        );
    }
    if (typeof browser.tabs.captureVisibleTab !== "function") {
        return reply(id, entry, false, null, "this browser has no captureVisibleTab, so nothing was captured");
    }
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed before the picture was taken; nothing was captured");
    }
    if (!(await sameDocument())) {
        return reply(id, entry, false, null, "the document changed before the picture was taken; nothing was captured");
    }
    // Synchronously after the last await, and immediately before the privileged call. A
    // revocation that landed while the probe was out cannot be seen by a check written
    // before that await: `stale() || await ...` would evaluate `stale()` first and then call
    // the API anyway.
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while its document was being checked; nothing was captured");
    }

    // With a ref, the target is brought into view first, in the document this request
    // names. The injection returns the rectangle that is actually visible (clipped to the
    // viewport), whether anything is drawn over it, and the viewport the capture will be
    // measured against. The scroll is an await like any other, so the checks below run
    // again after it and again after the capture.
    let target = null;
    if (ref) {
        const got = await inject(entry, targetRectCode(entry, ref, true), "screenshot", true);
        if (!got.ok) return reply(id, entry, false, null, got.error);
        if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
        target = got.page;
        if (stale()) {
            return reply(id, entry, false, null, "this tab's enablement changed while the target was being brought into view; nothing was captured");
        }
    }

    let data = null;
    try {
        data = await browser.tabs.captureVisibleTab(tab.windowId, { format: "png" });
    } catch (e) {
        return reply(
            id,
            entry,
            false,
            null,
            "the tab could not be captured (" + (e && e.message ? e.message : e) + "); in Firefox the activeTab grant is tied to the document that was in the tab when it was enabled, so a tab that has loaded a new document since needs a fresh click on the extension's button",
        );
    }

    // A region or a ref is honoured here, after the capture and before the re-checks below:
    // the crop is drawn by the browser's own canvas, and the viewport it is measured against
    // is the one the document reported for this request. Every check below is then re-run on
    // the cropped result, so a change during either await still fails closed.
    let image = data;
    let regionOut = null;
    let pixelScale = null;
    if (region || ref) {
        let area = region;
        let viewport = target ? target.viewport : null;
        if (region) {
            const vp = await inject(entry, viewportCode(), "screenshot");
            if (!vp.ok) return reply(id, entry, false, null, vp.error);
            if (vp.page.error) return reply(id, entry, false, null, String(vp.page.error));
            viewport = { width: vp.page.width, height: vp.page.height, dpr: vp.page.dpr };
        }
        const vw = Number(viewport.width);
        const vh = Number(viewport.height);
        if (!Number.isFinite(vw) || !Number.isFinite(vh) || area.x + area.w > vw || area.y + area.h > vh) {
            return reply(
                id,
                entry,
                false,
                null,
                (ref ? "the visible part of " + String(args.ref) : "region " + area.x + "," + area.y + " " + area.w + "x" + area.h) +
                    " does not fit the tab's viewport (" + vw + "x" + vh + " CSS pixels); nothing was captured",
            );
        }
        const cropped = await cropPng(data, area, viewport);
        if (cropped.error) return reply(id, entry, false, null, cropped.error);
        image = cropped.data;
        regionOut = { x: area.x, y: area.y, w: area.w, h: area.h };
        pixelScale = cropped.scale;
    }

    // Everything again, because an await is a window: an enablement can end, the operator
    // can switch tabs, and the document can be replaced while the pixels are being read.
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while the picture was being taken; nothing is returned");
    }
    let tab2 = null;
    try {
        tab2 = await browser.tabs.get(entry.tab_id);
    } catch (e) {
        tab2 = null;
    }
    // The ORIGINAL window is pinned: a tab moved to another window during the capture would
    // otherwise pass a check made against its new window while the picture came from the
    // window it was in — of whatever other tab that window was showing.
    if (!tab2 || tab2.windowId !== tab.windowId) {
        return reply(id, entry, false, null, "the tab moved to another window while the picture was being taken, so it may be of another window's tab; nothing is returned");
    }
    const visible2 = await activeIn(tab.windowId);
    if (!visible2 || visible2.id !== entry.tab_id) {
        return reply(id, entry, false, null, "the visible tab changed while the picture was being taken, so it may be of another tab; nothing is returned");
    }
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while the picture was being taken; nothing is returned");
    }
    if (!(await sameDocument())) {
        return reply(id, entry, false, null, "the document changed while the picture was being taken, so it may be of another document; nothing is returned");
    }
    // The target is measured again, without scrolling, after the pixels were read. A rect
    // that moved — a lazy image landing, a sticky header pushing the page, an animation —
    // means the crop may no longer be the element it is named for, so it is refused.
    if (ref) {
        const again = await inject(entry, targetRectCode(entry, ref, false), "screenshot");
        if (!again.ok) return reply(id, entry, false, null, again.error);
        if (again.page.error) return reply(id, entry, false, null, String(again.page.error));
        const a = again.page.rect;
        const b = target.rect;
        const v1 = target.viewport;
        const v2 = again.page.viewport;
        if (v2.width !== v1.width || v2.height !== v1.height) {
            return reply(
                id,
                entry,
                false,
                null,
                "the viewport changed while the picture was being taken (" + v1.width + "x" + v1.height + " became " + v2.width + "x" + v2.height +
                    " CSS pixels), so the crop is measured against the wrong one; nothing is returned",
            );
        }
        const moved = ["x", "y", "w", "h"].some((k) => Math.abs(Number(a[k]) - Number(b[k])) > 1);
        if (moved) {
            return reply(
                id,
                entry,
                false,
                null,
                "the target moved while the picture was being taken (" + b.x + "," + b.y + " " + b.w + "x" + b.h +
                    " became " + a.x + "," + a.y + " " + a.w + "x" + a.h + "); the crop would not be of the element the ref names, so nothing is returned",
            );
        }
        if (again.page.occluded !== target.occluded) {
            return reply(
                id,
                entry,
                false,
                null,
                "what is drawn over the target changed while the picture was being taken; the crop may be of another element, so nothing is returned",
            );
        }
    }
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while its document was being re-checked after the capture; nothing is returned");
    }
    if (typeof data !== "string" || !/^data:image\/png;base64,/.test(data)) {
        return reply(id, entry, false, null, "the browser returned no PNG for this tab");
    }
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        url: entry.url,
        image: image,
        region: regionOut,
        // What the crop was measured against: the browser's bitmap is in device pixels and
        // its scale is MEASURED from the bitmap against the viewport in CSS pixels, not
        // assumed from devicePixelRatio. Reported so a reader can check the arithmetic.
        pixel_scale: pixelScale,
        // For a ref: the element the crop is of, and whether anything was drawn over the
        // part of it that was captured. `visible_fraction` is of sampled points, not pixels.
        ref: ref === null ? null : String(args.ref),
        occluded: target ? target.occluded : null,
        visible_fraction: target ? target.visible_fraction : null,
        untrusted: true,
    });
}

/// An explicit download of an artifact this tab's own session can fetch. The operator
/// grants the "downloads" permission; nothing here can ask for it, so an absent one is
/// refused with the route rather than papered over. The url must START on the origin this
/// tab is enabled on — the request carries this browser's own cookies, so another site's
/// url is refused — but a redirect after that is the browser's to follow, and this does not
/// claim to confine where the bytes finally come from.
async function runDownload(id, entry, args) {
    const stale = () => enabled.get(entry.tab_id) !== entry;
    const sameDocument = async () => {
        const id = await probe(entry.tab_id);
        return id && id.nonce === entry.nonce && id.time_origin === entry.time_origin;
    };
    if (typeof args.url !== "string" && (args.ref === undefined || args.ref === null || args.ref === "")) {
        return reply(
            id,
            entry,
            false,
            null,
            "download needs a url, or a ref from librewolf_structure naming a link or an element with a source",
        );
    }
    if (typeof args.url === "string" && args.url.length > 0 && args.ref !== undefined && args.ref !== null && args.ref !== "") {
        return reply(id, entry, false, null, "download names one target: a url or a ref, not both");
    }
    // A ref is resolved in the page, against the document this request names, and to an
    // absolute http(s) URL on the document's own origin. Only the resolved URL leaves the
    // page — the element itself does not, and nothing is written to it.
    let url = typeof args.url === "string" ? args.url : "";
    let ref = null;
    if (!url) {
        ref = refOf(args.ref);
        if (ref === null) {
            return reply(id, entry, false, null, "download's ref must be " + REF_HINT);
        }
        const got = await inject(entry, downloadTargetCode(entry, ref), "download");
        if (!got.ok) return reply(id, entry, false, null, got.error);
        if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
        if (typeof got.page.url !== "string" || got.page.url.length === 0) {
            return reply(id, entry, false, null, "the element named by that ref yielded no address; nothing was downloaded");
        }
        url = got.page.url;
        noteLiveUrl(entry, got.page.href);
    }
    if (originOf(url) !== entry.origin) {
        return reply(
            id,
            entry,
            false,
            null,
            "that url does not start on " + entry.origin + ", the origin this tab is enabled on; a download is requested with this browser's own cookies, so a url beginning somewhere else is refused",
        );
    }
    // An embedded username/password is not part of an origin, so the check above passes for
    // `https://user:pass@example.test/...`; the request would carry those credentials and
    // the browser would keep them in the download's own record. Refused, by url or by ref.
    try {
        const parsed = new URL(url);
        if (parsed.username || parsed.password) {
            return reply(
                id,
                entry,
                false,
                null,
                "that url carries a username or password; a download is refused rather than sending credentials the browser would record",
            );
        }
    } catch (e) {
        return reply(id, entry, false, null, "that url cannot be parsed; nothing was downloaded");
    }
    let granted = false;
    try {
        granted = await browser.permissions.contains({ permissions: ["downloads"] });
    } catch (e) {
        granted = false;
    }
    if (!granted) {
        return reply(
            id,
            entry,
            false,
            null,
            "the downloads permission is not granted, and an assistant cannot prompt for one: grant it in about:addons (this extension, Permissions) and try again",
        );
    }
    if (!browser.downloads || typeof browser.downloads.download !== "function") {
        return reply(id, entry, false, null, "this browser has no downloads API");
    }
    // The permission check is an await, and an enablement can end or the document be
    // replaced while it is out: everything is checked again before anything is downloaded.
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while the permission was being checked; nothing was downloaded");
    }
    if (!(await sameDocument())) {
        return reply(id, entry, false, null, "the document changed while the permission was being checked; nothing was downloaded");
    }
    // Again, after the probe's own awaits and immediately before the download.
    if (stale()) {
        return reply(id, entry, false, null, "this tab's enablement changed while its document was being checked; nothing was downloaded");
    }
    const options = { url: url, saveAs: args.save_as !== false };
    if (typeof args.filename === "string" && args.filename.length > 0) options.filename = args.filename;
    if (typeof args.conflict_action === "string" && args.conflict_action.length > 0) {
        options.conflictAction = args.conflict_action;
    }
    let downloadId = null;
    try {
        downloadId = await browser.downloads.download(options);
    } catch (e) {
        return reply(id, entry, false, null, "the browser refused the download: " + (e && e.message ? e.message : e));
    }
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        url: url,
        // Which ref the url was resolved from, when one was named: the answer says
        // what the element pointed at, not that it was the element that was downloaded.
        resolved_from: ref === null ? null : String(args.ref),
        download_id: typeof downloadId === "number" ? downloadId : null,
        started: true,
        save_as: options.saveAs === true,
        untrusted: true,
    });
}

async function runScroll(id, entry, args) {
    const dy = Number(args.dy);
    const dx = Number(args.dx || 0);
    if (!Number.isFinite(dy) || !Number.isFinite(dx)) {
        return reply(id, entry, false, null, "scroll needs a dy (and optionally a dx) that are numbers");
    }
    let ref = null;
    if (args.ref !== undefined && args.ref !== null && args.ref !== "") {
        ref = refOf(args.ref);
        if (ref === null) {
            return reply(id, entry, false, null, "scroll's ref must be " + REF_HINT + ", or left out to scroll the document");
        }
    }
    const got = await inject(entry, scrollCode(entry, ref, dy, dx), "scroll", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        scroll: { dy: dy, dx: dx, ref: ref === null ? null : String(args.ref) },
        url: got.page.href,
        untrusted: true,
    });
}

/// Navigation is same-origin only, and it is the *background* that performs it:
/// the injected run validates the target against the document the request names
/// and returns the absolute URL, nothing navigates inside that run, and the
/// answer is sent before the tab is moved. That keeps a reply from being lost to
/// the teardown the navigation causes.
async function runNavigate(id, entry, args) {
    if (typeof args.url !== "string" || args.url.length === 0) {
        return reply(id, entry, false, null, "navigate needs a url");
    }
    const got = await inject(entry, navigateCode(entry, args.url), "navigate", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    const target = got.page.target;
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        navigating_to: target,
        url: got.page.href,
        note: "the tab is being moved to " + target + "; a same-origin navigation keeps the enablement and gives the document a new identity, so refs and documents taken now are stale next call",
        untrusted: true,
    });
    try {
        await browser.tabs.update(entry.tab_id, { url: target });
    } catch (e) {
        log("the navigation could not be started:", e && e.message);
    }
}

async function runBack(id, entry) {
    const got = await inject(entry, backCode(entry), "back", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, String(got.page.error));
    noteLiveUrl(entry, got.page.href);
    reply(id, entry, true, {
        tab_id: entry.tab_id,
        went_back: true,
        url: got.page.href,
        note: "the tab is going back one entry; if that is a different document the enablement continues only while it is the same origin",
        untrusted: true,
    });
}

/// The URL a page reports may have moved with `pushState` without a new
/// document. The record follows it — the identity is what says which document
/// this is, not the address.
function noteLiveUrl(entry, href) {
    if (typeof href === "string" && href !== entry.url && originOf(href) === entry.origin) {
        entry.url = href;
    }
}

// Inject, then decide whether anything from it may be used. Two things must hold:
// the document it ran in must be the one the request named — the same *nonce*,
// not merely the same URL, because a reload at the same URL is a new document —
// and the enablement must still be the one the request named. The acting ops
// check the same nonce *inside* the injected run, before they act.
async function inject(entry, code, what, acting) {
    let value;
    try {
        const out = await browser.tabs.executeScript(entry.tab_id, {
            code: code,
            runAt: "document_idle",
        });
        value = out && out[0];
    } catch (e) {
        // Restricted or privileged pages, a tab that closed, a permission that
        // was withdrawn in the browser's own UI. Fail closed and say so.
        const why =
            "the page could not be reached for this " +
            what +
            " (restricted or privileged page, a withdrawn permission, or the tab is gone): " +
            (e && e.message ? e.message : e);
        if (!(await holdsOrigin(entry.pattern))) {
            revoke(entry.tab_id, "the site permission for " + entry.pattern + " is not held any more", entry.url);
        }
        return { ok: false, kind: "unreachable", error: why };
    }
    if (!value || typeof value !== "object") {
        return { ok: false, kind: "empty", error: "the page returned nothing; nothing from it is returned" };
    }
    if (value.stale === true) {
        return {
            ok: false,
            kind: "stale",
            error: "the document changed: this request was issued for another document than the one the tab has now, and nothing ran",
        };
    }
    if (
        typeof value.nonce !== "string" ||
        typeof value.time_origin !== "number" ||
        value.nonce !== entry.nonce ||
        value.time_origin !== entry.time_origin ||
        originOf(value.href) !== entry.origin
    ) {
        return {
            ok: false,
            kind: "document_changed",
            error: "the document changed while this " + what + " was in flight; nothing from it is returned",
        };
    }
    if (enabled.get(entry.tab_id) !== entry) {
        return {
            ok: false,
            kind: "enablement_changed",
            error: acting
                ? "this tab's enablement changed while the " +
                  what +
                  " was in flight; the page may already have been changed by it — an injected run cannot be recalled once it is dispatched — so this is an answer refused, not an action undone"
                : "this tab's enablement changed while the " + what + " was in flight; nothing from it is returned",
        };
    }
    // Named `page` and not `value`, so that a grep for a DOM value read in this
    // file finds nothing: the outline and the read never take one out of a
    // document.
    return { ok: true, page: value };
}

function reply(id, expected, ok, result, error) {
    const msg = {
        v: PROTOCOL_V,
        type: "result",
        id: id,
        ok: !!ok,
        tab_id: expected ? expected.tab_id : null,
        generation: expected ? expected.generation : null,
        time_origin: expected ? expected.time_origin : null,
        nonce: expected ? expected.nonce : null,
    };
    if (ok) msg.result = result;
    else msg.error = error || "the extension refused";
    send(msg);
}

// ---- reading a document, without touching it -------------------------------

function clampInt(value, fallback, cap) {
    const n = Number(value);
    if (!Number.isFinite(n) || n < 1) return fallback;
    return Math.min(Math.floor(n), cap);
}

// The document's identity as it is now. Used at click time (twice, so that an
// await cannot slip a navigation between the check and the record), after every
// navigation, and by every request, so that "the same URL" can never stand in
// for "the same document".
//
// The nonce is the identity. It lives on the *sandbox's own global*, not on the page's
// window and not in the DOM, and it is created the first time this extension looks at
// a document. Measured in a disposable LibreWolf, that global is distinct from the page
// window (`globalThis === window` is false), the value survives between two
// `executeScript` calls in one document, and the page's own script cannot see it. So a
// reload at the same URL gets a fresh sandbox and therefore a fresh nonce, whether or
// not any revocation event arrived, and whether or not the clock happens to read the
// same. `performance.timeOrigin` is kept beside it as a second, independent signal:
// LibreWolf ships privacy.resistFingerprinting, and a timestamp is not an identity.
const IDENTITY = `(function () {
    var g = globalThis;
    var nonce = g.__eidolon_doc_nonce;
    if (typeof nonce !== "string") {
        nonce = "n" + Math.random().toString(36).slice(2, 12) + Date.now().toString(36);
        g.__eidolon_doc_nonce = nonce;
    }
    return { href: location.href, time_origin: performance.timeOrigin, nonce: nonce };
})()`;

function identityCode() {
    return `(() => { try { return ${IDENTITY}; } catch (e) { return null; } })()`;
}

// The table a snapshot leaves behind, in the same sandbox as the nonce: one
// element per ref, and the document nonce the table was made for. Nothing is
// written into the page, so the page cannot see or forge a ref; the table dies
// with the document, so a ref from before a navigation is not in the new one.
const REFS = `(function () {
    var g = globalThis;
    var t = g.__eidolon_refs;
    if (!t || typeof t !== "object") { t = { nonce: "", snapshot: "", els: [] }; g.__eidolon_refs = t; }
    if (!Array.isArray(t.els)) t.els = [];
    if (typeof t.snapshot !== "string") t.snapshot = "";
    return t;
})()`;

/// Run `body` in the page only when the page's own world still holds the nonce
/// the request named. The check is in the same injected run as the action, with
/// no await between them, so a stale request cannot act on a replacement
/// document: it returns `stale` instead and the caller refuses.
function actionCode(entry, body) {
    return `(() => {
        const identity = ${IDENTITY};
        if (identity.nonce !== ${JSON.stringify(entry.nonce)}) {
            return Object.assign({}, identity, { stale: true });
        }
        try {
${body}
        } catch (e) {
            return Object.assign({}, identity, { error: String(e) });
        }
    })()`;
}

/// The ref's element, or an explanation of why it cannot be used — the same rule
/// in every acting op.
///
/// A ref is an index *and the snapshot it came from*, and both have to still
/// hold: the table the index counts into is rebuilt by every snapshot, so an
/// index on its own would alias whatever a later snapshot put in that slot — the
/// same document with a different element in it. The snapshot id is random and
/// the page cannot see it (the table is in the sandbox's own world), so a ref
/// cannot be forged and an old one cannot be aimed at a new element.
function refLookup(index, ref, snapshot) {
    return `        const table = ${REFS};
        if (table.nonce !== identity.nonce) {
            return Object.assign({}, identity, { error: "there is no outline for this document: take one with librewolf_structure first, because a new document has no refs" });
        }
        if (table.snapshot !== ${JSON.stringify(snapshot)}) {
            return Object.assign({}, identity, { error: "ref ${ref} is from an outline that is not this document's current one; take a fresh outline with librewolf_structure" });
        }
        const el = table.els[${index}];
        if (!el) {
            return Object.assign({}, identity, { error: "no element ${ref} in the outline this document has; take a fresh snapshot" });
        }
        if (el.isConnected === false) {
            return Object.assign({}, identity, { error: "element ${ref} is no longer in the document; take a fresh snapshot" });
        }
`;
}

async function probe(tabId) {
    try {
        const out = await browser.tabs.executeScript(tabId, {
            code: identityCode(),
            runAt: "document_idle",
        });
        const got = out && out[0];
        if (!got || typeof got.time_origin !== "number" || typeof got.nonce !== "string") return null;
        return got;
    } catch (e) {
        log("the document could not be identified:", e && e.message);
        return null;
    }
}

// `read` returns what the page renders, which is what a person sitting there
// would read: `innerText` leaves out hidden text and does not include a form
// control's value, a password field's included. Values never appear here.
function readCode(max) {
    return `(() => {
        const identity = ${IDENTITY};
        try {
            // Only rendered text. innerText leaves out hidden text, script text and a
            // form control's value. There is deliberately no textContent fallback: it
            // would hand back exactly the hidden and script text a person cannot see,
            // which is how a page's secrets leave with a read that looks empty. A
            // document with no rendered text yields nothing, and says so.
            const source = document.body || document.documentElement;
            const text = source && typeof source.innerText === "string" ? source.innerText : "";
            return Object.assign({}, identity, {
                title: document.title || "",
                text: text.slice(0, ${max + 1}),
                truncated: text.length > ${max},
            });
        } catch (e) {
            return Object.assign({}, identity, { error: String(e) });
        }
    })()`;
}

// The outline names elements; it must not carry their contents out of the page.
// Two rules, and both are load-bearing:
//
//   * A *label* comes from attributes or rendered text, never from a value. The
//     earlier version read `el.value`, which exported a password field's value and
//     a hidden CSRF token as node names; `innerText` is a label for most elements
//     but is the *value* for a `textarea` or a `select`, so it is not read there.
//   * An element that is not rendered is not in the outline, and the walk stops at
//     it — which is how a `display:none` ancestor keeps its whole subtree,
//     including any secret sitting in it, out of the answer. `input[type=hidden]`
//     is skipped by type rather than by trusting the UA stylesheet.
//
// The refs it hands out are indices into a table it rebuilds here, so this
// snapshot invalidates the refs of the previous one.
function structureCode(maxNodes) {
    return `(() => {
        const identity = ${IDENTITY};
        const LIMIT = ${maxNodes};
        const VISIT_LIMIT = 20000;
        const nodes = [];
        const table = ${REFS};
        table.nonce = identity.nonce;
        table.snapshot = "s" + Math.random().toString(36).slice(2, 10);
        table.els.length = 0;
        const refs = new WeakMap();
        let visited = 0;
        const collapse = (s) => String(s === undefined || s === null ? "" : s)
            .replace(/\\s+/g, " ").trim().slice(0, 120);

        const rendered = (el, style) => {
            if (el.hidden) return false;
            if (!style) return false;
            if (style.display === "none") return false;
            if (style.visibility === "hidden" || style.visibility === "collapse") return false;
            if (style.opacity === "0" || style.opacity === 0) return false;
            return true;
        };

        // ---- names -----------------------------------------------------------
        // A name is a label a person could read, never a value.
        const nameOf = (el) => {
            const tag = (el.localName || "").toLowerCase();
            let out = "";
            if (el.getAttribute) {
                out = el.getAttribute("aria-label") || "";
                if (!out) {
                    const by = (el.getAttribute("aria-labelledby") || "").trim();
                    const ids = by ? by.split(/\\s+/).slice(0, 4) : [];
                    const parts = [];
                    for (let i = 0; i < ids.length; i++) {
                        let node = null;
                        try { node = document.getElementById(ids[i]); } catch (e) { node = null; }
                        if (node && typeof node.innerText === "string") parts.push(node.innerText);
                    }
                    out = parts.join(" ");
                }
                if (!out) {
                    out = el.getAttribute("alt") || el.getAttribute("title") || el.getAttribute("placeholder") || "";
                }
            }
            // What a person sees beside the control beats the developer's name attribute.
            if (!out && el.labels && el.labels.length) out = el.labels[0].innerText || "";
            if (!out && el.getAttribute) out = el.getAttribute("name") || "";
            // Not for a textarea or a select: their innerText is what a person typed or
            // chose, which is a value however it is spelled. Not for a contenteditable
            // either: its rendered text is what has been typed into it.
            const valueBearing = tag === "textarea" || tag === "select" || el.isContentEditable === true;
            if (!out && !valueBearing && el.innerText) out = el.innerText;
            return collapse(out);
        };

        // ---- roles, including the ones nothing declares -----------------------
        const NATIVE_ROLES = {
            a: "link", area: "link", button: "button", select: "select", textarea: "textarea",
            form: "form", nav: "navigation", main: "main", header: "banner", footer: "contentinfo",
            img: "img", summary: "summary", details: "details", dialog: "dialog",
        };
        const ARIA_STATE_ATTRS = [
            "aria-expanded", "aria-pressed", "aria-checked", "aria-selected",
            "aria-haspopup", "aria-current", "aria-disabled", "aria-required", "aria-readonly",
        ];

        const signalsOf = (el, style) => {
            const out = [];
            if (el.getAttribute) {
                if (el.hasAttribute("onclick") || el.hasAttribute("onmousedown") || el.hasAttribute("onpointerdown")) {
                    out.push("handler");
                }
                for (let i = 0; i < 5; i++) {
                    if (el.hasAttribute(ARIA_STATE_ATTRS[i])) { out.push("aria-state"); break; }
                }
                if (el.getAttribute("role")) out.push("role");
            }
            let tab = -1;
            try { tab = typeof el.tabIndex === "number" ? el.tabIndex : -1; } catch (e) { tab = -1; }
            if (tab >= 0) out.push("focusable");
            if (el.isContentEditable === true) out.push("contenteditable");
            const name = (el.localName || "").toLowerCase();
            if (name.indexOf("-") > 0) out.push("custom-element");
            if (style && style.cursor === "pointer") out.push("pointer-cursor");
            return out;
        };

        const roleOf = (el, style) => {
            if (!el || !el.tagName) return null;
            const tag = (el.localName || el.tagName).toLowerCase();
            if (el.getAttribute) {
                const role = el.getAttribute("role");
                if (role) return { role: collapse(role), source: "aria", signals: [] };
            }
            const native = NATIVE_ROLES[tag];
            if (native) {
                if (tag !== "a" && tag !== "area") return { role: native, source: "native", signals: [] };
                if (el.hasAttribute("href")) return { role: native, source: "native", signals: [] };
            }
            if (tag === "input") {
                return { role: "input:" + (el.getAttribute("type") || "text"), source: "native", signals: [] };
            }
            if (/^h[1-6]$/.test(tag)) return { role: tag, source: "native", signals: [] };
            if (tag === "iframe" || tag === "frame" || tag === "object" || tag === "embed") {
                return { role: "frame", source: "native", signals: [] };
            }
            const signals = signalsOf(el, style);
            if (signals.indexOf("contenteditable") >= 0) {
                return { role: "textbox", source: "custom", signals: signals };
            }
            // Anything that carries one of these is a control whatever its tag says; a
            // pointer cursor on its own is not, because pages put one on things that are
            // only hover-styled.
            for (let i = 0; i < signals.length; i++) {
                if (signals[i] === "pointer-cursor") continue;
                return { role: "clickable", source: "custom", signals: signals };
            }
            return null;
        };

        // ---- state -----------------------------------------------------------
        // The control's own STATE, never its contents. A select's chosen option is
        // reported as {index, label} for exactly that reason: the label is rendered
        // text, the value is form data, and the one door to a value is
        // librewolf_field_value. The ARIA tokens are the state a person can see about a
        // custom widget — expanded, pressed, checked, current — and they are tokens, not
        // text.
        const isDisabled = (el) => {
            if (typeof el.matches === "function") {
                try {
                    return el.matches(":disabled") === true;
                } catch (e) {
                    // fall through to the own property
                }
            }
            return el.disabled === true;
        };

        const stateOf = (el, tag, found) => {
            const out = {};
            const interactive = tag === "input" || tag === "textarea" || tag === "select" || tag === "button";
            if (interactive || (found && found.source === "custom")) {
                if (isDisabled(el)) out.disabled = true;
                if (el.readOnly === true) out.readOnly = true;
                if (el.required === true) out.required = true;
            }
            if (tag === "input") {
                const type = (el.getAttribute("type") || "text").toLowerCase();
                if (type === "checkbox" || type === "radio") out.checked = el.checked === true;
            }
            if (tag === "select") {
                const selected = [];
                const opts = el.options || [];
                for (let i = 0; i < opts.length; i++) {
                    if (opts[i] && opts[i].selected === true) {
                        selected.push({ index: i, label: collapse(opts[i].text) });
                    }
                }
                out.selected = selected;
            }
            if (tag === "details") out.open = el.open === true;
            if (el.getAttribute) {
                const aria = {};
                for (let i = 0; i < ARIA_STATE_ATTRS.length; i++) {
                    const v = el.getAttribute(ARIA_STATE_ATTRS[i]);
                    if (v !== null && v !== "") aria[ARIA_STATE_ATTRS[i].slice(5)] = collapse(v);
                }
                if (Object.keys(aria).length) {
                    out.aria = aria;
                    if (aria.disabled === "true") out.disabled = true;
                }
            }
            return out;
        };

        // ---- destinations ----------------------------------------------------
        const trimUrl = (raw) => {
            const text = String(raw === undefined || raw === null ? "" : raw).trim();
            if (!text) return null;
            const lower = text.toLowerCase();
            if (lower.indexOf("javascript:") === 0) return { scheme: "javascript", href: null, same_origin: false, query: false, credentials: false };
            if (lower.indexOf("data:") === 0) return { scheme: "data", href: null, same_origin: false, query: false, credentials: false };
            if (lower.indexOf("mailto:") === 0) return { scheme: "mailto", href: null, same_origin: false, query: false, credentials: false };
            let u = null;
            try { u = new URL(text, location.href); } catch (e) { return null; }
            const query = u.search !== "";
            const credentials = u.username !== "" || u.password !== "";
            const hash = u.hash;
            try { u.username = ""; u.password = ""; u.search = ""; } catch (e) { /* a URL that will not take them is dropped below */ }
            return {
                scheme: u.protocol.replace(":", ""),
                href: u.href,
                same_origin: u.origin === location.origin,
                query: query,
                credentials: credentials,
                fragment: hash !== "",
            };
        };

        const destinationOf = (el, tag) => {
            if (!el.getAttribute) return null;
            if (tag === "a" || tag === "area") {
                const dest = trimUrl(el.getAttribute("href"));
                if (!dest) return null;
                const target = el.getAttribute("target");
                if (target) dest.target = collapse(target);
                return dest;
            }
            if (tag === "form") {
                const dest = trimUrl(el.getAttribute("action")) || trimUrl(location.href);
                if (!dest) return null;
                dest.method = collapse((el.getAttribute("method") || "get").toLowerCase());
                const target = el.getAttribute("target");
                if (target) dest.target = collapse(target);
                return dest;
            }
            return null;
        };

        // ---- frames ----------------------------------------------------------
        const frameOf = (el, tag) => {
            if (tag !== "iframe" && tag !== "frame" && tag !== "object" && tag !== "embed") return null;
            const raw = el.getAttribute && (tag === "object" ? el.getAttribute("data") : el.getAttribute("src"));
            const src = trimUrl(raw);
            let same = null;
            try { same = !!el.contentDocument; } catch (e) { same = false; }
            const frame = { src: src ? src.href : null, same_origin: same };
            const name = collapse((el.getAttribute && (el.getAttribute("name") || el.getAttribute("title"))) || "");
            if (name) frame.name = name;
            return frame;
        };

        // ---- geometry and occlusion ------------------------------------------
        const vw = (document.documentElement && document.documentElement.clientWidth) || window.innerWidth || 0;
        const vh = (document.documentElement && document.documentElement.clientHeight) || window.innerHeight || 0;

        const rectOf = (el) => {
            if (typeof el.getBoundingClientRect !== "function") return null;
            let r = null;
            try { r = el.getBoundingClientRect(); } catch (e) { return null; }
            if (!r) return null;
            return { x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) };
        };

        // A point on screen inside the rect, or null. Viewport coordinates, the same
        // space getBoundingClientRect uses; a caller pairing this with a capture has to
        // scale by the device pixel ratio the answer carries.
        const probePoint = (rect) => {
            if (!rect || rect.w <= 0 || rect.h <= 0) return null;
            const x = Math.min(Math.max(rect.x + rect.w / 2, 0.5), vw - 0.5);
            const y = Math.min(Math.max(rect.y + rect.h / 2, 0.5), vh - 0.5);
            if (x < rect.x || x > rect.x + rect.w || y < rect.y || y > rect.y + rect.h) return null;
            return { x: x, y: y };
        };

        const describe = (node) => {
            if (!node || !node.tagName) return null;
            const out = { tag: (node.localName || node.tagName).toLowerCase() };
            const ref = refs.get(node);
            if (ref) out.ref = ref;
            if (node.getAttribute) {
                const name = collapse(node.getAttribute("aria-label") || node.getAttribute("title") || "");
                if (name) out.name = name;
            }
            return out;
        };

        // What a pointer at the element's own centre would land on. "self" and
        // "descendant" mean the element is reachable there; "ancestor" means the element
        // is not hit-testable itself (pointer-events: none) and its ancestor would take
        // the click; "other" means something else is drawn over it, and names it.
        const hitOf = (el, rect) => {
            const point = probePoint(rect);
            if (!point) return { in_viewport: false, hit: null, by: null };
            let hit = null;
            try { hit = document.elementFromPoint(point.x, point.y); } catch (e) { hit = null; }
            if (!hit) return { in_viewport: true, hit: "none", by: null };
            if (hit === el) return { in_viewport: true, hit: "self", by: null };
            if (el.contains(hit)) return { in_viewport: true, hit: "descendant", by: null };
            if (hit.contains && hit.contains(el)) return { in_viewport: true, hit: "ancestor", by: describe(hit) };
            return { in_viewport: true, hit: "other", by: describe(hit) };
        };

        // A ref is reported actionable only where an activation can actually be
        // delivered: a control role, disabled neither natively nor by ARIA, its centre
        // inside the viewport, and elementFromPoint answering this element or a
        // descendant. A landmark, a heading, a disabled control, one scrolled out of
        // the viewport, one covered by a banner, and a frame boundary (whose document
        // this bridge cannot reach) are all refs, but not actionable ones. The field is
        // omitted rather than set false, so a caller cannot mistake "not checked" for
        // "checked and actionable".
        const ACTIONABLE_ROLES = {
            button: true, link: true, summary: true, select: true, textarea: true,
            checkbox: true, radio: true, switch: true, tab: true, option: true,
            menuitem: true, menuitemcheckbox: true, menuitemradio: true,
            combobox: true, searchbox: true, textbox: true, slider: true, spinbutton: true,
            clickable: true,
        };
        const actionableOf = (found, node, where) => {
            if (!found || found.role === "frame") return false;
            if (found.role.indexOf("input:") === 0) {
                if (node.disabled === true) return false;
            } else if (!ACTIONABLE_ROLES[found.role] || node.disabled === true) {
                return false;
            }
            if (where.in_viewport !== true) return false;
            return where.hit === "self" || where.hit === "descendant";
        };

        const walk = (el, depth) => {
            if (nodes.length >= LIMIT || visited >= VISIT_LIMIT) return;
            if (!el || !el.tagName) return;
            visited += 1;
            const tag = (el.localName || el.tagName).toLowerCase();
            if (tag === "input" && (el.getAttribute("type") || "text").toLowerCase() === "hidden") return;
            let style = null;
            try {
                style = window.getComputedStyle(el);
            } catch (e) {
                return;
            }
            if (!rendered(el, style)) return;
            const found = roleOf(el, style);
            if (found) {
                table.els.push(el);
                const ref = "e" + table.els.length + "-" + table.snapshot;
                refs.set(el, ref);
                const node = Object.assign({
                    ref: ref,
                    role: found.role,
                    role_source: found.source,
                    tag: tag,
                    name: nameOf(el),
                    depth: depth,
                }, stateOf(el, tag, found));
                if (found.signals && found.signals.length) node.signals = found.signals;
                const dest = destinationOf(el, tag);
                if (dest) node.destination = dest;
                const frame = frameOf(el, tag);
                if (frame) node.frame = frame;
                const rect = rectOf(el);
                if (rect) node.rect = rect;
                const where = hitOf(el, rect);
                node.in_viewport = where.in_viewport;
                if (where.hit !== null) {
                    node.hit = where.hit;
                    node.occluded = where.hit === "other";
                    if (where.by) node.by = where.by;
                }
                if (actionableOf(found, node, where)) node.actionable = true;
                nodes.push(node);
            }
            const kids = el.children || [];
            for (let i = 0; i < kids.length; i++) {
                if (nodes.length >= LIMIT || visited >= VISIT_LIMIT) return;
                walk(kids[i], depth + 1);
            }
        };

        try {
            if (document.body) walk(document.body, 0);
            return Object.assign({}, identity, {
                title: document.title || "",
                nodes: nodes,
                truncated: nodes.length >= LIMIT || visited >= VISIT_LIMIT,
                // The space the rects are in: layout pixels of this viewport, unscaled, and
                // what a capture of the tab would have to be multiplied by.
                viewport: {
                    width: vw,
                    height: vh,
                    dpr: typeof window.devicePixelRatio === "number" ? window.devicePixelRatio : 1,
                    scroll_x: Math.round(typeof window.scrollX === "number" ? window.scrollX : 0),
                    scroll_y: Math.round(typeof window.scrollY === "number" ? window.scrollY : 0),
                },
            });
        } catch (e) {
            return Object.assign({}, identity, { error: String(e) });
        }
    })()`;
}

// The ONE door to a control's *value*. `structure` and every receipt deliberately carry
// none; this run returns a single named field's value, and the verb is policy-separated
// by name so an operator can allow the outline and deny this. A credential-bearing
// control is refused with a reason and carries **no value, no length and no digest** — a
// length is a leak and a digest is an oracle. The value is reduced in the page and never
// mixed into a name, a label or a receipt.
// `librewolf_prepare_pointer` is the explicit handoff for what a synthesized
// activation cannot do. It changes nothing and dispatches nothing: it resolves a
// ref against the current snapshot, re-reads the element's geometry *now*, and
// reports the point a real pointer would have to be driven to, the viewport that
// point is measured in, and what `elementFromPoint` says is there. The spaces are
// named and never conflated: CSS layout pixels of the content viewport are not
// desktop/window pixels, and a WebExtension cannot see where the content viewport
// sits inside the window (toolbar, tab strip and decorations are not exposed), so
// the answer says so instead of offering a screen coordinate it does not have.
function preparePointerCode(entry, ref) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const tag = (el.localName || "").toLowerCase();
        const vw = (document.documentElement && document.documentElement.clientWidth) || window.innerWidth || 0;
        const vh = (document.documentElement && document.documentElement.clientHeight) || window.innerHeight || 0;
        const dpr = typeof window.devicePixelRatio === "number" ? window.devicePixelRatio : 1;
        const viewport = {
            width: vw,
            height: vh,
            dpr: dpr,
            scroll_x: Math.round(typeof window.scrollX === "number" ? window.scrollX : 0),
            scroll_y: Math.round(typeof window.scrollY === "number" ? window.scrollY : 0),
        };
        const collapse = (s) => String(s === undefined || s === null ? "" : s)
            .replace(/\\s+/g, " ").trim().slice(0, 120);
        const describe = (node) => {
            if (!node || !node.tagName) return null;
            const out = { tag: (node.localName || node.tagName).toLowerCase() };
            if (node.getAttribute) {
                const name = collapse(node.getAttribute("aria-label") || node.getAttribute("title") || "");
                if (name) out.name = name;
            }
            return out;
        };
        // The effective disabled state, exactly as the acting code reads it: :disabled
        // sees a disabled fieldset, the own property does not.
        const disabled = (() => {
            if (typeof el.matches === "function") {
                try { return el.matches(":disabled") === true; } catch (e) { /* own property */ }
            }
            return el.disabled === true;
        })();
        let r = null;
        try { r = el.getBoundingClientRect(); } catch (e) { r = null; }
        if (!r) {
            return Object.assign({}, identity, {
                ref: ${JSON.stringify(label)}, tag: tag, ready: false, reason: "no_geometry", viewport: viewport,
                coordinate_space: "viewport_css_px", untrusted: true,
            });
        }
        const rect = { x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) };
        let point = null;
        if (rect.w > 0 && rect.h > 0) {
            const x = Math.min(Math.max(rect.x + rect.w / 2, 0.5), vw - 0.5);
            const y = Math.min(Math.max(rect.y + rect.h / 2, 0.5), vh - 0.5);
            if (x >= rect.x && x <= rect.x + rect.w && y >= rect.y && y <= rect.y + rect.h) {
                point = { x: Math.round(x * 10) / 10, y: Math.round(y * 10) / 10 };
            }
        }
        if (!point) {
            return Object.assign({}, identity, {
                ref: ${JSON.stringify(label)}, tag: tag, rect: rect, ready: false, reason: "off_screen",
                in_viewport: false, viewport: viewport, coordinate_space: "viewport_css_px", untrusted: true,
            });
        }
        let hit = null;
        try { hit = document.elementFromPoint(point.x, point.y); } catch (e) { hit = null; }
        let verdict = "none";
        let by = null;
        if (hit === el) verdict = "self";
        else if (el.contains && el.contains(hit)) verdict = "descendant";
        else if (hit && hit.contains && hit.contains(el)) { verdict = "ancestor"; by = describe(hit); }
        else if (hit) { verdict = "other"; by = describe(hit); }
        let reason = null;
        if (disabled) reason = "disabled";
        else if (verdict === "other") reason = "occluded";
        else if (verdict === "ancestor") reason = "covered_by_ancestor";
        else if (verdict === "none" || hit === null) reason = "no_hit_target";
        const ready = reason === null;
        const out = Object.assign({}, identity, {
            ref: ${JSON.stringify(label)},
            tag: tag,
            rect: rect,
            point: point,
            in_viewport: true,
            hit: verdict,
            occluded: verdict === "other",
            ready: ready,
            reason: reason,
            viewport: viewport,
            // What the caller may do with point, and what it may not assume.
            coordinate_space: "viewport_css_px",
            device_px: { x: Math.round(point.x * dpr * 10) / 10, y: Math.round(point.y * dpr * 10) / 10 },
            handoff: {
                for: "desktop_pointer",
                point_space: "content viewport layout pixels (CSS px, unscaled)",
                content_origin_unknown: true,
                note: "a WebExtension cannot see where the content viewport sits on the desktop (toolbar, tab strip and window decorations are not exposed), so these are NOT screen/window pixels; add the content viewport origin in the desktop session before driving a real pointer, and scale by viewport.dpr only when converting to the captured image's pixels",
            },
            untrusted: true,
        });
        if (by) out.by = by;
        return out;`,
    );
}

const VALUE_MAX_CHARS = 8000; // Unicode scalar values, not UTF-16 code units
const VALUE_MAX_SELECTED = 64; // a multiselect's selected options, bounded

function fieldValueCode(entry, ref) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const tag = (el.localName || "").toLowerCase();
        const type = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : "";
        if (type === "password") {
            return Object.assign({}, identity, { redacted: "password" });
        }
        if (type === "hidden") {
            return Object.assign({}, identity, { redacted: "hidden" });
        }
        const autocomplete = (el.getAttribute("autocomplete") || "").toLowerCase();
        const credential = autocomplete.split(/\\s+/).some((t) =>
            t === "current-password" || t === "new-password" || t === "one-time-code" ||
            t === "cc-number" || t === "cc-csc");
        if (credential) {
            return Object.assign({}, identity, { redacted: "credential-autocomplete" });
        }
        // A cap in Unicode scalar values, not UTF-16 code units: slicing a string by
        // code units can cut a surrogate pair in half, and Array.from yields code points.
        const capped = (s) => {
            const points = Array.from(String(s === undefined || s === null ? "" : s));
            return { text: points.slice(0, ${VALUE_MAX_CHARS}).join(""), truncated: points.length > ${VALUE_MAX_CHARS} };
        };
        if (tag === "select" && el.multiple === true) {
            const values = [];
            const opts = el.options || [];
            let total = 0;
            let cut = false;
            for (let i = 0; i < opts.length; i++) {
                if (!opts[i] || opts[i].selected !== true) continue;
                if (values.length >= ${VALUE_MAX_SELECTED}) { cut = true; break; }
                const raw = String(opts[i].value === undefined || opts[i].value === null ? "" : opts[i].value);
                const points = Array.from(raw);
                if (total + points.length > ${VALUE_MAX_CHARS}) { cut = true; break; }
                total += points.length;
                values.push(raw);
            }
            return Object.assign({}, identity, { values: values, multiple: true, truncated: cut });
        }
        // Where the caret or selection sits, in the same units as the value this call
        // returns: value offsets for an input/textarea, and text-content offsets for a
        // contenteditable. A rich editor's innerText inserts a line break at block
        // boundaries that are not characters in the DOM, so its selection offsets are on
        // the text-content basis and can be smaller than the same caret's index in
        // value; the basis is named in the answer rather than left to be guessed.
        const selectionOf = () => {
            const focused = document.activeElement === el || (document.activeElement && el.contains(document.activeElement));
            if (tag === "input" || tag === "textarea") {
                try {
                    const start = el.selectionStart;
                    const end = el.selectionEnd;
                    if (typeof start !== "number" || typeof end !== "number") return null;
                    return {
                        start: start,
                        end: end,
                        collapsed: start === end,
                        direction: String(el.selectionDirection || "none"),
                        basis: "value",
                        within: focused,
                    };
                } catch (e) {
                    return null;
                }
            }
            if (el.isContentEditable === true && typeof window.getSelection === "function") {
                const selection = window.getSelection();
                if (!selection || selection.rangeCount === 0) return null;
                const range = selection.getRangeAt(0);
                const inside = el.contains(range.startContainer) && el.contains(range.endContainer);
                if (!inside) {
                    return {
                        collapsed: range.collapsed === true,
                        direction: String(selection.direction || "none"),
                        basis: "text-content",
                        within: false,
                    };
                }
                // Count characters in the editor's TEXT NODES before the boundary. A
                // rendered break (a <br> or a block edge) is not a character in that
                // basis, which is why the answer names the basis instead of promising
                // that an offset indexes the same string as value (innerText).
                const offsetOf = (node, offset) => {
                    if (node === el) {
                        let total = 0;
                        for (let i = 0; i < offset && i < el.childNodes.length; i++) {
                            const piece = document.createRange();
                            piece.selectNodeContents(el.childNodes[i]);
                            total += piece.toString().replace(/\\r\\n?|\\n/g, "").length;
                        }
                        return total;
                    }
                    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT, null);
                    let total = 0;
                    while (walker.nextNode()) {
                        const text = walker.currentNode;
                        if (text === node) return total + offset;
                        if (node.nodeType === 1 && node.contains(text)) {
                            // An element boundary: text inside it is before only for the
                            // children the boundary precedes.
                            const before = document.createRange();
                            before.selectNodeContents(el);
                            try {
                                before.setEnd(node, offset);
                            } catch (e) {
                                return total;
                            }
                            if (before.comparePoint(text, 0) <= 0) total += text.data.length;
                            continue;
                        }
                        total += text.data.length;
                    }
                    return total;
                };
                return {
                    start: offsetOf(range.startContainer, range.startOffset),
                    end: offsetOf(range.endContainer, range.endOffset),
                    collapsed: range.collapsed === true,
                    direction: String(selection.direction || "none"),
                    basis: "text-content",
                    within: focused,
                };
            }
            return null;
        };
        const focusedNow = document.activeElement === el || (document.activeElement && el.contains(document.activeElement));
        if (tag === "input" || tag === "textarea" || tag === "select") {
            const c = capped(el.value);
            return Object.assign({}, identity, {
                value: c.text,
                truncated: c.truncated,
                selection: selectionOf(),
                focused: focusedNow,
            });
        }
        if (el.isContentEditable === true) {
            const c = capped(el.innerText);
            return Object.assign({}, identity, {
                value: c.text,
                truncated: c.truncated,
                selection: selectionOf(),
                focused: focusedNow,
            });
        }
        return Object.assign({}, identity, { redacted: "not-a-value-control" });
`,
    );
}

// ---- what an action changed, as far as one document can see ----------------
//
// An action's answer is bounded by the dispatch. The page's own handlers run
// synchronously inside `el.click()` / `requestSubmit()`, so this reads a small,
// named set of facts immediately afterwards, in the same document, in the same
// task. Nothing waits on the page and nothing polls it. That gives three honest
// outcomes and one refusal:
//
//   * `changed`     — at least one observed fact differed at that instant.
//   * `unchanged`   — none did. This is *not* "the action did nothing": a handler
//                     may act later, or in a way none of these facts records.
//   * `unavailable` — the action could not be delivered (a disabled control, a
//                     form whose own validation refused it, no requestSubmit).
//   * `blocked`     — a submit was delivered and a page handler cancelled its
//                     default, so the form did not submit.
//
// A navigation that the action starts is not observed here at all: it is a
// different document, the bridge ends the attachment on it, and a read of the
// new document is a fresh act. Nothing here sees a form control's value.
//
// The facts are: the focused element (role and name), the target's own state
// (connected, disabled, checked, selected, open, aria state), the open dialogs
// (count and names), the document's url and title, and a bounded count of DOM
// mutations. Names come from the same attributes and rendered text the outline
// uses; a textarea's or select's rendered text is never one of them.
const OBSERVED = `(function () {
    const collapse = (s) => String(s === undefined || s === null ? "" : s)
        .replace(/\\s+/g, " ").trim().slice(0, 120);
    const attr = (el, name) => (el && el.getAttribute ? el.getAttribute(name) : null);
    const roleOf = (el) => {
        if (!el || !el.tagName) return null;
        const tag = el.tagName.toLowerCase();
        const role = attr(el, "role");
        if (role) return collapse(role);
        if (tag === "a") return el.hasAttribute && el.hasAttribute("href") ? "link" : null;
        if (tag === "button") return "button";
        if (tag === "input") return "input:" + (attr(el, "type") || "text");
        if (tag === "select") return "select";
        if (tag === "textarea") return "textarea";
        if (tag === "form") return "form";
        if (tag === "dialog") return "dialog";
        if (tag === "nav") return "navigation";
        if (tag === "main") return "main";
        if (tag === "header") return "banner";
        if (tag === "footer") return "contentinfo";
        if (tag === "img") return "img";
        if (/^h[1-6]$/.test(tag)) return tag;
        return null;
    };
    const nameOf = (el) => {
        if (!el || !el.tagName) return "";
        const tag = (el.localName || "").toLowerCase();
        let out = attr(el, "aria-label") || attr(el, "alt") || attr(el, "title")
            || attr(el, "placeholder") || "";
        if (!out && el.labels && el.labels.length) out = el.labels[0].innerText || "";
        if (!out) out = attr(el, "name") || "";
        // A dialog's name is its heading, not its body: the body is content, and this
        // receipt carries names.
        if (!out && tag === "dialog" && typeof el.querySelector === "function") {
            const heading = el.querySelector("h1, h2, h3, h4, h5, h6, [role=heading]");
            if (heading && heading.innerText) out = heading.innerText;
        }
        // Not for a textarea, a select or an option: their rendered text is the
        // value a person typed or chose, however it is spelled. Nor for the body,
        // whose rendered text is the page.
        if (!out && tag !== "textarea" && tag !== "select" && tag !== "option"
            && tag !== "body" && tag !== "html" && el.innerText) {
            out = el.innerText;
        }
        return collapse(out);
    };
    const describe = (el) => {
        if (!el || !el.tagName) return null;
        return { role: roleOf(el), name: nameOf(el) };
    };
    const stateOf = (el) => {
        if (!el || !el.tagName) return null;
        const tag = (el.localName || "").toLowerCase();
        let disabled = el.disabled === true;
        if (el.matches) {
            try {
                disabled = el.matches(":disabled") === true;
            } catch (e) {
                // keep the own property's answer
            }
        }
        const out = { tag: tag, connected: el.isConnected !== false, disabled: disabled };
        if (tag === "input") {
            const type = String(attr(el, "type") || "text").toLowerCase();
            if (type === "checkbox" || type === "radio") out.checked = el.checked === true;
        }
        if (tag === "option") out.selected = el.selected === true;
        if (tag === "select" && typeof el.selectedIndex === "number") out.selected_index = el.selectedIndex;
        if (tag === "details" || tag === "dialog") out.open = el.open === true;
        const aria = ["aria-pressed", "aria-expanded", "aria-selected", "aria-checked"];
        for (let i = 0; i < aria.length; i++) {
            const v = attr(el, aria[i]);
            if (v !== null && v !== undefined) out[aria[i].slice(5)] = collapse(v);
        }
        return out;
    };
    const dialogs = () => {
        const first = [];
        let n = 0;
        try {
            const found = document.querySelectorAll
                ? document.querySelectorAll("dialog[open], [role=dialog]")
                : [];
            n = found.length;
            for (let i = 0; i < found.length && i < 5; i++) {
                first.push(describe(found[i]) || { role: "dialog", name: "" });
            }
        } catch (e) {
            return { count: 0, first: [], truncated: false, error: String(e) };
        }
        return { count: n, first: first, truncated: n > 5 };
    };
    const snapshot = () => ({
        url: location.href,
        title: document.title || "",
        focus: describe(document.activeElement),
        dialogs: dialogs(),
    });
    const delta = (before, after, stateBefore, stateAfter, mutations, submit) => {
        const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
        const facets = {
            focus: !same(before.focus, after.focus),
            target: !same(stateBefore, stateAfter),
            dialogs: !same(before.dialogs, after.dialogs),
            document: before.url !== after.url || before.title !== after.title,
            mutations: !!(mutations && mutations.changed === true),
            submit: !!(submit && submit.event_fired === true && submit.default_prevented !== true),
        };
        return {
            facets: facets,
            changed: facets.focus || facets.target || facets.dialogs || facets.document
                || facets.mutations || facets.submit,
        };
    };
    return { describe: describe, stateOf: stateOf, snapshot: snapshot, delta: delta };
})()`;

// A bounded count of mutations, so "the page changed something" is an observation
// rather than an inference. Sixty-four is a *reporting* cap, not a safety one: past
// it the answer says `capped` and `changed`, and stops counting. The observer is
// installed by the acting run and disconnected by the same run, before the answer
// is returned; it is not a durable watch and nothing is left behind on the page.
const MUTATION_WATCH = `(function () {
    const CAP = 64;
    const state = { available: typeof MutationObserver === "function", count: 0, capped: false, changed: false };
    let observer = null;
    if (state.available) {
        try {
            observer = new MutationObserver(function (records) {
                for (let i = 0; i < records.length; i++) {
                    if (state.count >= CAP) { state.capped = true; break; }
                    state.count += 1;
                }
                state.changed = state.count > 0;
            });
            observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
        } catch (e) {
            state.available = false;
            observer = null;
        }
    }
    state.stop = function () {
        if (observer) {
            try {
                const pending = observer.takeRecords ? observer.takeRecords() : [];
                for (let i = 0; i < pending.length; i++) {
                    if (state.count >= CAP) { state.capped = true; break; }
                    state.count += 1;
                }
                observer.disconnect();
            } catch (e) {
                // the count gathered so far stands
            }
            observer = null;
        }
        state.changed = state.count > 0;
        return { available: state.available, count: state.count, capped: state.capped, changed: state.changed };
    };
    return state;
})()`;

// A click that the page's own event loop handles: `HTMLElement.click()` is a
// synthesized, *untrusted* activation, not a person's mouse. It is enough for a
// button, a link and a checkbox; a widget that insists on trusted pointer events
// will not take it, and nothing here pretends otherwise. The answer reports the
// dispatch and the facts that changed across it — never that the click "worked".
function clickCode(entry, ref) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const observed = ${OBSERVED};
        const stateBefore = observed.stateOf(el);
        // A disabled control cannot be activated by a person either: the browser
        // does not dispatch a click on it. Saying so is the difference between
        // "unavailable" (nothing could be delivered) and "unchanged" (delivered,
        // and none of the observed facts differed yet).
        if (stateBefore && stateBefore.disabled) {
            return Object.assign({}, identity, {
                dispatched: false,
                outcome: "unavailable",
                reason: "disabled",
                observed: {
                    window: "same_task",
                    target: { before: stateBefore, after: stateBefore, changed: false },
                },
            });
        }
        if (typeof el.click !== "function") {
            return Object.assign({}, identity, {
                dispatched: false,
                outcome: "unavailable",
                reason: "not_clickable",
                observed: { window: "same_task" },
            });
        }
        if (typeof el.scrollIntoView === "function") {
            try {
                el.scrollIntoView({ block: "center", inline: "nearest" });
            } catch (e) {
                // a courtesy to a person watching, not the act
            }
        }
        // The observation starts here: after the courtesy scroll, immediately before
        // the activation, and it ends immediately after it.
        const before = observed.snapshot();
        const watcher = ${MUTATION_WATCH};
        el.click();
        const after = observed.snapshot();
        const stateAfter = observed.stateOf(el);
        const mutations = watcher.stop();
        const delta = observed.delta(before, after, stateBefore, stateAfter, mutations, null);
        return Object.assign({}, identity, {
            dispatched: true,
            outcome: delta.changed ? "changed" : "unchanged",
            observed: {
                window: "same_task",
                focus: { before: before.focus, after: after.focus, changed: delta.facets.focus },
                target: { before: stateBefore, after: stateAfter, changed: delta.facets.target },
                dialogs: {
                    before: before.dialogs,
                    after: after.dialogs,
                    appeared: after.dialogs.count > before.dialogs.count,
                    changed: delta.facets.dialogs,
                },
                document: {
                    url_before: before.url,
                    url_after: after.url,
                    title_before: before.title,
                    title_after: after.title,
                    changed: delta.facets.document,
                },
                mutations: mutations,
                facets: delta.facets,
            },
        });`,
    );
}

// Typing into a plain field is a value set and the events a page listens for. Typing
// into a rich editor is the browser's own editing command on the editor's selection:
// `insertText` delivers trusted `input` events, keeps the browser's undo stack and
// lets an editor such as Gmail's composer or a notebook cell see a change it knows
// how to adopt. The command is script-initiated but the events it fires are the
// browser's, and the answer reports which path ran rather than calling both "typing".
// Nothing here delivers a person's keystroke: a page that requires a trusted key
// event will not take this, and the answer says `method` and `event_trusted` instead
// of pretending otherwise.
//
// A ref may name the editing host itself or a wrapper whose subtree holds exactly one
// contenteditable: exactly one, because "first editor inside this box" is a guess that
// can edit a different cell than the caller meant. Selection is confined to that host,
// so the operation cannot rewrite a sibling editor.
//
// The answer reports `text_equal` against the *line text* (CRLF folded to LF, one
// trailing newline tolerated, because browsers represent a final break differently)
// read immediately after the command, and `connected`, whether the host is still in
// the document. That is the immediate state, not a promise about a later re-render,
// normalisation or save, and the value itself never comes back.
const TYPE_MAX_CHARS = 200000;

function typeCode(entry, ref, text) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    const literal = JSON.stringify(text);
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const text = ${literal};
        const tag = (el.localName || "").toLowerCase();
        const formField = tag === "input" || tag === "textarea";
        // The editing host: the named element itself, or the single contenteditable in
        // its subtree. Two editors in a wrapper is an ambiguous target, not a reason to
        // edit the first one.
        let host = el;
        let rich = el.isContentEditable === true;
        if (!formField && !rich) {
            let editors = [];
            try {
                editors = el.querySelectorAll ? Array.from(el.querySelectorAll('[contenteditable="true"]')) : [];
            } catch (e) {
                editors = [];
            }
            if (editors.length === 1) {
                host = editors[0];
                rich = true;
            } else if (editors.length > 1) {
                return Object.assign({}, identity, { error: "element ${label} holds " + editors.length + " contenteditable editors, so which one to edit is ambiguous; name one of them with its own ref from librewolf_structure" });
            }
        }
        if (!formField && !rich) {
            return Object.assign({}, identity, { error: "element ${label} is a " + tag + ", and type sets an input, a textarea or a contenteditable; this is none of them" });
        }
        const off = (node) => {
            if (node && typeof node.matches === "function") {
                try {
                    return node.matches(":disabled") === true;
                } catch (e) {
                    // fall through to the own property
                }
            }
            return !!node && node.disabled === true;
        };
        if (off(host) || (host.getAttribute && host.getAttribute("aria-disabled") === "true")) {
            return Object.assign({}, identity, { error: "element ${label} is disabled" });
        }
        if (host.readOnly === true || (host.getAttribute && host.getAttribute("aria-readonly") === "true")) {
            return Object.assign({}, identity, { error: "element ${label} is read-only, so nothing was set" });
        }
        if (typeof host.focus === "function") host.focus();

        if (formField) {
            host.value = text;
            if (typeof host.dispatchEvent === "function") {
                host.dispatchEvent(new Event("input", { bubbles: true }));
                host.dispatchEvent(new Event("change", { bubbles: true }));
            }
            return Object.assign({}, identity, {
                typed: text.length,
                lines: text.split(/\\r\\n?|\\n/).length,
                method: "value",
                comparison: "exact",
                text_equal: host.value === text,
                connected: host.isConnected !== false,
                focused: document.activeElement === host,
            });
        }

        const active = document.activeElement;
        const focused = active === host || host.contains(active) || (active && active.contains(host));
        if (!focused) {
            return Object.assign({}, identity, { error: "element ${label} could not take focus, so an editing command would go nowhere; it may be a wrapper or not focusable" });
        }

        const fold = (s) => String(s === undefined || s === null ? "" : s).replace(/\\r\\n?/g, "\\n").replace(/\\n$/, "");
        const readText = () => fold(host.innerText);
        const events = [];
        const onInput = (e) => {
            if (events.length < 4) {
                events.push({
                    type: String(e.type || ""),
                    inputType: String(e.inputType || ""),
                    trusted: e.isTrusted === true,
                });
            }
        };
        if (typeof host.addEventListener === "function") host.addEventListener("input", onInput, true);

        let method = "";
        let refused = null;
        try {
            const range = document.createRange();
            range.selectNodeContents(host);
            const selection = window.getSelection ? window.getSelection() : null;
            if (selection) {
                selection.removeAllRanges();
                selection.addRange(range);
            }
            let done = false;
            try {
                done = typeof document.execCommand === "function" && document.execCommand("insertText", false, text) === true;
            } catch (e) {
                done = false;
            }
            if (done) {
                method = "execCommand:insertText";
            } else {
                // The editing command was unavailable or declined. Fall back to a DOM
                // insertion confined to the same host. Ask the page first with a
                // cancelable beforeinput: an editor that handles the mutation itself
                // cancels it, and then this stops rather than writing over that editor.
                let allowed = true;
                if (typeof host.dispatchEvent === "function" && typeof InputEvent === "function") {
                    allowed = host.dispatchEvent(new InputEvent("beforeinput", {
                        inputType: "insertText",
                        data: text,
                        bubbles: true,
                        cancelable: true,
                        composed: true,
                    }));
                }
                if (!allowed) {
                    refused = "the editor canceled beforeinput, so nothing was inserted";
                } else {
                    let target = null;
                    try {
                        const selection = window.getSelection ? window.getSelection() : null;
                        const selected = selection && selection.rangeCount ? selection.getRangeAt(0) : null;
                        if (selected && host.contains(selected.startContainer) && host.contains(selected.endContainer)) {
                            target = selected;
                        } else {
                            target = document.createRange();
                            target.selectNodeContents(host);
                        }
                        target.deleteContents();
                        const fragment = document.createDocumentFragment();
                        const lines = text.split(/\\r\\n?|\\n/);
                        for (let i = 0; i < lines.length; i++) {
                            if (i > 0) fragment.appendChild(document.createElement("br"));
                            fragment.appendChild(document.createTextNode(lines[i]));
                        }
                        const last = fragment.lastChild;
                        target.insertNode(fragment);
                        if (last) {
                            const after = document.createRange();
                            after.setStartAfter(last);
                            after.collapse(true);
                            if (selection) {
                                selection.removeAllRanges();
                                selection.addRange(after);
                            }
                        }
                        method = "dom-range";
                        if (typeof host.dispatchEvent === "function" && typeof InputEvent === "function") {
                            host.dispatchEvent(new InputEvent("input", {
                                inputType: "insertText",
                                data: text,
                                bubbles: true,
                                composed: true,
                            }));
                        } else if (typeof host.dispatchEvent === "function") {
                            host.dispatchEvent(new Event("input", { bubbles: true }));
                        }
                    } catch (e) {
                        refused = "the DOM insertion failed: " + String(e);
                    }
                }
            }
        } finally {
            if (typeof host.removeEventListener === "function") host.removeEventListener("input", onInput, true);
        }
        if (refused) {
            return Object.assign({}, identity, { error: refused });
        }
        return Object.assign({}, identity, {
            typed: text.length,
            lines: text.split(/\\r\\n?|\\n/).length,
            method: method,
            comparison: "line-text",
            text_equal: readText() === fold(text),
            connected: host.isConnected !== false,
            focused: document.activeElement === host || host.contains(document.activeElement),
            events: events,
        });`,
    );
}

// ---- keys, and what a synthetic key can honestly be --------------------------
//
// `librewolf_key` dispatches KeyboardEvents and nothing more. In a WebExtension
// there is no way to make the browser treat them as a person's input: every one is
// `isTrusted === false`, so an editor that insists on trusted input will ignore it.
// The answer says `synthetic: true` and `event_trusted: false` every time, and
// `effect: "not_observed"` unless the target's own text actually moved — a
// `default_prevented` event proves a listener ran, not that an editor accepted the
// key. A caller who needs a real keystroke needs the desktop, not this verb.
//
// A chord is one keydown/keypress/keyup pair with the modifier flags set. No separate
// modifier keydown/keyup is dispatched, so a page that tracks a modifier key as a
// keydown of its own will not see one. That limitation is in the answer's note too.

const NAMED_KEYS = {
    return: ["Enter", "Enter", 13],
    enter: ["Enter", "Enter", 13],
    escape: ["Escape", "Escape", 27],
    esc: ["Escape", "Escape", 27],
    tab: ["Tab", "Tab", 9],
    backspace: ["Backspace", "Backspace", 8],
    delete: ["Delete", "Delete", 46],
    del: ["Delete", "Delete", 46],
    insert: ["Insert", "Insert", 45],
    space: [" ", "Space", 32],
    arrowleft: ["ArrowLeft", "ArrowLeft", 37],
    left: ["ArrowLeft", "ArrowLeft", 37],
    arrowup: ["ArrowUp", "ArrowUp", 38],
    up: ["ArrowUp", "ArrowUp", 38],
    arrowright: ["ArrowRight", "ArrowRight", 39],
    right: ["ArrowRight", "ArrowRight", 39],
    arrowdown: ["ArrowDown", "ArrowDown", 40],
    down: ["ArrowDown", "ArrowDown", 40],
    home: ["Home", "Home", 36],
    end: ["End", "End", 35],
    pageup: ["PageUp", "PageUp", 33],
    pgup: ["PageUp", "PageUp", 33],
    pagedown: ["PageDown", "PageDown", 34],
    pgdn: ["PageDown", "PageDown", 34],
    contextmenu: ["ContextMenu", "ContextMenu", 93],
};
for (let i = 1; i <= 12; i++) NAMED_KEYS["f" + i] = ["F" + i, "F" + i, 111 + i];

// name: [code, keyCode, unshifted, shifted]
const PUNCTUATION = {
    period: ["Period", 190, ".", ">"],
    comma: ["Comma", 188, ",", "<"],
    slash: ["Slash", 191, "/", "?"],
    backslash: ["Backslash", 220, "\\", "|"],
    semicolon: ["Semicolon", 186, ";", ":"],
    quote: ["Quote", 222, "'", "\""],
    bracketleft: ["BracketLeft", 219, "[", "{"],
    bracketright: ["BracketRight", 221, "]", "}"],
    minus: ["Minus", 189, "-", "_"],
    equal: ["Equal", 187, "=", "+"],
    backquote: ["Backquote", 192, "`", "~"],
};

const MOD_ALIASES = {
    ctrl: "ctrl", control: "ctrl", shift: "shift", alt: "alt",
    meta: "meta", cmd: "meta", command: "meta", super: "meta", win: "meta", logo: "meta",
    altgr: "altgr",
};

/// The modifiers as keyboard flags. Unknown names are refused rather than dropped:
/// a silently ignored `controll` would send a plain key where a chord was meant.
function normalizeMods(mods) {
    if (mods === undefined || mods === null) return [];
    if (!Array.isArray(mods)) return null;
    const out = [];
    for (const raw of mods) {
        if (typeof raw !== "string") return null;
        const word = MOD_ALIASES[raw.toLowerCase()];
        if (!word) return null;
        if (word === "altgr") {
            if (!out.includes("ctrl")) out.push("ctrl");
            if (!out.includes("alt")) out.push("alt");
        } else if (!out.includes(word)) {
            out.push(word);
        }
    }
    return out;
}

/// Resolve one key name to the fields a KeyboardEvent carries. A name is a single
/// character (`a`, `7`, `?`), a punctuation word (`period`), or a named key
/// (`Return`, `Escape`, `ArrowLeft`, `F1`). Anything else is refused: guessing would
/// dispatch a key the caller did not ask for.
function keySpec(name, mods) {
    const lower = String(name).toLowerCase();
    const shift = mods.includes("shift");
    if (Object.prototype.hasOwnProperty.call(NAMED_KEYS, lower)) {
        const [key, code, keyCode] = NAMED_KEYS[lower];
        return { key: key, code: code, keyCode: keyCode, charCode: key === "Enter" ? 13 : (key === " " ? 32 : 0), keypress: key === "Enter" || key === " " };
    }
    if (Object.prototype.hasOwnProperty.call(PUNCTUATION, lower)) {
        const [code, keyCode, plain, shifted] = PUNCTUATION[lower];
        const ch = shift ? shifted : plain;
        return { key: ch, code: code, keyCode: keyCode, charCode: ch.charCodeAt(0), keypress: true };
    }
    if (String(name).length === 1) {
        const ch = String(name);
        if (/[a-zA-Z]/.test(ch)) {
            const upper = ch.toUpperCase();
            return {
                key: shift ? upper : upper.toLowerCase(),
                code: "Key" + upper,
                keyCode: upper.charCodeAt(0),
                charCode: (shift ? upper : upper.toLowerCase()).charCodeAt(0),
                keypress: true,
            };
        }
        if (/[0-9]/.test(ch)) {
            const shifted = ")!@#$%^&*("[Number(ch)];
            return {
                key: shift ? shifted : ch,
                code: "Digit" + ch,
                keyCode: 48 + Number(ch),
                charCode: (shift ? shifted : ch).charCodeAt(0),
                keypress: true,
            };
        }
        // A shifted digit is a character of its own ("!"), and a caller naming it
        // should get the Shift flag a page would see with a person's key.
        if (")!@#$%^&*(".includes(ch)) {
            const digit = ")!@#$%^&*(".indexOf(ch);
            if (!mods.includes("shift")) mods.push("shift");
            return {
                key: ch,
                code: "Digit" + digit,
                keyCode: 48 + digit,
                charCode: ch.charCodeAt(0),
                keypress: true,
            };
        }
        for (const [word, [code, keyCode, plain, shifted]] of Object.entries(PUNCTUATION)) {
            if (ch === plain || ch === shifted) {
                const useShift = shift || ch === shifted;
                if (useShift && !mods.includes("shift")) mods.push("shift");
                return {
                    key: useShift ? shifted : plain,
                    code: code,
                    keyCode: keyCode,
                    charCode: (useShift ? shifted : plain).charCodeAt(0),
                    keypress: true,
                };
            }
        }
    }
    return null;
}

/// The page half. `spec` is already resolved; nothing here guesses a key name, and
/// nothing here claims a trusted event. With a ref, the target must already hold the
/// focus unless `focus_first` is set — sending a chord to an element the keyboard is
/// not aimed at is the mistake this refusal exists to prevent. Without a ref the
/// target is whatever the page has focused, and a page with nothing focused refuses.
function keyCode(entry, ref, spec) {
    const literal = JSON.stringify(spec);
    const preamble = ref
        ? `${refLookup(ref.index, "e" + (ref.index + 1) + "-" + ref.snapshot, ref.snapshot)}        let target = el;`
        : `        let target = document.activeElement;
        if (!target || target === document.body || target === document.documentElement) {
            return Object.assign({}, identity, { error: "nothing is focused in the page, so there is no target for a key" });
        }`;
    return actionCode(
        entry,
        `${preamble}
        const spec = ${literal};
        const active = document.activeElement;
        // Focus belongs to the target when it IS the target, when the target is a
        // wrapper and focus is inside it, or when the focused element is the
        // contenteditable editing host that contains the target. The document body
        // contains everything; it is not a target and must not stand in for one.
        const holds = (a, b) => !!a && !!b && (a === b || b.contains(a) || (a.contains(b) && a.isContentEditable === true));
        if (!holds(active, target)) {
            if (spec.focus_first !== true) {
                return Object.assign({}, identity, { error: "the key target is not the focused element; click it first, or pass focus_first: true to focus it here" });
            }
            if (typeof target.focus === "function") target.focus();
        }
        const now = document.activeElement;
        if (!holds(now, target)) {
            return Object.assign({}, identity, { error: "the key target could not take focus; it may be a wrapper rather than the editable control, so the key would go elsewhere" });
        }
        // Dispatch to what the page actually focused when it is the target or its
        // editing host: a wrapper's own key listeners still see the event as it bubbles.
        const sink = now && now !== document.body && now !== document.documentElement && holds(now, target) ? now : target;
        const readable = (node) => {
            if (!node) return null;
            const t = (node.localName || "").toLowerCase();
            if (t === "input" || t === "textarea") return String(node.value === undefined || node.value === null ? "" : node.value);
            if (node.isContentEditable === true) return String(node.innerText === undefined || node.innerText === null ? "" : node.innerText);
            return null;
        };
        const before = readable(sink);
        const make = (type) => {
            const init = {
                key: spec.key,
                code: spec.code,
                location: 0,
                repeat: false,
                bubbles: true,
                cancelable: type !== "keyup",
                composed: true,
                ctrlKey: spec.mods.indexOf("ctrl") >= 0,
                shiftKey: spec.mods.indexOf("shift") >= 0,
                altKey: spec.mods.indexOf("alt") >= 0,
                metaKey: spec.mods.indexOf("meta") >= 0,
            };
            const event = new KeyboardEvent(type, init);
            // Legacy fields are not in KeyboardEventInit on every engine; an editor
            // that reads keyCode/which (rather than key/code) still gets the number.
            try {
                Object.defineProperty(event, "keyCode", { get: () => spec.keyCode });
                Object.defineProperty(event, "which", { get: () => spec.keyCode });
                Object.defineProperty(event, "charCode", { get: () => (type === "keypress" ? spec.charCode : 0) });
            } catch (e) {
                // The init dict's own fields remain; nothing is claimed about keyCode.
            }
            return event;
        };
        const counts = { keydown: 0, keypress: 0, keyup: 0 };
        let prevented = false;
        for (let i = 0; i < spec.repeat; i++) {
            if (typeof sink.dispatchEvent !== "function") {
                return Object.assign({}, identity, { error: "the key target cannot receive events" });
            }
            const down = make("keydown");
            if (sink.dispatchEvent(down) === false) prevented = true;
            counts.keydown += 1;
            if (!prevented && spec.keypress) {
                const press = make("keypress");
                if (sink.dispatchEvent(press) === false) prevented = true;
                counts.keypress += 1;
            }
            sink.dispatchEvent(make("keyup"));
            counts.keyup += 1;
        }
        const after = readable(sink);
        const changed = before === null || after === null ? null : before !== after;
        return Object.assign({}, identity, {
            dispatched: true,
            synthetic: true,
            event_trusted: false,
            key: spec.key,
            code: spec.code,
            mods: spec.mods,
            repeat: spec.repeat,
            keydown: counts.keydown,
            keypress: counts.keypress,
            keyup: counts.keyup,
            default_prevented: prevented,
            text_changed: changed,
            effect: changed === true ? "text_changed" : "not_observed",
            target: {
                ref: ${ref ? JSON.stringify("e" + (ref.index + 1) + "-" + ref.snapshot) : "null"},
                tag: String((target.localName || "").toLowerCase()),
                focused: true,
            },
            connected: target.isConnected !== false,
            key_note: "synthetic KeyboardEvents (isTrusted false): no person's keystroke was delivered, no separate modifier key events were sent, and a page that requires trusted input will ignore them; default_prevented means a listener canceled the event, not that an editor accepted the key",
        });`,
    );
}

// Selection is not typing: a <select>'s popup is not clickable by ref, and its chosen
// option is form data. The caller names which option(s) it means — exactly one of index,
// value or label per selector, so there is no precedence to get wrong. `option` is for a
// single select; `options` is the DESIRED SET for a multiple select: it REPLACES the
// selection, and an empty options clears it entirely. A selection already in place is a
// no-op and dispatches nothing. The answer is read back from the LIVE options after the
// page's handlers ran, and if the page swapped its option list out under the action the
// answer is refused rather than claiming a selection by index — indexes point at
// different options once the list changes.
function selectCode(entry, ref, spec) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    const literal = JSON.stringify(spec);
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const spec = ${literal};
        const tag = (el.localName || "").toLowerCase();
        if (tag !== "select") {
            return Object.assign({}, identity, { error: "element ${label} is a " + tag + ", and select only sets a <select>" });
        }
        // The EFFECTIVE state, as a person experiences it: :disabled sees a disabled
        // fieldset, the own property does not.
        const off = (node) => {
            if (node && typeof node.matches === "function") {
                try {
                    return node.matches(":disabled") === true;
                } catch (e) {
                    // fall through to the own property
                }
            }
            return !!node && node.disabled === true;
        };
        if (off(el)) {
            return Object.assign({}, identity, { error: "element ${label} is disabled" });
        }
        const live = () => Array.from(el.options || []);
        const textOf = (o) => String(o.text === undefined || o.text === null ? "" : o.text).replace(/\\s+/g, " ").trim().slice(0, 120);
        const valueOf = (o) => String(o.value === undefined || o.value === null ? "" : o.value);
        const selectedNow = (list) => {
            const out = [];
            for (let i = 0; i < list.length; i++) if (list[i] && list[i].selected === true) out.push(i);
            return out;
        };
        const sameSet = (x, y) => x.length === y.length && x.every((v, i) => v === y[i]);
        // One option list's identity: values, labels and disabled-ness, in order. Two lists
        // with the same signature hold the same options in the same places, so an index
        // means the same option in both.
        const signature = (list) => JSON.stringify(list.map((o) => [valueOf(o), textOf(o), off(o)]));
        const multiple = el.multiple === true;
        if (spec.many !== multiple) {
            return Object.assign({}, identity, {
                error: multiple
                    ? "this is a <select multiple>, and select needs options for it, not option"
                    : "this is a single <select>, and select needs option for it, not options",
            });
        }
        const opts = live();
        const candOf = (list, pred) => {
            const out = [];
            for (let i = 0; i < list.length; i++) if (pred(list[i])) out.push({ index: i, label: textOf(list[i]) });
            return out;
        };
        const listed = (m) => {
            const shown = m.slice(0, 10).map((c) => "[" + c.index + "] " + JSON.stringify(c.label)).join(", ");
            return shown + (m.length > 10 ? ", and " + (m.length - 10) + " more" : "");
        };
        const resolve = (sel, list) => {
            if (typeof sel.index === "number") {
                if (sel.index < 0 || sel.index >= list.length) {
                    return { error: "no option at index " + sel.index + "; this select has " + list.length };
                }
                return { index: sel.index };
            }
            if (typeof sel.value === "string") {
                const m = candOf(list, (o) => valueOf(o) === sel.value);
                if (m.length === 1) return { index: m[0].index };
                if (m.length === 0) return { error: "no option with value " + JSON.stringify(sel.value) };
                return { error: "value " + JSON.stringify(sel.value) + " matches " + m.length + " options: " + listed(m) };
            }
            const want = String(sel.label === undefined || sel.label === null ? "" : sel.label).replace(/\\s+/g, " ").trim();
            const m = candOf(list, (o) => textOf(o) === want);
            if (m.length === 1) return { index: m[0].index };
            if (m.length === 0) return { error: "no option labelled " + JSON.stringify(want) };
            return { error: "label " + JSON.stringify(want) + " matches " + m.length + " options: " + listed(m) };
        };
        const resolved = [];
        for (let i = 0; i < spec.selectors.length; i++) {
            const r = resolve(spec.selectors[i], opts);
            if (r.error) return Object.assign({}, identity, { error: "select: " + r.error });
            resolved.push(r.index);
        }
        // A disabled option, or one in a disabled optgroup, cannot be chosen by a person.
        // Refused BEFORE anything is mutated, not set and then explained.
        for (let i = 0; i < resolved.length; i++) {
            const o = opts[resolved[i]];
            if (off(o)) {
                return Object.assign({}, identity, { error: "option [" + resolved[i] + "] " + JSON.stringify(textOf(o)) + " is disabled, so it cannot be selected" });
            }
            const group = o && o.parentNode;
            if (group && String(group.localName || "").toLowerCase() === "optgroup" && off(group)) {
                return Object.assign({}, identity, { error: "option [" + resolved[i] + "] " + JSON.stringify(textOf(o)) + " is in a disabled optgroup, so it cannot be selected" });
            }
        }
        const desired = Array.from(new Set(resolved)).sort((a, b) => a - b);
        const before = selectedNow(opts);
        if (sameSet(before, desired)) {
            // Already the desired set. Nothing is mutated and NOTHING is dispatched: a
            // no-op repeat must not fire the page's own change handlers.
            return Object.assign({}, identity, {
                selected: before.map((i) => ({ index: i, label: textOf(opts[i]) })),
                changed: false,
                reached: true,
            });
        }
        const sigBefore = signature(opts);
        for (let i = 0; i < opts.length; i++) {
            opts[i].selected = multiple ? desired.indexOf(i) !== -1 : i === desired[0];
        }
        if (typeof el.dispatchEvent === "function") {
            el.dispatchEvent(new Event("input", { bubbles: true }));
            el.dispatchEvent(new Event("change", { bubbles: true }));
        }
        // Re-read the element and its LIVE options: a handler may have replaced the options
        // or torn the select out, and the list captured before them would then lie.
        if (el.isConnected === false) {
            return Object.assign({}, identity, { error: "the select left the document while the selection was being applied; the action may have happened, so this is an answer refused, not an action undone" });
        }
        const after = live();
        if (signature(after) !== sigBefore) {
            return Object.assign({}, identity, { error: "the page replaced the select's options while the selection was being applied, so no option can be named by index any more; the action may have happened, so this is an answer refused, not an action undone" });
        }
        // Re-resolve the ORIGINAL selectors against the fresh list. A value or label that
        // now matches nothing — or matches more than one — is not the option that was asked
        // for, whatever index it sits at.
        const resolved2 = [];
        for (let i = 0; i < spec.selectors.length; i++) {
            const r = resolve(spec.selectors[i], after);
            if (r.error) {
                return Object.assign({}, identity, { error: "select: " + r.error + " (the options do not hold what was asked for after the page's handlers ran)" });
            }
            resolved2.push(r.index);
        }
        const desired2 = Array.from(new Set(resolved2)).sort((a, b) => a - b);
        const got = selectedNow(after);
        return Object.assign({}, identity, {
            selected: got.map((i) => ({ index: i, label: textOf(after[i]) })),
            // changed is an OBSERVED fact — the selection the page now holds differs from
            // the one it held before this call — exactly as set_checked reports it, never a
            // report of having tried.
            changed: !sameSet(before, got),
            reached: sameSet(got, desired2),
        });
`,
    );
}

// Desired state, not a toggle: "make this checked" is idempotent, "flip it" is not, and a
// page that re-renders can leave a toggle ambiguous. A radio cannot be unchecked by
// interaction, so `checked: false` on one is refused rather than faked. The state is read
// back from the element after the page's own handler ran, and a control that left the
// document says so rather than claiming reached.
function setCheckedCode(entry, ref, checked) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    const want = checked === true ? "true" : "false";
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const tag = (el.localName || "").toLowerCase();
        if (tag !== "input") {
            return Object.assign({}, identity, { error: "element ${label} is a " + tag + ", and set_checked only works on a checkbox or a radio" });
        }
        const type = (el.getAttribute("type") || "text").toLowerCase();
        if (type !== "checkbox" && type !== "radio") {
            return Object.assign({}, identity, { error: "element ${label} is an input:" + type + ", and set_checked only works on a checkbox or a radio" });
        }
        const off = (node) => {
            if (node && typeof node.matches === "function") {
                try {
                    return node.matches(":disabled") === true;
                } catch (e) {
                    // fall through to the own property
                }
            }
            return !!node && node.disabled === true;
        };
        if (off(el)) {
            return Object.assign({}, identity, { error: "element ${label} is disabled" });
        }
        const want = ${want};
        if (type === "radio" && want === false) {
            return Object.assign({}, identity, { error: "a radio cannot be unchecked by interaction; name the radio you want selected instead" });
        }
        const before = el.checked === true;
        if (before !== want && typeof el.click === "function") el.click();
        if (el.isConnected === false) {
            return Object.assign({}, identity, { error: "the control left the document while it was being set; the page may already have changed, so this is an answer refused, not an action undone" });
        }
        const after = el.checked === true;
        return Object.assign({}, identity, { kind: type, checked: after, reached: after === want, changed: before !== after, connected: el.isConnected !== false });
`,
    );
}

// Submitting is its own act, not a click that might find a submit control: requestSubmit
// runs the form's constraint validation and fires the submit event, where submit() would
// bypass both. The answer is observed across the dispatch, with one-shot listeners the
// act itself removes: whether a submit event fired, whether a page handler cancelled its
// default, and how many invalid events the form's own validation raised. A validation
// refusal is `unavailable` (the submit was never delivered); a prevented default is
// `blocked` (it was delivered and the page said no). Whether a form that did submit then
// navigated is not observed — that is a different document, and the bridge ends the
// attachment on it.
function submitCode(entry, ref) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const tag = (el.localName || "").toLowerCase();
        if (tag !== "form") {
            return Object.assign({}, identity, { error: "element ${label} is a " + tag + ", and submit only submits a <form>" });
        }
        if (typeof el.requestSubmit !== "function") {
            return Object.assign({}, identity, {
                dispatched: false,
                outcome: "unavailable",
                reason: "no_request_submit",
                observed: { window: "same_task" },
            });
        }
        const observed = ${OBSERVED};
        const before = observed.snapshot();
        const stateBefore = observed.stateOf(el);
        const watcher = ${MUTATION_WATCH};
        let submitEvent = null;
        let invalidEvents = 0;
        const onSubmit = (ev) => { submitEvent = ev; };
        const onInvalid = () => { invalidEvents += 1; };
        if (typeof el.addEventListener === "function") {
            el.addEventListener("submit", onSubmit, false);
            // invalid does not bubble; a capturing listener on the form sees it.
            el.addEventListener("invalid", onInvalid, true);
        }
        let threw = null;
        try {
            el.requestSubmit();
        } catch (e) {
            threw = String(e);
        }
        if (typeof el.removeEventListener === "function") {
            el.removeEventListener("submit", onSubmit, false);
            el.removeEventListener("invalid", onInvalid, true);
        }
        const after = observed.snapshot();
        const stateAfter = observed.stateOf(el);
        const mutations = watcher.stop();
        const submit = {
            event_fired: submitEvent !== null,
            default_prevented: submitEvent ? submitEvent.defaultPrevented === true : null,
            invalid_events: invalidEvents,
            navigation_possible: submitEvent ? submitEvent.defaultPrevented !== true : false,
        };
        const delta = observed.delta(before, after, stateBefore, stateAfter, mutations, submit);
        const out = Object.assign({}, identity, {
            dispatched: threw === null && !(invalidEvents > 0 && submitEvent === null),
            outcome: delta.changed ? "changed" : "unchanged",
            observed: {
                window: "same_task",
                focus: { before: before.focus, after: after.focus, changed: delta.facets.focus },
                target: { before: stateBefore, after: stateAfter, changed: delta.facets.target },
                dialogs: {
                    before: before.dialogs,
                    after: after.dialogs,
                    appeared: after.dialogs.count > before.dialogs.count,
                    changed: delta.facets.dialogs,
                },
                document: {
                    url_before: before.url,
                    url_after: after.url,
                    title_before: before.title,
                    title_after: after.title,
                    changed: delta.facets.document,
                },
                mutations: mutations,
                submit: submit,
                facets: delta.facets,
            },
        });
        if (threw !== null) {
            out.dispatched = false;
            out.outcome = "unavailable";
            out.reason = "request_submit_threw";
        } else if (invalidEvents > 0 && submitEvent === null) {
            // The form's own validation refused it: no submit event, no navigation.
            out.dispatched = false;
            out.outcome = "unavailable";
            out.reason = "constraint_validation";
        } else if (submitEvent && submitEvent.defaultPrevented === true && !delta.changed) {
            // Delivered, and a page handler said no. If it also changed something,
            // "changed" is the stronger, first observation; 'default_prevented' says
            // the rest either way.
            out.outcome = "blocked";
            out.reason = "submit_handler_prevented";
        } else if (!submitEvent) {
            out.outcome = "unchanged";
            out.reason = "no_submit_event";
        }
        return out;
`,
    );
}

function scrollCode(entry, ref, dy, dx) {
    const body =
        ref === null
            ? `        window.scrollBy({ top: ${dy}, left: ${dx}, behavior: "instant" });
        return Object.assign({}, identity, { scrolled: true });`
            : `${refLookup(ref.index, "e" + (ref.index + 1) + "-" + ref.snapshot, ref.snapshot)}        if (typeof el.scrollBy !== "function") {
            return Object.assign({}, identity, { error: "element e${ref.index + 1}-${ref.snapshot} cannot be scrolled" });
        }
        el.scrollBy({ top: ${dy}, left: ${dx}, behavior: "instant" });
        return Object.assign({}, identity, { scrolled: true });`;
    return actionCode(entry, body);
}

/// The target is resolved and checked *here*, against the document this request
/// names, and nothing navigates in this run: the background moves the tab after
/// the answer is sent.
/// The address one ref names: a link's `href`, or an element's `src`/`currentSrc` (an
/// image, a media element, a download link). The page resolves it to an absolute URL and
/// refuses anything that is not http(s) on the document's own origin — so the download's own
/// origin check is made here as well as in the background. What crosses back is the address
/// and nothing of the element.
function downloadTargetCode(entry, ref) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const raw = (typeof el.href === "string" && el.href)
            || (typeof el.currentSrc === "string" && el.currentSrc)
            || (typeof el.src === "string" && el.src)
            || (el.getAttribute && el.getAttribute("src"))
            || "";
        if (!raw) {
            return Object.assign({}, identity, { error: "element ${label} is a " + ((el.localName || "").toLowerCase()) + " with no href or src, so there is nothing to download from it" });
        }
        let target;
        try {
            target = new URL(raw, location.href);
        } catch (e) {
            return Object.assign({}, identity, { error: "element ${label} carries an address that cannot be resolved" });
        }
        if (target.protocol !== "http:" && target.protocol !== "https:") {
            return Object.assign({}, identity, { error: "element ${label} points at a " + target.protocol + " address; only http(s) is downloaded" });
        }
        // Credentials embedded in an address are not part of an origin, so the origin check
        // below would let them through; a download would send them and write them into the
        // browser's own download record. Refused for the same reason a foreign origin is.
        if (target.username || target.password) {
            return Object.assign({}, identity, { error: "element ${label} carries a username or password in its address; a download is refused rather than sending credentials the browser would record" });
        }
        if (target.origin !== new URL(location.href).origin) {
            return Object.assign({}, identity, { error: "element ${label} points at another origin (" + target.origin + "); a download is requested with this browser\\'s own cookies, so only the enabled tab\\'s own origin is used" });
        }
        return Object.assign({}, identity, { url: target.href });`,
    );
}

/// The ref's element, scrolled into view when `scroll` is true, and the rectangle that is
/// actually visible: the element's own border box clipped to the viewport, in whole CSS
/// pixels. The same run says whether another element is drawn over it, because a crop of an
/// occluded target is a picture of the occluder under the target's name.
///
/// Occlusion is sampled on a 5x5 grid inside the clipped rectangle, and the centre must be
/// the target (or one of its descendants) or nothing is captured. `pointer-events: none`
/// makes hit-testing unable to see the element at all, so there the check is reported as
/// `null` instead of being faked either way. Nothing about the page's text is read.
function targetRectCode(entry, ref, scroll) {
    const label = "e" + (ref.index + 1) + "-" + ref.snapshot;
    return actionCode(
        entry,
        `${refLookup(ref.index, label, ref.snapshot)}        const where = ${JSON.stringify(label)};
        const style = window.getComputedStyle(el);
        if (!style || style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse" || Number(style.opacity) === 0) {
            return Object.assign({}, identity, { error: "element " + where + " is not rendered (display, visibility or opacity), so there is no rectangle to capture; take a fresh outline" });
        }
        const before = el.getBoundingClientRect();
        if (!(before.width > 0) || !(before.height > 0)) {
            return Object.assign({}, identity, { error: "element " + where + " has no area on screen, so there is nothing to capture" });
        }
        if (${scroll === true} && typeof el.scrollIntoView === "function") {
            // A target taller than the viewport is aligned to its top so that its first
            // screenful is what is captured; anything smaller is centred.
            el.scrollIntoView({ block: before.height > window.innerHeight ? "start" : "center", inline: "center", behavior: "instant" });
        }
        const r = el.getBoundingClientRect();
        const vw = window.innerWidth;
        const vh = window.innerHeight;
        const left = Math.max(0, r.left);
        const top = Math.max(0, r.top);
        const right = Math.min(vw, r.right);
        const bottom = Math.min(vh, r.bottom);
        const x = Math.max(0, Math.floor(left));
        const y = Math.max(0, Math.floor(top));
        const w = Math.min(vw, Math.ceil(right)) - x;
        const h = Math.min(vh, Math.ceil(bottom)) - y;
        if (!(right > left) || !(bottom > top) || w < 1 || h < 1) {
            return Object.assign({}, identity, { error: "element " + where + " is outside the viewport after scrolling (its rectangle is " + Math.round(r.left) + "," + Math.round(r.top) + " " + Math.round(r.width) + "x" + Math.round(r.height) + ", and the viewport is " + vw + "x" + vh + " CSS pixels); nothing was captured" });
        }
        const pointer = style.pointerEvents;
        let hits = 0;
        let total = 0;
        let cover = "";
        if (pointer !== "none") {
            for (let i = 0; i < 5; i += 1) {
                for (let j = 0; j < 5; j += 1) {
                    const px = Math.min(vw - 1, Math.max(0, x + (w * (i + 0.5)) / 5));
                    const py = Math.min(vh - 1, Math.max(0, y + (h * (j + 0.5)) / 5));
                    const hit = document.elementFromPoint(px, py);
                    total += 1;
                    if (hit && (hit === el || el.contains(hit))) hits += 1;
                    else if (!cover && hit) cover = String(hit.localName || "another element");
                }
            }
            const cx = Math.min(vw - 1, Math.max(0, x + w / 2));
            const cy = Math.min(vh - 1, Math.max(0, y + h / 2));
            const centre = document.elementFromPoint(cx, cy);
            if (!centre || !(centre === el || el.contains(centre))) {
                return Object.assign({}, identity, { error: "element " + where + " is covered at its centre by " + (centre ? String(centre.localName || "another element") : "nothing hit-testable") + (cover && cover !== (centre && centre.localName) ? " (the sampled points are covered by " + cover + ")" : "") + "; the crop would be of that, not of the target, so nothing was captured — close the overlay or capture the whole viewport instead" });
            }
        }
        return Object.assign({}, identity, {
            rect: { x: x, y: y, w: w, h: h },
            viewport: { width: vw, height: vh, dpr: window.devicePixelRatio || 1 },
            occluded: pointer === "none" ? null : hits < total,
            visible_fraction: pointer === "none" ? null : hits / total,
        });`,
    );
}

/// What the tab's viewport is, as CSS pixels, so a region can be checked against it before
/// anything is cropped. `devicePixelRatio` comes along as the page's own report; the crop
/// measures the bitmap instead of trusting it.
function viewportCode() {
    return `(() => {
        const identity = ${IDENTITY};
        try {
            return Object.assign({}, identity, {
                width: window.innerWidth,
                height: window.innerHeight,
                dpr: window.devicePixelRatio || 1,
            });
        } catch (e) {
            return Object.assign({}, identity, { error: String(e) });
        }
    })()`;
}

/// A region argument, checked the same way the host checks it: `{x, y, w, h}` of whole CSS
/// pixels, `x`/`y` non-negative, `w`/`h` at least one. Anything else is an error object and
/// never becomes a region — the host refuses the same shapes, and this half does not rely on
/// having been handed a good one.
function regionOf(v) {
    if (v === undefined || v === null) return null;
    if (typeof v !== "object" || Array.isArray(v)) {
        return { error: "region must be an object {x, y, w, h} of CSS pixels; nothing was captured" };
    }
    const nums = ["x", "y", "w", "h"].map((k) => Number(v[k]));
    if (!nums.every((n) => Number.isInteger(n))) {
        return { error: "region.x, region.y, region.w and region.h must all be whole numbers of CSS pixels; nothing was captured" };
    }
    const x = nums[0];
    const y = nums[1];
    const w = nums[2];
    const h = nums[3];
    if (x < 0 || y < 0) return { error: "region.x and region.y must be non-negative; nothing was captured" };
    if (w < 1 || h < 1) return { error: "region.w and region.h must be at least one pixel; nothing was captured" };
    if (w > 20000 || h > 20000) {
        return { error: "region.w and region.h must be at most 20000 pixels; nothing was captured" };
    }
    return { x: x, y: y, w: w, h: h };
}

/// Crop a captured PNG data URL to `region` CSS pixels, measured against `viewport`: the
/// viewport's size in CSS pixels and the page's `devicePixelRatio`.
///
/// The drawing is the browser's — an `OffscreenCanvas` and an image bitmap — so the pixels are
/// decoded by the same engine that produced them. The scale is MEASURED from the decoded
/// bitmap against the viewport rather than assumed to be `dpr`: `captureVisibleTab` can return
/// a bitmap rounded to whole device pixels, and fractional scaling or zoom can make its size
/// differ from `innerWidth * devicePixelRatio`. Using `dpr` there crops the wrong rectangle, or
/// past the edge of the bitmap. A browser without these APIs is refused rather than handed the
/// whole viewport under a region's name.
async function cropPng(dataUrl, region, viewport) {
    if (typeof createImageBitmap !== "function" || typeof OffscreenCanvas !== "function") {
        return { error: "this browser cannot crop a capture (no createImageBitmap or OffscreenCanvas), so a region cannot be honoured here; nothing is returned rather than the whole viewport under a region's name" };
    }
    const vw = Number(viewport && viewport.width);
    const vh = Number(viewport && viewport.height);
    if (!Number.isFinite(vw) || !Number.isFinite(vh) || vw < 1 || vh < 1) {
        return { error: "the viewport the crop is measured against is not a size; nothing is returned" };
    }
    if (region.x + region.w > vw || region.y + region.h > vh) {
        return { error: "the region " + region.x + "," + region.y + " " + region.w + "x" + region.h + " does not fit the viewport (" + vw + "x" + vh + " CSS pixels); nothing is returned" };
    }
    try {
        const blob = await (await fetch(dataUrl)).blob();
        const bitmap = await createImageBitmap(blob);
        if (!(bitmap.width > 0) || !(bitmap.height > 0)) {
            return { error: "the captured bitmap has no pixels; nothing is returned" };
        }
        // MEASURED, per axis: rounding and fractional scaling can differ between them.
        const scaleX = bitmap.width / vw;
        const scaleY = bitmap.height / vh;
        // A bitmap that is not roughly the viewport's shape is not a picture of the viewport,
        // and a crop of it would be of an unknown rectangle. Refuse rather than guess.
        if (Math.abs(scaleX - scaleY) > Math.max(0.02, 2 / Math.max(vw, vh))) {
            return { error: "the captured bitmap (" + bitmap.width + "x" + bitmap.height + ") is not the shape of the viewport (" + vw + "x" + vh + "), so a crop of it would be of an unknown rectangle; nothing is returned" };
        }
        const sx = Math.max(0, Math.min(bitmap.width - 1, Math.round(region.x * scaleX)));
        const sy = Math.max(0, Math.min(bitmap.height - 1, Math.round(region.y * scaleY)));
        const sw = Math.max(1, Math.min(bitmap.width - sx, Math.round(region.w * scaleX)));
        const sh = Math.max(1, Math.min(bitmap.height - sy, Math.round(region.h * scaleY)));
        if (sx + sw > bitmap.width || sy + sh > bitmap.height) {
            return { error: "the region " + region.x + "," + region.y + " " + region.w + "x" + region.h + " falls outside the captured bitmap (" + bitmap.width + "x" + bitmap.height + " device pixels); nothing is returned" };
        }
        const canvas = new OffscreenCanvas(sw, sh);
        const ctx = canvas.getContext("2d");
        if (!ctx) return { error: "this browser gave no 2D canvas to crop the capture with; nothing is returned" };
        ctx.drawImage(bitmap, sx, sy, sw, sh, 0, 0, sw, sh);
        const cropped = await canvas.convertToBlob({ type: "image/png" });
        const data = await new Promise((resolve, reject) => {
            const reader = new FileReader();
            reader.onload = () => resolve(String(reader.result));
            reader.onerror = () => reject(reader.error);
            reader.readAsDataURL(cropped);
        });
        return { data: data, scale: { x: scaleX, y: scaleY } };
    } catch (e) {
        return { error: "the capture could not be cropped to that region: " + (e && e.message ? e.message : e) };
    }
}

function navigateCode(entry, url) {
    return actionCode(
        entry,
        `        const target = new URL(${JSON.stringify(url)}, location.href);
        if (target.protocol !== "http:" && target.protocol !== "https:") {
            return Object.assign({}, identity, { error: "only http(s) addresses can be navigated to" });
        }
        if (target.origin !== new URL(location.href).origin) {
            return Object.assign({}, identity, { error: "that is a different origin (" + target.origin + ") from the one this tab is enabled on (" + new URL(location.href).origin + "); a cross-origin navigation needs a person to enable the tab again, so this cannot do it" });
        }
        return Object.assign({}, identity, { target: target.href });`,
    );
}

function backCode(entry) {
    return actionCode(
        entry,
        `        history.back();
        return Object.assign({}, identity, { went_back: true });`,
    );
}

// ---- start -----------------------------------------------------------------

log("librewolf bridge extension", EXT_VERSION, "starting");
connect();


// A single observer per document, in the extension's isolated world. There is no
// background polling loop: MutationObserver records edges; the harness samples them
// through its declared, gated event source. Initial presence is level, not an edge.
function watchCode(entry, selector, epoch) {
    return actionCode(entry, `
        const selector = ${JSON.stringify(selector)};
        // Validate before replacing an existing subscription.
        document.querySelector(selector);
        if (typeof MutationObserver !== "function") return Object.assign({}, identity, { error: "MutationObserver is unavailable" });
        const old = globalThis.__eidolon_watch;
        if (old) old.observer.disconnect();
        const w = { epoch: ${JSON.stringify(epoch)}, seq: 0, holds: false, lines: [], dropped: 0 };
        const present = () => document.querySelector(selector) !== null;
        const update = () => {
            const now = present();
            if (now && !w.holds) {
                w.seq += 1;
                w.lines.push({ seq: w.seq, at_ms: Date.now() });
                if (w.lines.length > 256) { w.lines.shift(); w.dropped += 1; }
            }
            w.holds = now;
        };
        w.observer = new MutationObserver(update);
        // Install BEFORE inspection; both operations run in this one JS turn.
        w.observer.observe(document, { childList: true, subtree: true, attributes: true });
        w.holds = present();
        globalThis.__eidolon_watch = w;
        return Object.assign({}, identity, { epoch: w.epoch, seq: 0, holds: w.holds });
    `);
}

function watchSampleCode(entry, epoch, since, delta) {
    return actionCode(entry, `
        const w = globalThis.__eidolon_watch;
        if (!w || w.epoch !== ${JSON.stringify(epoch)}) return Object.assign({}, identity, { code: "observer_dropped" });
        const since = ${JSON.stringify(since)};
        if (since && since.epoch !== w.epoch) return Object.assign({}, identity, { code: "source_restarted" });
        if (since && since.seq < w.dropped) return Object.assign({}, identity, { code: "cursor_expired" });
        if (since && since.seq > w.seq) return Object.assign({}, identity, { code: "cursor_invalid" });
        const out = { epoch: w.epoch, seq: w.seq, holds: w.holds };
        if (${delta === true}) out.lines = w.lines.filter(r => !since || r.seq > since.seq).map(r => ({ seq: r.seq, at_ms: r.at_ms }));
        return Object.assign({}, identity, out);
    `);
}

async function runWatch(id, entry, args) {
    if (typeof args.selector !== "string" || !args.selector.trim() || args.selector.length > 2048 || args.selector.includes(":") || typeof args.epoch !== "string") {
        return reply(id, entry, false, null, "watch needs a nonempty CSS selector of at most 2048 UTF-16 code units, without pseudo-classes");
    }
    const got = await inject(entry, watchCode(entry, args.selector, args.epoch), "watch", true);
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, "the observer could not be installed");
    observerEpochs.set(entry.tab_id, args.epoch);
    reply(id, entry, true, { epoch: got.page.epoch, seq: got.page.seq, holds: got.page.holds });
}

async function runWatchSample(id, entry, args) {
    const got = await inject(entry, watchSampleCode(entry, args.epoch, args.since || null, args.delta), "watch_sample");
    if (!got.ok) return reply(id, entry, false, null, got.error);
    if (got.page.error) return reply(id, entry, false, null, "the observer could not be sampled");
    if (got.page.code) return reply(id, entry, true, { code: got.page.code });
    const out = { epoch: got.page.epoch, seq: got.page.seq, holds: got.page.holds };
    if (args.delta === true) out.lines = got.page.lines;
    reply(id, entry, true, out);
}

// Best-effort disposal after revocation. The epoch check prevents a delayed cleanup
// from disconnecting a replacement subscription installed after re-enablement.
function stopObserver(entry) {
    const epoch = observerEpochs.get(entry.tab_id);
    observerEpochs.delete(entry.tab_id);
    if (!epoch) return;
    browser.tabs.executeScript(entry.tab_id, { code: actionCode(entry, `
        const w = globalThis.__eidolon_watch;
        if (w && w.epoch === ${JSON.stringify(epoch)}) { w.observer.disconnect(); delete globalThis.__eidolon_watch; }
        return identity;
    `), runAt: "document_idle" }).catch(() => {});
}
