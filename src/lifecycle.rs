use crate::{
    model::{
        extend_deadline, now_ms, Control, Launch, Mode, Reason, Record, Reply, State, Transport,
    },
    store::{unclaimed_startup, RetentionGuard, Store},
};
use anyhow::{bail, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{FileExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(25);
const ALREADY_STOPPING: &str = "job is already stopping";

/// The one byte a liveness pipe carries: an orderly stop request, written just
/// before the pipe is closed. `run --foreground` sends it to the keeper on an
/// ordinary signal; the keeper forwards it to the guardian, which records a
/// requested stop. A pipe that closes without it, because its writer was
/// killed or crashed, still means lost supervision.
const STOP_REQUEST: u8 = b'S';

fn detach(command: &mut Command) {
    // Only an async-signal-safe syscall is made between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

/// A post-spawn error must not abandon a process group. The keeper retains its
/// child leader until this guard is disarmed; the guardian is itself the leader.
struct CleanupOnDrop {
    pgid: u32,
    grace: Duration,
    armed: bool,
    kill_sent: bool,
}

impl CleanupOnDrop {
    fn new(pgid: u32, grace_ms: u64) -> Self {
        Self {
            pgid,
            grace: grace_duration(grace_ms),
            armed: true,
            kill_sent: false,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn kill_group(&mut self) -> Result<()> {
        signal_group(self.pgid, libc::SIGKILL)?;
        self.kill_sent = true;
        Ok(())
    }
}

impl Drop for CleanupOnDrop {
    fn drop(&mut self) {
        if self.armed {
            // Neither a failed state write nor a failed TERM may skip KILL.
            if !self.kill_sent {
                let _ = signal_group(self.pgid, libc::SIGTERM);
                thread::sleep(self.grace);
            }
            if let Err(error) = self.kill_group() {
                eprintln!("group cleanup could not be verified: {error:#}");
            }
        }
    }
}

fn internal(store: &Store, kind: &str, id: &str) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--state-dir"])
        .arg(&store.root)
        .args([kind, id]);
    let diagnostic = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(store.job(id)?.join("supervisor.log"))?;
    command.stdout(Stdio::null()).stderr(diagnostic);
    Ok(command)
}

/// The `run --foreground` side of a foreground job. The keeper is this
/// process's child and reads a liveness pipe from it: when this process exits
/// or ends the session, the keeper sees end-of-file and stops the job through
/// its normal anchored group cleanup. The keeper stays the only lifecycle
/// owner; this process never signals the job itself.
pub struct ForegroundSession {
    keeper: Child,
    liveness: Option<std::process::ChildStdin>,
    grace_ms: u64,
    finished: bool,
}

impl ForegroundSession {
    /// Whether the keeper has exited (and is now reaped).
    pub fn keeper_exited(&mut self) -> Result<bool> {
        if self.finished {
            return Ok(true);
        }
        let exited = self.keeper.try_wait()?.is_some();
        if exited {
            self.finished = true;
            self.liveness = None;
        }
        Ok(exited)
    }

    /// Bound for a requested end: the job's stop bound, the keeper's absence
    /// observation and slack for its final write.
    pub fn end_bound(&self) -> Duration {
        stop_bound(self.grace_ms) + Duration::from_secs(3)
    }

    /// Ask the keeper for an orderly stop, then end the session within
    /// `bound` as `end` does. The job then finishes as a requested stop rather
    /// than as lost supervision. The one-byte write cannot block on an
    /// otherwise empty pipe, and a keeper that has already gone is ignored.
    pub fn request_stop(&mut self, bound: Duration) -> bool {
        if let Some(pipe) = self.liveness.as_mut() {
            let _ = pipe.write_all(&[STOP_REQUEST]);
        }
        self.end(bound)
    }

    /// Close the liveness pipe and wait, within `bound`, for the keeper to
    /// finish the job. Returns whether the keeper exited in time.
    pub fn end(&mut self, bound: Duration) -> bool {
        self.liveness = None;
        let deadline = Instant::now() + bound;
        loop {
            match self.keeper_exited() {
                Ok(true) => return true,
                Ok(false) if Instant::now() < deadline => thread::sleep(TICK),
                _ => return false,
            }
        }
    }
}

impl Drop for ForegroundSession {
    fn drop(&mut self) {
        if !self.finished {
            let bound = self.end_bound();
            if !self.end(bound) {
                eprintln!(
                    "proclease: foreground supervisor did not finish within {}; \
                     inspect `proclease list` before retrying",
                    humantime::format_duration(bound)
                );
            }
        }
    }
}

enum Keeper {
    Detached(Child),
    Foreground(ForegroundSession),
}

/// Takes the held root launch lock after launch metadata is committed.
/// A foreground launch returns the session that holds the keeper's liveness
/// pipe; if startup fails, dropping that session ends the job (bounded).
pub fn start_keeper(
    store: &Store,
    id: &str,
    startup_token: &str,
    foreground: bool,
    launch_lock: File,
) -> Result<(Record, Option<ForegroundSession>)> {
    let spawned = internal(store, "__keeper", id).and_then(|mut command| {
        command.args(["--startup-token", startup_token]);
        command.stdin(if foreground {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        detach(&mut command);
        command.spawn().context("cannot start supervisor")
    });
    let keeper = match spawned {
        Ok(keeper) => keeper,
        Err(error) => {
            // No keeper process exists, so neither a guardian nor the command
            // can have started. Finish the committed record under the launch
            // lock; a retry then sees a failed launch rather than an unknown one.
            let finalized = store.record(id).and_then(|record| {
                record_unstarted_launch_failure(store, record, &format!("{error:#}"))
            });
            return match finalized {
                Ok(true) => Ok((store.record(id)?, None)),
                Ok(false) => Err(error.context(
                    "failed launch was not recorded: unexpected lifecycle state after failed supervisor spawn",
                )),
                Err(save) => {
                    Err(error.context(format!("failed launch was not recorded: {save:#}")))
                }
            };
        }
    };
    let keeper = if foreground {
        let mut keeper = keeper;
        let liveness = keeper.stdin.take();
        let grace_ms = store
            .launch(id)
            .map(|launch| launch.grace_ms.min(MAX_GRACE_MS))
            .unwrap_or(MAX_GRACE_MS);
        Keeper::Foreground(ForegroundSession {
            keeper,
            liveness,
            grace_ms,
            finished: false,
        })
    } else {
        Keeper::Detached(keeper)
    };
    finish_keeper_startup(store, id, keeper, launch_lock)
}

fn finish_keeper_startup(
    store: &Store,
    id: &str,
    mut keeper: Keeper,
    launch_lock: File,
) -> Result<(Record, Option<ForegroundSession>)> {
    let startup = wait_for_keeper_startup(store, id, || {
        Ok(match &mut keeper {
            Keeper::Foreground(session) => session
                .keeper_exited()?
                .then(|| "exit status unavailable".to_owned()),
            Keeper::Detached(child) => child.try_wait()?.map(|status| status.to_string()),
        })
    })
    .and_then(|()| store.record(id));
    // An error drops the foreground session and waits for the keeper. The
    // keeper collects history under the root lock before it can exit.
    drop(launch_lock);
    let record = startup?;
    let session = match keeper {
        Keeper::Foreground(session) => Some(session),
        Keeper::Detached(_) => None,
    };
    Ok((record, session))
}

/// Called under the launch lock when spawning the keeper failed or it was reaped.
fn record_unstarted_launch_failure(store: &Store, mut record: Record, error: &str) -> Result<bool> {
    if !unclaimed_startup(&record) {
        return Ok(false);
    }
    record.reason = Some(Reason::LaunchFailed);
    record.error = Some(error.to_owned());
    record.finish();
    store.save(&record)?;
    Ok(true)
}

fn wait_for_keeper_startup(
    store: &Store,
    id: &str,
    mut keeper_exit: impl FnMut() -> Result<Option<String>>,
) -> Result<()> {
    let started = Instant::now();
    loop {
        if store.record(id)?.state != State::Starting {
            return Ok(());
        }
        if let Some(status) = keeper_exit()? {
            // The keeper can save a guardian spawn failure after our first
            // read but before exiting. Let run report the saved job record.
            let record = store.record(id)?;
            if record.state != State::Starting {
                return Ok(());
            }
            let error = format!("supervisor exited during startup: {status}");
            // The keeper saves its PID before spawning a guardian. Its reaped
            // exit and a record with no PIDs prove the service never started.
            if record_unstarted_launch_failure(store, record, &error)
                .with_context(|| format!("{error}; failed launch was not recorded"))?
            {
                return Ok(());
            }
            bail!("{error}");
        }
        if started.elapsed() > Duration::from_secs(5) {
            bail!("supervisor startup timed out; inspect job {id} before retrying");
        }
        thread::sleep(TICK);
    }
}

fn child_exited_without_reaping(child: &Child) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // Keep the session leader unreaped until its group is killed. This prevents
    // its numeric ID being reused between checking and signalling the group.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error.into());
    }
    // Darwin can set si_signo even when WNOHANG reports no exited child.
    // POSIX defines si_pid == 0 as the no-event discriminator.
    Ok(unsafe { info.si_pid() } == child.id() as i32)
}

fn signal_group(pid: u32, signal: i32) -> Result<()> {
    if pid <= 1 {
        bail!("refusing invalid process group");
    }
    let result = unsafe { libc::kill(-(pid as i32), signal) };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EPERM)
            && matches!(crate::platform::group_has_live_members(pid), Ok(false))
        {
            return Ok(());
        }
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error.into());
        }
    }
    Ok(())
}

