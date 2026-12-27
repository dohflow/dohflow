//! Cross-cutting cancellation suite for the durable job runtime (personal-cfo-gdsz).
//!
//! Every job kind the production app registers today is covered here: `backup_export` (the
//! dispatcher's scheduled backup, personal-cfo-8qh) and `connector_refresh` (the lock-releasing
//! kind, personal-cfo-lqk). A registry guard fails when a third kind is registered without a case
//! in this file, so a new consumer cannot ship without deciding what cancelling it means.
//!
//! Cancellation is driven through `Kernel::cancel_job`, the db-worker's request path. There is no
//! Tauri or IPC command that cancels a job today, so there is no UI hop to test; the suite says so
//! rather than inventing one.
//!
//! What it proves, and what it does not:
//! * A cancel of a queued job is terminal at once and the job never runs.
//! * A cancel of a real scheduled backup, released at each point of the export in turn, leaves only
//!   whole artifacts: every file in the destination is a complete `.pcfobk` with a matching verified
//!   receipt, no temp leftovers, and nothing at all when the request landed before the commit.
//! * A cancel during a provider fetch stops the refresh within the SLA without waiting for the
//!   provider, writes nothing (no rows, stamp, cursor or notice change) and is recorded as
//!   cancelled; the abandoned fetch's late result never reaches the commit and the connection's
//!   sync slot is held until the fetch ends. A cancel that lands as the fetch returns, or after
//!   the commit, is decided at the commit: before it, nothing is written; after it, the job stays
//!   succeeded (personal-cfo-pxi.25).
//! * A crash between the commit and the terminal write, with NO cancel request pending, recovers to
//!   a truthful outcome and the re-run imports nothing twice. With a cancel request also pending,
//!   recovery reads the durable commit marker (personal-cfo-g3m.31): a job whose batch is imported,
//!   or whose bundle and receipt exist, is recorded as succeeded, never cancelled. The same marker
//!   keeps a failure after the writes began, with a cancel pending, recorded as failed
//!   (`crates/db-worker/tests/durable_jobs.rs` runs that against the real store).
//! * The terminal state is durable: after the vault is closed and reopened the job has the same
//!   outcome (cancelled, or succeeded when the request was too late) and is not claimed again.
//! * Queued cancels are terminal at once and their P99 is under the 500 ms SLA (live: one indexed
//!   write, about a hundred times under the bound). The latency of the cancel path around an export
//!   is the two `#[ignore]`d perf cases, because absolute timings fail under load. Nothing in CI
//!   runs them (the perf-budget job builds only db-worker and job-runtime): run them by hand, one
//!   at a time, `cargo test --test job_cancellation -- --ignored --exact --test-threads=1 <name>`;
//!   in parallel they contend for the vault and can miss the bound.
//!
//! The backup export reads the job's cancellation at its checkpoints (personal-cfo-g3m.29): between
//! blob reads, after the snapshot, between the manifest and frame steps, around the seal, each
//! megabyte written, and before the read-back, the verification and the receipt. Nothing here times a
//! cancel with a sleep: the test's thread is released to cancel at the claim, as the export starts, or
//! right after a chosen read, and the export waits for the request at its next read, so the outcome is
//! fixed. The request may overlap the export step that follows the release, but nothing guarantees it:
//! either may finish first. A request released after the last read is too late, and so is one that
//! arrives once the backup has completed (written, verified, receipted): it is reported as `Committed`
//! and the job stays succeeded.
//! (`finance-kernel/tests/backup_cancel.rs` proves the same checkpoints without the job runtime.)

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use app_lib::backup_job::{backup_job_execution_checkpointed, backup_job_execution_observed};
use app_lib::connector_attention::{encode, AttentionEntry, AttentionKind};
use app_lib::connector_refresh::{
    refresh_job_id, run_due_connector_refresh, run_due_connector_refresh_observed,
    RefreshSweepReport,
};
use app_lib::ipc::commands::{
    connector_link_impl, connector_set_account_link_impl, create_account_impl,
    transaction_list_impl, unlock_vault_impl,
};
use app_lib::ipc::dto::{
    AccountFlagsDto, CashflowRoleDto, ConnectorLinkInput, ConnectorSetAccountLinkInput,
    CreateAccountInput,
};
use app_lib::AppState;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use connector_core::mock::MockConnector;
use connector_core::{
    CapabilitySet, Connection, ConnectorAdapter, ConnectorError, HealthStatus, LinkInput,
    LinkSession, SyncBatch,
};
use finance_kernel::{
    BackoffPolicy, BackupCadence, CancellationToken, Clock, JobDispatcher, JobExecution,
    JobExecutor, JobHandler, JobRecord, JobSpec, JobState, Kernel, ParsedAccount, ParsedBalance,
    ParsedRecord, Schedule, VaultController, BACKUP_JOB_ID, BACKUP_JOB_KIND,
    CONNECTOR_REFRESH_JOB_KIND, LOCK_RELEASING_JOB_KINDS,
};
use semver::Version;
use tempfile::TempDir;
use uuid::Uuid;

const PASSWORD: &str = "test-only cancellation password";

/// The kinds this suite has cases for. Adding a kind to the app means adding it here and writing
/// its cases below; the guard test fails until both are done.
const COVERED_KINDS: &[&str] = &[BACKUP_JOB_KIND, CONNECTOR_REFRESH_JOB_KIND];

/// The cancellation SLA of the job runtime (plan section 19.7).
const SLA: Duration = Duration::from_millis(500);

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

fn base_time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

/// The slowest of the samples, which is the 99th percentile for fewer than 100 of them.
fn p99(samples: &[Duration]) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort();
    let index = ((sorted.len() * 99).div_ceil(100)).saturating_sub(1);
    sorted[index]
}

// ---- the registry guard ----------------------------------------------------------------------

#[test]
fn every_kind_the_app_registers_has_cancellation_cases_here() {
    let dir = TempDir::new().unwrap();
    let state = AppState::new(VaultController::open(dir.path().join("vault.db")));
    let mut registered = state.job_dispatcher().kinds();
    registered.extend(
        LOCK_RELEASING_JOB_KINDS
            .iter()
            .map(|kind| (*kind).to_owned()),
    );
    registered.sort();
    registered.dedup();

    let mut covered: Vec<String> = COVERED_KINDS
        .iter()
        .map(|kind| (*kind).to_owned())
        .collect();
    covered.sort();
    assert_eq!(
        registered, covered,
        "a job kind was added or removed: give it cancellation cases in tests/job_cancellation.rs \
         and list it in COVERED_KINDS (personal-cfo-gdsz)"
    );
}

// ---- backup_export: the dispatcher's kind ----------------------------------------------------

struct BackupFixture {
    dir: TempDir,
    destination: PathBuf,
    state: AppState,
}

impl BackupFixture {
    fn vault_path(&self) -> PathBuf {
        self.dir.path().join("vault.db")
    }
}

/// A real vault with a due scheduled backup pointed at a fresh folder.
fn backup_fixture() -> BackupFixture {
    let dir = TempDir::new().expect("temp dir");
    let destination = dir.path().join("backups");
    fs::create_dir(&destination).unwrap();
    let mut controller = VaultController::open(dir.path().join("vault.db"));
    controller.create(PASSWORD.as_bytes()).unwrap();
    let state = AppState::new(controller);
    {
        let guard = state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        kernel
            .configure_backup_schedule(BackupCadence::Weekly, Some(&destination))
            .unwrap();
        let job = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
        kernel
            .schedule_job(&JobSpec {
                id: job.id,
                kind: job.kind,
                schedule: Schedule::Weekly,
                next_due_at: base_time() - ChronoDuration::seconds(1),
                max_attempts: job.max_attempts,
                backoff: BackoffPolicy::default(),
                enabled: job.enabled,
                requires_explicit_opt_in: job.requires_explicit_opt_in,
                payload_json: job.payload_json,
            })
            .unwrap();
    }
    BackupFixture {
        dir,
        destination,
        state,
    }
}

fn run_due(
    kernel: &Kernel,
    executor: &dyn JobExecutor<Kernel>,
    window: &str,
) -> finance_kernel::JobRunReport {
    let clock = FixedClock(base_time());
    kernel
        .run_due_jobs_with_clock(
            clock.now(),
            window,
            executor,
            &CancellationToken::new(),
            &clock,
        )
        .expect("run due jobs")
}

fn destination_files(destination: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(destination)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

/// The no-partial-commit invariant for the backup kind: the destination holds only whole backups,
/// each with exactly one verified receipt of the same size, and nothing else (no temp file, no
/// unverified receipt).
fn assert_whole_or_nothing(kernel: &Kernel, destination: &Path) -> usize {
    let files = destination_files(destination);
    let history = kernel.backup_history().unwrap();
    for file in &files {
        assert_eq!(
            file.extension().and_then(|ext| ext.to_str()),
            Some("pcfobk"),
            "a leftover or temp file in the destination: {file:?}"
        );
    }
    assert_eq!(
        files.len(),
        history.len(),
        "every artifact has one receipt and every receipt has its artifact"
    );
    for entry in &history {
        assert!(entry.verified, "an unverified receipt is a partial commit");
        let file = Path::new(&entry.destination);
        kernel
            .verify_unattended_backup(file, entry.backup_id)
            .unwrap_or_else(|error| panic!("{file:?} is not the receipt's whole bundle: {error}"));
        let on_disk = fs::metadata(file)
            .unwrap_or_else(|_| panic!("a receipt without its artifact: {file:?}"))
            .len();
        assert_eq!(
            on_disk, entry.size_bytes,
            "the artifact is not the size its receipt recorded"
        );
    }
    files.len()
}

#[test]
fn a_queued_backup_cancelled_before_it_runs_never_runs_and_writes_nothing() {
    let fixture = backup_fixture();
    let dispatcher = fixture.state.job_dispatcher();
    let guard = fixture.state.lock_controller().unwrap();
    let kernel = guard.kernel().unwrap();

    assert!(
        kernel.cancel_job(BACKUP_JOB_ID).unwrap(),
        "the request is accepted"
    );
    let row = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
    assert_eq!(
        row.state,
        JobState::Cancelled,
        "a queued job is terminal at once"
    );

    let report = run_due(kernel, dispatcher.as_ref(), "after-cancel");
    assert!(
        !kernel.cancel_job(BACKUP_JOB_ID).unwrap(),
        "cancelling an already cancelled job is a no-op, not an error"
    );
    drop(guard);
    assert_settled(
        fixture,
        &report,
        (0, 0, 0, 0),
        JobState::Cancelled,
        finance_kernel::JobOutcome::Cancelled,
        0,
    );
}

/// What one job run and its row must look like, then the same after the vault is closed and reopened:
/// the report, the row, a whole bundle and receipt for each artifact, and nothing claimed or written
/// again.
fn assert_settled(
    fixture: BackupFixture,
    report: &finance_kernel::JobRunReport,
    // (attempted, succeeded, failed, cancelled)
    counts: (u64, u64, u64, u64),
    state: JobState,
    outcome: finance_kernel::JobOutcome,
    artifacts: usize,
) {
    assert_eq!(
        (
            report.attempted,
            report.succeeded,
            report.failed,
            report.cancelled
        ),
        counts,
        "{report:?}"
    );
    let (files, receipts) = {
        let guard = fixture.state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let row = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
        assert_eq!((row.state, row.last_outcome), (state, Some(outcome)));
        assert_eq!(
            assert_whole_or_nothing(kernel, &fixture.destination),
            artifacts
        );
        (
            destination_files(&fixture.destination),
            kernel.backup_history().unwrap(),
        )
    };

    let path = fixture.vault_path();
    drop(fixture.state);
    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    let guard = reopened.lock_controller().unwrap();
    let kernel = guard.kernel().unwrap();
    let row = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
    assert_eq!(
        (row.state, row.last_outcome),
        (state, Some(outcome)),
        "the outcome is durable"
    );
    let again = run_due(kernel, reopened.job_dispatcher().as_ref(), "after-reopen");
    assert_eq!(again.attempted, 0, "not claimed again: {again:?}");
    assert_eq!(
        destination_files(&fixture.destination),
        files,
        "the reopen wrote nothing"
    );
    assert!(
        kernel.backup_history().unwrap() == receipts,
        "the reopen changed the receipts"
    );
    assert_eq!(
        assert_whole_or_nothing(kernel, &fixture.destination),
        artifacts
    );
}

/// How long either thread of a gated run waits for the other before it fails instead of hanging.
const GATE_DEADLINE: Duration = Duration::from_secs(30);

/// Where a run releases its cancel request. A "look" is one read the export makes of its cancel token,
/// counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// After the claim. The handler waits for the request, so the export never starts.
    AtClaim,
    /// Right after this look has read the token; 0 is as the export starts, before any of its work.
    /// The export runs on and waits for the request only at the following look (or, after the last
    /// look, once it has finished).
    After(usize),
}

/// The real backup export, cancelled from the test's thread at its [`Gate`].
struct CancelsAtAGate {
    gate: Gate,
    looks: AtomicUsize,
    /// Tells the test thread to cancel now. It carries the time the runner read before going on, so a
    /// measurement starts before the step after the gate, however late the test thread wakes.
    release: Mutex<mpsc::Sender<Instant>>,
    /// The test thread's `cancel_job` has returned.
    requested: Mutex<mpsc::Receiver<()>>,
}

impl CancelsAtAGate {
    /// The handler, the receiver that says "cancel now" and the sender that says "done".
    fn new(gate: Gate) -> (Arc<Self>, mpsc::Receiver<Instant>, mpsc::Sender<()>) {
        let (release, released) = mpsc::channel();
        let (done, requested) = mpsc::channel();
        let handler = Arc::new(Self {
            gate,
            looks: AtomicUsize::new(0),
            release: Mutex::new(release),
            requested: Mutex::new(requested),
        });
        (handler, released, done)
    }

    fn release_the_cancel(&self) {
        self.release
            .lock()
            .unwrap()
            .send(Instant::now())
            .expect("test thread");
    }

