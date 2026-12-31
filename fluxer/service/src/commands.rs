//! Operator commands in verified forum threads. This is an allowlist of
//! `eidolon context` arguments, not a shell or a generic CLI proxy.
use std::time::Duration;

use anyhow::Result;

use crate::{App, relay::chunks};

const HELP: &str = "Session commands (public replies; changes need no further confirmation):
`/help` — show this list
`/context` — show context size and compaction status
`/compact [--keep-last N]` — summarise history, keeping N messages verbatim
`/note [text|-]` — show, set or clear the standing note
`/pin <path>` — read a file into every turn
`/unpin <path>` — stop including that file
`/fork <record>` — move the head; next turn branches here
`/fresh` — drop backend state so the next turn replays the branch
`/exclude <record>` — omit a record from replay
`/restore <record>` — put it back
`/goal [list]` or `/goals` — list goals and pump status
`/goal create <text>` — declare a goal
`/goal complete <id>` — mark it done
`/goal cancel <id>` — cancel it
`/goal rename <id> <text>` — change its wording
`/decide <prompt>` — raise a non-blocking question
`/answer <id> <text>` — answer a decision by its full ID";

enum Action<'a> {
    Reply(&'static str),
    Context(Vec<&'a str>),
}

// Split off one word at a time. Paths and free text are a single literal
// argument after `--`, even if they contain spaces or start with a CLI flag.
fn split(line: &str) -> (&str, &str) {
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(word, rest)| (word, rest.trim_start()))
}

fn parse(line: &str) -> Action<'_> {
    use Action::{Context, Reply};
    let (verb, rest) = split(line.trim_end());
    let (first, tail) = split(rest);
    match (verb, rest) {
        ("/context", "") => Context(vec!["inspect"]),
        ("/compact", "") => Context(vec!["compact"]),
        ("/compact", _) if first == "--keep-last" && tail.parse::<u32>().is_ok() => {
            Context(vec!["compact", "--keep-last", tail])
        }
        ("/note", "") => Context(vec!["note"]),
        ("/note" | "/pin" | "/unpin" | "/decide", arg) if !arg.is_empty() => {
            Context(vec![&verb[1..], "--", arg])
        }
        ("/fork", id) if id.parse::<u64>().is_ok() => Context(vec!["fork", "--upto", id]),
        ("/fresh", "") => Context(vec!["fresh"]),
        ("/exclude", id) if id.parse::<u64>().is_ok() => Context(vec!["exclude", id]),
        ("/restore", id) if id.parse::<u64>().is_ok() => Context(vec!["exclude", id, "--restore"]),
        ("/goals", "") | ("/goal", "" | "list") => Context(vec!["goals"]),
        ("/goal", _) => match (first, split(tail)) {
            ("create", _) if !tail.is_empty() => Context(vec!["goal", "create", "--", tail]),
            ("complete" | "cancel", (id, "")) if !id.is_empty() => {
                Context(vec!["goal", first, "--", id])
            }
            ("rename", (id, text)) if !text.is_empty() => {
                Context(vec!["goal", "rename", "--", id, text])
            }
            ("reopen", _) => Reply("Goal reopening is not available in eidolon context."),
            _ => Reply(HELP),
        },
        ("/answer", _) if !tail.is_empty() => Context(vec!["answer", "--", first, tail]),
        ("/steer", _) => {
            Reply("No separate steer command. Send ordinary chat to steer or wake the session.")
        }
        _ => Reply(HELP),
    }
}

pub async fn handle(
    app: &App,
    thread: &str,
    message: &str,
    session: &str,
    line: &str,
) -> Result<()> {
    let reply = match parse(line) {
        Action::Reply(text) => text.to_owned(),
        Action::Context(_) if line.contains(&app.api.token) => {
            "Refusing credential in command.".into()
        }
        Action::Context(args) => app
            .host
            .context(session, &args, Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| e.to_string()),
    };
    // Check before splitting: a credential can straddle the chunk boundary.
    let text = if reply.contains(&app.api.token) {
        "Command output withheld: contains a credential."
    } else {
        reply.trim()
    };
    for (i, piece) in chunks(text).enumerate() {
        // A Fluxer message ID is globally unique. Keep this nonce distinct
        // from journal and responder replies. Retry only the unconfirmed
        // POST, never the command, well inside Fluxer's five-minute window.
        let nonce = format!("cmd-{message}-{i}");
        for attempt in 0..3 {
            app.bindings.active(thread)?;
            match app.api.post(thread, piece, Some(&nonce)).await {
                Ok(_) => break,
                Err(e) if attempt == 2 => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_secs(1 << attempt)).await,
            }
        }
    }
    Ok(())
}
