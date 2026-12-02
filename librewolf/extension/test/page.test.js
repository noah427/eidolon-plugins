// What the outline, the single click and the pointer handoff actually do, run against
// the shim in dom.js.
//
// Not a browser: no CSS engine, no pointer, no real hit-testing. These tests pin the
// *decisions* — which elements are discovered and how they are named, what state and
// destination are carried, what the geometry and occlusion fields say, that a click is
// one activation and never an automatic second one, and what prepare_pointer returns
// for a real pointer — and they say nothing about a real page's layout.
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const { makePage, background, run, El } = require("./dom");

const bg = background();

function outline(spec, maxNodes) {
    const page = makePage(spec);
    const got = run(page.ctx, bg.structureCode(maxNodes || 400));
    return { page, got };
}

function byName(got, name) {
    return got.nodes.find((n) => n.name === name);
}

test("a custom card is discovered from what it does, not from what it is", () => {
    const { got } = outline({
        body: {
            children: [
                { tag: "div", attrs: { id: "card", onclick: "go()" }, name: "", text: "Open the card" },
                { tag: "div", attrs: { id: "plain" }, text: "just a box" },
                { tag: "my-tab", attrs: { tabindex: "0" }, text: "Tab one" },
                { tag: "div", attrs: { id: "menu", "aria-expanded": "false" }, text: "Menu" },
                { tag: "div", attrs: { id: "styled", style: "cursor:pointer" }, text: "Hover styling" },
            ],
        },
    });
    const card = byName(got, "Open the card");
    assert.equal(card.role, "clickable");
    assert.equal(card.role_source, "custom");
    assert.equal(card.tag, "div");
    assert.ok(card.signals.includes("handler"));
    const tab = byName(got, "Tab one");
    assert.equal(tab.role, "clickable");
    assert.ok(tab.signals.includes("custom-element"));
    assert.ok(tab.signals.includes("focusable"));
    const menu = byName(got, "Menu");
    assert.equal(menu.role, "clickable");
    assert.ok(menu.signals.includes("aria-state"));
    // A pointer cursor alone is hover styling, and is not a control.
    assert.equal(byName(got, "Hover styling"), undefined);
    assert.equal(byName(got, "just a box"), undefined);
});

test("an explicit role wins, and state is tokens, never contents", () => {
    const { got } = outline({
        body: {
            children: [
                {
                    tag: "div",
                    attrs: { role: "switch", "aria-checked": "mixed", "aria-disabled": "true", "aria-label": "Notifications" },
                    rect: [10, 10, 40, 20],
                },
                { tag: "button", attrs: { "aria-expanded": "true", "aria-haspopup": "menu" }, text: "More" },
                { tag: "input", attrs: { type: "checkbox", "aria-label": "Remember me" }, checked: true },
            ],
        },
    });
    const sw = byName(got, "Notifications");
    assert.equal(sw.role, "switch");
    assert.equal(sw.role_source, "aria");
    assert.equal(sw.aria.checked, "mixed");
    assert.equal(sw.aria.disabled, "true");
    assert.equal(sw.disabled, true);
    const more = byName(got, "More");
    assert.equal(more.role, "button");
    assert.equal(more.aria.expanded, "true");
    assert.equal(more.aria.haspopup, "menu");
    const check = byName(got, "Remember me");
    assert.equal(check.checked, true);
    assert.equal(check.role, "input:checkbox");
});

test("a destination is where a click goes: query dropped, origin named, javascript: never carried", () => {
    const { got } = outline({
        body: {
            children: [
                { tag: "a", attrs: { href: "/account/settings?token=secret#billing" }, text: "Settings" },
                { tag: "a", attrs: { href: "https://other.test/x", target: "_blank" }, text: "Elsewhere" },
                { tag: "a", attrs: { href: "javascript:steal()" }, text: "Trap" },
                { tag: "form", attrs: { action: "/search?q=1", method: "POST" }, children: [] },
            ],
        },
    });
    const settings = byName(got, "Settings");
    assert.equal(settings.destination.href, "https://example.test/account/settings#billing");
    assert.equal(settings.destination.same_origin, true);
    assert.equal(settings.destination.query, true);
    assert.equal(settings.destination.fragment, true);
    assert.ok(!JSON.stringify(got).includes("token=secret"));
    const elsewhere = byName(got, "Elsewhere");
    assert.equal(elsewhere.destination.same_origin, false);
    assert.equal(elsewhere.destination.target, "_blank");
    const trap = byName(got, "Trap");
    assert.equal(trap.destination.scheme, "javascript");
    assert.equal(trap.destination.href, null);
    const form = got.nodes.find((n) => n.role === "form");
    assert.equal(form.destination.href, "https://example.test/search");
    assert.equal(form.destination.method, "post");
    assert.equal(form.destination.query, true);
});

