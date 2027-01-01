# praevenio_pi

Offer the channels of the **Pi's waker seat** (Meli on Ἑστία — hestia-server's
Fluxer bot) to the Eidolon roster as **plugin peers**. This plugin holds no
transcript, no session and no waker: it answers the host's same-user peer
socket on this machine and forwards to the Pi's door over HTTPS through its
tunnel with a bearer token. The far side owns the waker and the conversation; what
the relay returns is that door's claims, never a receipt.

One plugin per remote box: this is the Pi's, alongside `praevenio_heqat` (same
service binary, its own `--plugin` name, URL and token). The source key stays
the seat's name, `fluxer`, on both boxes.

## What it offers

The manifest declares one peer source, `fluxer` — one credentialed seat (the
remote bot and its gateway) — and marks it **public**, so every destination
needs its own vouch, once, by address:

- `plugin:praevenio_pi:fluxer/<conversation-key>` — the key is the far
  side's stable conversation id (a Fluxer channel or thread id), never a list
  position and never a local session id.
- `state` is the door's claim: `background` while the seat answers (a waker
  exists, no process between messages). The door never claims `unreachable` —
  a down door, an unknown source or a bad reply is the relay's hole to report,
  and the host shows it as a `peer_hole` rather than inventing a row.
- A send is **deliver and wake**: the relay posts the text to the door, which
  wakes the conversation's turn, and returns `queued` and `wake` as two
  separate claims. The host's own budget applies on this side (4 sends a minute
  per source by default).

The socket is `$XDG_RUNTIME_DIR/eidolon/.plugin-praevenio_pi.sock` (0600,
same user; `/tmp/eidolon` when `XDG_RUNTIME_DIR` is unset), one newline-delimited
JSON request and one reply per connection. The harness also checks that the
listening process is the executable the operator approved, so the service
approval must be made on a harness that records it.

## Door contract (hestia-server side)

- `GET /health` — unauthenticated, `{"ok":true}`.
- `GET /peers?source=<source>` with `Authorization: Bearer <token>` →
  `[{"id":"<conversation-key>","state":"background"}]` — the seat's channels
  that have a transcript, sorted by id. Unknown source: 404. The relay always
  sends `source`.
- `POST /deliver` with the same bearer auth and body
  `{"source":"fluxer","conversation":"<key>","text":"…","from":"<sender session stem or null>","id":"<idempotency key>"}`:
  - fresh delivery → `200 {"queued":true,"wake":true}`;
  - duplicate `id` → `200 {"queued":false,"wake":false,"duplicate":true}` (the
    relay reports `queued:false`);
  - validation failure → `400 {"error":"…"}`; unknown source → `404`; missing
    or bad bearer → `401`.
- The door decides the author and wake hint the seat sees: `from` is
  attribution, not authentication.

## Prerequisites

Linux, with Nix flakes or a Rust toolchain, an Eidolon harness that knows
plugin peer sources, and a running hestia-server on the Pi whose door answers
on `127.0.0.1:8099`, published only through the cloudflared tunnel at
`https://hestia.rdct.dev` (a loopback `http://` URL is allowed for local
testing).

Put the relay's bearer token in a private regular file owned by the user, mode
0600 (the copy on this desktop is `~/.config/eidolon/secrets/praevenio-door-pi.key`):

```bash
token="$HOME/.config/eidolon/secrets/praevenio-door-pi.key"
test -f "$token" && test -s "$token" && test -O "$token" && test ! -L "$token"
test "$(stat -c %a "$token")" = 600
```

## Install

The relay binary is shared with `praevenio_heqat`. With Nix:

```bash
nix profile install .#praevenio_relay
```

Without Nix:

```bash
cargo install --locked --path praevenio_relay/service
```

Install the plugin from this repository:

```bash
eidolon plugins install noah427/eidolon-plugins praevenio_pi
```

For an unpublished checkout use this **instead** of the GitHub command. Set
`PRAEVENIO_REV` to the local Git revision containing the reviewed files if it
is not `HEAD`. Git does not install uncommitted files.

```bash
eidolon plugins install "file://$PWD" praevenio_pi --ref "${PRAEVENIO_REV:-HEAD}"
```

Installing does not trust or start anything. Run these separate steps after
reviewing the manifest and the service:

```bash
command -v eidolon-praevenio
eidolon plugins trust praevenio_pi @peers
eidolon plugins service approve praevenio_pi
# approve each public destination once, by the address `peers` prints:
eidolon plugins trust praevenio_pi plugin:praevenio_pi:fluxer/<conversation-key>
```

Start the service with the door's address and the token file:

```bash
PRAEVENIO_URL="https://hestia.rdct.dev" \
PRAEVENIO_TOKEN_FILE="$HOME/.config/eidolon/secrets/praevenio-door-pi.key" \
  eidolon plugins service start praevenio_pi
```

| Environment variable | Meaning |
|---|---|
| `PRAEVENIO_URL` | Base URL of the Pi's door, required. `https` (loopback `http` allowed). |
| `PRAEVENIO_TOKEN_FILE` | Private regular file (0600) holding the bearer token for that door; default `~/.config/eidolon/secrets/praevenio-relay.key`. |
| `PRAEVENIO_SOURCE` | The remote seat's source key; default `fluxer`, the one the pinned manifest declares. |

Stop it with `eidolon plugins service stop praevenio_pi`. Editing `plugin.rn`
changes its hash: the `@peers` vouch and every destination vouch pin the
manifest that offered them and ask again, and the service approval must be
made again so it records the executable the socket verifies.

## Verify

These checks do not post or display chat history:

```bash
command -v eidolon-praevenio
eidolon plugins --dir ~/.config/eidolon/plugins | grep -A6 '^praevenio_pi '
eidolon peers --json | grep -c '"plugin:praevenio_pi:fluxer/' || true
```

With the service running and the door reachable, `eidolon peers --json` (or
the TUI peers page) shows the seat's conversations under `plugin_peers`, each
with its `state` claim, or a `peer_hole` if the door cannot be reached. A send
through the roster reports `queued` and `wake_requested` as claims.
