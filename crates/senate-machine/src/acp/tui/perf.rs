//! Synthetic measurements only. See docs/acp-conversation.md for the comparison.
use super::*;
use std::hint::black_box;

fn measure(name: &str, count: usize, mut step: impl FnMut(usize) -> usize) {
    let mut times = Vec::new();
    let mut bytes = 0;
    for i in 0..count {
        let start = Instant::now();
        bytes += black_box(step(i));
        times.push(start.elapsed().as_nanos());
    }
    times.sort_unstable();
    println!(
        "{name:14} n={count:5} ns p50={:9} p95={:9} total={:12} bytes={bytes}",
        times[count / 2],
        times[count * 95 / 100],
        times.iter().sum::<u128>()
    );
}

#[test]
#[ignore = "manual terminal latency and volume measurements"]
fn conversation() {
    let batch = std::env::var("ACP_BATCH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    println!("Events per frame: {batch}");
    let mut v = View::new(80, true, "ask".into());
    let mut d = Drawn::default();
    let paint = |v: &mut View, d: &mut Drawn| black_box(frame(v, d, 24)).len();
    paint(&mut v, &mut d);
    measure("idle", 100, |_| paint(&mut v, &mut d));
    let mut turn = 0;
    let mut start = |v: &mut View| {
        turn += 1;
        v.on_event(AcpEvent::TurnStarted {
            turn,
            origin: PromptOrigin::Person,
            text: "review".into(),
        });
        turn
    };
    let end = |v: &mut View, turn| {
        v.on_event(AcpEvent::TurnEnded {
            turn,
            stop_reason: Some(StopReason::EndTurn),
            error: None,
        })
    };
    let chunk = |v: &mut View, text: &str| v.on_event(AcpEvent::AgentMessage { text: text.into() });
    measure("first output", 200, |_| {
        let id = start(&mut v);
        chunk(&mut v, "Hello, 世界!");
        let n = paint(&mut v, &mut d);
        end(&mut v, id);
        v.take_committed();
        n
    });
    let doc = "## Changes\n\n- **ready** · 测试 [docs](https://example.org)\n- `cargo test`\n\n"
        .repeat(100);
    measure("markdown", 30, |_| {
        chunk(&mut v, &doc);
        paint(&mut v, &mut d)
    });
    let id = start(&mut v);
    chunk(&mut v, "```rust\n");
    measure("code stream", 1024, |i| {
        chunk(&mut v, "let 中文 = 42; // test\n");
        if (i + 1) % batch == 0 {
            paint(&mut v, &mut d)
        } else {
            0
        }
    });
    measure("key in stream", 100, |_| {
        v.on_key(Key::Char('中'));
        let n = paint(&mut v, &mut d);
        v.on_key(Key::Backspace);
        n
    });
    measure("resize", 50, |i| {
        v.resize(if i % 2 == 0 { 28 } else { 120 });
        paint(&mut v, &mut d)
    });
    chunk(&mut v, "```\n");
    let mut tool = ToolCall::parse(&serde_json::json!({"toolCallId":"t","title":"build","kind":"execute","status":"in_progress"})).unwrap();
    tool.content
        .push(ToolContent::Text("result\n".repeat(16000)));
    measure("tool updates", 256, |i| {
        v.on_event(AcpEvent::ToolCallUpdate(tool.clone()));
        if (i + 1) % batch == 0 {
            paint(&mut v, &mut d)
        } else {
            0
        }
    });
    tool.status = ToolStatus::Completed;
    v.on_event(AcpEvent::ToolCallUpdate(tool));
    end(&mut v, id);
    paint(&mut v, &mut d);
    v.resize(32);
    measure("long session", 2000, |_| {
        let id = start(&mut v);
        chunk(&mut v, "English 与中文 👩‍💻 mixed-width text.\n\n");
        end(&mut v, id);
        paint(&mut v, &mut d)
    });
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"assistant\",\"text\":\"test 中文\"}\n".repeat(10000),
    )
    .unwrap();
    measure("history tail", 20, |_| {
        let mut reader =
            crate::timeline::Transcript::open(path.clone(), crate::session::Runtime::Acp).unwrap();
        let page = reader
            .page(crate::ipc::TimelineDirection::Tail, None, 50)
            .unwrap();
        assert_eq!(page.items.len(), 50);
        0
    });
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status
            .lines()
            .filter(|s| s.starts_with("VmRSS:") || s.starts_with("VmHWM:"))
        {
            println!("{line}");
        }
    }
}
