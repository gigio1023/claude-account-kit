//! The record of every Desktop file this tool wrote, refreshed, or removed.
//!
//! Ownership is the reason the ledger exists: this tool may replace or delete
//! a Desktop wrapper only when the file's current SHA-256 equals the latest
//! record for its path. Once Desktop rewrites a file, the hashes differ and
//! the file is Desktop's again. The ledger is append-only JSON lines, so a
//! crash can at most lose the last line, which only shrinks ownership.
//!
//! Every write appends a line, and the background run refreshes activity
//! times every 30 seconds, so the file grows without bound while only the
//! latest line per path matters. A write run therefore compacts it, as
//! Bitcask's merge and `LevelDB`'s manifest rewrite do: once the file holds more
//! than twice as many lines as it has owned paths, the latest record of each
//! owned path is written to a new file in the same directory, in the order
//! they were last appended, and renamed over the ledger. A path whose latest
//! record is `removed` is left out: `owns` treats it exactly as a path with no
//! record, and the whole file is replaced at once, so no reader can see an
//! older record of that path without the removal.
//!
//! The earlier Python tool kept `created-records.jsonl` with the same paths
//! and hashes. When this ledger does not exist yet, those records are imported
//! once as `created`; the Python file itself is never changed.

use super::bounded;
use super::platform;
use super::staging::StagedFile;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::path::Path;

/// A ledger larger than this is refused rather than read without a bound.
///
/// Compaction keeps the file near twice the size of its owned records, about
/// 360 bytes each, so this is reached only by a runaway file. It is far above
/// the 64 MiB that stopped every sync on 2026-12-02, when 184,167 lines held
/// 29,959 paths, so a ledger that grew before compaction existed is still read
/// and compacted. The read is streamed, so memory grows with distinct paths,
/// not with the file.
const MAX_LEDGER_BYTES: u64 = 256 * 1024 * 1024;
/// A line longer than this is skipped unparsed; a record is a few hundred bytes.
const MAX_LINE_BYTES: u64 = 64 * 1024;
/// A ledger smaller than this is never rewritten; the gain would be nil.
const COMPACT_MIN_BYTES: u64 = 1024 * 1024;
/// Compact once the file holds more than this many lines per owned path.
///
/// Rewriting costs one line per owned path and happens only after as many
/// stale lines have accumulated, so its cost per appended line stays constant.
const COMPACT_LINE_RATIO: u64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LedgerAction {
    Created,
    Refreshed,
    Removed,
}

/// One line of `ledger.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct LedgerRecord {
    /// RFC 3339 UTC time of the write.
    pub(super) at: String,
    pub(super) action: LedgerAction,
    /// `<accountUuid>/<orgUuid>/local_<uuid>.json` for the primary root;
    /// additional roots prefix that path with `profiles/<root SHA-256>/`.
    pub(super) relative_path: String,
    pub(super) cli_session_id: String,
    /// SHA-256 of the bytes written, or of the bytes removed.
    pub(super) sha256: String,
}

/// One line of the Python tool's `created-records.jsonl`.
#[derive(Deserialize)]
struct LegacyRecord {
    created_at: String,
    relative_path: String,
    cli_session_id: String,
    sha256: String,
}

/// The latest record per path, which is all ownership needs.
#[derive(Default)]
pub(super) struct Ledger {
    /// Each path's latest record with the position it was applied at.
    latest: HashMap<String, (u64, LedgerRecord)>,
    applied: u64,
    /// Legacy records read but not yet written as this ledger.
    pending_import: Vec<LedgerRecord>,
    /// The ledger file as it was read, if it existed.
    source: Option<Source>,
}

/// What was read from the ledger file, to detect a change before compacting.
struct Source {
    metadata: Metadata,
    /// Non-empty lines read, parsed or not.
    lines: u64,
}

/// The sizes before and after one compaction.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Compaction {
    pub(super) bytes_before: u64,
    pub(super) lines_before: u64,
    pub(super) bytes_after: u64,
    pub(super) lines_after: u64,
}

impl Ledger {
    /// Whether this tool owns the file at `relative_path` with these contents.
    pub(super) fn owns(&self, relative_path: &str, sha256: &str) -> bool {
        matches!(
            self.latest.get(relative_path),
            Some((_, record))
                if record.action != LedgerAction::Removed && record.sha256 == sha256
        )
    }

    /// Apply a record to the in-memory view after it was appended.
    pub(super) fn apply(&mut self, record: &LedgerRecord) {
        self.applied += 1;
        self.latest
            .insert(record.relative_path.clone(), (self.applied, record.clone()));
    }

    /// The records a compacted ledger keeps, in the order they were applied.
    fn owned_records(&self) -> Vec<&LedgerRecord> {
        let mut owned: Vec<&(u64, LedgerRecord)> = self
            .latest
            .values()
            .filter(|(_, record)| record.action != LedgerAction::Removed)
            .collect();
        owned.sort_unstable_by_key(|(position, _)| *position);
        owned.into_iter().map(|(_, record)| record).collect()
    }
}