/// How long the keeper observes a reaped guardian's group for absence. This
/// lets orphaned zombies be reaped by their new parent; it never delays the
/// final record by more than this bound.
const POST_REAP_OBSERVATION: Duration = Duration::from_millis(200);

/// Whether `probe` reports the group absent (`Ok(false)`) within `bound`.
/// Live members are re-observed until the bound; a probe error, or members
/// still present at the bound, is never treated as absence. Observation only:
/// the caller must not signal a group whose leader has been reaped, and the
/// platform probe sends no signal (Linux uses signal 0, an existence check).
fn group_observed_absent(mut probe: impl FnMut() -> Result<bool>, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    loop {
        match probe() {
            Ok(false) => return true,
            Ok(true) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => return false,
        }
    }
}

pub fn keeper(store: &Store, id: &str, startup_token: Option<&str>) -> Result<()> {
    let startup_gate = store.lock_keeper_startup(id, startup_token)?;
    let launch = store.launch(id)?;
    let mut record = store.record(id)?;
    if startup_gate.is_some() && !unclaimed_startup(&record) {
        bail!("startup reservation was already claimed for job {id}");
    }
    record.keeper_pid = std::process::id();
    // Saved with the first PID so observers can tell whether these numbers
    // belong to their own PID space. The guardian is this keeper's child.
    record.pid_context = crate::platform::pid_context().map(str::to_owned);
    if let Some(context) = crate::platform::boot_context() {
        record.machine_context = Some(context.machine.clone());
        record.boot_context = Some(context.boot.clone());
    }
    store.save(&record)?;
    drop(startup_gate);
    // A foreground keeper's stdin is the `run --foreground` liveness pipe.
    // End-of-file means that session ended, however it ended.
    let foreground = launch.mode == Mode::Foreground;
    let frontend_gone = Arc::new(AtomicBool::new(false));
    // Set before `frontend_gone` when the session ends with a stop request.
    let stop_requested = Arc::new(AtomicBool::new(false));
    if foreground {
        let (gone, stop) = (frontend_gone.clone(), stop_requested.clone());
        thread::spawn(move || {
            let mut byte = [0u8; 1];
            loop {
                match std::io::stdin().read(&mut byte) {
                    Ok(1..) => {
                        if byte[0] == STOP_REQUEST {
                            stop.store(true, Ordering::SeqCst);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    _ => {
                        gone.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            }
        });
    }
    let mut command = internal(store, "__guard", id)?;
    command.stdin(Stdio::piped());
    detach(&mut command);
    let mut guardian = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            record.reason = Some(Reason::LaunchFailed);
            record.error = Some(error.to_string());
            record.finish();
            store.save(&record)?;
            return Err(error.into());
        }
    };
    let mut cleanup = CleanupOnDrop::new(guardian.id(), launch.grace_ms);
    // The pipe stays open for this scope. If the keeper is killed, EOF tells
    // the guardian to shut down; it never waits indefinitely for a dead parent.
    let mut liveness = Some(
        guardian
            .stdin
            .take()
            .context("missing guardian liveness pipe")?,
    );
    // After the foreground session ends, closing the guardian's pipe starts
    // its ordinary TERM -> grace -> KILL shutdown. If the guardian has not
    // exited within the stop bound, its group (anchored by this unreaped
    // child) is killed here.
    let mut force_at: Option<Instant> = None;
    loop {
        if child_exited_without_reaping(&guardian)? {
            break;
        }
        if frontend_gone.load(Ordering::SeqCst) {
            if let Some(mut pipe) = liveness.take() {
                // Forward an orderly stop before closing; a guardian that
                // has already exited is ignored.
                if stop_requested.load(Ordering::SeqCst) {
                    let _ = pipe.write_all(&[STOP_REQUEST]);
                }
                drop(pipe);
                force_at = Some(Instant::now() + stop_bound(launch.grace_ms));
            } else if force_at.is_some_and(|at| Instant::now() >= at) {
                force_at = None;
                cleanup.kill_group()?;
            }
        }
        thread::sleep(TICK);
    }
    record = store.record(id)?;
    finish_guardian_group(store, &mut record, &mut cleanup)?;
    guardian.wait()?;
    record.logs_truncated |= store.capture_truncated(id)?;
    if foreground
        && frontend_gone.load(Ordering::SeqCst)
        && record.reason == Some(Reason::SupervisionLost)
        && record.error.is_none()
    {
        record.error = Some(
            "foreground session ended before the job finished; group cleanup enforced by keeper"
                .into(),
        );
    }
    if record.state.active() {
        record.finish();
    }
    drop(liveness);
    // The endpoint is removed before the final write, so no finalized record
    // is ever paired with a socket or control lock this job still owns.
    let dir = store.job(id)?;
    let _ = std::fs::remove_file(dir.join("ctl.sock"));
    crate::filectl::remove(&dir);
    // The group was killed and its leader reaped above, so no lifecycle writer
    // other than this keeper remains. That alone does not prove the group is
    // gone: a descendant in uninterruptible sleep can outlive the leader with
    // SIGKILL pending. The marker therefore also requires observing the group
    // absent. The observation sends no signal, and a live, reused or
    // uncertain group simply leaves the marker false; the record is still
    // saved and retention falls back to its conservative absence checks. A
    // terminal state written by the guardian alone never carries the marker.
    let pgid = guardian.id();
    record.finalized_by_keeper = group_observed_absent(
        || crate::platform::group_has_live_members(pgid),
        POST_REAP_OBSERVATION,
    );
    store.save(&record)?;
    // Final state and socket cleanup are complete. Collection may now include
    // this job even though this keeper has not returned yet.
    match store.prune(false, Some(id)) {
        Ok(report) => {
            for warning in report.warnings {
                eprintln!("history cleanup: {warning}");
            }
        }
        Err(error) => eprintln!("history cleanup deferred: {error:#}"),
    }
    Ok(())
}

/// Finish group cleanup while the guardian is still an unreaped child.
fn finish_guardian_group(
    store: &Store,
    record: &mut Record,
    cleanup: &mut CleanupOnDrop,
) -> Result<()> {
    if record.state != State::Stopping && record.state.active() {
        record.reason = Some(Reason::SupervisionLost);
        record.state = State::Stopping;
        record.error =
            Some("guardian exited unexpectedly; group cleanup enforced by keeper".into());
        store.save(record)?;
        if !cleanup.kill_sent {
            signal_group(cleanup.pgid, libc::SIGTERM)?;
            thread::sleep(cleanup.grace);
        }
    }
    cleanup.kill_group()?;
    // Never signal this numeric group after its leader has been reaped.
    cleanup.disarm();
    Ok(())
}

struct LogSink {
    file: File,
    written: u64,
    limit: u64,
}

/// Copy one output stream into the bounded capture. The returned thread
/// finishes at end-of-file or on a capture failure.
fn pump(
    mut reader: impl Read + Send + 'static,
    sink: Arc<Mutex<LogSink>>,
    truncated: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    capture_marker: Arc<File>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            let size = match reader.read(&mut buffer) {
                Ok(0) => return,
                Ok(size) => size,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    failed.store(true, Ordering::Relaxed);
                    return;
                }
            };
            let mut sink = match sink.lock() {
                Ok(sink) => sink,
                Err(_) => {
                    failed.store(true, Ordering::Relaxed);
                    return;
                }
            };
            let writable = size.min(sink.limit.saturating_sub(sink.written) as usize);
            if writable < size && !truncated.load(Ordering::Relaxed) {
                // The marker is opened before service launch, so a shutdown
                // handler can disclose discarded output even after the final
                // lifecycle snapshot, or when the directory becomes unwritable.
                truncated.store(true, Ordering::Relaxed);
                if capture_marker.write_at(b"1", 0).is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
            }
            if sink.file.write_all(&buffer[..writable]).is_err() {
                failed.store(true, Ordering::Relaxed);
                return;
            }
            sink.written += writable as u64;
        }
    })
}

fn read_control(stream: &mut UnixStream, deadline: Instant) -> Result<Option<Control>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 512];
    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(size) => {
                bytes.extend_from_slice(&chunk[..size]);
                if let Some(end) = bytes.iter().position(|&byte| byte == b'\n') {
                    if end > 4096 {
                        bail!("control request exceeds 4096 bytes");
                    }
                    return Ok(Some(serde_json::from_slice(&bytes[..end])?));
                }
                if bytes.len() > 4096 {
                    bail!("control request exceeds 4096 bytes");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1))
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

fn write_reply(stream: &mut UnixStream, reply: &Reply, deadline: Instant) {
    let Ok(mut bytes) = serde_json::to_vec(reply) else {
        return;
    };
    bytes.push(b'\n');
    let mut written = 0;
    while written < bytes.len() && Instant::now() < deadline {
        match stream.write(&bytes[written..]) {
            Ok(0) => return,
            Ok(size) => written += size,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1))
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

/// Apply one control action as the guardian, the only writer while running.
/// The same rules serve both transports.
fn apply_control(record: &mut Record, store: &Store, request: Control) -> Result<Reply> {
    let result: Result<()> = match request {
        Control::Stop if record.state == State::Running => {
            record.state = State::Stopping;
            record.reason = Some(Reason::Requested);
            Ok(())
        }
        Control::Stop => Err(anyhow::anyhow!(ALREADY_STOPPING)),
        Control::Extend { by_ms } => extend_deadline(record, by_ms),
    };
    if result.is_ok() {
        store.save(record)?;
    }
    Ok(Reply {
        record: record.clone(),
        error: result.err().map(|error| error.to_string()),
    })
}

/// Serve one bounded batch of file requests. Every claimed request is
/// answered; after a stop, later ones are refused by the ordinary rules.
fn serve_file_control(
    endpoint: &mut crate::filectl::Endpoint,
    record: &mut Record,
    store: &Store,
) -> Result<()> {
    if now_ms() >= record.expires_at_ms {
        return Ok(());
    }
    for (request_id, request) in endpoint.take() {
        let reply = match request {
            Ok(control) => apply_control(record, store, control)?,
            Err(error) => Reply {
                record: record.clone(),
                error: Some(error),
            },
        };
        endpoint.reply(&request_id, &reply);
    }
    Ok(())
}

enum Endpoint {
    Socket(UnixListener),
    File(crate::filectl::Endpoint),
}

fn serve_control(listener: &UnixListener, record: &mut Record, store: &Store) -> Result<()> {
    // Both the entire batch and each connection have absolute budgets. Byte
    // trickling or a client that stops reading cannot reset those budgets.
    let remaining = Duration::from_millis(record.expires_at_ms.saturating_sub(now_ms()));
    let batch_deadline = Instant::now() + TICK.min(remaining);
    for _ in 0..8 {
        if Instant::now() >= batch_deadline || now_ms() >= record.expires_at_ms {
            return Ok(());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        let deadline = batch_deadline.min(Instant::now() + Duration::from_millis(10));
        let request = match read_control(&mut stream, deadline) {
            Ok(Some(request)) => request,
            Ok(None) | Err(_) => continue,
        };
        let reply = apply_control(record, store, request)?;
        // Persistence may consume the read batch budget. Give an accepted
        // operation a fresh, still absolute reply budget so it is not silently
        // committed without an acknowledgement during ordinary disk latency.
        write_reply(&mut stream, &reply, Instant::now() + TICK);
        if record.state == State::Stopping {
            return Ok(());
        }
    }
    Ok(())
}

/// Guardian resources prepared before the command is spawned.
struct GuardSetup {
    interrupted: Arc<AtomicBool>,
    parent_gone: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    endpoint: Endpoint,
    sink: Arc<Mutex<LogSink>>,
    capture_marker: Arc<File>,
}

fn prepare_guard(
    store: &Store,
    dir: &Path,
    launch: &Launch,
    record: &mut Record,
) -> Result<GuardSetup> {
    record.guardian_pid = Some(std::process::id());
    store.save(record)?;
    if unsafe { libc::getpgrp() } != std::process::id() as i32 {
        bail!("guardian must own its process group");
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGTERM, interrupted.clone())?;
    signal_hook::flag::register(libc::SIGINT, interrupted.clone())?;
    signal_hook::flag::register(libc::SIGHUP, interrupted.clone())?;
    let parent_gone = Arc::new(AtomicBool::new(false));
    // Set before `parent_gone` when the keeper forwards a stop request.
    let stop_requested = Arc::new(AtomicBool::new(false));
    let (parent_flag, stop_flag) = (parent_gone.clone(), stop_requested.clone());
    thread::spawn(move || {
        let mut byte = [0u8; 1];
        loop {
            match std::io::stdin().read(&mut byte) {
                Ok(1..) if byte[0] == STOP_REQUEST => stop_flag.store(true, Ordering::SeqCst),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                // End-of-file, an error or any other byte: the keeper is gone.
                _ => {
                    parent_flag.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    });

    // Each mode has exactly one transport; neither falls back to the other.
    if launch.transport != launch.mode.transport() {
        bail!("launch metadata pairs an unsupported mode and control transport");
    }
    let endpoint = match launch.transport {
        Transport::Socket => {
            let listener = UnixListener::bind(dir.join("ctl.sock")).map_err(|error| {
                let hint = if crate::platform::is_denial(&error) {
                    "; access was denied, for example by a host sandbox policy or directory \
                     permissions, and a default (detached) job requires a Unix-domain control \
                     socket"
                } else {
                    ""
                };
                anyhow::Error::new(error).context(format!("cannot bind control socket{hint}"))
            })?;
            listener.set_nonblocking(true)?;
            Endpoint::Socket(listener)
        }
        Transport::File => Endpoint::File(crate::filectl::Endpoint::create(dir, &launch.id)?),
    };
    let log = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("output.log"))?;
    let sink = Arc::new(Mutex::new(LogSink {
        file: log,
        written: 0,
        limit: launch.log_limit_bytes,
    }));
    let mut capture_marker = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("capture.status"))?;
    capture_marker.write_all(b"0")?;
    Ok(GuardSetup {
        interrupted,
        parent_gone,
        stop_requested,
        endpoint,
        sink,
        capture_marker: Arc::new(capture_marker),
    })
}

pub fn guard(store: &Store, id: &str) -> Result<()> {
    let launch: Launch = store.launch(id)?;
    let dir = store.job(id)?;
    let mut record = store.record(id)?;
    let GuardSetup {
        interrupted,
        parent_gone,
        stop_requested,
        mut endpoint,
        sink,
        capture_marker,
    } = match prepare_guard(store, &dir, &launch, &mut record) {
        Ok(setup) => setup,
        Err(error) => {
            // The command has not been spawned, so this is a launch failure,
            // not lost supervision. The keeper preserves this terminal state.
            record.reason = Some(Reason::LaunchFailed);
            record.error = Some(format!("{error:#}"));
            record.finish();
            if let Err(save) = store.save(&record) {
                return Err(error.context(format!("launch failure was not recorded: {save:#}")));
            }
            return Err(error);
        }
    };
    let truncated = Arc::new(AtomicBool::new(false));
    let log_failed = Arc::new(AtomicBool::new(false));
    let mut command = Command::new(&launch.argv[0]);
    command
        .args(&launch.argv[1..])
        .current_dir(&launch.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The guardian has signal handlers; the actual service must receive the
    // normal Unix defaults. The service inherits the guardian's process group.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            Ok(())
        });
    }
    // Startup can be delayed by scheduling, suspension or slow setup. A lease
    // already past its persisted deadline must not execute the command. A
    // deadline reached between this check and exec is handled by the first
    // supervision tick below, which stops the anchored group.
    if now_ms() >= record.expires_at_ms {
        record.reason = Some(Reason::Deadline);
        record.error = Some("lease expired before the command was started".into());
        record.finish();
        store.save(&record)?;
        return Ok(());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            record.reason = Some(Reason::LaunchFailed);
            record.error = Some(error.to_string());
            record.finish();
            store.save(&record)?;
            return Ok(());
        }
    };
    let _cleanup = CleanupOnDrop::new(std::process::id(), launch.grace_ms);
    record.command_pid = Some(child.id());
    record.state = State::Running;
    store.save(&record)?;
    let capture = [
        pump(
            child.stdout.take().context("missing stdout")?,
            sink.clone(),
            truncated.clone(),
            log_failed.clone(),
            capture_marker.clone(),
        ),
        pump(
            child.stderr.take().context("missing stderr")?,
            sink,
            truncated.clone(),
            log_failed.clone(),
            capture_marker,
        ),
    ];
    loop {
        // The stop flag is set before `parent_gone`, so observing the keeper
        // gone also shows whether it forwarded an orderly stop.
        let gone = parent_gone.load(Ordering::SeqCst);
        if gone || stop_requested.load(Ordering::SeqCst) {
            record.reason = Some(if stop_requested.load(Ordering::SeqCst) {
                Reason::Requested
            } else {
                Reason::SupervisionLost
            });
            break;
        }
        if interrupted.load(Ordering::Relaxed) {
            record.reason = Some(Reason::Signal);
            break;
        }
        if now_ms() >= record.expires_at_ms {
            record.reason = Some(Reason::Deadline);
            break;
        }
        if log_failed.load(Ordering::Relaxed) {
            record.reason = Some(Reason::SupervisionLost);
            record.error =
                Some("log capture failed; shutting down instead of running unobserved".into());
            break;
        }
        let capped = truncated.load(Ordering::Relaxed);
        if capped != record.logs_truncated {
            record.logs_truncated = capped;
            store.save(&record)?;
        }
        if let Some(status) = child.try_wait()? {
            record.reason = Some(Reason::CommandExit);
            record.exit_code = status.code();
            break;
        }
        match &mut endpoint {
            Endpoint::Socket(listener) => serve_control(listener, &mut record, store)?,
            Endpoint::File(files) => serve_file_control(files, &mut record, store)?,
        }
        if record.state == State::Stopping {
            break;
        }
        thread::sleep(TICK);
    }
    record.state = State::Stopping;
    record.logs_truncated = truncated.load(Ordering::Relaxed);
    // Even a state-write failure must proceed to group cleanup.
    let _ = store.save(&record);
    let pid = std::process::id();
    signal_group(pid, libc::SIGTERM)?;
    await_group_exit(pid, grace_duration(launch.grace_ms), || {
        capture.iter().all(thread::JoinHandle::is_finished)
    });
    // The guardian intentionally remains the group leader through escalation.
    // Killing the group also kills this guardian; the keeper finalizes state.
    signal_group(pid, libc::SIGKILL)?;
    bail!("group termination unexpectedly returned")
}

/// Absolute bound for one control exchange: connect, request and reply.
pub const CONTROL_EXCHANGE: Duration = Duration::from_secs(2);
/// Largest accepted control reply.
const CONTROL_REPLY_LIMIT: usize = 1_048_576;
/// Largest shutdown grace accepted by `run`. Waits derived from launch
/// metadata are capped here, so altered metadata cannot overflow a deadline.
pub const MAX_GRACE_MS: u64 = 10_000;

/// A shutdown grace from launch metadata, capped at `MAX_GRACE_MS`.
fn grace_duration(grace_ms: u64) -> Duration {
    Duration::from_millis(grace_ms.min(MAX_GRACE_MS))
}

/// Wait out the guardian's shutdown grace after TERM, ending early once no
/// live process other than this guardian remains in its group and captured
/// output has reached end-of-file, so shutdown output is not cut off. Any
/// failed or uncertain observation keeps waiting: the grace is never
/// shortened on a guess. KILL follows either way.
fn await_group_exit(pgid: u32, grace: Duration, drained: impl Fn() -> bool) {
    let deadline = Instant::now() + grace;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if drained()
            && matches!(
                crate::platform::group_has_other_live_members(pgid, pgid),
                Ok(false)
            )
        {
            return;
        }
        thread::sleep(left.min(TICK));
    }
}

/// Bound for confirming a stop after dispatch: grace (capped) plus two seconds.
/// Observers also use it as the finalization window for a `stopping` record
/// whose group absence they cannot verify.
pub(crate) fn stop_bound(grace_ms: u64) -> Duration {
    Duration::from_millis(grace_ms.min(MAX_GRACE_MS) + 2_000)
}

/// A missing or unreadable launch leaves the actual grace unknown. Allow the
/// maximum bounded wait for the keeper, which already loaded the launch.
pub(crate) fn stored_stop_bound(store: &Store, id: &str) -> Duration {
    stop_bound(
        store
            .launch(id)
            .map_or(MAX_GRACE_MS, |launch| launch.grace_ms),
    )
}

/// One bounded exchange over the job's own persisted transport. Neither
/// transport is ever tried in place of the other.
fn exchange_control(
    store: &Store,
    id: &str,
    transport: Transport,
    action: &Control,
) -> Result<Reply> {
    let deadline = Instant::now() + CONTROL_EXCHANGE;
    if transport == Transport::File {
        return crate::filectl::exchange(
            &store.job(id)?,
            id,
            action,
            deadline,
            CONTROL_REPLY_LIMIT as u64,
        )
        .context("file control exchange did not complete");
    }
    let mut stream = crate::platform::connect_unix(&store.job(id)?.join("ctl.sock"), deadline)
        .context("supervisor unavailable; refusing to signal a PID from disk")?;
    let mut request = serde_json::to_vec(action)?;
    request.push(b'\n');
    let line = crate::platform::exchange_line(&mut stream, &request, deadline, CONTROL_REPLY_LIMIT)
        .context("control exchange did not complete within its 2s bound")?;
    Ok(serde_json::from_slice(&line)?)
}

fn wait_for_stop(store: &Store, id: &str, mut record: Record) -> Result<Record> {
    let deadline = Instant::now() + stop_bound(store.launch(id)?.grace_ms);
    while record.state.active() && Instant::now() < deadline {
        thread::sleep(TICK);
        record = store.observed_record(id)?;
    }
    Ok(record)
}

fn existing_control_state(
    store: &Store,
    id: &str,
    action: &Control,
    record: &Record,
) -> Result<Option<Record>> {
    match record.state {
        State::Unknown => match &record.error {
            Some(observed) => {
                bail!("supervisor unavailable; refusing to signal a PID from disk ({observed})")
            }
            None => bail!("supervisor unavailable; refusing to signal a PID from disk"),
        },
        State::Stopping => match action {
            Control::Stop => Ok(Some(wait_for_stop(store, id, record.clone())?)),
            Control::Extend { .. } => {
                bail!("only an unexpired running lease can be extended; job is already stopping")
            }
        },
        state if !state.active() => match action {
            Control::Stop => Ok(Some(record.clone())),
            Control::Extend { .. } => bail!("job has already finished"),
        },
        _ => Ok(None),
    }
}

/// Maximum concurrent supervisor control exchanges during a bulk stop.
pub const BULK_WORKERS: usize = 8;
/// Bound for waiting on a selected `starting` job before its first Stop.
const BULK_STARTUP_WAIT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkStatus {
    /// Dry run: selected and reachable state, nothing sent.
    WouldStop,
    /// Reached a terminal state after selection.
    Finished,
    /// Supervisor unavailable; no signal was sent to any PID from disk.
    Unverified,
    /// Stop not confirmed within its bound, or control failed.
    Failed,
}

impl BulkStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WouldStop => "would_stop",
            Self::Finished => "finished",
            Self::Unverified => "unverified",
            Self::Failed => "failed",
        }
    }
    pub fn ok(self) -> bool {
        matches!(self, Self::WouldStop | Self::Finished)
    }
}

pub struct BulkResult {
    pub selected: Record,
    pub record: Record,
    pub status: BulkStatus,
    pub error: Option<String>,
}

/// A fixed bulk selection, its scan warnings and, unless it is a dry run,
/// the retention protection that keeps selected records until consumed.
pub type BulkSelection = (Vec<Record>, Vec<String>, Option<RetentionGuard>);

/// Fixed selection of active and unverified jobs matching every given filter.
/// The root launch lock is held only for the scan, which synchronizes with
/// in-flight launches and collection; it is released before any control.
/// With `protect`, retention protection is acquired under that lock before the
/// scan; failure to acquire it aborts before any job is contacted. The caller
/// must hold the returned guard until every result is captured.
pub fn bulk_selection(
    store: &Store,
    owner: Option<&str>,
    task: Option<&str>,
    protect: bool,
) -> Result<BulkSelection> {
    let (jobs, warnings, guard) = {
        let _lock = store.lock()?;
        let guard = if protect {
            Some(store.protect_retention_locked()?)
        } else {
            None
        };
        let (jobs, warnings) = store.list()?;
        (jobs, warnings, guard)
    };
    let selected = jobs
        .into_iter()
        .filter(|r| r.state.active() || r.state == State::Unknown)
        .filter(|r| owner.is_none_or(|owner| r.owner == owner))
        .filter(|r| task.is_none_or(|task| r.task.as_deref() == Some(task)))
        .collect();
    Ok((selected, warnings, guard))
}

enum Dispatched {
    Wait(Instant),
    Done(Box<Record>),
    Failed(Box<(Record, BulkStatus, String)>),
}

fn failed(record: Record, status: BulkStatus, error: String) -> Dispatched {
    Dispatched::Failed(Box::new((record, status, error)))
}

/// Send at most a bounded number of idempotent Stop requests to one job.
/// Starting jobs are polled until running; stopping jobs are only awaited.
fn dispatch_stop(store: &Store, selected: &Record) -> Dispatched {
    let id = selected.id.as_str();
    if selected.state == State::Unknown {
        // A keeper can publish completion after selection. For an unverified
        // selection, accept a finished record without contacting the endpoint.
        return match store.record(id) {
            Ok(record) if !record.state.active() && record.state != State::Unknown => {
                Dispatched::Done(Box::new(record))
            }
            _ => failed(
                selected.clone(),
                BulkStatus::Unverified,
                "supervisor unavailable; refusing to signal a PID from disk".into(),
            ),
        };
    }
    // Unreadable or altered launch metadata only affects this job's wait
    // bound, which is capped; the supervisor keeps its own grace.
    let bound = stored_stop_bound(store, id);
    let wait_until = || Instant::now() + bound;
    let started = Instant::now();
    let mut attempts = 0;
    let mut last_error = String::new();
    // Failures report the selected or last actually observed record.
    let mut record = selected.clone();
    loop {
        record = match store.observed_record(id) {
            Ok(observed) => observed,
            Err(error) => return failed(record, BulkStatus::Failed, format!("{error:#}")),
        };
        match record.state {
            State::Unknown => {
                return failed(
                    record,
                    BulkStatus::Unverified,
                    "supervisor unavailable; refusing to signal a PID from disk".into(),
                )
            }
            State::Stopping => return Dispatched::Wait(wait_until()),
            state if !state.active() => return Dispatched::Done(Box::new(record)),
            State::Starting => {
                if started.elapsed() > BULK_STARTUP_WAIT {
                    return failed(
                        record,
                        BulkStatus::Failed,
                        "startup did not complete".into(),
                    );
                }
                thread::sleep(TICK);
                continue;
            }
            _ => (),
        }
        if attempts >= 2 {
            return failed(
                record,
                BulkStatus::Failed,
                format!("control response unavailable: {last_error}"),
            );
        }
        attempts += 1;
        match exchange_control(store, id, record.transport, &Control::Stop) {
            // An "already stopping" reply also means shutdown is under way.
            Ok(_) => return Dispatched::Wait(wait_until()),
            Err(error) => last_error = format!("{error:#}"),
        }
    }
}

/// Stop a fixed selection. Control exchanges run on a small worker pool, then
/// all dispatched jobs share one polling loop, each bounded by its own grace
/// (capped at 10s) plus two seconds from dispatch. Each Stop exchange has an
/// absolute 2s bound and at most two are attempted per job. Unknown jobs are
/// never signalled. A missing or unreadable record is never a success; the
/// caller's retention guard keeps finished selected records collectable only
/// after this returns.
pub fn stop_selected(store: &Store, selected: Vec<Record>) -> Vec<BulkResult> {
    use std::sync::atomic::AtomicUsize;
    let next = AtomicUsize::new(0);
    let outcomes: Mutex<Vec<(usize, Dispatched)>> = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..BULK_WORKERS.min(selected.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(record) = selected.get(index) else {
                    return;
                };
                let outcome = dispatch_stop(store, record);
                outcomes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((index, outcome));
            });
        }
    });
    let mut outcomes = outcomes.into_inner().unwrap_or_else(|e| e.into_inner());
    outcomes.sort_by_key(|(index, _)| *index);
    let mut results: Vec<BulkResult> = Vec::with_capacity(selected.len());
    let mut pending = Vec::new();
    for ((index, outcome), selected) in outcomes.into_iter().zip(selected) {
        debug_assert_eq!(index, results.len());
        let result = match outcome {
            Dispatched::Done(record) => BulkResult {
                record: *record,
                selected,
                status: BulkStatus::Finished,
                error: None,
            },
            Dispatched::Wait(deadline) => {
                pending.push((results.len(), deadline));
                BulkResult {
                    record: selected.clone(),
                    selected,
                    status: BulkStatus::Failed,
                    error: None,
                }
            }
            Dispatched::Failed(failure) => {
                let (record, status, error) = *failure;
                BulkResult {
                    record,
                    selected,
                    status,
                    error: Some(error),
                }
            }
        };
        results.push(result);
    }
    while !pending.is_empty() {
        let now = Instant::now();
        pending.retain(|&(index, deadline)| {
            let result = &mut results[index];
            match store.observed_record(&result.selected.id) {
                Ok(record) if !record.state.active() && record.state != State::Unknown => {
                    result.record = record;
                    result.status = BulkStatus::Finished;
                    result.error = None;
                    false
                }
                Ok(record) if record.state == State::Unknown => {
                    result.record = record;
                    result.status = BulkStatus::Unverified;
                    result.error = Some("control endpoint lost; cleanup is not verified".into());
                    false
                }
                Ok(record) => {
                    result.record = record;
                    if now >= deadline {
                        result.error = Some(
                            "job did not finish within its stop bound (grace up to 10s, plus 2s)"
                                .into(),
                        );
                        return false;
                    }
                    true
                }
                Err(error) => {
                    if now >= deadline {
                        result.error = Some(format!("{error:#}"));
                        return false;
                    }
                    true
                }
            }
        });
        if !pending.is_empty() {
            thread::sleep(TICK);
        }
    }
    results
}

