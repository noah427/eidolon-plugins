//! No network account, live journal or registered session is used here.
mod commands;
mod peers;
mod responses;
mod threads;

use super::*;
use axum::{
    body::Bytes,
    http::{Method, Uri},
    response::{IntoResponse, Response},
};
use futures::{SinkExt, StreamExt};
use std::{collections::VecDeque, os::unix::fs::PermissionsExt, time::Duration};
use tempfile::{TempDir, tempdir};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::Role},
};

const MELI: &str = "1588086556147580933";
const KNIGHT: &str = "1588117861354700800";

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

struct Fixture {
    root: TempDir,
    app: Arc<App>,
    origin: String,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Fixture {
    async fn new(enabled: bool, responses: Vec<Response>) -> Self {
        Self::with_bot(enabled, MELI, responses).await
    }

    async fn with_bot(enabled: bool, bot_id: &str, responses: Vec<Response>) -> Self {
        let root = tempdir().unwrap();
        let path = root.path();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut queue = VecDeque::from(responses);
        queue.push_front(reply(json!({"id":bot_id})));
        let queue = Arc::new(Mutex::new(queue));
        let wire = calls.clone();
        let origin = serve(Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, bytes: Bytes| {
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let auth = headers.get("authorization").map(|v| v.to_str().unwrap());
            wire.lock().unwrap().push(json!({"method":method.as_str(), "uri":uri.to_string(), "auth":auth, "body":body}));
            let reply = queue.lock().unwrap().pop_front().expect("unexpected REST call");
            async move { reply }
        })).await;
        let cli = path.join("eidolon");
        // A real pipe and argv boundary, including in a Nix build sandbox.
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|p| p.join("sh"))
            .find(|p| p.is_file())
            .unwrap();
        let fake = r#"
cd "${0%/*}" || exit 1
printf '%s\n' "$*" >> calls
case $1 in
  send) cat > inbox; echo '{"outcome":"delivered"}' ;;
  log) if [ "$4" = --after ]; then cat delta; else cat "$2"; fi ;;
  context)
    printf '%s\000' "$@" >> context.argv
    if [ -e slow ]; then exec sleep 30; fi
    if [ -e refusal ]; then cat refusal >&2; exit 1; fi
    cat reply ;;
  run|resume)
    printf '%s\n' "$1" >> turns
    printf '%s\000' "$@" > "$XDG_DATA_HOME/$1.argv" || exit 3
    log="$XDG_DATA_HOME/eidolon/sessions/123.eid"
    if [ "$1" = run ]; then
      [ ! -e "$log" ] && touch "$log" || exit 4
    else
      [ "$2" = "$log" ] && [ -f "$2" ] || exit 5
    fi
    if [ "$1" = run ] && [ -e slow ]; then printf 'partial'; exec sleep 30; fi
    while [ -e hold ]; do sleep 0.02; done
    cat reply ;;
  *) exit 2 ;;
esac
"#;
        fs::write(&cli, format!("#!{}\n{fake}", shell.display())).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            path.join("123.eid"),
            r#"{"id":8,"kind":{"AssistantMessage":{"content":[{"type":"text","text":"old"}]}}}"#,
        )
        .unwrap();
        fs::write(path.join("delta"), "").unwrap();
        let api = Api::fake(origin.clone()).await.unwrap();
        // Assert the one startup request separately from the verb under test.
        assert_eq!(
            calls.lock().unwrap().pop().unwrap(),
            json!({"method":"GET", "uri":"/api/v1/users/@me", "auth":"Bot fake-test-key", "body":null})
        );
        let app = Arc::new(App {
            api,
            host: Host {
                cli,
                sessions: path.into(),
                images: path.into(),
            },
            bindings: Bindings::load(path.join("bindings")).unwrap(),
            gateway: Mutex::new(gateway::Status {
                connected: enabled,
                ..gateway::Status::default()
            }),
            enabled,
            opening: tokio::sync::Mutex::new(()),
        });
        Self {
            root,
            app,
            origin,
            calls,
        }
    }

    fn bind(&self) {
        self.app
            .bindings
            .commit(|map| {
                map.insert("345".into(), Binding::new("123", "fixture", 8, None));
                Ok(())
            })
            .unwrap();
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap()
    }
}

