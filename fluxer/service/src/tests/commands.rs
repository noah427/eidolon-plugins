use super::*;

fn message(id: usize, line: &str) -> Value {
    let mut e = event();
    e["id"] = json!(id.to_string());
    e["content"] = json!(line);
    e
}

async fn inbound(f: &Fixture, events: Vec<Value>) {
    let (tx, rx) = mpsc::channel(events.len());
    let instance = f.app.bindings.active("345").unwrap().instance;
    for e in events {
        tx.send((instance.clone(), e)).await.unwrap();
    }
    drop(tx);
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

#[tokio::test]
async fn compact_is_operator_only_and_never_sent_to_chat() {
    let f = Fixture::new(true, vec![reply(json!({"id":"789"}))]).await;
    f.bind();
    fs::write(f.root.path().join("reply"), "  floor journaled\n").unwrap();
    let (mut server, rx, task) = start_gateway(f.app.clone(), MELI).await;
    let mut other = message(11, "/compact");
    other["author"]["id"] = json!("555");
    let mut unbound = message(12, "/compact");
    unbound["channel_id"] = json!("999");
    let mut cmd = message(13, "/compact --keep-last 4");
    cmd["attachments"] = json!([{"id":"12","content_type":"image/jpeg",
        "url":format!("{}/media/attachments/345/12/image.jpg", f.origin)}]);
    let mut next = message(14, "next chat");
    next["channel_id"] = json!("999");
    for (i, e) in [other, unbound, cmd.clone(), cmd, next]
        .into_iter()
        .enumerate()
    {
        create(&mut server, i + 2, e).await;
    }
    server.send(msg(json!({"op":7}))).await.unwrap();
    assert!(task.await.unwrap().is_err());
    let waited = f
        .app
        .dispatch("wait", &json!({"after":"12", "timeout_s":1}))
        .await
        .unwrap();
    assert_eq!(waited["message"]["id"], "14");
    relay::inbound(f.app.clone(), rx).await;
    assert_eq!(
        f.file("calls"),
        "context --session 123 compact --keep-last 4\n"
    );
    assert!(!f.root.path().join("inbox").exists());
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 1);
    assert_eq!(wire[0]["uri"], "/api/v1/channels/345/messages");
    assert_eq!(
        wire[0]["body"],
        json!({"content":"floor journaled", "allowed_mentions":{}, "nonce":"cmd-13-0"})
    );
}

#[tokio::test]
async fn unknown_or_malformed_commands_answer_locally_and_chat_is_unchanged() {
    let invalid = [
        "/help",
        "/oops",
        "/",
        "/compact --keep-last 4294967296",
        "/compact --session 456",
        "/fork -1",
        "/goal pump on",
        "/fresh now",
        "/answer d1",
    ];
    let f = Fixture::new(
        true,
        invalid.iter().map(|_| reply(json!({"id":"789"}))).collect(),
    )
    .await;
    f.bind();
    let mut events: Vec<_> = invalid
        .iter()
        .enumerate()
        .map(|(i, s)| message(i + 1, s))
        .collect();
    events.push(message(20, "ordinary chat /compact\n"));
    inbound(&f, events).await;
    assert_eq!(
        f.file("calls"),
        "send --from fluxer --operator --wake --json 123 -\n"
    );
    assert_eq!(f.file("inbox"), "ordinary chat /compact\n");
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), invalid.len());
    let help = wire[0]["body"]["content"].as_str().unwrap();
    assert!(help.contains("/compact") && help.contains("/answer"));
    assert!(wire.iter().all(|c| c["body"]["content"] == help));
}

