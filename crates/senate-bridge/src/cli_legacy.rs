//! Translate historical spellings before Clap parses the canonical tree.
//! Common shortcuts are silent. Relocated commands print their new path.

use std::ffi::OsString;

/// One renamed command: the old words after `senate`, and what they are now.
struct Rename {
    old: &'static [&'static str],
    new: &'static [&'static str],
}

const fn r(old: &'static [&'static str], new: &'static [&'static str]) -> Rename {
    Rename { old, new }
}

/// Longest first where one old name begins another.
const MOVED: &[Rename] = &[
    // One-release silent compatibility rewrites for deduplicated subcommands.
    r(&["committee", "memory", "search"], &["committee", "memory"]),
    r(&["memory", "search"], &["committee", "memory"]),
    r(&["session", "watch"], &["watch"]),
    r(&["session", "start"], &["spawn"]),
    r(&["setup", "update"], &["update"]),
    r(&["thread", "close"], &["inbox", "close"]),
    r(&["tell"], &["ask", "--note"]),
    r(&["committees"], &["committee"]),
    r(&["desk-worker"], &["desk", "worker"]),
    r(&["profiles"], &["session", "profiles"]),
    r(&["cleanup"], &["session", "cleanup"]),
    r(&["memory"], &["committee", "memory"]),
    r(&["stats"], &["committee", "stats"]),
    r(&["take"], &["thread", "take"]),
    r(&["acp"], &["session", "acp"]),
    r(&["a2a"], &["senator", "a2a"]),
    #[cfg(unix)]
    r(&["scene"], &["app", "scene"]),
    r(&["observe"], &["senator", "observe"]),
    r(&["card"], &["senator", "card"]),
    r(&["chat"], &["thread", "chat"]),
    r(&["conference"], &["thread", "conference"]),
    r(&["where"], &["committee", "where"]),
    r(&["leave"], &["committee", "leave"]),
    r(&["open"], &["app", "open"]),
];

const MANAGE_SECRETARY: Rename = r(&["secretary"], &["desk", "secretary"]);

fn legacy_secretary(words: &[&str]) -> bool {
    let ["secretary", rest @ ..] = words else {
        return false;
    };
    rest.iter()
        .copied()
        .find(|word| !matches!(*word, "-v" | "--verbose"))
        .is_some_and(|word| {
            matches!(
                word,
                "ask" | "list" | "appoint" | "dismiss" | "desk" | "work" | "--for"
            ) || word.starts_with("--for=")
        })
}

/// Says on stderr that `old` is now `new`.
pub(super) fn point(old: &str, new: &str) {
    if matches!(
        old,
        "where"
            | "leave"
            | "open"
            | "session watch"
            | "session start"
            | "setup update"
            | "thread close"
            | "committee memory search"
            | "memory search"
    ) {
        return;
    }
    let locale = super::cli_locale();
    eprintln!(
        "{}",
        locale.pick(
            format!("senate：`senate {old}` 已改为 `senate {new}`。"),
            format!("senate: `senate {old}` is now `senate {new}`.")
        )
    );
}

/// `args` (the program name first) with an old command name replaced by
/// its new one, and the pointer to print for it; `None` when nothing in
/// it is an old name.
pub(super) fn rewrite(args: &[OsString]) -> Option<(Vec<OsString>, String, String)> {
    // The global flag may come before the command.
    let at = 1 + args[1..]
        .iter()
        .take_while(|a| matches!(a.to_str(), Some("-v" | "--verbose")))
        .count();
    let at = at + usize::from(args.get(at).is_some_and(|word| word == "help"));
    let words: Vec<&str> = args[at..]
        .iter()
        .map(|a| a.to_str().unwrap_or(""))
        .collect();
    let rename = MOVED
        .iter()
        .find(|r| words.len() >= r.old.len() && words[..r.old.len()] == *r.old)
        .or_else(|| legacy_secretary(&words).then_some(&MANAGE_SECRETARY))?;
    let mut out: Vec<OsString> = args[..at].to_vec();
    out.extend(rename.new.iter().map(|w| OsString::from(*w)));
    out.extend(args[at + rename.old.len()..].iter().cloned());
    Some((out, rename.old.join(" "), rename.new.join(" ")))
}