fn thread(owner: &str) -> Value {
    json!({"id":"345","type":11,"guild_id":GUILD,"parent_id":FORUM,"owner_id":owner})
}
fn event() -> Value {
    json!({"id":"456","type":0,"channel_id":"345","guild_id":GUILD,"channel_type":11,
        "author":{"id":OPERATOR},"content":"hello"})
}
fn reply(value: Value) -> Response {
    Json(value).into_response()
}

#[test]
fn token_must_be_private_and_not_a_link() {
    let tmp = tempdir().unwrap();
    let key = tmp.path().join("key");
    fs::write(&key, "fake-test-key\n").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(token(&key).is_err());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(token(&key).unwrap(), "fake-test-key");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&key, &link).unwrap();
    assert!(token(&link).is_err());
}

#[tokio::test]
async fn startup_requires_a_valid_bot_id_and_keeps_errors_private() {
    for (status, body, reason) in [
        (StatusCode::UNAUTHORIZED, json!({"error":"private"}), "401"),
        (StatusCode::OK, json!({"id":"private"}), "invalid bot id"),
        (StatusCode::OK, json!({}), "invalid bot id"),
    ] {
        let origin =
            serve(Router::new().route("/api/v1/users/@me", get((status, Json(body))))).await;
        let Err(error) = Api::fake(origin).await else {
            panic!("started without a bot identity");
        };
        let error = format!("{error:#}");
        assert!(error.contains("/api/v1/users/@me") && error.contains(reason));
        assert!(!error.contains("fake-test-key") && !error.contains("private"));
    }
}

#[tokio::test]
async fn token_identity_controls_status_and_thread_ownership() {
    let f = Fixture::with_bot(
        true,
        KNIGHT,
        vec![
            reply(thread(KNIGHT)),
            reply(thread(KNIGHT)),
            reply(thread(MELI)),
            reply(thread(MELI)),
        ],
    )
    .await;
    let status = f.app.dispatch("status", &json!({})).await.unwrap();
    assert_eq!(status["bot_id"], KNIGHT);
    assert_eq!(f.app.api.open("mine").await.unwrap(), "345");
    f.app.api.verify("345").await.unwrap();
    assert!(f.app.api.open("other").await.is_err());
    assert!(f.app.api.verify("345").await.is_err());
}