test("actionable marks only the refs an activation can actually reach", () => {
    const { got } = outline({
        body: {
            children: [
                { tag: "button", attrs: { id: "act" }, rect: [10, 10, 100, 20], text: "Act" },
                { tag: "button", attrs: { id: "covered" }, rect: [200, 10, 100, 20], text: "Covered" },
                { tag: "div", attrs: { id: "veil", "aria-label": "Veil" }, rect: [200, 10, 100, 20], overlay: true },
                { tag: "button", attrs: { id: "off" }, disabled: true, rect: [10, 100, 100, 20], text: "Off" },
                { tag: "h1", rect: [10, 200, 100, 20], text: "Title" },
                { tag: "button", attrs: { id: "away" }, rect: [-500, 10, 100, 20], text: "Away" },
                { tag: "iframe", attrs: { src: "/frame.html" }, rect: [10, 300, 100, 20] },
                { tag: "a", attrs: { href: "/next" }, rect: [10, 400, 100, 20], text: "Next" },
            ],
        },
    });
    assert.equal(byName(got, "Act").actionable, true);
    assert.equal(byName(got, "Next").actionable, true);
    // A covered control, a disabled one, a heading, one scrolled out of the viewport
    // and a frame boundary are refs, but not actionable refs.
    assert.equal(byName(got, "Covered").actionable, undefined);
    assert.equal(byName(got, "Off").actionable, undefined);
    assert.equal(byName(got, "Title").actionable, undefined);
    assert.equal(byName(got, "Away").actionable, undefined);
    const frame = got.nodes.find((n) => n.role === "frame");
    assert.equal(frame.actionable, undefined);
});

test("credentials in a destination are dropped, and only their presence is recorded", () => {
    const { got } = outline({
        body: {
            children: [
                {
                    tag: "a",
                    attrs: { href: "https://user:secret@example.test/private?token=secret#part" },
                    text: "Private",
                },
            ],
        },
    });
    const node = byName(got, "Private");
    assert.equal(node.destination.href, "https://example.test/private#part");
    assert.equal(node.destination.credentials, true);
    assert.equal(node.destination.query, true);
    const dump = JSON.stringify(got);
    assert.ok(!dump.includes("user:secret"), dump);
    assert.ok(!dump.includes("secret@"), dump);
    assert.ok(!dump.includes("token=secret"), dump);
});

test("geometry is viewport layout pixels, and occlusion names what is drawn over it", () => {
    const { got } = outline({
        width: 800,
        height: 600,
        dpr: 2,
        scrollX: 0,
        scrollY: 40,
        body: {
            children: [
                { tag: "button", attrs: { id: "buy" }, rect: [780, 20, 60, 30], text: "Buy" },
                {
                    tag: "div",
                    attrs: { id: "banner", "aria-label": "Cookie banner" },
                    rect: [0, 0, 800, 80],
                    overlay: true,
                    text: "We use cookies",
                },
                { tag: "button", attrs: { id: "below" }, rect: [10, 200, 100, 30], text: "Far below" },
            ],
        },
    });
    assert.deepEqual(got.viewport, { width: 800, height: 600, dpr: 2, scroll_x: 0, scroll_y: 40 });
    const buy = byName(got, "Buy");
    assert.equal(buy.occluded, true);
    assert.equal(buy.hit, "other");
    assert.equal(buy.by.tag, "div");
    assert.equal(buy.by.name, "Cookie banner");
    const below = byName(got, "Far below");
    assert.equal(below.occluded, false);
    assert.equal(below.hit, "self");
    assert.deepEqual(below.rect, { x: 10, y: 200, w: 100, h: 30 });
    assert.equal(below.in_viewport, true);
});

test("an element whose centre is off screen is not in the viewport, and an untested one has no hit", () => {
    const { got } = outline({
        body: {
            children: [
                { tag: "button", attrs: { id: "left" }, rect: [-400, 10, 100, 20], text: "Scrolled away" },
                { tag: "button", attrs: { id: "zero" }, rect: [10, 10, 0, 0], text: "Nothing to point at" },
            ],
        },
    });
    const left = byName(got, "Scrolled away");
    assert.equal(left.in_viewport, false);
    assert.equal(left.hit, undefined);
    assert.equal(byName(got, "Nothing to point at").in_viewport, false);
});

