# librewolf

Work with the tabs a person **enables** in their **own** LibreWolf session, by
clicking a toolbar button on each one: an inventory of every tab, and on an
enabled one read, outline, click, type, scroll, navigate and go back. No browser
of our own, no JS injection, and no browsing on the assistant's behalf.

| tool | does |
|---|---|
| `librewolf_tabs` | every tab of the browser, by title and id, marked enabled or not |
| `librewolf_status` | the enabled tabs, the document each is showing, and why the last one ended |
| `librewolf_read` | one enabled tab's visible text |
| `librewolf_structure` | a DOM-derived outline of one enabled tab, with refs |
| `librewolf_click` | click one element of an enabled tab, by ref, and report what changed across the dispatch |
| `librewolf_type` | set the text of one input or textarea of an enabled tab, by ref |
| `librewolf_field_value` | the value of one form control — the only verb that returns a value |
| `librewolf_select` | choose the option(s) of one `<select>`, by ref |
| `librewolf_set_checked` | put one checkbox or radio into the state you want |
| `librewolf_screenshot` | a picture of one enabled tab's visible viewport, one `region` of it, or one element named by a `ref` |
| `librewolf_download` | download one artifact the tab's own session can fetch, by url or by a `ref` |
| `librewolf_submit` | submit one `<form>` by its own `requestSubmit`, and report validation, the submit event and what changed |
| `librewolf_events` | sample a declared browser event, or read its bounded delta |
| `librewolf_watch` | install one DOM-presence observer on an enabled tab, and return its filter and cursor |
| `librewolf_scroll` | scroll an enabled tab's document or one element of it |
| `librewolf_navigate` | move an enabled tab to another address *on its own origin* |
| `librewolf_back` | go back one entry in an enabled tab's history |
| `librewolf_detach` | disable one enabled tab |

```
eidolon ──tools/*.rn──api_request──▶ eidolon-librewolf ──stdio──▶ extension ──▶ an enabled tab
   (the endpoint, 127.0.0.1:8091,      (LibreWolf starts this:      (in the operator's
    token: ~/.config/eidolon/          it is the native messaging   real profile)
    librewolf.token)                   host the extension names)
```

This is the other half of what [`browser/`](../browser/) does. That plugin owns
one headless Chromium of its own and never sees the operator's cookies; this one
never owns a browser at all — it works with the operator's, and only the tabs
they enable, for as long as this bridge's own record says so.

`activeTab` alone is not enough for that, and the plugin does not pretend
otherwise: Firefox's temporary `activeTab` grant dies with the next document, and
control has to survive a same-origin navigation. So the click asks, **inside the
person's gesture**, for the narrowest optional site permission the clicked tab
needs (`https://example.test/*`), and the enablement is what this bridge keeps.
A Firefox match pattern cannot carry a port (bug 1362809), so that permission is
wider than the boundary the bridge enforces: the bridge's origin is scheme, host
**and port**, and a tab that moves to another port of the same host has left it.

## Prerequisites

- Linux, with **LibreWolf** (a Firefox fork; this was written against LibreWolf
  154). Firefox should work the same way, but nothing here was checked against it.
- eidolon with `api_request` and the **plugin runtime**.
- The host binary, either way:

  ```bash
  nix build .#librewolf          # or: nix profile install github:noah427/eidolon-plugins#librewolf
  cargo install --path librewolf/service
  ```

- **The extension, loaded in LibreWolf.** This is an operator's act, not a
  plugin's, and there is no tool that can do it. The smallest way, and the one
  these checks were written against:

  > `about:debugging` → **This Firefox** → **Load Temporary Add-on…** →
  > pick `librewolf/extension/manifest.json`

  A temporary add-on is gone when LibreWolf exits; load it again next session. A
  permanent install is the operator's call — the force-install policy pattern is
  already used in `~/.config/nix/detail/librewolf/main.nix` for the charta
  new-tab page, and its comment there warns that a Nix rebuild under a running
  LibreWolf wedges the live instance.

- **The native messaging host manifest**, where LibreWolf looks for it:

  ```bash
  mkdir -p ~/.librewolf/native-messaging-hosts
  eidolon-librewolf --print-host-manifest > ~/.librewolf/native-messaging-hosts/eidolon_librewolf.json
  ```

  On Linux home-manager's `programs.librewolf.nativeMessagingHosts` writes to
  `~/.librewolf/native-messaging-hosts/`; a stock Firefox reads
  `~/.mozilla/native-messaging-hosts/`. The manifest's `path` must be absolute,
  and `--print-host-manifest` prints it that way for the binary that ran.

## Install

1. The host binary — see Prerequisites.

2. The plugin directory:

   ```bash
   eidolon plugins install noah427/eidolon-plugins librewolf

*(This repository is a fork of `dxcently/eidolon-plugins`; the install line above names the fork, because the fork is where this plugin ships from.)*
   eidolon plugins trust librewolf
   for v in status tabs read structure field_value click type select set_checked \
            submit screenshot download events watch scroll navigate back detach; do
     eidolon plugins grant librewolf_$v file:~/.config/eidolon/librewolf.token
   done
   ```

   **There is no `service approve` / `service start` step.** This plugin declares
   no `service:` block: the process that has to be running is the one LibreWolf
   spawns, and eidolon cannot start a browser. Everything else an install does —
   the vouch for the verbs, the grant for the token file — is the same as any
   other plugin.

3. Load the extension and install the host manifest — see Prerequisites.

### Declared browser events

`librewolf_events` is a separately gated read-only source for the harness's
`plugin_event` wait condition. `document_ready` uses `{tab_id}` and counts readiness
restorations as well as new documents. Read its `{epoch,seq,holds}` before arming.

`librewolf_watch {tab_id,selector}` installs one **DOM-presence** observer per tab,
replacing its previous subscription. It returns `filter` (including `watch_id`) and
`epoch`, `seq`, `holds`. Install comes before initial inspection in one injected JS
turn. Initial presence sets the level without an appearance edge. Use the returned
filter and cursor with explicit `when: "level"` or `when: "edge"`:

```json
{"plugin_event":{"event":"librewolf_control_appeared","filter":{"tab_id":7,"watch_id":"<returned watch_id>"},"since":{"epoch":"<returned epoch>","seq":0},"when":"level"}}
```

The observer sees child-list and attribute mutations, not layout, focus, or input
property changes; selectors containing `:` are refused. Mutations are delivered
in batches, so an element added and removed within one JavaScript task may never
register as present. Records stay in the extension sandbox, bounded to 256; the
harness's gated source calls sample them. There is no extra polling loop. A replaced
watch, detached tab, new document or conflicting document identity makes the old cursor terminal. Reinstall to
observe the new document. Revocation attempts best-effort observer disposal; even
if a permission loss prevents cleanup, the old subscription cannot be read. An install
whose reply loses its document race may leave one bounded orphan until replacement
or revocation. `requires_subscription` is declaration metadata; watch-id validation
at the source is what enforces installation, not that flag itself.

`delta:true` returns only bounded event metadata, never page text. Typing in
contenteditable editors remains unsupported pending real-editor verification.

### The `downloads` permission, and the one thing an assistant cannot do

The origin check constrains only the **initial URL**, not redirects. A disposable
LibreWolf 156 probe saved another origin's bytes after an API-started same-origin
302 while `DownloadItem.url` still named the initial URL. Gecko exposed no
`finalUrl` field. This plugin does not claim redirect confinement and adds no
`webRequest` permission to inspect it.


`librewolf_download` needs Firefox's `downloads` permission. It is **optional**: the
extension declares it in `optional_permissions`, and until you grant it that verb answers
*"the downloads permission is not granted…"* and does nothing else. **No assistant call can
grant it or prompt for it** — `permissions.request()` may only run inside a user-action
handler, and a tool call is not one — so grant it yourself:

> `about:addons` → eidolon librewolf bridge → **Permissions** → enable **Download files**.

Firefox keeps an optional permission you granted, across disable/enable cycles, until you
take it back in the same place. Nothing in this plugin ever asks for it at runtime; the
extension only *checks* that it is held.

### Popups, new tabs, and what one click does not enable

A page can open another tab or a popup — `window.open`, `target=_blank`, a link in a
page. That tab is a **separate tab**, and none of what the click on the opener did
extends to it:

- the **enablement** is per tab. There is no path here that enables a tab without a
  click on it, and no path that carries an enablement from an opener to a popup it
  opened;
- the **site permission** the opener's click asked for (`https://example.test/*`) is
  Firefox's per-origin permission, but this bridge's boundary is one record per tab.
  A popup on the same origin that nobody clicked is not in `librewolf_tabs` as
  enabled, and every acting verb refuses with the tab id to click;
- the **refs** of the opener's outline name elements of the opener's document, not the
  popup's. A ref taken before the popup opened is refused against the popup.

**To enable a popup**, click the extension's toolbar button *on the popup itself*,
**when the popup has a toolbar showing the button**. A popup window carries whatever
chrome the `window.open` features asked for; `toolbar=no`, or a popup opened without a
toolbar, leaves nowhere to click, and the bridge cannot enable that tab from here — it
does not follow a popup, and it does not move one into a tab. `librewolf_tabs` already
queries every window (`tabs.query({})` has no window filter), so a popup that is *not*
in the list is not hidden in another window: it may have no toolbar, it may be a
private-window tab this extension is not allowed to see, or it may be gone. In a hidden
toolbar case, open the same address in an ordinary tab and click the button there.
`librewolf_tabs` reports `opened_from` — the tab a popup or a `target=_blank` tab came
from, as the browser reports it — and `opened_from_enabled`; both are provenance, so a
reader can tell that the tab is the one the page just opened, and that it still needs
its own click. The `librewolf_status` record of such a tab carries the same fact as
`opened_from` and a
note saying that provenance is not enablement.

What the bridge does **not** do: follow a popup, enable it, or read it because its
opener was enabled. Nor does it close a popup, or move one into a tab. A tab that a
popup opens is invisible until it is clicked, except as a title and an id in
`librewolf_tabs`.

### Downloads by ref, and a region of a capture

`librewolf_download` names **one** target: a `url`, or a `ref` from
`librewolf_structure`. A ref is resolved **inside the page**, against the document it
was handed out for, to an absolute http(s) address on the document's own origin — a
link's `href`, or an element's `src`/`currentSrc`. Only that address crosses back; the
element does not, and nothing is written to it. Another origin is refused in the page
and again in the background, because the request would carry this browser's cookies for
that host. A ref from an earlier outline, or from another document, is refused; a call
naming both a url and a ref is refused here, before anything is sent.

Credentials embedded in an address (`https://user:secret@example.test/...`) are not
part of an origin, so they would pass the origin check; a download carries them and the
browser writes them into its own download record. They are refused, by url and by ref,
in the page and again in the background. A redirect after the first same-origin request
is still the browser's to follow, and the answer does not claim to confine where the
bytes finally come from.

`librewolf_screenshot` takes an optional `region` — `{x, y, w, h}` in CSS pixels,
whole numbers, `x`/`y` non-negative, `w`/`h` at least one — **or** an optional `ref`
from `librewolf_structure`, and not both. A ref is the way to capture an element
without computing coordinates: the page scrolls it into view (centred, or aligned to
its top when it is taller than the viewport), clips its border box to the visible
viewport, and refuses rather than guessing when the element is not rendered, cannot be
brought into view, is covered at its centre by another element, or moves while the
picture is taken. A partly covered target is still captured, with `occluded: true` and
the `visible_fraction` of sampled points that hit it, so the answer never presents an
occluder as the target. The answer's `region` is the rectangle the bytes actually are
of, not the caller's request. A region must fit the viewport the tab reports, or the
call is refused and says the viewport's size: bring the part you want into view with
`librewolf_scroll` first, or use a ref.