#[tokio::test]
async fn command_arguments_are_literal_and_cannot_choose_a_session_or_add_flags() {
    let cases: &[(&str, &[&str])] = &[
        ("/compact", &["compact"]),
        ("/pin a b", &["pin", "--", "a b"]),
        ("/unpin --help", &["unpin", "--", "--help"]),
        ("/note", &["note"]),
        ("/note -", &["note", "--", "-"]),
        (
            "/note --config file; $(echo hello)\nline 2",
            &["note", "--", "--config file; $(echo hello)\nline 2"],
        ),
        ("/fork 42", &["fork", "--upto", "42"]),
        ("/fresh", &["fresh"]),
        ("/exclude 5", &["exclude", "5"]),
        ("/restore 5", &["exclude", "5", "--restore"]),
        ("/goal", &["goals"]),
        ("/goal list", &["goals"]),
        ("/goals", &["goals"]),
        (
            "/goal create do  this",
            &["goal", "create", "--", "do  this"],
        ),
        ("/goal complete g1", &["goal", "complete", "--", "g1"]),
        ("/goal cancel g2", &["goal", "cancel", "--", "g2"]),
        (
            "/goal rename g3 --yolo",
            &["goal", "rename", "--", "g3", "--yolo"],
        ),
        ("/decide do it?", &["decide", "--", "do it?"]),
        (
            "/answer d1 yes please",
            &["answer", "--", "d1", "yes please"],
        ),
    ];
    let f = Fixture::new(
        true,
        cases.iter().map(|_| reply(json!({"id":"789"}))).collect(),
    )
    .await;
    f.bind();
    fs::write(f.root.path().join("reply"), "applied").unwrap();
    let mut expected = vec![];
    let mut events = vec![];
    for (i, (line, args)) in cases.iter().enumerate() {
        events.push(message(i + 1, line));
        expected.extend(["context", "--session", "123"]);
        expected.extend_from_slice(args);
    }
    inbound(&f, events).await;
    assert_eq!(
        f.file("context.argv")
            .split_terminator('\0')
            .collect::<Vec<_>>(),
        expected
    );
}

#[tokio::test]
async fn command_reply_retries_only_the_failed_utf16_chunk_with_the_same_nonce() {
    let f = Fixture::new(
        true,
        vec![
            reply(json!({"id":"789"})),
            StatusCode::TOO_MANY_REQUESTS.into_response(),
            reply(json!({"id":"790"})),
        ],
    )
    .await;
    f.bind();
    fs::write(f.root.path().join("reply"), "a".repeat(1999) + "🦀\n").unwrap();
    inbound(&f, vec![message(7, "/goals")]).await;
    assert_eq!(f.file("calls"), "context --session 123 goals\n");
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire.len(), 3);
    assert_eq!(wire[0]["body"]["content"], "a".repeat(1999));
    assert_eq!(wire[1]["body"]["content"], "🦀");
    assert_ne!(wire[0]["body"]["nonce"], wire[1]["body"]["nonce"]);
    assert_eq!(wire[1]["body"], wire[2]["body"]);
}

#[tokio::test]
async fn context_is_a_summary_and_secrets_and_raw_diagnostics_stay_private() {
    let f = Fixture::new(true, (0..3).map(|_| reply(json!({"id":"789"}))).collect()).await;
    f.bind();
    let report = "12.3kc total\nlast measured input: — (not measured)\nfloor: — (never compacted)";
    let path = f.root.path().join("reply");
    fs::write(
        &path,
        format!(
            "context of /private/session\n 123c user private label\n{}",
            report.replace("total", "total\n 123c private source")
        ),
    )
    .unwrap();
    inbound(&f, vec![message(1, "/context")]).await;
    fs::write(&path, "a".repeat(1999) + "fake-test-key").unwrap();
    inbound(&f, vec![message(2, "/note")]).await;
    fs::write(
        f.root.path().join("refusal"),
        "123 names no live session; private error",
    )
    .unwrap();
    inbound(&f, vec![message(3, "/fresh")]).await;
    let wire = f.calls.lock().unwrap();
    assert_eq!(wire[0]["body"]["content"], report);
    assert_eq!(
        wire[1]["body"]["content"],
        "Command output withheld: contains a credential."
    );
    assert_eq!(
        wire[2]["body"]["content"],
        "The bound session isn't running."
    );
    assert!(!f.file("calls").contains("send"));
}

#[tokio::test]
async fn deadline_does_not_claim_a_mutation_was_cancelled() {
    let f = Fixture::new(true, vec![]).await;
    fs::write(f.root.path().join("slow"), "").unwrap();
    let err = f
        .app
        .host
        .context("123", &["compact"], Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may still be queued"));
}