test("a frame is a boundary with geometry, and is not walked into", () => {
    const { got } = outline({
        body: {
            children: [
                {
                    tag: "iframe",
                    attrs: { src: "/frame.html", name: "editor" },
                    rect: [20, 40, 300, 200],
                    contentDocument: { notTheOutline: true },
                },
                { tag: "iframe", attrs: { src: "https://other.test/embed" }, rect: [0, 300, 300, 200] },
            ],
        },
    });
    const frames = got.nodes.filter((n) => n.role === "frame");
    assert.equal(frames.length, 2);
    assert.equal(frames[0].frame.src, "https://example.test/frame.html");
    assert.equal(frames[0].frame.same_origin, true);
    assert.equal(frames[0].frame.name, "editor");
    assert.deepEqual(frames[0].rect, { x: 20, y: 40, w: 300, h: 200 });
    assert.equal(frames[1].frame.src, "https://other.test/embed");
    assert.equal(frames[1].frame.same_origin, false);
    // nothing from inside a frame is in this document's outline
    assert.equal(got.nodes.length, 2);
});

test("a contenteditable is named by its label, never by what was typed into it", () => {
    const { got } = outline({
        body: {
            children: [
                {
                    tag: "div",
                    attrs: { contenteditable: "true", "aria-labelledby": "hint" },
                    text: "a draft nobody meant to send",
                },
                { tag: "span", attrs: { id: "hint" }, text: "Message body" },
            ],
        },
    });
    const box = got.nodes.find((n) => n.role === "textbox");
    assert.equal(box.name, "Message body");
    assert.ok(!JSON.stringify(got).includes("a draft nobody meant to send"));
});

test("an unrendered subtree stays out of the outline, and hidden inputs with it", () => {
    const { got } = outline({
        body: {
            children: [
                { tag: "div", style: { display: "none" }, children: [{ tag: "button", text: "Hidden" }] },
                { tag: "input", attrs: { type: "hidden", "aria-label": "csrf" } },
                { tag: "button", style: { opacity: "0" }, text: "Faded out" },
                { tag: "button", text: "Visible" },
            ],
        },
    });
    assert.equal(byName(got, "Hidden"), undefined);
    assert.equal(byName(got, "csrf"), undefined);
    assert.equal(byName(got, "Faded out"), undefined);
    assert.ok(byName(got, "Visible"));
});

// ---- the click: exactly one activation, and an explicit handoff ---------------

const ENTRY = () => {
    const page = makePage({
        body: {
            children: [
                {
                    tag: "div",
                    attrs: { id: "card", role: "button", "aria-expanded": "false" },
                    rect: [10, 10, 200, 40],
                    text: "Menu",
                },
                { tag: "div", attrs: { id: "overlay", "aria-label": "Backdrop" }, rect: [0, 0, 400, 400], overlay: true, text: "Backdrop" },
            ],
        },
    });
    const identity = run(page.ctx, bg.identityCode());
    return { page, entry: { tab_id: 7, origin: "https://example.test", nonce: identity.nonce, time_origin: identity.time_origin } };
};

function refOfNode(node) {
    const parsed = /^e(\d+)-([a-z0-9]+)$/.exec(node.ref);
    return { index: Number(parsed[1]) - 1, snapshot: parsed[2] };
}

test("a click is one synthesized activation, and its outcome is evidence", () => {
    const clicks = [];
    const pointers = [];
    const page = makePage({
        body: {
            children: [
                {
                    tag: "button",
                    attrs: { id: "more", "aria-expanded": "false" },
                    rect: [10, 10, 120, 30],
                    text: "More",
                    on: {
                        click() {
                            clicks.push({ trusted: false });
                            this.setAttribute("aria-expanded", "true");
                            this.appendChild(new El("span", {}, this));
                        },
                        pointerdown() {
                            pointers.push("pointerdown");
                        },
                    },
                },
            ],
        },
    });
    const identity = run(page.ctx, bg.identityCode());
    const entry = { tab_id: 7, origin: "https://example.test", nonce: identity.nonce, time_origin: identity.time_origin };
    const outlinePage = run(page.ctx, bg.structureCode(400));
    const node = outlinePage.nodes.find((n) => n.name === "More");
    const clicked = run(page.ctx, bg.clickCode(entry, refOfNode(node)));
    assert.equal(clicked.dispatched, true);
    assert.equal(clicked.outcome, "changed");
    assert.equal(clicked.observed.facets.mutations, true);
    assert.equal(clicks.length, 1, "exactly one activation was delivered");
    assert.deepEqual(pointers, [], "and it was el.click(), not a pointer sequence");
});