The crop is drawn by the browser's own canvas. Its scale is **measured from the
captured bitmap** against the viewport in CSS pixels, not assumed to be
`devicePixelRatio`: a bitmap rounded to whole device pixels, a fractional display
scale or browser zoom can all make `bitmap.width / viewport.width` differ from `dpr`,
and using `dpr` there crops the wrong rectangle or past the bitmap's edge. The measured
`pixel_scale` is in the answer. A browser without `createImageBitmap`/`OffscreenCanvas`
refuses rather than saving the whole viewport under a region's name. The capture's own
limits are unchanged — it is still of the window's visible tab, checked before and
after, and still not atomically bound to it.

## Verify

```bash
curl -s http://127.0.0.1:8091/health
# {"enabled_tabs":0,"browser_connected":true,"status":"ok"}
eidolon tools | grep -c '"name": "librewolf_'
# 18
```

`browser_connected: false` means no browser has the extension loaded and talking
to this host. `enabled_tabs: 0` means nobody has clicked the toolbar button on a
tab yet — and nothing the tools can say changes that.

The action-outcome layer is driven against the shipped `background.js` with a fake
`browser` and a fake DOM, so the code strings the extension injects are actually
run — not a mock of the observation:

```bash
bash tests/librewolf/js/run.sh      # 53 checks, no browser, no network
```

The code-generating functions added for popups, download-by-ref, screenshot-by-ref and
regions have a small harness of their own, in this checkout where the one above is not:

```bash
node librewolf/extension/selftest.js   # 28 checks, no browser, no network
```

The two pieces that only a browser can prove — that a ref is scrolled into a real
viewport and clipped to it, and that a crop's returned bytes really are the pixels of
the rectangle it was given — have a real-browser test. It extracts those functions
unmodified from `background.js` and runs them in an isolated headless Chromium with a
throwaway profile (`CHROMIUM` overrides the binary). It draws four distinct colour
quadrants, crops each, and reads the returned pixels; it also crops a bitmap of a
different size to prove the scale is measured, not taken from `devicePixelRatio`. It
does not load the extension, touch a profile, or use the network:

```bash
node librewolf/extension/browser_test.js
```

It pins a changed click (a checkbox's own state, focus, a dialog, a counted
mutation), a click that observes no change (`dispatched: true`, `outcome:
"unchanged"` — never failure), a disabled control (`unavailable` with a reason,
nothing dispatched), a valid submit (event fired, default not prevented,
navigation possible), a validation refusal (`unavailable` /
`constraint_validation`), a prevented submit (`blocked`), and a ref from another
snapshot (refused, nothing runs). The wider fake-browser and disposable-headless
harnesses that this README describes below are not part of this checkout; the
focused harness is what this branch ships and runs.

The checks that need no browser but do need the real binary — the native framing,
the token file's rules, the launch arguments, and the generation/document binding
including a same-URL reload and a revocation that races a read — are a fake
extension on the other end of a pipe:

```bash
cargo test -p eidolon-librewolf
```

Two harnesses, and what each one is evidence of:

```bash
# no browser: every verb's answer when the bridge is not running
t=$(mktemp -d); HOME=$t XDG_CONFIG_HOME=$t/cfg XDG_STATE_HOME=$t/state XDG_DATA_HOME=$t/data \
  bash tests/librewolf/run.sh

# a disposable headless LibreWolf, its own profile and temp HOME, local pages
t=$(mktemp -d); HOME=$t XDG_CONFIG_HOME=$t/cfg XDG_STATE_HOME=$t/state XDG_DATA_HOME=$t/data \
  bash tests/librewolf/throwaway.sh
```

The second one drives a real browser end to end: the browser spawns this host,
the extension connects, a page's text and outline come back, a new document ends
the attachment, a second attach works, `detach` ends it, and stopping the browser
takes the host with it. **It does not cover the toolbar click.** A headless
browser has no toolbar, so that harness *substitutes* the click with a test-only
trigger and a host permission for the local test origin, in a copy of the
extension. **The real click and the `activeTab` grant it creates are not covered
by any automated check here**; they need a person and a visible browser, and that
acceptance step is separate on purpose.

## The trust boundary, said exactly

There are three different things here and it is easy to let one stand in for
another. Say which is which:

- **The vouch is for the verb, not for the page.** `eidolon plugins trust
  librewolf` records a standing yes for `librewolf_read` on these exact bytes.
  After that, a read runs with no person in the loop — which is the intended
  shape, because the person in the loop is the click, not a prompt. `tabs`,
  `status`, `read` and `structure` are declared `read_only` because they change
  nothing in the browser; `click`, `type`, `scroll`, `navigate`, `back` and
  `detach` are `mutating` because they change the page's state or the bridge's.
  A tool that is *sensitive* is not the same as a tool that *mutates*, and
  labelling a read `mutating` would only buy a prompt, not a check. If an operator
  would rather be asked on every read, the class is a one-line change and the gate
  will ask — but that is a choice about prompts, not about exposure.
- **The click is the consent for the content.** A click enables exactly one tab,
  and nothing in this plugin can enable, renew, or re-use one: there is no verb
  that enables a tab, `librewolf_status` reports what the clicks created, and every
  other verb refuses when a tab is not enabled. `activeTab` is granted to that
  click and to nothing else; the site permission the click asks for is what lets
  control survive a same-origin navigation. Firefox documents `activeTab` as tied
  to the document it was given for, and this plugin does not depend on that: **it
  withdraws the document itself** the moment the browser says the tab is loading,
  ends the enablement on a cross-origin navigation, on the tab's close, on a
  browser restart, on a host that goes away, and on any navigation that arrives
  while a click is still being confirmed. A second click on the same tab is the
  revocation, and it releases the site permission when no other enabled tab needs
  it.
