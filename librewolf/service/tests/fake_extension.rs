//! The host against a **fake extension**, over its real stdin/stdout and its
//! real HTTP endpoint.
//!
//! This is the half of the bridge that can be proved without a browser: the
//! native messaging handshake and its add-on check, the length-prefixed wire in
//! both directions, the loopback endpoint's token, and the rule that an answer
//! is returned only when the attachment *and the document* it was issued
//! against are still the current ones. A same-URL reload and a revocation that
//! races a read are both scripted here.
//!
//! What this does **not** prove, and must not be read as proving: that the
//! shipped extension (toolbar click, `activeTab`, `tabs.executeScript`) works
//! in LibreWolf. That needs a real browser and a real click; see
//! `tests/librewolf/README.md`.
//!
//! The frame codec below is written out again rather than imported — an
//! integration test of a binary crate cannot see its modules, and a second
//! implementation is the point when what is being tested is a wire format.

use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const ADDON: &str = "librewolf-bridge@eidolon.local";
const TIMEOUT: Duration = Duration::from_secs(15);

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn read_frame<R: Read>(r: &mut R) -> Option<Value> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header).ok()?;
    let len = u32::from_ne_bytes(header) as usize;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write_frame<W: Write>(w: &mut W, v: &Value) {
    let body = serde_json::to_vec(v).unwrap();
    w.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
    w.write_all(&body).unwrap();
    w.flush().unwrap();
}

struct Host {
    child: Child,
    port: u16,
    token: String,
    stdin: Option<ChildStdin>,
    inbox: Receiver<Value>,
}

/// Tests run in parallel threads, so two of them can pick the same free port
/// between binding it and the host's own bind. Starting is therefore serialized
/// and then *identified*: the host's token is unique per test, and a `/call`
/// that comes back 200 proves the endpoint on that port is ours. Anything else
/// (a refused connection because the child lost the race and exited, or a 401
/// from another test's host) means try another port.
static START_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Host {
    fn start() -> Host {
        let _guard = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..12 {
            let host = Host::start_on(free_port());
            if host.is_ours() {
                return host;
            }
        }
        panic!("could not start a host on a free port");
    }

    /// Our own token is accepted, so the endpoint on this port is our child's.
    fn is_ours(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.port)).is_ok()
            && request(self.port, "POST", "/call", Some(&self.token), Some("{}")).0 == 200
    }

    fn start_on(port: u16) -> Host {
        let token = format!("test-token-{port}");
        let mut child = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
            .env("EIDOLON_LIBREWOLF_PORT", port.to_string())
            .env("EIDOLON_LIBREWOLF_TOKEN", &token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the host binary should start");
        let stdin = child.stdin.take().unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, inbox) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            while let Some(v) = read_frame(&mut r) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let host = Host {
            child,
            port,
            token,
            stdin: Some(stdin),
            inbox,
        };
        host.wait_until_listening();
        host
    }

    fn wait_until_listening(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the host never listened on 127.0.0.1:{}", self.port);
    }

    fn send(&mut self, v: Value) {
        let stdin = self.stdin.as_mut().expect("the native port is still open");
        write_frame(stdin, &v);
    }

    fn hello(&mut self) {
        self.send(json!({"v": 2, "type": "hello", "addon": ADDON, "ext_version": "0.3.0"}));
    }

    /// The whole enabled set, the way the extension pushes it: a snapshot, not a
    /// diff. `revoked` is the reason for the last change when there was one.
    fn state(&mut self, tabs: Value, revoked: Value) {
        self.send(json!({"v": 2, "type": "state", "tabs": tabs, "revoked": revoked}));
    }

    /// One enabled tab, by id, at a generation, with the document it is showing.
    fn enabled_tab(&mut self, tab_id: i64, generation: u64, url: &str, time_origin: f64) {
        self.state(
            json!([{
                "tab_id": tab_id, "url": url, "title": "A page",
                "origin": origin_of(url), "generation": generation,
                "time_origin": time_origin, "nonce": format!("nonce-of-generation-{generation}"),
                "confirmed": true, "enabled_at_ms": 1,
            }]),
            Value::Null,
        );
    }

    /// Tab 7 enabled, which is what most of these tests work against.
    fn enabled(&mut self, generation: u64, url: &str, time_origin: f64) {
        self.enabled_tab(7, generation, url, time_origin);
    }

    /// The same tab, offering a different document at the same generation.
    fn enabled_in_another_document(&mut self, generation: u64, url: &str, time_origin: f64) {
        self.state(
            json!([{
                "tab_id": 7, "url": url, "title": "A page", "origin": origin_of(url),
                "generation": generation, "time_origin": time_origin,
                "nonce": "a-nonce-from-somewhere-else", "confirmed": true, "enabled_at_ms": 1,
            }]),
            Value::Null,
        );
    }

    /// The same document, withdrawn: the tab is loading something and has no
    /// usable document until a probe identifies it.
    fn loading(&mut self, generation: u64, url: &str, time_origin: f64) {
        self.state(
            json!([{
                "tab_id": 7, "url": url, "title": "A page", "origin": origin_of(url),
                "generation": generation, "time_origin": time_origin,
                "nonce": format!("nonce-of-generation-{}", generation - 1),
                "confirmed": false, "enabled_at_ms": 1,
            }]),
            Value::Null,
        );
    }

    /// The same document, re-identified after a probe: what `loading` pushed, with
    /// the document confirmed again — same nonce, same time origin, same generation.
    /// This is what the extension announces when a probe finds the document it had
    /// did not change, and the host has to take it or the tab is stuck unconfirmed.
    fn restored(&mut self, generation: u64, url: &str, time_origin: f64) {
        self.state(
            json!([{
                "tab_id": 7, "url": url, "title": "A page", "origin": origin_of(url),
                "generation": generation, "time_origin": time_origin,
                "nonce": format!("nonce-of-generation-{}", generation - 1),
                "confirmed": true, "enabled_at_ms": 1,
            }]),
            Value::Null,
        );
    }

    /// Nothing enabled any more, with the reason.
    fn disabled(&mut self, reason: &str, url: &str) {
        self.state(
            json!([]),
            json!({"tab_id": 7, "reason": reason, "url": url}),
        );
    }

    /// The next frame the host sent that is a command for the extension.
    fn command(&self) -> Value {
        loop {
            let v = self
                .inbox
                .recv_timeout(TIMEOUT)
                .expect("the host sent nothing while a command was expected");
            if v.get("type").and_then(Value::as_str) == Some("command") {
                return v;
            }
        }
    }

    fn health(&self) -> Value {
        let (status, body) = request(self.port, "GET", "/health", None, None);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    fn call(&self, method: &str, args: Value) -> Value {
        let (status, body) = request(
            self.port,
            "POST",
            "/call",
            Some(&self.token),
            Some(&json!({"method": method, "args": args}).to_string()),
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    /// Wait until the host has recorded an enabled tab, so a test does not race
    /// the `state` frame it just wrote.
    fn wait_enabled(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if self.health()["enabled_tabs"] == json!(1) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the host never recorded the enabled tab");
    }

    /// Wait until the host has APPLIED the state frames just written.
    ///
    /// A `state` frame travels on the stdio pipe, where the host's own reader task applies
    /// it, while a `/call` is served on another task. A call written straight after a push
    /// therefore races that reader, and losing the race is not a slow answer but a
    /// DIFFERENT one: `events` for a log not yet created is the terminal `source_missing`,
    /// and a `status` read is a generation behind. A sleep here would be a guess about a
    /// machine's load, and an assertion would stand or fall on the guess.
    ///
    /// So this waits on `status` — the host's own report of the tabs it holds, each with
    /// its generation and readiness — and on nothing else. `sync` writes that report and
    /// the event log under one lock, so observing a tab at a generation and readiness
    /// proves the frame that carried it has been applied; frames arrive in order, so it
    /// proves every earlier frame has been applied too. `expect` names every tab the host
    /// must be showing, so a frame that DROPS a tab is waited for by leaving it out.
    fn wait_state(&self, expect: &[(i64, u64, bool)]) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let status = self.call("status", json!({}));
            let tabs = status["result"]["tabs"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let applied = tabs.len() == expect.len()
                && expect.iter().all(|(tab_id, generation, confirmed)| {
                    tabs.iter().any(|t| {
                        t["tab_id"] == json!(*tab_id)
                            && t["generation"] == json!(*generation)
                            && t["confirmed"] == json!(*confirmed)
                    })
                });
            if applied {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the host never applied the state just written; wanted {expect:?} and it shows {status}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The origin of a url the way the real extension reads it — scheme://authority.
/// Only ever used on the plain absolute urls these tests write.
fn origin_of(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{}://{}", scheme.to_lowercase(), rest[..end].to_lowercase())
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_listening(port: u16) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(TIMEOUT)).unwrap();
    let body = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .expect("an HTTP status line")
        .parse()
        .expect("a numeric status");
    (status, body.to_string())
}

#[test]
fn health_answers_and_the_call_endpoint_wants_the_token() {
    let host = Host::start();
    assert_eq!(host.health()["status"], json!("ok"));
    assert_eq!(host.health()["browser_connected"], json!(false));

    let (status, _) = request(host.port, "POST", "/call", None, Some("{}"));
    assert_eq!(status, 401);
    let (status, body) = request(
        host.port,
        "POST",
        "/call",
        Some("not-the-token"),
        Some("{}"),
    );
    assert_eq!(status, 401);
    assert!(body.contains("bad token"), "{body}");
}

#[test]
fn a_wrong_add_on_id_is_refused_so_the_endpoint_stays_dark() {
    let mut host = Host::start();
    host.send(json!({"v": 2, "type": "hello", "addon": "somebody-else@example.com"}));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(host.health()["browser_connected"], json!(false));

    // The status payload is a report, not a refusal: nothing enabled, and the
    // hint naming the one act that would connect a browser to this host.
    let reply = host.call("status", json!({}));
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["result"]["tabs"].as_array().unwrap().len(), 0);
    assert!(
        reply["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("has not connected"),
        "{reply}"
    );
}

#[test]
fn before_any_enablement_a_read_names_the_click_and_returns_no_text() {
    let mut host = Host::start();
    host.hello();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(host.health()["browser_connected"], json!(true));
    assert_eq!(host.health()["enabled_tabs"], json!(0));

    let reply = host.call("read", json!({"tab_id": 7}));
    assert_eq!(reply["ok"], json!(false));
    let err = reply["error"].as_str().unwrap();
    assert!(
        err.contains("click the librewolf bridge extension's toolbar button"),
        "{err}"
    );
    // A request that names no tab at all says what to pass instead.
    let reply = host.call("read", json!({}));
    assert!(reply["error"].as_str().unwrap().contains("which tab?"), "{reply}");
    // Nothing was asked of the extension: an unattached call is refused here.
    assert!(
        host.inbox.try_recv().is_err(),
        "no command should have been sent"
    );
}

#[test]
fn a_read_is_answered_and_the_host_truncates_it_itself() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let status = host.call("status", json!({}));
    assert_eq!(status["ok"], json!(true));
    let tab = &status["result"]["tabs"][0];
    assert_eq!(tab["tab_id"], json!(7));
    assert_eq!(tab["url"], json!("https://example.com/a"));
    assert_eq!(tab["origin"], json!("https://example.com"));
    assert_eq!(tab["generation"], json!(1));
    assert_eq!(tab["confirmed"], json!(true));

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7, "max": 20}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("read"));
    assert_eq!(cmd["generation"], json!(1));
    assert_eq!(cmd["time_origin"], json!(100.0));
    assert_eq!(cmd["args"]["max"], json!(20));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"url": "https://example.com/a", "title": "A page",
                                "text": "x".repeat(50), "truncated": false}}));
    let (status, body) = caller.join().unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["result"]["text"].as_str().unwrap().chars().count(), 20);
    assert_eq!(v["result"]["truncated"], json!(true));
    assert_eq!(v["result"]["untrusted"], json!(true));
}

#[test]
fn a_field_value_carries_its_ref_and_a_redaction_carries_no_value() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e3-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("field_value"));
    assert_eq!(cmd["args"]["ref"], json!("e3-abc123"));
    let id = cmd["id"].as_u64().unwrap();
    // A redaction is the whole answer. This answer *does* carry a value beside the
    // redaction on purpose: the page-facing half is not trusted, so the host must drop
    // it rather than pass a bug through.
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e3-abc123", "redacted": "password", "value": "hunter2"}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["redacted"], json!("password"), "{body}");
    assert!(v["result"].get("value").is_none(), "{body}");
    assert!(
        !body.contains("hunter2"),
        "a redaction must not carry its value: {body}"
    );
}

#[test]
fn a_field_value_is_capped_by_the_host_itself() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let long = "x".repeat(9000);
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e1-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123", "value": long}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(
        v["result"]["value"].as_str().unwrap().chars().count(),
        8000,
        "{body}"
    );
    assert_eq!(v["result"]["truncated"], json!(true), "{body}");
}

#[test]
fn a_malformed_values_array_is_refused_rather_than_partly_returned() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e1-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // A mixed array: the whole answer is malformed, so nothing comes back — the two
    // strings must not be returned as if they were the whole selection.
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123", "values": ["a", 7, "c"], "multiple": true}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert!(
        v["error"].as_str().unwrap().contains("not all strings"),
        "{body}"
    );
    assert!(v["result"].is_null(), "{body}");
}

#[test]
fn a_field_value_cap_counts_scalars_not_bytes() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // 8001 scalar values, each 4 bytes in UTF-8. A byte cap would cut this to 2000.
    let long: String = "😀".repeat(8001);
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e1-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123", "value": long}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    let value = v["result"]["value"].as_str().unwrap();
    assert_eq!(value.chars().count(), 8000, "8000 scalars, not 8000 bytes");
    assert_eq!(v["result"]["truncated"], json!(true), "{body}");
}

#[test]
fn a_multiselect_field_value_returns_every_selected_value_bounded() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e1-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // More selected values than the bound: the answer is cut, not just the first one.
    let many: Vec<Value> = (0..100).map(|i| json!(format!("v{i}"))).collect();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123", "values": many, "multiple": true}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    let kept = v["result"]["values"].as_array().unwrap();
    assert_eq!(kept.len(), 64, "{body}");
    assert_eq!(kept[0], json!("v0"), "{body}");
    assert_eq!(v["result"]["multiple"], json!(true), "{body}");
    assert_eq!(v["result"]["truncated"], json!(true), "{body}");
}

#[test]
fn a_field_read_with_neither_value_nor_redaction_is_refused() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "field_value", "args": {"tab_id": 7, "ref": "e1-abc123"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // Neither a value nor a redaction: missing data is not an empty field.
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123"}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("neither a value nor a redaction"),
        "{body}"
    );
    assert!(v["result"].is_null(), "{body}");
}

#[test]
fn the_form_ops_carry_their_arguments_to_the_extension() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // select: the option travels, and the receipt carries no value.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({
                    "method": "select",
                    "args": {"tab_id": 7, "ref": "e1-abc123", "option": {"index": 1}}
                })
                .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("select"));
    assert_eq!(cmd["args"]["option"]["index"], json!(1));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abc123", "selected": [{"index": 1, "label": "Beta"}],
                                "changed": true, "reached": true}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["selected"][0]["label"], json!("Beta"), "{body}");
    assert!(
        !body.contains("\"value\""),
        "a selection receipt carries no value: {body}"
    );

    // set_checked: the desired state travels as a boolean.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(port, "POST", "/call", Some(&token), Some(&json!({
            "method": "set_checked", "args": {"tab_id": 7, "ref": "e2-def456", "checked": false}
        }).to_string()))
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("set_checked"));
    assert_eq!(cmd["args"]["checked"], json!(false));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e2-def456", "kind": "checkbox", "checked": false,
                                "reached": true, "changed": true}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["reached"], json!(true), "{body}");

    // submit: the ref travels, and the observed outcome the extension computed is carried
    // through whole — the host neither narrows nor reinterprets it.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({
                    "method": "submit", "args": {"tab_id": 7, "ref": "e3-ghi789"}
                })
                .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("submit"));
    assert_eq!(cmd["args"]["ref"], json!("e3-ghi789"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e3-ghi789", "url": "http://example.test/form",
                                "dispatched": true, "outcome": "blocked", "reason": "submit_handler_prevented",
                                "observed": {"window": "same_task",
                                             "submit": {"event_fired": true, "default_prevented": true,
                                                        "invalid_events": 0, "navigation_possible": false},
                                             "mutations": {"available": true, "count": 0, "capped": false, "changed": false}}}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["dispatched"], json!(true), "{body}");
    assert_eq!(v["result"]["outcome"], json!("blocked"), "{body}");
    assert_eq!(v["result"]["reason"], json!("submit_handler_prevented"), "{body}");
    assert_eq!(
        v["result"]["observed"]["submit"]["navigation_possible"],
        json!(false),
        "{body}"
    );
    assert_eq!(
        v["result"]["observed"]["mutations"]["changed"],
        json!(false),
        "{body}"
    );
}