#[tokio::test]
async fn health_is_public_but_calls_require_auth_and_writes_require_opt_in() {
    let f = Fixture::new(false, vec![]).await;
    let local = serve(router(f.app.clone())).await;
    let http = reqwest::Client::new();
    let health: Value = http
        .get(format!("{local}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["gateway_enabled"], false);
    let call = || {
        http.post(format!("{local}/call"))
            .json(&json!({"method":"status", "args":{}}))
    };
    assert_eq!(call().send().await.unwrap().status(), 401);
    let status: Value = call()
        .bearer_auth("fake-test-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["result"]["bot_id"], MELI);
    assert_eq!(status["result"]["bound_threads"], 0);
    assert!(!status.to_string().contains("fake-test-key"));
    for method in ["wait", "open_thread", "bind_thread", "post", "close_thread"] {
        assert!(
            f.app
                .dispatch(method, &json!({}))
                .await
                .unwrap_err()
                .to_string()
                .contains("REST-only")
        );
    }
}

#[tokio::test]
async fn rest_discovery_search_and_history_are_scoped_paged_and_redacted() {
    let mut msg = event();
    msg["attachments"] = json!([{"filename":"img.png", "url":"signed-secret"}]);
    let f = Fixture::new(
        false,
        vec![
            reply(json!([{"id":FORUM,"type":15,"name":"sessions"}])),
            reply(json!({"threads":[thread(MELI)]})),
            reply(json!({"indexing":true})),
            reply(json!({"messages":[msg],"total":1,"page":2,"hits_per_page":1})),
            reply(thread(MELI)),
            reply(json!([msg])),
            reply(json!({"id":"999","guild_id":"other"})),
        ],
    )
    .await;
    let list = f.app.dispatch("channels", &json!({})).await.unwrap();
    assert_eq!(list["active_threads"][0]["parent_id"], FORUM);
    let query = json!({"query":"hello", "channel_id":"345", "author_id":OPERATOR,"limit":1,"page":2,"has":"image", "before":"999"});
    assert_eq!(
        f.app.dispatch("search", &query).await.unwrap()["indexing"],
        true
    );
    let page = f.app.dispatch("search", &query).await.unwrap();
    assert_eq!(page["messages"][0]["content"], "hello");
    assert!(!page.to_string().contains("signed-secret"));
    let history = f
        .app
        .dispatch(
            "history",
            &json!({"channel_id":"345","limit":2,"after":"123"}),
        )
        .await
        .unwrap();
    assert_eq!(history["messages"], page["messages"]);
    assert!(
        f.app
            .api
            .history(&json!({"channel_id":"999"}))
            .await
            .is_err()
    );
    assert!(
        f.app
            .api
            .history(&json!({"channel_id":"../@me"}))
            .await
            .is_err()
    );
    assert!(f.app.api.search(&json!({"page":401})).await.is_err());
    let wire = f.calls.lock().unwrap();
    assert!(wire.iter().all(|c| c["auth"] == "Bot fake-test-key"));
    assert_eq!(wire[0]["uri"], format!("/api/v1/guilds/{GUILD}/channels"));
    assert_eq!(
        wire[1]["uri"],
        format!("/api/v1/guilds/{GUILD}/threads/active")
    );
    assert_eq!(wire[2]["method"], "POST");
    assert_eq!(wire[2]["uri"], "/api/v1/search/messages");
    assert_eq!(
        wire[2]["body"],
        json!({"content":"hello","channel_ids":["345"],"author_id":[OPERATOR],"context_guild_id":GUILD,
        "scope":"current","max_id":"999","hits_per_page":1,"page":2,"has":["image"]})
    );
    assert_eq!(
        wire[5]["uri"],
        "/api/v1/channels/345/messages?limit=2&after=123"
    );
    assert_eq!(wire.len(), 7);
}

#[tokio::test]
async fn open_starts_at_the_log_head_and_close_never_deletes() {
    let f = Fixture::new(true, vec![reply(thread(MELI)), reply(json!({"id":"777"}))]).await;
    for id in ["channel", "../123", "--config", "bad", ""] {
        assert!(
            f.app
                .dispatch("open_thread", &json!({"session_id":id,"title":"a"}))
                .await
                .is_err()
        );
    }
    let args = json!({"session_id":"123", "title":"a"});
    let got = f.app.dispatch("open_thread", &args).await.unwrap();
    assert_eq!(got["thread_id"], "345");
    assert_eq!(f.app.bindings.active("345").unwrap().after, 8);
    assert!(f.app.dispatch("open_thread", &args).await.is_err());
    let post = json!({"thread_id":"345","text":"extra"});
    f.app.dispatch("post", &post).await.unwrap();
    f.app.dispatch("close_thread", &post).await.unwrap();
    assert!(f.app.dispatch("post", &post).await.is_err());
    assert_eq!(f.file("bindings"), "{}");
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 2);
    assert_eq!(wire[0]["uri"], format!("/api/v1/channels/{FORUM}/threads"));
    assert_eq!(wire[0]["body"]["name"], "a");
    assert_eq!(wire[0]["body"]["message"]["allowed_mentions"], json!({}));
    assert_eq!(wire[1]["uri"], "/api/v1/channels/345/messages");
    assert_eq!(wire[1]["body"]["content"], "extra");
}

#[tokio::test]
async fn log_only_forwards_text_and_restarts_at_the_failed_chunk() {
    let f = Fixture::new(
        true,
        vec![
            reply(json!({"id":"888"})),
            StatusCode::TOO_MANY_REQUESTS.into_response(),
            reply(json!({"id":"889"})),
        ],
    )
    .await;
    f.bind();
    let text = "a".repeat(1999) + "🦀";
    let record = json!({"id":10,"kind":{"AssistantMessage":{"role":"assistant","content":[
        {"type":"thinking","thinking":"secret"},{"type":"tool_use","input":"private"},{"type":"text","text":text}]}}});
    fs::write(
        f.root.path().join("delta"),
        format!("{record}\n{{\"id\":11,\"kind\":{{\"ToolResult\":{{\"content\":\"hidden\"}}}}}}\n"),
    )
    .unwrap();
    let mut stamp = None;
    let first = f.app.bindings.active("345").unwrap();
    assert!(
        relay::poll(&f.app, "345", &first, &mut stamp)
            .await
            .is_err()
    );
    let stored = Bindings::load(f.root.path().join("bindings")).unwrap();
    assert!(stored.active("345").is_err());
    let partial = f.app.bindings.active("345").unwrap();
    assert_eq!((partial.after, partial.part), (9, 1));
    relay::poll(&f.app, "345", &partial, &mut stamp)
        .await
        .unwrap();
    let done = f.app.bindings.active("345").unwrap();
    assert_eq!((done.after, done.part), (11, 0));
    relay::poll(&f.app, "345", &done, &mut stamp).await.unwrap();
    assert!(f.file("calls").contains("--json --after 9"));
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 3);
    assert_eq!(wire[0]["body"]["content"], "a".repeat(1999));
    assert_eq!(wire[1]["body"]["content"], "🦀");
    assert_eq!(wire[1]["body"], wire[2]["body"]);
    assert_eq!(wire[1]["body"]["nonce"].as_str().unwrap().len(), 32);
}

#[tokio::test]
async fn only_verified_session_posts_may_relay() {
    let mut other = thread(MELI);
    other["parent_id"] = json!("222");
    let f = Fixture::new(true, vec![reply(other.clone()), reply(other)]).await;
    assert!(f.app.api.verify("345").await.is_err());
    assert!(f.app.api.open("bad").await.is_err());
    f.bind();
    for (key, bad) in [
        ("channel_type", json!(0)),
        ("webhook_id", json!("5")),
        ("guild_id", json!("999")),
        ("flags", json!(2)),
        ("type", json!(7)),
        ("author", json!({"id":f.app.api.bot_id})),
        ("author", json!({"id":"imposter"})),
        ("author", json!({"id":OPERATOR,"bot":true})),
    ] {
        let mut e = event();
        e[key] = bad;
        assert!(relay::eligible(&f.app, &e).is_none());
    }
}

#[tokio::test]
async fn photos_use_local_ids_and_send_once_as_operator_over_stdin() {
    let f = Fixture::new(true, vec!["image data".into_response()]).await;
    f.bind();
    let (tx, rx) = mpsc::channel(4);
    let mut e = event();
    e["attachments"] = json!([
        {"id":"12","content_type":"image/jpeg","url":format!("{}/media/attachments/345/12/img.jpg?sig=fake", f.origin), "filename":"../../bad.jpg"},
        {"id":"13","content_type":"image/jpeg","url":"http://127.0.0.1:8098/private"},
        {"id":"14","content_type":"image/png","url":format!("{}/api/v1/users/@me", f.origin)},
    ]);
    let instance = f.app.bindings.active("345").unwrap().instance;
    tx.send((instance.clone(), e.clone())).await.unwrap();
    tx.send((instance, e)).await.unwrap();
    drop(tx);
    relay::inbound(f.app.clone(), rx).await;
    assert_eq!(
        f.file("calls"),
        "send --from fluxer --operator --wake --json 123 -\n"
    );
    assert_eq!(f.file("456_12.jpg"), "image data");
    assert!(f.file("inbox").starts_with(&format!(
        "hello\n[Fluxer image: {}/456_12.jpg]",
        f.root.path().display()
    )));
    assert!(!f.file("inbox").contains("sig="));
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 1);
    assert!(wire[0]["auth"].is_null());
}