    /// Block until the request is durable and the runner's watcher has raised the job's token.
    fn wait_for_the_token(&self, cancellation: &CancellationToken) {
        self.requested
            .lock()
            .unwrap()
            .recv_timeout(GATE_DEADLINE)
            .expect("the cancel request never returned");
        let deadline = Instant::now() + GATE_DEADLINE;
        while !cancellation.is_cancelled() {
            assert!(
                Instant::now() < deadline,
                "the watcher never raised the token"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl JobHandler<Kernel> for CancelsAtAGate {
    fn kind(&self) -> &'static str {
        BACKUP_JOB_KIND
    }

    fn should_run(&self, job: &JobRecord, _context: &Kernel) -> bool {
        job.id == BACKUP_JOB_ID
    }

    fn execute(
        &self,
        job: &JobRecord,
        cancellation: &CancellationToken,
        kernel: &Kernel,
    ) -> JobExecution {
        let after = match self.gate {
            Gate::AtClaim => {
                self.release_the_cancel();
                self.wait_for_the_token(cancellation);
                None
            }
            Gate::After(look) => Some(look),
        };
        backup_job_execution_checkpointed(
            job,
            cancellation,
            kernel,
            &|| {
                if after == Some(0) {
                    self.release_the_cancel();
                }
            },
            &|look| {
                let number = self.looks.fetch_add(1, Ordering::SeqCst) + 1;
                if after == Some(number - 1) {
                    self.wait_for_the_token(cancellation);
                }
                let seen = look();
                if after == Some(number) {
                    self.release_the_cancel();
                }
                seen
            },
            &|| {
                if after == Some(self.looks.load(Ordering::SeqCst)) {
                    self.wait_for_the_token(cancellation);
                }
            },
        )
    }
}

/// How many looks an uncancelled export of the fixture vault makes. The last one is the last look
/// before the receipt, which is the commit.
fn export_looks() -> usize {
    let fixture = backup_fixture();
    let (handler, _released, _done) = CancelsAtAGate::new(Gate::After(usize::MAX));
    let dispatcher = JobDispatcher::<Kernel>::new();
    dispatcher.register(handler.clone()).unwrap();
    let guard = fixture.state.lock_controller().unwrap();
    let report = run_due(guard.kernel().unwrap(), &dispatcher, "count-looks");
    assert_eq!(report.succeeded, 1, "{report:?}");
    let looks = handler.looks.load(Ordering::SeqCst);
    assert!(looks >= 10, "the export lost checkpoints: {looks} looks");
    looks
}

/// Every gate whose request lands before the commit: the claim, the start of the export, and each look
/// but the last.
fn gates_before_the_commit(last: usize) -> impl Iterator<Item = Gate> {
    std::iter::once(Gate::AtClaim).chain((0..last).map(Gate::After))
}

/// One gated run and what it measured.
struct GatedRun {
    fixture: BackupFixture,
    report: finance_kernel::JobRunReport,
    gate: Gate,
    /// How long the `cancel_job` call itself took.
    call: Duration,
    /// How long the runner took to return from the release of the cancel. It covers the step after
    /// the gate and the request, and whatever the test thread took to wake and make it.
    to_terminal: Duration,
}

impl GatedRun {
    /// The one result the run's gate allows, `last` being the export's last look: succeeded with its
    /// backup when released there, otherwise cancelled with nothing written. Checked on this run's own
    /// vault, then again after a reopen.
    fn assert_settled_as_gated(self, last: usize) {
        let (counts, state, outcome, artifacts) = if self.gate == Gate::After(last) {
            (
                (1, 1, 0, 0),
                JobState::Succeeded,
                finance_kernel::JobOutcome::Succeeded,
                1,
            )
        } else {
            (
                (1, 0, 0, 1),
                JobState::Cancelled,
                finance_kernel::JobOutcome::Cancelled,
                0,
            )
        };
        assert_settled(
            self.fixture,
            &self.report,
            counts,
            state,
            outcome,
            artifacts,
        );
    }
}

/// A runner thread executes the real scheduled backup and this thread cancels it at `gate`.
fn cancel_one_backup(gate: Gate, window: &str) -> GatedRun {
    let fixture = backup_fixture();
    let (handler, released, done) = CancelsAtAGate::new(gate);
    let dispatcher = JobDispatcher::<Kernel>::new();
    dispatcher.register(handler).unwrap();
    let (call, to_terminal, report) = {
        let guard = fixture.state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let dispatcher = &dispatcher;
        thread::scope(|scope| {
            let runner = scope.spawn(move || {
                let report = run_due(kernel, dispatcher, window);
                (report, Instant::now())
            });
            let released_at = released
                .recv_timeout(GATE_DEADLINE)
                .unwrap_or_else(|_| panic!("the export never reached {gate:?}"));
            let requested_at = Instant::now();
            assert!(
                kernel.cancel_job(BACKUP_JOB_ID).expect("cancel request"),
                "a running job accepts the request"
            );
            let call = requested_at.elapsed();
            done.send(()).expect("runner thread");
            let (report, finished_at) = runner.join().expect("runner joins");
            (
                call,
                finished_at.saturating_duration_since(released_at),
                report,
            )
        })
    };
    GatedRun {
        fixture,
        report,
        gate,
        call,
        to_terminal,
    }
}

/// A request released at the claim, as the export starts, or after any look but the last, lands before
/// the commit.
#[test]
fn a_backup_cancelled_at_any_moment_leaves_only_whole_artifacts_and_a_durable_cancelled_job() {
    let last = export_looks();
    for (index, gate) in gates_before_the_commit(last).enumerate() {
        cancel_one_backup(gate, &format!("race-{index}")).assert_settled_as_gated(last);
    }
}

/// The export never looks again after its last look, so a request released there is too late: it
/// overlaps the receipt write, and the backup is kept and recorded as succeeded.
#[test]
fn a_backup_cancelled_after_the_last_look_is_recorded_succeeded_with_its_bundle_and_receipt() {
    let last = export_looks();
    let run = cancel_one_backup(Gate::After(last), "after-last-look");
    {
        let guard = run.fixture.state.lock_controller().unwrap();
        assert!(
            !guard
                .kernel()
                .unwrap()
                .job_cancellation_requested(BACKUP_JOB_ID)
                .unwrap(),
            "the late request is cleared, not left pending"
        );
    }
    run.assert_settled_as_gated(last);
}

/// A request after the job finished cancels the recurring schedule and leaves the finished backup.
#[test]
fn a_cancel_after_the_backup_job_finished_cancels_the_schedule_and_keeps_the_bundle() {
    let fixture = backup_fixture();
    let report = {
        let guard = fixture.state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let report = run_due(kernel, fixture.state.job_dispatcher().as_ref(), "finishes");
        assert_eq!(
            kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap().state,
            JobState::Succeeded
        );
        assert!(kernel.cancel_job(BACKUP_JOB_ID).unwrap());
        report
    };
    assert_settled(
        fixture,
        &report,
        (1, 1, 0, 0),
        JobState::Cancelled,
        finance_kernel::JobOutcome::Cancelled,
        1,
    );
}

/// Queued cancels take effect when `cancel_job` returns, and quickly: one write, measured over
/// many rows so a single slow call cannot hide behind the others. The bound is the SLA itself,
/// roughly a hundred times what a single indexed update needs.
#[test]
fn queued_cancels_are_terminal_when_the_call_returns_and_p99_is_under_the_sla() {
    let fixture = backup_fixture();
    let guard = fixture.state.lock_controller().unwrap();
    let kernel = guard.kernel().unwrap();
    let mut samples = Vec::new();
    for _ in 0..25 {
        let id = Uuid::now_v7();
        kernel
            .schedule_job(&JobSpec {
                id,
                kind: "gdsz_probe".to_owned(),
                schedule: Schedule::Once,
                next_due_at: base_time(),
                max_attempts: 1,
                backoff: BackoffPolicy::default(),
                enabled: true,
                requires_explicit_opt_in: false,
                payload_json: None,
            })
            .unwrap();
        let requested_at = Instant::now();
        assert!(kernel.cancel_job(id).unwrap());
        samples.push(requested_at.elapsed());
        assert_eq!(
            kernel.durable_job(id).unwrap().unwrap().state,
            JobState::Cancelled,
            "terminal as soon as the call returns"
        );
    }
    assert!(
        p99(&samples) < SLA,
        "the slowest of {} queued cancels took {:?}",
        samples.len(),
        p99(&samples)
    );
}

#[test]
#[ignore = "absolute latency SLA; run by hand, one at a time: cargo test --test job_cancellation -- --ignored --exact --test-threads=1 <name> (parallel runs contend for the vault and miss the bound)"]
fn backup_cancel_path_latency_is_under_the_sla_at_p99() {
    let mut calls = Vec::new();
    let mut to_terminal = Vec::new();
    let last = export_looks();
    for round in 0..3 {
        let gates = gates_before_the_commit(last).chain([Gate::After(last)]);
        for (index, gate) in gates.enumerate() {
            let run = cancel_one_backup(gate, &format!("perf-{round}-{index}"));
            calls.push(run.call);
            to_terminal.push(run.to_terminal);
            run.assert_settled_as_gated(last);
        }
    }
    assert!(
        p99(&calls) < SLA,
        "the cancel request took {:?} at P99 over {} samples",
        p99(&calls),
        calls.len()
    );
    // On a small vault the export finishes inside the SLA, so this bounds the whole path. It does
    // not show a long export stops early: it cannot, today.
    assert!(
        p99(&to_terminal) < SLA,
        "the runner took {:?} to return after the cancel at P99 over {} samples",
        p99(&to_terminal),
        to_terminal.len()
    );
}

/// A handler for the real backup kind that lands a cancel request exactly after the export has
/// completed and before its result is reported, then waits until the runner's watcher has raised the
/// job's token (so the runner's cancellation override would fire for anything but a committed result).
struct CancelsAfterTheExport;

impl JobHandler<Kernel> for CancelsAfterTheExport {
    fn kind(&self) -> &'static str {
        BACKUP_JOB_KIND
    }

    fn should_run(&self, job: &JobRecord, _context: &Kernel) -> bool {
        job.id == BACKUP_JOB_ID
    }

    fn execute(
        &self,
        job: &JobRecord,
        cancellation: &CancellationToken,
        kernel: &Kernel,
    ) -> JobExecution {
        backup_job_execution_observed(job, cancellation, kernel, &|| {
            assert!(
                kernel.cancel_job(BACKUP_JOB_ID).unwrap(),
                "a running job accepts the request"
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancellation.is_cancelled() {
                assert!(
                    Instant::now() < deadline,
                    "the watcher never raised the token"
                );
                thread::sleep(Duration::from_millis(2));
            }
        })
    }
}

/// A cancel that arrives after the backup completed is too late: the bundle and its receipt exist, so
/// the job is recorded as succeeded, never as cancelled (personal-cfo-g3m.29, the "committed outcome is
/// the truth" rule of the job runtime).
#[test]
fn a_backup_cancelled_after_it_completed_is_recorded_succeeded_with_its_bundle_and_receipt() {
    let fixture = backup_fixture();
    let dispatcher = JobDispatcher::<Kernel>::new();
    dispatcher
        .register(Arc::new(CancelsAfterTheExport))
        .unwrap();
    let guard = fixture.state.lock_controller().unwrap();
    let kernel = guard.kernel().unwrap();

    let report = run_due(kernel, &dispatcher, "cancel-after-export");

    assert!(
        !kernel.job_cancellation_requested(BACKUP_JOB_ID).unwrap(),
        "the late request is cleared, not left pending"
    );
    drop(guard);
    assert_settled(
        fixture,
        &report,
        (1, 1, 0, 0),
        JobState::Succeeded,
        finance_kernel::JobOutcome::Succeeded,
        1,
    );
}

/// A handler for the real backup kind whose process dies right after the export completed, with a
/// cancel request already raised: the backup's bundle and receipt exist, the job is still `running`.
struct CrashesAfterTheExportWithACancelPending;

impl JobHandler<Kernel> for CrashesAfterTheExportWithACancelPending {
    fn kind(&self) -> &'static str {
        BACKUP_JOB_KIND
    }

    fn should_run(&self, job: &JobRecord, _context: &Kernel) -> bool {
        job.id == BACKUP_JOB_ID
    }

    fn execute(
        &self,
        job: &JobRecord,
        cancellation: &CancellationToken,
        kernel: &Kernel,
    ) -> JobExecution {
        backup_job_execution_observed(job, cancellation, kernel, &|| {
            assert!(kernel.cancel_job(BACKUP_JOB_ID).unwrap());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancellation.is_cancelled() {
                assert!(
                    Instant::now() < deadline,
                    "the watcher never raised the token"
                );
                thread::sleep(Duration::from_millis(2));
            }
            panic!("the process died here");
        })
    }
}

/// personal-cfo-g3m.31 (the same case as the connector refresh's, for the backup): a crash after the
/// bundle and its receipt exist, WITH a cancel request pending. The receipt's transaction carries the
/// job's commit marker, so recovery records a success instead of `Cancelled`, and the next run is not
/// due again.
#[test]
fn a_crash_after_the_backup_completed_with_a_cancel_pending_is_not_recorded_as_cancelled() {
    let BackupFixture {
        dir,
        destination,
        state,
    } = backup_fixture();
    let path = dir.path().join("vault.db");
    {
        let dispatcher = JobDispatcher::<Kernel>::new();
        dispatcher
            .register(Arc::new(CrashesAfterTheExportWithACancelPending))
            .unwrap();
        let guard = state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let crashed = catch_unwind(AssertUnwindSafe(|| {
            run_due(kernel, &dispatcher, "crashes-with-cancel")
        }));
        assert!(crashed.is_err(), "the handler panicked");
        assert_eq!(
            assert_whole_or_nothing(kernel, &destination),
            1,
            "the bundle and its receipt exist before the crash"
        );
        assert_eq!(
            kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap().state,
            JobState::Running
        );
    }
    drop(state);

    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    let guard = reopened.lock_controller().unwrap();
    let kernel = guard.kernel().unwrap();
    run_due(
        kernel,
        reopened.job_dispatcher().as_ref(),
        "recover-with-cancel",
    );

    assert_eq!(
        assert_whole_or_nothing(kernel, &destination),
        1,
        "the bundle and its receipt are still there"
    );
    assert_ne!(
        kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap().state,
        JobState::Cancelled,
        "recovery recorded a cancelled job whose bundle and receipt exist"
    );
}

/// A handler for the real backup kind whose export records a FAILED receipt (the destination cannot be
/// written), and whose cancel request lands before the job's outcome is written.
struct FailsAndThenACancelArrives;

impl JobHandler<Kernel> for FailsAndThenACancelArrives {
    fn kind(&self) -> &'static str {
        BACKUP_JOB_KIND
    }

    fn should_run(&self, job: &JobRecord, _context: &Kernel) -> bool {
        job.id == BACKUP_JOB_ID
    }

    fn execute(
        &self,
        job: &JobRecord,
        cancellation: &CancellationToken,
        kernel: &Kernel,
    ) -> JobExecution {
        let execution = backup_job_execution_observed(job, cancellation, kernel, &|| {});
        assert!(kernel.cancel_job(BACKUP_JOB_ID).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancellation.is_cancelled() {
            assert!(
                Instant::now() < deadline,
                "the watcher never raised the token"
            );
            thread::sleep(Duration::from_millis(2));
        }
        execution
    }
}

/// personal-cfo-g3m.31, case (b) for the backup kind: the export wrote its failed receipt (the
/// receipt carries the job's commit marker), and a cancel request lands before the outcome. The
/// failure is the truth: the job is recorded as failed, not cancelled.
#[cfg(unix)]
#[test]
fn a_backup_that_failed_after_its_receipt_with_a_cancel_pending_is_recorded_failed() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = backup_fixture();
    // The destination cannot be written, so the export ends in a failure receipt.
    fs::set_permissions(&fixture.destination, fs::Permissions::from_mode(0o555)).unwrap();
    let dispatcher = JobDispatcher::<Kernel>::new();
    dispatcher
        .register(Arc::new(FailsAndThenACancelArrives))
        .unwrap();
    {
        let guard = fixture.state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let report = run_due(kernel, &dispatcher, "fails-then-cancel");

        assert_eq!((report.failed, report.cancelled), (1, 0), "{report:?}");
        let row = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
        assert_eq!(
            row.last_outcome,
            Some(finance_kernel::JobOutcome::Failed),
            "recorded as the failure it was"
        );
        assert_ne!(row.state, JobState::Cancelled);
        let history = kernel.backup_history().unwrap();
        assert_eq!(history.len(), 1, "the failed attempt has its receipt");
        assert!(!history[0].verified);
        assert!(
            !kernel.job_cancellation_requested(BACKUP_JOB_ID).unwrap(),
            "the late request is cleared, not left pending"
        );
    }
    fs::set_permissions(&fixture.destination, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A handler for the real backup kind whose export records a FAILED receipt (the destination cannot be
/// written) and whose process then dies before the failure is recorded, with a cancel request pending.
struct CrashesAfterAFailedReceiptWithACancelPending;

impl JobHandler<Kernel> for CrashesAfterAFailedReceiptWithACancelPending {
    fn kind(&self) -> &'static str {
        BACKUP_JOB_KIND
    }

    fn should_run(&self, job: &JobRecord, _context: &Kernel) -> bool {
        job.id == BACKUP_JOB_ID
    }

    fn execute(
        &self,
        job: &JobRecord,
        cancellation: &CancellationToken,
        kernel: &Kernel,
    ) -> JobExecution {
        let execution = backup_job_execution_observed(job, cancellation, kernel, &|| {});
        assert!(matches!(execution, JobExecution::Failed(_)));
        assert!(kernel.cancel_job(BACKUP_JOB_ID).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancellation.is_cancelled() {
            assert!(
                Instant::now() < deadline,
                "the watcher never raised the token"
            );
            thread::sleep(Duration::from_millis(2));
        }
        panic!("the process died here");
    }
}

/// personal-cfo-g3m.31: a FAILED scheduled backup whose process dies before the failure is recorded, with
/// a cancel pending. The failed receipt carries a 'failed' marker and the job's failure text, so recovery
/// records the failure: never succeeded, never cancelled, and it reaches the Money Inbox.
#[cfg(unix)]
#[test]
fn a_crash_after_a_failed_backup_receipt_with_a_cancel_pending_recovers_as_failed() {
    use std::os::unix::fs::PermissionsExt;
    let BackupFixture {
        dir,
        destination,
        state,
    } = backup_fixture();
    let path = dir.path().join("vault.db");
    // The destination cannot be written, so the export ends in a failure receipt.
    fs::set_permissions(&destination, fs::Permissions::from_mode(0o555)).unwrap();
    {
        let dispatcher = JobDispatcher::<Kernel>::new();
        dispatcher
            .register(Arc::new(CrashesAfterAFailedReceiptWithACancelPending))
            .unwrap();
        let guard = state.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let crashed = catch_unwind(AssertUnwindSafe(|| {
            run_due(kernel, &dispatcher, "crashes-failed-receipt")
        }));
        assert!(crashed.is_err(), "the handler panicked");
        assert_eq!(
            kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap().state,
            JobState::Running
        );
        let history = kernel.backup_history().unwrap();
        assert_eq!(history.len(), 1);
        assert!(!history[0].verified, "the failed attempt has its receipt");
    }
    drop(state);

    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    {
        let guard = reopened.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        run_due(
            kernel,
            reopened.job_dispatcher().as_ref(),
            "recover-failed-receipt",
        );
        let row = kernel.durable_job(BACKUP_JOB_ID).unwrap().unwrap();
        assert_eq!(row.state, JobState::Failed, "never succeeded or cancelled");
        assert_eq!(row.last_outcome, Some(finance_kernel::JobOutcome::Failed));
        assert_eq!(
            row.last_error.as_deref(),
            Some(finance_kernel::SCHEDULED_BACKUP_FAILURE_REASON)
        );
        assert!(!row.cancel_requested);
        let item = kernel
            .money_inbox_list()
            .unwrap()
            .into_iter()
            .find(|item| item.item_kind == "job_failure")
            .expect("the failure is actionable in the Money Inbox");
        assert!(item.payload_json.contains("Could not create or verify"));
        assert!(!item.payload_json.contains(destination.to_str().unwrap()));
    }
    fs::set_permissions(&destination, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The contract for a cancel that lands while the backup export is running: the runner returns within
/// the SLA and nothing was committed. Each measurement starts before the step after its gate can run, so
/// every step before the commit, the first of the export and the seal included, is inside one of them.
#[test]
fn a_backup_cancelled_mid_export_stops_within_the_sla_and_commits_nothing() {
    let last = export_looks();
    for (index, gate) in gates_before_the_commit(last).enumerate() {
        let run = cancel_one_backup(gate, &format!("mid-{index}"));
        let to_terminal = run.to_terminal;
        run.assert_settled_as_gated(last);
        assert!(
            to_terminal < SLA,
            "{gate:?}: the cancelled run took {to_terminal:?} to return"
        );
    }
}

// ---- connector_refresh: the lock-releasing kind ---------------------------------------------

/// A provider whose fetch blocks until the test releases it.
struct BlockingProvider {
    inner: MockConnector,
    entered: AtomicBool,
    gate: (Mutex<bool>, Condvar),
}

impl ConnectorAdapter for BlockingProvider {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn display_name(&self) -> &'static str {
        self.inner.display_name()
    }
    fn version(&self) -> Version {
        self.inner.version()
    }
    fn capabilities(&self) -> CapabilitySet {
        self.inner.capabilities()
    }
    fn link(&self, input: &LinkInput) -> Result<LinkSession, ConnectorError> {
        self.inner.link(input)
    }
    fn fetch_accounts(&self, conn: &Connection) -> Result<Vec<ParsedAccount>, ConnectorError> {
        self.inner.fetch_accounts(conn)
    }
    fn fetch_transactions(
        &self,
        conn: &Connection,
        account: &str,
        since: Option<chrono::NaiveDate>,
    ) -> Result<Vec<ParsedRecord>, ConnectorError> {
        self.inner.fetch_transactions(conn, account, since)
    }
    fn fetch_balances(
        &self,
        conn: &Connection,
        account: &str,
    ) -> Result<Vec<ParsedBalance>, ConnectorError> {
        self.inner.fetch_balances(conn, account)
    }
    fn health(&self, conn: &Connection) -> Result<HealthStatus, ConnectorError> {
        self.inner.health(conn)
    }
    fn sync(
        &self,
        conn: &Connection,
        since: Option<chrono::NaiveDate>,
    ) -> Result<SyncBatch, ConnectorError> {
        self.entered.store(true, Ordering::SeqCst);
        let (lock, released) = &self.gate;
        let mut open = lock.lock().unwrap();
        // A deadline, so a fix that never lets the test release the provider (a mutated fetch that is
        // never polled) fails the suite instead of hanging it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !*open {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            open = released.wait_timeout(open, left).unwrap().0;
        }
        drop(open);
        self.inner.sync(conn, since)
    }
}

fn blocking() -> &'static BlockingProvider {
    static ADAPTER: OnceLock<BlockingProvider> = OnceLock::new();
    ADAPTER.get_or_init(|| BlockingProvider {
        inner: MockConnector::with_fixture().with_id("other"),
        entered: AtomicBool::new(false),
        gate: (Mutex::new(false), Condvar::new()),
    })
}

/// The blocking provider is one process-wide gate, so the cases that use it run one at a time and
/// each starts it closed.
fn serialize_blocking() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    let guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    blocking().entered.store(false, Ordering::SeqCst);
    *blocking().gate.0.lock().unwrap() = false;
    guard
}

fn resolve_blocking(_: &str) -> Option<&'static dyn ConnectorAdapter> {
    Some(blocking())
}

fn healthy() -> &'static MockConnector {
    static ADAPTER: OnceLock<MockConnector> = OnceLock::new();
    ADAPTER.get_or_init(|| MockConnector::with_fixture().with_id("other"))
}

