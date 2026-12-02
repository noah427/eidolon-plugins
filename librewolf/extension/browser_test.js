"use strict";

// `node librewolf/extension/browser_test.js` — a real-browser test of the two pieces of the
// browser half that selftest.js can only read as strings: the code that turns a ref into a
// rectangle on screen (`targetRectCode`), and the code that crops a captured bitmap
// (`cropPng`). It runs the functions EXTRACTED FROM background.js, unmodified, in an
// isolated headless Chromium with a throwaway profile. Nothing here touches the operator's
// LibreWolf profile, network, or the installed extension.
//
// Why a browser: `cropPng` is canvas work (`createImageBitmap`, `OffscreenCanvas`,
// `drawImage`, `getImageData`), and the thing worth proving is not the arithmetic in a
// comment but that the bytes it returns are of the rectangle it was given. The test draws
// four distinct colour quadrants, crops four regions that each fall inside one quadrant,
// and reads the pixels of the RESULT. It also crops the same region from a bitmap of a
// different size to prove the scale is measured from the bitmap rather than taken from
// `devicePixelRatio`.
//
// Why a DOM: `targetRectCode` scrolls, clips to the real viewport, and hit-tests for
// occlusion. The page below has a target below the fold, then covers it with an overlay,
// then hides it, and checks each answer.
//
// The browser is Chromium because this checkout has one and no geckodriver/web-ext. The
// extension itself is Firefox-only; what runs here is the same JavaScript, against the same
// DOM and canvas APIs, not the extension's packaging or its browser.* grants.

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { execFileSync } = require("node:child_process");

const SOURCE = fs.readFileSync(path.join(__dirname, "background.js"), "utf8");

// ---- extract the real definitions, by brace matching -------------------------------
//
// Skips strings, template literals and comments so that braces inside them are not counted.
// The template literals in this file embed code with `${...}` but no nested backticks, so
// skipping to the closing backtick is enough.

function skipString(src, i) {
    const quote = src[i];
    if (quote === "`") {
        for (i += 1; i < src.length; i += 1) {
            if (src[i] === "\\") i += 1;
            else if (src[i] === "`") return i;
        }
        return i;
    }
    for (i += 1; i < src.length; i += 1) {
        if (src[i] === "\\") i += 1;
        else if (src[i] === quote) return i;
    }
    return i;
}

function sliceFunction(name) {
    let start = SOURCE.indexOf("function " + name + "(");
    if (start < 0) throw new Error("no function " + name + " in background.js");
    if (SOURCE.slice(Math.max(0, start - 6), start) === "async ") start -= 6;
    let depth = 0;
    for (let i = SOURCE.indexOf("{", start); i < SOURCE.length; i += 1) {
        const c = SOURCE[i];
        if (c === '"' || c === "'" || c === "`") {
            i = skipString(SOURCE, i);
            continue;
        }
        if (c === "/" && SOURCE[i + 1] === "/") {
            i = SOURCE.indexOf("\n", i);
            continue;
        }
        if (c === "/" && SOURCE[i + 1] === "*") {
            i = SOURCE.indexOf("*/", i + 2) + 1;
            continue;
        }
        if (c === "{") depth += 1;
        else if (c === "}") {
            depth -= 1;
            if (depth === 0) return SOURCE.slice(start, i + 1);
        }
    }
    throw new Error("unterminated function " + name);
}

function sliceTemplateConst(name) {
    const start = SOURCE.indexOf("const " + name + " = `");
    if (start < 0) throw new Error("no const " + name + " template in background.js");
    let i = SOURCE.indexOf("`", start) + 1;
    for (; i < SOURCE.length; i += 1) {
        if (SOURCE[i] === "\\") i += 1;
        else if (SOURCE[i] === "`") {
            const end = SOURCE.indexOf(";", i);
            return SOURCE.slice(start, end + 1);
        }
    }
    throw new Error("unterminated template const " + name);
}

const pieces = [
    sliceTemplateConst("IDENTITY"),
    sliceTemplateConst("REFS"),
    sliceFunction("actionCode"),
    sliceFunction("refLookup"),
    sliceFunction("targetRectCode"),
    sliceFunction("cropPng"),
].join("\n\n");

// ---- the page ------------------------------------------------------------------------