/// A private directory for a screenshot test: the host refuses to write into a directory
/// anybody else can reach, and /tmp itself is 1777.
fn private_shot_dir() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("eidolon-shot-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a private test directory");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("mode 0700");
    dir
}

/// Drive one screenshot call and hand back the body the caller saw.
fn screenshot_call(host: &mut Host, args: serde_json::Value, result: serde_json::Value) -> String {
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({ "method": "screenshot", "args": args }).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("screenshot"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": result}),
    );
    caller.join().unwrap().1
}

const ONE_PIXEL_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[test]
fn a_screenshot_is_written_where_the_caller_named_it() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let path = dir.join("tab.png");
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy()}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    let bytes = std::fs::read(&path).expect("the picture should be on disk");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "a real PNG was written");
    assert_eq!(v["result"]["bytes"], json!(bytes.len()), "{body}");
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the picture is mode 0600, not {mode:o}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_screenshot_does_not_overwrite_an_existing_file() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let path = dir.join("taken.png");
    std::fs::write(&path, b"not a picture").unwrap();
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy()}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert!(
        v["error"].as_str().unwrap().contains("already exists"),
        "{body}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"not a picture",
        "the file was left alone"
    );

    // And the same call with the explicit flag does replace it, because it was asked for.
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy(), "overwrite": true}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_screenshot_is_never_written_through_a_symlink() {
    use std::os::unix::fs::symlink;
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let target = dir.join("target.txt");
    std::fs::write(&target, b"not a picture").unwrap();
    let link = dir.join("link.png");
    symlink(&target, &link).unwrap();
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": link.to_string_lossy()}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"not a picture",
        "the symlink's target is untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_screenshot_that_is_not_a_png_is_refused_and_writes_nothing() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let path = dir.join("bad.png");
    // base64 of "notapng" behind the PNG prefix: decoded, rejected, never written.
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy()}),
        json!({"tab_id": 7, "url": "https://example.com/a",
               "image": "data:image/png;base64,bm90YXBuZw=="}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert!(
        v["error"].as_str().unwrap().contains("PNG signature"),
        "{body}"
    );
    assert!(
        !path.exists(),
        "nothing may be written for a picture that is not a PNG"
    );

    // Trailing junk after the padding is a malformed payload, not something to decode.
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy()}),
        json!({"tab_id": 7, "url": "https://example.com/a",
               "image": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==JUNK"}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{body}");
    assert!(v["error"].as_str().unwrap().contains("malformed"), "{body}");
    assert!(!path.exists(), "nothing is written for a malformed payload");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_download_carries_its_url_and_arguments() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "download", "args": {"tab_id": 7,
                        "url": "https://example.com/report.pdf",
                        "filename": "report.pdf", "save_as": false,
                        "conflict_action": "uniquify"}})
                .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("download"));
    assert_eq!(cmd["args"]["url"], json!("https://example.com/report.pdf"));
    assert_eq!(cmd["args"]["filename"], json!("report.pdf"));
    assert_eq!(cmd["args"]["save_as"], json!(false));
    assert_eq!(cmd["args"]["conflict_action"], json!("uniquify"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"tab_id": 7, "url": "https://example.com/report.pdf",
                                "download_id": 3, "started": true, "save_as": false}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["started"], json!(true), "{body}");
    assert_eq!(v["result"]["download_id"], json!(3), "{body}");
}

#[test]
fn a_download_is_named_one_way_by_url_or_by_ref_and_a_ref_is_carried() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // Neither target: refused by the host, and nothing is sent to the extension.
    let neither = host.call("download", json!({"tab_id": 7}));
    assert_eq!(neither["ok"], json!(false));
    assert!(
        neither["error"].as_str().unwrap().contains("url, or a ref from librewolf_structure"),
        "{neither}"
    );
    // Both: also refused here, rather than leaving two orders to the page-facing half.
    let both = host.call(
        "download",
        json!({"tab_id": 7, "url": "https://example.com/x", "ref": "e2-abcd1234"}),
    );
    assert_eq!(both["ok"], json!(false));
    assert!(both["error"].as_str().unwrap().contains("not both"), "{both}");
    assert!(
        host.inbox.try_recv().is_err(),
        "a refused download must not become a command for the extension"
    );

    // By ref: the ref is carried to the extension, and the answer says which element the
    // url was resolved from.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "download", "args": {"tab_id": 7, "ref": "e2-abcd1234",
                        "save_as": false}})
                .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("download"));
    assert_eq!(cmd["args"]["ref"], json!("e2-abcd1234"));
    assert_eq!(cmd["args"]["url"], json!(null));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"tab_id": 7, "url": "https://example.com/report.pdf",
                                "resolved_from": "e2-abcd1234", "download_id": 4,
                                "started": true, "save_as": false}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["url"], json!("https://example.com/report.pdf"), "{body}");
    assert_eq!(v["result"]["resolved_from"], json!("e2-abcd1234"), "{body}");
}

#[test]
fn a_screenshot_region_is_carried_echoed_and_a_malformed_one_is_refused() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let path = dir.join("region.png");
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy(),
               "region": {"x": 10, "y": 20, "w": 100, "h": 50}}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG,
               "region": {"x": 10, "y": 20, "w": 100, "h": 50}}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["region"], json!({"x": 10, "y": 20, "w": 100, "h": 50}), "{body}");
    assert!(std::fs::metadata(&path).is_ok(), "the cropped capture was written where it was named");

    // A malformed region never becomes a command.
    for bad in [
        json!({"x": 0, "y": 0, "w": 0, "h": 5}),
        json!({"x": -1, "y": 0, "w": 5, "h": 5}),
        json!({"x": 0, "y": 0, "w": 1.5, "h": 5}),
        json!("10,20,100,50"),
    ] {
        let refused = host.call("screenshot", json!({"tab_id": 7, "region": bad}));
        assert_eq!(refused["ok"], json!(false), "{refused}");
        let err = refused["error"].as_str().unwrap();
        assert!(err.contains("region"), "{refused}");
    }
    assert!(
        host.inbox.try_recv().is_err(),
        "a refused region must not become a command for the extension"
    );
}

#[test]
fn a_screenshot_by_ref_carries_the_ref_and_echoes_the_rect_the_extension_cropped() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let dir = private_shot_dir();
    let path = dir.join("by-ref.png");
    let body = screenshot_call(
        &mut host,
        json!({"tab_id": 7, "path": path.to_string_lossy(), "ref": "e3-abcd1234"}),
        json!({"tab_id": 7, "url": "https://example.com/a", "image": ONE_PIXEL_PNG,
               "ref": "e3-abcd1234",
               // The rectangle is the extension's — the element's own, after scrolling and
               // clipping to the viewport — not one the caller could have computed.
               "region": {"x": 8, "y": 316, "w": 120, "h": 80},
               "pixel_scale": {"x": 2, "y": 2},
               "occluded": false, "visible_fraction": 1}),
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["ref"], json!("e3-abcd1234"), "{body}");
    assert_eq!(v["result"]["region"], json!({"x": 8, "y": 316, "w": 120, "h": 80}), "{body}");
    assert_eq!(v["result"]["pixel_scale"], json!({"x": 2, "y": 2}), "{body}");
    assert_eq!(v["result"]["occluded"], json!(false), "{body}");
    assert!(std::fs::metadata(&path).is_ok(), "the cropped capture was written where it was named");

    // A ref and a region together name two areas; a malformed ref names none. Neither
    // becomes a command for the extension.
    let both = host.call(
        "screenshot",
        json!({"tab_id": 7, "path": path.to_string_lossy(), "ref": "e3-abcd1234",
               "region": {"x": 0, "y": 0, "w": 10, "h": 10}}),
    );
    assert_eq!(both["ok"], json!(false), "{both}");
    assert!(both["error"].as_str().unwrap().contains("not both"), "{both}");
    for bad in [json!("e0-abcd1234"), json!("e3-ABCD1234"), json!("3-abcd1234"), json!(3)] {
        let refused = host.call("screenshot", json!({"tab_id": 7, "ref": bad}));
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("ref"), "{refused}");
    }
    assert!(
        host.inbox.try_recv().is_err(),
        "a refused ref must not become a command for the extension"
    );
}