fn resolve_healthy(_: &str) -> Option<&'static dyn ConnectorAdapter> {
    Some(healthy())
}

/// A provider that runs a hook inside its fetch, which a test uses to cancel at that instant.
type OnSync = Box<dyn Fn() + Send>;
static ON_SYNC: Mutex<Option<OnSync>> = Mutex::new(None);
/// When set, the cancelling provider answers its fetch with a provider error (after the hook).
static FAIL_FETCH: AtomicBool = AtomicBool::new(false);
static HOOK_SERIAL: Mutex<()> = Mutex::new(());

/// Holds the cancelling provider's hook and failure mode for one test and clears them after, so the
/// tests that use it run one at a time.
struct HookGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

fn hook_guard(hook: impl Fn() + Send + 'static, fail: bool) -> HookGuard {
    let guard = HOOK_SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *ON_SYNC.lock().unwrap() = Some(Box::new(hook));
    FAIL_FETCH.store(fail, Ordering::SeqCst);
    HookGuard(guard)
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        *ON_SYNC.lock().unwrap() = None;
        FAIL_FETCH.store(false, Ordering::SeqCst);
    }
}

/// The hook, then the failure when asked: what the cancelling provider does at either fetch.
fn fetch_hook() -> Result<(), ConnectorError> {
    if let Some(hook) = ON_SYNC.lock().unwrap().as_ref() {
        hook();
    }
    if FAIL_FETCH.load(Ordering::SeqCst) {
        return Err(ConnectorError::Provider("test failure".to_owned()));
    }
    Ok(())
}