type Socket = WebSocketStream<tokio::io::DuplexStream>;

fn msg(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

async fn start_gateway(
    app: Arc<App>,
    ready_id: &str,
) -> (
    Socket,
    mpsc::Receiver<relay::Inbound>,
    tokio::task::JoinHandle<Result<()>>,
) {
    start_gateway_with_responder(app, ready_id, None).await
}

async fn start_gateway_with_responder(
    app: Arc<App>,
    ready_id: &str,
    mut responder: Option<responder::Responder>,
) -> (
    Socket,
    mpsc::Receiver<relay::Inbound>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (client, server) = tokio::io::duplex(8192);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (tx, rx) = mpsc::channel(4);
    let task = tokio::spawn(async move {
        let result = gateway::drive(
            &app,
            &tx,
            &mut gateway::Session::default(),
            responder.as_mut(),
            client,
        )
        .await;
        if let Some(responder) = responder {
            responder.join().await;
        }
        result
    });
    server
        .send(msg(json!({"op":10,"d":{"heartbeat_interval":41250}})))
        .await
        .unwrap();
    let id = server.next().await.unwrap().unwrap();
    let ident: Value = serde_json::from_slice(&id.into_data()).unwrap();
    assert_eq!(ident["op"], 2);
    assert_eq!(ident["d"]["token"], "fake-test-key");
    server
        .send(msg(
            json!({"op":0,"t":"READY","s":1,"d":{"session_id":"abc","user":{"id":ready_id}}}),
        ))
        .await
        .unwrap();
    (server, rx, task)
}

async fn create(server: &mut Socket, seq: usize, data: Value) {
    server
        .send(msg(json!({"op":0,"t":"MESSAGE_CREATE","s":seq,"d":data})))
        .await
        .unwrap();
}

#[tokio::test]
async fn gateway_refuses_ready_for_another_account() {
    let f = Fixture::with_bot(true, KNIGHT, vec![]).await;
    f.app.gateway.lock().unwrap().connected = false;
    let (_server, _rx, task) = start_gateway(f.app.clone(), MELI).await;
    let error = timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "unexpected gateway account");
    assert!(!f.app.gateway.lock().unwrap().connected);
}

