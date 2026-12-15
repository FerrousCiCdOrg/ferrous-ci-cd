//! Local run commands (spec 08, "Client contract"; #102): `run`, `runs
//! list|show|events|logs|cancel` and `pipeline validate --format json`.
//!
//! These commands are adapters over [`LocalApplication`]: they never load the
//! server configuration and implement no execution, status or policy rule of
//! their own. Machine-readable formats keep stdout clean — exactly one
//! document (`json`), or one event per line followed by the result
//! (`jsonl`) — and put progress, logs and diagnostics on stderr.
//!
//! Exit codes follow spec 08 ("CLI exit codes"); see [`exit`].

use crate::application::dto::run::{
    CancelDocument, DefinitionSummary, ErrorCode, EventPageDocument, LocalError, LogSliceDocument,
    RunListDocument, ValidationDocument, CANCEL_SCHEMA, VALIDATION_SCHEMA,
};
use crate::application::local::{
    read_definition, AttemptRun, CancelLevel, CancellationToken, DefinitionIdentity, Diagnostic,
    LocalApplication, LogRange, LogSliceRequest, OutputStream, Run, RunEventRecord, RunEventType,
    RunOptions, RunState, Severity, StepRunStatus, MAX_LOG_SLICE_BYTES,
};
use crate::application::use_cases::run_state::RunQueries;
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use std::fmt::Write as _;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often followers poll the run state for new events or log bytes.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(100);

/// CLI exit codes (spec 08, "CLI exit codes").
pub mod exit {
    /// `run`: the run succeeded; other commands: the request succeeded.
    pub const SUCCESS: u8 = 0;
    /// `run`: the run finished `failed`.
    pub const RUN_FAILED: u8 = 1;
    /// Usage error (`invalid_argument`).
    pub const USAGE: u8 = 2;
    /// Invalid or missing definition.
    pub const DEFINITION: u8 = 3;
    /// Refused by policy.
    pub const POLICY: u8 = 4;
    /// Run not found or ambiguous.
    pub const NOT_FOUND: u8 = 5;
    /// Conflict (`workspace_busy`).
    pub const CONFLICT: u8 = 6;
    /// Ferrous error (`state_io`, `internal`, `unsupported_platform`, run
    /// status `error` or `interrupted`).
    pub const FERROUS: u8 = 7;
    /// The run finished `cancelled`.
    pub const CANCELLED: u8 = 130;
}

/// The exit code of a failed request.
pub fn error_exit_code(code: ErrorCode) -> u8 {
    match code {
        ErrorCode::InvalidArgument => exit::USAGE,
        ErrorCode::InvalidDefinition | ErrorCode::DefinitionNotFound => exit::DEFINITION,
        ErrorCode::UntrustedDefinition | ErrorCode::UnauthorizedSideEffect => exit::POLICY,
        ErrorCode::RunNotFound | ErrorCode::AmbiguousRunId => exit::NOT_FOUND,
        ErrorCode::WorkspaceBusy => exit::CONFLICT,
        ErrorCode::UnsupportedPlatform | ErrorCode::StateIo | ErrorCode::Internal => exit::FERROUS,
    }
}

/// The exit code of `run` for a run that finished with `status`.
pub fn run_exit_code(status: RunState) -> u8 {
    match status {
        RunState::Succeeded => exit::SUCCESS,
        RunState::Failed => exit::RUN_FAILED,
        RunState::Cancelled => exit::CANCELLED,
        RunState::Error | RunState::Interrupted | RunState::Queued | RunState::Running => {
            exit::FERROUS
        }
    }
}

/// Output of commands that print one document.
#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// Human-readable text.
    #[default]
    Human,
    /// One JSON document on stdout.
    Json,
}

/// Output of commands that can stream events.
#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamFormat {
    /// Human-readable progress on stderr, summary on stdout.
    #[default]
    Human,
    /// One JSON document on stdout.
    Json,
    /// One `ferrous.run-event/v1` per line, then the JSON document.
    Jsonl,
}