const html = `<!doctype html>
<html>
<head><meta charset="utf-8"><title>browser test</title></head>
<body>
<pre id="result">RUNNING</pre>
<div style="height:3000px"></div>
<div id="target" style="width:120px;height:80px;background:#00ff00"></div>
<div style="height:3000px"></div>
<script>
"use strict";
const lines = [];
function check(name, cond, detail) {
    lines.push((cond ? "PASS " : "FAIL ") + name + (detail === undefined ? "" : " :: " + detail));
}
const entry = {
    tab_id: 7,
    url: location.href,
    origin: location.origin,
    nonce: "nonce-of-document",
    time_origin: performance.timeOrigin,
};
const ref = { index: 0, snapshot: "abcd1234" };

${pieces}

function run(code) {
    try {
        return eval(code);
    } catch (e) {
        return { thrown: String(e) };
    }
}

async function pixels(dataUrl) {
    const blob = await (await fetch(dataUrl)).blob();
    const bitmap = await createImageBitmap(blob);
    const c = new OffscreenCanvas(bitmap.width, bitmap.height);
    const ctx = c.getContext("2d");
    ctx.drawImage(bitmap, 0, 0);
    return { width: bitmap.width, height: bitmap.height, at: (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data).slice(0, 3) };
}

function near(rgb, want) {
    return rgb && Math.abs(rgb[0] - want[0]) <= 2 && Math.abs(rgb[1] - want[1]) <= 2 && Math.abs(rgb[2] - want[2]) <= 2;
}

window.__done = (async () => {
  try {
    const target = document.getElementById("target");

    // --- a ref really is scrolled into view, and the rectangle is of the real viewport ---
    globalThis.__eidolon_doc_nonce = entry.nonce;
    globalThis.__eidolon_refs = { nonce: entry.nonce, snapshot: "abcd1234", els: [target] };
    const beforeY = scrollY;
    const got = run(targetRectCode(entry, ref, true));
    check("real DOM: the page was scrolled to the target", scrollY > beforeY, "scrollY " + beforeY + " -> " + scrollY);
    check("real DOM: no error from the target measurement", !got.error && !got.thrown, JSON.stringify(got));
    check(
        "real DOM: the rectangle is inside the viewport and is the target's size",
        got.rect && got.rect.w === 120 && got.rect.h === 80 && got.rect.x >= 0 && got.rect.y >= 0 &&
            got.rect.x + got.rect.w <= innerWidth && got.rect.y + got.rect.h <= innerHeight,
        JSON.stringify(got.rect) + " viewport " + innerWidth + "x" + innerHeight,
    );
    check("real DOM: viewport reported with the rectangle", got.viewport && got.viewport.width === innerWidth && got.viewport.height === innerHeight, JSON.stringify(got.viewport));

    // The centre of the returned rectangle is the target, as the screen sees it.
    const centre = document.elementFromPoint(got.rect.x + got.rect.w / 2, got.rect.y + got.rect.h / 2);
    check("real DOM: the centre of the rectangle is the target", centre === target, centre && centre.id);

    // --- occlusion ---
    const overlay = document.createElement("div");
    overlay.style.cssText = "position:fixed;left:0;top:0;right:0;bottom:0;background:rgba(255,0,0,0.4);z-index:99999";
    document.body.appendChild(overlay);
    const covered = run(targetRectCode(entry, ref, false));
    check("real DOM: an overlay over the target is refused, not captured under its name", typeof covered.error === "string" && covered.error.indexOf("covered at its centre") !== -1, JSON.stringify(covered));
    overlay.remove();

    // --- viewport ---
    target.style.display = "none";
    const hidden = run(targetRectCode(entry, ref, false));
    check("real DOM: a display:none target is refused", typeof hidden.error === "string" && hidden.error.indexOf("not rendered") !== -1, JSON.stringify(hidden));
    target.style.display = "";

    // --- the crop is of the pixels it names ---
    // 400x200 device pixels of four quadrants; the viewport is 200x100 CSS pixels, so the
    // measured scale is 2 whether or not devicePixelRatio says so.
    const canvas = new OffscreenCanvas(400, 200);
    const cctx = canvas.getContext("2d");
    cctx.fillStyle = "#ff0000"; cctx.fillRect(0, 0, 200, 100);
    cctx.fillStyle = "#00ff00"; cctx.fillRect(200, 0, 200, 100);
    cctx.fillStyle = "#0000ff"; cctx.fillRect(0, 100, 200, 100);
    cctx.fillStyle = "#ffff00"; cctx.fillRect(200, 100, 200, 100);
    const srcBlob = await canvas.convertToBlob({ type: "image/png" });
    const src = await new Promise((resolve, reject) => {
        const fr = new FileReader();
        fr.onload = () => resolve(String(fr.result));
        fr.onerror = () => reject(fr.error);
        fr.readAsDataURL(srcBlob);
    });
    const viewport = { width: 200, height: 100, dpr: 2 };
    const cases = [
        ["top-left red", { x: 0, y: 0, w: 100, h: 50 }, [255, 0, 0]],
        ["top-right green", { x: 100, y: 0, w: 100, h: 50 }, [0, 255, 0]],
        ["bottom-left blue", { x: 0, y: 50, w: 100, h: 50 }, [0, 0, 255]],
        ["bottom-right yellow", { x: 100, y: 50, w: 100, h: 50 }, [255, 255, 0]],
    ];
    for (const [name, region, want] of cases) {
        const out = await cropPng(src, region, viewport);
        check("crop: " + name + " did not error", !out.error, out.error);
        if (out.error) continue;
        const img = await pixels(out.data);
        const px = img.at(Math.floor(img.width / 2), Math.floor(img.height / 2));
        check("crop: the " + name + " crop's own pixels are that colour", near(px, want), "got " + JSON.stringify(px) + " want " + JSON.stringify(want) + " size " + img.width + "x" + img.height);
        check(
            "crop: the " + name + " crop is scaled from the bitmap, not devicePixelRatio",
            out.scale && Math.abs(out.scale.x - 2) < 1e-9 && Math.abs(out.scale.y - 2) < 1e-9 &&
                img.width === region.w * 2 && img.height === region.h * 2,
            JSON.stringify(out.scale) + " " + img.width + "x" + img.height,
        );
    }

    // A bitmap already at CSS size while the page claims dpr 2: the measured scale is 1, and
    // the crop must still be of the region in CSS coordinates (devicePixelRatio would crop
    // past the right edge and return nothing).
    const small = new OffscreenCanvas(200, 100);
    const sctx = small.getContext("2d");
    sctx.fillStyle = "#ff0000"; sctx.fillRect(0, 0, 100, 100);
    sctx.fillStyle = "#00ff00"; sctx.fillRect(100, 0, 100, 100);
    const smallBlob = await small.convertToBlob({ type: "image/png" });
    const smallSrc = await new Promise((resolve, reject) => {
        const fr = new FileReader();
        fr.onload = () => resolve(String(fr.result));
        fr.onerror = () => reject(fr.error);
        fr.readAsDataURL(smallBlob);
    });
    const measured = await cropPng(smallSrc, { x: 100, y: 0, w: 100, h: 100 }, viewport);
    check("crop: a CSS-size bitmap is measured at scale 1, not dpr 2", !measured.error && measured.scale && Math.abs(measured.scale.x - 1) < 1e-9, JSON.stringify(measured.error || measured.scale));
    if (!measured.error) {
        const img = await pixels(measured.data);
        check("crop: and the scale-1 crop is of the right-hand green half", near(img.at(50, 50), [0, 255, 0]), JSON.stringify(img.at(50, 50)));
    }

    // A bitmap whose shape is not the viewport's is refused rather than cropped blindly.
    const wrongShape = await cropPng(src, { x: 0, y: 0, w: 50, h: 50 }, { width: 200, height: 200, dpr: 2 });
    check("crop: a bitmap that is not the viewport's shape is refused", typeof wrongShape.error === "string" && wrongShape.error.indexOf("not the shape") !== -1, JSON.stringify(wrongShape));

    // A region past the viewport is refused before any drawing.
    const outside = await cropPng(src, { x: 150, y: 0, w: 100, h: 50 }, viewport);
    check("crop: a region past the viewport is refused", typeof outside.error === "string", JSON.stringify(outside));

    const failed = lines.filter((l) => l.startsWith("FAIL")).length;
    return lines.join("\\n") + "\\n" + (failed ? failed + " FAILED" : "ALL PASS");
  } catch (e) {
    return lines.join("\\n") + "\\nTHREW " + String(e && (e.stack || e));
  }
})();
</script>
</body>
</html>
`;