/// Resolve a partially typed legacy invocation without printing migration hints.
pub(super) fn completion_prefix(args: &[OsString]) -> Vec<OsString> {
    rewrite(args).map_or_else(|| args.to_vec(), |(words, _, _)| words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn rewritten(old: &str) -> Option<(String, String, String)> {
        let args: Vec<OsString> = std::iter::once("senate")
            .chain(old.split(' '))
            .map(OsString::from)
            .collect();
        rewrite(&args).map(|(args, old, new)| {
            let args: Vec<&str> = args[1..].iter().map(|a| a.to_str().unwrap()).collect();
            (args.join(" "), old, new)
        })
    }

    const CASES: &[(&str, &str, &str, &str)] = &[
        (
            "session watch --all",
            "watch --all",
            "session watch",
            "watch",
        ),
        (
            "session start claude",
            "spawn claude",
            "session start",
            "spawn",
        ),
        (
            "setup update --check",
            "update --check",
            "setup update",
            "update",
        ),
        (
            "thread close 12",
            "inbox close 12",
            "thread close",
            "inbox close",
        ),
        (
            "committee memory search storage --all-committees",
            "committee memory storage --all-committees",
            "committee memory search",
            "committee memory",
        ),
        (
            "memory search storage",
            "committee memory storage",
            "memory search",
            "committee memory",
        ),
        (
            "tell claude hello",
            "ask --note claude hello",
            "tell",
            "ask --note",
        ),
        (
            "committees list --archived",
            "committee list --archived",
            "committees",
            "committee",
        ),
        (
            "profiles",
            "session profiles",
            "profiles",
            "session profiles",
        ),
        (
            "cleanup --dry-run",
            "session cleanup --dry-run",
            "cleanup",
            "session cleanup",
        ),
        (
            "secretary ask hello",
            "desk secretary ask hello",
            "secretary",
            "desk secretary",
        ),
        (
            "secretary --verbose --for alice desk",
            "desk secretary --verbose --for alice desk",
            "secretary",
            "desk secretary",
        ),
        (
            "memory release",
            "committee memory release",
            "memory",
            "committee memory",
        ),
        (
            "stats --json",
            "committee stats --json",
            "stats",
            "committee stats",
        ),
        ("take 12", "thread take 12", "take", "thread take"),
        (
            "where --all",
            "committee where --all",
            "where",
            "committee where",
        ),
        (
            "leave --alias",
            "committee leave --alias",
            "leave",
            "committee leave",
        ),
        ("open inbox", "app open inbox", "open", "app open"),
        (
            "-v profiles",
            "-v session profiles",
            "profiles",
            "session profiles",
        ),
    ];

    #[test]
    fn every_moved_name_becomes_its_new_command_and_parses() {
        for (old, new, from, to) in CASES {
            let (args, said_old, said_new) =
                rewritten(old).unwrap_or_else(|| panic!("`{old}` is not rewritten"));
            assert_eq!(&args, new, "`{old}`");
            assert_eq!((&said_old[..], &said_new[..]), (*from, *to), "`{old}`");
            let argv = std::iter::once("senate").chain(args.split(' '));
            if let Err(error) = super::super::Cli::try_parse_from(argv) {
                panic!("`{old}` -> `{args}` does not parse: {error}");
            }
        }
    }

    #[test]
    fn retired_names_are_not_rewritten() {
        for retired in [
            "watch-all",
            "sessions",
            "sessions stop",
            "stop reviewer",
            "restore reviewer",
            "aliases",
            "alias rm nous::main",
            "pin reviewer",
            "unpin",
            "seat join --committee c --senator codex",
            "list --json",
            "init --local --person alice",
            "install --yes",
            "service status",
            "free --yes",
            "receipt 12",
            "secretary-team members",
            "request codex review",
            "watch --global --json",
            "join --senator reviewer",
            "join refund --alias reviewer --session abc",
        ] {
            assert_eq!(rewritten(retired), None, "`{retired}`");
        }
    }

    #[test]
    fn the_new_names_are_left_alone() {
        for new in [
            "status",
            "inbox --follow",
            "session list",
            "senator list",
            "committee where --all",
            "join refund --alias reviewer",
            "committee leave --alias",
            "setup install",
            "desk secretary work list",
            "secretary",
            "secretary --thread 12 -",
            "secretary -- ask",
            "secretary Hello",
            "hook session-start",
            "mcp",
        ] {
            assert_eq!(rewritten(new), None, "`{new}`");
        }
    }
}