#[test]
fn a_tab_record_says_which_tab_it_was_opened_from() {
    let mut host = Host::start();
    host.hello();
    // A popup (tab 12) opened by tab 7, and a tab a person opened in the ordinary way (tab 13).
    host.state(
        json!([
            {"tab_id": 7, "url": "https://example.com/a", "title": "A page",
             "origin": "https://example.com", "generation": 1, "time_origin": 100.0,
             "nonce": "nonce-of-generation-1", "confirmed": true, "opener_tab_id": null,
             "enabled_at_ms": 1},
            {"tab_id": 12, "url": "https://example.com/popup", "title": "A popup",
             "origin": "https://example.com", "generation": 2, "time_origin": 200.0,
             "nonce": "nonce-of-generation-2", "confirmed": true, "opener_tab_id": 7,
             "enabled_at_ms": 2},
        ]),
        Value::Null,
    );
    host.wait_state(&[(7, 1, true), (12, 2, true)]);

    let status = host.call("status", json!({}));
    let tabs = status["result"]["tabs"].as_array().unwrap();
    let popup = tabs.iter().find(|t| t["tab_id"] == json!(12)).unwrap();
    assert_eq!(popup["opened_from"], json!(7), "{status}");
    // Provenance, said as provenance: the answer carries the instruction that the opener's
    // click does not cover this tab.
    let note = popup["note"].as_str().unwrap_or("");
    assert!(note.contains("provenance, not enablement"), "{status}");
    assert!(note.contains("own click"), "{status}");
    let ordinary = tabs.iter().find(|t| t["tab_id"] == json!(7)).unwrap();
    assert_eq!(ordinary["opened_from"], json!(null), "{status}");
    assert_eq!(ordinary["note"], json!(""), "{status}");
}

#[test]
fn document_ready_is_a_level_edge_with_a_filter_scoped_cursor() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // The click's confirmation is the first readiness edge.
    let v = host.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );
    assert_eq!(v["ok"], json!(true), "{v}");
    let epoch = v["result"]["epoch"].as_str().expect("an epoch").to_string();
    assert_eq!(v["result"]["seq"], json!(1), "{v}");
    assert_eq!(v["result"]["holds"], json!(true), "{v}");

    // The same record again is already confirmed: no new record, the dedupe that keeps a
    // repeated re-report from making a storm. A repeat moves nothing a `status` read can
    // see — that IS what "no new record" means — so this cannot be waited for directly.
    // What is waited for is the WITHDRAWAL below, which is observable and travels the same
    // ordered pipe: the host having applied the withdrawal proves the repeat written
    // before it was applied too, and `seq` still 1 then says the repeat emitted nothing.
    host.enabled(1, "https://example.com/a", 100.0);

    // The same-document RESTORATION: withdrawn, then confirmed again at the SAME generation.
    host.loading(2, "https://example.com/a", 100.0);
    host.wait_state(&[(7, 2, false)]);
    let v = host.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );
    assert_eq!(
        v["result"]["holds"],
        json!(false),
        "a withdrawn document is not a usable one"
    );
    assert_eq!(
        v["result"]["seq"],
        json!(1),
        "the repeat in between emitted nothing: {v}"
    );
    host.restored(2, "https://example.com/a", 100.0);
    host.wait_state(&[(7, 2, true)]);
    let v = host.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": epoch, "seq": 1}
        }),
    );
    assert_eq!(v["result"]["seq"], json!(2), "{v}");
    assert_eq!(v["result"]["lines"][0]["cause"], json!("restored"), "{v}");
    assert_eq!(v["result"]["lines"][0]["generation"], json!(2), "{v}");

    // A NEW document settling: withdrawn at one generation, confirmed at a later one.
    host.loading(3, "https://example.com/a", 100.0);
    host.enabled(4, "https://example.com/b", 101.0);
    host.wait_state(&[(7, 4, true)]);
    let v = host.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": epoch, "seq": 2}
        }),
    );
    assert_eq!(v["result"]["lines"][0]["cause"], json!("settled"), "{v}");

    // Two tab filters, two logs: a wait on one tab cannot fire on the other's record.
    let mut two = Host::start();
    two.hello();
    two.state(
        json!([
            {"tab_id": 7, "url": "https://example.com/a", "title": "A", "origin": "https://example.com",
             "generation": 1, "time_origin": 1.0, "nonce": "n7", "confirmed": false, "enabled_at_ms": 1},
            {"tab_id": 8, "url": "https://example.com/b", "title": "B", "origin": "https://example.com",
             "generation": 1, "time_origin": 2.0, "nonce": "n8", "confirmed": false, "enabled_at_ms": 1},
        ]),
        Value::Null,
    );
    two.state(
        json!([
            {"tab_id": 7, "url": "https://example.com/a", "title": "A", "origin": "https://example.com",
             "generation": 1, "time_origin": 1.0, "nonce": "n7", "confirmed": true, "enabled_at_ms": 1},
            {"tab_id": 8, "url": "https://example.com/b", "title": "B", "origin": "https://example.com",
             "generation": 1, "time_origin": 2.0, "nonce": "n8", "confirmed": true, "enabled_at_ms": 1},
        ]),
        Value::Null,
    );
    // Both tabs, at the readiness this second frame carries: the first frame alone leaves
    // no log, so `events` before this barrier is answered the terminal `source_missing`.
    two.wait_state(&[(7, 1, true), (8, 1, true)]);
    let seven = two.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );
    let eight = two.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 8}}),
    );
    assert_eq!(seven["result"]["seq"], json!(1), "{seven}");
    assert_eq!(eight["result"]["seq"], json!(1), "{eight}");
    assert_ne!(
        seven["result"]["epoch"], eight["result"]["epoch"],
        "each log has its own epoch"
    );
    let delta = two.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": seven["result"]["epoch"], "seq": 0}
        }),
    );
    let lines = delta["result"]["lines"].as_array().unwrap();
    assert_eq!(
        lines.len(),
        1,
        "one tab's cursor sees one tab's records: {delta}"
    );
    assert_eq!(lines[0]["tab_id"], json!(7), "{delta}");

    // And the refusals: an undeclared event, a filter without a tab, a tab with no source.
    let v = two.call(
        "events",
        json!({"event": "not_declared", "filter": {"tab_id": 7}}),
    );
    assert_eq!(v["ok"], json!(false), "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("no event named"),
        "{v}"
    );
    let v = two.call("events", json!({"event": "document_ready", "filter": {}}));
    assert_eq!(v["ok"], json!(false), "{v}");
    let v = two.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 99}}),
    );
    assert_eq!(
        v["ok"],
        json!(true),
        "a missing source is an ANSWER, not an error to park on: {v}"
    );
    assert_eq!(v["result"]["code"], json!("source_missing"), "{v}");
}