#[tokio::test]
async fn gateway_accepts_resolved_account_and_checks_thread_delete_owner() {
    let f = Fixture::with_bot(true, KNIGHT, vec![]).await;
    f.bind();
    f.app.gateway.lock().unwrap().connected = false;
    let (mut server, mut rx, task) = start_gateway(f.app.clone(), KNIGHT).await;
    let delete = |seq, owner| msg(json!({"op":0,"t":"THREAD_DELETE","s":seq,"d":thread(owner)}));
    server.send(delete(2, MELI)).await.unwrap();
    create(&mut server, 3, event()).await;
    // The operator event after the foreign delete must still be delivered.
    assert_eq!(
        timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .map(|(_, e)| e),
        Some(event())
    );
    assert!(f.app.gateway.lock().unwrap().connected);
    server.send(delete(4, KNIGHT)).await.unwrap();
    server.send(msg(json!({"op":7}))).await.unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(f.app.bindings.snapshot().is_empty());
}

#[tokio::test]
async fn ownerless_thread_delete_requires_prior_verification() {
    for verified in [false, true] {
        let f = Fixture::with_bot(true, KNIGHT, vec![]).await;
        f.bind();
        let instance = f.app.bindings.active("345").unwrap().instance;
        f.app
            .bindings
            .runtime("345", &instance, |b| b.verified = verified);
        let (mut server, _rx, task) = start_gateway(f.app.clone(), KNIGHT).await;
        let data = json!({"id":"345","guild_id":GUILD,"parent_id":FORUM});
        server
            .send(msg(json!({"op":0,"t":"THREAD_DELETE","s":2,"d":data})))
            .await
            .unwrap();
        server.send(msg(json!({"op":7}))).await.unwrap();
        assert!(task.await.unwrap().is_err());
        assert_eq!(f.app.bindings.snapshot().is_empty(), verified);
    }
}

