#![forbid(unsafe_code)]
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rdb_verify::{Inventory, Operation, Options, Report, Unsupported, verify};

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Exit codes: 0 clean, 1 difference or target risk, 2 invalid input or I/O, 3 incomplete verification."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Emit a single structured report instead of text
    #[arg(long, global = true)]
    json: bool,
    /// Reveal key and member names (UTF-8 or hex). Payload values stay hidden
    #[arg(long, global = true)]
    show_keys: bool,
    /// Maximum examples in the summary. Does not limit checks or the events file
    #[arg(long, global = true, default_value_t = 30)]
    limit: usize,
    /// Write every finding to a new JSON Lines file
    #[arg(long, global = true, value_name = "FILE")]
    events: Option<PathBuf>,
    /// Sort chunk budget in MiB, excluding individual blobs and merge buffers
    #[arg(long, global=true, default_value_t=32, value_parser=clap::value_parser!(u32).range(1..=4096))]
    memory_mib: u32,
    /// Maximum encoded or decoded size of one RDB string in MiB
    #[arg(long, global=true, default_value_t=512, value_parser=clap::value_parser!(u32).range(1..=1024))]
    max_blob_mib: u32,
    /// Parent directory for private, temporary sort runs
    #[arg(long, global = true)]
    temp_dir: Option<PathBuf>,
    /// Accept a disabled (all zero) checksum. A mismatched checksum always fails
    #[arg(long, global = true)]
    allow_unchecked: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect a snapshot and locate expiring hash fields and set members
    Scan {
        file: PathBuf,
        /// Flag logical expiration features missing from this Redis version
        #[arg(long, value_name="MAJOR.MINOR", value_parser=parse_target)]
        target_redis: Option<(u16, u16)>,
    },
    /// Compare source and destination snapshots independently of physical encoding
    Diff {
        before: PathBuf,
        after: PathBuf,
        /// Explain source-only records with deadlines at or before this Unix millisecond
        #[arg(long)]
        as_of_ms: Option<u64>,
        /// Accept drift between two existing deadlines up to this many milliseconds
        #[arg(long, default_value_t = 0)]
        tolerance_ms: u64,
    },
}

fn parse_target(s: &str) -> Result<(u16, u16), String> {
    let err = || "expected a Redis version like 7.2".to_owned();
    let (a, b) = s.split_once('.').ok_or_else(err)?;
    if !a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()) {
        return Err(err());
    }
    let major = a.parse::<u16>().map_err(|_| err())?;
    if major == 0 {
        return Err(err());
    }
    Ok((major, b.parse().map_err(|_| err())?))
}

fn snapshot(w: &mut impl Write, name: &str, i: &Inventory) -> Result<()> {
    writeln!(
        w,
        "{name}  RDB v{}  CRC64 {}  keys={}  expiring={}  databases={}",
        i.rdb_version,
        i.checksum,
        i.keys,
        i.expiring_keys,
        i.by_db.len()
    )?;
    if i.function_libraries > 0 {
        writeln!(w, "  function libraries={}", i.function_libraries)?;
    }
    let kinds = i
        .by_type
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>();
    if !kinds.is_empty() {
        writeln!(w, "  {}", kinds.join("  "))?;
    }
    writeln!(
        w,
        "  expiring fields={}/{}  affected hashes={}  expiring members={}  affected sets={}",
        i.expiring_fields,
        i.hash_fields,
        i.hashes_with_expiring_fields,
        i.expiring_members,
        i.sets_with_expiring_members
    )?;
    Ok(())
}

fn text_report(w: &mut impl Write, r: &Report) -> Result<()> {
    writeln!(
        w,
        "{}  changes={}  notices={}",
        r.status.to_uppercase(),
        r.summary.changes,
        r.summary.notices
    )?;
    snapshot(w, "Source", &r.source)?;
    if let Some(d) = &r.destination {
        snapshot(w, "Destination", d)?;
    }
    if let Some(v) = &r.target_redis {
        writeln!(w, "Target Redis {v} (expiration features only)")?;
    }
    if let Some(t) = r.as_of_ms {
        writeln!(w, "Source-only expiry cutoff {t} ms")?;
    }
    if r.tolerance_ms > 0 {
        writeln!(
            w,
            "tolerated shifts={} (within {} ms)",
            r.summary.tolerated_deadlines, r.tolerance_ms
        )?;
    }
    for line in &r.incomplete_reasons {
        writeln!(w, "UNVERIFIED  {line}")?;
    }
    for (kind, count) in &r.summary.counts {
        writeln!(w, "{count:>8}  {kind}")?;
    }
    for f in &r.summary.examples {
        write!(
            w,
            "  {}  db={} {} key={:?}",
            f.code,
            f.db.map_or_else(|| "global".to_string(), |n| n.to_string()),
            f.kind.name(),
            f.key
        )?;
        if let Some(p) = &f.part {
            write!(w, " part={p:?}")?;
        }
        if let Some(kind) = f.new_kind {
            write!(w, " new_type={}", kind.name())?;
        }
        if let Some(t) = f.before_ms {
            write!(w, " before_ms={t}")?;
        }
        if let Some(t) = f.after_ms {
            write!(w, " after_ms={t}")?;
        }
        if let Some(delta) = f.delta_ms {
            write!(w, " delta_ms={delta:+}")?;
        }
        writeln!(w)?;
    }
    if r.summary.omitted > 0 {
        writeln!(
            w,
            "additional findings={} (use --events for all)",
            r.summary.omitted
        )?;
    }
    if r.sort.initial_runs > 0 {
        writeln!(
            w,
            "Scratch  {} initial runs, {} intermediate runs, {} bytes written",
            r.sort.initial_runs, r.sort.intermediate_runs, r.sort.bytes_written
        )?;
    }
    Ok(())
}

fn execute(cli: Cli) -> Result<u8> {
    let opts = Options {
        memory: usize::try_from(u64::from(cli.memory_mib) << 20)?,
        max_blob: (cli.max_blob_mib as usize) << 20,
        temp_dir: cli.temp_dir,
        show_keys: cli.show_keys,
        limit: cli.limit,
        allow_unchecked: cli.allow_unchecked,
        events: cli.events,
    };
    let (source, op) = match &cli.command {
        Command::Scan { file, target_redis } => (
            file,
            Operation::Scan {
                target: *target_redis,
            },
        ),
        Command::Diff {
            before,
            after,
            as_of_ms,
            tolerance_ms,
        } => (
            before,
            Operation::Diff {
                after,
                as_of_ms: *as_of_ms,
                tolerance_ms: *tolerance_ms,
            },
        ),
    };
    let mut output = io::BufWriter::new(io::stdout().lock());
    let code = match verify(source, op, &opts) {
        Ok(report) => {
            if cli.json {
                serde_json::to_writer(&mut output, &report)?;
                writeln!(output)?;
            } else {
                text_report(&mut output, &report)?;
            }
            report.exit_code
        }
        Err(e) => {
            let (code, status) = if e.is::<Unsupported>() {
                (3, "incomplete")
            } else {
                (2, "error")
            };
            if cli.json {
                writeln!(
                    output,
                    "{}",
                    serde_json::json!({"format_version":1,"exit_code":code,"status":status,"error":format!("{e:#}")})
                )?;
            } else {
                eprintln!("rdb-verify: {status}: {e:#}");
            }
            code
        }
    };
    output.flush()?;
    Ok(code)
}

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("rdb-verify: {e:#}");
            ExitCode::from(2)
        }
    }
}
