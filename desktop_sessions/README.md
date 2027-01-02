# desktop_sessions

An Eidolon plugin that offers a **desktop LAN door's exposed sessions** to the
local roster as plugin peers. It is the far half of the peer-scoped LAN device
(Eidolon PR #104): a bot or agent on another machine (Meli on the Pi) can see
which desktop sessions the operator shared and wake one of them as a remote
peer, without holding a console credential and without its words ever framing
as the operator's.

The service answers the host's same-user peer socket at
`$XDG_RUNTIME_DIR/eidolon/.plugin-desktop_sessions.sock` (0600) and forwards to
the desktop door over HTTPS, trusting the one certificate whose SPKI hashes to
the pin from the pairing payload. The far side owns the session and its turns;
what the relay returns is that door's claims, never a receipt.

## What it offers

- `peers` → `GET /api/host/sessions`: each **attachable** exposed session as a
  claim (`id`, `label` — the session's name or its title, control characters
  flattened — `state` = `busy`/`idle`). A session whose doorbell does not
  answer is left out: a wake cannot reach it.
- `send` → `POST /s/{id}/api/peer` `{"text": "…", "from": "…"}`: one attempt, no
  retry; the reply's `queued`/`wake` come back as the two claims the host
  reports. `from` is the sending session on **this** machine, as the host's
  plugin request named it in `session` — absent when the host named none. The
  door carries it beside the device it authenticated as a claim, so the far
  side's transcript can say which session spoke; it is not something either
  side can check.

## Environment

| Variable | Meaning |
|---|---|
| `DESKTOP_SESSIONS_URL` | The desktop door's base URL, e.g. `https://10.0.0.44:47443`. Required. `http://` is accepted only on loopback (tests). |
| `DESKTOP_SESSIONS_PIN` | The 64-hex sha256 SPKI pin from the pairing payload. Required for `https`. |
| `DESKTOP_SESSIONS_TOKEN_FILE` | The paired device's credential (0600 regular file, owned by this user). Default `~/.config/eidolon/secrets/desktop-sessions.key`. |
| `DESKTOP_SESSIONS_SOURCE` | The source key. Default `sessions`. |
| `DESKTOP_SESSIONS_CONFIG` | Path to a JSON config file. Default `$XDG_CONFIG_HOME/eidolon/desktop_sessions.json` (else `~/.config/...`). |

Environment wins; anything unset falls back to the config file — `{"url": …,
"pin": …, "token_file": …, "source": …}` — because a service started from a host
that scrubs its environment (a tick that clears env before running eidolon) has
nowhere else to read its settings.

## Pairing (on the desktop, once)

```bash
eidolon lan --pairing --scope peer     # prints a peer-scoped pairing line
# the device presents the secret; approve the request on the desktop (y, or
# `eidolon lan --approve <pair-id>`), then write the credential it handed over:
umask 077; cat > ~/.config/eidolon/secrets/desktop-sessions.key   # 0600
```

A peer-scoped device may only read `GET /api/host/sessions` and call
`POST /s/{id}/api/peer`; every other route is refused.

## Install

The relay binary is `eidolon-desktop-sessions`. With Nix:

```bash
nix profile install .#desktop_sessions
```

Then install the plugin (`eidolon plugins install …`), vouch its `@peers` (it
is not a public source: no per-destination vouch list, just `@peers`), and
start its service with the environment above.
