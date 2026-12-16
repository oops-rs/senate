//! Four-layer session identity binding and authorized transcript source resolution.
//!
//! Explicitly separates:
//! 1. Logical Session ID (`Session::session_id`): Senate's durable session key.
//! 2. Native Session ID: Harness-native conversation identifier (`Codex` thread ID,
//!    `Claude` session UUID, `Agy` lowercase root UUID, or `Acp` `agent_session`).
//! 3. Runtime Incarnation (`Session::incarnation`): Execution generation fence.
//! 4. Transcript Source Identity (`TranscriptSourceIdentity`): Physical observation
//!    source continuity (runtime, path, device/inode/size/mtime stamps, and
//!    fingerprint mode), distinct from `native_session_id`.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use agentamer::transcript::Source;
use serde::{Deserialize, Serialize};

use super::observation::ContextUnavailableReason;
use crate::fsmode::MetadataExt;
use crate::paths::Paths;
use crate::session::{self, Runtime, Session};

/// Explicit binding between Senate's logical session, its harness-native
/// conversation identity, and its current execution incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdentityBinding {
    /// Senate's durable session identity (`Session::session_id`).
    pub logical_session_id: String,
    /// Harness-native conversation identity when known and validated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Runtime family backing this session.
    pub runtime: Runtime,
    /// Execution incarnation generation (`Session::incarnation`).
    pub incarnation: u64,
}

/// Platform-normalized regular-file stamp for cheap change detection and source
/// continuity tracking without opening or reading transcript contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileObservationStamp {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_nanos: Option<u32>,
}

impl FileObservationStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        let (modified_secs, modified_nanos) = match meta.modified() {
            Ok(time) => match time.duration_since(UNIX_EPOCH) {
                Ok(dur) => (i64::try_from(dur.as_secs()).ok(), Some(dur.subsec_nanos())),
                Err(err) => {
                    let dur = err.duration();
                    (
                        i64::try_from(dur.as_secs()).ok().map(|s| -s),
                        Some(dur.subsec_nanos()),
                    )
                }
            },
            Err(_) => (None, None),
        };
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified_secs,
            modified_nanos,
        }
    }

    /// Verify `path` is a regular file without following symlinks or blocking on
    /// FIFOs/devices, returning its observation stamp.
    pub fn read_regular_no_follow(path: &Path) -> io::Result<Self> {
        let link_meta = fs::symlink_metadata(path)?;
        if !link_meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transcript source is not a regular file",
            ));
        }
        let file = crate::fsmode::no_follow(OpenOptions::new().read(true)).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.dev() != link_meta.dev() || meta.ino() != link_meta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transcript source changed during regular-file verification",
            ));
        }
        Ok(Self::from_metadata(&meta))
    }
}

/// Layer 4 identity: physical observation source continuity, kept strictly
/// distinct from `native_session_id` (an unchanged native ID can experience
/// file rotation, truncation, or SQLite tail replacement).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSourceIdentity {
    pub runtime: Runtime,
    pub path: PathBuf,
    pub main_stamp: FileObservationStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_stamp: Option<FileObservationStamp>,
    pub fingerprints_enabled: bool,
}

impl TranscriptSourceIdentity {
    /// Exact version equality: when true, an idle poll need not touch disk.
    pub fn same_version(&self, other: &Self) -> bool {
        self == other
    }

    /// Whether both stamps refer to the same physical file inode and
    /// fingerprint configuration (allowing append growth).
    pub fn same_file_inode(&self, other: &Self) -> bool {
        self.runtime == other.runtime
            && self.path == other.path
            && self.main_stamp.device == other.main_stamp.device
            && self.main_stamp.inode == other.main_stamp.inode
            && self.fingerprints_enabled == other.fingerprints_enabled
    }

    /// Cheap metadata-only check (no file open) for idle scheduling.
    pub fn peek(path: PathBuf, runtime: Runtime, fingerprints_enabled: bool) -> io::Result<Self> {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transcript source is not a regular file",
            ));
        }
        let main_stamp = FileObservationStamp::from_metadata(&meta);
        let wal_stamp = if runtime == Runtime::Agy {
            read_optional_sidecar(&path, "-wal")?
        } else {
            None
        };
        Ok(Self {
            runtime,
            path,
            main_stamp,
            wal_stamp,
            fingerprints_enabled,
        })
    }
}

/// Verified, authorized [`agentamer::transcript::Source`] bound to Senate's
/// 4-layer session identity.
#[derive(Clone)]
pub struct AuthorizedTranscriptSource {
    pub identity: SessionIdentityBinding,
    pub source_identity: TranscriptSourceIdentity,
    pub(crate) source: Source,
}

/// Outcome of resolving observation sources for a trusted [`Session`].
#[derive(Clone)]
pub enum ResolvedSessionSource {
    /// Native transcript source authorized and verified on disk.
    Transcript(Box<AuthorizedTranscriptSource>),
    /// Pure ACP session without a native `agentamer::transcript` file; relies on
    /// live ACP occupancy records if present.
    AcpOnly(SessionIdentityBinding),
}

impl ResolvedSessionSource {
    pub fn identity(&self) -> &SessionIdentityBinding {
        match self {
            Self::Transcript(auth) => &auth.identity,
            Self::AcpOnly(id) => id,
        }
    }
}