/// `--format` and its `--json` shorthand.
#[derive(Args, Debug, Clone, Copy)]
pub struct FormatArgs {
    /// Output format
    #[arg(long, value_enum, default_value_t = Format::Human)]
    format: Format,
    /// Shorthand for `--format json`
    #[arg(long, conflicts_with = "format")]
    json: bool,
}

impl FormatArgs {
    fn get(self) -> Format {
        if self.json {
            Format::Json
        } else {
            self.format
        }
    }
}

/// `--format` with `jsonl`, and the `--json` shorthand.
#[derive(Args, Debug, Clone, Copy)]
pub struct StreamFormatArgs {
    /// Output format
    #[arg(long, value_enum, default_value_t = StreamFormat::Human)]
    format: StreamFormat,
    /// Shorthand for `--format json`
    #[arg(long, conflicts_with = "format")]
    json: bool,
}

impl StreamFormatArgs {
    fn get(self) -> StreamFormat {
        if self.json {
            StreamFormat::Json
        } else {
            self.format
        }
    }
}

/// `ferrous-ci-cd run`.
#[derive(Args, Debug)]
pub struct RunArgs {
    /// Pipeline definition file (.yaml, .yml, .toml or .json) inside the
    /// workspace. Default: the one of .ferrous/pipeline.{yaml,yml,toml,json}
    /// that exists.
    pub file: Option<PathBuf>,

    /// Run only this job and its predecessors (repeatable); the run is then
    /// partial
    #[arg(long = "job", value_name = "NAME")]
    pub jobs: Vec<String>,

    /// Run at most N jobs at once (default: available parallelism)
    #[arg(long, value_name = "N")]
    pub max_parallel: Option<NonZeroUsize>,

    /// Run jobs that declare a container `image` on the host instead of
    /// refusing them (recorded in the result's parity block)
    #[arg(long)]
    pub ignore_image: bool,

    #[command(flatten)]
    pub format: StreamFormatArgs,
}

/// `ferrous-ci-cd runs ...`.
#[derive(Subcommand, Debug)]
pub enum RunsCommand {
    /// List the runs of this workspace, newest first
    List {
        #[command(flatten)]
        format: FormatArgs,
    },

    /// Show a run's result (`ferrous.run-result/v1` with --format json)
    Show {
        /// Run ID, unique prefix (8+ characters) or `latest`
        #[arg(default_value = "latest")]
        run: String,
        #[command(flatten)]
        format: FormatArgs,
    },

    /// Print a run's events after a cursor
    Events {
        /// Run ID, unique prefix (8+ characters) or `latest`
        #[arg(default_value = "latest")]
        run: String,
        /// Print events with `seq` greater than this cursor
        #[arg(long, default_value_t = 0, value_name = "SEQ")]
        after: u64,
        /// At most this many events (1-1000; without --follow)
        #[arg(long, value_name = "N", conflicts_with = "follow")]
        limit: Option<usize>,
        /// Keep printing new events until the run ends
        #[arg(long)]
        follow: bool,
        #[command(flatten)]
        format: StreamFormatArgs,
    },

    /// Print a slice of one step's log
    Logs {
        /// Run ID, unique prefix (8+ characters) or `latest`
        run: String,
        /// Job name
        job: String,
        /// Attempt (default: the job's last)
        #[arg(long, value_name = "N")]
        attempt: Option<u32>,
        /// Step index (default: the step that did not succeed, else the last
        /// one that ran)
        #[arg(long, value_name = "N")]
        step: Option<usize>,
        /// Stream
        #[arg(long, value_enum, default_value_t = Stream::Stdout)]
        stream: Stream,
        /// Only the last N lines (at most 1000)
        #[arg(long, value_name = "N", conflicts_with_all = ["offset", "limit", "follow"])]
        tail: Option<usize>,
        /// First byte of the stream to read
        #[arg(long, default_value_t = 0, value_name = "BYTES")]
        offset: u64,
        /// At most this many bytes (1 to 1 MiB)
        #[arg(long, value_name = "BYTES", value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Keep reading until the step has finished (waits for the job to
        /// start if it has not yet)
        #[arg(long)]
        follow: bool,
        #[command(flatten)]
        format: FormatArgs,
    },

