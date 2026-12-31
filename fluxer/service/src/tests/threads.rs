//! Existing threads: real gateway frames, host argv and loopback HTTP only.
use super::*;

const SECRET: &str = "fake-hook-key";
const EXECUTE: &str = "/api/v1/webhooks/789/fake-hook-key?thread_id=345&wait=true";

fn existing() -> Value {
    json!({"id":"345","type":11,"guild_id":GUILD,"parent_id":"222","owner_id":"999"})
}

fn parent() -> Value {
    json!({"id":"222","type":0,"guild_id":GUILD})
}

fn hook() -> Value {
    json!({"id":"789","type":1,"name":"Eidolon","token":SECRET,
        "channel_id":"222","guild_id":GUILD,"user":{"id":MELI}})
}

fn posted() -> Response {
    reply(json!({"id":"876","channel_id":"345","webhook_id":"789"}))
}

fn args() -> Value {
    json!({"thread_id":"345","session_id":"123","label":"Ada"})
}

async fn attached(posts: Vec<Response>) -> Fixture {
    let mut responses = vec![reply(existing()), reply(parent()), reply(json!([hook()]))];
    responses.extend(posts);
    let f = Fixture::new(true, responses).await;
    assert_eq!(
        f.app.dispatch("bind_thread", &args()).await.unwrap(),
        args()
    );
    assert_eq!(f.calls.lock().unwrap().len(), 3); // reused, not created
    f
}

#[tokio::test]
async fn bind_refuses_bad_ids_labels_plain_channels_and_foreign_threads_or_parents() {
    let mut foreign = existing();
    foreign["guild_id"] = json!("777");
    let f = Fixture::new(
        true,
        vec![
            reply(json!({"id":"345","type":0,"guild_id":GUILD,"parent_id":"222"})),
            reply(foreign),
            reply(existing()),
            reply(json!({"id":"222","guild_id":"777"})),
        ],
    )
    .await;
    for (key, bad) in [
        ("thread_id", json!("../123")),
        ("label", json!(" ")),
        ("label", json!("α".repeat(81))),
        ("label", json!("fake-test-key")),
    ] {
        let mut input = args();
        input[key] = bad;
        assert!(f.app.dispatch("bind_thread", &input).await.is_err());
    }
    assert!(f.calls.lock().unwrap().is_empty());
    for reason in ["type 11", "this guild", "parent"] {
        let error = f.app.dispatch("bind_thread", &args()).await.unwrap_err();
        assert!(error.to_string().contains(reason));
    }
    assert!(f.app.bindings.snapshot().is_empty());
    let calls = f.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert!(
        calls
            .iter()
            .all(|c| c["method"] == "GET" && !c["uri"].as_str().unwrap().contains("webhooks"))
    );
}

#[tokio::test]
async fn bind_creates_own_webhook_executes_as_label_and_close_forgets_it() {
    let mut other = hook();
    other["user"]["id"] = json!(KNIGHT);
    let f = Fixture::new(
        true,
        vec![
            reply(existing()),
            reply(parent()),
            reply(json!([other])),
            reply(hook()),
            posted(),
        ],
    )
    .await;
    assert_eq!(
        f.app.dispatch("bind_thread", &args()).await.unwrap(),
        args()
    );
    assert!(f.app.dispatch("bind_thread", &args()).await.is_err());
    assert_eq!(f.app.bindings.active("345").unwrap().after, 8);
    let file = f.root.path().join("bindings");
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
    let saved: Value = serde_json::from_str(&f.file("bindings")).unwrap();
    assert_eq!(
        saved["345"]["webhook"],
        json!({"parent_id":"222","id":"789","token":SECRET})
    );
    for method in ["threads", "status"] {
        let output = f.app.dispatch(method, &json!({})).await.unwrap();
        assert!(!output.to_string().contains(SECRET));
    }
    let post = json!({"thread_id":"345","text":"@everyone extra"});
    assert_eq!(
        f.app.dispatch("post", &post).await.unwrap()["message_id"],
        "876"
    );
    assert!(
        f.app
            .dispatch("post", &json!({"thread_id":"345","text":SECRET}))
            .await
            .is_err()
    );
    f.app.dispatch("close_thread", &args()).await.unwrap();
    assert!(f.app.dispatch("post", &post).await.is_err());
    assert!(relay::eligible(&f.app, &event()).is_none());
    assert_eq!(f.file("bindings"), "{}");
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 5);
    assert!(wire[..4].iter().all(|c| c["auth"] == "Bot fake-test-key"));
    assert_eq!(wire[0]["uri"], "/api/v1/channels/345");
    assert_eq!(wire[1]["uri"], "/api/v1/channels/222");
    assert_eq!(wire[2]["method"], "GET");
    assert_eq!(wire[2]["uri"], "/api/v1/channels/222/webhooks");
    assert_eq!(wire[3]["method"], "POST");
    assert_eq!(wire[3]["uri"], wire[2]["uri"]);
    assert_eq!(wire[3]["body"], json!({"name":"Eidolon"}));
    assert_eq!(
        wire[4],
        json!({"method":"POST","uri":EXECUTE,"auth":null,
        "body":{"content":"@everyone extra","username":"Ada","allowed_mentions":{}}})
    );
}

