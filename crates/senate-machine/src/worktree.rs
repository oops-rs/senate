//! Git worktrees owned by a hosted launch. Only daemon-created registrations
//! carry an ownership token. A path reused by another checkout is never removed.
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, ensure};
use senate_core::{CommitteeId, Locale};
use serde::{Deserialize, Serialize};

use crate::safe_path::Directory;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorktree {
    pub path: PathBuf,
    pub source: PathBuf,
    pub branch: String,
    /// A fully qualified ref, or the original commit for a detached base.
    pub base: String,
    pub(crate) common: PathBuf,
    admin: PathBuf,
    token: String,
}

pub(crate) struct Removed {
    pub warnings: Vec<String>,
}

const OWNER: &str = "senate-worktree-owner";

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args(["--no-optional-locks", "--no-pager", "-c"])
        .arg(format!("core.hooksPath={null}"))
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "credential.helper=",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "diff.external=",
            "-c",
            "core.pager=cat",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "core.ignoreStat=false",
            "-c",
            "branch.autoSetupMerge=false",
        ]);
    cmd
}

fn checked(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "Git: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

fn read(dir: &Path, args: &[&str]) -> Result<String> {
    checked(command(dir).args(args).output()?)
}

fn canonical(path: &Path) -> Result<PathBuf> {
    Ok(crate::host::codex_backend::strip_verbatim_path(
        &path.canonicalize()?,
    ))
}

pub(crate) fn common_dir(dir: &Path) -> Result<PathBuf> {
    ensure!(dir.is_absolute(), "{}", dir.display());
    Directory::open(dir)?;
    match crate::git_read::read(dir) {
        crate::git_read::Answer::Repository(repo) => {
            return Ok(crate::host::codex_backend::strip_verbatim_path(
                &repo.common_dir,
            ));
        }
        crate::git_read::Answer::NotARepository => anyhow::bail!("{}", dir.display()),
        crate::git_read::Answer::Uncertain => {}
    }
    canonical(&PathBuf::from(read(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?))
}

/// Fail closed for a repository using external content conversion. Disabling
/// a required LFS filter would silently check out pointer files instead.
fn local_git(dir: &Path, locale: Locale) -> Result<Command> {
    let external = command(dir)
        .args([
            "config",
            "--no-includes",
            "--name-only",
            "--get-regexp",
            r"^(filter\..*\.(process|clean|smudge|required)|include(if\..*)?\.path)$",
        ])
        .output()?;
    ensure!(
        external.status.code() == Some(1),
        "{}",
        locale.pick(
            "此仓库使用外部 Git 过滤器或配置引用，或无法读取配置。",
            "This repository uses external Git filters or config includes, or its configuration could not be read."
        )
    );
    Ok(command(dir))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.contains("..")
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn repository_path(dir: &Path, flag: &str) -> Result<PathBuf> {
    canonical(&PathBuf::from(read(
        dir,
        &["rev-parse", "--path-format=absolute", flag],
    )?))
}

fn read_admin_link(admin: &Path) -> Result<PathBuf> {
    let bytes = Directory::open(admin)?.read("gitdir", 32768)?;
    Ok(PathBuf::from(
        String::from_utf8(bytes)?.trim_end_matches(['\r', '\n']),
    ))
}

fn registered(source: &Path, path: &Path) -> Result<bool> {
    let list = read(source, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(list
        .split('\0')
        .filter_map(|s| s.strip_prefix("worktree "))
        .any(|s| canonical(Path::new(s)).ok().as_deref() == Some(path)))
}

pub(crate) struct Prepared {
    pub path: PathBuf,
    pub trusted_common: Option<PathBuf>,
    pub worktree: Option<ManagedWorktree>,
}

/// Why a spawn's repository may be trusted: the person asked for it, or
/// the spawner already works in `inherited`, a trusted common directory.
pub(crate) struct PrepareTrust {
    pub person: bool,
    pub inherited: Option<PathBuf>,
}

pub(crate) fn prepare(
    directory: crate::ipc::SpawnDirectory,
    config: crate::config::WorktreesConfig,
    default_root: PathBuf,
    committee: &CommitteeId,
    convention: Option<&senate_core::BranchNaming>,
    trust: PrepareTrust,
    locale: Locale,
) -> Result<Prepared> {
    use crate::ipc::SpawnDirectory;
    let PrepareTrust { person, inherited } = trust;
    let source = match &directory {
        SpawnDirectory::Existing(dir) => dir,
        SpawnDirectory::Worktree { repo, .. } => repo,
    };
    let common = common_dir(source).ok();
    let trusted_common = common.filter(|dir| {
        person
            || inherited.as_ref() == Some(dir)
            || config
                .trusted_repos
                .iter()
                .any(|repo| common_dir(repo).ok().as_ref() == Some(dir))
    });
    let (path, worktree) = match directory {
        SpawnDirectory::Existing(path) => (path, None),
        SpawnDirectory::Worktree {
            repo,
            name,
            base,
            branch,
        } => {
            let trusted = trusted_common.as_deref().context(locale.pick(
                "需要已验证的 Git 仓库。请在 [worktrees] trusted_repos 中配置仓库绝对路径。",
                "A verified Git repository is required. List the repository's absolute path in [worktrees] trusted_repos."))?;
            if let Some(inferred) = convention
                .zip(branch.as_deref())
                .and_then(|(rule, name)| crate::session::committee_from_branch(name, rule))
            {
                ensure!(&inferred == committee, "{}", locale.pick(
                    format!("分支名称绑定到 {inferred}，请选择绑定到 {committee} 的名称。"),
                    format!("This branch name binds to {inferred}. Choose one compatible with {committee}.")));
            }
            let tree = ManagedWorktree::create(
                &repo,
                trusted,
                &config.root.unwrap_or(default_root),
                WorktreeRequest {
                    name: &name,
                    base: base.as_deref(),
                    branch: branch.as_deref(),
                },
                committee,
                locale,
            )?;
            (tree.path.clone(), Some(tree))
        }
    };
    Ok(Prepared {
        path,
        trusted_common,
        worktree,
    })
}

/// The worktree a spawn asks for: its name, and optionally the base it
/// starts from and the branch it checks out.
pub(crate) struct WorktreeRequest<'a> {
    pub name: &'a str,
    pub base: Option<&'a str>,
    pub branch: Option<&'a str>,
}

impl ManagedWorktree {
    pub(crate) fn create(
        repo: &Path,
        trusted: &Path,
        root: &Path,
        request: WorktreeRequest<'_>,
        committee: &CommitteeId,
        locale: Locale,
    ) -> Result<Self> {
        let WorktreeRequest { name, base, branch } = request;
        ensure!(valid_name(name), "{}", locale.pick("工作树名称只能使用 ASCII 字母、数字、点、短横线和下划线，且不可含 ..。","Use a worktree name with ASCII letters, digits, dots, hyphens or underscores and no .."));
        let common = common_dir(repo)?;
        ensure!(
            common == trusted,
            "{}",
            locale.pick("仓库位置已更改。", "Repository identity changed.")
        );
        let source = repository_path(repo, "--show-toplevel")?;
        ensure!(
            registered(&common, &source)?,
            "{}",
            locale.pick(
                "源目录不是已登记的 Git 工作树。",
                "The source directory is not a registered Git worktree."
            )
        );
        let repo = &source;
        ensure!(
            common_dir(repo)? == common,
            "{}",
            locale.pick(
                "仓库登记不匹配。",
                "Repository registration does not match."
            )
        );
        let branch = branch
            .map(str::to_owned)
            .unwrap_or_else(|| format!("feat/{name}"));
        let full = format!("refs/heads/{branch}");
        ensure!(
            !branch.starts_with('-')
                && read(repo, &["check-ref-format", "--branch", &branch])? == branch,
            "{}",
            locale.pick("无效的分支名称。", "Invalid branch name.")
        );
        let base = base.unwrap_or("HEAD");
        ensure!(
            !base.is_empty() && !base.starts_with('-') && !base.chars().any(char::is_control),
            "{}",
            locale.pick("无效的基准引用。", "Invalid base ref.")
        );
        let commit = read(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )?;
        let symbolic = read(
            repo,
            &[
                "rev-parse",
                "--symbolic-full-name",
                "--verify",
                "--end-of-options",
                base,
            ],
        )?;
        let base = if symbolic.starts_with("refs/") {
            symbolic
        } else {
            commit.clone()
        };
        let label = common
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .context(locale.pick("源仓库没有名称。", "The source repository has no name."))?;
        ensure!(
            root.is_absolute()
                && !root
                    .components()
                    .any(|c| c == std::path::Component::ParentDir),
            "{}",
            locale.pick(
                "工作树根目录必须是无 .. 的绝对路径。",
                "The worktree root must be absolute and contain no .. components."
            )
        );
        // Resolve the existing prefix before creating directories. A configured
        // symlink into the source must not leave even an empty folder there.
        let ancestor = root
            .ancestors()
            .find(|p| p.exists())
            .context(locale.pick("找不到工作树根目录。", "Cannot resolve the worktree root."))?;
        let root = canonical(ancestor)?.join(root.strip_prefix(ancestor)?);
        ensure!(
            !root.join(label).join(name).starts_with(&source)
                && !root.join(label).join(name).starts_with(&common),
            "{}",
            locale.pick(
                "工作树根目录位于源项目内。",
                "The worktree root lies inside the source checkout."
            )
        );
        std::fs::create_dir_all(&root)?;
        Directory::open(&root)?.child(label, true)?;
        let path = root.join(label).join(name);
        std::fs::create_dir(&path).with_context(|| {
            locale.pick(
                format!("无法保留工作树目录 {}（请使用新名称）。", path.display()),
                format!(
                    "Cannot reserve worktree directory {}. Choose an unused name.",
                    path.display()
                ),
            )
        })?;
        let mut created = false;
        let mut attached = false;
        let result = (|| {
            // A separate branch creation gives rollback proof of ownership.
            // Git's -b path can leave the new branch behind on checkout failure.
            checked(
                local_git(repo, locale)?
                    .args(["branch", "--no-track", "--", &branch, &commit])
                    .output()?,
            )
            .with_context(|| {
                locale.pick(
                    format!("无法新建分支 {branch}，请选择未使用的 --branch。"),
                    format!("Cannot create branch {branch}. Choose an unused --branch."),
                )
            })?;
            created = true;
            checked(
                local_git(repo, locale)?
                    .args(["worktree", "add", "--"])
                    .arg(&path)
                    .arg(&branch)
                    .output()?,
            )?;
            attached = true;
            let admin = repository_path(&path, "--absolute-git-dir")?;
            ensure!(
                admin.parent() == Some(common.join("worktrees").as_path()),
                "{}",
                locale.pick(
                    "工作树登记路径异常。",
                    "Unexpected worktree registration path."
                )
            );
            let managed = Self {
                path: path.clone(),
                source: source.clone(),
                common,
                admin,
                branch: branch.clone(),
                base,
                token: uuid::Uuid::new_v4().to_string(),
            };
            let tree = Directory::open(&path)?;
            let binding = tree.child(".senate", true)?;
            match binding.read(".gitignore", 65536) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    binding.replace(".gitignore", b"*\n", 2)?
                }
                Err(error) => return Err(error.into()),
            }
            match binding.read("committee", 4096) {
                Ok(existing) => ensure!(
                    crate::session::committee_from_file(std::str::from_utf8(&existing)?).as_ref()
                        == Some(committee),
                    "{}",
                    locale.pick(
                        "基准版本已绑定其他委员会。",
                        "The base already binds a different committee."
                    )
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    binding.replace("committee", format!("{committee}\n").as_bytes(), 4096)?;
                }
                Err(error) => return Err(error.into()),
            }
            // An existing ignore policy can expose the newly written binding.
            // Roll back before launch instead of leaving a dirty checkout.
            ensure!(
                checked(
                    local_git(&path, locale)?
                        .args([
                            "status",
                            "--porcelain=v1",
                            "--untracked-files=all",
                            "--ignore-submodules=all",
                            "--",
                            ".senate"
                        ])
                        .output()?
                )?
                .is_empty(),
                "{}",
                locale.pick(
                    "仓库的忽略规则没有覆盖会话绑定文件。",
                    "The repository's ignore rules expose the session binding files."
                )
            );
            Directory::open(&managed.admin)?.replace(OWNER, managed.token.as_bytes(), 64)?;
            managed.verify(locale)?;
            Ok(managed)
        })();
        if let Err(error) = result {
            if attached {
                checked(
                    local_git(repo, locale)?
                        .args(["worktree", "remove", "--force", "--"])
                        .arg(&path)
                        .output()?,
                )
                .with_context(|| error.to_string())?;
            } else if path.is_dir() {
                std::fs::remove_dir(&path).with_context(|| error.to_string())?;
            }
            if created {
                read(repo, &["update-ref", "-d", &full, &commit])
                    .with_context(|| error.to_string())?;
            }
            return Err(error);
        }
        result
    }

    /// This is still the worktree Senate made, on the branch it made for it:
    /// what removing the two needs.
    pub(crate) fn verify(&self, locale: Locale) -> Result<()> {
        self.verify_place(locale)?;
        ensure!(
            read(&self.path, &["symbolic-ref", "HEAD"])
                .is_ok_and(|head| head == format!("refs/heads/{}", self.branch)),
            "{}",
            locale.pick(
                format!("工作树已不在分支 {} 上，已保留。", self.branch),
                format!(
                    "The worktree is no longer on branch {}. Preserved.",
                    self.branch
                ),
            )
        );
        Ok(())
    }

    /// This is still the worktree Senate made, whatever it has checked out:
    /// what running a session in it needs. An agent may switch branches there.
    pub(crate) fn verify_place(&self, locale: Locale) -> Result<()> {
        let verify = || -> Result<bool> {
            Ok(canonical(&self.path)? == self.path
                && common_dir(&self.path)? == self.common
                && common_dir(&self.source)? == self.common
                && repository_path(&self.path, "--absolute-git-dir")? == self.admin
                && Directory::open(&self.admin)?.read(OWNER, 65)? == self.token.as_bytes()
                && canonical(&self.admin.join(read_admin_link(&self.admin)?))?
                    == self.path.join(".git")
                && registered(&self.common, &self.path)?)
        };
        ensure!(
            verify().unwrap_or(false),
            "{}",
            locale.pick(
                "工作树登记或路径已更改，已保留。",
                "Worktree registration or path changed. Preserved."
            )
        );
        Ok(())
    }

    pub(crate) fn removable(&self, force: bool, locale: Locale) -> Result<String> {
        self.verify(locale)?;
        let tip = read(&self.path, &["rev-parse", "--verify", "HEAD"])?;
        if !force {
            let index = read(&self.path, &["ls-files", "--stage", "-z"])?;
            for entry in index.split('\0').filter(|e| e.starts_with("160000 ")) {
                if let Some((_, name)) = entry.split_once('\t') {
                    ensure!(
                        !self.path.join(name).join(".git").exists(),
                        "{}",
                        locale.pick(
                            "工作树包含已初始化的子模块。",
                            "Worktree contains an initialized submodule."
                        )
                    );
                }
            }
            let status = checked(
                local_git(&self.path, locale)?
                    .args([
                        "status",
                        "--porcelain=v1",
                        "--untracked-files=all",
                        "--ignore-submodules=all",
                    ])
                    .output()?,
            )?;
            ensure!(
                status.is_empty(),
                "{}",
                locale.pick(
                    "工作树有未提交或未跟踪的文件。",
                    "Worktree has uncommitted or untracked files."
                )
            );
            let merged = command(&self.source)
                .args(["merge-base", "--is-ancestor", &tip, &self.base])
                .output()?;
            ensure!(
                merged.status.success(),
                "{}",
                locale.pick(
                    format!("分支尚未合并到 {}，或基准不可用。", self.base),
                    format!(
                        "Branch has unmerged commits or base {} is unavailable.",
                        self.base
                    )
                )
            );
        }
        Ok(tip)
    }

    pub(crate) fn remove(&self, force: bool, locale: Locale) -> Result<Removed> {
        let tip = self.removable(force, locale)?;
        let mut git = local_git(&self.source, locale)?;
        git.args(["worktree", "remove"]);
        if force {
            git.arg("--force");
        }
        checked(git.arg("--").arg(&self.path).output()?)?;

        // Removal committed. Even if a later Git operation fails, callers must
        // retire ownership of this path before another checkout can reuse it.
        let full = format!("refs/heads/{}", self.branch);
        let cleanup_branch = || -> Result<()> {
            let branches = read(&self.common, &["worktree", "list", "--porcelain", "-z"])?;
            ensure!(
                !branches
                    .split('\0')
                    .any(|line| line.strip_prefix("branch ") == Some(&full)),
                "{}",
                locale.pick(
                    "分支在另一个工作树中使用。",
                    "Branch is in use by another worktree."
                )
            );
            read(
                &self.source,
                &["update-ref", "--no-deref", "-d", &full, &tip],
            )?;
            Ok(())
        };
        let mut warnings = Vec::new();
        if let Err(error) = cleanup_branch() {
            warnings.push(locale.pick(
                format!("已保留分支 {}：{error:#}", self.branch),
                format!("Preserved branch {}: {error:#}", self.branch),
            ));
        }
        if let Err(error) = read(&self.source, &["worktree", "prune"]) {
            warnings.push(locale.pick(
                format!("清理 Git 工作树登记失败：{error:#}"),
                format!("Could not prune Git worktree registrations: {error:#}"),
            ));
        }
        Ok(Removed { warnings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_repository_directory() {
        for name in [
            "", ".", "..", "a..b", "../x", "a/b", "a\\b", "a\0b", "a\nb", "-b", "C:x",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        assert!(valid_name("review-1.2"));
    }

    #[test]
    fn only_a_person_or_a_matching_trusted_repository_can_start_a_managed_launch() -> Result<()> {
        use crate::ipc::SpawnDirectory;
        let temp = tempfile::tempdir()?;
        let home = canonical(temp.path())?;
        let root = home.join("configured-root");
        let repo = home.join("source");
        std::fs::create_dir(&repo)?;
        read(&repo, &["init", "-b", "main"])?;
        read(
            &repo,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=t@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        )?;
        let committee = CommitteeId::new("design")?;
        let config = crate::config::WorktreesConfig {
            root: Some(root.clone()),
            trusted_repos: vec![],
        };
        let launch = |directory, person, inherited| {
            prepare(
                directory,
                config.clone(),
                home.join("default"),
                &committee,
                None,
                PrepareTrust { person, inherited },
                Locale::En,
            )
        };
        let member = || SpawnDirectory::Worktree {
            repo: repo.clone(),
            name: "worker".into(),
            branch: Some("work/worker".into()),
            base: Some("main".into()),
        };
        let ordinary = launch(SpawnDirectory::Existing(repo.clone()), false, None)?;
        assert!(ordinary.trusted_common.is_none());
        assert!(launch(member(), false, ordinary.trusted_common).is_err());
        assert!(!root.exists());
        let chair = launch(SpawnDirectory::Existing(repo.clone()), true, None)?;
        let worker = launch(member(), false, chair.trusted_common.clone())?;
        assert_eq!(worker.trusted_common, chair.trusted_common);
        assert_eq!(worker.path, root.join("source/worker"));
        let tree = worker.worktree.context("missing worktree")?;
        assert_eq!(tree.branch, "work/worker");
        tree.remove(false, Locale::En)?;
        Ok(())
    }

    #[test]
    fn cleanup_requires_both_a_clean_checkout_and_a_merged_tip() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let repo = canonical(fixture.path())?.join("source");
        std::fs::create_dir(&repo)?;
        let git = |at: &Path, args: &[&str]| -> Result<String> {
            checked(
                command(at)
                    .args([
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=test@example.com",
                    ])
                    .args(args)
                    .output()?,
            )
        };
        git(&repo, &["init", "-b", "main"])?;
        git(&repo, &["commit", "--allow-empty", "-m", "base"])?;
        let common = common_dir(&repo)?;
        let root = repo.parent().expect("temporary directory").join("isolated");
        let committee = CommitteeId::new("design")?;
        let create = |name: &str| {
            ManagedWorktree::create(
                &repo,
                &common,
                &root,
                WorktreeRequest {
                    name,
                    base: None,
                    branch: None,
                },
                &committee,
                Locale::En,
            )
        };
        let tree = create("review")?;
        assert_eq!(tree.base, "refs/heads/main");
        assert!(tree.removable(false, Locale::En).is_ok());
        // An agent may switch branches: the session still runs there, but
        // Senate no longer removes the worktree and its branch, forced or not.
        for switch in [
            vec!["switch", "-c", "exp/other"],
            vec!["switch", "--detach"],
        ] {
            git(&tree.path, &switch)?;
            tree.verify_place(Locale::En)?;
            let error = tree.removable(true, Locale::En).unwrap_err().to_string();
            assert!(error.contains("no longer on branch feat/review"), "{error}");
        }
        git(&tree.path, &["switch", "feat/review"])?;
        std::fs::write(tree.path.join("draft"), "unfinished")?;
        assert!(tree.remove(false, Locale::En).is_err());
        assert_eq!(
            std::fs::read_to_string(tree.path.join("draft"))?,
            "unfinished"
        );
        git(&tree.path, &["add", "draft"])?;
        git(&tree.path, &["commit", "-m", "work"])?;
        assert!(tree.remove(false, Locale::En).is_err());
        assert!(tree.removable(true, Locale::En).is_ok());
        git(&repo, &["merge", "--ff-only", "feat/review"])?;
        tree.remove(false, Locale::En)?;
        assert!(!tree.path.exists());
        assert!(git(&repo, &["rev-parse", "--verify", "refs/heads/feat/review"]).is_err());

        let replacement = create("review")?;
        assert!(tree.remove(true, Locale::En).is_err());
        assert!(replacement.removable(false, Locale::En).is_ok());
        replacement.remove(false, Locale::En)?;
        Ok(())
    }

    #[test]
    fn binding_failure_rolls_back_but_a_preexisting_branch_is_preserved() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let parent = canonical(fixture.path())?;
        let repo = parent.join("source");
        std::fs::create_dir(&repo)?;
        read(&repo, &["init", "-b", "main"])?;
        std::fs::write(repo.join(".senate"), "tracked user file")?;
        read(&repo, &["add", ".senate"])?;
        read(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-m",
                "tracked marker",
            ],
        )?;
        let common = common_dir(&repo)?;
        let root = parent.join("copies");
        let committee = CommitteeId::new("review")?;
        let create = || {
            ManagedWorktree::create(
                &repo,
                &common,
                &root,
                WorktreeRequest {
                    name: "one",
                    base: None,
                    branch: Some("test-branch"),
                },
                &committee,
                Locale::En,
            )
        };
        assert!(create().is_err());
        assert!(!root.join("source/one").exists());
        assert!(read(&repo, &["rev-parse", "--verify", "refs/heads/test-branch"]).is_err());
        read(&repo, &["branch", "test-branch"])?;
        assert!(create().is_err());
        assert_eq!(
            read(&repo, &["rev-parse", "test-branch"])?,
            read(&repo, &["rev-parse", "HEAD"])?
        );
        assert_eq!(
            std::fs::read_to_string(repo.join(".senate"))?,
            "tracked user file"
        );
        Ok(())
    }
}