struct CancellingProvider(MockConnector);

impl ConnectorAdapter for CancellingProvider {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn display_name(&self) -> &'static str {
        self.0.display_name()
    }
    fn version(&self) -> Version {
        self.0.version()
    }
    fn capabilities(&self) -> CapabilitySet {
        self.0.capabilities()
    }
    fn link(&self, input: &LinkInput) -> Result<LinkSession, ConnectorError> {
        self.0.link(input)
    }
    fn fetch_accounts(&self, conn: &Connection) -> Result<Vec<ParsedAccount>, ConnectorError> {
        fetch_hook()?;
        self.0.fetch_accounts(conn)
    }
    fn fetch_transactions(
        &self,
        conn: &Connection,
        account: &str,
        since: Option<chrono::NaiveDate>,
    ) -> Result<Vec<ParsedRecord>, ConnectorError> {
        self.0.fetch_transactions(conn, account, since)
    }
    fn fetch_balances(
        &self,
        conn: &Connection,
        account: &str,
    ) -> Result<Vec<ParsedBalance>, ConnectorError> {
        self.0.fetch_balances(conn, account)
    }
    fn health(&self, conn: &Connection) -> Result<HealthStatus, ConnectorError> {
        self.0.health(conn)
    }
    fn sync(
        &self,
        conn: &Connection,
        since: Option<chrono::NaiveDate>,
    ) -> Result<SyncBatch, ConnectorError> {
        fetch_hook()?;
        self.0.sync(conn, since)
    }
}

fn resolve_cancelling(_: &str) -> Option<&'static dyn ConnectorAdapter> {
    static ADAPTER: OnceLock<CancellingProvider> = OnceLock::new();
    Some(ADAPTER.get_or_init(|| CancellingProvider(MockConnector::with_fixture().with_id("other"))))
}

fn open_state() -> (TempDir, AppState) {
    let dir = TempDir::new().expect("temp dir");
    let mut controller = VaultController::open(dir.path().join("vault.db"));
    controller
        .create(PASSWORD.as_bytes())
        .expect("create vault");
    (dir, AppState::new(controller))
}

/// Link a connection and map its checking account, as a user would. Returns the connection id.
fn linked(state: &AppState) -> Uuid {
    linked_with_account(state).0
}

/// [`linked`], and the id of the account its feed is mapped to.
fn linked_with_account(state: &AppState) -> (Uuid, String) {
    let connection_id = connector_link_impl(
        state,
        healthy(),
        ConnectorLinkInput {
            adapter_id: "other".to_owned(),
            setup_token: "mock-setup-token".to_owned(),
        },
    )
    .expect("link")
    .connection_id;
    let account = create_account_impl(
        state,
        CreateAccountInput {
            name: "Checking".to_owned(),
            cashflow_role: CashflowRoleDto::LiquidCash,
            currency: "USD".to_owned(),
            flags: Some(AccountFlagsDto {
                retirement: false,
                tax_advantaged: false,
                joint: false,
                business: false,
            }),
            opening_balance: None,
            subtype: None,
            idempotency_key: String::new(),
        },
    )
    .expect("account")
    .account_id;
    connector_set_account_link_impl(
        state,
        ConnectorSetAccountLinkInput {
            connection_id: connection_id.clone(),
            external_id: "mock-acct-checking".to_owned(),
            account_id: Some(account.clone()),
            allow_shared_feed: false,
        },
    )
    .expect("map");
    (Uuid::parse_str(&connection_id).unwrap(), account)
}

fn job_state(state: &AppState, connection: Uuid) -> JobState {
    state
        .lock_controller()
        .unwrap()
        .kernel()
        .unwrap()
        .durable_job(refresh_job_id(connection))
        .unwrap()
        .expect("the connection's refresh job")
        .state
}

fn cancel(state: &AppState, connection: Uuid) -> (bool, Duration) {
    let requested_at = Instant::now();
    let accepted = state
        .lock_controller()
        .unwrap()
        .kernel()
        .unwrap()
        .cancel_job(refresh_job_id(connection))
        .unwrap();
    (accepted, requested_at.elapsed())
}

fn sweep(
    state: &AppState,
    resolve: app_lib::ipc::commands::ConnectorResolver,
    window: &str,
) -> RefreshSweepReport {
    run_due_connector_refresh(state, resolve, window, &FixedClock(Utc::now())).expect("sweep")
}

fn transaction_count(state: &AppState) -> usize {
    transaction_list_impl(state).expect("transactions").len()
}

#[test]
fn a_queued_connector_refresh_cancelled_before_the_sweep_never_fetches() {
    let (_dir, state) = open_state();
    let connection = linked(&state);

    let (accepted, _) = cancel(&state, connection);
    assert!(accepted);
    assert_eq!(job_state(&state, connection), JobState::Cancelled);

    let report = sweep(&state, resolve_healthy, "w1");
    assert_eq!(report, RefreshSweepReport::default(), "nothing was claimed");
    assert_eq!(transaction_count(&state), 0, "nothing was imported");
}

/// Everything a refresh may change on a connection besides the imported rows, so a cancelled run
/// can be shown to change none of it.
#[derive(Debug, PartialEq, Eq)]
struct ConnectionSnapshot {
    last_synced_at: Option<String>,
    last_error: Option<String>,
    attention: Option<String>,
    watermarks: Vec<Option<String>>,
}

fn snapshot(state: &AppState, connection: Uuid) -> ConnectionSnapshot {
    let controller = state.lock_controller().unwrap();
    let kernel = controller.kernel().unwrap();
    let row = kernel
        .connector_connections()
        .unwrap()
        .into_iter()
        .find(|row| row.id == connection)
        .expect("the connection");
    ConnectionSnapshot {
        last_synced_at: row.last_synced_at,
        last_error: row.last_error,
        attention: row.attention,
        watermarks: kernel
            .connector_links(connection)
            .unwrap()
            .into_iter()
            .map(|link| link.last_synced_on)
            .collect(),
    }
}

/// Give the connection a re-authentication notice, which a healthy refresh would clear.
fn set_notice(state: &AppState, connection: Uuid) {
    let notice = encode(&[AttentionEntry {
        kind: AttentionKind::ReauthInstitution,
        institution: Some("Example Bank".to_owned()),
    }]);
    state
        .lock_controller()
        .unwrap()
        .kernel()
        .unwrap()
        .set_connector_attention(connection, &notice)
        .unwrap();
}

/// What a cancel during the provider fetch left behind.
struct FetchCancel {
    /// How long the cancel request took (the vault lock is released during a fetch).
    request: Duration,
    /// How long the sweep took to return after the request, with the provider released after
    /// `release_after`.
    to_return: Duration,
    report: RefreshSweepReport,
    imported: usize,
    state: JobState,
    before: ConnectionSnapshot,
    after: ConnectionSnapshot,
    dir: TempDir,
    app: AppState,
    connection: Uuid,
}

/// A cancel during the provider fetch, with the vault lock released, as production runs it. The
/// provider is released `release_after` after the request (a test with no deadline would hang on
/// a fix that makes the fetch stop early, so the release is on a timer). The returned snapshot is
/// taken once the provider has been released, so a late result that reached the commit would show.
fn cancel_during_fetch(window: &str, release_after: Duration) -> FetchCancel {
    let _gate = serialize_blocking();
    let (dir, app) = open_state();
    let connection = linked(&app);
    set_notice(&app, connection);
    let before = snapshot(&app, connection);
    let mut request = Duration::ZERO;
    let mut to_return = Duration::ZERO;
    let mut report = RefreshSweepReport::default();
    thread::scope(|scope| {
        let state = &app;
        let refresh = scope.spawn(move || sweep(state, resolve_blocking, window));
        while !blocking().entered.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        let (accepted, took) = cancel(&app, connection);
        assert!(accepted, "a running job accepts the request");
        request = took;
        let requested_at = Instant::now();
        let release = scope.spawn(move || {
            thread::sleep(release_after);
            let (lock, released) = &blocking().gate;
            *lock.lock().unwrap() = true;
            released.notify_all();
        });
        report = refresh.join().expect("sweep joins");
        to_return = requested_at.elapsed();
        release.join().expect("release joins");
        assert_eq!(report.failed, 0, "{report:?}");
    });
    // The abandoned fetch ends on its own thread; wait until it has released the sync slot.
    wait_for_sync_slot(&app, connection);
    let imported = transaction_count(&app);
    let state = job_state(&app, connection);
    let after = snapshot(&app, connection);
    FetchCancel {
        request,
        to_return,
        report,
        imported,
        state,
        before,
        after,
        dir,
        app,
        connection,
    }
}

/// Block until the connection's sync slot can be claimed (an abandoned fetch has ended).
fn wait_for_sync_slot(app: &AppState, connection: Uuid) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app.claim_connector_sync(connection) {
        assert!(
            Instant::now() < deadline,
            "the sync slot was never released"
        );
        thread::sleep(Duration::from_millis(5));
    }
    app.release_connector_sync(connection);
}

#[test]
fn a_connector_refresh_cancelled_mid_fetch_is_accepted_all_or_nothing_and_durable() {
    // The control: the same refresh, never cancelled, imports the full fixture.
    let (_control_dir, control) = open_state();
    linked(&control);
    sweep(&control, resolve_healthy, "control");
    let full = transaction_count(&control);
    assert!(full > 0, "the fixture imports something");

    let cancelled = cancel_during_fetch("w1", Duration::from_millis(50));
    assert!(
        cancelled.imported == 0 || cancelled.imported == full,
        "a partial import: {} of {full}",
        cancelled.imported
    );

    // Durable: close and reopen, and the job row, and the data, are exactly as they were.
    let FetchCancel {
        dir,
        app,
        connection,
        state: before,
        imported,
        ..
    } = cancelled;
    let path = dir.path().join("vault.db");
    drop(app);
    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    assert_eq!(
        job_state(&reopened, connection),
        before,
        "the checkpoint is durable"
    );
    assert_eq!(
        transaction_count(&reopened),
        imported,
        "the reopen changed no data"
    );
}