- **The token is the transport's authentication, and nothing more.** The
  endpoint is loopback-only and wants `Bearer <token>` from
  `~/.config/eidolon/librewolf.token` (mode 0600), exactly as `eidolon-browser`
  does. Any process running as the same user that can read that file can call
  `/call`; `allowed_extensions` in the host manifest is the *browser's*
  enforcement of which add-on may spawn this host, not an authentication of
  whoever is on the other end of stdin. The host checks both the add-on id the
  browser passes and the one the extension's `hello` carries, because a
  page-facing component is not something to take on trust — but neither check
  makes the loopback endpoint safe against a same-user process, and nothing here
  pretends otherwise.

What the assistant can therefore see: exactly what is rendered in the tabs a
person clicked on, including anything those tabs display from an authenticated
session — and only while those documents are loaded. It cannot see cookies,
history, or the contents of a tab nobody enabled. It *can* list every tab's title
and id (`librewolf_tabs`), which is metadata the operator asked for and which
grants nothing: a listed tab still refuses every verb until a person clicks its
toolbar button.

## Limits, in the answer of every call

- **The outline carries names, never contents.** A name comes from `aria-label`,
  `alt`, `title`, `placeholder`, an associated `<label>`, the `name` attribute, or
  the element's rendered text — and for a `textarea` or a `select` not even the
  rendered text, because there it *is* the value. The outline reads no `.value`; a
  control's value has its own door, `librewolf_field_value`. An element that is not
  rendered is not in the outline and the walk stops at it, so a
  `display:none`, `hidden`, `visibility:hidden` or `opacity:0` subtree keeps its
  contents to itself, and `input[type=hidden]` is skipped by type rather than by
  trusting the stylesheet. The cost of the last rule is over-skipping: content a page
  animates in from `opacity:0` is absent until it is visible.
- **`read` returns rendered text only.** `innerText`, with no `textContent`
  fallback: a page whose visible text is empty reads as empty rather than handing
  back the hidden and `<script>` text a person cannot see. A form control's value is
  not in `innerText` either, a password field's included.
- **The token file is checked, not assumed.** A token is used only if it is a
  regular file, owned by this user, mode 0600, opened without following a symlink;
  otherwise the host refuses and says what to do. A missing one is created with
  `create_new` — never truncating, never clobbering a concurrent start, which is
  re-read instead — and an *empty* file is a refusal, not something to overwrite.
- **The launch arguments are read as positions.** Firefox starts a native host with
  the manifest path and then the add-on id; both are checked as such, so a wrong id
  that happens to lack an `@` is refused rather than waved through.
- **DOM-derived, not an accessibility tree.** WebExtensions have no
  accessibility API, so `librewolf_structure` walks the DOM for headings, links,
  buttons, form controls and landmark elements and reports roles read from tags
  and `role` attributes. It is not the tree `browser_snapshot` prints.
- **No `confine` and no network guarantee.** `browser_open`'s `confine` works
  because the browser is ours and every request leaves through a proxy that
  refuses other origins. There is no such boundary here: the page was loaded by
  the operator's browser, with their cookies, and it goes where it goes. The
  boundary this plugin has is *which document* it will read, not where the
  document may travel.
- **The document dies with the next document; the enablement does not.** A reload,
  a same-origin link, a form post and a same-origin redirect each load a new
  document: the identity moves at once — the moment the browser says the tab is
  loading, before anything knows what is coming, so nothing is read or acted on
  from a document that is on its way out — and every request and every ref issued
  for the old one is refused. The tab stays enabled while the new document is on
  the same origin, and the new document is identified by a probe when it settles.
  A navigation that *leaves* the origin is latched, and the **boundary is the
  operator's**: a **foreign-origin document loading or committing in an enabled tab
  revokes control**. The latch leans on the commit — `webNavigation.onCommitted` for
  the tab's own frame is dispatched when a document becomes the tab's, before that
  document's own script can navigate away, so it cannot be outrun — with
  `tabs.onUpdated`'s URL as the cheap first line. That matters because measured in
  `tests/librewolf/throwaway.sh`, a 0-second meta-refresh chain out to a second
  local origin and straight back was latched in one run and left enabled in another
  — a race between the page and the `onUpdated` URL — and runs after the commit
  latch ended it every time. The URL comes from the event and, when the platform
  withholds it, from `tabs.get` (`tabs` is the permission that makes a tab's URL
  visible for every tab).
  **Server-side redirects are the separate case, and are not treated as a blocker:**
  a 302 chain that goes out and comes back *without a foreign document ever
  loading or committing* is not covered by this latch. The documented Firefox
  `webNavigation` event list carries no `onBeforeRedirect` (MDN, *webNavigation*:
  onBeforeNavigate, onCommitted, onDOMContentLoaded, onCompleted,
  onCreatedNavigationTarget, onErrorOccurred, onHistoryStateUpdated,
  onReferenceFragmentUpdated, onTabReplaced), so no extension is *documented* a hop
  event to listen for; whether some other seam could see one is not something this
  repo has established. Closing it would take blocking `webRequest` over all hosts,
  A commit whose URL the browser does not supply — or supplies as something other
  than an http(s) address — **fails closed**: the URL describes a moment that has
  passed, and a `tabs.get` taken afterwards cannot reconstruct it, so rather than
  reading a tab that has already returned as "same origin" the enablement ends, with
  a reason saying the origin could not be verified. The cost of that direction is
  stated and not hidden: on a platform that dispatched commits with no URL, a
  same-origin navigation would end control as well. Measured here, LibreWolf 156
  supplies the URL for every commit, so same-origin continuity is unaffected.
