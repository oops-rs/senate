//! Adapt Senate's delivery envelope to Agentamer's scripted test agent.
//! Give each fresh process a distinct native ID so fallback cannot appear
//! to have restored the missing conversation.

use agentamer::acp::fake::{FakeOptions, serve};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const COMMANDS: &[&str] = &[
    "hello",
    "permit",
    "files",
    "run",
    "edit",
    "wait",
    "fail",
    "malformed",
    "eof",
];

fn extract_senate_command(raw: &str) -> String {
    // When a fresh-session handoff precedes a new delivery, only inspect the
    // newly delivered block so quoted historical commands are not re-run.
    let active = if raw.starts_with("[senate] This Senate session was restored") {
        raw.rfind("\n\n[senate]").map_or(raw, |idx| &raw[idx + 2..])
    } else {
        raw
    };
    let lines: Vec<&str> = active
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('↳'))
        .map(|line| line.trim_start_matches('│').trim())
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|line| COMMANDS.contains(&line.split(' ').next().unwrap_or_default()))
        .or(lines.last())
        .copied()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let options = FakeOptions {
        load_session: std::env::var_os("FAKE_ACP_NO_LOAD").is_none(),
    };
    let (input, mut feed) = tokio::io::duplex(65536);
    let (output, writer) = tokio::io::duplex(65536);
    let prompts = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Some(line) = lines.next_line().await? {
            let mut frame: Value = serde_json::from_str(&line)?;
            if frame["method"] == "session/prompt" {
                let prompt = &mut frame["params"]["prompt"][0]["text"];
                *prompt = json!(extract_senate_command(prompt.as_str().unwrap_or_default()));
            }
            feed.write_all(&serde_json::to_vec(&frame)?).await?;
            feed.write_all(b"\n").await?;
        }
        feed.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    let responses = async {
        let native_id = json!(format!("fake-{}", std::process::id()));
        let mut lines = BufReader::new(output).lines();
        let mut stdout = tokio::io::stdout();
        while let Some(line) = lines.next_line().await? {
            // The library starts numbering at fake-1 in every process.
            // Subsequent prompts and session/load carry the actual ID.
            let mut line = line;
            if let Ok(mut frame) = serde_json::from_str::<Value>(&line) {
                // Include occupancy in the fixture's historical load stream.
                if frame["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("(replayed "))
                {
                    let usage = json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId": frame["params"]["sessionId"],
                        "update":{"sessionUpdate":"usage_update","size":4096,"used":999}
                    }});
                    stdout.write_all(format!("{usage}\n").as_bytes()).await?;
                }
                if frame["result"]["sessionId"] == "fake-1" {
                    frame["result"]["sessionId"] = native_id.clone();
                    line = serde_json::to_string(&frame)?;
                } else if frame["params"]["sessionId"] == "fake-1" {
                    frame["params"]["sessionId"] = native_id.clone();
                    line = serde_json::to_string(&frame)?;
                }
            }
            stdout.write_all(line.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(prompts, serve(input, writer, options), responses)?;
    Ok(())
}