async fn relay_events(f: &Fixture, events: Vec<Value>) {
    let (mut server, rx, task) = start_gateway(f.app.clone(), MELI).await;
    for (i, e) in events.into_iter().enumerate() {
        create(&mut server, i + 2, e).await;
    }
    server.send(msg(json!({"op":7}))).await.unwrap();
    assert_eq!(
        task.await.unwrap().unwrap_err().to_string(),
        "gateway requested reconnect"
    );
    relay::inbound(f.app.clone(), rx).await;
    assert!(
        f.app
            .bindings
            .active("345")
            .unwrap()
            .inbound_error
            .is_none()
    );
}

fn chat(id: u64, content: &str) -> Value {
    let mut e = event();
    e["id"] = json!(id.to_string());
    e["content"] = json!(content);
    e["author"] = json!({"id":"777","username":"Wren"});
    e
}

#[tokio::test]
async fn any_human_wakes_as_untrusted_chat_but_only_operator_runs_commands() {
    let f = attached(vec![posted()]).await;
    fs::write(f.root.path().join("reply"), "compacted").unwrap();
    let mut cmd = event();
    cmd["content"] = json!("/compact");
    relay_events(&f, vec![chat(454, "hey"), chat(455, "/compact"), cmd]).await;
    let calls = f.file("calls");
    assert_eq!(
        calls
            .matches("send --from fluxer --wake --json 123 -")
            .count(),
        2
    );
    assert_eq!(calls.matches("context --session 123 compact").count(), 1);
    assert!(!calls.contains("--operator"));
    let inbox = f.file("inbox");
    let summary: Value = serde_json::from_str(inbox.split_once('\n').unwrap().1).unwrap();
    assert_eq!(summary["author"], "Wren");
    assert_eq!(summary["author_id"], "777");
    assert_eq!(summary["content"], "/compact");
    assert_eq!(summary["bot"], false);
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire[3]["uri"], EXECUTE);
    assert_eq!(
        wire[3]["body"],
        json!({"content":"compacted","allowed_mentions":{},"nonce":"cmd-456-0","username":"Ada"})
    );
}

#[tokio::test]
async fn only_direct_bot_mentions_wake_once_until_a_human_wake() {
    let f = attached(vec![]).await;
    let ping = |id| {
        let mut e = chat(id, "ping");
        e["author"]["bot"] = json!(true);
        e["mentions"] = json!([{"id":MELI}]);
        e
    };
    for (key, bad) in [
        ("mentions", json!([])),
        ("type", json!(19)),
        ("author", json!({"id":MELI})),
        ("webhook_id", json!("789")),
        ("flags", json!(2)),
        ("guild_id", json!("777")),
    ] {
        let mut e = ping(11);
        e[key] = bad;
        assert!(relay::eligible(&f.app, &e).is_none());
    }
    relay_events(&f, vec![ping(12), ping(13)]).await;
    assert_eq!(f.file("calls").matches("send ").count(), 1);
    assert!(f.file("inbox").contains("\"bot\":true"));
    let stored = Bindings::load(f.root.path().join("bindings")).unwrap();
    assert!(stored.snapshot()["345"].last_wake_was_bot);
    relay_events(&f, vec![ping(14), event(), ping(15), ping(16)]).await;
    assert_eq!(f.file("calls").matches("send ").count(), 3);
    assert_eq!(f.file("calls").matches("--operator").count(), 1);
    assert!(f.file("inbox").contains("\"id\":\"15\""));
}