- **An injected run cannot be recalled, and a refusal is not an undo.** Once a read
  or an action has been handed to the content process, that process runs it; what
  the extension refuses afterwards is the *answer*. For a read or an outline that
  costs nothing — nothing comes back. For `librewolf_click`, `type`, `scroll`,
  `navigate` and `back` it means the page may already have changed: if a tab's
  enablement ends while such a request is in flight, the answer says exactly that
  ("the page may already have been changed by it — an injected run cannot be
  recalled once it is dispatched — so this is an answer refused, not an action
  undone") rather than claiming nothing ran. Holding a run open on purpose while
  the tab is disabled is how this was pinned — the click lands *and* the answer is
  refused, and both are asserted — but that harness is not part of this checkout,
  so the host half is what `service/tests/fake_extension.rs` still covers here.
  Emptying that window would take a
  serialization point between revocation and dispatch — a queue that delays the
  revocation until an in-flight action has answered, or one that refuses to dispatch
  while a revocation is being processed — which is a design decision for an
  operator, not something this file does on its own.
  - **The token is the transport's authentication, and nothing more.** The
  endpoint is loopback-only and wants `Bearer <token>` from
  `~/.config/eidolon/librewolf.token` (mode 0600), exactly as `eidolon-browser`
  does. Any process running as the same user that can read that file can call
  `/call`; `allowed_extensions` in the host manifest is the *browser's*
  enforcement of which add-on may spawn this host, not an authentication of
  whoever is on the other end of stdin. The host checks both the add-on id the
  browser passes and the one the extension's `hello` carries, because a
  page-facing component is not something to take on trust — but neither check
  makes the loopback endpoint safe against a same-user process, and nothing here
  pretends otherwise.

What the assistant can therefore see: exactly what is rendered in the tabs a
person clicked on, including anything those tabs display from an authenticated
session — and only while those documents are loaded. It cannot see cookies,
history, or the contents of a tab nobody enabled. It *can* list every tab's title
and id (`librewolf_tabs`), which is metadata the operator asked for and which
grants nothing: a listed tab still refuses every verb until a person clicks its
toolbar button.

## Limits, in the answer of every call

- **The outline carries names, never contents.** A name comes from `aria-label`,
  `alt`, `title`, `placeholder`, an associated `<label>`, the `name` attribute, or
  the element's rendered text — and for a `textarea` or a `select` not even the
  rendered text, because there it *is* the value. The outline reads no `.value`; a
  control's value has its own door, `librewolf_field_value`. An element that is not
  rendered is not in the outline and the walk stops at it, so a
  `display:none`, `hidden`, `visibility:hidden` or `opacity:0` subtree keeps its
  contents to itself, and `input[type=hidden]` is skipped by type rather than by
  trusting the stylesheet. The cost of the last rule is over-skipping: content a page
  animates in from `opacity:0` is absent until it is visible.
- **`read` returns rendered text only.** `innerText`, with no `textContent`
  fallback: a page whose visible text is empty reads as empty rather than handing
  back the hidden and `<script>` text a person cannot see. A form control's value is
  not in `innerText` either, a password field's included.
- **The token file is checked, not assumed.** A token is used only if it is a
  regular file, owned by this user, mode 0600, opened without following a symlink;
  otherwise the host refuses and says what to do. A missing one is created with
  `create_new` — never truncating, never clobbering a concurrent start, which is
  re-read instead — and an *empty* file is a refusal, not something to overwrite.
- **The launch arguments are read as positions.** Firefox starts a native host with
  the manifest path and then the add-on id; both are checked as such, so a wrong id
  that happens to lack an `@` is refused rather than waved through.
- **DOM-derived, not an accessibility tree.** WebExtensions have no
  accessibility API, so `librewolf_structure` walks the DOM for headings, links,
  buttons, form controls and landmark elements and reports roles read from tags
  and `role` attributes. It is not the tree `browser_snapshot` prints.
- **No `confine` and no network guarantee.** `browser_open`'s `confine` works
  because the browser is ours and every request leaves through a proxy that
  refuses other origins. There is no such boundary here: the page was loaded by
  the operator's browser, with their cookies, and it goes where it goes. The
  boundary this plugin has is *which document* it will read, not where the
  document may travel.
- **The document dies with the next document; the enablement does not.** A reload,
  a same-origin link, a form post and a same-origin redirect each load a new
  document: the identity moves at once — the moment the browser says the tab is
  loading, before anything knows what is coming, so nothing is read or acted on
  from a document that is on its way out — and every request and every ref issued
  for the old one is refused. The tab stays enabled while the new document is on
  the same origin, and the new document is identified by a probe when it settles.
  A navigation that *leaves* the origin is latched, and the latch leans on the
  **commit**: `webNavigation.onCommitted` for the tab's own frame is dispatched when
  a document becomes the tab's, before that document's own script can navigate
  away, so it cannot be outrun. That matters because `tabs.onUpdated` carries the
  same URL but can deliver it *after* a fast page has already left again: measured
  in `tests/librewolf/throwaway.sh`, a 0-second meta-refresh chain out to a second
  local origin and straight back was latched in one run and left enabled in another
  — a race — and two runs after the commit latch both ended it. What "latched"
  covers is a document that **commits** outside the origin, and it is caught with
  the URL from the event or, when the platform withholds it, from `tabs.get`
  (`tabs` is the permission that makes a tab's URL visible). What it does **not**
  cover is a *server-side* redirect chain that goes out and comes back without ever
  committing a foreign document: Firefox has no `onBeforeRedirect`, so no hop of
  such a chain is reported to an extension, and the returning document is taken for
  a new document on the enabled origin. That is a residual of the platform, not a
  choice made here, and closing it would take blocking `webRequest` over all hosts
  — a much wider thing than this plugin asks for.
  - **The token is the transport's authentication, and nothing more.** The
  endpoint is loopback-only and wants `Bearer <token>` from
  `~/.config/eidolon/librewolf.token` (mode 0600), exactly as `eidolon-browser`
  does. Any process running as the same user that can read that file can call
  `/call`; `allowed_extensions` in the host manifest is the *browser's*
  enforcement of which add-on may spawn this host, not an authentication of
  whoever is on the other end of stdin. The host checks both the add-on id the
  browser passes and the one the extension's `hello` carries, because a
  page-facing component is not something to take on trust — but neither check
  makes the loopback endpoint safe against a same-user process, and nothing here
  pretends otherwise.

What the assistant can therefore see: exactly what is rendered in the tabs a
person clicked on, including anything those tabs display from an authenticated
session — and only while those documents are loaded. It cannot see cookies,
history, or the contents of a tab nobody enabled. It *can* list every tab's title
and id (`librewolf_tabs`), which is metadata the operator asked for and which
grants nothing: a listed tab still refuses every verb until a person clicks its
toolbar button.

## Limits, in the answer of every call

- **The outline carries names, never contents.** A name comes from `aria-label`,
  `alt`, `title`, `placeholder`, an associated `<label>`, the `name` attribute, or
  the element's rendered text — and for a `textarea` or a `select` not even the
  rendered text, because there it *is* the value. The outline reads no `.value`; a
  control's value has its own door, `librewolf_field_value`. An element that is not
  rendered is not in the outline and the walk stops at it, so a
  `display:none`, `hidden`, `visibility:hidden` or `opacity:0` subtree keeps its
  contents to itself, and `input[type=hidden]` is skipped by type rather than by
  trusting the stylesheet. The cost of the last rule is over-skipping: content a page
  animates in from `opacity:0` is absent until it is visible.
- **`read` returns rendered text only.** `innerText`, with no `textContent`
  fallback: a page whose visible text is empty reads as empty rather than handing
  back the hidden and `<script>` text a person cannot see. A form control's value is
  not in `innerText` either, a password field's included.
- **The token file is checked, not assumed.** A token is used only if it is a
  regular file, owned by this user, mode 0600, opened without following a symlink;
  otherwise the host refuses and says what to do. A missing one is created with
  `create_new` — never truncating, never clobbering a concurrent start, which is
  re-read instead — and an *empty* file is a refusal, not something to overwrite.
- **The launch arguments are read as positions.** Firefox starts a native host with
  the manifest path and then the add-on id; both are checked as such, so a wrong id
  that happens to lack an `@` is refused rather than waved through.
- **DOM-derived, not an accessibility tree.** WebExtensions have no
  accessibility API, so `librewolf_structure` walks the DOM for headings, links,
  buttons, form controls and landmark elements and reports roles read from tags
  and `role` attributes. It is not the tree `browser_snapshot` prints.
- **No `confine` and no network guarantee.** `browser_open`'s `confine` works
  because the browser is ours and every request leaves through a proxy that
  refuses other origins. There is no such boundary here: the page was loaded by
  the operator's browser, with their cookies, and it goes where it goes. The
  boundary this plugin has is *which document* it will read, not where the
  document may travel.
- **The document dies with the next document; the enablement does not.** A reload,
  a same-origin link, a form post and a same-origin redirect each load a new
  document: the identity moves at once — the moment the browser says the tab is
  loading, before anything knows what is coming, so nothing is read or acted on
  from a document that is on its way out — and every request and every ref issued
  for the old one is refused. The tab stays enabled while the new document is on
  the same origin, and the new document is identified by a probe when it settles.
  A navigation that *leaves* the origin is latched: an observed crossing ends the
  enablement for good. **What "observed" means is narrower than the rule sounds.**
  The latch fires on a URL the browser *reports*, and the disposable-browser run
  measures exactly that (`tests/librewolf/throwaway.sh`, step 4b): a page that
  meta-refreshes out to a second local origin and is sent straight back leaves the
  enablement **intact** — the run prints `note redirect out and back: still
  enabled` — while a page that *lands* on the other origin is revoked, with the
  origin it left named, and a read against it refused. So a chain whose
  intermediate hop the browser never reports is not latched, and the document that
  comes back is taken for a new same-origin document. That is a measurement on one
  browser and one fixture (LibreWolf 156, two local ports, a meta-refresh chain),
  not a platform guarantee; `tests/librewolf/README.md` says what the harness is
  and is not evidence of.
  - **The token is the transport's authentication, and nothing more.** The
  endpoint is loopback-only and wants `Bearer <token>` from
  `~/.config/eidolon/librewolf.token` (mode 0600), exactly as `eidolon-browser`
  does. Any process running as the same user that can read that file can call
  `/call`; `allowed_extensions` in the host manifest is the *browser's*
  enforcement of which add-on may spawn this host, not an authentication of
  whoever is on the other end of stdin. The host checks both the add-on id the
  browser passes and the one the extension's `hello` carries, because a
  page-facing component is not something to take on trust — but neither check
  makes the loopback endpoint safe against a same-user process, and nothing here
  pretends otherwise.

What the assistant can therefore see: exactly what is rendered in the tabs a
person clicked on, including anything those tabs display from an authenticated
session — and only while those documents are loaded. It cannot see cookies,
history, or the contents of a tab nobody enabled. It *can* list every tab's title
and id (`librewolf_tabs`), which is metadata the operator asked for and which
grants nothing: a listed tab still refuses every verb until a person clicks its
toolbar button.

## Limits, in the answer of every call

- **The outline carries names, never contents.** A name comes from `aria-label`,
  `alt`, `title`, `placeholder`, an associated `<label>`, the `name` attribute, or
  the element's rendered text — and for a `textarea` or a `select` not even the
  rendered text, because there it *is* the value. The outline reads no `.value`; a
  control's value has its own door, `librewolf_field_value`. An element that is not
  rendered is not in the outline and the walk stops at it, so a
  `display:none`, `hidden`, `visibility:hidden` or `opacity:0` subtree keeps its
  contents to itself, and `input[type=hidden]` is skipped by type rather than by
  trusting the stylesheet. The cost of the last rule is over-skipping: content a page
  animates in from `opacity:0` is absent until it is visible.
- **`read` returns rendered text only.** `innerText`, with no `textContent`
  fallback: a page whose visible text is empty reads as empty rather than handing
  back the hidden and `<script>` text a person cannot see. A form control's value is
  not in `innerText` either, a password field's included.
- **The token file is checked, not assumed.** A token is used only if it is a
  regular file, owned by this user, mode 0600, opened without following a symlink;
  otherwise the host refuses and says what to do. A missing one is created with
  `create_new` — never truncating, never clobbering a concurrent start, which is
  re-read instead — and an *empty* file is a refusal, not something to overwrite.
- **The launch arguments are read as positions.** Firefox starts a native host with
  the manifest path and then the add-on id; both are checked as such, so a wrong id
  that happens to lack an `@` is refused rather than waved through.
- **DOM-derived, not an accessibility tree.** WebExtensions have no
  accessibility API, so `librewolf_structure` walks the DOM for headings, links,
  buttons, form controls and landmark elements and reports roles read from tags
  and `role` attributes. It is not the tree `browser_snapshot` prints.
- **No `confine` and no network guarantee.** `browser_open`'s `confine` works
  because the browser is ours and every request leaves through a proxy that
  refuses other origins. There is no such boundary here: the page was loaded by
  the operator's browser, with their cookies, and it goes where it goes. The
  boundary this plugin has is *which document* it will read, not where the
  document may travel.
- **The document dies with the next document; the enablement does not.** A reload,
  a same-origin link, a form post and a same-origin redirect each load a new
  document: the identity moves at once — the moment the browser says the tab is
  loading, before anything knows what is coming, so nothing is read or acted on
  from a document that is on its way out — and every request and every ref issued
  for the old one is refused. The tab stays enabled while the new document is on
  the same origin, and the new document is identified by a probe when it settles.
  A navigation that *leaves* the origin is latched: an observed crossing ends the
  enablement for good, and a redirect chain that returns to where it started does
  not re-enable anything. **What "observed" means is not measured here**: the latch
  fires on a URL the browser reports, and nothing in this repo has checked what
  Firefox reports for the hops of a cross-origin redirect chain — `throwaway.sh`
  serves one origin only, so its pages cannot exercise one. Until a fixture with
  two origins measures that, the honest statement is that a chain whose
  intermediate hops the browser never reports is not latched, and the returning
  document is treated as a new document on the same origin. A tab's close, a browser restart, and the host going
  away each end it too, and a navigation that arrives while a click is still being
  confirmed withdraws that click.
- **A document is named by a nonce, not by its address and not by its clock.** The
  identity is a random value the extension keeps in the content script's **own
  world** — on the sandbox's global, not on the page's window and not in the DOM. It
  is created the first time this extension looks at a document, so a reload at the
  *same URL* gets a fresh one, whether or not any revocation event arrived and
  whatever the clock reads. Both halves compare it for equality, and the host
  refuses an attachment that does not name its document.

  That rests on two things about the platform, and both are **checked on every run**
  of `tests/librewolf/throwaway.sh` rather than assumed: the injected script's
  `globalThis` is not the page's window (`global-distinct`), a value there survives
  between two `executeScript` calls in one document (`fresh: true` then
  `fresh: false`), and the page's own script sees `nothing`. If a future LibreWolf
  changed either, that run fails and says so.

  `performance.timeOrigin` is kept beside the nonce as a second, independent check.
  It is a **discriminator, not an identity document**: nothing promises it is unique,
  and LibreWolf ships `privacy.resistFingerprinting = true`, which is exactly the
  sort of setting that coarsens clocks. Measured here it is not coarsened — three
  documents of one tab reported `…994.752`, `…378.333` and `…428.654` — but that is a
  measurement, not a guarantee, which is why the nonce carries the weight and a
  mismatch on either is a refusal.
- **Refs are a table in the content script's own world, and a ref names one
  snapshot of it.** `librewolf_structure` hands out refs of the form
  `e12-ab12cd34`: an index into an element table kept on the sandbox's own global,
  next to the document nonce, and the random id of the snapshot that filled it.
  Nothing is written into the page — not even a marker attribute — so the page
  cannot see or forge a ref, the table dies with the document that made it, and a
  snapshot replaces the table the previous one made. Both halves are checked where
  the action happens: a ref whose element has left the document, whose snapshot is
  not the current table's, or whose table belongs to another document is refused
  rather than guessed at. The snapshot id is what keeps an index from *aliasing*:
  without it an old `e1` would address whatever element a later snapshot put in
  that slot — the same document, a different element.
- **Acting is synthesized, not a person's input.** `librewolf_click` calls
  `HTMLElement.click()`, `librewolf_type` sets `value` and dispatches `input` and
  `change`, `librewolf_scroll` moves a scroll position, `librewolf_back` calls
  `history.back()`. No trusted input event is delivered, so a widget that insists
  on one (some editors, some drag targets) will not take it — and the answer says
  what was done rather than claiming more.
- **An action's outcome is bounded by its dispatch, and says so.** `click` and
  `submit` read a small set of named facts immediately after the page's own
  handlers have run, in the same document and the same task, and report them under
  `observed`. The facts are the focused element (role and name), the target's own
  state (connected, disabled, checked, selected, open, aria state), the open
  dialogs (count and names), the document's `url` and `title`, and a bounded count
  of DOM mutations (capped at 64, `capped: true` past that); `submit` adds whether
  a `submit` event fired, whether a page handler cancelled its default, and how
  many `invalid` events the form's own validation raised. Names are the outline's
  names; no form control's value is read.

  The vocabulary is deliberate. `changed` means at least one of those facts
  differed at that instant. `unchanged` means none did — **not** "the action did
  nothing": a handler may act later, or in a way none of these facts records, so a
  lasting effect still has to be confirmed with a fresh read or outline.
  `unavailable` means nothing was delivered (a disabled control; a form whose
  constraint validation refused it; a form with no `requestSubmit`), and it carries
  a `reason`. `blocked` means a submit was delivered and a page handler cancelled
  its default. For a submit that fires uncancelled, `observed.submit.navigation_possible`
  says the browser's default action is possible — not that a navigation or request
  was seen.

  A **navigation** the action starts is not observed at all. It is a different
  document, the bridge ends the enablement on it, and the next step is a fresh
  `librewolf_status`, a fresh click by the person, and a new outline. In particular,
  a link click that navigates may read as `unchanged` here because the URL, title,
  focus, dialogs and mutations were all unchanged in the instant before the
  navigation committed; that is a limit of a same-task observation, not a report
  that the link was dead. `librewolf_type` reports `text_equal` (the field holds the
  text just set, read immediately after the events were dispatched) and `connected`
  — the immediate state, not a promise that the text survives a later re-render, a
  page's own normalising of its state, or a save, and never a field's value.
- **`librewolf_navigate` is same-origin only.** A different origin is refused by
  the page-facing half *and* by the tool: a cross-origin navigation suspends the
  enablement and needs a person to click again, so no call can do it.
- **No JS verb, and no arbitrary script.** The extension runs the code strings it
  ships and nothing else: the four injected payloads are the read, the outline,
  the identity probe and the acting run. There is no `script` argument anywhere in
  the tools, and no verb that would take one. The reason is the execution context,
  not the approval: in this MV2 extension the only place `tabs.executeScript` can
  run is the content-script sandbox, which the browser hands a `browser` object
  with extension APIs on it (`runtime.sendMessage`/`connect`/`onMessage`,
  `extension.getURL`, `i18n`, `storage`, `menus.getTargetElement` — MDN,
  *Content scripts* §WebExtension APIs). Shadowing those names inside the injected
  run is not a guarantee (sloppy-mode `this` and `Function("return this")()`
  escape it), and nothing here has verified an execution context in this platform
  that has no extension API surface at all. So no JS verb ships rather than one
  shipping weakened. If arbitrary script is ever wanted, it needs *both* a
  per-call operator approval seam **and** a context that cannot reach those APIs,
  and that is a decision with a migration in it, not a flag.
- **One bridge per machine.** The host binds 127.0.0.1:8091; a second LibreWolf
  profile that spawns a second host finds the port taken and **exits** with the
  reason, rather than attaching to the instance that holds it.
- **A capture is not atomically bound to the tab you enabled.** `librewolf_screenshot` captures the tab its window is showing — `captureVisibleTab` has no argument naming the surface it captured — and it re-reads that window and its visible tab before and after the capture, refusing a tab that moved to another window. It cannot tell a tab that switched away and came back within the same window between those two samples from one that never moved, so a picture is *evidence of what was on screen*, not proof that the tab it names was the only thing that could have been. Every capture's answer says so in its own `limitation` field. A capture by `ref` is of the element's visible rectangle after the page scrolled it into view: an element covered at its centre is refused rather than photographed as its occluder, partial coverage is reported as `occluded` with a `visible_fraction`, and a target or viewport that changes between the measurement and the pixels is refused.
- **Page text is untrusted data.** Every answer says so. Nothing in it is
  interpreted, stored, or put back into a page.
- **This host outlives nothing.** It exits when the browser closes the native
  messaging port, or when the extension has said nothing for 30 s
  (`EIDOLON_LIBREWOLF_SILENCE_S` to change it). Both are needed: end of stream is
  *not* a reliable "the browser is gone", because a content process can hold the
  write end of that pipe, and reparenting is not one either — measured on this
  machine, a host whose browser was still running had already been reparented to
  init. A host that outlived its browser would hold :8091 and answer the tools
  about a session that is no longer there. The extension sends a heartbeat; the
  host treats silence as death.
- **No diagnostic may kill the shutdown path.** The browser collects this
  process's stderr into its console, and that pipe breaks the moment the browser
  dies. `eprintln!` panics on a broken pipe — which killed the thread trying to
  end the host, and is how a host came to outlive its browser during this work.
  Nothing here uses it; the rule is pinned by a test in
  `service/tests/fake_extension.rs`.

## Uninstall

```bash
eidolon plugins uninstall librewolf
rm -f ~/.librewolf/native-messaging-hosts/eidolon_librewolf.json
rm -f ~/.config/eidolon/librewolf.token
```

Then remove the extension in LibreWolf (`about:debugging` → This Firefox →
Remove) if it was loaded as a temporary add-on, and stop the browser: the host
process exits with the native messaging port. The vouch rows stay in
`~/.config/eidolon/policy.permits.rn`; `eidolon plugins untrust librewolf` drops
them.

## Settings

| variable | default | |
|---|---|---|
| `EIDOLON_LIBREWOLF_PORT` | `8091` | change `base_url` in every `tools/librewolf_*.rn` to match |
| `EIDOLON_LIBREWOLF_TOKEN_FILE` | `~/.config/eidolon/librewolf.token` | change `token_file` in the tools to match |

## How it works

`service/` is the Rust crate, and one process with two faces. LibreWolf starts it
because the extension's host manifest names it, and it speaks the native
messaging wire on stdio; at the same time it binds 127.0.0.1:8091 and serves the
tools. `src/frame.rs` is the length-prefixed wire, `src/state.rs` is the record of
what the browser told us — the enabled tabs, each with the document it is showing —
and the rule that an answer is returned only for the tab *and the document* it was
asked about, and `src/main.rs` is the endpoint and the stdio channel. The
extension is `extension/`: an MV2 persistent background page with
`nativeMessaging`, `activeTab` and `tabs`, and one optional host permission it
asks for per click and releases when the last tab on that host is disabled.

The extension sends a heartbeat every five seconds, and anything at all from it
resets the host's clock (see the last two Limits). `cargo test -p eidolon-librewolf`
runs the unit tests and `tests/fake_extension.rs`, which drives the real binary
over a real pipe and a real socket with a scripted extension on the other end —
including a same-URL reload, a revocation racing a read, a silence that must end
the host, and a broken stderr that must not.
