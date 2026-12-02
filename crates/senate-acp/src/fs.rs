//! `fs/read_text_file` and `fs/write_text_file`, confined to the session's
//! workspace unless the policy allows otherwise.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::permission::Policy;
use crate::rpc::RpcError;

#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// `root` is canonicalized when it exists.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The absolute, normalized `path`, if the policy lets the agent use it.
    /// Symbolic links are resolved through the deepest existing ancestor, so
    /// a link inside the workspace cannot lead outside it.
    pub fn resolve(&self, path: &str, policy: &Policy) -> Result<PathBuf, RpcError> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(RpcError::invalid_params("the path must be absolute"));
        }
        let mut normal = PathBuf::new();
        for component in path.components() {
            match component {
                Component::ParentDir => {
                    normal.pop();
                }
                Component::CurDir => {}
                other => normal.push(other),
            }
        }
        if policy.may_leave_workspace() {
            return Ok(normal);
        }
        // Resolve the existing part of the path, keep the rest as given.
        let mut existing = normal.clone();
        let mut rest = Vec::new();
        while !existing.exists() {
            match (existing.file_name(), existing.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name.to_owned());
                    existing = parent.to_path_buf();
                }
                _ => break,
            }
        }
        let mut real = existing.canonicalize().unwrap_or(existing);
        real.extend(rest.iter().rev());
        if real.starts_with(&self.root) {
            Ok(real)
        } else {
            Err(RpcError::new(
                -32002,
                format!(
                    "{} is outside the workspace {}",
                    normal.display(),
                    self.root.display()
                ),
            ))
        }
    }

    pub async fn read(&self, params: &Value, policy: &Policy) -> Result<Value, RpcError> {
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing path"))?;
        let path = self.resolve(path, policy)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .map_err(|error| RpcError::new(-32002, format!("{}: {error}", path.display())))?;
        // `line` is 1-based; `limit` counts lines.
        let line = params.get("line").and_then(Value::as_u64);
        let limit = params.get("limit").and_then(Value::as_u64);
        let content = if line.is_none() && limit.is_none() {
            text
        } else {
            let skip = line.map_or(0, |line| line.saturating_sub(1)) as usize;
            let take = limit.map_or(usize::MAX, |limit| limit as usize);
            text.split_inclusive('\n')
                .skip(skip)
                .take(take)
                .collect::<String>()
        };
        Ok(json!({ "content": content }))
    }

    pub async fn write(&self, params: &Value, policy: &Policy) -> Result<Value, RpcError> {
        if !policy.may_write() {
            return Err(RpcError::new(
                -32003,
                "this session is read-only: the client writes no files",
            ));
        }
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing path"))?;
        let content = params
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing content"))?;
        let path = self.resolve(path, policy)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| RpcError::new(-32002, error.to_string()))?;
        }
        tokio::fs::write(&path, content)
            .await
            .map_err(|error| RpcError::new(-32002, format!("{}: {error}", path.display())))?;
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;

    #[tokio::test]
    async fn reads_slices_and_writes_stay_in_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path());
        let policy = Policy::new(PermissionMode::Ask);
        let file = dir.path().join("sub/a.txt");
        workspace
            .write(
                &json!({"path": file, "content": "one\ntwo\nthree\n"}),
                &policy,
            )
            .await
            .unwrap();
        let slice = workspace
            .read(&json!({"path": file, "line": 2, "limit": 1}), &policy)
            .await
            .unwrap();
        assert_eq!(slice["content"], "two\n");
        let whole = workspace
            .read(&json!({"path": file}), &policy)
            .await
            .unwrap();
        assert_eq!(whole["content"], "one\ntwo\nthree\n");

        let escape = format!("{}/../{}", dir.path().display(), "x.txt");
        assert!(
            workspace
                .write(&json!({"path": escape, "content": ""}), &policy)
                .await
                .is_err()
        );
        let foreign = outside.path().join("y.txt");
        assert!(
            workspace
                .write(&json!({"path": foreign, "content": ""}), &policy)
                .await
                .is_err()
        );
        assert!(
            workspace
                .read(&json!({"path": "relative.txt"}), &policy)
                .await
                .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            let through = dir.path().join("link/z.txt");
            assert!(
                workspace
                    .write(&json!({"path": through, "content": ""}), &policy)
                    .await
                    .is_err()
            );
        }
        let all = Policy::new(PermissionMode::AllowAll);
        workspace
            .write(&json!({"path": foreign, "content": "ok"}), &all)
            .await
            .unwrap();
        let read_only = Policy::new(PermissionMode::ReadOnly);
        let refused = workspace
            .write(&json!({"path": file, "content": "x"}), &read_only)
            .await
            .unwrap_err();
        assert_eq!(refused.code, -32003);
    }
}