// ---- run it --------------------------------------------------------------------------
//
// The page resolves `window.__done` to its report. Chromium is driven over the DevTools
// protocol rather than `--dump-dom`: under `--virtual-time-budget` this Chromium never
// completes image decoding, so a screenshot test that asked for the DOM would race a
// `createImageBitmap` that had not resolved. The protocol call waits on the real promise.

const chromium = process.env.CHROMIUM || "chromium";
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "eidolon-lw-browser-test-"));
const page = path.join(tmp, "test.html");
const profile = path.join(tmp, "profile");
fs.mkdirSync(profile, { recursive: true });
fs.writeFileSync(page, html, { mode: 0o600 });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function freePort() {
    return new Promise((resolve, reject) => {
        const srv = require("node:net").createServer();
        srv.once("error", reject);
        srv.listen(0, "127.0.0.1", () => {
            const { port } = srv.address();
            srv.close(() => resolve(port));
        });
    });
}

async function reportOnce() {
    const port = await freePort();
    const child = require("node:child_process").spawn(
        chromium,
        [
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--user-data-dir=" + profile,
            "--window-size=1280,800",
            "--remote-debugging-port=" + port,
            "file://" + page,
        ],
        { stdio: ["ignore", "ignore", "pipe"] },
    );
    let stderr = "";
    child.stderr.on("data", (d) => {
        stderr += String(d);
    });
    try {
        let target = null;
        for (let i = 0; i < 100 && !target; i += 1) {
            try {
                const list = await (await fetch("http://127.0.0.1:" + port + "/json")).json();
                target = (list || []).find((t) => t.type === "page" && String(t.url).startsWith("file://"));
            } catch (e) {
                await sleep(100);
            }
        }
        if (!target) throw new Error("no page target appeared; chromium said: " + stderr.trim().slice(-400));
        if (typeof WebSocket !== "function") throw new Error("this node has no WebSocket; run with node 22 or later");
        const ws = new WebSocket(target.webSocketDebuggerUrl);
        await new Promise((resolve, reject) => {
            ws.addEventListener("open", resolve);
            ws.addEventListener("error", () => reject(new Error("the DevTools socket failed")));
        });
        let id = 0;
        const waiting = new Map();
        ws.addEventListener("message", (ev) => {
            const msg = JSON.parse(ev.data);
            if (msg.id && waiting.has(msg.id)) {
                waiting.get(msg.id)(msg);
                waiting.delete(msg.id);
            }
        });
        const send = (method, params) =>
            new Promise((resolve) => {
                const n = ++id;
                waiting.set(n, resolve);
                ws.send(JSON.stringify({ id: n, method, params }));
            });
        await send("Runtime.enable", {});
        const out = await send("Runtime.evaluate", {
            expression: "window.__done",
            awaitPromise: true,
            returnByValue: true,
            timeout: 90000,
        });
        ws.close();
        if (out.error) throw new Error("DevTools refused the evaluation: " + JSON.stringify(out.error));
        const result = out.result && out.result.result;
        if (!result || typeof result.value !== "string") {
            throw new Error("the page did not resolve a report: " + JSON.stringify(out.result));
        }
        return result.value;
    } finally {
        child.kill("SIGKILL");
    }
}

(async () => {
    let report = null;
    let failure = null;
    try {
        report = await reportOnce();
    } catch (e) {
        failure = e;
    }
    if (report) console.log(report);
    if (process.env.KEEP) {
        fs.writeFileSync("/tmp/eidolon-browser-test.html", html);
        console.error("kept the page as /tmp/eidolon-browser-test.html");
    }
    const ok = !failure && typeof report === "string" && /ALL PASS$/.test(report) && !/FAIL/.test(report);
    fs.rmSync(tmp, { recursive: true, force: true });
    if (!ok) {
        if (failure) console.error("could not run " + chromium + ": " + failure.message);
        else if (!report) console.error("the test page produced no report");
        else console.error("browser test failed");
        process.exit(1);
    }
    console.log("\nbrowser test passed in " + chromium);
})();