#[test]
#[ignore = "absolute latency SLA; run by hand, one at a time: cargo test --test job_cancellation -- --ignored --exact --test-threads=1 <name> (parallel runs contend for the vault and miss the bound)"]
fn connector_refresh_cancel_request_is_under_the_sla() {
    let cancelled = cancel_during_fetch("perf", Duration::from_millis(50));
    assert!(
        cancelled.request < SLA,
        "the cancel request during a fetch took {:?}",
        cancelled.request
    );
}

/// The contract for a cancel that lands during a slow fetch: the cancellation reaches the fetch,
/// the sweep returns within the SLA without waiting for the provider, the job is recorded as
/// cancelled and committed nothing, and the provider's late result (released 3 s after the cancel)
/// never reaches the commit.
#[test]
fn a_connector_refresh_cancelled_mid_fetch_stops_within_the_sla_and_commits_nothing() {
    let cancelled = cancel_during_fetch("slow", Duration::from_secs(3));
    assert!(
        cancelled.to_return < SLA,
        "the sweep took {:?} to return after the cancel",
        cancelled.to_return
    );
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(cancelled.report.cancelled, 1, "{:?}", cancelled.report);
    assert_eq!(cancelled.report.refreshed, 0, "{:?}", cancelled.report);
    assert_eq!(cancelled.imported, 0, "no row was imported");
    assert_eq!(
        cancelled.after, cancelled.before,
        "the last-refreshed stamp, the cursors and the re-authentication notice are unchanged"
    );
    assert!(
        cancelled.before.attention.is_some() && cancelled.before.last_synced_at.is_none(),
        "the snapshot would have shown a refresh: a healthy one clears the notice and stamps the time"
    );
}

/// The same release timing with no cancel, as the control for "a late result never commits": an
/// uncancelled refresh of the same blocking provider imports the fixture and clears the notice.
#[test]
fn the_uncancelled_control_commits_and_changes_what_the_cancelled_run_must_not() {
    let _gate = serialize_blocking();
    let (_dir, app) = open_state();
    let connection = linked(&app);
    set_notice(&app, connection);
    let before = snapshot(&app, connection);
    *blocking().gate.0.lock().unwrap() = true;
    let report = sweep(&app, resolve_blocking, "control");
    assert_eq!(report.refreshed, 1, "{report:?}");
    assert!(transaction_count(&app) > 0);
    let after = snapshot(&app, connection);
    assert_ne!(after.last_synced_at, before.last_synced_at);
    assert_ne!(after.attention, before.attention);
    assert_eq!(job_state(&app, connection), JobState::Succeeded);
}

#[test]
fn an_abandoned_fetch_keeps_the_connections_sync_slot_until_it_ends() {
    let _gate = serialize_blocking();
    let (_dir, app) = open_state();
    let connection = linked(&app);
    thread::scope(|scope| {
        let state = &app;
        let refresh = scope.spawn(move || sweep(state, resolve_blocking, "slot"));
        while !blocking().entered.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            !app.claim_connector_sync(connection),
            "the running refresh holds the slot"
        );
        assert!(cancel(&app, connection).0);
        let report = refresh.join().expect("sweep joins");
        assert_eq!(report.cancelled, 1, "{report:?}");
        // The sweep has returned and the job is cancelled, but the provider call is still in
        // flight: one sync per connection means a second walk must not start.
        assert!(
            !app.claim_connector_sync(connection),
            "the abandoned fetch still holds the slot"
        );
        let (lock, released) = &blocking().gate;
        *lock.lock().unwrap() = true;
        released.notify_all();
    });
    wait_for_sync_slot(&app, connection);
    assert_eq!(transaction_count(&app), 0, "the late result was dropped");
}

/// A cancel that lands exactly as the provider returns: the request is decided in the section
/// that commits, so nothing is written and the job is cancelled.
#[test]
fn a_cancel_that_lands_as_the_fetch_returns_commits_nothing() {
    let (_dir, app) = open_state();
    let app: &'static AppState = Box::leak(Box::new(app));
    let connection = linked(app);
    set_notice(app, connection);
    let before = snapshot(app, connection);
    let _hook = hook_guard(move || assert!(cancel(app, connection).0), false);
    let report = sweep(app, resolve_cancelling, "as-it-returns");

    assert_eq!(report.cancelled, 1, "{report:?}");
    assert_eq!(job_state(app, connection), JobState::Cancelled);
    assert_eq!(transaction_count(app), 0);
    assert_eq!(snapshot(app, connection), before);
}

/// Link a connection and leave every account unmapped, so a refresh takes the discovery path.
fn linked_unmapped(state: &AppState) -> Uuid {
    let id = connector_link_impl(
        state,
        healthy(),
        ConnectorLinkInput {
            adapter_id: "other".to_owned(),
            setup_token: "mock-setup-token".to_owned(),
        },
    )
    .expect("link")
    .connection_id;
    Uuid::parse_str(&id).unwrap()
}

/// The discovery path (a connection with nothing mapped yet) has its own commit: it upserts the
/// provider's accounts as links and clears the connection's error and re-authentication notice. A
/// cancel that lands as the discovery fetch returns must stop it there, inside the commit section,
/// exactly as the main sync does. (Linking already discovered the accounts, so the notice, which a
/// discovery clears, is what shows a write.)
#[test]
fn a_cancel_that_lands_as_the_discovery_fetch_returns_writes_nothing() {
    let (_dir, app) = open_state();
    let app: &'static AppState = Box::leak(Box::new(app));
    let connection = linked_unmapped(app);
    set_notice(app, connection);
    let before = snapshot(app, connection);
    assert!(before.attention.is_some());
    {
        let _hook = hook_guard(move || assert!(cancel(app, connection).0), false);
        let report = sweep(app, resolve_cancelling, "discovery-cancel");
        assert_eq!(report.cancelled, 1, "{report:?}");
    }
    assert_eq!(job_state(app, connection), JobState::Cancelled);
    assert_eq!(
        snapshot(app, connection),
        before,
        "discovery wrote (cleared the notice) after the cancel"
    );

    // The control: the same discovery, never cancelled, clears the notice.
    let (_control_dir, control) = open_state();
    let control_connection = linked_unmapped(&control);
    set_notice(&control, control_connection);
    let _hook = hook_guard(|| {}, false);
    let report = sweep(&control, resolve_cancelling, "discovery-control");
    assert_eq!(report.refreshed, 1, "{report:?}");
    assert_eq!(snapshot(&control, control_connection).attention, None);
}

/// A provider that fails after the cancel: nothing may be recorded (no error on the connection, no
/// change to the notice), because the job is cancelled. Run for both fetch sites, with a control
/// that shows the same failure IS recorded when nobody cancelled.
fn a_cancel_before_a_provider_failure_is_recorded(unmapped: bool) {
    let (_dir, app) = open_state();
    let app: &'static AppState = Box::leak(Box::new(app));
    let connection = if unmapped {
        linked_unmapped(app)
    } else {
        linked(app)
    };
    set_notice(app, connection);
    let before = snapshot(app, connection);
    {
        let _hook = hook_guard(move || assert!(cancel(app, connection).0), true);
        let report = sweep(app, resolve_cancelling, "error-cancel");
        assert_eq!(report.cancelled, 1, "unmapped={unmapped}: {report:?}");
    }
    assert_eq!(job_state(app, connection), JobState::Cancelled);
    assert_eq!(
        snapshot(app, connection),
        before,
        "unmapped={unmapped}: the failure was recorded on a cancelled run"
    );
    assert_eq!(before.last_error, None);

    let (_control_dir, control) = open_state();
    let control_connection = if unmapped {
        linked_unmapped(&control)
    } else {
        linked(&control)
    };
    let _hook = hook_guard(|| {}, true);
    sweep(&control, resolve_cancelling, "error-control");
    assert!(
        snapshot(&control, control_connection).last_error.is_some(),
        "unmapped={unmapped}: the control's failure was not recorded"
    );
}

#[test]
fn a_cancel_before_a_sync_failure_is_recorded_leaves_health_and_notice_untouched() {
    a_cancel_before_a_provider_failure_is_recorded(false);
}

#[test]
fn a_cancel_before_a_discovery_failure_is_recorded_leaves_health_and_notice_untouched() {
    a_cancel_before_a_provider_failure_is_recorded(true);
}