fn valid_native_token_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn read_optional_sidecar(base: &Path, suffix: &str) -> io::Result<Option<FileObservationStamp>> {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    let sidecar = PathBuf::from(os);
    match fs::symlink_metadata(&sidecar) {
        Ok(meta) if meta.is_file() => Ok(Some(FileObservationStamp::from_metadata(&meta))),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SQLite sidecar is not a regular file",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Resolve the 4-layer identity binding from Senate's own trusted [`Session`]
/// record and local ACP state under `home`.
pub fn resolve_identity(home: &Path, session: &Session) -> SessionIdentityBinding {
    let native_session_id = match session.runtime {
        Runtime::Codex | Runtime::Claude => session
            .runtime
            .native_id(&session.session_id)
            .filter(|id| valid_native_token_id(id))
            .map(str::to_owned),
        Runtime::Agy => session
            .runtime
            .native_id(&session.session_id)
            .filter(|id| {
                session::agy_session_key(id).as_deref() == Some(session.session_id.as_str())
            })
            .map(|id| id.to_ascii_lowercase()),
        Runtime::Acp => {
            let paths = Paths::new(home);
            crate::acp::state::load(&paths, &session.session_id)
                .and_then(|record| record.agent_session)
                .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
        }
    };
    SessionIdentityBinding {
        logical_session_id: session.session_id.clone(),
        native_session_id,
        runtime: session.runtime,
        incarnation: session.incarnation,
    }
}

fn resolve_agy_path(home: &Path, session: &Session, native_id: &str) -> Option<PathBuf> {
    let filename = format!("{native_id}.db");
    if let Some(hint) = session.transcript_path.as_deref().map(Path::new)
        && hint.is_absolute()
        && hint
            .file_name()
            .is_some_and(|name| name == filename.as_str())
    {
        return Some(hint.to_owned());
    }
    let fixture_profile = home.join("fixture-agy-profile");
    if fixture_profile.is_dir()
        && let Some(path) =
            agentamer::harness::agy::conversation_db_path(&fixture_profile, native_id)
        && path.exists()
    {
        return Some(path);
    }
    crate::timeline::path(session)
}

/// Authorize and resolve a transcript source strictly from a trusted [`Session`]
/// record. Never accepts a caller-supplied filesystem path.
pub fn resolve_authorized_source(
    home: &Path,
    session: &Session,
    fingerprint_key: Option<[u8; 32]>,
) -> Result<ResolvedSessionSource, ContextUnavailableReason> {
    let identity = resolve_identity(home, session);
    if session.runtime == Runtime::Acp {
        return Ok(ResolvedSessionSource::AcpOnly(identity));
    }

    let Some(native_id) = identity.native_session_id.clone() else {
        return Err(ContextUnavailableReason::MissingIdentity);
    };

    let path = match session.runtime {
        Runtime::Codex => {
            let raw = session
                .transcript_path
                .as_deref()
                .ok_or(ContextUnavailableReason::NoTranscriptSource)?;
            let path = PathBuf::from(raw);
            if !path.is_absolute() || path.extension().is_none_or(|ext| ext != "jsonl") {
                return Err(ContextUnavailableReason::NoTranscriptSource);
            }
            path
        }
        Runtime::Claude => {
            let raw = session
                .transcript_path
                .as_deref()
                .ok_or(ContextUnavailableReason::NoTranscriptSource)?;
            let path = PathBuf::from(raw);
            if !path.is_absolute() || path.extension().is_none_or(|ext| ext != "jsonl") {
                return Err(ContextUnavailableReason::NoTranscriptSource);
            }
            // Prevent forked-transcript confusion: Claude primary transcripts
            // are named `<session-uuid>.jsonl`.
            if path.file_stem().and_then(|s| s.to_str()) != Some(native_id.as_str()) {
                return Err(ContextUnavailableReason::SessionMismatch);
            }
            path
        }
        Runtime::Agy => {
            // If an explicit hint was stored on the session that fails the
            // `{native_id}.db` naming rule, reject rather than falling back to
            // a global profile directory.
            if let Some(raw) = session.transcript_path.as_deref() {
                let path = Path::new(raw);
                let expected_name = format!("{native_id}.db");
                if !path.is_absolute() {
                    return Err(ContextUnavailableReason::NoTranscriptSource);
                }
                if path.file_name().and_then(|s| s.to_str()) != Some(expected_name.as_str()) {
                    return Err(ContextUnavailableReason::SessionMismatch);
                }
            }
            resolve_agy_path(home, session, &native_id)
                .ok_or(ContextUnavailableReason::NoTranscriptSource)?
        }
        Runtime::Acp => return Ok(ResolvedSessionSource::AcpOnly(identity)),
    };

    let main_stamp = FileObservationStamp::read_regular_no_follow(&path)
        .map_err(|_| ContextUnavailableReason::SourceUnavailable)?;
    let wal_stamp = if session.runtime == Runtime::Agy {
        for suffix in ["-shm", "-journal"] {
            let _ = read_optional_sidecar(&path, suffix)
                .map_err(|_| ContextUnavailableReason::SourceUnavailable)?;
        }
        read_optional_sidecar(&path, "-wal")
            .map_err(|_| ContextUnavailableReason::SourceUnavailable)?
    } else {
        None
    };

    let mut source = match session.runtime {
        Runtime::Codex => Source::codex(&path).expect_session(&native_id),
        Runtime::Claude => Source::claude(&path).expect_session(&native_id),
        Runtime::Agy => Source::agy_database(&path).expect_session(&native_id),
        Runtime::Acp => return Ok(ResolvedSessionSource::AcpOnly(identity)),
    };
    if let Some(key) = fingerprint_key {
        source = source.fingerprints(key);
    }

    let source_identity = TranscriptSourceIdentity {
        runtime: session.runtime,
        path,
        main_stamp,
        wal_stamp,
        fingerprints_enabled: fingerprint_key.is_some(),
    };

    Ok(ResolvedSessionSource::Transcript(Box::new(
        AuthorizedTranscriptSource {
            identity,
            source_identity,
            source,
        },
    )))
}
