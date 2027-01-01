# praevenio_heqat

Offer the channels of the **Praevenio seat on heqat** (Sir_Knight's Fluxer
bot) to the Eidolon roster as **plugin peers**. This plugin holds no
transcript, no session and no waker: it answers the host's same-user peer
socket on this machine and forwards to the remote Praevenio door over HTTPS
with a bearer token. The far side owns the waker and the conversation; what
the relay returns is that door's claims, never a receipt.

One plugin per remote box: a relay for the Pi would be `praevenio_pi` (same
service binary, its own `--plugin` name, URL and token), giving
`plugin:praevenio_pi:fluxer/<key>`. The Praevenio source key stays the seat's
name (`fluxer`) on both boxes.

## What it offers

The manifest declares one peer source, `fluxer` — one credentialed seat (the
remote bot and its gateway) — and marks it **public**, so every destination
needs its own vouch, once, by address:

- `plugin:praevenio_heqat:fluxer/<conversation-key>` — the key is the far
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

The socket is `$XDG_RUNTIME_DIR/eidolon/.plugin-praevenio_heqat.sock` (0600,
same user; `/tmp/eidolon` when `XDG_RUNTIME_DIR` is unset), one newline-delimited
JSON request and one reply per connection. The harness also checks that the
listening process is the executable the operator approved, so the service
approval must be made on a harness that records it.

## Door contract (Praevenio side)

- `GET /health` — unauthenticated, `{"ok":true}`.
- `GET /peers?source=<source>` with `Authorization: Bearer <token>` →
  `[{"id":"<conversation-key>","state":"background"}]` — every conversation
  under the source's state directory that has a transcript, sorted by id.
  Unknown source: 404. The relay always sends `source`.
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
plugin peer sources, and a running Praevenio on heqat whose door is reachable
at an HTTPS base URL (here `https://heqat.rdct.dev/praevenio`; a loopback
`http://` URL is allowed for local testing).

Put the relay's bearer token in a private regular file owned by the user, mode
0600 (the copy on this desktop is `~/.config/eidolon/secrets/praevenio-door-heqat.key`):

```bash
token="$HOME/.config/eidolon/secrets/praevenio-door-heqat.key"
test -f "$token" && test -s "$token" && test -O "$token" && test ! -L "$token"
test "$(stat -c %a "$token")" = 600
```

## Install

Put the service on `PATH`. With Nix:

```bash
nix profile install .#praevenio_heqat
```

Without Nix:

```bash
cargo install --locked --path praevenio_heqat/service
```

Install the plugin from this repository:

```bash
eidolon plugins install noah427/eidolon-plugins praevenio_heqat
```

For an unpublished checkout use this **instead** of the GitHub command. Set
`PRAEVENIO_REV` to the local Git revision containing the reviewed files if it
is not `HEAD`. Git does not install uncommitted files.

```bash
eidolon plugins install "file://$PWD" praevenio_heqat --ref "${PRAEVENIO_REV:-HEAD}"
```

Installing does not trust or start anything. Run these separate steps after
reviewing the manifest and the service:

```bash
command -v eidolon-praevenio
eidolon plugins trust praevenio_heqat @peers
eidolon plugins service approve praevenio_heqat
# approve each public destination once, by the address `peers` prints:
eidolon plugins trust praevenio_heqat plugin:praevenio_heqat:fluxer/<conversation-key>
```

Start the service with the door's address and the token file:

```bash
PRAEVENIO_URL="https://heqat.rdct.dev/praevenio" \
PRAEVENIO_TOKEN_FILE="$HOME/.config/eidolon/secrets/praevenio-door-heqat.key" \
  eidolon plugins service start praevenio_heqat
```

| Environment variable | Meaning |
|---|---|
| `PRAEVENIO_URL` | Base URL of the remote Praevenio door, required. `https` (loopback `http` allowed). The door's path prefix (`/praevenio`) is part of it. |
| `PRAEVENIO_TOKEN_FILE` | Private regular file (0600) holding the bearer token for that door; default `~/.config/eidolon/secrets/praevenio-relay.key`. |
| `PRAEVENIO_SOURCE` | The remote seat's source key; default `fluxer`, the one the pinned manifest declares. |

Stop it with `eidolon plugins service stop praevenio_heqat`. Editing `plugin.rn`
changes its hash: the `@peers` vouch and every destination vouch pin the
manifest that offered them and ask again, and the service approval must be
made again so it records the executable the socket verifies.

## Verify

These checks do not post or display chat history:

```bash
command -v eidolon-praevenio
eidolon plugins --dir ~/.config/eidolon/plugins | grep -A6 '^praevenio_heqat '
eidolon peers --json | grep -c '"plugin:praevenio_heqat:fluxer/' || true
```

With the service running and the door reachable, `eidolon peers --json` (or
the TUI peers page) shows the seat's conversations under `plugin_peers`, each
with its `state` claim, or a `peer_hole` if the door cannot be reached. A send
through the roster reports `queued` and `wake_requested` as claims.
