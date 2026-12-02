"""A small Marionette client, enough for the rich-editor checks.

Marionette is what geckodriver speaks to a Gecko browser; there is no geckodriver
on this host, and these checks need nothing from WebDriver beyond "start a
session", "navigate" and "run this script". Protocol v3 frames each message as
``<decimal byte length>:<json>`` and the server sends the same on connect.
"""
import json
import socket


class Marionette:
    def __init__(self, host="127.0.0.1", port=2828, timeout=30):
        self.sock = socket.create_connection((host, port), timeout)
        self.sock.settimeout(timeout)
        self.buf = b""
        self.next_id = 0
        hello = self._message()
        if hello.get("marionetteProtocol") != 3:
            raise RuntimeError("unexpected Marionette handshake: %r" % (hello,))

    def _fill(self):
        chunk = self.sock.recv(65536)
        if not chunk:
            raise EOFError("Marionette closed the connection")
        self.buf += chunk

    def _message(self):
        while b":" not in self.buf:
            self._fill()
        raw_len, self.buf = self.buf.split(b":", 1)
        size = int(raw_len)
        while len(self.buf) < size:
            self._fill()
        payload, self.buf = self.buf[:size], self.buf[size:]
        return json.loads(payload.decode("utf-8"))

    def command(self, name, params=None):
        self.next_id += 1
        body = json.dumps([0, self.next_id, name, params or {}]).encode("utf-8")
        self.sock.sendall(str(len(body)).encode("ascii") + b":" + body)
        reply = self._message()
        if reply[2]:
            err = reply[2]
            raise RuntimeError("%s: %s" % (name, err.get("message", err)))
        return reply[3]

    def script(self, source, args=None, sandbox=None):
        params = {"script": source, "args": args or []}
        if sandbox:
            # A named sandbox survives between calls, like the content script's own
            # global in the browser. Without one, every ExecuteScript gets a fresh
            # global and the document nonce (deliberately kept on globalThis) would
            # not be the same nonce on the next call.
            params["sandbox"] = sandbox
        return self.command("WebDriver:ExecuteScript", params)["value"]

    def navigate(self, url):
        return self.command("WebDriver:Navigate", {"url": url})

    def close(self):
        try:
            self.command("WebDriver:DeleteSession")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass
