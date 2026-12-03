use crate::model::{Launch, Reason, Record, State, Transport};
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
}

pub const HISTORY_MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
pub const HISTORY_MAX_FINISHED: usize = 100;
/// Absolute bound for one supervisor availability probe.
pub const OBSERVE_CONNECT: std::time::Duration = std::time::Duration::from_millis(500);
/// Advisory lock file guarding history collection. A bulk stop holds a shared
/// lock on its own open file description from its selection scan until its
/// results are captured; collection of job directories requires a
/// nonblocking exclusive lock. The OS releases the lock when the holder exits,
/// including on a crash or kill, so no persisted pin can be orphaned.
const RETENTION_GUARD: &str = ".retention";
const LAUNCH_STAGE_PREFIX: &str = ".launch-";
const STARTUP_GATE: &str = "startup.json";

#[derive(Default, Serialize)]
pub struct PruneReport {
    pub candidates: Vec<String>,
    pub removed: Vec<String>,
    pub warnings: Vec<String>,
    /// Job collection was skipped because a bulk stop protects its selection,
    /// or because protection could not be verified.
    pub deferred: bool,
}

/// Shared retention protection held for the lifetime of this value or of the
/// process, whichever ends first. It never blocks keepers or launches.
pub struct RetentionGuard {
    _file: File,
}

pub fn valid_id(id: &str) -> bool {
    lower_hex(id, 12)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn is_private_directory(metadata: &fs::Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0
}

fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().recursive(true).mode(0o700).create(path) {
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !is_private_directory(&metadata) {
        bail!(
            "state directory must be a real directory owned by the current user with mode 0700: {}",
            path.display()
        );
    }
    Ok(())
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("state file must be a regular file");
    }
    if metadata.len() > 1_048_576 {
        bail!("state file exceeds 1 MiB");
    }
    Ok(serde_json::from_reader(file.take(1_048_577))?)
}