/// A cancel that lands after the commit and before the job's outcome is recorded is too late: the
/// refresh's rows are in, so the job says it succeeded.
#[test]
fn a_cancel_after_the_commit_leaves_the_job_succeeded() {
    let (_dir, app) = open_state();
    let connection = linked(&app);
    let (_control_dir, control) = open_state();
    linked(&control);
    sweep(&control, resolve_healthy, "control");
    let full = transaction_count(&control);

    let accepted = std::sync::atomic::AtomicBool::new(false);
    let report = run_due_connector_refresh_observed(
        &app,
        resolve_healthy,
        "after-commit",
        &FixedClock(Utc::now()),
        &|_| {
            accepted.store(cancel(&app, connection).0, Ordering::SeqCst);
        },
    )
    .expect("sweep");

    assert!(accepted.load(Ordering::SeqCst), "the cancel was accepted");
    assert_eq!((report.refreshed, report.cancelled), (1, 0), "{report:?}");
    assert_eq!(job_state(&app, connection), JobState::Succeeded);
    assert_eq!(transaction_count(&app), full, "the whole batch is in");
    assert!(
        !job_cancel_pending(&app, connection),
        "the late request is cleared"
    );
}

fn job_cancel_pending(state: &AppState, connection: Uuid) -> bool {
    state
        .lock_controller()
        .unwrap()
        .kernel()
        .unwrap()
        .job_cancellation_requested(refresh_job_id(connection))
        .unwrap()
}

/// personal-cfo-g3m.31: a crash after the commit WITH a cancel request pending. The import's first
/// write carries the job's commit marker, so recovery records a success instead of `Cancelled`
/// although the batch is imported.
#[test]
fn a_crash_after_the_commit_with_a_cancel_pending_is_not_recorded_as_cancelled() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("vault.db");
    let mut controller = VaultController::open(&path);
    controller
        .create(PASSWORD.as_bytes())
        .expect("create vault");
    let app = AppState::new(controller);
    let connection = linked(&app);

    // The refresh commits, a cancel request arrives, and the process dies before the outcome.
    let crashed = catch_unwind(AssertUnwindSafe(|| {
        run_due_connector_refresh_observed(
            &app,
            resolve_healthy,
            "crashes-with-cancel",
            &FixedClock(Utc::now()),
            &|_| {
                assert!(cancel(&app, connection).0);
                panic!("the process died here");
            },
        )
    }));
    assert!(crashed.is_err());
    let imported = transaction_count(&app);
    assert!(imported > 0, "the refresh committed before the crash");
    drop(app);

    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    {
        let guard = reopened.lock_controller().unwrap();
        run_due(
            guard.kernel().unwrap(),
            reopened.job_dispatcher().as_ref(),
            "recover-with-cancel",
        );
    }
    assert_eq!(
        transaction_count(&reopened),
        imported,
        "the rows are still there"
    );
    assert_ne!(
        job_state(&reopened, connection),
        JobState::Cancelled,
        "recovery recorded a cancelled job whose batch is imported"
    );
}

/// personal-cfo-g3m.31, case (b) for the connector kind. The refresh's first durable write is its
/// source batch, dispatched with the job's commit marker (`ingest_sync_batch_for_job`); the rest of the
/// commit section can then fail inside DohFlow (the later writes are separate transactions) and a cancel
/// request can land before the outcome. This drives the kind's real claim, its marked first write and
/// its real finish path with an internal failure: the job is recorded as failed, not cancelled. Without
/// the marker the same sequence is still `Cancelled` (the last assertion).
#[test]
fn a_refresh_that_failed_after_its_first_write_with_a_cancel_pending_is_recorded_failed() {
    use finance_kernel::{
        ActorType, CommandEnvelope, CommandMeta, CreateSourceBatch, JobFailure, SourceBatchId,
    };
    for (marked, expected) in [(true, JobState::Queued), (false, JobState::Cancelled)] {
        let (_dir, app) = open_state();
        let connection = linked(&app);
        let job_id = refresh_job_id(connection);
        let clock = FixedClock(Utc::now());
        let guard = app.lock_controller().unwrap();
        let kernel = guard.kernel().unwrap();
        let (claimed, _) = kernel
            .claim_due_jobs_of_kind(CONNECTOR_REFRESH_JOB_KIND, clock.now(), "w", &clock)
            .unwrap();
        assert_eq!(claimed.len(), 1);
        if marked {
            let create = CreateSourceBatch::new(
                SourceBatchId::new(),
                "other".to_owned(),
                Some("Other sync".to_owned()),
                None,
                Some("1.0.0".to_owned()),
            )
            .with_connector_connection(connection);
            let meta = CommandMeta {
                command_id: Uuid::now_v7(),
                correlation_id: Uuid::now_v7(),
                causation_id: None,
                actor_type: ActorType::User,
                actor_id: "tester".to_owned(),
                idempotency_key: Uuid::new_v4().to_string(),
                issued_at: finance_kernel::IssuedAt::now(),
            };
            kernel
                .dispatch_marking_job(CommandEnvelope::new(meta, create), job_id)
                .unwrap();
        }
        assert!(kernel.cancel_job(job_id).unwrap(), "the cancel is accepted");
        let report = kernel
            .finish_claimed_job(
                &claimed[0],
                JobExecution::Failed(JobFailure::retryable("the refresh could not be saved")),
                &clock,
            )
            .unwrap();
        let row = kernel.durable_job(job_id).unwrap().unwrap();
        assert_eq!(row.state, expected, "marker set: {marked}; {report:?}");
        if marked {
            assert_eq!(
                row.last_outcome,
                Some(finance_kernel::JobOutcome::Failed),
                "recorded as the failure it was"
            );
            assert_eq!((report.failed, report.cancelled), (1, 0));
        }
    }
}

/// A crash between the commit and the terminal write leaves the job `running`. Recovery requeues
/// it; the re-run is skipped while the committed refresh is recent, and when it does run again
/// (past the cadence) the dedupe imports nothing twice. Never cancelled.
#[test]
fn a_crash_between_the_commit_and_the_outcome_recovers_without_a_duplicate_import() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("vault.db");
    let mut controller = VaultController::open(&path);
    controller
        .create(PASSWORD.as_bytes())
        .expect("create vault");
    let app = AppState::new(controller);
    let connection = linked(&app);

    // The process dies after the refresh committed and before the job's outcome was written.
    let crashed = catch_unwind(AssertUnwindSafe(|| {
        run_due_connector_refresh_observed(
            &app,
            resolve_healthy,
            "crashes",
            &FixedClock(Utc::now()),
            &|_| panic!("the process died here"),
        )
    }));
    assert!(crashed.is_err());
    let imported = transaction_count(&app);
    assert!(imported > 0, "the refresh committed before the crash");
    assert_eq!(job_state(&app, connection), JobState::Running);
    drop(app);

    // Reopen. The main sweep's recovery requeues the interrupted job.
    let reopened = AppState::new(VaultController::open(&path));
    unlock_vault_impl(&reopened, PASSWORD.to_owned()).expect("unlock reopened vault");
    {
        let guard = reopened.lock_controller().unwrap();
        run_due(
            guard.kernel().unwrap(),
            reopened.job_dispatcher().as_ref(),
            "recover",
        );
    }
    assert_eq!(job_state(&reopened, connection), JobState::Queued);

    // The next sweep, a day later: the dedupe makes the re-run import nothing a second time.
    let report = run_due_connector_refresh(
        &reopened,
        resolve_healthy,
        "after-recovery",
        &FixedClock(Utc::now() + ChronoDuration::hours(25)),
    )
    .expect("sweep");
    assert_eq!(report.refreshed, 1, "{report:?}");
    assert_eq!(report.cancelled, 0);
    assert_eq!(
        transaction_count(&reopened),
        imported,
        "nothing imported twice"
    );
    assert_eq!(job_state(&reopened, connection), JobState::Succeeded);
}

#[test]
fn the_p99_helper_is_the_slowest_of_fewer_than_a_hundred_samples() {
    let samples: Vec<Duration> = (1..=24).map(Duration::from_millis).collect();
    assert_eq!(p99(&samples), Duration::from_millis(24));
    assert_eq!(p99(&[Duration::from_millis(7)]), Duration::from_millis(7));
    let hundred: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
    assert_eq!(p99(&hundred), Duration::from_millis(99));
}