#[test]
fn the_event_source_is_bounded_and_its_codes_are_terminal() {
    // A restarted host is a NEW source incarnation: its epoch must differ, and an epoch made
    // from a clock alone (or a counter that resets with the process) could not say so.
    let mut a = Host::start();
    a.hello();
    a.enabled(1, "https://example.com/a", 100.0);
    a.wait_enabled();
    let ea = a.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );

    let mut b = Host::start();
    b.hello();
    b.enabled(1, "https://example.com/a", 100.0);
    b.wait_enabled();
    let eb = b.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );
    assert_ne!(
        ea["result"]["epoch"], eb["result"]["epoch"],
        "a restarted host is a new incarnation: {ea} {eb}"
    );

    // A detached tab has no source, and that is TERMINAL with a declared code — an answer,
    // not an error the harness would read as a transport failure and park on.
    a.disabled("the assistant disabled the tab", "https://example.com/a");
    a.wait_state(&[]);
    let v = a.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    );
    assert_eq!(
        v["ok"],
        json!(true),
        "a missing source is an answer, not an error: {v}"
    );
    assert_eq!(v["result"]["code"], json!("source_missing"), "{v}");

    // A cursor from another epoch: the contract's own code, and NO `lines` key at all — an
    // empty list would read as "the source has been quiet", which is a different thing.
    let mut c = Host::start();
    c.hello();
    c.enabled(1, "https://example.com/a", 100.0);
    c.wait_enabled();
    let v = c.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": "an-epoch-from-somewhere-else", "seq": 0}
        }),
    );
    assert_eq!(v["result"]["code"], json!("source_restarted"), "{v}");
    assert!(
        v["result"].get("lines").is_none(),
        "no lines key for a cursor that is not ours: {v}"
    );

    // Retention: the log is bounded, and a cursor older than what is left says so rather
    // than quietly returning a short list.
    let cap: u64 = 256;
    let mut d = Host::start();
    d.hello();
    d.enabled(1, "https://example.com/a", 100.0);
    d.wait_enabled();
    let epoch = d.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    )["result"]["epoch"]
        .as_str()
        .unwrap()
        .to_string();
    // Each settle is one withdrawal and one confirmation, and the generations must keep
    // climbing: a withdrawal at the generation just confirmed is refused as a second document
    // at one generation, and no record would be emitted.
    for i in 0..(cap + 40) {
        let g = 2 + 2 * i;
        d.loading(g, "https://example.com/a", 100.0);
        d.enabled(g + 1, "https://example.com/a", 100.0);
    }
    // The state frames travel on the pipe and the host's own reader applies them; a call
    // made now would race that queue. Waiting for the head to "stop moving" was itself a
    // race, and the worse kind: it read the event answer — the thing under test — and could
    // settle on a head that was merely behind. The last frame written is the last
    // confirmation, so waiting on THAT through `status` proves every frame before it has
    // been applied, and the head that comes back is the final one.
    let last = 2 + 2 * (cap + 39) + 1;
    d.wait_state(&[(7, last, true)]);
    let head = d.call(
        "events",
        json!({"event": "document_ready", "filter": {"tab_id": 7}}),
    )["result"]["seq"]
        .as_u64()
        .unwrap();
    assert!(
        head > cap,
        "the log must have overflowed its cap to test retention: {head}"
    );
    let v = d.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": epoch, "seq": 0}
        }),
    );
    assert_eq!(v["result"]["code"], json!("cursor_expired"), "{v}");
    assert_eq!(
        v["result"]["lines"].as_array().unwrap().len(),
        cap as usize,
        "{v}"
    );
    assert_eq!(v["result"]["dropped"], json!(head - cap), "{v}");
    // The retained records are the LAST ones, and a cursor inside the window is not expired.
    assert_eq!(v["result"]["lines"][0]["seq"], json!(head - cap + 1), "{v}");
    let v = d.call(
        "events",
        json!({
            "event": "document_ready", "filter": {"tab_id": 7}, "delta": true,
            "since": {"epoch": epoch, "seq": head - 1}
        }),
    );
    assert!(
        v["result"].get("code").is_none(),
        "a live cursor is not expired: {v}"
    );
    assert_eq!(v["result"]["lines"].as_array().unwrap().len(), 1, "{v}");
}

#[test]
fn a_same_url_reload_is_refused_even_though_no_revocation_event_arrived() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/same", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // The tab reloaded at the same URL: the extension's own check caught it and
    // it answers with the *new* document's time origin, having revoked nothing
    // this host has heard about yet.
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 999.0,
                     "result": {"url": "https://example.com/same", "title": "A page",
                                "text": "the new document's text", "truncated": false}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("different document"), "{err}");
    assert!(!body.contains("the new document's text"), "{body}");
}

#[test]
fn a_revocation_that_races_the_read_wins_and_the_text_is_dropped() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // The tab navigates while the read is in flight. The extension pushes the
    // tab out of the enabled set first, then answers about the document it read.
    host.disabled("a new document began loading", "https://example.com/b");
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"url": "https://example.com/a", "title": "A page",
                                "text": "text from the document that is gone", "truncated": false}}));
    let (status, body) = caller.join().unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"].as_str().unwrap().contains("not enabled"),
        "{v}"
    );
    assert!(!body.contains("that is gone"), "{body}");

    // Nothing but the extension pushing a record can enable a tab again — this
    // host has no path that invents one — and the reason it ended stays until
    // that push arrives.
    assert_eq!(host.health()["enabled_tabs"], json!(0));
    let status = host.call("status", json!({}));
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["result"]["tabs"].as_array().unwrap().len(), 0);
    assert!(
        status["result"]["revocation"]["reason"]
            .as_str()
            .unwrap()
            .contains("a new document began loading"),
        "{status}"
    );
}

#[test]
fn a_reply_about_another_generation_is_refused() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 99, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"url": "https://example.com/a", "title": "A page",
                                "text": "text", "truncated": false}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("answered about generation 99"),
        "{v}"
    );
}

#[test]
fn a_reply_from_another_document_is_refused_even_with_the_same_url_and_clock() {
    // The case a timestamp cannot see: same URL, same time origin, a different document.
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/same", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["nonce"], json!("nonce-of-generation-1"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0,
                     "nonce": "a-nonce-from-the-replacement-document",
                     "result": {"url": "https://example.com/same", "title": "A page",
                                "text": "text from another document", "truncated": false}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"].as_str().unwrap().contains("different document"),
        "{v}"
    );
    assert!(!body.contains("text from another document"), "{body}");
}

#[test]
fn an_enablement_claiming_another_document_does_not_lower_the_record() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // Same generation, same URL, same clock, a different document. The record
    // already held stands — a push cannot lower it — and the tab keeps the
    // document this host verified rather than the one it was offered.
    host.enabled_in_another_document(1, "https://example.com/a", 100.0);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        host.health()["enabled_tabs"],
        json!(1),
        "the held record stands"
    );

    let reply = host.call("status", json!({}));
    assert_eq!(reply["ok"], json!(true));
    let tab = &reply["result"]["tabs"][0];
    assert_eq!(tab["nonce"], json!("nonce-of-generation-1"));
    assert_eq!(tab["generation"], json!(1));
}

#[test]
fn an_extension_refusal_reaches_the_caller_with_its_reason() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "structure", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("structure"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": false, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "error": "this page cannot be read (restricted or privileged page)"}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("restricted or privileged"),
        "{v}"
    );
}

#[test]
fn structure_passes_geometry_viewport_and_actionable_through() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "structure", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("structure"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"url": "https://example.com/a", "title": "A page",
                                "viewport": {"width": 800, "height": 600, "dpr": 2, "scroll_x": 0, "scroll_y": 40},
                                "nodes": [
                                    {"ref": "e1-abcd1234", "role": "button", "role_source": "native",
                                     "tag": "button", "name": "Buy", "depth": 1, "actionable": true,
                                     "rect": {"x": 10, "y": 20, "w": 100, "h": 30},
                                     "in_viewport": true, "hit": "self", "occluded": false,
                                     "destination": {"scheme": "https", "href": "https://example.com/checkout",
                                                     "same_origin": true, "query": true, "credentials": false,
                                                     "fragment": false}}
                                ],
                                "truncated": false}}));
    let (status, body) = caller.join().unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true));
    // Everything the outline added survives the host, which passes it through and does
    // not invent a rect, a hit, a destination or an actionable flag of its own.
    assert_eq!(v["result"]["viewport"]["dpr"], json!(2));
    assert_eq!(v["result"]["nodes"][0]["actionable"], json!(true));
    assert_eq!(v["result"]["nodes"][0]["rect"]["w"], json!(100));
    assert_eq!(v["result"]["nodes"][0]["hit"], json!("self"));
    assert_eq!(v["result"]["nodes"][0]["destination"]["href"], json!("https://example.com/checkout"));
    assert!(
        v["result"]["note"]
            .as_str()
            .unwrap()
            .contains("actionable"),
        "{v}"
    );
}

#[test]
fn prepare_pointer_is_dispatched_with_the_ref_and_passes_the_handoff_through() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({"method": "prepare_pointer", "args": {"tab_id": 7, "ref": "e1-abcd1234"}})
                    .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("prepare_pointer"));
    assert_eq!(cmd["tab_id"], json!(7));
    assert_eq!(cmd["args"]["ref"], json!("e1-abcd1234"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"ref": "e1-abcd1234", "tag": "div", "ready": true, "reason": null,
                                "rect": {"x": 10, "y": 10, "w": 120, "h": 30},
                                "point": {"x": 70, "y": 25},
                                "in_viewport": true, "hit": "self", "occluded": false,
                                "viewport": {"width": 800, "height": 600, "dpr": 2, "scroll_x": 0, "scroll_y": 40},
                                "coordinate_space": "viewport_css_px",
                                "device_px": {"x": 140, "y": 50},
                                "handoff": {"for": "desktop_pointer", "point_space": "content viewport layout pixels (CSS px, unscaled)", "content_origin_unknown": true}}}));
    let (status, body) = caller.join().unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["result"]["ready"], json!(true));
    assert_eq!(v["result"]["point"]["x"], json!(70));
    assert_eq!(v["result"]["coordinate_space"], json!("viewport_css_px"));
    assert_eq!(v["result"]["handoff"]["content_origin_unknown"], json!(true));
    // The host does not claim an activation it did not perform.
    assert_eq!(v["result"]["dispatched"], json!(false));
}

#[test]
fn detach_clears_the_record_even_when_the_extension_refuses() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "detach", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("detach"));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": false, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1", "error": "cannot reach the tab"}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"].as_str().unwrap().contains("dropped here anyway"),
        "{v}"
    );
    assert_eq!(host.health()["enabled_tabs"], json!(0));

    let after = host.call("read", json!({"tab_id": 7}));
    assert_eq!(after["ok"], json!(false));
    assert!(
        after["error"]
            .as_str()
            .unwrap()
            .contains("the assistant disabled the tab"),
        "{after}"
    );
}

#[test]
fn closing_the_native_port_clears_the_attachment_and_fails_the_waiting_read() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let _cmd = host.command();

    // The browser goes away with the read outstanding: drop our end of the
    // native port, which is the host's only end-of-stream signal.
    drop(host.stdin.take());

    let (status, body) = caller.join().unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["ok"],
        json!(false),
        "a read that can no longer be answered must not be answered"
    );
    let err = v["error"].as_str().unwrap();
    assert!(
        err.contains("dropped this read before it was answered"),
        "{err}"
    );
    assert!(
        err.contains("browser closed") || err.contains("host restarted"),
        "{err}"
    );
}

#[test]
fn a_second_host_on_the_same_port_fails_instead_of_serving_the_wrong_browser() {
    let first = Host::start();
    let out = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
        .env("EIDOLON_LIBREWOLF_PORT", first.port.to_string())
        .env("EIDOLON_LIBREWOLF_TOKEN", "another-profile")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "the second host must not keep running"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("could not listen on 127.0.0.1"), "{err}");
    assert!(err.contains("will not attach to it"), "{err}");

    // The first host still answers with *its* token, and the second never did.
    assert_eq!(first.health()["status"], json!("ok"));
    let (status, _) = request(
        first.port,
        "POST",
        "/call",
        Some("another-profile"),
        Some("{}"),
    );
    assert_eq!(status, 401);
}

fn host_command(port: u16) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"));
    c.env("EIDOLON_LIBREWOLF_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c
}

/// `(exited, ok, stderr)`: a run that had to be killed is *not* a refusal, and a test
/// that only asked "was it unsuccessful?" would call a hang a refusal.
fn run_to_exit(mut c: Command) -> (bool, bool, String) {
    let mut child = c.spawn().unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let mut exited = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            exited = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let exited_in_time = exited.is_some();
    let ok = exited.map(|st| st.success()).unwrap_or(false);
    let _ = child.kill();
    let _ = child.wait();
    let mut err = String::new();
    if let Some(stderr) = child.stderr.as_mut() {
        let _ = stderr.read_to_string(&mut err);
    }
    (exited_in_time, ok, err)
}

// --- the launch arguments, as positions -------------------------------------

#[test]
fn the_launch_arguments_are_read_as_positions_not_searched_for_a_shape() {
    let manifest = "/home/somebody/.librewolf/native-messaging-hosts/eidolon_librewolf.json";

    // One argument is not a shape Firefox uses, whether or not it looks like an id.
    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.arg("somebody-else@example.com");
        c
    });
    assert!(!ok, "one argument is refused: {err}");
    assert!(err.contains("argument(s)"), "{err}");

    // The right shape with a wrong id at the id's position.
    let port = free_port();
    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(port);
        c.arg(manifest).arg("somebody-else@example.com");
        c
    });
    assert!(!ok);
    assert!(err.contains("serves only"), "{err}");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());

    // An id without an `@` is refused too: an add-on id need not contain one, so
    // looking for the character is not the check.
    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.arg(manifest).arg("not-an-at-sign-but-wrong");
        c
    });
    assert!(!ok, "{err}");
    assert!(err.contains("serves only"), "{err}");

    // And the right shape with a first argument that is not a manifest path.
    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.arg("/tmp/not-a-manifest.txt").arg(ADDON);
        c
    });
    assert!(!ok);
    assert!(err.contains("host manifest"), "{err}");
}