pub fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("state file has no parent")?;
    let tmp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn unpublished_reservation(dir: &Path) -> Result<bool> {
    // Older versions reserved the job ID directly. Skip only empty directories
    // and those containing our own uncommitted atomic-write files.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Ok(false);
        };
        let Some(uuid) = name.strip_prefix('.').and_then(|s| s.strip_suffix(".tmp")) else {
            return Ok(false);
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        if !lower_hex(uuid, 32)
            || !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Store {
    pub fn open(path: PathBuf) -> Result<Self> {
        if !path.is_absolute() {
            bail!("state directory must be absolute");
        }
        private_directory(&path)?;
        let root = fs::canonicalize(path)?;
        if root
            .join("aaaaaaaaaaaa/ctl.sock")
            .as_os_str()
            .as_bytes()
            .len()
            > 103
        {
            bail!("state path is too long for a Unix socket; choose a shorter PROCLEASE_HOME");
        }
        Ok(Self { root })
    }
    pub fn job(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            bail!("invalid job ID; expected 12 lowercase hexadecimal characters");
        }
        let path = self.root.join(id);
        let metadata = fs::symlink_metadata(&path).with_context(|| format!("unknown job {id}"))?;
        if !is_private_directory(&metadata) {
            bail!("unsafe job directory");
        }
        Ok(path)
    }
    /// Confirm that a Unix control socket can be created and bound in this
    /// state directory before anything is reserved, so a host that denies
    /// Unix-domain sockets records no job and consumes no retry key. The
    /// temporary name is shorter than a job's socket path, which `open`
    /// already bounds, and is removed before returning.
    pub fn probe_control_socket(&self) -> Result<()> {
        use crate::platform::SocketStep;
        let name = format!(
            ".probe-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let Err((step, error)) = crate::platform::probe_unix_bind(&self.root.join(name)) else {
            return Ok(());
        };
        let step = match step {
            SocketStep::Create => "create",
            SocketStep::Bind => "bind",
        };
        let hint = if crate::platform::is_denial(&error) {
            ". Access was denied, for example by a host sandbox policy or directory \
             permissions. Only detached ProcLease jobs require a Unix-domain control socket"
        } else {
            ""
        };
        bail!(
            "cannot {step} a Unix control socket in the state directory: {error}{hint}; \
             nothing was launched and no job was recorded"
        )
    }

    fn reserve_launch(&self) -> Result<(String, PathBuf)> {
        loop {
            let token = uuid::Uuid::new_v4().simple().to_string();
            let id = token[..12].to_owned();
            // The launch lock protects this check through publication. Treat
            // even an empty directory or a dangling symlink as an occupied ID.
            match fs::symlink_metadata(self.root.join(&id)) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            let stage = self.root.join(format!("{LAUNCH_STAGE_PREFIX}{token}"));
            match DirBuilder::new().mode(0o700).create(&stage) {
                Ok(_) => return Ok((id, stage)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Create a bare job directory for tests that write synthetic records.
    #[cfg(test)]
    pub fn reserve(&self) -> Result<String> {
        let (id, stage) = self.reserve_launch()?;
        fs::rename(stage, self.root.join(&id))?;
        Ok(id)
    }

    /// Called under the launch lock. Publish complete metadata and the startup
    /// gate together. The caller starts its keeper after this returns.
    pub fn publish_launch(
        &self,
        build_launch: impl FnOnce(String) -> Launch,
    ) -> Result<(String, String)> {
        self.publish_launch_with(build_launch, atomic_json, File::sync_all)
    }

    fn publish_launch_with(
        &self,
        build_launch: impl FnOnce(String) -> Launch,
        write_record: impl FnOnce(&Path, &Record) -> Result<()>,
        sync_root: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<(String, String)> {
        let root = File::open(&self.root).context("cannot open state directory for publication")?;
        let (id, stage) = self.reserve_launch()?;
        let launch = build_launch(id.clone());
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut record = Record::new(&launch);
        let result = (|| -> Result<()> {
            atomic_json(&stage.join("launch.json"), &launch)?;
            write_record(&stage.join("record.json"), &record)?;
            atomic_json(&stage.join(STARTUP_GATE), &token)?;
            fs::rename(&stage, self.root.join(&id))?;
            Ok(())
        })();
        if let Err(error) = result {
            // A leftover stage is outside the job namespace and can be
            // collected by the next maintenance pass.
            let _ = fs::remove_dir_all(&stage);
            return Err(error);
        }
        if let Err(error) =
            sync_root(&root).with_context(|| format!("cannot sync publication of job {id}"))
        {
            // The job is visible, but its keeper has not started. Preserve
            // the error as a failed launch instead of leaving it in Starting.
            record.reason = Some(Reason::LaunchFailed);
            record.error = Some(format!("{error:#}"));
            record.finish();
            if let Err(save) = self.save(&record) {
                return Err(error.context(format!(
                    "cannot record failed launch for job {id}: {save:#}"
                )));
            }
            return Err(error);
        }
        Ok((id, token))
    }

    fn startup_gate(&self, id: &str) -> Result<Option<File>> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.job(id)?.join(STARTUP_GATE))
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            bail!("startup gate must be a private regular file owned by the current user");
        }
        Ok(Some(file))
    }

    /// Keep the gate locked through the keeper's first PID write. A delayed
    /// keeper must validate its own token against the still-published gate.
    pub fn lock_keeper_startup(&self, id: &str, token: Option<&str>) -> Result<Option<File>> {
        match (self.startup_gate(id)?, token) {
            (Some(gate), Some(token)) => self.lock_published_startup(id, token, gate).map(Some),
            // A helper invoked by a legacy launcher has no gate or token.
            (None, None) => Ok(None),
            _ => bail!("startup reservation is unavailable for job {id}"),
        }
    }

    fn lock_published_startup(&self, id: &str, token: &str, gate: File) -> Result<File> {
        gate.lock()?;
        let current = self
            .startup_gate(id)?
            .context("startup reservation was removed")?;
        if startup_token(&current)? != token {
            bail!("startup reservation is unavailable for job {id}");
        }
        Ok(gate)
    }

    /// Holding the root lock rules out an active launcher. The per-job gate
    /// orders removal against a keeper already spawned but yet to save its PID.
    fn recover_unclaimed_startup(
        &self,
        id: &str,
        dry_run: bool,
        report: &mut PruneReport,
    ) -> Result<()> {
        let Some(gate) = self.startup_gate(id)? else {
            return Ok(());
        };
        match gate.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        if !unclaimed_startup(&self.record(id)?) {
            return Ok(());
        }
        startup_token(&gate)?;
        if self.launch(id)?.id != id {
            bail!("launch names a different job ID; refusing to remove it");
        }
        report.candidates.push(id.to_owned());
        if !dry_run {
            let quarantine = self.quarantine(id)?;
            drop(gate);
            match fs::remove_dir_all(quarantine) {
                Ok(()) => report.removed.push(id.to_owned()),
                Err(error) => report
                    .warnings
                    .push(format!("{id}: cleanup deferred: {error:#}")),
            }
        }
        Ok(())
    }

    fn quarantine(&self, id: &str) -> Result<PathBuf> {
        let quarantine = self
            .root
            .join(format!(".prune-{id}-{}", uuid::Uuid::new_v4().simple()));
        // Remove the job from the retry namespace before recursive deletion.
        fs::rename(self.job(id)?, &quarantine)?;
        Ok(quarantine)
    }

    pub fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join(".lock"))?;
        file.lock()?;
        Ok(file)
    }
    /// Open the guard without following a symlink, without blocking on a FIFO,
    /// and only if it is a private regular file owned by the current user.
    fn retention_file(&self) -> Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join(RETENTION_GUARD))
            .context("cannot open retention guard")?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            bail!("retention guard must be a private regular file owned by the current user");
        }
        Ok(file)
    }

    /// Protect every current job directory from history collection. Called
    /// with the root launch lock held, before the selection scan, so no
    /// collection can run between the snapshot and protection. Collection
    /// holds the root lock too, so a failed attempt indicates an error rather
    /// than contention; it never blocks.
    pub fn protect_retention_locked(&self) -> Result<RetentionGuard> {
        let file = self.retention_file()?;
        file.try_lock_shared()
            .map_err(std::io::Error::from)
            .context("cannot protect selected jobs from history collection")?;
        Ok(RetentionGuard { _file: file })
    }

    /// An exclusive guard permitting job collection, or `None` while any
    /// bulk stop holds protection. Never blocks.
    fn collection_permit(&self) -> Result<Option<File>> {
        let file = self.retention_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error).context("cannot check retention guard"),
        }
    }

    pub fn prune(&self, dry_run: bool, completed_id: Option<&str>) -> Result<PruneReport> {
        let _lock = self.lock()?;
        self.prune_locked(dry_run, completed_id)
    }

    /// The root launch lock serializes collection with retry lookup/reservation.
    /// Quarantined directories are always retried; they left the job namespace
    /// before any bulk selection could protect them. Job directories are only
    /// collected while no bulk stop holds retention protection; otherwise the
    /// report is marked deferred and a later prune collects them.
    pub fn prune_locked(&self, dry_run: bool, completed_id: Option<&str>) -> Result<PruneReport> {
        let mut report = PruneReport::default();
        // Held until return. Protection is acquired only under the root lock,
        // which this caller holds, so it cannot begin during collection.
        let _permit = match self.collection_permit() {
            Ok(Some(permit)) => Some(permit),
            Ok(None) => {
                report.deferred = true;
                None
            }
            Err(error) => {
                report.deferred = true;
                report
                    .warnings
                    .push(format!("history collection deferred: {error:#}"));
                None
            }
        };
        let mut finished = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name
                .strip_prefix(LAUNCH_STAGE_PREFIX)
                .is_some_and(|token| lower_hex(token, 32))
            {
                // Holding the launch lock rules out a writer in this stage.
                // It never entered the job namespace or a bulk selection.
                if !dry_run {
                    let cleanup = (|| -> Result<()> {
                        if !is_private_directory(&fs::symlink_metadata(entry.path())?) {
                            bail!("unsafe launch staging directory");
                        }
                        fs::remove_dir_all(entry.path())?;
                        Ok(())
                    })();
                    if let Err(error) = cleanup {
                        report.warnings.push(format!(
                            "{name}: launch staging cleanup deferred: {error:#}"
                        ));
                    }
                }
                continue;
            }
            if let Some(id) = quarantined_id(&name) {
                // Only the reserved quarantine namespace is retried. Jobs enter
                // it atomically after verification, before recursive deletion.
                let result = (|| -> Result<()> {
                    let metadata = fs::symlink_metadata(entry.path())?;
                    if !is_private_directory(&metadata) {
                        bail!("unsafe history quarantine directory");
                    }
                    report.candidates.push(id.to_owned());
                    if !dry_run {
                        fs::remove_dir_all(entry.path())?;
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) if !dry_run => report.removed.push(id.to_owned()),
                    Ok(()) => (),
                    Err(error) => report
                        .warnings
                        .push(format!("{id}: cleanup deferred: {error:#}")),
                }
                continue;
            }
            if !valid_id(&name) {
                continue;
            }
            let result = (|| -> Result<Option<(u64, String)>> {
                let dir = self.job(&name)?;
                if unpublished_reservation(&dir)? {
                    return Ok(None);
                }
                let record = self.record(&name)?;
                if unclaimed_startup(&record) && (dry_run || !report.deferred) {
                    self.recover_unclaimed_startup(&name, dry_run, &mut report)?;
                    return Ok(None);
                }
                // No process of an earlier boot of this machine remains, so
                // neither saved PIDs nor a final record are needed. Without a
                // completion time, the last lifecycle write dates the record.
                if crate::platform::from_earlier_boot(
                    record.machine_context.as_deref(),
                    record.boot_context.as_deref(),
                ) {
                    return Ok(record
                        .finished_at_ms
                        .or_else(|| self.record_written_ms(&name))
                        .map(|time| (time, name.clone())));
                }
                if record.state.active() || record.state == State::Unknown {
                    return Ok(None);
                }
                let Some(time) = record.finished_at_ms else {
                    return Ok(None);
                };
                // The marker is set by the keeper's final write only after
                // group KILL, guardian reaping and an observation that found
                // the group absent, so no supervised process or lifecycle
                // writer remains. No saved PID is interpreted, so this holds
                // after a reboot or from another PID context.
                if record.finalized_by_keeper {
                    return Ok(Some((time, name.clone())));
                }
                // Unfinalized terminal records (earlier versions, a keeper
                // that did not complete its final write, or one that could not
                // observe its group absent) need verified absence.
                let own_completion =
                    completed_id == Some(name.as_str()) && record.keeper_pid == std::process::id();
                // Absence of saved PIDs is meaningful only in their own PID
                // space; otherwise the record is preserved. A keeper finishing
                // its own job saved these PIDs itself.
                let comparable = own_completion
                    || crate::platform::pid_numbers_comparable(record.pid_context.as_deref());
                if !own_completion
                    && !never_supervised(&record)
                    && !(comparable && process_is_absent(record.keeper_pid))
                {
                    return Ok(None);
                }
                if record
                    .guardian_pid
                    .is_some_and(|pid| pid <= 1 || !comparable || !group_is_absent(pid))
                {
                    return Ok(None);
                }
                Ok(Some((time, name.clone())))
            })();
            match result {
                Ok(Some(job)) => finished.push(job),
                Ok(None) => (),
                Err(error) => report
                    .warnings
                    .push(format!("{name}: history preserved: {error:#}")),
            }
        }
        finished.sort();
        if report.deferred && !dry_run {
            return Ok(report);
        }
        let excess = finished.len().saturating_sub(HISTORY_MAX_FINISHED);
        let now = crate::model::now_ms();
        for (index, (time, id)) in finished.into_iter().enumerate() {
            if index >= excess && now.saturating_sub(time) < HISTORY_MAX_AGE_MS {
                continue;
            }
            report.candidates.push(id.clone());
            if dry_run {
                continue;
            }
            let result = self
                .quarantine(&id)
                .and_then(|path| Ok(fs::remove_dir_all(path)?));
            match result {
                Ok(()) => report.removed.push(id),
                Err(error) => report
                    .warnings
                    .push(format!("{id}: cleanup deferred: {error:#}")),
            }
        }
        Ok(report)
    }

    pub fn record(&self, id: &str) -> Result<Record> {
        let mut record: Record = read_json(&self.job(id)?.join("record.json"))?;
        // A record is addressed only by its directory. A record naming another
        // job must never redirect selection, observation or control to it.
        if record.id != id {
            bail!("record names a different job ID; refusing to use it");
        }
        if record.state != State::Starting {
            record.logs_truncated |= self.capture_truncated(id)?;
        }
        Ok(record)
    }
    pub fn capture_truncated(&self, id: &str) -> Result<bool> {
        let path = self.job(id)?.join("capture.status");
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !file.metadata()?.is_file() {
            bail!("capture.status must be a regular file");
        }
        let mut value = [0u8; 1];
        file.read_exact(&mut value)?;
        match value[0] {
            b'0' => Ok(false),
            b'1' => Ok(true),
            _ => bail!("invalid capture status"),
        }
    }
    pub fn launch(&self, id: &str) -> Result<Launch> {
        read_json(&self.job(id)?.join("launch.json"))
    }
    pub fn save(&self, record: &Record) -> Result<()> {
        atomic_json(&self.job(&record.id)?.join("record.json"), record)
    }
    /// Called under the launch lock. Unpublished reservations cannot have
    /// launched a process; ambiguous unreadable metadata still fails closed.
    pub fn find_retry(&self, key: &str) -> Result<Option<(Launch, Record)>> {
        let mut found = None;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().to_string();
            if !valid_id(&id) {
                continue;
            }
            let dir = self.job(&id)?;
            if unpublished_reservation(&dir)? {
                continue;
            }
            let launch = self
                .launch(&id)
                .with_context(|| format!("cannot safely resolve retry key: {id}"))?;
            if launch.key.as_deref() == Some(key) {
                if found.is_some() {
                    bail!("retry key belongs to multiple jobs; inspect state before retrying");
                }
                found = Some((launch, self.observed_record(&id)?));
            }
        }
        Ok(found)
    }
    pub fn observed_record(&self, id: &str) -> Result<Record> {
        self.observed_record_until(id, Instant::now() + OBSERVE_CONNECT)
    }
    /// `observed_record` with a caller-supplied absolute probe deadline, so a
    /// bounded caller (such as a readiness wait) can keep its overall budget.
    pub fn observed_record_until(&self, id: &str, probe_deadline: Instant) -> Result<Record> {
        // Observation only: never signal an OS PID copied from disk.
        // The probe connect is bounded; scans hold the root lock while probing.
        // A file endpoint is live only while its guardian holds the control
        // lock; that check never blocks. Each job uses only its own transport.
        self.observe_with_probe(id, probe_deadline, |job, transport| match transport {
            Transport::Socket => {
                crate::platform::connect_unix(&job.join("ctl.sock"), probe_deadline).map(drop)
            }
            Transport::File => crate::filectl::endpoint_live(job),
        })
    }

    fn observe_with_probe(
        &self,
        id: &str,
        probe_deadline: Instant,
        mut probe_endpoint: impl FnMut(&Path, Transport) -> std::io::Result<()>,
    ) -> Result<Record> {
        let mut record = self.record(id)?;
        if !record.state.active() {
            return Ok(record);
        }
        let job = self.job(id)?;
        if let Err(mut error) = probe_endpoint(&job, record.transport) {
            let was_starting = record.state == State::Starting;
            // Normal teardown closes the endpoint before publishing completion.
            // Use the current record before interpreting an unavailable endpoint.
            record = self.record(id)?;
            if !record.state.active() {
                return Ok(record);
            }
            if was_starting && record.state == State::Running && Instant::now() < probe_deadline {
                // The endpoint may have become available during startup. Use
                // the original deadline and reread again if teardown wins.
                match probe_endpoint(&job, record.transport) {
                    Ok(()) if Instant::now() < probe_deadline => return Ok(record),
                    Ok(()) => error = std::io::ErrorKind::TimedOut.into(),
                    Err(retry_error) => error = retry_error,
                }
                record = self.record(id)?;
                if !record.state.active() {
                    return Ok(record);
                }
            }
            // An earlier boot of this machine ended every process it ran.
            if crate::platform::from_earlier_boot(
                record.machine_context.as_deref(),
                record.boot_context.as_deref(),
            ) {
                self.finish_unobserved(
                    id,
                    &mut record,
                    "supervision ended with an earlier boot of this machine; \
                     no process from that boot can still be running",
                );
                return Ok(record);
            }
            // Saved PIDs are probed only from the PID space they were saved in.
            let comparable = crate::platform::pid_numbers_comparable(record.pid_context.as_deref());
            let unavailable = || {
                let mut message = format!(
                    "control endpoint unavailable ({}); cleanup is not verified",
                    error.kind()
                );
                if !comparable {
                    message.push_str(
                        "; its saved PIDs belong to another or unverifiable PID context \
                         (for example a sandbox that runs each tool call in its own PID \
                         namespace) and are not probed from here",
                    );
                }
                message
            };
            if record.state == State::Stopping
                && comparable
                && record.guardian_pid.is_some_and(group_is_absent)
            {
                record.finish();
                // The exact finish time is unknown, even though the group
                // was observed absent.
                record.finished_at_ms = None;
                if process_is_absent(record.keeper_pid) {
                    // No lifecycle writer remains. Reuse the persisted
                    // shutdown write as a stable display anchor, including
                    // for records left by older versions. Never rewrite
                    // lifecycle state or invent an exact completion time.
                    record.last_lifecycle_write_ms = self.record_written_ms(id);
                }
            } else if record.state == State::Stopping {
                // The endpoint can close before the keeper's final write.
                // Give it one window from the last lifecycle write. Time
                // passing does not establish that the group is gone.
                let within_window = self.within_finalization_window(id);
                if within_window && comparable {
                    return Ok(record);
                }
                let mut message = unavailable();
                if within_window {
                    message.push_str("; awaiting the supervisor's final record");
                } else {
                    record.state = State::Unknown;
                }
                record.error = Some(match record.error.take() {
                    Some(previous) => format!("{previous}; {message}"),
                    None => message,
                });
            } else if record.state != State::Starting
                || crate::model::now_ms().saturating_sub(record.created_at_ms) > 5_000
            {
                if comparable && supervision_absent(&record) {
                    // Both supervisors ended without a final record, for
                    // example when a sandbox or the OS killed them together.
                    // Absence is observed, not inferred from the endpoint.
                    self.finish_unobserved(
                        id,
                        &mut record,
                        "supervision ended without a final record; the keeper, the managed \
                         process group and the command were observed absent",
                    );
                } else {
                    record.state = State::Unknown;
                    record.error = Some(unavailable());
                }
            }
        }
        Ok(record)
    }
    /// Present an active record whose supervision is proven over as
    /// finished, without rewriting it. The exact completion time is unknown,
    /// so `finished_at_ms` stays empty; the last lifecycle write anchors the
    /// recent-history window, and a missing or future write time keeps the
    /// record visible.
    fn finish_unobserved(&self, id: &str, record: &mut Record, note: &str) {
        record.finish();
        record.finished_at_ms = None;
        record.last_lifecycle_write_ms = self.record_written_ms(id);
        record.error = Some(match record.error.take() {
            Some(previous) => format!("{previous}; {note}"),
            None => note.to_owned(),
        });
    }
    /// The last lifecycle write in milliseconds since the epoch, if known and
    /// not in the future.
    fn record_written_ms(&self, id: &str) -> Option<u64> {
        self.record_written_at(id)
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|age| u64::try_from(age.as_millis()).ok())
            .filter(|&time| time <= crate::model::now_ms())
    }
    /// Modification time of a job's regular `record.json`, the time of its
    /// last lifecycle write.
    fn record_written_at(&self, id: &str) -> Option<std::time::SystemTime> {
        fs::symlink_metadata(self.job(id).ok()?.join("record.json"))
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|metadata| metadata.modified().ok())
    }
    /// Whether the last lifecycle write is recent enough that a healthy
    /// supervisor may still be finalizing: within the stop bound for this
    /// job's grace (capped at `MAX_GRACE_MS`, plus 2s). Unreadable launch
    /// metadata and a missing, unreadable or future write time fail closed.
    fn within_finalization_window(&self, id: &str) -> bool {
        let Ok(launch) = self.launch(id) else {
            return false;
        };
        let Some(written) = self.record_written_at(id) else {
            return false;
        };
        std::time::SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age <= crate::lifecycle::stop_bound(launch.grace_ms))
    }
    pub fn list(&self) -> Result<(Vec<Record>, Vec<String>)> {
        let mut jobs = Vec::new();
        let mut warnings = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().to_string();
            if !valid_id(&id) {
                continue;
            }
            if self
                .job(&id)
                .is_ok_and(|dir| unpublished_reservation(&dir).unwrap_or(false))
            {
                continue;
            }
            match self.observed_record(&id) {
                Ok(record) => jobs.push(record),
                Err(error) => warnings.push(format!("{id}: {error}")),
            }
        }
        jobs.sort_by_key(|job| job.created_at_ms);
        Ok((jobs, warnings))
    }
}

