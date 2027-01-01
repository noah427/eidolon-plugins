//! The peer-source socket: a real Unix listener, a real loopback REST stub
//! and the fake `eidolon` CLI already used by the rest of the suite.
use std::os::unix::fs::FileTypeExt;

use super::*;
use crate::peers;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn ask(path: &std::path::Path, request: &Value) -> Value {
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    stream
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .await
        .unwrap();
    serde_json::from_str(&reply).unwrap()
}

fn socket(f: &Fixture) -> std::path::PathBuf {
    let path = f.root.path().join("run/.plugin-fluxer.sock");
    peers::start(f.app.clone(), path.clone()).unwrap();
    path
}

#[tokio::test]
async fn bound_threads_are_offers_keyed_by_thread_id_and_private() {
    let f = Fixture::new(true, vec![]).await;
    let path = socket(&f);
    let meta = fs::metadata(&path).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.mode() & 0o777, 0o600);

    f.bind();
    let instance = f.app.bindings.get("345").unwrap().instance;
    let request = json!({"op": "peers", "source": "threads"});
    assert_eq!(
        ask(&path, &request).await,
        json!([{"id":"345", "label":"fixture", "state":"background"}])
    );

    // An unverified binding is a hole, not an offer — and the key is the
    // thread id, so a later rebind keeps the same address.
    f.app
        .bindings
        .runtime("345", &instance, |b| b.verified = false);
    assert_eq!(
        ask(&path, &request).await,
        json!([{"id":"345", "label":"fixture", "state":"unreachable"}])
    );
    f.app
        .bindings
        .runtime("345", &instance, |b| b.verified = true);

    // An unknown source is refused, never answered as an empty success.
    assert!(ask(&path, &json!({"op":"peers", "source":"channels"}))
        .await
        .get("error")
        .is_some());
    assert!(ask(&path, &json!({"op":"answer", "source":"threads"}))
        .await
        .get("error")
        .is_some());
}

#[tokio::test]
async fn a_send_posts_into_the_thread_and_wakes_the_bound_session() {
    let f = Fixture::new(true, vec![reply(json!({"id":"876"}))]).await;
    f.bind();
    let path = socket(&f);
    let reply = ask(
        &path,
        &json!({"op":"send", "source":"threads", "peer":"345", "text":"hello there",
            "session":"123", "wake":true}),
    )
    .await;
    assert_eq!(reply, json!({"queued": true, "wake": true}));

    {
        let wire = f.calls.lock().unwrap();
        assert_eq!(wire.len(), 1);
        assert_eq!(
            wire[0],
            json!({"method":"POST", "uri":"/api/v1/channels/345/messages", "auth":"Bot fake-test-key",
                "body":{"content":"[Eidolon peer 123] hello there", "allowed_mentions":{}}})
        );
    }
    let inbox = f.file("inbox");
    let (heading, line) = inbox.split_once('\n').unwrap();
    assert!(heading.contains("plugin:fluxer:threads/345"));
    let frame: Value = serde_json::from_str(line).unwrap();
    assert_eq!(
        frame,
        json!({"peer":"plugin:fluxer:threads/345", "session":"123", "text":"hello there"})
    );
    assert_eq!(
        f.file("calls"),
        "send --from fluxer --wake --json 123 -\n",
        "a peer message is not the operator's"
    );
}

#[tokio::test]
async fn long_text_splits_under_the_prefix_and_keeps_its_attribution() {
    let f = Fixture::new(
        true,
        vec![reply(json!({"id":"876"})), reply(json!({"id":"877"}))],
    )
    .await;
    f.bind();
    let path = socket(&f);
    let text = "a".repeat(2100);
    let reply = ask(
        &path,
        &json!({"op":"send", "source":"threads", "peer":"345", "text":text, "session":null, "wake":false}),
    )
    .await;
    assert_eq!(reply, json!({"queued": true, "wake": false}));
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 2);
    let first = wire[0]["body"]["content"].as_str().unwrap();
    let second = wire[1]["body"]["content"].as_str().unwrap();
    assert!(first.starts_with("[Eidolon peer] "));
    assert!(first.encode_utf16().count() <= 2000);
    assert!(second.encode_utf16().count() <= 2000);
    assert_eq!(first.len() - "[Eidolon peer] ".len() + second.len(), 2100);
    assert!(!f.root.path().join("calls").exists(), "wake:false must not wake");
}

#[tokio::test]
async fn refused_wakes_reports_queued_without_a_wake() {
    let f = Fixture::new(true, vec![reply(json!({"id":"876"}))]).await;
    // A binding the CLI cannot address: the thread post stands, the wake is
    // reported for what it is.
    f.app
        .bindings
        .commit(|map| {
            map.insert("345".into(), Binding::new("not-an-id", "fixture", 8, None));
            Ok(())
        })
        .unwrap();
    let path = socket(&f);
    let reply = ask(
        &path,
        &json!({"op":"send", "source":"threads", "peer":"345", "text":"hello", "wake":true}),
    )
    .await;
    assert_eq!(reply, json!({"queued": true, "wake": false}));
    assert!(!f.root.path().join("calls").exists());
}

#[tokio::test]
async fn a_send_refuses_unknown_threads_credentials_and_empty_text() {
    let f = Fixture::new(true, vec![]).await;
    f.bind();
    let path = socket(&f);
    for (request, reason) in [
        (
            json!({"op":"send", "source":"threads", "peer":"999", "text":"x", "wake":true}),
            "thread not bound",
        ),
        (
            json!({"op":"send", "source":"threads", "peer":"../123", "text":"x", "wake":true}),
            "thread id",
        ),
        (
            json!({"op":"send", "source":"threads", "peer":"345", "text":"fake-test-key", "wake":true}),
            "credential",
        ),
        (
            json!({"op":"send", "source":"threads", "peer":"345", "text":"   ", "wake":true}),
            "message",
        ),
    ] {
        let reply = ask(&path, &request).await;
        assert_eq!(reply["queued"], false, "{request}");
        assert!(reply["error"].as_str().unwrap().contains(reason), "{request}");
    }
    assert!(f.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stale_socket_is_replaced_but_a_foreign_file_is_not() {
    let f = Fixture::new(true, vec![]).await;
    let path = f.root.path().join("run/.plugin-fluxer.sock");
    peers::start(f.app.clone(), path.clone()).unwrap();
    peers::start(f.app.clone(), path.clone()).unwrap();
    let other = f.root.path().join("run/not-a-socket");
    fs::write(&other, "keep").unwrap();
    assert!(peers::start(f.app.clone(), other.clone()).is_err());
    assert_eq!(fs::read_to_string(&other).unwrap(), "keep");
}