    /// Request the cancellation of a run (idempotent)
    Cancel {
        /// Run ID, unique prefix (8+ characters) or `latest`
        #[arg(default_value = "latest")]
        run: String,
        #[command(flatten)]
        format: FormatArgs,
    },
}

/// A step output stream.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    /// Standard output
    Stdout,
    /// Standard error
    Stderr,
}

impl From<Stream> for OutputStream {
    fn from(stream: Stream) -> Self {
        match stream {
            Stream::Stdout => Self::Stdout,
            Stream::Stderr => Self::Stderr,
        }
    }
}

// ---------------------------------------------------------------------------
// Output helpers

/// Write to stdout; a closed pipe (`| head`) is not an error.
fn out_bytes(bytes: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("error: cannot write to stdout: {error}");
        }
    }
}

fn out(text: &str) {
    out_bytes(text.as_bytes());
}

/// One JSON document (or JSON Lines record) on stdout.
fn out_json(value: &impl Serialize) {
    match serde_json::to_string(value) {
        Ok(json) => out(&format!("{json}\n")),
        Err(error) => eprintln!("error: cannot serialize the document: {error}"),
    }
}

/// Report `error` and return its exit code: the error document on stdout in
/// machine-readable formats, a message on stderr always.
fn fail(error: &LocalError, json: bool) -> u8 {
    eprintln!("error[{}]: {}", error.code, error.message);
    for diagnostic in &error.diagnostics {
        eprintln!("  {}", diagnostic_line(diagnostic));
    }
    if let Some(run_id) = error.run_id {
        eprintln!("  run: {run_id}");
    }
    if json {
        out_json(&error.document());
    }
    error_exit_code(error.code)
}

fn diagnostic_line(diagnostic: &Diagnostic) -> String {
    let severity = match diagnostic.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let at = diagnostic
        .path
        .as_deref()
        .map_or_else(String::new, |p| format!(" at {p}"));
    format!(
        "{severity}[{}]{at}: {}",
        diagnostic.kind, diagnostic.message
    )
}

fn duration(ms: Option<u64>) -> String {
    match ms {
        None => "-".to_string(),
        Some(ms) if ms < 1000 => format!("{ms}ms"),
        #[allow(clippy::cast_precision_loss)] // display only
        Some(ms) => format!("{:.1}s", ms as f64 / 1000.0),
    }
}

fn current_dir() -> Result<PathBuf, LocalError> {
    std::env::current_dir().map_err(|e| {
        LocalError::new(
            ErrorCode::StateIo,
            format!("cannot read the current directory: {e}"),
        )
    })
}

async fn open_workspace() -> Result<(LocalApplication, PathBuf), LocalError> {
    let cwd = current_dir()?;
    Ok((LocalApplication::open(&cwd).await?, cwd))
}

// ---------------------------------------------------------------------------
// Human rendering

/// One progress line for an event, or `None` for events not worth a line.
fn event_line(event: &RunEventRecord) -> Option<String> {
    let data = &event.data;
    let text = |key: &str| data[key].as_str().unwrap_or("?").to_string();
    let job = text("job");
    Some(match event.kind {
        RunEventType::RunQueued => format!("queued {}", text("definition")),
        RunEventType::RunStarted => "started".to_string(),
        RunEventType::RunCancelRequested => "cancel requested".to_string(),
        RunEventType::RunFinished => format!("finished: {}", text("status")),
        RunEventType::RunInterrupted => "interrupted (owner gone)".to_string(),
        RunEventType::JobStarted => format!("{job}: started"),
        RunEventType::JobFinished => format!(
            "{job}: {}{} {}",
            text("status"),
            if data["flaky"].as_bool() == Some(true) {
                " (flaky)"
            } else {
                ""
            },
            duration(data["duration_ms"].as_u64())
        ),
        RunEventType::JobSkipped => format!("{job}: skipped ({})", text("skip_reason")),
        RunEventType::JobBlocked => format!("{job}: blocked ({})", text("block_reason")),
        RunEventType::AttemptStarted => {
            let attempt = data["attempt"].as_u64().unwrap_or(1);
            if attempt <= 1 {
                return None;
            }
            format!("{job}: retry, attempt {attempt}")
        }
        RunEventType::StepStarted => format!("{job}: $ {}", text("command")),
        RunEventType::StepFinished => {
            let status = text("status");
            if status == "succeeded" || status == "not_run" {
                return None;
            }
            let exit = data["exit_code"]
                .as_i64()
                .map(|c| format!(" (exit {c})"))
                .or_else(|| data["signal"].as_i64().map(|s| format!(" (signal {s})")))
                .unwrap_or_default();
            format!("{job}: step {} {status}{exit}", data["step"])
        }
        RunEventType::Diagnostic => format!(
            "warning[{}]: {}",
            data["kind"].as_str().unwrap_or("?"),
            data["message"].as_str().unwrap_or("")
        ),
    })
}