fn startup_token(file: &File) -> Result<String> {
    // A generated token is 32 digits plus two quotes and the final newline.
    // Read one byte beyond that maximum so excess data cannot be ignored.
    let mut bytes = Vec::new();
    file.take(36).read_to_end(&mut bytes)?;
    if bytes.len() > 35 {
        bail!("startup reservation token is too large");
    }
    let token: String = serde_json::from_slice(&bytes)?;
    if !lower_hex(&token, 32) {
        bail!("invalid startup reservation token");
    }
    Ok(token)
}

pub fn unclaimed_startup(record: &Record) -> bool {
    record.state == State::Starting && no_saved_pids(record)
}

fn no_saved_pids(record: &Record) -> bool {
    record.keeper_pid == 0 && record.guardian_pid.is_none() && record.command_pid.is_none()
}

/// A failed launch recorded before the keeper saved its PID. The keeper saves
/// its PID before spawning a guardian, so this record has no process to verify.
fn never_supervised(record: &Record) -> bool {
    record.state == State::Failed
        && record.reason == Some(Reason::LaunchFailed)
        && no_saved_pids(record)
}

/// Whether the keeper, guardian's process group and command are all observed
/// absent in this PID context. A missing PID can mean its writer died before
/// recording it, so it cannot establish absence.
fn supervision_absent(record: &Record) -> bool {
    process_is_absent(record.keeper_pid)
        && record
            .guardian_pid
            .is_some_and(|pid| pid > 1 && group_is_absent(pid))
        && record.command_pid.is_some_and(process_is_absent)
}

