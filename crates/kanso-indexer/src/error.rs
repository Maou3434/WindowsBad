//! Structured error types for `kanso-indexer`.
//!
//! Distinguishes recoverable operational errors (retry/reconcile/rescan) from fatal structural
//! or capacity errors without exposing sensitive full paths in default diagnostics.

use thiserror::Error;

/// Errors returned when reconstructing an entry's full path from the parent tree.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PathResolveError {
    #[error("entry slot {slot} is out of bounds (index length {len})")]
    SlotOutOfBounds { slot: u32, len: usize },
    #[error("entry slot {slot} references invalid parent slot {parent} (index length {len})")]
    InvalidParentReference { slot: u32, parent: u32, len: usize },
    #[error("parent cycle detected while resolving path for slot {slot}")]
    ParentCycleDetected { slot: u32 },
}

/// Errors returned when persisting or hydrating a `file_index.bin` snapshot.
#[derive(Debug, Error)]
pub enum PersistenceError {
    #[error("snapshot I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid snapshot data: {0}")]
    InvalidData(String),
    #[error("snapshot integrity checksum mismatch")]
    ChecksumMismatch,
    #[error("unsupported snapshot format version {0}")]
    UnsupportedVersion(u32),
    #[error("snapshot {field} count {count} exceeds safety limit {limit}")]
    AllocationLimitExceeded {
        field: &'static str,
        count: u64,
        limit: u64,
    },
    #[error("snapshot structural invariant violation: {0}")]
    InvariantViolation(String),
    #[error("atomic snapshot replacement failed (previous snapshot preserved): {message}")]
    AtomicReplaceFailed { message: String },
}

impl PersistenceError {
    /// Converts this persistence error into a `std::io::Error` preserving `InvalidData` vs I/O kind.
    #[must_use]
    pub fn into_io_error(self) -> std::io::Error {
        match self {
            Self::Io(e) => e,
            other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
        }
    }
}

/// Errors returned by [`crate::pool::SearchPool`] when a worker panics or state is poisoned.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PoolError {
    #[error("search pool worker panicked ({count} worker(s) failed)")]
    WorkerPanicked { count: usize },
    #[error("search pool synchronization state is poisoned")]
    Poisoned,
}

/// Top-level structured error type for `kanso-indexer`.
#[derive(Debug, Error)]
pub enum IndexerError {
    #[error("index capacity exceeded for {field}: {value} > {max}")]
    CapacityExceeded {
        field: &'static str,
        value: usize,
        max: usize,
    },
    #[error("invalid parent slot {parent} for entry slot {slot}")]
    InvalidParent { slot: u32, parent: u32 },
    #[error("volume index {volume_idx} out of range (indexed volumes: {count})")]
    InvalidVolumeIndex { volume_idx: usize, count: usize },
    #[error("incremental USN sync disabled for volume {drive}:\\ ({reason})")]
    IncrementalSyncDisabled { drive: char, reason: String },
    #[error(
        "USN journal ID changed (expected {expected:#x}, live {actual:#x}); full rescan required"
    )]
    JournalIdMismatch { expected: u64, actual: u64 },
    #[error(
        "USN journal wrapped past checkpoint (checkpoint {checkpoint_usn} < first_usn {first_usn}); full rescan required"
    )]
    JournalWrapped { checkpoint_usn: i64, first_usn: i64 },
    #[error(transparent)]
    PathResolve(#[from] PathResolveError),
    #[error(transparent)]
    Mft(#[from] kanso_win32::MftError),
    #[error(transparent)]
    UsnPoll(#[from] kanso_win32::UsnPollError),
    #[error(transparent)]
    Crawl(#[from] kanso_win32::CrawlError),
    #[error(transparent)]
    Watcher(#[from] kanso_win32::WatcherError),
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
    #[error(transparent)]
    Pool(#[from] PoolError),
}

impl IndexerError {
    /// Returns `true` when callers can recover by triggering a full volume/directory rescan.
    #[must_use]
    pub fn requires_rescan(&self) -> bool {
        match self {
            Self::IncrementalSyncDisabled { .. }
            | Self::JournalIdMismatch { .. }
            | Self::JournalWrapped { .. } => true,
            Self::UsnPoll(e) => e.requires_full_rescan(),
            _ => false,
        }
    }
}
