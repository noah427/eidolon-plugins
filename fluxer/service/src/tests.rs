//! No network account, live journal or registered session is used here.
use super::*;
use crate::fluxer::BOT;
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
        let root = tempdir().unwrap();
        let path = root.path();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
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
        let app = Arc::new(App {
            api: Api::fake(origin.clone()),
            host: Host {
                cli,
                sessions: path.into(),
                images: path.into(),
            },
            bindings: Bindings::load(path.join("bindings")).unwrap(),
            gateway: Mutex::new(gateway::Status {
                connected: enabled,
                error: None,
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
                map.insert(
                    "345".into(),
                    Binding {
                        session_id: "123".into(),
                        label: "fixture".into(),
                        after: 8,
                        part: 0,
                        verified: true,
                        inbound_error: None,
                        outbound_error: None,
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap()
    }
}

fn thread() -> Value {
    json!({"id":"345","type":11,"guild_id":GUILD,"parent_id":FORUM,"owner_id":BOT})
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
    assert_eq!(status["result"]["bound_threads"], 0);
    assert!(!status.to_string().contains("fake-test-key"));
    for method in ["open_thread", "post", "close_thread"] {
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
            reply(json!({"threads":[thread()]})),
            reply(json!({"indexing":true})),
            reply(json!({"messages":[msg],"total":1,"page":2,"hits_per_page":1})),
            reply(thread()),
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
    let f = Fixture::new(true, vec![reply(thread()), reply(json!({"id":"777"}))]).await;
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
    let mut other = thread();
    other["parent_id"] = json!("222");
    let f = Fixture::new(true, vec![reply(other.clone()), reply(other)]).await;
    assert!(f.app.api.verify("345").await.is_err());
    assert!(f.app.api.open("bad").await.is_err());
    for (key, bad) in [
        ("channel_type", json!(0)),
        ("webhook_id", json!("5")),
        ("guild_id", json!("999")),
        ("flags", json!(2)),
        ("type", json!(7)),
        ("author", json!({"id":BOT})),
        ("author", json!({"id":"imposter"})),
        ("author", json!({"id":OPERATOR,"bot":true})),
    ] {
        let mut e = event();
        e[key] = bad;
        assert!(!relay::eligible(&e));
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
    tx.send(e.clone()).await.unwrap();
    tx.send(e).await.unwrap();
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

#[tokio::test]
async fn gateway_identifies_heartbeats_and_routes_only_bound_messages() {
    let f = Fixture::new(true, vec![]).await;
    f.bind();
    let (client, server) = tokio::io::duplex(8192);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (tx, mut rx) = mpsc::channel(4);
    let app = f.app.clone();
    let task = tokio::spawn(async move {
        gateway::drive(&app, &tx, &mut gateway::Session::default(), client).await
    });
    let msg = |v: Value| Message::Text(v.to_string().into());
    server
        .send(msg(json!({"op":10,"d":{"heartbeat_interval":41250}})))
        .await
        .unwrap();
    let id = server.next().await.unwrap().unwrap();
    let ident: Value = serde_json::from_slice(&id.into_data()).unwrap();
    assert_eq!(ident["op"], 2);
    assert_eq!(ident["d"]["token"], "fake-test-key");
    let mut unbound = event();
    unbound["channel_id"] = json!("888");
    let mut own = event();
    own["author"]["id"] = json!(BOT);
    server
        .send(msg(
            json!({"op":0,"t":"READY","s":1,"d":{"session_id":"abc","user":{"id":BOT}}}),
        ))
        .await
        .unwrap();
    for (i, data) in [own, unbound, event()].into_iter().enumerate() {
        server
            .send(msg(json!({"op":0,"t":"MESSAGE_CREATE","s":2+i,"d":data})))
            .await
            .unwrap();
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
    assert_eq!(rx.recv().await.unwrap(), event());
    assert!(rx.recv().await.is_none());
}