fn group_is_absent(pid: u32) -> bool {
    matches!(crate::platform::group_has_live_members(pid), Ok(false))
}

fn process_is_absent(pid: u32) -> bool {
    pid > 1
        && unsafe { libc::kill(pid as i32, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn quarantined_id(name: &str) -> Option<&str> {
    let (id, uuid) = name.strip_prefix(".prune-")?.split_once('-')?;
    (valid_id(id) && lower_hex(uuid, 32)).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{now_ms, Mode};

    fn store() -> (tempfile::TempDir, Store) {
        let mut builder = tempfile::Builder::new();
        builder.prefix("u");
        let dir = match std::env::var_os("PROCLEASE_TEST_ROOT") {
            Some(root) => {
                fs::create_dir_all(&root).unwrap();
                builder.tempdir_in(root).unwrap()
            }
            None => builder.tempdir().unwrap(),
        };
        let store = Store::open(dir.path().join("s")).unwrap();
        (dir, store)
    }

    fn launch(id: String) -> Launch {
        let now = now_ms();
        Launch {
            id,
            argv: vec!["/usr/bin/true".into()],
            cwd: "/".into(),
            owner: "test".into(),
            task: None,
            name: None,
            url: None,
            key: None,
            fingerprint: String::new(),
            created_at_ms: now,
            expires_at_ms: now + 60_000,
            grace_ms: 100,
            log_limit_bytes: 1024,
            mode: Mode::Detached,
            transport: Transport::Socket,
        }
    }

    #[test]
    fn interrupted_launch_write_leaves_retry_key_available() {
        let (_dir, store) = store();
        let key = "interrupted";
        let build = |id| {
            let mut launch = launch(id);
            launch.key = Some(key.into());
            launch
        };
        let attempt = {
            let _lock = store.lock().unwrap();
            std::panic::catch_unwind(|| {
                store.publish_launch_with(
                    build,
                    |_, _| panic!("interrupted before record write"),
                    File::sync_all,
                )
            })
        };
        assert_eq!(
            attempt.unwrap_err().downcast_ref::<&str>(),
            Some(&"interrupted before record write")
        );

        // A new invocation acquires the lock after the interrupted writer.
        let _lock = store.lock().unwrap();
        assert!(store.find_retry(key).unwrap().is_none());
        let pending = fs::read_dir(&store.root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(LAUNCH_STAGE_PREFIX)
            })
            .unwrap();
        let staged: Launch = read_json(&pending.join("launch.json")).unwrap();
        assert_eq!(staged.key.as_deref(), Some(key));
        assert!(!pending.join("record.json").exists());
        let (jobs, warnings) = store.list().unwrap();
        assert!(jobs.is_empty() && warnings.is_empty(), "{warnings:?}");

        store.prune_locked(true, None).unwrap();
        assert!(pending.exists());
        let report = store.prune_locked(false, None).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(!pending.exists());
        let (published, _) = store.publish_launch(build).unwrap();
        let (launch, record) = store.find_retry(key).unwrap().unwrap();
        assert_eq!(launch.id, published);
        assert_eq!(record.id, published);
        assert_eq!(record.state, State::Starting);

        // Missing metadata on a published job is still ambiguous.
        fs::remove_file(store.job(&published).unwrap().join("record.json")).unwrap();
        assert!(store.find_retry(key).is_err());
    }

    #[test]
    fn failed_publication_sync_records_a_failed_launch() {
        let (_dir, store) = store();
        let _lock = store.lock().unwrap();
        let key = "sync-failure";
        let error = store
            .publish_launch_with(
                |id| {
                    let mut launch = launch(id);
                    launch.key = Some(key.into());
                    launch
                },
                atomic_json,
                |_| Err(std::io::Error::other("injected directory sync failure")),
            )
            .unwrap_err();
        let (launch, record) = store.find_retry(key).unwrap().unwrap();
        assert_eq!(record.id, launch.id);
        assert_eq!(record.state, State::Failed);
        assert_eq!(record.reason, Some(Reason::LaunchFailed));
        assert_eq!(record.keeper_pid, 0);
        assert_eq!(record.error.as_deref(), Some(format!("{error:#}").as_str()));
        assert!(error.to_string().contains(&record.id));
    }

    #[test]
    fn interrupted_publication_recovery_waits_for_a_keeper_claim() {
        let (_dir, store) = store();
        let key = "interrupted-before-keeper-claim";
        let (id, token) = {
            let _lock = store.lock().unwrap();
            store
                .publish_launch(|id| {
                    let mut launch = launch(id);
                    launch.key = Some(key.into());
                    launch
                })
                .unwrap()
        };
        // A keeper can have started while the launcher was alive. Its gate
        // protects the reservation until there is durable evidence of a claim.
        let gate = store
            .lock_keeper_startup(&id, Some(&token))
            .unwrap()
            .unwrap();
        let _retry_lock = store.lock().unwrap();
        assert!(store.prune_locked(false, None).unwrap().removed.is_empty());
        assert_eq!(store.find_retry(key).unwrap().unwrap().1.id, id);

        // The keeper gone before claiming has no remaining authority. A dry
        // run predicts recovery, and collection releases the key immediately.
        drop(gate);
        assert_eq!(
            store
                .prune_locked(true, None)
                .unwrap()
                .candidates
                .as_slice(),
            std::slice::from_ref(&id)
        );
        assert!(store.find_retry(key).unwrap().is_some());
        assert_eq!(
            store.prune_locked(false, None).unwrap().removed.as_slice(),
            std::slice::from_ref(&id)
        );
        assert!(store.find_retry(key).unwrap().is_none());
        assert!(store.lock_keeper_startup(&id, Some(&token)).is_err());
    }

    #[test]
    fn keeper_with_open_gate_cannot_claim_a_replacement_job() {
        let (_dir, store) = store();
        let _lock = store.lock().unwrap();
        let (id, token) = store.publish_launch(launch).unwrap();
        let launch = store.launch(&id).unwrap();
        // The keeper opened the original gate before the collector acquired it.
        let old_gate = store.startup_gate(&id).unwrap().unwrap();
        let report = store.prune_locked(false, None).unwrap();
        assert_eq!(report.removed.as_slice(), std::slice::from_ref(&id));

        // Simulate the short ID being allocated again before the keeper locks
        // its old descriptor. The replacement has a distinct startup token.
        let replacement = store.root.join(&id);
        let replacement_token = uuid::Uuid::new_v4().simple().to_string();
        private_directory(&replacement).unwrap();
        atomic_json(&replacement.join(STARTUP_GATE), &replacement_token).unwrap();
        atomic_json(&replacement.join("launch.json"), &launch).unwrap();
        store.save(&Record::new(&launch)).unwrap();

        assert!(store.lock_published_startup(&id, &token, old_gate).is_err());
        assert!(store
            .lock_keeper_startup(&id, Some(&replacement_token))
            .is_ok());
        assert!(unclaimed_startup(&store.record(&id).unwrap()));
    }

    #[test]
    fn completion_published_during_failed_probe_takes_precedence() {
        let (_dir, store) = store();
        let id = store.reserve().unwrap();
        let mut record = Record::new(&launch(id.clone()));
        record.state = State::Running;
        store.save(&record).unwrap();

        let observed = store
            .observe_with_probe(&id, Instant::now() + OBSERVE_CONNECT, |_, _| {
                // The initial read saw Running. The keeper publishes completion
                // before the probe returns without a live endpoint.
                record.reason = Some(Reason::CommandExit);
                record.exit_code = Some(0);
                record.finish();
                record.finalized_by_keeper = true;
                store.save(&record).unwrap();
                Err(std::io::ErrorKind::ConnectionRefused.into())
            })
            .unwrap();

        assert_eq!(observed.state, State::Exited);
        assert_eq!(observed.reason, Some(Reason::CommandExit));
        assert_eq!(observed.exit_code, Some(0));
        assert_eq!(observed.finished_at_ms, record.finished_at_ms);
        assert!(observed.finalized_by_keeper);
        assert!(observed.error.is_none());
    }

    #[test]
    fn running_published_during_failed_starting_probe_gets_a_fresh_probe() {
        let (_dir, store) = store();
        let id = store.reserve().unwrap();
        let mut launch = launch(id.clone());
        launch.created_at_ms = now_ms() - 6_000;
        let mut record = Record::new(&launch);
        store.save(&record).unwrap();

        let mut attempts = 0;
        let mut endpoint = None;
        let observed = store
            .observe_with_probe(&id, Instant::now() + OBSERVE_CONNECT, |job, transport| {
                assert_eq!(transport, Transport::Socket);
                attempts += 1;
                let path = job.join("ctl.sock");
                let result = std::os::unix::net::UnixStream::connect(&path).map(drop);
                if attempts == 1 {
                    assert!(result.is_err());
                    endpoint = Some(std::os::unix::net::UnixListener::bind(path).unwrap());
                    record.state = State::Running;
                    store.save(&record).unwrap();
                }
                result
            })
            .unwrap();

        assert_eq!(observed.state, State::Running);
        assert!(observed.error.is_none());
        assert_eq!(attempts, 2);
    }

    #[test]
    fn fresh_file_probe_respects_the_original_deadline() {
        use std::time::Duration;

        let (_dir, store) = store();
        let id = store.reserve().unwrap();
        let mut launch = launch(id.clone());
        launch.mode = Mode::Foreground;
        launch.transport = Transport::File;
        for budget_available in [true, false] {
            let mut record = Record::new(&launch);
            store.save(&record).unwrap();
            let deadline = Instant::now()
                + if budget_available {
                    Duration::from_secs(2)
                } else {
                    Duration::from_millis(20)
                };
            let mut attempts = 0;
            let mut endpoint = None;
            let observed = store
                .observe_with_probe(&id, deadline, |job, transport| {
                    assert_eq!(transport, Transport::File);
                    attempts += 1;
                    let result = crate::filectl::endpoint_live(job);
                    if attempts == 1 {
                        assert!(result.is_err());
                        endpoint = Some(crate::filectl::Endpoint::create(job, &id).unwrap());
                        record.state = State::Running;
                        store.save(&record).unwrap();
                        if !budget_available {
                            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                        }
                    }
                    result
                })
                .unwrap();

            if budget_available {
                assert_eq!(observed.state, State::Running);
                assert_eq!(attempts, 2);
            } else {
                assert_eq!(observed.state, State::Unknown);
                assert_eq!(attempts, 1);
            }
            drop(endpoint);
            crate::filectl::remove(&store.job(&id).unwrap());
        }
    }

    #[test]
    fn successful_startup_reprobe_after_deadline_is_unverified() {
        let (_dir, store) = store();
        let id = store.reserve().unwrap();
        let mut record = Record::new(&launch(id.clone()));
        store.save(&record).unwrap();
        let deadline = Instant::now() + OBSERVE_CONNECT;
        let mut attempts = 0;
        let observed = store
            .observe_with_probe(&id, deadline, |_, _| {
                attempts += 1;
                if attempts == 1 {
                    record.state = State::Running;
                    store.save(&record).unwrap();
                    return Err(std::io::ErrorKind::ConnectionRefused.into());
                }
                // A nonblocking connect that retries a full backlog can succeed
                // at the deadline. Observation must still discard that result.
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                Ok(())
            })
            .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(observed.state, State::Unknown);
        assert!(observed.error.unwrap().contains("timed out"));
    }
}