/// The human summary of a run.
fn summary(run: &Run) -> String {
    let mut text = String::new();
    let elapsed = run
        .finished_at()
        .zip(run.started_at())
        .and_then(|(end, start)| u64::try_from((end - start).num_milliseconds()).ok());
    let _ = writeln!(
        text,
        "run {} {}{} in {}",
        run.run_id(),
        run.status(),
        if run.is_partial() { " (partial)" } else { "" },
        duration(elapsed)
    );
    let _ = writeln!(text, "definition: {}", run.definition().path);
    let width = run.jobs().iter().map(|j| j.name.len()).max().unwrap_or(0);
    for job in run.jobs() {
        let detail = job
            .skip_reason
            .map(|r| r.as_str().to_string())
            .or_else(|| job.block_reason.clone())
            .unwrap_or_else(|| duration(job.duration_ms));
        let _ = writeln!(
            text,
            "  {:<11} {:<width$}  {detail}{}",
            job.status.as_str(),
            job.name,
            if job.flaky { " (flaky)" } else { "" }
        );
    }
    for failure in run.failures() {
        let exit = failure
            .exit_code
            .map(|c| format!(" (exit {c})"))
            .or_else(|| failure.signal.map(|s| format!(" (signal {s})")))
            .unwrap_or_default();
        let _ = writeln!(
            text,
            "failure: {} attempt {} step {} `{}` {}{exit}",
            failure.job,
            failure.attempt,
            failure.step,
            failure.command,
            failure.status.as_str()
        );
        if let Some(excerpt) = &failure.excerpt {
            for line in excerpt.lines.iter().rev().take(10).rev() {
                let _ = writeln!(text, "  | {line}");
            }
        }
    }
    if let Some(error) = run.error() {
        let _ = writeln!(text, "error: {error}");
    }
    if let Some(verdict) = run.verdict() {
        let _ = writeln!(
            text,
            "commit_ready: {}{}",
            verdict.commit_ready,
            if verdict.reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", verdict.reasons.join(", "))
            }
        );
    }
    for orphan in run.possibly_orphaned() {
        let _ = writeln!(
            text,
            "possibly orphaned: process group {} ({} attempt {} step {})",
            orphan.process_group, orphan.job, orphan.attempt, orphan.step
        );
    }
    text
}

// ---------------------------------------------------------------------------
// run

/// `ferrous-ci-cd run`; returns the exit code.
pub async fn run(args: RunArgs) -> u8 {
    let format = args.format.get();
    match execute_run(args, format).await {
        Ok(code) => code,
        Err(error) => fail(&error, format != StreamFormat::Human),
    }
}

async fn execute_run(args: RunArgs, format: StreamFormat) -> Result<u8, LocalError> {
    let (app, cwd) = open_workspace().await?;
    let definition = app.load_definition(args.file.as_deref(), &cwd).await?;
    let start = app
        .prepare(
            &definition,
            RunOptions {
                select: args.jobs,
                ignore_image: args.ignore_image,
                max_parallel: args.max_parallel,
                ..RunOptions::default()
            },
        )
        .await?;

    // Installed before the run exists, so that an interrupt at any point
    // cancels it instead of killing this process and orphaning its steps.
    let cancel = CancellationToken::new();
    let interrupts = InterruptHandler::install(cancel.clone())?;

    let active = app.begin(start).await?;
    let run_id = active.run_id();
    eprintln!("run_id={run_id}");

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let follower = match format {
        StreamFormat::Json => None,
        StreamFormat::Human | StreamFormat::Jsonl => Some(tokio::spawn(follow_run(
            app.queries(),
            run_id.to_string(),
            format,
            stopped,
        ))),
    };
    let result = active.execute(&cancel).await;
    // The receiver lives until the follower returns.
    let _ = stop.send(());
    if let Some(follower) = follower {
        if let Err(error) = follower.await {
            eprintln!("warning: the event follower failed: {error}");
        }
    }
    drop(interrupts);

    let run = result?;
    match format {
        StreamFormat::Json | StreamFormat::Jsonl => out_json(&run),
        StreamFormat::Human => {
            out(&summary(&run));
            if let Some(failure) = run.failures().first() {
                eprintln!(
                    "logs: ferrous-ci-cd runs logs {run_id} {} --stream stderr",
                    failure.job
                );
            }
        }
    }
    Ok(run_exit_code(run.status()))
}