#[test]
fn the_right_launch_arguments_open_the_endpoint_and_a_hello_is_still_required() {
    let port = free_port();
    let token = format!("test-token-{port}");
    let manifest = "/home/somebody/.librewolf/native-messaging-hosts/eidolon_librewolf.json";
    let mut child = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
        .arg(manifest)
        .arg(ADDON)
        .env("EIDOLON_LIBREWOLF_PORT", port.to_string())
        .env("EIDOLON_LIBREWOLF_TOKEN", &token)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap();
    assert!(
        wait_listening(port),
        "the endpoint should open for a well-formed launch"
    );

    // Right arguments are not the same as a right peer: the endpoint is up, and
    // nothing is served until a `hello` names this add-on.
    let body = json!({"method": "status", "args": {}}).to_string();
    let reply: Value =
        serde_json::from_str(&request(port, "POST", "/call", Some(&token), Some(&body)).1).unwrap();
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["result"]["tabs"].as_array().unwrap().len(), 0);
    assert!(
        reply["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("has not connected"),
        "{reply}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

// --- the token file ---------------------------------------------------------

#[test]
fn a_token_file_others_can_read_is_refused_and_left_alone() {
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("librewolf.token");
    std::fs::write(&path, "a-token-someone-else-could-read").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.env("EIDOLON_LIBREWOLF_TOKEN_FILE", &path);
        c
    });
    assert!(!ok, "a world-readable token must not be used: {err}");
    assert!(err.contains("group or other can read"), "{err}");
    assert!(err.contains("chmod 600"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "a-token-someone-else-could-read",
        "a refusal must not rewrite the file it refused"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fifo_at_the_token_path_is_refused_within_the_time_it_took_to_start() {
    // Opening a fifo read-only blocks until a writer appears. If the open is not
    // O_NONBLOCK, this host hangs *before* it can fstat the path and refuse — and a
    // test that only checked "unsuccessful" would call that hang a refusal. So this
    // one insists the process *exited*, on its own, inside the timeout.
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("librewolf.token");
    let made = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !made {
        eprintln!("skipping: no mkfifo here");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let (exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.env("EIDOLON_LIBREWOLF_TOKEN_FILE", &path);
        c
    });
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        exited,
        "a fifo at the token path must be refused, not waited on: {err}"
    );
    assert!(!ok);
    assert!(err.contains("not a regular file"), "{err}");
}

#[test]
fn a_token_file_that_is_a_symlink_is_refused() {
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join("real.token");
    std::fs::write(&real, "a-real-token").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.join("librewolf.token");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.env("EIDOLON_LIBREWOLF_TOKEN_FILE", &link);
        c
    });
    assert!(!ok, "a symlinked token must not be followed: {err}");
    assert!(
        err.contains("cannot be opened") || err.to_lowercase().contains("symbolic link"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_token_file_is_refused_rather_than_overwritten() {
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("librewolf.token");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let (_exited, ok, err) = run_to_exit({
        let mut c = host_command(free_port());
        c.env("EIDOLON_LIBREWOLF_TOKEN_FILE", &path);
        c
    });
    assert!(!ok, "{err}");
    assert!(err.contains("is empty"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "",
        "it must be left as it was"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_existing_private_token_is_used_and_never_rewritten() {
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("librewolf.token");
    std::fs::write(&path, "token-made-earlier\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();

    let port = free_port();
    let mut child = host_command(port)
        .env("EIDOLON_LIBREWOLF_TOKEN_FILE", &path)
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take();
    assert!(wait_listening(port));
    // The token in the file is the one the endpoint wants.
    assert_eq!(
        request(
            port,
            "POST",
            "/call",
            Some("token-made-earlier"),
            Some("{}")
        )
        .0,
        200
    );
    assert_eq!(
        request(port, "POST", "/call", Some("something-else"), Some("{}")).0,
        401
    );
    let _ = child.kill();
    let _ = child.wait();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "token-made-earlier\n"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before,
        "an existing token must not be touched at all"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_host_makes_its_token_mode_0600_when_there_is_none() {
    let dir = std::env::temp_dir().join(format!("librewolf-token-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("librewolf.token");

    let port = free_port();
    let mut child = host_command(port)
        .env("EIDOLON_LIBREWOLF_TOKEN_FILE", &path)
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take();
    assert!(
        wait_listening(port),
        "the host should start and make a token"
    );
    let deadline = Instant::now() + TIMEOUT;
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        mode, 0o600,
        "the token it makes must be private, not merely announced as such"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_host_manifest_names_the_extension_and_this_binary() {
    let out = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
        .arg("--print-host-manifest")
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["name"], json!("eidolon_librewolf"));
    assert_eq!(v["type"], json!("stdio"));
    assert_eq!(v["allowed_extensions"], json!([ADDON]));
    assert!(
        v["path"].as_str().unwrap().ends_with("eidolon-librewolf"),
        "{v}"
    );
}

#[test]
fn a_slow_extension_does_not_hold_the_endpoint_shut() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let _cmd = host.command();
    // While the read is outstanding, status and health still answer: the record
    // is locked only around the read and the write of it, never across the wait.
    assert_eq!(host.health()["enabled_tabs"], json!(1));
    assert_eq!(host.call("status", json!({}))["ok"], json!(true));
    drop(caller);
}

#[test]
fn an_unknown_method_is_answered_by_name() {
    let host = Host::start();
    let reply = host.call("attach", json!({}));
    assert_eq!(reply["ok"], json!(false));
    assert!(
        reply["error"].as_str().unwrap().contains("unknown method"),
        "{reply}"
    );
}

#[test]
fn a_silent_extension_is_taken_for_a_dead_browser_and_the_host_exits() {
    // End of stream is not a reliable "the browser is gone" — a content process can
    // hold the pipe — so the host also treats the extension's silence as death. The
    // stdin here is held open on purpose: only the silence may end this host.
    let port = free_port();
    let token = format!("test-token-{port}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
        .env("EIDOLON_LIBREWOLF_PORT", port.to_string())
        .env("EIDOLON_LIBREWOLF_TOKEN", &token)
        .env("EIDOLON_LIBREWOLF_SILENCE_S", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = Some(child.stdin.take().unwrap());
    assert!(wait_listening(port), "the host never listened");
    write_frame(
        stdin.as_mut().unwrap(),
        &json!({"v": 2, "type": "hello", "addon": ADDON}),
    );
    assert_eq!(
        request(port, "POST", "/call", Some(&token), Some("{}")).0,
        200
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut exited = false;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    drop(stdin.take());
    assert!(
        exited,
        "a host that hears nothing for its silence window must exit on its own"
    );
    let stopped = TcpStream::connect(("127.0.0.1", port)).is_err()
        || request(port, "POST", "/call", Some(&token), Some("{}")).0 != 200;
    assert!(
        stopped,
        "a host that has exited must not still be answering"
    );
}

#[test]
fn a_diagnostic_on_a_broken_stderr_does_not_stop_the_host_from_exiting() {
    // The bug this pins: stderr is a pipe to the browser, and the moment the
    // browser dies that pipe breaks. `eprintln!` panics on a broken pipe, which
    // killed the very thread that shuts the host down — so a host could outlive its
    // browser, hold the port, and answer the tools about a session that was gone.
    // Closing the read end here makes every write to stderr fail, exactly as it does
    // after the browser exits.
    let port = free_port();
    let token = format!("test-token-{port}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eidolon-librewolf"))
        .env("EIDOLON_LIBREWOLF_PORT", port.to_string())
        .env("EIDOLON_LIBREWOLF_TOKEN", &token)
        .env("EIDOLON_LIBREWOLF_SILENCE_S", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = Some(child.stdin.take().unwrap());
    // Our end of its stderr goes away before it says anything.
    drop(child.stderr.take());
    assert!(wait_listening(port), "the host never listened");
    write_frame(
        stdin.as_mut().unwrap(),
        &json!({"v": 2, "type": "hello", "addon": ADDON}),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut exited = false;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    drop(stdin.take());
    assert!(
        exited,
        "a host whose stderr has broken must still reach its own shutdown, not wedge in a panicking log line"
    );
}

// --- the enabled set, one tab at a time -------------------------------------

#[test]
fn a_tab_that_is_loading_a_new_document_is_refused_here() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // The extension withdrew the document the moment the browser said the tab was
    // loading: the enablement is still there, the document is not.
    host.loading(2, "https://example.com/b", 100.0);
    host.wait_state(&[(7, 2, false)]);
    assert_eq!(host.health()["enabled_tabs"], json!(1));
    let status = host.call("status", json!({}));
    assert_eq!(status["result"]["tabs"][0]["confirmed"], json!(false), "{status}");

    let read = host.call("read", json!({"tab_id": 7}));
    assert_eq!(read["ok"], json!(false));
    assert!(
        read["error"].as_str().unwrap().contains("loading a new document"),
        "{read}"
    );
    // Nothing was asked of the extension for it: a tab with no identified document
    // has nothing to issue a request against.
    assert!(host.inbox.try_recv().is_err(), "no command should have been sent");
}

#[test]
fn a_tab_that_was_withdrawn_and_then_restored_at_the_same_generation_is_usable_again() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // The browser said the tab was loading, so the document was withdrawn. The tab
    // is held, continuously: this is one enablement, and the record for it never
    // leaves the host's set across the push below.
    host.loading(2, "https://example.com/a", 100.0);
    host.wait_state(&[(7, 2, false)]);
    let read = host.call("read", json!({"tab_id": 7}));
    assert_eq!(read["ok"], json!(false), "{read}");
    assert!(
        read["error"]
            .as_str()
            .unwrap()
            .contains("loading a new document"),
        "{read}"
    );

    // The probe then found the SAME document and confirmed it again at the same
    // generation. Readiness must move back to confirmed; identity did not move, so
    // this is not "a second document at generation 2".
    host.restored(2, "https://example.com/a", 100.0);
    host.wait_state(&[(7, 2, true)]);
    let status = host.call("status", json!({}));
    assert_eq!(
        status["result"]["tabs"][0]["confirmed"],
        json!(true),
        "{status}"
    );
    assert_eq!(
        status["result"]["tabs"][0]["generation"],
        json!(2),
        "{status}"
    );

    // And the tab is usable: a read reaches the extension instead of being refused
    // here, and its answer comes back.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(&json!({"method": "read", "args": {"tab_id": 7}}).to_string()),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["tab_id"], json!(7));
    assert_eq!(cmd["generation"], json!(2));
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 2, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"url": "https://example.com/a", "title": "A page",
                                "text": "still readable", "truncated": false}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["text"], json!("still readable"), "{body}");
}

#[test]
fn the_inventory_is_listed_with_nothing_enabled_and_enables_nothing() {
    let mut host = Host::start();
    host.hello();
    std::thread::sleep(Duration::from_millis(100));

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({"method": "tabs", "args": {}}).to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    // The inventory names no tab: the command carries none, and it is asked of a
    // host that has nothing enabled.
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("tabs"));
    assert_eq!(cmd["tab_id"], Value::Null);
    assert_eq!(cmd["generation"], Value::Null);
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": null,
                     "result": {"tabs": [
                         {"tab_id": 3, "title": "A background tab", "enabled": false},
                         {"tab_id": 7, "title": "The other one", "enabled": false}
                     ], "note": "an inventory"}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["result"]["tabs"].as_array().unwrap().len(), 2);
    assert_eq!(v["result"]["tabs"][0]["tab_id"], json!(3));
    assert_eq!(v["result"]["tabs"][0]["enabled"], json!(false));
    // Listing a tab is not enabling one: the record is exactly as empty as it
    // was, and every verb that needs a tab still refuses.
    assert_eq!(host.health()["enabled_tabs"], json!(0));
    let read = host.call("read", json!({"tab_id": 3}));
    assert_eq!(read["ok"], json!(false));
    assert!(read["error"].as_str().unwrap().contains("not enabled"), "{read}");
}

#[test]
fn open_creates_a_new_tab_and_accepts_a_shared_answer_only_with_its_enablement() {
    let mut host = Host::start();
    // The url is checked before anything is sent.
    let missing = host.call("open", json!({}));
    assert_eq!(missing["ok"], json!(false));
    assert!(missing["error"].as_str().unwrap().contains("url"), "{missing}");
    let non_http = host.call("open", json!({"url": "file:///etc/passwd"}));
    assert_eq!(non_http["ok"], json!(false));
    assert!(non_http["error"].as_str().unwrap().contains("http(s)"), "{non_http}");
    assert!(host.inbox.try_recv().is_err(), "a bad url should send no command");

    host.hello();
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({
            "method": "open",
            "args": {"url": "https://example.com/new"}
        })
        .to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    // The open command names no existing tab: the extension creates the tab.
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("open"));
    assert_eq!(cmd["tab_id"], Value::Null);
    assert_eq!(cmd["generation"], Value::Null);
    assert_eq!(cmd["args"]["url"], json!("https://example.com/new"));
    let id = cmd["id"].as_u64().unwrap();
    // The extension announces the new enablement before it answers.
    host.state(
        json!([{
            "tab_id": 12, "url": "https://example.com/new", "title": "New",
            "origin": "https://example.com", "generation": 1,
            "time_origin": 5.0, "nonce": "nonce-open", "confirmed": true,
            "enabled_at_ms": 1,
        }]),
        Value::Null,
    );
    host.send(json!({
        "v": 2, "type": "result", "id": id, "ok": true, "tab_id": null,
        "result": {
            "opened": true, "shared": true, "tab_id": 12,
            "url": "https://example.com/new", "title": "New",
            "origin": "https://example.com"
        }
    }));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{v}");
    assert_eq!(v["result"]["opened"], json!(true), "{v}");
    assert_eq!(v["result"]["shared"], json!(true), "{v}");
    assert_eq!(v["result"]["tab_id"], json!(12), "{v}");
    assert_eq!(v["result"]["untrusted"], json!(true), "{v}");
    assert_eq!(host.health()["enabled_tabs"], json!(1));
}

#[test]
fn open_refuses_a_shared_claim_the_host_cannot_confirm() {
    let mut host = Host::start();
    host.hello();
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({
            "method": "open",
            "args": {"url": "https://example.com/new"}
        })
        .to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    let cmd = host.command();
    let id = cmd["id"].as_u64().unwrap();
    // No state frame: the host holds no enablement for the tab the extension
    // claims to have shared, so the claim is refused rather than returned.
    host.send(json!({
        "v": 2, "type": "result", "id": id, "ok": true, "tab_id": null,
        "result": {
            "opened": true, "shared": true, "tab_id": 12,
            "url": "https://example.com/new"
        }
    }));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false), "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("no confirmed enablement"),
        "{v}"
    );
}

#[test]
fn two_enabled_tabs_are_two_boundaries() {
    let mut host = Host::start();
    host.hello();
    let origin_a = origin_of("https://example.com/a");
    let origin_b = origin_of("https://other.example/b");
    host.state(
        json!([
            {"tab_id": 1, "url": "https://example.com/a", "title": "A", "origin": origin_a,
             "generation": 1, "time_origin": 10.0, "nonce": "nonce-of-generation-1",
             "confirmed": true, "enabled_at_ms": 1},
            {"tab_id": 2, "url": "https://other.example/b", "title": "B", "origin": origin_b,
             "generation": 2, "time_origin": 20.0, "nonce": "nonce-of-generation-2",
             "confirmed": true, "enabled_at_ms": 2},
        ]),
        Value::Null,
    );
    host.wait_state(&[(1, 1, true), (2, 2, true)]);
    assert_eq!(host.health()["enabled_tabs"], json!(2));

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({"method": "read", "args": {"tab_id": 2}}).to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    // The command names the tab it is for, and the document that tab has — not
    // the other enabled tab's.
    let cmd = host.command();
    assert_eq!(cmd["tab_id"], json!(2));
    assert_eq!(cmd["generation"], json!(2));
    assert_eq!(cmd["nonce"], json!("nonce-of-generation-2"));
    assert_eq!(cmd["time_origin"], json!(20.0));
    let id = cmd["id"].as_u64().unwrap();
    // An answer that names the *other* tab is refused, whatever it says.
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 1,
                     "generation": 2, "time_origin": 20.0, "nonce": "nonce-of-generation-2",
                     "result": {"url": "https://other.example/b", "title": "B",
                                "text": "text", "truncated": false}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(v["error"].as_str().unwrap().contains("answered about tab 1"), "{v}");

    // Disabling the other tab leaves this one exactly as it was.
    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({"method": "detach", "args": {"tab_id": 1}}).to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("detach"));
    assert_eq!(cmd["tab_id"], json!(1));
    let id = cmd["id"].as_u64().unwrap();
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 1,
                     "generation": 1, "time_origin": 10.0, "nonce": "nonce-of-generation-1",
                     "result": {"detached": true}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true));
    let status = host.call("status", json!({}));
    let tabs = status["result"]["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1, "{status}");
    assert_eq!(tabs[0]["tab_id"], json!(2));
    assert_eq!(tabs[0]["nonce"], json!("nonce-of-generation-2"));
    // And a request for the disabled tab is refused here, without asking.
    let read = host.call("read", json!({"tab_id": 1}));
    assert_eq!(read["ok"], json!(false));
    assert!(read["error"].as_str().unwrap().contains("tab 1 is not enabled"), "{read}");
}

#[test]
fn a_cross_origin_navigation_ends_the_enablement_before_anything_is_asked() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    // The tab is gone from the enabled set, with the origin it left — the
    // extension latches that crossing and pushes it.
    host.disabled(
        "the tab left https://example.com (the browser reported https://other.example/b)",
        "https://other.example/b",
    );
    host.wait_state(&[]);
    assert_eq!(host.health()["enabled_tabs"], json!(0));

    let read = host.call("read", json!({"tab_id": 7}));
    assert_eq!(read["ok"], json!(false));
    let err = read["error"].as_str().unwrap();
    assert!(err.contains("left https://example.com"), "{err}");
    assert!(err.contains("toolbar button"), "{err}");
    // Nothing was asked of the extension for it: an enablement ends before a
    // read, not after one.
    assert!(host.inbox.try_recv().is_err(), "no command should have been sent");
}

#[test]
fn an_acting_op_carries_the_tab_and_the_document_it_is_issued_for() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({"method": "click", "args": {"tab_id": 7, "ref": "e3"}}).to_string();
        request(port, "POST", "/call", Some(&token), Some(&body))
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("click"));
    assert_eq!(cmd["tab_id"], json!(7));
    assert_eq!(cmd["generation"], json!(1));
    assert_eq!(cmd["nonce"], json!("nonce-of-generation-1"));
    assert_eq!(cmd["time_origin"], json!(100.0));
    assert_eq!(cmd["args"]["ref"], json!("e3"));
    let id = cmd["id"].as_u64().unwrap();
    // The tab re-identified its document while the click was out — a same-origin
    // navigation, which keeps the enablement and moves the generation. An answer
    // about the old document is refused even though the tab is still enabled.
    host.state(
        json!([{"tab_id": 7, "url": "https://example.com/a", "title": "A page",
                "origin": "https://example.com", "generation": 2, "time_origin": 100.0,
                "nonce": "nonce-of-generation-1", "confirmed": true, "enabled_at_ms": 1}]),
        Value::Null,
    );
    host.send(json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"clicked": true}}));
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(false));
    assert!(
        v["error"].as_str().unwrap().contains("generation 1 to 2"),
        "{v}"
    );
}