test("a click that leaves no trace is NOT followed by a second activation", () => {
    // A widget that only listens for pointerdown: el.click() leaves it cold. The
    // bridge must stop there and hand off, not try a pointer sequence of its own.
    const pointers = [];
    const page = makePage({
        body: {
            children: [
                {
                    tag: "div",
                    attrs: { id: "menu", role: "button", "aria-expanded": "false" },
                    rect: [10, 10, 120, 30],
                    text: "Open",
                    on: {
                        pointerdown(ev) {
                            pointers.push(ev.type);
                        },
                    },
                },
            ],
        },
    });
    const identity = run(page.ctx, bg.identityCode());
    const entry = { tab_id: 7, origin: "https://example.test", nonce: identity.nonce, time_origin: identity.time_origin };
    const outlinePage = run(page.ctx, bg.structureCode(400));
    const node = outlinePage.nodes.find((n) => n.name === "Open");
    const clicked = run(page.ctx, bg.clickCode(entry, refOfNode(node)));
    assert.equal(clicked.dispatched, true);
    assert.equal(clicked.outcome, "unchanged");
    assert.deepEqual(pointers, [], "nothing was dispatched after the click, automatically or otherwise");
    // The whole automatic second-activation surface is absent, so it cannot come back
    // by accident: no settle read, no pointer fallback, no repeat.
    assert.equal(typeof bg.clickSettleCode, "undefined");
    assert.equal(typeof bg.pointerFallbackCode, "undefined");
    assert.equal(typeof bg.settleClick, "undefined");
});

test("prepare_pointer gives a fresh ref-bound point for a real pointer and activates nothing", () => {
    const pointers = [];
    const page = makePage({
        dpr: 2,
        width: 800,
        height: 600,
        scrollX: 0,
        scrollY: 40,
        body: {
            children: [
                {
                    tag: "div",
                    attrs: { id: "menu", role: "button", "aria-expanded": "false" },
                    rect: [10, 10, 120, 30],
                    text: "Open",
                    on: { pointerdown(ev) { pointers.push(ev.type); } },
                },
            ],
        },
    });
    const identity = run(page.ctx, bg.identityCode());
    const entry = { tab_id: 7, origin: "https://example.test", nonce: identity.nonce, time_origin: identity.time_origin };
    const outlinePage = run(page.ctx, bg.structureCode(400));
    const node = outlinePage.nodes.find((n) => n.name === "Open");
    const got = run(page.ctx, bg.preparePointerCode(entry, refOfNode(node)));
    assert.equal(got.ready, true);
    assert.equal(got.hit, "self");
    assert.deepEqual(got.point, { x: 70, y: 25 });
    assert.deepEqual(got.rect, { x: 10, y: 10, w: 120, h: 30 });
    assert.deepEqual(got.viewport, { width: 800, height: 600, dpr: 2, scroll_x: 0, scroll_y: 40 });
    assert.equal(got.coordinate_space, "viewport_css_px");
    assert.deepEqual(got.device_px, { x: 140, y: 50 });
    assert.equal(got.handoff.content_origin_unknown, true);
    assert.ok(/not a screen coordinate|NOT screen/i.test(got.handoff.note), got.handoff.note);
    // It dispatched nothing: the widget never saw a pointer, the element did not move.
    assert.deepEqual(pointers, []);
    assert.equal(page.document.activeElement, null);
});

test("prepare_pointer refuses an occluded element, names the cover, and dispatches nothing", () => {
    const { page, entry } = ENTRY();
    const outlinePage = run(page.ctx, bg.structureCode(400));
    const node = outlinePage.nodes.find((n) => n.name === "Menu");
    const got = run(page.ctx, bg.preparePointerCode(entry, refOfNode(node)));
    assert.equal(got.ready, false);
    assert.equal(got.hit, "other");
    assert.equal(got.occluded, true);
    assert.equal(got.reason, "occluded");
    assert.equal(got.by.tag, "div");
    assert.equal(got.by.name, "Backdrop");
    assert.equal(got.point.x, 110);
    assert.equal(page.document.activeElement, null);
});

test("prepare_pointer refuses a disabled control", () => {
    const page = makePage({
        body: {
            children: [
                { tag: "button", attrs: { role: "button" }, disabled: true, rect: [0, 0, 100, 20], text: "Send" },
            ],
        },
    });
    const identity = run(page.ctx, bg.identityCode());
    const entry = { tab_id: 7, origin: "https://example.test", nonce: identity.nonce, time_origin: identity.time_origin };
    const outlinePage = run(page.ctx, bg.structureCode(400));
    const node = outlinePage.nodes.find((n) => n.name === "Send");
    const got = run(page.ctx, bg.preparePointerCode(entry, refOfNode(node)));
    assert.equal(got.ready, false);
    assert.equal(got.reason, "disabled");
});

test("prepare_pointer refuses a ref from an earlier outline", () => {
    const { page, entry } = ENTRY();
    const first = run(page.ctx, bg.structureCode(400));
    const node = first.nodes.find((n) => n.name === "Menu");
    // A second snapshot rebuilds the table; the first ref must not alias it.
    run(page.ctx, bg.structureCode(400));
    const got = run(page.ctx, bg.preparePointerCode(entry, refOfNode(node)));
    assert.ok(/not this document's current one/.test(String(got.error)), String(got.error));
});