/// Print the run's events while it executes: progress lines on stderr
/// (`human`) or JSON Lines on stdout (`jsonl`). After `stop`, prints what is
/// left and returns.
async fn follow_run(
    queries: RunQueries,
    run_id: String,
    format: StreamFormat,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let mut after = 0;
    let mut stopping = false;
    loop {
        match queries.events(&run_id, after, None).await {
            Ok(page) => {
                for event in &page.events {
                    if format == StreamFormat::Jsonl {
                        out_json(event);
                    } else if let Some(line) = event_line(event) {
                        eprintln!("[{}] {line}", &run_id[..8]);
                    }
                }
                after = page.next_after;
                if !page.events.is_empty() {
                    continue;
                }
            }
            Err(error) => eprintln!("warning: cannot read the run's events: {error}"),
        }
        if stopping {
            return;
        }
        tokio::select! {
            _ = &mut stop => stopping = true,
            () = tokio::time::sleep(FOLLOW_INTERVAL) => {}
        }
    }
}

/// SIGINT/SIGTERM handling of a foreground run: the first signal cancels
/// gracefully (SIGTERM to each running step's process group, SIGKILL after
/// the grace period), the second skips the grace period and a third exits
/// without waiting for the run to end.
struct InterruptHandler(tokio::task::JoinHandle<()>);

impl InterruptHandler {
    fn install(cancel: CancellationToken) -> Result<Self, LocalError> {
        let internal = |e: std::io::Error| {
            LocalError::new(
                ErrorCode::Internal,
                format!("cannot install the interrupt handler: {e}"),
            )
        };
        #[cfg(unix)]
        let task = {
            use tokio::signal::unix::{signal, SignalKind};
            // Registered here, synchronously: a signal that arrives before
            // the task first runs is still delivered to it.
            let mut interrupt = signal(SignalKind::interrupt()).map_err(internal)?;
            let mut terminate = signal(SignalKind::terminate()).map_err(internal)?;
            tokio::spawn(async move {
                loop {
                    let received = tokio::select! {
                        r = interrupt.recv() => r,
                        r = terminate.recv() => r,
                    };
                    if received.is_none() {
                        return;
                    }
                    escalate(&cancel);
                }
            })
        };
        #[cfg(not(unix))]
        let task = {
            let _ = internal;
            tokio::spawn(async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    escalate(&cancel);
                }
            })
        };
        Ok(Self(task))
    }
}

/// What one interrupt does to a foreground run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escalation {
    /// First interrupt: cancel gracefully.
    Graceful,
    /// Second interrupt: skip the grace period.
    Immediate,
    /// Any later interrupt: stop waiting and exit at once. The run is left
    /// to be recovered as `interrupted` by the next reader, so a run that
    /// cannot finish (a step that survives `SIGKILL`) never traps the user.
    Abandon,
}

/// The escalation a new interrupt causes at the token's current level.
fn next_escalation(level: CancelLevel) -> Escalation {
    match level {
        CancelLevel::None => Escalation::Graceful,
        CancelLevel::Graceful => Escalation::Immediate,
        CancelLevel::Immediate => Escalation::Abandon,
    }
}