/// Read the ledger, or the legacy records when the ledger does not exist yet.
///
/// Reading never writes; a legacy import stays pending until
/// [`persist_import`]. A line that does not parse is skipped, which can only
/// make this tool own fewer files.
pub(super) fn load(ledger_path: &Path, legacy_path: &Path) -> Result<Ledger> {
    let mut ledger = Ledger::default();
    if let Some((file, metadata)) = open_optional(ledger_path)? {
        let lines = for_each_line(file, metadata.len(), |line| {
            if let Ok(record) = serde_json::from_slice::<LedgerRecord>(line) {
                ledger.apply(&record);
            }
        })
        .with_context(|| format!("failed to read {}", ledger_path.display()))?;
        ledger.source = Some(Source { metadata, lines });
        return Ok(ledger);
    }
    if let Some((file, metadata)) = open_optional(legacy_path)? {
        for_each_line(file, metadata.len(), |line| {
            if let Ok(legacy) = serde_json::from_slice::<LegacyRecord>(line) {
                let record = LedgerRecord {
                    at: legacy.created_at,
                    action: LedgerAction::Created,
                    relative_path: legacy.relative_path,
                    cli_session_id: legacy.cli_session_id,
                    sha256: legacy.sha256,
                };
                ledger.apply(&record);
                ledger.pending_import.push(record);
            }
        })
        .with_context(|| format!("failed to read {}", legacy_path.display()))?;
    }
    Ok(ledger)
}

/// Rewrite the ledger with only the latest record of each owned path, when
/// stale lines outnumber the owned ones.
///
/// Call it while holding the sync lock, before this run appends anything.
/// The rewrite is staged beside the ledger and renamed over it only if the
/// ledger is still the file that was read, with the same length; otherwise a
/// later run compacts it. A run that ignores a stale lock could still append
/// to the old file between that check and the rename, and lose that line,
/// which only shrinks ownership, as a crash does.
pub(super) fn compact_if_due(
    ledger: &Ledger,
    ledger_path: &Path,
    state_dir: &Path,
) -> Result<Option<Compaction>> {
    let Some(source) = &ledger.source else {
        return Ok(None);
    };
    let owned = ledger.owned_records();
    let bytes_before = source.metadata.len();
    if bytes_before < COMPACT_MIN_BYTES || source.lines <= COMPACT_LINE_RATIO * owned.len() as u64 {
        return Ok(None);
    }
    let mut text = String::new();
    for record in &owned {
        text.push_str(&serde_json::to_string(record)?);
        text.push('\n');
    }
    let staged = StagedFile::write(state_dir, text.as_bytes()).with_context(|| {
        format!(
            "failed to stage the compacted ledger in {}",
            state_dir.display()
        )
    })?;
    let unchanged = fs::symlink_metadata(ledger_path).is_ok_and(|current| {
        current.file_type().is_file()
            && platform::same_file(&source.metadata, &current)
            && current.len() == bytes_before
    });
    if !unchanged {
        return Ok(None);
    }
    staged
        .replace(ledger_path)
        .with_context(|| format!("failed to replace {}", ledger_path.display()))?;
    platform::sync_dir(state_dir).ok();
    Ok(Some(Compaction {
        bytes_before,
        lines_before: source.lines,
        bytes_after: text.len() as u64,
        lines_after: owned.len() as u64,
    }))
}

/// Write pending legacy records as the new ledger, once and in one step.
///
/// The import is linked into place without replacing, so a ledger that
/// appeared in the meantime is never overwritten.
pub(super) fn persist_import(
    ledger: &mut Ledger,
    ledger_path: &Path,
    state_dir: &Path,
) -> Result<()> {
    if ledger.pending_import.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for record in &ledger.pending_import {
        text.push_str(&serde_json::to_string(record)?);
        text.push('\n');
    }
    let staged = StagedFile::write(state_dir, text.as_bytes()).with_context(|| {
        format!(
            "failed to stage the ledger import in {}",
            state_dir.display()
        )
    })?;
    match staged.link_new(ledger_path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            bail!(
                "{} appeared while importing the earlier tool's records; run sync again",
                ledger_path.display()
            )
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to write {}", ledger_path.display()));
        }
    }
    drop(staged);
    platform::sync_dir(state_dir).ok();
    ledger.pending_import.clear();
    Ok(())
}

/// Append one record and flush it, refusing a ledger that is not a regular file.
pub(super) fn append(ledger_path: &Path, record: &LedgerRecord) -> io::Result<()> {
    let before = match fs::symlink_metadata(ledger_path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(bounded::invalid("the ledger is not a regular file"));
        }
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut file = platform::open_private_append(ledger_path)?;
    if let Some(before) = before
        && !platform::same_file(&before, &file.metadata()?)
    {
        return Err(bounded::invalid(
            "the ledger changed while it was being opened",
        ));
    }
    let mut line = serde_json::to_string(record).map_err(io::Error::other)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

fn open_optional(path: &Path) -> Result<Option<(File, Metadata)>> {
    match bounded::open_regular(path, MAX_LEDGER_BYTES) {
        Ok(opened) => Ok(Some(opened)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Pass each line of the first `size` bytes to `each`, and count non-empty lines.
///
/// Bytes appended after the file was opened are not read. A line longer than
/// [`MAX_LINE_BYTES`] is counted but skipped, so no line is held in full.
fn for_each_line(file: File, size: u64, mut each: impl FnMut(&[u8])) -> io::Result<u64> {
    let mut reader = BufReader::new(file.take(size));
    let mut line = Vec::new();
    let mut lines = 0;
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(lines);
        }
        let complete = line.last() == Some(&b'\n') || (read as u64) <= MAX_LINE_BYTES;
        if !complete {
            reader.skip_until(b'\n')?;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        lines += 1;
        if complete {
            each(&line);
        }
    }
}