#[tokio::test]
async fn gateway_identifies_heartbeats_and_routes_only_bound_messages() {
    let f = Fixture::new(true, vec![]).await;
    f.bind();
    let (mut server, mut rx, task) = start_gateway(f.app.clone(), MELI).await;
    let mut unbound = event();
    unbound["channel_id"] = json!("888");
    let mut own = event();
    own["author"]["id"] = json!(f.app.api.bot_id);
    for (i, data) in [own, unbound, event()].into_iter().enumerate() {
        create(&mut server, 2 + i, data).await;
    }
    server.send(msg(json!({"op":1,"d":null}))).await.unwrap();
    let beat = timeout(Duration::from_secs(2), server.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&beat.into_data()).unwrap(),
        json!({"op":1,"d":4})
    );
    server.send(msg(json!({"op":11}))).await.unwrap();
    server.send(msg(json!({"op":7}))).await.unwrap();
    assert!(task.await.unwrap().is_err());
    assert_eq!(rx.recv().await.unwrap().1, event());
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn wait_filters_unbound_gateway_messages_and_returns_only_a_summary() {
    let f = Fixture::with_bot(true, KNIGHT, vec![]).await;
    let (mut server, mut relay, _task) = start_gateway(f.app.clone(), KNIGHT).await;
    let args = json!({"channel_id":"345", "author_id":"222", "contains":"HÉllo", "mentions":"123",
        "mentions_me":true,"reply_to":"42","has":"image","from_bots":false,"after":"999","timeout_s":2});
    let mut wait = std::pin::pin!(f.app.dispatch("wait", &args));
    // Poll once to subscribe before writing any frames; no scheduling sleeps.
    assert!(futures::poll!(&mut wait).is_pending());
    let good = json!({"id":"2000","guild_id":GUILD,"channel_id":"345","channel_type":0,
        "timestamp":"now","author":{"id":"222","username":"test"},"content":"Oh, héLLo!",
        "mentions":[{"id":"123"},{"id":KNIGHT}],"message_reference":{"message_id":"42"},
        "attachments":[{"filename":"a.png","content_type":"image/png","size":17,"url":"signed-secret"}]});
    for (i, (key, value)) in [
        ("guild_id", json!("777")),
        ("channel_id", json!("666")),
        ("author", json!({"id":"555"})),
        ("author", json!({"id":"222","bot":true})),
        ("content", json!("not here")),
        ("mentions", json!([{"id":KNIGHT}])),
        ("mentions", json!([{"id":"123"},{"id":MELI}])),
        ("message_reference", json!({"message_id":"41"})),
        ("attachments", json!([{"content_type":"text/plain"}])),
        ("id", json!("999")),
        ("id", json!("98")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bad = good.clone();
        bad["id"] = json!((1000 + i).to_string());
        bad[key] = value;
        create(&mut server, 2 + i, bad).await;
    }
    create(&mut server, 13, good).await;
    let got = wait.await.unwrap();
    assert_eq!(got["matched"], true);
    assert_eq!(got["timed_out"], false);
    assert!(got["waited_ms"].is_u64());
    assert_eq!(
        got["message"],
        json!({"id":"2000","channel_id":"345","timestamp":"now",
        "author_id":"222","author":"test","content":"Oh, héLLo!","reply_to":"42",
        "attachments":[{"filename":"a.png","content_type":"image/png","size":17}]})
    );
    assert!(relay.try_recv().is_err());
    assert!(f.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wait_broadcasts_to_independent_readers_and_replays_only_after_a_numeric_id() {
    let f = Fixture::with_bot(true, KNIGHT, vec![]).await;
    let (mut server, _rx, _task) = start_gateway(f.app.clone(), KNIGHT).await;
    let any = json!({"timeout_s":2});
    let own = json!({"author_id":KNIGHT,"from_bots":true,"timeout_s":2});
    let mut default_wait = std::pin::pin!(f.app.dispatch("wait", &any));
    let mut self_wait = std::pin::pin!(f.app.dispatch("wait", &own));
    assert!(futures::poll!(&mut default_wait).is_pending());
    assert!(futures::poll!(&mut self_wait).is_pending());
    let mut e = event();
    e["author"] = json!({"id":KNIGHT});
    e["id"] = json!("999");
    create(&mut server, 2, e.clone()).await;
    assert_eq!(self_wait.await.unwrap()["message"]["id"], "999");
    e["id"] = json!("1000");
    e["author"] = json!({"id":MELI,"bot":true});
    e["attachments"] = json!([{"content_type":"text/plain"}]);
    create(&mut server, 3, e).await;
    assert_eq!(default_wait.await.unwrap()["message"]["id"], "1000");
    let mut human = event();
    human["id"] = json!("1001");
    human["embeds"] = json!([{"url":"not returned"}]);
    create(&mut server, 4, human).await;
    for (args, id) in [
        (json!({"after":"999"}), "1000"),
        (json!({"after":"99","from_bots":true}), "1000"),
        (json!({"after":"99","has":"file"}), "1000"),
        (json!({"after":"99","from_operator":true}), "1001"),
        (json!({"after":"99","has":"link"}), "1001"),
        (json!({"after":"1000"}), "1001"),
    ] {
        let got = timeout(Duration::from_secs(2), f.app.dispatch("wait", &args))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got["message"]["id"], id, "{args}");
    }
}

#[tokio::test]
async fn wait_without_after_ignores_buffer_and_redelivery_then_times_out() {
    let f = Fixture::new(true, vec![]).await;
    let (mut server, _rx, _task) = start_gateway(f.app.clone(), MELI).await;
    create(&mut server, 2, event()).await;
    let args = json!({"after":"455", "timeout_s":2});
    assert_eq!(
        f.app.dispatch("wait", &args).await.unwrap()["matched"],
        true
    );
    let args = json!({"timeout_s":1});
    let mut wait = std::pin::pin!(f.app.dispatch("wait", &args));
    assert!(futures::poll!(&mut wait).is_pending());
    create(&mut server, 3, event()).await;
    let got = wait.await.unwrap();
    assert_eq!(got["matched"], false);
    assert_eq!(got["timed_out"], true);
    assert!(got["waited_ms"].as_u64().unwrap() >= 1000);
    assert!(got.get("message").is_none());
}

#[tokio::test]
async fn wait_window_evicts_the_oldest_distinct_id_and_reports_lag() {
    let f = Fixture::new(true, vec![]).await;
    let args = json!({"timeout_s":2});
    let mut wait = std::pin::pin!(f.app.dispatch("wait", &args));
    assert!(futures::poll!(&mut wait).is_pending());
    let mut e = event();
    {
        let mut gateway = f.app.gateway.lock().unwrap();
        for id in 2..=258 {
            e["id"] = json!(id.to_string());
            gateway.feed.push(&e);
        }
        gateway.feed.push(&e);
    }
    assert!(wait.await.unwrap_err().to_string().contains("fell behind"));
    let got = f
        .app
        .dispatch("wait", &json!({"after":"1", "timeout_s":2}))
        .await
        .unwrap();
    assert_eq!(got["message"]["id"], "3");
}

#[tokio::test]
async fn wait_rejects_invalid_filters_and_disconnected_gateway() {
    let f = Fixture::new(true, vec![]).await;
    for args in [
        json!(null),
        json!([]),
        json!({"unknown":true}),
        json!({"channel_id":123}),
        json!({"author_id":"0"}),
        json!({"mentions":"0123"}),
        json!({"reply_to":"no"}),
        json!({"after":"18446744073709551616"}),
        json!({"contains":""}),
        json!({"contains":"α".repeat(257)}),
        json!({"contains":false}),
        json!({"has":"video"}),
        json!({"from_operator":null}),
        json!({"from_bots":1}),
        json!({"mentions_me":"yes"}),
        json!({"timeout_s":0}),
        json!({"timeout_s":301}),
        json!({"timeout_s":1.5}),
    ] {
        assert!(
            timeout(Duration::from_secs(1), f.app.dispatch("wait", &args))
                .await
                .unwrap()
                .is_err(),
            "{args}"
        );
    }
    let (mut server, _rx, _task) = start_gateway(f.app.clone(), MELI).await;
    let args = json!({"timeout_s":2});
    let mut wait = std::pin::pin!(f.app.dispatch("wait", &args));
    assert!(futures::poll!(&mut wait).is_pending());
    server.send(msg(json!({"op":9}))).await.unwrap();
    assert!(wait.await.unwrap_err().to_string().contains("disconnected"));
    assert!(
        f.app
            .dispatch("wait", &args)
            .await
            .unwrap_err()
            .to_string()
            .contains("not connected")
    );
}
