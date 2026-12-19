//! Timeline events from a `senate acp` transcript ([`crate::acp::transcript`]).

use serde_json::Value;

use super::{Event, ToolResult, parse};
use crate::ipc::{
    TimelineKind as Kind, TimelineTodo, TimelineToolDetail as Detail, TimelineToolStatus,
};

/// Share only accepted content between the live client and the Timeline.
/// Older JSONL has no boundaries and retains the legacy interpretation.
pub(crate) fn prompt_items(text: &str, parts: crate::acp::transcript::Parts) -> Vec<Kind> {
    let Some(context) = text.get(parts.start..) else {
        return Vec::new();
    };
    if parts.origin == agentamer::acp::PromptOrigin::Person {
        return vec![Kind::UserMessage {
            text: context.to_owned(),
        }];
    }
    let mut items: Vec<_> = parse::senate_messages(context)
        .into_iter()
        .filter_map(|event| match event {
            Event::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    if items.is_empty() && !context.trim().is_empty() {
        items.push(Kind::SenateMessage {
            committee: None,
            seq: None,
            thread: None,
            from: None,
            kind: None,
            text: context.to_owned(),
        });
    }
    items
}

pub(super) fn events(record: &Value) -> Vec<Event> {
    let text = || record["text"].as_str().map(str::to_owned);
    match record["type"].as_str() {
        Some("user") if record.get("parts").is_some() => {
            match (
                record["text"].as_str(),
                serde_json::from_value(record["parts"].clone()),
            ) {
                (Some(text), Ok(parts)) => prompt_items(text, parts)
                    .into_iter()
                    .map(Event::Item)
                    .collect(),
                _ => Vec::new(),
            }
        }
        Some("user") => text()
            .map(|text| parse::user_text(&text))
            .unwrap_or_default(),
        Some("assistant") => text()
            .map(|text| vec![Event::Item(Kind::AssistantMessage { text })])
            .unwrap_or_default(),
        Some("reasoning") => text()
            .map(|text| vec![Event::Item(Kind::Reasoning { text })])
            .unwrap_or_default(),
        Some("notice") => text()
            .map(|text| {
                vec![parse::notice(
                    record["level"].as_str().unwrap_or("info"),
                    text,
                )]
            })
            .unwrap_or_default(),
        Some("plan") => vec![Event::Item(Kind::Todo {
            items: record["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    Some(TimelineTodo {
                        text: entry["content"].as_str()?.to_owned(),
                        status: entry["status"].as_str().unwrap_or("pending").to_owned(),
                    })
                })
                .collect(),
        })],
        Some(kind @ ("tool_call" | "tool_result")) => {
            let call = &record["call"];
            let Some(id) = call["id"].as_str() else {
                return Vec::new();
            };
            let detail = detail(call);
            let result = (kind == "tool_result").then(|| ToolResult {
                failed: call["status"] == "failed",
                output: output(call),
                exit_code: exit_code(call),
                detail: Some(detail.clone()),
            });
            let title = call["title"].as_str().filter(|title| !title.is_empty());
            let name = title
                .or_else(|| call["kind"].as_str())
                .unwrap_or("tool")
                .to_owned();
            vec![Event::Call {
                id: format!("acp:{id}"),
                kind: Kind::ToolCall {
                    call_id: id.to_owned(),
                    name,
                    status: TimelineToolStatus::Running,
                    output: None,
                    detail,
                },
                result,
            }]
        }
        _ => Vec::new(),
    }
}