#[test]
fn a_key_carries_its_target_modifiers_and_focus_flag() {
    let mut host = Host::start();
    host.hello();
    host.enabled(1, "https://example.com/a", 100.0);
    host.wait_enabled();

    let port = host.port;
    let token = host.token.clone();
    let caller = std::thread::spawn(move || {
        request(
            port,
            "POST",
            "/call",
            Some(&token),
            Some(
                &json!({
                    "method": "key",
                    "args": {"tab_id": 7, "ref": "e1-abc123", "key": "Enter",
                             "mods": ["ctrl"], "repeat": 2, "focus_first": true}
                })
                .to_string(),
            ),
        )
    });
    let cmd = host.command();
    assert_eq!(cmd["op"], json!("key"), "{cmd}");
    assert_eq!(cmd["args"]["ref"], json!("e1-abc123"), "{cmd}");
    assert_eq!(cmd["args"]["key"], json!("Enter"), "{cmd}");
    assert_eq!(cmd["args"]["mods"], json!(["ctrl"]), "{cmd}");
    assert_eq!(cmd["args"]["repeat"], json!(2), "{cmd}");
    assert_eq!(cmd["args"]["focus_first"], json!(true), "{cmd}");
    let id = cmd["id"].as_u64().unwrap();
    host.send(
        json!({"v": 2, "type": "result", "id": id, "ok": true, "tab_id": 7,
                     "generation": 1, "time_origin": 100.0, "nonce": "nonce-of-generation-1",
                     "result": {"dispatched": true, "synthetic": true, "event_trusted": false,
                                "keydown": 2, "keypress": 2, "keyup": 2,
                                "default_prevented": true, "text_changed": false,
                                "effect": "not_observed"}}),
    );
    let (_, body) = caller.join().unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], json!(true), "{body}");
    assert_eq!(v["result"]["synthetic"], json!(true), "{body}");
    assert_eq!(v["result"]["event_trusted"], json!(false), "{body}");
    assert_eq!(v["result"]["default_prevented"], json!(true), "{body}");
    assert_eq!(v["result"]["text_changed"], json!(false), "{body}");
    assert!(
        !body.contains("\"value\""),
        "a key receipt carries no page text: {body}"
    );
}
