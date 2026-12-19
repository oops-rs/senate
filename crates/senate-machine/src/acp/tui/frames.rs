//! Drive the production output through a terminal emulator. Run with
//! --nocapture to inspect the screens (synthetic events, no agent process).
use super::*;
use agentamer::acp::{PermissionOption, SessionInfo};
use serde_json::json;

#[test]
fn conversation_frames() {
    let mut v = View::new(60, true, "ask".into());
    let mut d = Drawn::default();
    let mut tty = vt100::Parser::new(14u16.try_into().unwrap(), 60u16.try_into().unwrap(), 100);
    let mut capture = |v: &mut View, title: &str, expected: &str| {
        tty.process(frame(v, &mut d, 14).as_bytes());
        let screen = tty.screen().contents();
        println!(
            "\n### {title}\n\n```text\n{}\n```",
            screen.trim_end()
        );
        assert!(screen.contains(expected), "{screen}");
        assert_eq!(usize::from(tty.screen().cursor_position().1), d.cursor_col);
        screen
    };
    let ask = |v: &mut View, turn, s: &str| {
        v.on_event(AcpEvent::TurnStarted {
            turn,
            origin: PromptOrigin::Person,
            text: s.into(),
        })
    };
    let say = |v: &mut View, s: &str| v.on_event(AcpEvent::AgentMessage { text: s.into() });
    let end = |v: &mut View, turn, reason| {
        v.on_event(AcpEvent::TurnEnded {
            turn,
            stop_reason: Some(reason),
            error: None,
        })
    };
    v.on_input(Input::Senator("reviewer".into()));
    v.on_event(AcpEvent::Ready(SessionInfo {
        agent_name: Some("Fixture".into()),
        ..Default::default()
    }));
    ask(&mut v, 1, "Where do we parse the path?");
    say(&mut v, "In `src/path.rs`, just before validation.");
    end(&mut v, 1, StopReason::EndTurn);
    capture(&mut v, "Conversation", "src/path.rs");
    ask(&mut v, 2, "Handle 空路径 and add a test.");
    say(
        &mut v,
        "## Path validation\n\n- Check **empty input**\n- Preserve Unicode",
    );
    capture(&mut v, "Streaming Markdown", "empty input");
    say(
        &mut v,
        "\n\n```rust\nif path.is_empty() { return Err(Empty); }\n```\n",
    );
    let mut edit = ToolCall::parse(&json!({"toolCallId":"e","kind":"edit","title":"Guard empty paths","status":"completed",
        "content":[{"type":"diff","path":"src/path.rs","oldText":"parse(path)","newText":"validate(path)?;\nparse(path)"}]})).unwrap();
    v.on_event(AcpEvent::ToolCall(edit.clone()));
    capture(&mut v, "Coding task", "+ validate(path)?;");
    edit = ToolCall::parse(
        &json!({"toolCallId":"test","kind":"execute","title":"cargo test","status":"in_progress"}),
    )
    .unwrap();
    edit.content
        .push(ToolContent::Text("Running 12 tests".into()));
    v.on_event(AcpEvent::ToolCall(edit.clone()));
    capture(&mut v, "Tool in progress", "Running 12 tests");
    v.on_input(Input::Waiting);
    capture(&mut v, "Senate push while busy", "Senate waiting");
    let request = PermissionRequest {
        tool_call: edit,
        options: vec![
            PermissionOption {
                option_id: "yes".into(),
                name: "Run".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "Skip".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
    };
    v.on_event(AcpEvent::PermissionRequested {
        id: 7,
        request: request.clone(),
    });
    let prompt = capture(&mut v, "Permission", "allow once");
    assert!(prompt.contains("reject once"));
    v.on_event(AcpEvent::PermissionResolved {
        id: 7,
        request,
        outcome: PermissionOutcome::Cancelled,
        resolver: Resolver::TurnCancelled,
    });
    end(&mut v, 2, StopReason::Cancelled);
    let interrupted = capture(&mut v, "Interrupted operation", "Turn cancelled");
    assert!(interrupted.contains("unfinished"));
    v.on_event(AcpEvent::TurnStarted {turn:3,origin:PromptOrigin::Host,
        text:"[senate · demo · seq 20 · from [senator::lin] · note in thread 9]\n│ Please check the empty path.".into()});
    capture(
        &mut v,
        "Committee turn after admission",
        "demo #9 · [senator::lin]",
    );
    end(&mut v, 3, StopReason::EndTurn);
    for i in 4..=100 {
        ask(&mut v, i, &format!("Review case {i}"));
        say(&mut v, "Passed.");
        end(&mut v, i, StopReason::EndTurn);
    }
    let last = capture(&mut v, "Long conversation", "Review case 100");
    assert_eq!(last.matches("Review case 100").count(), 1);
    assert!(!last.contains("Review case 4"));
}