pub fn control(store: &Store, id: &str, action: Control) -> Result<Record> {
    let record = store.observed_record(id)?;
    if let Some(record) = existing_control_state(store, id, &action, &record)? {
        return Ok(record);
    }
    let reply = match exchange_control(store, id, record.transport, &action) {
        Ok(reply) => reply,
        Err(error) => {
            // Shutdown can begin after the initial observation. Reconcile that
            // state instead of exposing a timeout/EOF as a failed stop. Never
            // replay an extension whose response may have been lost.
            let latest = store.observed_record(id)?;
            if let Some(record) = existing_control_state(store, id, &action, &latest)? {
                return Ok(record);
            }
            return Err(error.context("control response unavailable; inspect list before retrying"));
        }
    };
    match reply.error.as_deref() {
        // Two file requests can be claimed together while both callers still
        // see Running. The later Stop should wait for the same shutdown.
        Some(ALREADY_STOPPING)
            if record.transport == Transport::File
                && matches!(action, Control::Stop)
                && reply.record.state == State::Stopping => {}
        Some(error) => bail!("{error}"),
        None => {}
    }
    match action {
        Control::Stop => wait_for_stop(store, id, reply.record),
        Control::Extend { .. } => Ok(reply.record),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    fn store() -> (tempfile::TempDir, Store) {
        let mut builder = tempfile::Builder::new();
        builder.prefix("u");
        let dir = match std::env::var_os("PROCLEASE_TEST_ROOT") {
            Some(root) => {
                std::fs::create_dir_all(&root).unwrap();
                builder.tempdir_in(root).unwrap()
            }
            None => builder.tempdir().unwrap(),
        };
        let store = Store::open(dir.path().join("s")).unwrap();
        (dir, store)
    }

    /// Commit launch and record files for a job with no process behind it.
    fn seed(store: &Store, id: &str, state: State) -> Record {
        seed_in_mode(store, id, state, Mode::Detached)
    }

    fn seed_in_mode(store: &Store, id: &str, state: State, mode: Mode) -> Record {
        let now = now_ms();
        let launch = Launch {
            id: id.into(),
            argv: vec!["/usr/bin/true".into()],
            cwd: "/".into(),
            owner: "o".into(),
            task: Some("t".into()),
            name: None,
            url: None,
            key: None,
            fingerprint: String::new(),
            created_at_ms: now,
            expires_at_ms: now + 60_000,
            grace_ms: 100,
            log_limit_bytes: 1024,
            mode,
            transport: mode.transport(),
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(store.root.join(id))
            .unwrap();
        crate::store::atomic_json(&store.root.join(id).join("launch.json"), &launch).unwrap();
        let mut record = Record::new(&launch);
        record.state = state;
        store.save(&record).unwrap();
        record
    }

    /// Kills and reaps a test-owned child on drop, including after a failed
    /// assertion, so the test never leaves its process group behind.
    struct OwnedChild(Child);

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn live_owned_group_cannot_earn_absence_until_reaped() {
        let mut command = Command::new("sleep");
        command.arg("30").process_group(0);
        let mut child = OwnedChild(command.spawn().unwrap());
        let pgid = child.0.id();
        let probe = || crate::platform::group_has_live_members(pgid);
        let started = Instant::now();
        assert!(!group_observed_absent(probe, Duration::from_millis(50)));
        // A live group is re-observed only until the bound.
        assert!(started.elapsed() < Duration::from_secs(5));
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(group_observed_absent(probe, POST_REAP_OBSERVATION));
    }

    #[test]
    fn foreground_force_kill_does_not_spend_a_second_grace() {
        use std::os::unix::process::ExitStatusExt;

        let (_dir, store) = store();
        let id = "0000000000b4";
        let mut record = seed_in_mode(&store, id, State::Running, Mode::Foreground);
        let mut command = Command::new("sleep");
        command.arg("30").process_group(0);
        let mut child = OwnedChild(command.spawn().unwrap());
        let mut cleanup = CleanupOnDrop::new(child.0.id(), 5_000);

        // Model the keeper's escalation while the guardian's last record
        // still says Running. Keep the group leader unreaped through cleanup.
        cleanup.kill_group().unwrap();
        let started = Instant::now();
        finish_guardian_group(&store, &mut record, &mut cleanup).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGKILL));
        let saved = store.record(id).unwrap();
        assert_eq!(saved.state, State::Stopping);
        assert_eq!(saved.reason, Some(Reason::SupervisionLost));
        assert!(elapsed < Duration::from_secs(3), "cleanup took {elapsed:?}");
    }

    #[test]
    fn uncertain_group_observation_is_never_absence() {
        let mut calls = 0;
        let error = |calls: &mut u32| -> Result<bool> {
            *calls += 1;
            bail!("injected probe failure")
        };
        // An error is final, even within the bound, and is not retried.
        assert!(!group_observed_absent(
            || error(&mut calls),
            Duration::from_secs(5)
        ));
        assert_eq!(calls, 1);
        // Live until the bound, then an error: still not absence.
        let mut sequence = [Ok(true), Ok(true)].into_iter();
        assert!(!group_observed_absent(
            || sequence.next().unwrap_or_else(|| bail!("injected")),
            Duration::from_secs(5)
        ));
        // Members still present at the bound are not absence.
        assert!(!group_observed_absent(|| Ok(true), Duration::ZERO));
        // Absence observed within the bound, for example after an orphaned
        // zombie is reaped, earns it.
        let mut sequence = [Ok(true), Ok(true), Ok(false)].into_iter();
        assert!(group_observed_absent(
            || sequence.next().unwrap(),
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn metadata_bounds_are_capped_and_record_identity_is_checked() {
        assert_eq!(stop_bound(u64::MAX), Duration::from_millis(12_000));
        assert_eq!(stop_bound(100), Duration::from_millis(2_100));
        let (_dir, store) = store();
        let mut record = seed(&store, "00000000000b", State::Running);
        record.id = "00000000000c".into();
        crate::store::atomic_json(&store.root.join("00000000000b/record.json"), &record).unwrap();
        let error = store.record("00000000000b").unwrap_err().to_string();
        assert!(error.contains("different job"), "{error}");
    }

    #[test]
    fn guardian_spawn_failure_published_during_keeper_exit_is_preserved() {
        let (_dir, store) = store();
        let id = "0000000000b2";
        let mut record = seed(&store, id, State::Starting);
        let spawn_error = "injected guardian spawn failure";

        wait_for_keeper_startup(&store, id, || {
            // The launcher has already read Starting. The keeper saves the
            // spawn failure before its exit is observed.
            record.keeper_pid = std::process::id();
            record.reason = Some(Reason::LaunchFailed);
            record.error = Some(spawn_error.into());
            record.finish();
            store.save(&record)?;
            Ok(Some("exit status: 1".into()))
        })
        .unwrap();

        let failed = store.record(id).unwrap();
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.reason, Some(Reason::LaunchFailed));
        assert_eq!(failed.error.as_deref(), Some(spawn_error));
        assert!(failed.finished_at_ms.is_some());
    }

    #[test]
    fn keeper_exit_before_saving_pid_leaves_a_collectable_failed_retry() {
        let (_dir, store) = store();
        let _lock = store.lock().unwrap();
        let id = "0000000000b3";
        let key = "keeper-exited-before-pid";
        seed(&store, id, State::Starting);
        let mut launch = store.launch(id).unwrap();
        launch.key = Some(key.into());
        crate::store::atomic_json(&store.job(id).unwrap().join("launch.json"), &launch).unwrap();

        // This child stands in for a keeper that exits without saving its PID.
        let mut child = OwnedChild(Command::new("/usr/bin/false").spawn().unwrap());
        wait_for_keeper_startup(&store, id, || {
            Ok(child.0.try_wait()?.map(|status| status.to_string()))
        })
        .unwrap();

        let (_, mut failed) = store.find_retry(key).unwrap().unwrap();
        assert_eq!(failed.id, id);
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.reason, Some(Reason::LaunchFailed));
        assert_eq!(failed.keeper_pid, 0);
        assert!(failed.finished_at_ms.is_some());
        assert!(failed.error.as_deref().unwrap().contains("exit status: 1"));

        failed.finished_at_ms = Some(1);
        store.save(&failed).unwrap();
        let pruned = store.prune_locked(false, None).unwrap();
        assert_eq!(pruned.removed, vec![id]);
        assert!(store.find_retry(key).unwrap().is_none());
    }

    #[test]
    fn keeper_exit_after_saving_pid_keeps_unacknowledged_startup() {
        let (_dir, store) = store();
        let id = "0000000000b5";
        let mut record = seed(&store, id, State::Starting);
        record.keeper_pid = std::process::id();
        store.save(&record).unwrap();

        let error =
            wait_for_keeper_startup(&store, id, || Ok(Some("exit status: 1".into()))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "supervisor exited during startup: exit status: 1"
        );
        let saved = store.record(id).unwrap();
        assert_eq!(saved.state, State::Starting);
        assert_eq!(saved.keeper_pid, record.keeper_pid);
    }

    #[test]
    fn foreground_startup_error_releases_the_launch_lock_before_cleanup() {
        const CHILD_STATE: &str = "PROCLEASE_TEST_STARTUP_ERROR_CHILD_STATE";
        const TEST: &str =
            "lifecycle::tests::foreground_startup_error_releases_the_launch_lock_before_cleanup";
        const FINISHED: &str = "keeper-finished";
        if let Some(root) = std::env::var_os(CHILD_STATE) {
            let store = Store::open(root.into()).unwrap();
            // A foreground keeper finishes once its launcher's pipe closes,
            // then needs the root lock to collect history before it can exit.
            std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
            let lock = File::open(store.root.join(".lock")).unwrap();
            let available = lock.try_lock().is_ok();
            std::fs::write(store.root.join(FINISHED), available.to_string()).unwrap();
            return;
        }

        let (_dir, store) = store();
        let launch_lock = store.lock().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD_STATE, &store.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let keeper = Keeper::Foreground(ForegroundSession {
            liveness: child.stdin.take(),
            keeper: child,
            grace_ms: 0,
            finished: false,
        });
        // The missing record ends the startup wait through the real error path.
        let result = finish_keeper_startup(&store, "00000000000e", keeper, launch_lock);
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(store.root.join(FINISHED)).unwrap(),
            "true"
        );
    }

    #[test]
    fn concurrent_foreground_stops_wait_for_the_same_shutdown() {
        let (_dir, store) = store();
        let id = "0000000000c1";
        let mut record = seed_in_mode(&store, id, State::Running, Mode::Foreground);
        let expires_at = record.expires_at_ms;
        let job_dir = store.job(id).unwrap();
        let mut endpoint = crate::filectl::Endpoint::create(&job_dir, id).unwrap();
        let control_dir = job_dir.join(crate::filectl::CONTROL_DIR);

        thread::scope(|scope| {
            let first = scope.spawn(|| control(&store, id, Control::Stop));
            let second = scope.spawn(|| control(&store, id, Control::Stop));

            // Wait for both clients to publish before handling the batch.
            let deadline = Instant::now() + CONTROL_EXCHANGE;
            loop {
                let pending = std::fs::read_dir(&control_dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .filter(|name| name.to_string_lossy().starts_with("req-"))
                    .count();
                if pending == 2 {
                    break;
                }
                assert!(Instant::now() < deadline, "both stops must be queued");
                thread::sleep(Duration::from_millis(5));
            }

            serve_file_control(&mut endpoint, &mut record, &store).unwrap();
            assert_eq!(record.state, State::Stopping);
            assert_eq!(record.reason, Some(Reason::Requested));
            record.finish();
            store.save(&record).unwrap();

            for caller in [first, second] {
                let stopped = caller.join().unwrap().unwrap();
                assert_eq!(stopped.state, State::Stopped);
                assert_eq!(stopped.reason, Some(Reason::Requested));
                assert_eq!(stopped.expires_at_ms, expires_at);
            }
        });
    }

    #[test]
    fn job_finished_before_dispatch_is_success_without_control() {
        let (_dir, store) = store();
        let mut record = seed(&store, "00000000000a", State::Running);
        let mut selected = record.clone();
        record.reason = Some(Reason::CommandExit);
        record.exit_code = Some(0);
        record.finish();
        store.save(&record).unwrap();
        // No control socket exists, so any attempted exchange would fail.
        for selected_state in [State::Running, State::Unknown] {
            selected.state = selected_state;
            let results = stop_selected(&store, vec![selected.clone()]);
            assert_eq!(results.len(), 1);
            assert_eq!(
                results[0].status,
                BulkStatus::Finished,
                "{selected_state:?}"
            );
            assert_eq!(results[0].selected.state, selected_state);
            assert_eq!(results[0].record.state, State::Exited);
            assert_eq!(results[0].record.finished_at_ms, record.finished_at_ms);
            assert!(results[0].error.is_none());
        }
    }

    #[test]
    fn observation_failure_preserves_the_selected_record() {
        let (_dir, store) = store();
        let selected = seed(&store, "00000000000d", State::Running);
        std::fs::write(store.root.join("00000000000d/record.json"), b"not json").unwrap();
        let results = stop_selected(&store, vec![selected]);
        assert_eq!(results[0].status, BulkStatus::Failed);
        assert_eq!(results[0].record.id, "00000000000d");
        assert_eq!(results[0].record.state, State::Running);
        assert_eq!(results[0].record.owner, "o");
        assert_eq!(results[0].record.task.as_deref(), Some("t"));
        assert!(results[0].error.is_some());
    }

    /// A finished, never-supervised record: collectable by normal retention.
    fn seed_history(store: &Store, id: &str, finished_at_ms: u64) {
        let mut record = seed(store, id, State::Starting);
        record.reason = Some(Reason::LaunchFailed);
        record.finish();
        record.finished_at_ms = Some(finished_at_ms);
        store.save(&record).unwrap();
    }

    /// Simulate the selected job's keeper recording completion. Its own
    /// completion is collectable by the prune that keeper runs next.
    fn complete_as_keeper(store: &Store, id: &str) {
        let mut record = store.record(id).unwrap();
        record.state = State::Stopping;
        record.reason = Some(Reason::Requested);
        record.keeper_pid = std::process::id();
        record.finish();
        store.save(&record).unwrap();
    }

    #[test]
    fn retention_guard_preserves_selection_until_last_holder_releases() {
        let (_dir, store) = store();
        // One hundred newer finished records put any completing selected job
        // first in line for count-based collection.
        let newer = now_ms() + 600_000;
        for index in 0..100 {
            seed_history(&store, &format!("{index:012x}"), newer + index);
        }
        let protected = "0000000000a1";
        let unprotected = "0000000000a2";
        seed(&store, protected, State::Running);
        seed(&store, unprotected, State::Running);
        // Bound, never-accepting endpoints keep both observably running.
        let _endpoints: Vec<_> = [protected, unprotected]
            .iter()
            .map(|id| UnixListener::bind(store.root.join(id).join("ctl.sock")).unwrap())
            .collect();

        // Control: a dry-run style selection takes no pin, so real pruning
        // collects its completed job before results could be read.
        let (dry, _, none) = bulk_selection(&store, None, None, false).unwrap();
        assert!(none.is_none());
        complete_as_keeper(&store, unprotected);
        let report = store.prune(false, Some(unprotected)).unwrap();
        assert!(!report.deferred);
        assert_eq!(report.removed, vec![unprotected.to_owned()]);
        let lost: Vec<_> = dry.into_iter().filter(|r| r.id == unprotected).collect();
        let results = stop_selected(&store, lost);
        assert_eq!(
            results[0].status,
            BulkStatus::Failed,
            "missing is never success"
        );
        assert!(results[0].error.is_some());

        // Two concurrent bulk callers each hold protection.
        let (selected, warnings, first) = bulk_selection(&store, None, None, true).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let (_, _, second) = bulk_selection(&store, None, None, true).unwrap();
        assert_eq!(selected.len(), 1);
        complete_as_keeper(&store, protected);
        let report = store.prune(false, Some(protected)).unwrap();
        assert!(
            report.deferred && report.removed.is_empty(),
            "{:?}",
            report.removed
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(store.root.join(protected).exists());
        let results = stop_selected(&store, selected);
        assert_eq!(
            results[0].status,
            BulkStatus::Finished,
            "{:?}",
            results[0].error
        );
        assert_eq!(results[0].record.state, State::Stopped);

        drop(first);
        assert!(store.prune(false, Some(protected)).unwrap().deferred);
        assert!(store.root.join(protected).exists());
        // A dry-run preview reports protection without collecting.
        let preview = store.prune(true, Some(protected)).unwrap();
        assert!(preview.deferred);
        assert_eq!(preview.candidates, vec![protected.to_owned()]);
        drop(second);
        // After the last holder releases, normal retention resumes.
        let report = store.prune(false, Some(protected)).unwrap();
        assert!(!report.deferred);
        assert_eq!(report.removed, vec![protected.to_owned()]);
        assert!(store.list().unwrap().0.len() == 100);
    }

    #[test]
    fn invalid_retention_guard_fails_before_control_and_is_not_followed() {
        let (dir, store) = store();
        let id = "0000000000b1";
        seed(&store, id, State::Running);
        let guard = store.root.join(".retention");
        let target = dir.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, &guard).unwrap();
        let error = bulk_selection(&store, None, None, true)
            .err()
            .expect("symlinked guard must refuse protection");
        assert!(
            format!("{error:#}").contains("retention guard"),
            "{error:#}"
        );
        assert!(!target.exists());
        // Dry runs take no protection and remain available.
        let (selected, _, none) = bulk_selection(&store, None, None, false).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(none.is_none());
        // Collection cannot verify protection, so it defers with a warning.
        let report = store.prune(false, None).unwrap();
        assert!(report.deferred);
        assert!(
            report.warnings[0].contains("retention guard"),
            "{:?}",
            report.warnings
        );
        assert!(!target.exists());

        // A FIFO neither blocks the open nor counts as a guard.
        std::fs::remove_file(&guard).unwrap();
        let path = std::ffi::CString::new(guard.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(bulk_selection(&store, None, None, true).is_err());
        assert!(store.prune(false, None).unwrap().deferred);
        std::fs::remove_file(&guard).unwrap();
        assert!(bulk_selection(&store, None, None, true)
            .unwrap()
            .2
            .is_some());
    }

    #[test]
    fn foreign_stopping_record_is_kept_only_within_its_finalization_window() {
        let (_dir, store) = store();
        let id = "0000000000d1";
        let mut record = seed(&store, id, State::Stopping);
        record.pid_context = Some("v1:from-another-pid-context".into());
        record.reason = Some(Reason::Requested);
        store.save(&record).unwrap();
        let path = store.root.join(id).join("record.json");
        let set_written = |time: std::time::SystemTime| {
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        let now = std::time::SystemTime::now;
        // No endpoint exists. A fresh write is within grace (100ms) plus 2s.
        set_written(now());
        let observed = store.observed_record(id).unwrap();
        assert_eq!(observed.state, State::Stopping);
        let note = observed.error.unwrap();
        assert!(
            note.contains("another or unverifiable PID context")
                && note.contains("awaiting the supervisor's final record"),
            "{note}"
        );
        // Past the window, or with a future write time, nothing is inferred.
        for time in [
            now() - Duration::from_millis(2_500),
            now() + Duration::from_secs(60),
        ] {
            set_written(time);
            let observed = store.observed_record(id).unwrap();
            assert_eq!(observed.state, State::Unknown);
            assert!(observed.finished_at_ms.is_none());
        }
        // Unreadable launch metadata uses the maximum grace plus 2s.
        std::fs::write(store.root.join(id).join("launch.json"), b"not json").unwrap();
        set_written(now() - Duration::from_secs(5));
        assert_eq!(store.observed_record(id).unwrap().state, State::Stopping);
        set_written(now() - Duration::from_secs(13));
        let observed = store.observed_record(id).unwrap();
        assert_eq!(observed.state, State::Unknown);
        assert!(observed.finished_at_ms.is_none());
        // Observation never rewrites the record.
        assert_eq!(store.record(id).unwrap().state, State::Stopping);
    }

    #[test]
    fn selected_starting_job_is_stopped_once_running() {
        let (_dir, store) = store();
        let id = "00000000000e";
        let selected = seed(&store, id, State::Starting);
        let socket = store.root.join(id).join("ctl.sock");
        // A test-owned endpoint plays the supervisor. It turns the job running
        // only after a probe proves the dispatcher observed it starting.
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server_store = store.clone();
        let server = thread::spawn(move || {
            let store = server_store;
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut probes_while_starting = 0;
            let mut stops = 0;
            let mut record = store.record(id).unwrap();
            while Instant::now() < deadline && stops == 0 {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_nonblocking(true).unwrap();
                let request = read_control(&mut stream, Instant::now() + Duration::from_secs(1));
                match request {
                    Ok(Some(Control::Stop)) => {
                        assert_eq!(record.state, State::Running);
                        stops += 1;
                        record.state = State::Stopping;
                        record.reason = Some(Reason::Requested);
                        store.save(&record).unwrap();
                        let reply = Reply {
                            record: record.clone(),
                            error: None,
                        };
                        write_reply(&mut stream, &reply, Instant::now() + Duration::from_secs(1));
                        record.finish();
                        store.save(&record).unwrap();
                        std::fs::remove_file(&socket).unwrap();
                    }
                    Ok(None) if record.state == State::Starting => {
                        probes_while_starting += 1;
                        record.state = State::Running;
                        store.save(&record).unwrap();
                    }
                    Ok(None) => (),
                    other => panic!("unexpected request: {:?}", other.err()),
                }
            }
            (probes_while_starting, stops)
        });
        let results = stop_selected(&store, vec![selected]);
        let (probes, stops) = server.join().unwrap();
        assert_eq!((probes, stops), (1, 1));
        assert_eq!(results[0].selected.state, State::Starting);
        assert_eq!(
            results[0].status,
            BulkStatus::Finished,
            "{:?}",
            results[0].error
        );
        assert_eq!(results[0].record.state, State::Stopped);
    }
}