/// Raise the cancel level one step, or exit the process (130) once it is
/// already immediate.
fn escalate(cancel: &CancellationToken) {
    match next_escalation(cancel.level()) {
        Escalation::Graceful => {
            eprintln!("interrupted: cancelling the run (interrupt again to kill at once)");
            cancel.cancel();
        }
        Escalation::Immediate => {
            eprintln!(
                "interrupted again: killing running steps now (interrupt again to exit without waiting)"
            );
            cancel.cancel_immediately();
        }
        Escalation::Abandon => {
            eprintln!(
                "interrupted a third time: exiting without waiting; the run will be recovered as interrupted"
            );
            std::process::exit(i32::from(exit::CANCELLED));
        }
    }
}

impl Drop for InterruptHandler {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// ---------------------------------------------------------------------------
// runs

/// `ferrous-ci-cd runs ...`; returns the exit code.
pub async fn runs(command: RunsCommand) -> u8 {
    let json = match &command {
        RunsCommand::List { format }
        | RunsCommand::Show { format, .. }
        | RunsCommand::Logs { format, .. }
        | RunsCommand::Cancel { format, .. } => format.get() == Format::Json,
        RunsCommand::Events { format, .. } => format.get() != StreamFormat::Human,
    };
    match inspect(command).await {
        Ok(code) => code,
        Err(error) => fail(&error, json),
    }
}

async fn inspect(command: RunsCommand) -> Result<u8, LocalError> {
    let (app, _) = open_workspace().await?;
    let queries = app.queries();
    match command {
        RunsCommand::List { format } => {
            let runs = queries.list().await?;
            if format.get() == Format::Json {
                out_json(&RunListDocument::new(&runs));
            } else {
                let mut text = String::new();
                for run in &runs {
                    let _ = writeln!(
                        text,
                        "{}  {:<11}  {}  {}",
                        run.run_id(),
                        run.status().as_str(),
                        run.created_at().format("%Y-%m-%dT%H:%M:%SZ"),
                        run.definition().path
                    );
                }
                if runs.is_empty() {
                    eprintln!("no runs in {}", app.workspace_root().display());
                }
                out(&text);
            }
        }
        RunsCommand::Show { run, format } => {
            let run = queries.get(&run).await?;
            if format.get() == Format::Json {
                out_json(&run);
            } else {
                out(&summary(&run));
            }
        }
        RunsCommand::Events {
            run,
            after,
            limit,
            follow,
            format,
        } => events(&queries, &run, after, limit, follow, format.get()).await?,
        RunsCommand::Logs {
            run,
            job,
            attempt,
            step,
            stream,
            tail,
            offset,
            limit,
            follow,
            format,
        } => {
            let request = LogsRequest {
                job,
                attempt,
                step,
                stream: stream.into(),
                tail,
                offset,
                limit,
                follow,
            };
            logs(&queries, &run, request, format.get()).await?;
        }
        RunsCommand::Cancel { run, format } => {
            let outcome = queries.cancel(&run).await?;
            if format.get() == Format::Json {
                out_json(&CancelDocument {
                    schema: CANCEL_SCHEMA,
                    run_id: outcome.run_id,
                    status: outcome.status,
                    requested: outcome.requested,
                });
            } else if outcome.requested {
                out(&format!("cancel requested for run {}\n", outcome.run_id));
            } else {
                out(&format!(
                    "run {} is already {}; nothing to cancel\n",
                    outcome.run_id, outcome.status
                ));
            }
        }
    }
    Ok(exit::SUCCESS)
}

async fn events(
    queries: &RunQueries,
    reference: &str,
    after: u64,
    limit: Option<usize>,
    follow: bool,
    format: StreamFormat,
) -> Result<(), LocalError> {
    // Resolve `latest` or a prefix once, so a follower stays on one run.
    let run_id = queries.get(reference).await?.run_id();
    let id = run_id.to_string();
    if !follow {
        let page = queries.events(&id, after, limit).await?;
        match format {
            StreamFormat::Json => out_json(&EventPageDocument::new(run_id, page)),
            StreamFormat::Jsonl => page.events.iter().for_each(out_json),
            StreamFormat::Human => print_events(&page.events),
        }
        return Ok(());
    }
    if format == StreamFormat::Json {
        return Err(LocalError::new(
            ErrorCode::InvalidArgument,
            "--follow streams events; use --format jsonl or human",
        ));
    }
    let mut after = after;
    let mut finished = false;
    loop {
        let page = queries.events(&id, after, None).await?;
        after = page.next_after;
        if format == StreamFormat::Jsonl {
            page.events.iter().for_each(out_json);
        } else {
            print_events(&page.events);
        }
        if !page.events.is_empty() {
            continue;
        }
        if finished {
            return Ok(());
        }
        // Reading the run also recovers it when its owner is gone, so a
        // follower of a crashed run ends too.
        if queries.get(&id).await?.status().is_terminal() {
            // One more read: events appended before the terminal snapshot.
            finished = true;
            continue;
        }
        tokio::time::sleep(FOLLOW_INTERVAL).await;
    }
}

fn print_events(events: &[RunEventRecord]) {
    let mut text = String::new();
    for event in events {
        if let Some(line) = event_line(event) {
            let _ = writeln!(
                text,
                "{:>4} {} {line}",
                event.seq,
                event.at.format("%H:%M:%S%.3f")
            );
        }
    }
    out(&text);
}

struct LogsRequest {
    job: String,
    attempt: Option<u32>,
    step: Option<usize>,
    stream: OutputStream,
    tail: Option<usize>,
    offset: u64,
    limit: Option<u64>,
    follow: bool,
}

/// The step `requested` (checked against the attempt), or by default the
/// first step that did not succeed, else the last one that ran.
fn select_step(
    attempt: &AttemptRun,
    requested: Option<usize>,
    job: &str,
) -> Result<usize, LocalError> {
    match requested {
        Some(step) if step < attempt.steps.len() => Ok(step),
        Some(step) => Err(LocalError::new(
            ErrorCode::InvalidArgument,
            format!(
                "attempt {} of job '{job}' has {} step(s); there is no step {step}",
                attempt.attempt,
                attempt.steps.len()
            ),
        )),
        None => {
            let unsuccessful = attempt.steps.iter().find(|s| {
                !matches!(
                    s.status,
                    StepRunStatus::Succeeded | StepRunStatus::NotRun | StepRunStatus::Pending
                )
            });
            let last_ran = attempt
                .steps
                .iter()
                .rev()
                .find(|s| !matches!(s.status, StepRunStatus::NotRun | StepRunStatus::Pending));
            Ok(unsuccessful.or(last_ran).map_or(0, |s| s.index))
        }
    }
}

async fn logs(
    queries: &RunQueries,
    reference: &str,
    request: LogsRequest,
    format: Format,
) -> Result<(), LocalError> {
    let mut run = queries.get(reference).await?;
    let run_id = run.run_id();
    let id = run_id.to_string();
    let invalid = |message: String| LocalError::new(ErrorCode::InvalidArgument, message);
    // A follower may attach before its job starts: wait for the first
    // attempt while the run is still going (reads also recover a run whose
    // owner is gone, so this ends).
    while request.follow
        && !run.status().is_terminal()
        && run
            .job(&request.job)
            .is_some_and(|job| job.attempts.is_empty())
    {
        tokio::time::sleep(FOLLOW_INTERVAL).await;
        run = queries.get(&id).await?;
    }
    let job = run.job(&request.job).ok_or_else(|| {
        invalid(format!(
            "run {run_id} has no job '{}' (jobs: {})",
            request.job,
            run.jobs()
                .iter()
                .map(|j| j.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;
    let attempt_number = request
        .attempt
        .or_else(|| job.attempts.last().map(|a| a.attempt))
        .ok_or_else(|| {
            invalid(format!(
                "job '{}' never started (status {}); it has no logs",
                job.name, job.status
            ))
        })?;
    let attempt = job.attempt(attempt_number).ok_or_else(|| {
        invalid(format!(
            "job '{}' has no attempt {attempt_number}",
            job.name
        ))
    })?;
    let step = select_step(attempt, request.step, &job.name)?;
    let mut range = match request.tail {
        Some(lines) => LogRange::Tail { lines },
        None => LogRange::Bytes {
            offset: request.offset,
            limit: request.limit.unwrap_or(MAX_LOG_SLICE_BYTES),
        },
    };
    loop {
        let slice = queries
            .log(
                &id,
                &LogSliceRequest {
                    job: job.name.clone(),
                    attempt: attempt_number,
                    step,
                    stream: request.stream,
                    range,
                },
            )
            .await?;
        if slice.dropped {
            eprintln!(
                "note: bytes before offset {} were dropped by the log limits",
                slice.next_offset
            );
        }
        if format == Format::Json {
            out_json(&LogSliceDocument::new(
                run_id,
                &job.name,
                attempt_number,
                step,
                request.stream,
                &slice,
            ));
        } else {
            out_bytes(&slice.data);
        }
        if !request.follow || slice.eof {
            return Ok(());
        }
        if slice.data.is_empty() && !slice.dropped {
            tokio::time::sleep(FOLLOW_INTERVAL).await;
        }
        range = LogRange::Bytes {
            offset: slice.next_offset,
            limit: request.limit.unwrap_or(MAX_LOG_SLICE_BYTES),
        };
    }
}

// ---------------------------------------------------------------------------
// pipeline validate

/// `ferrous-ci-cd pipeline validate <file> [--format json]`; returns the
/// exit code: 0 when valid, 3 when invalid or missing.
pub async fn validate(file: &Path, format: Format) -> u8 {
    let json = format == Format::Json;
    let (bytes, config) = match read_definition(file).await {
        Ok(loaded) => loaded,
        Err(error) => return fail(&error, json),
    };
    let jobs: usize = config.stages.iter().map(|stage| stage.jobs.len()).sum();
    if json {
        let identity = DefinitionIdentity::new(file.display().to_string(), &bytes, &config);
        out_json(&ValidationDocument {
            schema: VALIDATION_SCHEMA,
            valid: true,
            path: identity.path,
            file_digest: identity.file_digest,
            ir_digest: identity.ir_digest,
            summary: DefinitionSummary {
                version: config.version.clone(),
                stages: config.stages.len(),
                jobs,
                triggers: config.triggers.len(),
            },
            diagnostics: Vec::new(),
        });
    } else {
        out(&format!(
            "{} is valid: version {}, {} stage(s), {} job(s), {} trigger(s)\n",
            file.display(),
            config.version,
            config.stages.len(),
            jobs,
            config.triggers.len()
        ));
    }
    exit::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_code_has_its_documented_exit_code() {
        let cases = [
            (ErrorCode::InvalidArgument, 2),
            (ErrorCode::InvalidDefinition, 3),
            (ErrorCode::DefinitionNotFound, 3),
            (ErrorCode::UntrustedDefinition, 4),
            (ErrorCode::UnauthorizedSideEffect, 4),
            (ErrorCode::RunNotFound, 5),
            (ErrorCode::AmbiguousRunId, 5),
            (ErrorCode::WorkspaceBusy, 6),
            (ErrorCode::UnsupportedPlatform, 7),
            (ErrorCode::StateIo, 7),
            (ErrorCode::Internal, 7),
        ];
        for (code, exit) in cases {
            assert_eq!(error_exit_code(code), exit, "{code}");
        }
    }

    #[test]
    fn run_statuses_have_their_documented_exit_codes() {
        assert_eq!(run_exit_code(RunState::Succeeded), 0);
        assert_eq!(run_exit_code(RunState::Failed), 1);
        assert_eq!(run_exit_code(RunState::Cancelled), 130);
        assert_eq!(run_exit_code(RunState::Error), 7);
        assert_eq!(run_exit_code(RunState::Interrupted), 7);
    }

    #[test]
    fn each_interrupt_escalates_one_step_and_the_third_abandons_the_wait() {
        assert_eq!(next_escalation(CancelLevel::None), Escalation::Graceful);
        assert_eq!(
            next_escalation(CancelLevel::Graceful),
            Escalation::Immediate
        );
        assert_eq!(next_escalation(CancelLevel::Immediate), Escalation::Abandon);
    }

    #[test]
    fn durations_are_readable() {
        assert_eq!(duration(None), "-");
        assert_eq!(duration(Some(340)), "340ms");
        assert_eq!(duration(Some(1300)), "1.3s");
    }
}
