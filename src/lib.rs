//! Offline, binary-safe comparison of two Redis RDB snapshots.
//! See the CLI and README for supported types and exit codes.
#![forbid(unsafe_code)]

mod compare;
mod rdb;
mod sort;

use std::fmt;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tempfile::NamedTempFile;

pub use compare::{Finding, Summary};
pub use rdb::Inventory;
pub use sort::SortStats;

/// Limits are in bytes. The sort budget is a chunk target, not a process RSS cap.
pub struct Options {
    pub memory: usize,
    pub max_blob: usize,
    pub temp_dir: Option<PathBuf>,
    pub show_keys: bool,
    pub limit: usize,
    pub allow_unchecked: bool,
    pub events: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memory: 32 << 20,
            max_blob: 512 << 20,
            temp_dir: None,
            show_keys: false,
            limit: 30,
            allow_unchecked: false,
            events: None,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Operation<'a> {
    /// Check field and member expiration features against an optional target (major, minor).
    Scan { target: Option<(u16, u16)> },
    /// Compare stored data. The optional cutoff only explains missing source records.
    Diff {
        after: &'a Path,
        as_of_ms: Option<u64>,
        tolerance_ms: u64,
    },
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub format_version: u8,
    pub operation: &'static str,
    pub status: &'static str,
    pub exit_code: u8,
    pub source: Inventory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<Inventory>,
    pub target_redis: Option<String>,
    pub as_of_ms: Option<u64>,
    pub tolerance_ms: u64,
    pub summary: Summary,
    pub sort: SortStats,
    pub incomplete_reasons: Vec<String>,
}

#[derive(Debug)]
pub struct Unsupported(pub String);
impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unsupported {}

/// Decode, check integrity, sort, and compare. No output file is published on a
/// decoding or duplicate-identity error. Callers must inspect report.exit_code.
pub fn verify(before: &Path, op: Operation<'_>, opts: &Options) -> Result<Report> {
    ensure!(
        opts.memory > 0 && opts.max_blob > 0,
        "limits must be positive"
    );
    let mut stage = if let Some(dest) = opts.events.as_deref() {
        ensure!(
            !dest.try_exists()?,
            "refusing to overwrite an existing events file"
        );
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Some(NamedTempFile::new_in(dir).context("creating events file")?)
    } else {
        None
    };
    let mut sorter = sort::Sorter::new(opts.memory, opts.temp_dir.clone());
    let source = rdb::decode(before, 0, opts.max_blob, &mut sorter).context("source")?;
    let (operation, destination, target_redis, as_of_ms, tolerance_ms) = match op {
        Operation::Scan { target } => (
            "scan",
            None,
            target.map(|(a, b)| format!("{a}.{b}")),
            None,
            0,
        ),
        Operation::Diff {
            after,
            as_of_ms,
            tolerance_ms,
        } => {
            let dest = rdb::decode(after, 1, opts.max_blob, &mut sorter).context("destination")?;
            ("diff", Some(dest), None, as_of_ms, tolerance_ms)
        }
    };
    let mut incomplete_reasons = vec![];
    for (side, snapshot) in [
        ("source", Some(&source)),
        ("destination", destination.as_ref()),
    ] {
        if let Some(s) = snapshot {
            if s.checksum == "disabled" && !opts.allow_unchecked {
                incomplete_reasons.push(format!(
                    "{side}: checksum disabled (use --allow-unchecked to accept)"
                ));
            }
            for (name, n) in &s.unsupported {
                incomplete_reasons.push(format!("{side}: {n} unverified {name} record(s)"));
            }
        }
    }
    let (summary, sort) = {
        let mut events = stage.as_mut().map(BufWriter::new);
        let mut emit = |finding: &Finding| -> Result<()> {
            if let Some(out) = events.as_mut() {
                serde_json::to_writer(&mut *out, finding)?;
                out.write_all(b"\n")?;
            }
            Ok(())
        };
        let result = compare::compare(sorter, op, opts, &mut emit)?;
        if let Some(out) = events.as_mut() {
            out.flush()?;
        }
        result
    };
    if let (Some(stage), Some(path)) = (stage, opts.events.as_ref()) {
        stage.as_file().sync_all()?;
        stage
            .persist_noclobber(path)
            .context("saving new events file")?;
    }
    let (status, exit_code) = match (op, incomplete_reasons.is_empty(), summary.changes) {
        (_, false, _) => ("incomplete", 3),
        (Operation::Diff { .. }, true, 0) => ("match", 0),
        (Operation::Diff { .. }, true, _) => ("different", 1),
        (Operation::Scan { .. }, true, 0) => ("ok", 0),
        (Operation::Scan { .. }, true, _) => ("risk", 1),
    };
    Ok(Report {
        format_version: 1,
        operation,
        status,
        exit_code,
        source,
        destination,
        target_redis,
        as_of_ms,
        tolerance_ms,
        summary,
        sort,
        incomplete_reasons,
    })
}
