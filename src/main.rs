#![forbid(unsafe_code)]
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rdb_verify::{Inventory, Operation, Options, Report, Unsupported, aof, live, verify};

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Exit codes: 0 clean, 1 difference or target risk, 2 invalid input or I/O, 3 incomplete verification, 130 interrupted."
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
    /// Maximum cumulative MiB written to sort runs per attempt (0 disables spilling)
    #[arg(long, global = true)]
    max_scratch_mib: Option<u32>,
    /// Maximum encoded or decoded size of one RDB string in MiB
    #[arg(long, global=true, default_value_t=512, value_parser=clap::value_parser!(u32).range(1..=1024))]
    max_blob_mib: u32,
    /// Parent directory for private, temporary sort runs
    #[arg(long, global = true)]
    temp_dir: Option<PathBuf>,
    /// Accept a disabled (all zero) checksum. A mismatched checksum always fails
    #[arg(long, global = true)]
    allow_unchecked: bool,
    /// Require semantic support, or explicitly compare serialized module data
    #[arg(long, global = true, value_enum, default_value = "strict")]
    modules: ModuleMode,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ModuleMode {
    Strict,
    Serialized,
}

#[derive(Subcommand)]
enum Command {
    /// Verify a single AOF or a multipart .manifest without replaying commands
    Aof {
        input: PathBuf,
        /// Compare ordered command histories and any RDB bases
        #[arg(long, value_name = "OTHER")]
        compare: Option<PathBuf>,
    },
    /// Compare Redis 7+ keyspaces using read-only, stability-checked captures
    Live(Box<LiveArgs>),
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

#[derive(clap::Args)]
struct LiveArgs {
    /// rediss://host:port, unix:///absolute/path or redis://loopback:port
    source: String,
    /// A different Redis process. Do not embed credentials in URLs
    destination: String,
    /// Restrict the keyspace to one database. Default is every active DB
    #[arg(long)]
    db: Option<u32>,
    /// Require primary to replica lineage and equal offsets at both boundaries
    #[arg(long)]
    require_replica: bool,
    /// ACL user. Requires --source-password-env
    #[arg(long)]
    source_user: Option<String>,
    /// ACL user. Requires --destination-password-env
    #[arg(long)]
    destination_user: Option<String>,
    /// Name of the source password environment variable
    #[arg(long)]
    source_password_env: Option<String>,
    /// Name of the destination password environment variable
    #[arg(long)]
    destination_password_env: Option<String>,
    /// Custom trusted PEM roots in place of the bundled roots
    #[arg(long)]
    ca_cert: Option<PathBuf>,
    /// PEM certificate chain for mutual TLS
    #[arg(long, requires = "client_key")]
    client_cert: Option<PathBuf>,
    /// PEM private key for mutual TLS
    #[arg(long, requires = "client_cert")]
    client_key: Option<PathBuf>,
    /// SCAN count hint (1 to 10000)
    #[arg(long, default_value_t = 128)]
    scan_count: u32,
    /// Read transactions per pipeline (1 to 64)
    #[arg(long, default_value_t = 4)]
    pipeline: usize,
    /// Delay between SCAN pages
    #[arg(long, default_value_t = 0)]
    pause_ms: u64,
    /// Per-operation connection and I/O timeout
    #[arg(long, default_value_t = 5000)]
    timeout_ms: u64,
    /// Total capture time budget across retries, excluding local comparison
    #[arg(long, default_value_t = 300)]
    max_seconds: u64,
    /// Maximum captures when drift is detected (1 to 100)
    #[arg(long, default_value_t = 2)]
    attempts: u32,
    /// Delay before a new capture
    #[arg(long, default_value_t = 250)]
    retry_ms: u64,
    /// Maximum tolerated drift between two present deadlines
    #[arg(long, default_value_t = 0)]
    tolerance_ms: u64,
}

impl From<LiveArgs> for live::Config {
    fn from(a: LiveArgs) -> Self {
        Self {
            source: live::Endpoint {
                url: a.source,
                user: a.source_user,
                password_env: a.source_password_env,
            },
            destination: live::Endpoint {
                url: a.destination,
                user: a.destination_user,
                password_env: a.destination_password_env,
            },
            db: a.db,
            require_replica: a.require_replica,
            scan_count: a.scan_count,
            pipeline: a.pipeline,
            pause_ms: a.pause_ms,
            timeout_ms: a.timeout_ms,
            max_seconds: a.max_seconds,
            attempts: a.attempts,
            retry_ms: a.retry_ms,
            tolerance_ms: a.tolerance_ms,
            ca_cert: a.ca_cert,
            client_cert: a.client_cert,
            client_key: a.client_key,
        }
    }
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
    if i.redis_json_documents > 0 {
        writeln!(
            w,
            "  normalized RedisJSON documents={}",
            i.redis_json_documents
        )?;
    }
    if !i.module_types.is_empty() || i.metadata_classes > 0 {
        writeln!(
            w,
            "  module mode={}  auxiliary records={}  metadata classes={}",
            i.module_comparison, i.module_aux_records, i.metadata_classes
        )?;
    }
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
    if let Some(live) = &r.live {
        writeln!(
            w,
            "Checked observation windows  attempts={}  require_replica={}  offsets={}/{}",
            live.attempts,
            live.replica_alignment_required,
            live.source_offset,
            live.destination_offset
        )?;
        writeln!(
            w,
            "  scope={}  db={}",
            live.scope,
            live.selected_db
                .map_or_else(|| "all active".into(), |db| db.to_string())
        )?;
    }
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
    rdb_verify::install_signal_handler()?;
    let opts = Options {
        max_scratch: cli.max_scratch_mib.map(|n| u64::from(n) << 20),
        memory: usize::try_from(u64::from(cli.memory_mib) << 20)?,
        max_blob: (cli.max_blob_mib as usize) << 20,
        temp_dir: cli.temp_dir,
        show_keys: cli.show_keys,
        limit: cli.limit,
        allow_unchecked: cli.allow_unchecked,
        serialized_modules: matches!(cli.modules, ModuleMode::Serialized),
        events: cli.events,
    };
    enum Outcome {
        Report(Report),
        Log(aof::Audit),
    }
    let outcome = match cli.command {
        Command::Scan { file, target_redis } => verify(
            &file,
            Operation::Scan {
                target: target_redis,
            },
            &opts,
        )
        .map(Outcome::Report),
        Command::Diff {
            before,
            after,
            as_of_ms,
            tolerance_ms,
        } => verify(
            &before,
            Operation::Diff {
                after: &after,
                as_of_ms,
                tolerance_ms,
            },
            &opts,
        )
        .map(Outcome::Report),
        Command::Live(args) => live::verify(&(*args).into(), &opts).map(Outcome::Report),
        Command::Aof { input, compare } => {
            aof::audit(&input, compare.as_deref(), &opts).map(Outcome::Log)
        }
    };
    let mut output = io::BufWriter::new(io::stdout().lock());
    if rdb_verify::interrupted() {
        if cli.json {
            writeln!(
                output,
                "{}",
                serde_json::json!({"format_version":1,"exit_code":130,"status":"interrupted"})
            )?;
            output.flush()?;
        } else {
            eprintln!("rdb-verify: interrupted");
        }
        return Ok(130);
    }
    let code = match outcome {
        Ok(Outcome::Log(log)) => {
            if cli.json {
                serde_json::to_writer(&mut output, &log)?;
                writeln!(output)?;
            } else {
                writeln!(
                    output,
                    "{}  AOF structure and command history only",
                    log.status.to_uppercase()
                )?;
                for (label, s) in [
                    ("Source", Some(&log.source)),
                    ("Destination", log.destination.as_ref()),
                ] {
                    if let Some(s) = s {
                        writeln!(
                            output,
                            "{label}  files={}  bytes={}  commands={}  transactions={}  restores={}  RDB base={}",
                            s.files, s.bytes, s.commands, s.transactions, s.restores, s.has_rdb
                        )?;
                    }
                }
                if let Some(base) = &log.base {
                    writeln!(output, "RDB base analysis")?;
                    text_report(&mut output, base)?;
                }
            }
            log.exit_code
        }
        Ok(Outcome::Report(report)) => {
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
