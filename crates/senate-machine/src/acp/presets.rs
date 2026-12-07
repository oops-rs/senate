//! Well-known ACP agents, by name, and which of them are on PATH.

use std::path::{Path, PathBuf};

/// `(name, command line)`, in the order auto-detection tries them.
pub const PRESETS: &[(&str, &[&str])] = &[
    ("agy", &["agy", "acp"]),
    ("opencode", &["opencode", "acp"]),
    ("gemini", &["gemini", "--experimental-acp"]),
    ("goose", &["goose", "acp"]),
    ("pi", &["pi-acp"]),
];

/// The command line of the preset `name`.
pub fn command(name: &str) -> Option<Vec<String>> {
    PRESETS
        .iter()
        .find(|(preset, _)| *preset == name)
        .map(|(_, command)| command.iter().map(|part| (*part).to_owned()).collect())
}

/// `program` as PATH finds it.
pub fn which(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return path.is_file().then(|| path.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
pub(crate) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    ["", "exe", "cmd", "bat"].iter().any(|ext| {
        let candidate = if ext.is_empty() {
            path.to_path_buf()
        } else {
            path.with_extension(ext)
        };
        candidate.is_file()
    })
}

/// Each preset and where PATH has its program.
pub fn detect() -> Vec<(&'static str, Vec<String>, Option<PathBuf>)> {
    PRESETS
        .iter()
        .map(|(name, command)| {
            (
                *name,
                command.iter().map(|part| (*part).to_owned()).collect(),
                which(command[0]),
            )
        })
        .collect()
}

/// The command line to run: `command` as given, else the preset `agent`,
/// else the first preset installed.
pub fn resolve(command: &[String], agent: Option<&str>) -> Result<Vec<String>, String> {
    if !command.is_empty() {
        return Ok(command.to_vec());
    }
    if let Some(agent) = agent {
        return self::command(agent).ok_or_else(|| {
            format!(
                "unknown ACP agent {agent:?}; known: {} (or give its command after --)",
                names()
            )
        });
    }
    detect()
        .into_iter()
        .find_map(|(_, command, found)| found.map(|_| command))
        .ok_or_else(|| {
            format!(
                "no known ACP agent is on PATH ({}); give its command after --",
                names()
            )
        })
}

fn names() -> String {
    PRESETS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_command_wins_then_the_named_preset() {
        assert_eq!(
            resolve(&["x".into(), "acp".into()], Some("agy")).unwrap(),
            ["x", "acp"]
        );
        assert_eq!(
            resolve(&[], Some("gemini")).unwrap(),
            ["gemini", "--experimental-acp"]
        );
        assert_eq!(resolve(&[], Some("pi")).unwrap(), ["pi-acp"]);
        assert!(
            resolve(&[], Some("nope"))
                .unwrap_err()
                .contains("agy, opencode")
        );
    }
}