/// The text of the call's `content` blocks (`ToolContent::Text`).
fn output(call: &Value) -> Option<String> {
    let parts: Vec<&str> = call["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|content| content["Text"].as_str())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn exit_code(call: &Value) -> Option<i64> {
    let output = &call["raw_output"];
    output["exitCode"]
        .as_i64()
        .or_else(|| output["exit_code"].as_i64())
}

fn input_string(call: &Value, keys: &[&str]) -> Option<String> {
    let input = &call["raw_input"];
    keys.iter().find_map(|key| match &input[*key] {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(words) => {
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            (!words.is_empty()).then(|| words.join(" "))
        }
        _ => None,
    })
}

fn detail(call: &Value) -> Detail {
    let title = call["title"].as_str().unwrap_or_default().to_owned();
    let location = call["locations"]
        .as_array()
        .and_then(|locations| locations.first())
        .and_then(|location| location[0].as_str())
        .map(str::to_owned);
    let path = || {
        location
            .clone()
            .or_else(|| input_string(call, &["path", "file_path", "abs_path"]))
            .unwrap_or_else(|| title.clone())
    };
    let diff = call["content"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|content| content.get("Diff"));
    match call["kind"].as_str().unwrap_or("other") {
        "execute" => Detail::Shell {
            command: input_string(call, &["command", "cmd"]).unwrap_or_else(|| title.clone()),
            cwd: input_string(call, &["cwd", "workdir"]),
            output: None,
            exit_code: None,
        },
        "read" => Detail::Read { path: path() },
        "edit" | "delete" | "move" => match diff {
            Some(diff) => Detail::Edit {
                path: diff["path"].as_str().map_or_else(path, str::to_owned),
                unified_diff: None,
                old: diff["old_text"].as_str().map(str::to_owned),
                new: diff["new_text"].as_str().map(str::to_owned),
            },
            None => Detail::Edit {
                path: path(),
                unified_diff: None,
                old: None,
                new: None,
            },
        },
        "search" => Detail::Search {
            query: input_string(call, &["query", "pattern"]).unwrap_or(title),
        },
        "fetch" => Detail::Fetch {
            url: input_string(call, &["url"]).unwrap_or(title),
        },
        _ => Detail::Other { summary: title },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentamer::acp::{ToolCall, ToolStatus};
    use serde_json::json;

    fn record(kind: &str, call: &ToolCall) -> Value {
        json!({"type": kind, "call": call})
    }

    #[test]
    fn person_and_committee_stay_distinct_even_when_the_person_quotes_an_envelope() {
        let header = "[senate · demo · seq 8 · from [senator::kim] · note in thread 2]\n│ 你好\n";
        let text = format!("{header}{header}");
        let record = |origin| json!({"type":"user","text":text,"parts":{"start":header.len(),"origin":origin}});
        let mut items = events(&record("host"));
        items.extend(events(&record("person")));
        assert!(matches!(items.as_slice(), [
            Event::Item(Kind::SenateMessage { thread: Some(2), from: Some(sender), text, .. }),
            Event::Item(Kind::UserMessage {text: person})
        ] if sender=="[senator::kim]" && text=="你好" && person==header));
        assert!(
            events(&json!({"type":"user","text":"你","parts":{"start":2,"origin":"person"}}))
                .is_empty()
        );
        assert!(
            matches!(events(&json!({"type":"user","text":"legacy"})).as_slice(),
            [Event::Item(Kind::UserMessage {text})] if text=="legacy")
        );
    }

    #[test]
    fn late_search_result_updates_the_same_row_and_truncation_resets_the_reader() {
        use crate::{session::Runtime, timeline::Transcript};
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        let mut call =
            ToolCall::parse(&json!({"toolCallId":"find","kind":"search","title":"symbols"}))
                .unwrap();
        writeln!(file, "{}", record("tool_call", &call)).unwrap();
        writeln!(file, "{}", json!({"type":"assistant","text":"next"})).unwrap();
        let mut reader = Transcript::open(path.clone(), Runtime::Acp).unwrap();
        let mut read = |after| {
            let end = reader.refreshed_len(&path, Runtime::Acp).unwrap()?;
            Some(reader.updates(end, after).unwrap())
        };
        let first = read(0).unwrap();
        assert_eq!(first.len(), 2);
        call.status = ToolStatus::Completed;
        call.content
            .push(agentamer::acp::ToolContent::Text("src/lib.rs".into()));
        write!(file, "{}", record("tool_result", &call)).unwrap();
        assert!(read(2).unwrap().is_empty());
        writeln!(file).unwrap();
        let update = read(2).unwrap();
        assert_eq!(update.len(), 1);
        assert_eq!(update[0].seq, first[0].seq);
        assert!(
            matches!(&update[0].kind,Kind::ToolCall{output:Some(text),status:TimelineToolStatus::Completed,..} if text=="src/lib.rs")
        );
        file.set_len(0).unwrap();
        assert!(read(2).is_none());
    }

    #[test]
    fn tool_records_from_the_acp_types_map_to_details() {
        let mut call = ToolCall::parse(
            &json!({"toolCallId":"t","title":"cargo test","kind":"execute",
            "status":"in_progress","rawInput":{"command":["cargo","test"]}}),
        )
        .unwrap();
        let found = events(&record("tool_call", &call));
        let [
            Event::Call {
                kind:
                    Kind::ToolCall {
                        detail: Detail::Shell { command, .. },
                        ..
                    },
                result: None,
                ..
            },
        ] = found.as_slice()
        else {
            panic!()
        };
        assert_eq!(command, "cargo test");
        call.apply(&json!({"status":"completed","rawOutput":{"exitCode":0},
            "content":[{"type":"content","content":{"type":"text","text":"ok"}}]}));
        assert_eq!(call.status, ToolStatus::Completed);
        let found = events(&record("tool_result", &call));
        let [
            Event::Call {
                result: Some(result),
                ..
            },
        ] = found.as_slice()
        else {
            panic!()
        };
        assert_eq!(result.output.as_deref(), Some("ok"));
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.failed);

        let edit = ToolCall::parse(
            &json!({"toolCallId":"e","title":"Edit","kind":"edit","status":"completed",
            "content":[{"type":"diff","path":"/w/a.rs","oldText":"a","newText":"b"}]}),
        )
        .unwrap();
        let found = events(&record("tool_result", &edit));
        let [
            Event::Call {
                kind:
                    Kind::ToolCall {
                        detail: Detail::Edit { path, old, new, .. },
                        ..
                    },
                ..
            },
        ] = found.as_slice()
        else {
            panic!()
        };
        assert_eq!(
            (path.as_str(), old.as_deref(), new.as_deref()),
            ("/w/a.rs", Some("a"), Some("b"))
        );
    }
}