#[tokio::test]
async fn restart_rechecks_hook_and_retries_only_unconfirmed_journal_chunks() {
    let f = attached(vec![]).await;
    let mut other = hook();
    other["user"]["id"] = json!(KNIGHT);
    let mut r = Fixture::new(
        true,
        vec![
            reply(existing()),
            reply(other),
            reply(existing()),
            reply(hook()),
            posted(),
            StatusCode::TOO_MANY_REQUESTS.into_response(),
            posted(),
        ],
    )
    .await;
    Arc::get_mut(&mut r.app).unwrap().bindings =
        Bindings::load(f.root.path().join("bindings")).unwrap();
    let binding = &r.app.bindings.snapshot()["345"];
    assert!(r.app.bindings.active("345").is_err());
    let mut seen = None;
    assert!(
        relay::poll(&r.app, "345", binding, &mut seen)
            .await
            .is_err()
    );
    assert!(r.app.bindings.active("345").is_err());
    let delta = r.root.path().join("delta");
    let log = |text| {
        json!({"id":10,"kind":{"AssistantMessage":{"content":[{"type":"text","text":text}]}}})
            .to_string()
    };
    fs::write(&delta, log("a".repeat(1999) + "🦀")).unwrap();
    let err = relay::poll(&r.app, "345", binding, &mut seen)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("429") && !format!("{err:?}").contains(SECRET));
    let partial = r.app.bindings.active("345").unwrap();
    assert_eq!((partial.after, partial.part), (9, 1));
    relay::poll(&r.app, "345", &partial, &mut seen)
        .await
        .unwrap();
    let done = r.app.bindings.active("345").unwrap();
    assert_eq!((done.after, done.part), (10, 0));
    fs::write(delta, log("a".repeat(1999) + SECRET)).unwrap();
    assert!(relay::poll(&r.app, "345", &done, &mut None).await.is_err());
    let wire = r.calls.lock().unwrap();
    assert_eq!(wire.len(), 7);
    assert_eq!(wire[3]["uri"], "/api/v1/webhooks/789");
    assert_eq!(wire[3]["auth"], "Bot fake-test-key");
    assert!(
        wire[4..]
            .iter()
            .all(|c| c["uri"] == EXECUTE && c["auth"].is_null() && c["body"]["username"] == "Ada")
    );
    assert_eq!(wire[4]["body"]["content"], "a".repeat(1999));
    assert_eq!(wire[5]["body"]["content"], "🦀");
    assert_ne!(wire[4]["body"]["nonce"], wire[5]["body"]["nonce"]);
    assert_eq!(wire[5], wire[6]);
}

#[tokio::test]
async fn rebind_does_not_accept_queued_commands_or_replies_from_old_binding() {
    let f = attached(vec![
        reply(existing()),
        reply(parent()),
        reply(json!([hook()])),
    ])
    .await;
    let old = f.app.bindings.active("345").unwrap();
    let mut cmd = event();
    cmd["content"] = json!("/compact");
    let (tx, rx) = mpsc::channel(1);
    tx.send((old.instance.clone(), cmd)).await.unwrap();
    drop(tx);
    f.app.dispatch("close_thread", &args()).await.unwrap();
    let bound = f
        .app
        .dispatch(
            "bind_thread",
            &json!({"thread_id":"345","session_id":"123"}),
        )
        .await
        .unwrap();
    assert_eq!(bound["label"], "Eidolon");
    relay::inbound(f.app.clone(), rx).await;
    assert!(!f.file("calls").contains("context"));
    assert!(f.app.post("345", &old, "late", None).await.is_err());
    assert_eq!(f.calls.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn wait_by_plain_channel_id_needs_no_binding_mention_or_author_filter() {
    let f = Fixture::new(true, vec![]).await;
    let (mut server, mut relay, _task) = start_gateway(f.app.clone(), MELI).await;
    let filters = json!({"channel_id":"222", "timeout_s":2});
    let mut wait = std::pin::pin!(f.app.dispatch("wait", &filters));
    assert!(futures::poll!(&mut wait).is_pending());
    let mut message = chat(123, "anyone here?");
    message["channel_type"] = json!(0);
    message["channel_id"] = json!("222");
    create(&mut server, 2, message).await;
    assert_eq!(wait.await.unwrap()["message"]["content"], "anyone here?");
    assert!(relay.try_recv().is_err());
}

#[tokio::test]
async fn webhook_errors_do_not_expose_response_body_or_secret_url() {
    let f = attached(vec![
        SECRET.into_response(),
        (StatusCode::FORBIDDEN, SECRET).into_response(),
        reply(json!({"id":"876","channel_id":"555","webhook_id":"789"})),
    ])
    .await;
    for expected in [
        "invalid Fluxer webhook response",
        "403",
        "unexpected webhook reply",
    ] {
        let error = f
            .app
            .dispatch("post", &json!({"thread_id":"345","text":"hi"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected));
        assert!(!format!("{error:?}").contains(SECRET));
    }
}

#[tokio::test]
async fn binding_store_must_be_private_and_not_a_symlink() {
    let f = attached(vec![]).await;
    let path = f.root.path().join("bindings");
    let link = f.root.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(Bindings::load(link).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Bindings::load(path).is_err());
}

#[tokio::test]
async fn thread_delete_in_the_verified_parent_closes_a_manual_binding() {
    let f = attached(vec![]).await;
    let (mut server, mut rx, task) = start_gateway(f.app.clone(), MELI).await;
    let delete = |s, parent| {
        msg(json!({"op":0,"t":"THREAD_DELETE","s":s,
        "d":{"id":"345","parent_id":parent,"guild_id":GUILD,"owner_id":"999"}}))
    };
    server.send(delete(2, FORUM)).await.unwrap();
    create(&mut server, 3, chat(7, "still bound")).await;
    server.send(delete(4, "222")).await.unwrap();
    server.send(msg(json!({"op":7}))).await.unwrap();
    assert!(task.await.unwrap().is_err());
    assert_eq!(rx.recv().await.unwrap().1["id"], "7");
    assert!(f.app.bindings.snapshot().is_empty());
}
