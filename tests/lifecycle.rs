#![cfg(unix)]

use serde_json::Value;
use std::{
    fs,
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("p");
        let dir = if let Some(root) = std::env::var_os("PROCLEASE_TEST_ROOT") {
            fs::create_dir_all(&root).unwrap();
            builder.tempdir_in(root).unwrap()
        } else {
            builder.tempdir().unwrap()
        };
        let state = dir.path().join("s");
        Self { dir, state }
    }
    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_proclease"));
        cmd.arg("--state-dir").arg(&self.state);
        cmd
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = self.cli();
        cmd.arg("--json").args(args);
        cmd
    }
    fn call(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        parse(&output)
    }
    fn start(&self, mode: &str, ttl: &str) -> (String, PathBuf) {
        let ready = self
            .dir
            .path()
            .join(format!("r-{}.json", uuid::Uuid::new_v4().simple()));
        let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
        let result = self.call(&[
            "run",
            "--ttl",
            ttl,
            "--grace",
            "100ms",
            "--owner",
            "test",
            "--",
            "/usr/bin/python3",
            service.to_str().unwrap(),
            mode,
            ready.to_str().unwrap(),
        ]);
        let id = result["job"]["id"].as_str().unwrap().to_owned();
        (id, ready)
    }
    fn job(&self, id: &str) -> Value {
        self.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == id)
            .unwrap()
            .clone()
    }
    #[track_caller]
    fn terminal(&self, id: &str) -> Value {
        self.terminal_within(id, Duration::from_secs(8))
    }
    #[track_caller]
    fn terminal_within(&self, id: &str, timeout: Duration) -> Value {
        wait_for(timeout, || {
            let job = self.job(id);
            match job["state"].as_str().unwrap() {
                "stopped" | "expired" | "exited" | "failed" | "interrupted" => Some(job),
                _ => None,
            }
        })
    }
    fn finished_template(&self) -> (Value, Value) {
        self.template(&["run", "--grace", "100ms", "--", "/usr/bin/true"])
    }
    /// Run a short command, then remove its job and return its records.
    /// The launch record carries this test process's context fingerprint.
    fn template(&self, args: &[&str]) -> (Value, Value) {
        let result = self.call(args);
        let id = result["job"]["id"].as_str().unwrap();
        let record = self.terminal(id);
        let pid = record["keeper_pid"].as_u64().unwrap() as i32;
        wait(|| {
            (unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(())
        });
        let dir = self.state.join(id);
        let record = serde_json::from_slice(&fs::read(dir.join("record.json")).unwrap()).unwrap();
        let launch = serde_json::from_slice(&fs::read(dir.join("launch.json")).unwrap()).unwrap();
        fs::remove_dir_all(dir).unwrap();
        (record, launch)
    }
    fn seed_history(&self, id: &str, record: &Value, launch: &Value, finished: u64) {
        let mut record = record.clone();
        record["id"] = serde_json::json!(id);
        record["finished_at_ms"] = serde_json::json!(finished);
        let mut launch = launch.clone();
        launch["id"] = serde_json::json!(id);
        self.seed_files(
            id,
            &[
                ("record.json", serde_json::to_vec(&record).unwrap()),
                ("launch.json", serde_json::to_vec(&launch).unwrap()),
                ("output.log", b"retained test output".to_vec()),
            ],
        );
    }
    /// Seed the metadata of a launch before its keeper starts, with the
    /// persisted lease shifted to begin at `created`.
    fn seed_starting(&self, id: &str, record: &Value, launch: &Value, created: u64) {
        let ttl =
            launch["expires_at_ms"].as_u64().unwrap() - launch["created_at_ms"].as_u64().unwrap();
        let mut launch = launch.clone();
        launch["id"] = serde_json::json!(id);
        launch["created_at_ms"] = serde_json::json!(created);
        launch["expires_at_ms"] = serde_json::json!(created + ttl);
        let mut record = record.clone();
        for (field, value) in [
            ("id", serde_json::json!(id)),
            ("created_at_ms", launch["created_at_ms"].clone()),
            ("expires_at_ms", launch["expires_at_ms"].clone()),
            ("state", serde_json::json!("starting")),
            ("keeper_pid", serde_json::json!(0)),
            ("logs_truncated", serde_json::json!(false)),
            ("finalized_by_keeper", serde_json::json!(false)),
        ] {
            record[field] = value;
        }
        for field in [
            "reason",
            "guardian_pid",
            "command_pid",
            "pid_context",
            "machine_context",
            "boot_context",
            "exit_code",
            "finished_at_ms",
            "error",
        ] {
            record[field] = Value::Null;
        }
        self.seed_files(
            id,
            &[
                ("record.json", serde_json::to_vec(&record).unwrap()),
                ("launch.json", serde_json::to_vec(&launch).unwrap()),
            ],
        );
    }
    fn seed_files(&self, id: &str, files: &[(&str, Vec<u8>)]) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.state.join(id);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        for (name, bytes) in files {
            fs::write(dir.join(name), bytes).unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    /// Run the hidden keeper in the foreground for a seeded starting job. It
    /// returns only after its guardian group is cleaned up and state is final.
    fn keep(&self, id: &str) -> (Output, Value) {
        let output = self.command(&["__keeper", id]).output().unwrap();
        let record =
            serde_json::from_slice(&fs::read(self.state.join(id).join("record.json")).unwrap())
                .unwrap();
        (output, record)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !self.state.exists() {
            return;
        }
        if thread::panicking() {
            if let Ok(entries) = fs::read_dir(&self.state) {
                for entry in entries.flatten() {
                    for name in ["record.json", "supervisor.log", "output.log"] {
                        if let Ok(content) = fs::read(entry.path().join(name)) {
                            eprintln!(
                                "fixture {} / {name}: {}",
                                entry.file_name().to_string_lossy(),
                                String::from_utf8_lossy(&content[..content.len().min(8192)])
                            );
                        }
                    }
                }
            }
        }
        let output = self.command(&["list"]).output().unwrap();
        if let Ok(value) = serde_json::from_slice::<Value>(&output.stdout) {
            if let Some(jobs) = value["jobs"].as_array() {
                for job in jobs {
                    if let Some(id) = job["id"].as_str() {
                        let _ = self.command(&["stop", id]).output();
                    }
                }
            }
        }
        // A job can be observed as finished, and `stop` can return, before its
        // keeper has made its final record write, removed its socket and
        // collected history under the root lock. Deleting the tree in that
        // window races those writes and leaves partial job directories. Wait
        // for every supervisor of this state; never delete beneath a live one.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let live = self.supervisors();
            if live.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                self.dir.disable_cleanup(true);
                let message = format!(
                    "supervisors {live:?} still own fixture state; retained {}",
                    self.dir.path().display()
                );
                if thread::panicking() {
                    eprintln!("{message}");
                } else {
                    panic!("{message}");
                }
                return;
            }
            thread::sleep(Duration::from_millis(35));
        }
    }
}

impl Fixture {
    /// Live keeper/guardian processes whose argument vector names this
    /// fixture's canonical state root. Identification uses the running
    /// process, not PIDs copied from (possibly seeded) records, and never
    /// sends a signal.
    fn supervisors(&self) -> Vec<u32> {
        match fs::canonicalize(&self.state) {
            Ok(root) => supervisors_of(&root),
            Err(_) => Vec::new(),
        }
    }
}

/// Running (non-zombie) keeper/guardian processes whose argument vector names
/// `root`, a canonical state root. Matching is by the live process's argv, not
/// by PID alone, so a recycled PID owned by an unrelated process never matches,
/// and an exited but unreaped (zombie) supervisor, which can no longer write,
/// is not reported. Works after `root` has been deleted.
fn supervisors_of(root: &std::path::Path) -> Vec<u32> {
    use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    let mut live: Vec<u32> = system
        .processes()
        .iter()
        .filter(|(_, process)| {
            let cmd = process.cmd();
            process.status() != ProcessStatus::Zombie
                && process.thread_kind().is_none()
                && cmd.len() >= 5
                && cmd[1] == "--state-dir"
                && root == std::path::Path::new(&cmd[2])
                && match cmd[3].to_str() {
                    Some("__keeper") => {
                        cmd.len() == 5 || (cmd.len() == 7 && cmd[5] == "--startup-token")
                    }
                    Some("__guard") => cmd.len() == 5,
                    _ => false,
                }
        })
        .map(|(pid, _)| pid.as_u32())
        .collect();
    live.sort_unstable();
    live
}

fn parse(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("invalid JSON: {}", String::from_utf8_lossy(&output.stdout)))
}

#[track_caller]
fn wait<T>(predicate: impl FnMut() -> Option<T>) -> T {
    wait_for(Duration::from_secs(8), predicate)
}

#[track_caller]
fn wait_for<T>(timeout: Duration, mut predicate: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = predicate() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for lifecycle condition"
        );
        thread::sleep(Duration::from_millis(35));
    }
}

#[track_caller]
fn ready(path: &std::path::Path) -> Value {
    wait(|| {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    })
}

#[track_caller]
fn assert_port_closed(info: &Value) {
    let address: SocketAddr = format!("127.0.0.1:{}", info["port"].as_u64().unwrap())
        .parse()
        .unwrap();
    wait(|| {
        if TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err() {
            Some(())
        } else {
            None
        }
    });
}

#[test]
fn expiry_kills_term_resistant_children_after_launcher_returns() {
    let fixture = Fixture::new();
    let started = Instant::now();
    // The readiness helper allows eight seconds for cold interpreter startup.
    // Keep that inside the lease; expiry must not race the readiness assertion.
    let (id, path) = fixture.start("stubborn", "10s");
    eprintln!(
        "expiry fixture: launch returned after {:?}",
        started.elapsed()
    );
    let info = ready(&path);
    eprintln!("expiry fixture: ready after {:?}", started.elapsed());
    let expiry = fixture.job(&id)["expires_at_ms"].as_u64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // Bound cleanup relative to the actual expiry, not the time startup took.
    let remaining = Duration::from_millis(expiry.saturating_sub(now));
    let job = fixture.terminal_within(&id, remaining + Duration::from_secs(2));
    eprintln!("expiry fixture: terminal after {:?}", started.elapsed());
    assert_eq!(job["state"], "expired");
    assert_eq!(job["reason"], "deadline");
    assert_port_closed(&info);
}

#[test]
fn expiry_does_not_wait_for_application_readiness() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("should-not-be-ready");
    let result = fixture.call(&[
        "run",
        "--ttl",
        "500ms",
        "--grace",
        "100ms",
        "--",
        "/bin/sh",
        "-c",
        "sleep 30; printf ready > \"$1\"",
        "startup-fixture",
        marker.to_str().unwrap(),
    ]);
    let id = result["job"]["id"].as_str().unwrap();
    let job = fixture.terminal(id);
    assert_eq!(job["state"], "expired");
    assert_eq!(job["reason"], "deadline");
    // Under heavy load the short lease can pass before the guardian spawns
    // the command; it then expires without ever starting it.
    let Some(pid) = result["job"]["command_pid"].as_u64() else {
        assert!(job["command_pid"].is_null());
        assert!(!marker.exists());
        return;
    };
    let pid = pid as i32;
    wait(|| {
        if unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            Some(())
        } else {
            None
        }
    });
    assert!(!marker.exists(), "expiry must prevent later readiness");
}

#[test]
fn default_views_show_recent_completion_then_history_but_keep_unverified_jobs() {
    let fixture = Fixture::new();
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "history-job",
        "--",
        "/bin/sleep",
        "30",
    ];
    let launched = fixture.call(&args);
    let id = launched["job"]["id"].as_str().unwrap();
    assert_eq!(fixture.call(&["list"])["jobs"][0]["id"], id);
    assert_eq!(fixture.call(&["stop", id])["job"]["state"], "stopped");

    for view in [&["list"][..], &["watch", "--once"][..]] {
        assert_eq!(fixture.call(view)["jobs"][0]["state"], "stopped");
    }
    for view in [&["list", "--all"][..], &["watch", "--once", "--all"][..]] {
        let jobs = fixture.call(view);
        assert_eq!(jobs["jobs"][0]["id"], id);
        assert_eq!(jobs["jobs"][0]["state"], "stopped");
    }
    let logs = fixture.call(&["logs", id]);
    assert_eq!(logs["id"], id);
    let retry = fixture.call(&args);
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], id);
    assert_eq!(retry["job"]["state"], "stopped");

    let record_path = fixture.state.join(id).join("record.json");
    let mut record = wait(|| {
        let record: Value = serde_json::from_slice(&fs::read(&record_path).ok()?).ok()?;
        (record["state"] == "stopped").then_some(record)
    });
    record["finished_at_ms"] = serde_json::json!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 31_000
    );
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        assert_eq!(fixture.call(view)["jobs"], serde_json::json!([]));
    }
    assert_eq!(fixture.call(&["list", "--all"])["jobs"][0]["id"], id);

    // A running record whose keeper, managed group and command are all
    // observed absent ended without a final record. It is shown as finished
    // without an exact completion time and is never rewritten.
    let keeper = record["keeper_pid"].as_u64().unwrap() as i32;
    wait(|| {
        (unsafe { libc::kill(keeper, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        .then_some(())
    });
    record["state"] = serde_json::json!("running");
    for field in ["reason", "exit_code", "finished_at_ms"] {
        record[field] = Value::Null;
    }
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    let persisted = fs::read(&record_path).unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        let job = fixture.call(view)["jobs"][0].clone();
        assert_eq!(job["state"], "interrupted", "{job}");
        assert!(job["finished_at_ms"].is_null(), "{job}");
        assert!(
            job["error"].as_str().unwrap().contains("observed absent"),
            "{job}"
        );
    }
    // The last lifecycle write anchors the recent window, as for interrupted
    // shutdown, so it leaves the default view but stays in history.
    fs::File::options()
        .write(true)
        .open(&record_path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(31))
        .unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        assert_eq!(fixture.call(view)["jobs"], serde_json::json!([]));
    }
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"][0]["state"],
        "interrupted"
    );
    assert_eq!(fs::read(&record_path).unwrap(), persisted);
    // An incomplete startup record can predate a successful spawn.
    let command_pid = record["command_pid"].take();
    record["state"] = serde_json::json!("starting");
    record["created_at_ms"] = serde_json::json!(1);
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(fixture.call(&["list"])["jobs"][0]["state"], "unknown");

    // A live supervisor also keeps a running record unverified.
    record["command_pid"] = command_pid;
    record["state"] = serde_json::json!("running");
    record["keeper_pid"] = serde_json::json!(std::process::id());
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        assert_eq!(fixture.call(view)["jobs"][0]["state"], "unknown");
    }
}

#[test]
fn recent_finished_views_are_capped_without_hiding_active_or_unverified_jobs() {
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for i in 1..=8 {
        fixture.seed_history(&format!("{i:012x}"), &record, &launch, now - i);
    }
    let mut unknown = record.clone();
    unknown["state"] = serde_json::json!("unknown");
    fixture.seed_history("fffffffffff1", &unknown, &launch, 1);
    for view in [&["list"][..], &["watch", "--once"][..]] {
        let shown = fixture.call(view);
        let jobs = shown["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 6);
        assert!(jobs.iter().any(|j| j["state"] == "unknown"));
        for i in 1..=5 {
            assert!(jobs.iter().any(|j| j["id"] == format!("{i:012x}")));
        }
    }
    let measured = fixture.call(&["list", "--all", "--resources"]);
    assert!(measured["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|job| job["resources"].is_null()));
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
}

#[test]
fn resource_metrics_include_busy_children_and_do_not_renew_or_survive_completion() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("resource-child", "30s");
    ready(&path);
    let expiry = fixture.job(&id)["expires_at_ms"].clone();
    assert!(fixture.call(&["list"])["jobs"][0]
        .get("resources")
        .is_none());
    let usage = wait(|| {
        let view = fixture.call(&["list", "--resources", "--all"]);
        let usage = &view["jobs"][0]["resources"];
        eprintln!("resource sample: {usage}");
        (usage["processes"] == 2
            && usage["memory_rss_bytes"]
                .as_u64()
                .is_some_and(|m| m >= 32 * 1024 * 1024)
            && usage["cpu_percent"].as_f64().is_some_and(|cpu| cpu > 0.1))
        .then_some(usage.clone())
    });
    assert!(usage["sample_interval_ms"].as_u64().unwrap() >= 100);
    assert_eq!(fixture.job(&id)["expires_at_ms"], expiry);
    let view = fixture.call(&["watch", "--once", "--resources", "--all"]);
    assert_eq!(view["jobs"][0]["resources"]["processes"], 2);
    fixture.call(&["stop", &id]);
    assert!(fixture.call(&["list", "--all", "--resources"])["jobs"][0]["resources"].is_null());
}

#[test]
fn human_tables_respect_width_and_color_without_affecting_json() {
    use unicode_width::UnicodeWidthStr;
    let fixture = Fixture::new();
    let launched = fixture.call(&[
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--task",
        "frontend-preview",
        "--",
        "/bin/sleep",
        "30",
    ]);
    let id = launched["job"]["id"].as_str().unwrap();
    for width in [40, 80, 120] {
        let output = Command::new(env!("CARGO_BIN_EXE_proclease"))
            .arg("--state-dir")
            .arg(&fixture.state)
            .args(["list", "--color", "never"])
            .env("COLUMNS", width.to_string())
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(id) && text.contains("running"));
        assert!(!text.contains('\x1b'));
        assert!(text.lines().all(|line| line.width() <= width));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_proclease"))
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["watch", "--once", "--color", "always"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains('\x1b'));
    assert_eq!(
        fixture.call(&["list", "--color", "always"])["jobs"][0]["id"],
        id
    );
}

#[test]
fn retention_dry_run_preserves_data_and_expired_keys_can_be_reused() {
    let fixture = Fixture::new();
    let args = [
        "run",
        "--grace",
        "100ms",
        "--key",
        "retained-key",
        "--",
        "/usr/bin/true",
    ];
    let result = fixture.call(&args);
    let id = result["job"]["id"].as_str().unwrap();
    let done = fixture.terminal(id);
    let keeper = done["keeper_pid"].as_u64().unwrap() as i32;
    wait(|| (unsafe { libc::kill(keeper, 0) } == -1).then_some(()));
    let dir = fixture.state.join(id);
    let mut record: Value =
        serde_json::from_slice(&fs::read(dir.join("record.json")).unwrap()).unwrap();
    record["finished_at_ms"] = serde_json::json!(1);
    fs::write(
        dir.join("record.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let preview = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(preview["candidates"], serde_json::json!([id]));
    assert_eq!(preview["removed"], serde_json::json!([]));
    assert!(dir.join("output.log").exists());
    let next = fixture.call(&args);
    assert_ne!(next["job"]["id"], id);
    assert_eq!(next["reused"], false);
    assert!(!dir.exists(), "age cleanup must remove metadata and logs");
}

#[test]
fn retention_count_is_serialized_and_preserves_active_unverified_and_live_owners() {
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    let active = fixture.call(&[
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--",
        "/bin/sleep",
        "30",
    ]);
    let active_id = active["job"]["id"].as_str().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for i in 1..=104 {
        fixture.seed_history(&format!("{i:012x}"), &record, &launch, now - i);
    }
    let mut unknown = record.clone();
    unknown["state"] = serde_json::json!("unknown");
    fixture.seed_history("fffffffffff1", &unknown, &launch, 1);
    // Live owners protect only unfinalized records; a keeper-finalized record
    // is collected without interpreting saved PIDs.
    let mut unfinalized = record.clone();
    unfinalized
        .as_object_mut()
        .unwrap()
        .remove("finalized_by_keeper");
    let mut owned = unfinalized.clone();
    owned["keeper_pid"] = serde_json::json!(std::process::id());
    fixture.seed_history("fffffffffff2", &owned, &launch, 1);
    let mut live_group = unfinalized;
    live_group["guardian_pid"] = serde_json::json!(unsafe { libc::getpgrp() });
    fixture.seed_history("fffffffffff3", &live_group, &launch, 1);
    let mut missing_finish = record.clone();
    missing_finish["id"] = serde_json::json!("fffffffffff4");
    fixture.seed_history("fffffffffff4", &missing_finish, &launch, 1);
    let path = fixture.state.join("fffffffffff4/record.json");
    missing_finish["finished_at_ms"] = Value::Null;
    fs::write(path, serde_json::to_vec(&missing_finish).unwrap()).unwrap();
    let preview = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(preview["candidates"].as_array().unwrap().len(), 4);
    assert_eq!(preview["removed"], serde_json::json!([]));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let mut cmd = fixture.command(&["prune"]);
            thread::spawn(move || {
                let output = cmd.output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                parse(&output)["removed"].as_array().unwrap().clone()
            })
        })
        .collect();
    let removed: Vec<_> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    assert_eq!(removed.len(), 4);
    for i in 1..=104 {
        assert_eq!(fixture.state.join(format!("{i:012x}")).exists(), i <= 100);
    }
    for id in [
        active_id,
        "fffffffffff1",
        "fffffffffff2",
        "fffffffffff3",
        "fffffffffff4",
    ] {
        assert!(
            fixture.state.join(id).exists(),
            "protected job {id} was collected"
        );
    }
    assert_eq!(fixture.job(active_id)["state"], "running");
}

#[test]
fn retention_retries_partial_deletion_without_following_symlinks() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    let outside = fixture.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"outside job state").unwrap();
    fixture.seed_history("000000000001", &record, &launch, 1);
    std::os::unix::fs::symlink(&outside, fixture.state.join("000000000001/link")).unwrap();
    let pending = fixture
        .state
        .join(".prune-000000000002-0123456789abcdef0123456789abcdef");
    fs::create_dir(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(pending.join("partial"), b"interrupted cleanup").unwrap();
    let unsafe_pending = fixture
        .state
        .join(".prune-000000000003-0123456789abcdef0123456789abcdef");
    std::os::unix::fs::symlink(&outside, &unsafe_pending).unwrap();
    std::os::unix::fs::symlink(&outside, fixture.state.join("000000000004")).unwrap();
    let output = fixture.command(&["prune"]).output().unwrap();
    assert!(!output.status.success(), "unsafe state must be reported");
    let report = parse(&output);
    assert_eq!(report["removed"].as_array().unwrap().len(), 2);
    assert!(!fixture.state.join("000000000001").exists());
    assert!(!pending.exists());
    assert!(unsafe_pending.is_symlink());
    assert!(fixture.state.join("000000000004").is_symlink());
    assert_eq!(
        fs::read(outside.join("keep")).unwrap(),
        b"outside job state"
    );
}

#[test]
fn job_completion_collects_old_history_without_another_cli_call() {
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    fixture.call(&["run", "--grace", "100ms", "--", "/bin/sleep", "1"]);
    fixture.seed_history("000000000001", &record, &launch, 1);
    wait(|| (!fixture.state.join("000000000001").exists()).then_some(()));
}

#[test]
fn failed_history_deletion_is_quarantined_and_does_not_block_keyed_launches() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    fixture.seed_history("000000000001", &record, &launch, 1);
    // Keep the job root renameable. Some macOS versions refuse to rename a
    // non-writable directory; this test needs failure after quarantine instead.
    let locked = fixture.state.join("000000000001/locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("keep"), b"force a partial deletion").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let output = fixture.command(&["prune"]).output().unwrap();
    assert!(!output.status.success());
    assert!(
        !fixture.state.join("000000000001").exists(),
        "expected quarantine after deletion fault: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pending = fs::read_dir(&fixture.state)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".prune-000000000001-")
        })
        .unwrap()
        .path();
    // A partial delete must not be mistaken for an unreadable launch record.
    let next = fixture.call(&[
        "run",
        "--key",
        "after-collection-fault",
        "--grace",
        "100ms",
        "--",
        "/bin/sleep",
        "30",
    ]);
    assert_eq!(next["job"]["state"], "running");
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(pending.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    let report = fixture.call(&["prune"]);
    assert!(report["removed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id == "000000000001"));
    assert!(!pending.exists());
}

#[test]
fn capture_status_fifo_does_not_block_prune_or_keyed_launch() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::FileTypeExt},
        process::Stdio,
    };

    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    let damaged_id = "000000000001";
    let healthy_id = "000000000002";
    fixture.seed_history(damaged_id, &record, &launch, 1);
    fixture.seed_history(healthy_id, &record, &launch, 1);
    let capture = fixture.state.join(damaged_id).join("capture.status");
    let path = CString::new(capture.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

    let call = |args: &[&str]| {
        let mut child = ReapedChild(
            fixture
                .command(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while child.0.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                // Let fixture teardown list the registry after reaping the child.
                fs::remove_file(&capture).unwrap();
                panic!("{args:?} blocked on capture.status");
            }
            thread::sleep(Duration::from_millis(35));
        }
        child.finish()
    };

    let output = call(&["prune"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = parse(&output);
    assert_eq!(report["removed"], serde_json::json!([healthy_id]));
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{report}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains(damaged_id), "{warning}");
    assert!(
        warning.contains("capture.status must be a regular file"),
        "{warning}"
    );
    assert!(fs::symlink_metadata(&capture)
        .unwrap()
        .file_type()
        .is_fifo());

    let output = call(&[
        "run",
        "--key",
        "after-damaged-capture-status",
        "--grace",
        "100ms",
        "--",
        "/bin/sleep",
        "30",
    ]);
    assert!(output.status.success(), "{}", describe(&output));
    let next = parse(&output);
    assert_eq!(next["reused"], false);
    assert_eq!(next["job"]["state"], "running");
}

#[test]
fn teardown_waits_for_keeper_finalization_before_removing_state() {
    let fixture = Fixture::new();
    let launched = fixture.call(&[
        "run",
        "--ttl",
        "30s",
        "--grace",
        "2s",
        "--",
        "/bin/sleep",
        "30",
    ]);
    let id = launched["job"]["id"].as_str().unwrap().to_owned();
    let keeper = launched["job"]["keeper_pid"].as_u64().unwrap() as u32;
    let guardian = launched["job"]["guardian_pid"].as_u64().unwrap() as i32;
    // Race-free identification proof: with a 30s lease, both supervisors of
    // this fixture's own state root are running and must be found by argv.
    let live = fixture.supervisors();
    assert!(
        live.contains(&keeper) && live.contains(&(guardian as u32)),
        "keeper {keeper} and guardian {guardian} must be identified (live {live:?})"
    );
    // After a guardian crash the keeper terminates the group, then waits out
    // the grace before its final record write, socket removal and collection.
    assert_eq!(unsafe { libc::kill(guardian, libc::SIGKILL) }, 0);
    assert_eq!(fixture.terminal(&id)["state"], "interrupted");
    let on_disk = || -> Value {
        serde_json::from_slice(&fs::read(fixture.state.join(&id).join("record.json")).unwrap())
            .unwrap()
    };
    if on_disk()["state"] == "stopping" {
        // The finished state was derived from an absent group (on macOS a
        // retained zombie leader is not a live member); the keeper has not
        // finalized and still writes into this state. It may legitimately
        // finish its grace between that snapshot and the scan, so revalidate
        // afterwards: a record still `stopping` after a scan that missed the
        // keeper proves it was pre-final, hence alive, and was not identified.
        let identified = fixture.supervisors().contains(&keeper);
        assert!(
            identified || on_disk()["state"] != "stopping",
            "keeper {keeper} must be identified while it owns pending writes"
        );
    }
    let root = fixture.dir.path().to_owned();
    let state_root = fs::canonicalize(&fixture.state).unwrap();
    drop(fixture);
    // The keeper may be absent, or exited but not yet reaped (a zombie, e.g.
    // under a Linux subreaper); either way it can no longer write. Only a
    // still-running supervisor of this fixture's state root fails, and a PID
    // recycled by an unrelated process does not match its argv.
    let live = supervisors_of(&state_root);
    assert!(
        live.is_empty(),
        "teardown returned while keeper {keeper} was still running (live supervisors {live:?})"
    );
    assert!(
        !root.exists(),
        "fixture state must be removed only after its keeper exits"
    );
}

#[test]
fn explicit_extension_and_observation_have_distinct_semantics() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("normal", "60s");
    let info = ready(&path);
    let before = fixture.job(&id)["expires_at_ms"].as_u64().unwrap();
    fixture.call(&["logs", &id]);
    fixture.call(&["watch", "--once"]);
    assert_eq!(fixture.job(&id)["expires_at_ms"], before);
    let extended = fixture.call(&["extend", &id, "--by", "1s"]);
    assert_eq!(extended["job"]["expires_at_ms"], before + 1000);
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "stopped");
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "stopped");
    assert!(!fixture
        .command(&["extend", &id, "--by", "1s"])
        .output()
        .unwrap()
        .status
        .success());
    assert_port_closed(&info);
}

#[test]
fn keeper_failure_is_fail_closed() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("stubborn", "30s");
    let info = ready(&path);
    let job = fixture.job(&id);
    assert_eq!(
        unsafe { libc::kill(job["keeper_pid"].as_u64().unwrap() as i32, libc::SIGKILL) },
        0
    );
    assert_eq!(fixture.terminal(&id)["state"], "interrupted");
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "interrupted");
    assert_port_closed(&info);

    let keeper = job["keeper_pid"].as_u64().unwrap() as i32;
    wait(|| {
        (unsafe { libc::kill(keeper, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        .then_some(())
    });
    let path = fixture.state.join(&id).join("record.json");
    let persisted = fs::read(&path).unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        let jobs = fixture.call(view);
        assert_eq!(jobs["jobs"][0]["state"], "interrupted");
        assert!(jobs["jobs"][0]["finished_at_ms"].is_null());
    }
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(31))
        .unwrap();
    for view in [&["list"][..], &["watch", "--once"][..]] {
        assert_eq!(fixture.call(view)["jobs"], serde_json::json!([]));
    }
    for view in [&["list", "--all"][..], &["watch", "--once", "--all"][..]] {
        let jobs = fixture.call(view);
        assert_eq!(jobs["jobs"][0]["id"], id);
        assert_eq!(jobs["jobs"][0]["state"], "interrupted");
        assert!(jobs["jobs"][0]["finished_at_ms"].is_null());
    }
    assert_eq!(fs::read(&path).unwrap(), persisted);
    assert_eq!(fixture.call(&["logs", &id])["id"], id);
    assert!(fixture.call(&["prune", "--dry-run"])["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn legacy_interrupted_history_hides_only_after_verified_supervisor_absence() {
    let fixture = Fixture::new();
    let (template, launch) = fixture.finished_template();
    let old = SystemTime::now() - Duration::from_secs(31);
    for (id, state, keeper, guardian, modified) in [
        (
            "000000000001",
            "stopping",
            template["keeper_pid"].clone(),
            template["guardian_pid"].clone(),
            old,
        ),
        (
            "000000000002",
            "stopping",
            serde_json::json!(std::process::id()),
            template["guardian_pid"].clone(),
            old,
        ),
        (
            "000000000003",
            "stopping",
            template["keeper_pid"].clone(),
            serde_json::json!(unsafe { libc::getpgrp() }),
            old,
        ),
        (
            "000000000004",
            "unknown",
            template["keeper_pid"].clone(),
            template["guardian_pid"].clone(),
            old,
        ),
        (
            "000000000005",
            "interrupted",
            template["keeper_pid"].clone(),
            template["guardian_pid"].clone(),
            old,
        ),
        (
            "000000000006",
            "stopping",
            template["keeper_pid"].clone(),
            template["guardian_pid"].clone(),
            SystemTime::now() + Duration::from_secs(60),
        ),
    ] {
        fixture.seed_history(id, &template, &launch, now_ms());
        let path = fixture.state.join(id).join("record.json");
        let mut record = template.clone();
        record["id"] = serde_json::json!(id);
        record["state"] = serde_json::json!(state);
        record["reason"] = serde_json::json!("supervision_lost");
        record["finished_at_ms"] = Value::Null;
        record["keeper_pid"] = keeper;
        record["guardian_pid"] = guardian;
        record
            .as_object_mut()
            .unwrap()
            .remove("finalized_by_keeper");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    for view in [&["list"][..], &["watch", "--once"][..]] {
        let shown = fixture.call(view);
        let jobs = shown["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 5);
        assert!(!jobs.iter().any(|j| j["id"] == "000000000001"));
        assert!(jobs
            .iter()
            .any(|j| j["id"] == "000000000003" && j["state"] == "unknown"));
    }
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert!(fixture.call(&["prune", "--dry-run"])["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    // These synthetic records name live test processes only to check absence;
    // remove them before fixture teardown attempts any job control.
    for i in 1..=6 {
        fs::remove_dir_all(fixture.state.join(format!("{i:012x}"))).unwrap();
    }
}

#[test]
fn guardian_failure_is_cleaned_by_keeper() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("stubborn", "30s");
    let info = ready(&path);
    let job = fixture.job(&id);
    assert_eq!(
        unsafe { libc::kill(job["guardian_pid"].as_u64().unwrap() as i32, libc::SIGKILL) },
        0
    );
    assert_eq!(fixture.terminal(&id)["state"], "interrupted");
    assert_port_closed(&info);
}

#[test]
fn leader_exit_does_not_leave_a_listening_descendant() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("leader-exits", "30s");
    let info = ready(&path);
    assert_eq!(fixture.terminal(&id)["state"], "exited");
    assert_port_closed(&info);
}

#[test]
fn capture_is_bounded_and_terminal_controls_are_escaped() {
    let fixture = Fixture::new();
    let ready_path = fixture.dir.path().join("ready.json");
    let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
    let result = fixture.call(&[
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--log-limit",
        "1024",
        "--",
        "/usr/bin/python3",
        service.to_str().unwrap(),
        "flood",
        ready_path.to_str().unwrap(),
    ]);
    let id = result["job"]["id"].as_str().unwrap();
    ready(&ready_path);
    wait(|| {
        if fixture.job(id)["logs_truncated"] == true {
            Some(())
        } else {
            None
        }
    });
    assert!(
        fs::metadata(fixture.state.join(id).join("output.log"))
            .unwrap()
            .len()
            <= 1024
    );
    let logs = fixture.call(&["logs", id]);
    assert!(!logs["lines"].to_string().contains('\u{1b}'));
    assert!(logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|line| line.as_str().unwrap().contains("\\u{1b}")));
}

#[test]
fn explicit_retry_is_idempotent_without_renewal_or_resurrection() {
    let fixture = Fixture::new();
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "retry-1",
        "--",
        "/bin/sleep",
        "30",
    ];
    let first = fixture.call(&args);
    let second = fixture.call(&args);
    assert_eq!(first["job"]["id"], second["job"]["id"]);
    assert_eq!(
        first["job"]["expires_at_ms"],
        second["job"]["expires_at_ms"]
    );
    assert_eq!(second["reused"], true);
    let mut different_policy = args;
    different_policy[2] = "1s";
    assert!(!fixture
        .command(&different_policy)
        .output()
        .unwrap()
        .status
        .success());
    let output = fixture
        .command(&args)
        .env("PL_MARKER", "different-env")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let id = first["job"]["id"].as_str().unwrap();
    fixture.call(&["stop", id]);
    assert_eq!(fixture.call(&args)["job"]["state"], "stopped");
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// Keyed service launch with every lease-policy option set, so `--reuse`
/// checks can vary one option at a time.
fn reuse_args<'a>(service: &'a str, ready: &'a str, overrides: &[(&str, &'a str)]) -> Vec<&'a str> {
    let mut options = vec![
        ("--ttl", "30s"),
        ("--grace", "100ms"),
        ("--owner", "test"),
        ("--task", "reuse-task"),
        ("--name", "web"),
        ("--url", "http://127.0.0.1:9/"),
        ("--log-limit", "65536"),
        ("--key", "reuse-1"),
    ];
    for (flag, value) in overrides {
        options.iter_mut().find(|(f, _)| f == flag).unwrap().1 = value;
    }
    let mut args = vec!["run"];
    for (flag, value) in options {
        args.extend([flag, value]);
    }
    args.extend(["--", "/usr/bin/python3", service, "normal", ready]);
    args
}

fn with_reuse(args: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    args.insert(1, "--reuse".into());
    args
}

/// Job directory names in the state root, including bare reservations.
fn job_dirs(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(&fixture.state)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.len() == 12 && name.chars().all(|c| c.is_ascii_hexdigit()))
        .collect();
    names.sort();
    names
}

fn job_count(fixture: &Fixture) -> usize {
    fixture.call(&["list", "--all"])["jobs"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn explicit_reuse_keeps_the_original_environment_without_weakening_ordinary_retries() {
    let fixture = Fixture::new();
    let ready = fixture.ready_path();
    let service = service_path();
    let base = reuse_args(&service, ready.to_str().unwrap(), &[]);
    let first = parse(
        &fixture
            .command(&base)
            .env("PL_MARKER", "original-launch")
            .output()
            .unwrap(),
    );
    let id = first["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    assert_eq!(info["marker"], "original-launch");
    let running = fixture.only_job();

    // Ordinary keyed retries still reject any changed environment, including
    // proxy variables a sandbox may add, and only suggest --reuse.
    for (key, value) in [
        ("PL_MARKER", "changed-application-env"),
        ("HTTPS_PROXY", "http://127.0.0.1:9"),
    ] {
        let output = fixture
            .command(&base)
            .env("PL_MARKER", "original-launch")
            .env(key, value)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let error = parse(&output)["error"].as_str().unwrap().to_owned();
        assert!(error.contains("differs: environment"), "{error}");
        assert!(error.contains("--reuse"), "{error}");
        assert!(!error.contains(value), "{error}");
    }

    // Explicit reuse from a different tool-call environment returns the same
    // job, deadline and process; the service keeps its original environment.
    let reuse = with_reuse(&base);
    let reuse: Vec<&str> = reuse.iter().map(String::as_str).collect();
    let output = fixture
        .command(&reuse)
        .env("PL_MARKER", "changed-application-env")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("CODEX_TOOL_CALL_ID", "another-call")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    let reused = parse(&output);
    assert_eq!(reused["reused"], true);
    assert_eq!(reused["job"]["id"], id.as_str());
    assert_eq!(
        reused["job"]["expires_at_ms"],
        first["job"]["expires_at_ms"]
    );
    assert_eq!(reused["job"]["command_pid"], running["command_pid"]);
    assert_eq!(ready_file(&ready), info, "service must not be restarted");

    // Readiness on reuse is observational and never renews the lease.
    let mut with_log = reuse.clone();
    with_log.splice(1..1, ["--wait-for-log", "service-ready"]);
    let observed = fixture.call(&with_log);
    assert_eq!(observed["readiness"]["status"], "ready", "{observed}");
    assert_eq!(observed["job"]["id"], id.as_str());
    assert_eq!(
        observed["job"]["expires_at_ms"],
        first["job"]["expires_at_ms"]
    );

    // Command, directory and every lease-policy option must still match.
    let ready_text = ready.to_str().unwrap();
    let other_ready = format!("{ready_text}.other");
    let changed_command = reuse_args(&service, &other_ready, &[]);
    let mut cases = vec![(with_reuse(&changed_command), "command")];
    for (flag, value, field) in [
        ("--ttl", "31s", "ttl"),
        ("--grace", "200ms", "grace"),
        ("--owner", "other", "owner"),
        ("--task", "other-task", "task"),
        ("--name", "other", "name"),
        ("--url", "http://127.0.0.1:10/", "url"),
        ("--log-limit", "65537", "log limit"),
    ] {
        cases.push((
            with_reuse(&reuse_args(&service, ready_text, &[(flag, value)])),
            field,
        ));
    }
    for (args, field) in cases {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = fixture.command(&args).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{field}: {}",
            describe(&output)
        );
        let error = parse(&output)["error"].as_str().unwrap().to_owned();
        assert!(error.contains(&format!("differs: {field}")), "{error}");
        assert!(!error.contains("--reuse"), "{error}");
    }
    let output = fixture
        .command(&reuse)
        .current_dir(fixture.dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(parse(&output)["error"]
        .as_str()
        .unwrap()
        .contains("differs: directory"));
    assert_eq!(job_count(&fixture), 1);

    // A stopped job is returned as retained history, never resurrected.
    fixture.call(&["stop", &id]);
    let stopped = fixture.call(&reuse);
    assert_eq!(stopped["reused"], true);
    assert_eq!(stopped["job"]["state"], "stopped");
    let output = fixture.command(&with_log).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert_eq!(parse(&output)["readiness"]["status"], "job_finished");
    assert_eq!(job_count(&fixture), 1);
    assert_eq!(ready_file(&ready), info);
}

#[test]
fn reuse_never_launches_without_a_complete_retained_job() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    // --reuse is meaningless without an explicit key.
    let output = fixture
        .command(&["run", "--reuse", "--", "/bin/sleep", "30"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(fixture.no_jobs());

    // An absent key fails closed without reserving anything.
    let output = fixture
        .command(&[
            "run",
            "--reuse",
            "--key",
            "absent",
            "--",
            "/bin/sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let result = parse(&output);
    assert!(result.get("job").is_none(), "{result}");
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("no retained job"));
    assert!(fixture.no_jobs());

    // An incomplete reservation is not a retained job.
    let empty = fixture.state.join("0123456789ab");
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture
        .command(&[
            "run",
            "--reuse",
            "--key",
            "absent",
            "--",
            "/bin/sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert_eq!(job_count(&fixture), 0);
    assert_eq!(job_dirs(&fixture), ["0123456789ab"]);
    fs::remove_dir(&empty).unwrap();

    // Committed launch metadata without its record fails closed, unlaunched.
    let (_, mut partial) = fixture.template(&[
        "run",
        "--grace",
        "100ms",
        "--key",
        "half-written",
        "--",
        "/usr/bin/true",
    ]);
    partial["id"] = serde_json::json!("0123456789ab");
    fixture.seed_files(
        "0123456789ab",
        &[("launch.json", serde_json::to_vec(&partial).unwrap())],
    );
    let output = fixture
        .command(&[
            "run",
            "--reuse",
            "--grace",
            "100ms",
            "--key",
            "half-written",
            "--",
            "/usr/bin/true",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(parse(&output).get("job").is_none());
    assert_eq!(job_dirs(&fixture), ["0123456789ab"]);
    assert!(!fixture.state.join("0123456789ab/record.json").exists());
    fs::remove_dir_all(fixture.state.join("0123456789ab")).unwrap();

    // A key whose history retention collects is gone, not relaunched.
    let purged = [
        "run",
        "--grace",
        "100ms",
        "--key",
        "purged",
        "--",
        "/usr/bin/true",
    ];
    let id = fixture.call(&purged)["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = fixture.terminal(&id);
    let keeper = done["keeper_pid"].as_u64().unwrap() as i32;
    wait(|| (unsafe { libc::kill(keeper, 0) } == -1).then_some(()));
    let dir = fixture.state.join(&id);
    let mut stale: Value =
        serde_json::from_slice(&fs::read(dir.join("record.json")).unwrap()).unwrap();
    stale["finished_at_ms"] = serde_json::json!(1);
    fs::write(dir.join("record.json"), serde_json::to_vec(&stale).unwrap()).unwrap();
    let purged_reuse = with_reuse(&purged);
    let purged_reuse: Vec<&str> = purged_reuse.iter().map(String::as_str).collect();
    let output = fixture.command(&purged_reuse).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(parse(&output)["error"]
        .as_str()
        .unwrap()
        .contains("no retained job"));
    assert!(!dir.exists());
    assert!(fixture.no_jobs());
}

#[test]
fn reuse_returns_retained_terminal_records_and_never_starts_the_command() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let reused = |args: &[&str]| {
        let args = with_reuse(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        fixture.command(&args).output().unwrap()
    };

    // A failed launch stays failed with the failed-record exit status.
    let failed = [
        "run",
        "--grace",
        "100ms",
        "--key",
        "failed-1",
        "--",
        "/proclease-does-not-exist",
    ];
    let output = fixture.command(&failed).output().unwrap();
    assert_eq!(parse(&output)["job"]["state"], "failed");
    let output = reused(&failed);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let result = parse(&output);
    assert_eq!(result["reused"], true);
    assert_eq!(result["job"]["state"], "failed");

    // An expired lease is returned unchanged, not renewed.
    let expiring = [
        "run",
        "--ttl",
        "1s",
        "--grace",
        "100ms",
        "--key",
        "expired-1",
        "--",
        "/bin/sleep",
        "30",
    ];
    let first = fixture.call(&expiring);
    let id = first["job"]["id"].as_str().unwrap().to_owned();
    assert_eq!(fixture.terminal(&id)["state"], "expired");
    let output = reused(&expiring);
    assert!(output.status.success(), "{}", describe(&output));
    let result = parse(&output);
    assert_eq!(result["job"]["id"], id.as_str());
    assert_eq!(result["job"]["state"], "expired");
    assert_eq!(
        result["job"]["expires_at_ms"],
        first["job"]["expires_at_ms"]
    );

    // A running job is returned even when its command can no longer execute.
    let script = fixture.dir.path().join("serve.sh");
    fs::write(&script, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let script = script.to_str().unwrap();
    let running = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "running-1",
        "--",
        script,
    ];
    let started = fixture.call(&running);
    let running_id = started["job"]["id"].as_str().unwrap().to_owned();
    fs::remove_file(script).unwrap();
    let output = reused(&running);
    assert!(output.status.success(), "{}", describe(&output));
    let result = parse(&output);
    assert_eq!(result["job"]["id"], running_id.as_str());
    assert_eq!(result["job"]["state"], "running");
    assert_eq!(
        result["job"]["expires_at_ms"],
        started["job"]["expires_at_ms"]
    );
    assert_eq!(job_count(&fixture), 3);
    fixture.call(&["stop", &running_id]);
}

#[test]
fn concurrent_retries_create_one_job() {
    let fixture = Fixture::new();
    let state = fixture.state.clone();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let state = state.clone();
            thread::spawn(move || {
                let output = Command::new(env!("CARGO_BIN_EXE_proclease"))
                    .arg("--state-dir")
                    .arg(state)
                    .args([
                        "--json",
                        "run",
                        "--ttl",
                        "30s",
                        "--grace",
                        "100ms",
                        "--key",
                        "concurrent",
                        "--",
                        "/bin/sleep",
                        "30",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                parse(&output)["job"]["id"].clone()
            })
        })
        .collect();
    let ids: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert!(ids.iter().all(|id| id == &ids[0]));
    assert_eq!(fixture.call(&["list"])["jobs"].as_array().unwrap().len(), 1);
}

#[test]
fn failed_launch_and_invalid_inputs_are_explicit() {
    let fixture = Fixture::new();
    let output = fixture
        .command(&["run", "--", "/proclease-does-not-exist"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(parse(&output)["job"]["state"], "failed");
    for args in [
        vec!["stop", "../not-a-job"],
        vec!["run", "--ttl", "0s", "--", "/bin/sleep", "1"],
        vec!["run", "--ttl", "25h", "--", "/bin/sleep", "1"],
    ] {
        assert!(!fixture.command(&args).output().unwrap().status.success());
    }
}

#[test]
fn private_state_and_environment_inheritance() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let ready_path = fixture.dir.path().join("ready.json");
    let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
    let output = fixture
        .command(&[
            "run",
            "--ttl",
            "30s",
            "--grace",
            "100ms",
            "--",
            "/usr/bin/python3",
            service.to_str().unwrap(),
            "normal",
            ready_path.to_str().unwrap(),
        ])
        .env("PL_MARKER", "inherited-test-value")
        .current_dir(fixture.dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let record = parse(&output);
    let id = record["job"]["id"].as_str().unwrap();
    let info = ready(&ready_path);
    assert_eq!(info["marker"], "inherited-test-value");
    assert_eq!(
        PathBuf::from(info["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        fixture.dir.path().canonicalize().unwrap()
    );
    assert_eq!(
        fs::metadata(&fixture.state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for name in ["launch.json", "record.json", "output.log", "capture.status"] {
        let path = fixture.state.join(id).join(name);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(path)
            .unwrap()
            .contains("inherited-test-value"));
    }
    fixture.call(&["stop", id]);
    fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!fixture
        .command(&["list"])
        .output()
        .unwrap()
        .status
        .success());
    fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn stale_state_never_grants_authority_to_kill_an_unrelated_pid() {
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let result = fixture.call(&["run", "--grace", "100ms", "--", "/usr/bin/true"]);
    let id = result["job"]["id"].as_str().unwrap();
    fixture.terminal(id);
    // Wait for the keeper's persisted terminal record before intentionally
    // corrupting it; a derived observation can precede the keeper's last write.
    wait(|| {
        let bytes = fs::read(fixture.state.join(id).join("record.json")).ok()?;
        let record: Value = serde_json::from_slice(&bytes).ok()?;
        if record["state"] == "exited" {
            Some(())
        } else {
            None
        }
    });
    let mut unrelated = OwnedChild(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let path = fixture.state.join(id).join("record.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["state"] = serde_json::json!("running");
    record["created_at_ms"] = serde_json::json!(0);
    record["guardian_pid"] = serde_json::json!(unrelated.0.id());
    record["command_pid"] = serde_json::json!(unrelated.0.id());
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(fixture.job(id)["state"], "unknown");
    assert!(!fixture
        .command(&["stop", id])
        .output()
        .unwrap()
        .status
        .success());
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

/// A context token no observer can have: PIDs saved under it are foreign.
const FOREIGN_PID_CONTEXT: &str = "v1:from-another-pid-context";

#[test]
fn foreign_pid_context_is_never_probed_inferred_finished_or_collected() {
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let (template, launch) = fixture.finished_template();
    // A Linux keeper saves its own complete context; macOS saves none.
    assert_eq!(
        template.get("pid_context").is_some(),
        cfg!(target_os = "linux"),
        "{template}"
    );
    // A local process with a live group stands in for numbers that would
    // have a different meaning in the PID space that saved them.
    // The keeper's final write marks the record finalized once it has observed
    // the reaped job's group absent.
    assert_eq!(template["finalized_by_keeper"], true, "{template}");
    let unrelated = OwnedChild(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let absent = 0x7fff_fff0u32;
    let seed = |id: &str,
                state: &str,
                (keeper, guardian): (u32, u32),
                context: Option<&str>,
                finished: Value,
                finalized: bool| {
        fixture.seed_history(id, &template, &launch, 1);
        let mut record = template.clone();
        record["id"] = serde_json::json!(id);
        record["state"] = serde_json::json!(state);
        record["created_at_ms"] = serde_json::json!(0);
        record["keeper_pid"] = serde_json::json!(keeper);
        record["guardian_pid"] = serde_json::json!(guardian);
        record["finished_at_ms"] = finished;
        if state == "stopping" {
            // Shutdown after supervision was lost: the keeper died before
            // recording a command result, so observed absence is `interrupted`.
            record["reason"] = serde_json::json!("supervision_lost");
            record["exit_code"] = Value::Null;
        }
        match context {
            Some(context) => record["pid_context"] = serde_json::json!(context),
            None => {
                record.as_object_mut().unwrap().remove("pid_context");
            }
        }
        if !finalized {
            record
                .as_object_mut()
                .unwrap()
                .remove("finalized_by_keeper");
        }
        let path = fixture.state.join(id).join("record.json");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        // Past any shutdown finalization window.
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    };
    let foreign = Some(FOREIGN_PID_CONTEXT);
    let own = template.get("pid_context").and_then(Value::as_str);
    let gone = (absent, absent);
    // Live local PIDs stand in for numbers saved in another PID space.
    let live = (std::process::id(), unrelated.0.id());
    seed(
        "000000000001",
        "running",
        (absent, unrelated.0.id()),
        foreign,
        Value::Null,
        false,
    );
    seed(
        "000000000002",
        "stopping",
        gone,
        foreign,
        Value::Null,
        false,
    );
    seed("000000000003", "stopping", gone, own, Value::Null, false);
    // Unfinalized (legacy or partial) foreign history is preserved.
    let finished = serde_json::json!(1);
    seed(
        "000000000004",
        "exited",
        gone,
        foreign,
        finished.clone(),
        false,
    );
    seed("000000000005", "exited", gone, own, finished.clone(), false);
    // Keeper-finalized history is collected without interpreting saved
    // PIDs: from a foreign context, and with no context naming live PIDs.
    seed(
        "000000000006",
        "exited",
        live,
        foreign,
        finished.clone(),
        true,
    );
    seed(
        "000000000007",
        "stopped",
        live,
        None,
        finished.clone(),
        true,
    );
    // A legacy record without context or marker: Linux cannot compare its
    // PIDs and preserves it; macOS keeps verifying absence as before.
    seed("000000000008", "exited", gone, None, finished, false);
    let legacy_collected = !cfg!(target_os = "linux");

    // Before any collecting command: same-context unfinalized history and
    // finalized history are eligible; foreign unfinalized history is not.
    let candidates = fixture.call(&["prune", "--dry-run"])["candidates"].clone();
    let mut expected = vec!["000000000005", "000000000006", "000000000007"];
    if legacy_collected {
        expected.push("000000000008");
    }
    assert_eq!(candidates, serde_json::json!(expected));

    let jobs = fixture.call(&["list", "--all", "--resources"])["jobs"].clone();
    let job = |id: &str| -> Value {
        jobs.as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == id)
            .unwrap()
            .clone()
    };
    for id in ["000000000001", "000000000002"] {
        assert_eq!(job(id)["state"], "unknown", "{id}");
        let error = job(id)["error"].as_str().unwrap().to_owned();
        assert!(
            error.starts_with("control endpoint unavailable (")
                && error.contains("cleanup is not verified")
                && error.contains("another or unverifiable PID context"),
            "{error}"
        );
        assert!(job(id)["resources"].is_null());
    }
    // Same-context absence is still observed, as before.
    assert_eq!(job("000000000003")["state"], "interrupted");
    assert!(job("000000000003")["finished_at_ms"].is_null());

    let output = fixture.command(&["stop", "000000000001"]).output().unwrap();
    assert!(!output.status.success());
    let error = parse(&output)["error"].as_str().unwrap().to_owned();
    assert!(
        error.contains("refusing to signal a PID from disk")
            && error.contains("another or unverifiable PID context"),
        "{error}"
    );
    // `list` collected the eligible records; foreign unfinalized history
    // remains.
    for id in ["000000000005", "000000000006", "000000000007"] {
        assert!(!fixture.state.join(id).exists(), "{id}");
    }
    assert!(fixture.state.join("000000000004/record.json").exists());
    assert_eq!(
        fixture.state.join("000000000008").exists(),
        !legacy_collected
    );
    let candidates = fixture.call(&["prune", "--dry-run"])["candidates"].clone();
    assert_eq!(candidates, serde_json::json!([]));
    // Nothing above may signal the stand-in process or rewrite a record.
    let mut unrelated = unrelated;
    assert!(unrelated.0.try_wait().unwrap().is_none());
    let persisted: Value =
        serde_json::from_slice(&fs::read(fixture.state.join("000000000002/record.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["state"], "stopping");
    for i in [1, 2, 3, 4, 8] {
        let dir = fixture.state.join(format!("{i:012x}"));
        if dir.exists() {
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

enum ForeignShutdown {
    FinalizeAfter(Duration),
    PastFinalizationWindow,
    KeepEndpointOpen {
        acknowledgment: mpsc::Sender<Instant>,
        finished: mpsc::Receiver<()>,
    },
}

/// Simulate a supervisor of a seeded job whose saved PID context stays
/// foreign throughout shutdown. It ignores availability probes, accepts one
/// Stop and saves `stopping` before responding.
fn foreign_supervisor(
    record_path: PathBuf,
    socket: PathBuf,
    mut record: Value,
    shutdown: ForeignShutdown,
) -> thread::JoinHandle<()> {
    use std::io::{Read, Write};
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let save = |record: &Value| {
            let tmp = record_path.with_extension("tmp");
            fs::write(&tmp, serde_json::to_vec(record).unwrap()).unwrap();
            fs::rename(&tmp, &record_path).unwrap();
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let acknowledged_at = loop {
            assert!(Instant::now() < deadline, "no Stop request arrived");
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            // Darwin rejects socket options on a probe its peer already
            // closed; such a connection carries no request.
            if stream.set_nonblocking(false).is_err()
                || stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .is_err()
            {
                continue;
            }
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\n") {
                match stream.read(&mut byte) {
                    Ok(1) => request.push(byte[0]),
                    _ => break,
                }
            }
            if !request.ends_with(b"\n") {
                // An availability probe: connect, then close.
                continue;
            }
            let control: Value = serde_json::from_slice(&request).unwrap();
            assert_eq!(control["action"], "stop");
            record["state"] = serde_json::json!("stopping");
            record["reason"] = serde_json::json!("requested");
            save(&record);
            if matches!(shutdown, ForeignShutdown::PastFinalizationWindow) {
                fs::File::options()
                    .write(true)
                    .open(&record_path)
                    .unwrap()
                    .set_modified(SystemTime::now() - Duration::from_secs(60))
                    .unwrap();
            }
            let mut reply = serde_json::to_vec(&serde_json::json!({
                "record": record,
                "error": null,
            }))
            .unwrap();
            reply.push(b'\n');
            let acknowledged_at = Instant::now();
            stream.write_all(&reply).unwrap();
            break acknowledged_at;
        };

        match shutdown {
            ForeignShutdown::KeepEndpointOpen {
                acknowledgment,
                finished,
            } => {
                acknowledgment.send(acknowledged_at).unwrap();
                // Drain probes to keep the listening socket reachable.
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    finished.recv_timeout(Duration::from_millis(5))
                {
                    assert!(
                        acknowledged_at.elapsed() < Duration::from_secs(20),
                        "stop client did not finish"
                    );
                    match listener.accept() {
                        Ok((_probe, _)) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("{error}"),
                    }
                }
            }
            ForeignShutdown::FinalizeAfter(delay) => {
                // The endpoint closes before the keeper writes the final record.
                drop(listener);
                thread::sleep(delay);
                record["state"] = serde_json::json!("stopped");
                record["finished_at_ms"] = serde_json::json!(now_ms());
                record["finalized_by_keeper"] = serde_json::json!(true);
                save(&record);
            }
            ForeignShutdown::PastFinalizationWindow => {}
        }
    })
}

#[test]
fn stop_waits_for_final_record_when_pid_context_stays_foreign() {
    let fixture = Fixture::new();
    let (template, launch) = fixture.finished_template();
    let absent = 0x7fff_fff0u32;
    let seed = |id: &str| -> thread::JoinHandle<()> {
        fixture.seed_history(id, &template, &launch, 1);
        let mut record = template.clone();
        record["id"] = serde_json::json!(id);
        record["task"] = serde_json::json!("foreign-stop");
        for (field, value) in [
            ("state", serde_json::json!("running")),
            ("reason", Value::Null),
            ("exit_code", Value::Null),
            ("finished_at_ms", Value::Null),
            ("keeper_pid", serde_json::json!(absent)),
            ("guardian_pid", serde_json::json!(absent)),
            ("command_pid", serde_json::json!(absent)),
            ("pid_context", serde_json::json!(FOREIGN_PID_CONTEXT)),
        ] {
            record[field] = value;
        }
        record
            .as_object_mut()
            .unwrap()
            .remove("finalized_by_keeper");
        let dir = fixture.state.join(id);
        fs::write(
            dir.join("record.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        foreign_supervisor(
            dir.join("record.json"),
            dir.join("ctl.sock"),
            record,
            ForeignShutdown::FinalizeAfter(Duration::from_millis(120)),
        )
    };
    let persisted = |id: &str| -> Value {
        serde_json::from_slice(&fs::read(fixture.state.join(id).join("record.json")).unwrap())
            .unwrap()
    };

    // Single-job stop waits through the closed endpoint for the final record.
    let single = seed("0000000000c1");
    let stopped = fixture.call(&["stop", "0000000000c1"]);
    single.join().unwrap();
    assert_eq!(stopped["job"]["state"], "stopped", "{stopped}");
    assert_eq!(
        persisted("0000000000c1")["pid_context"],
        FOREIGN_PID_CONTEXT
    );

    // Bulk stop reports both jobs finished rather than unverified.
    let first = seed("0000000000c2");
    let second = seed("0000000000c3");
    let output = fixture
        .command(&["stop", "--all", "--task", "foreign-stop"])
        .output()
        .unwrap();
    first.join().unwrap();
    second.join().unwrap();
    let report = parse(&output);
    assert!(output.status.success(), "{report}");
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{report}");
    for result in results {
        assert_eq!(result["status"], "finished", "{report}");
        assert_eq!(result["job"]["state"], "stopped", "{report}");
    }
    for id in ["0000000000c2", "0000000000c3"] {
        assert_eq!(persisted(id)["pid_context"], FOREIGN_PID_CONTEXT);
    }
}

#[derive(Clone, Copy)]
enum StopLaunch {
    Readable,
    Unreadable,
}

fn stop_supervisor(
    fixture: &Fixture,
    id: &str,
    metadata: StopLaunch,
    shutdown: ForeignShutdown,
) -> thread::JoinHandle<()> {
    let (mut record, mut launch) = fixture.finished_template();
    let launch_bytes = match metadata {
        StopLaunch::Readable => {
            launch["id"] = serde_json::json!(id);
            launch["task"] = serde_json::json!("stop-fixture");
            assert_eq!(launch["grace_ms"], 100);
            serde_json::to_vec(&launch).unwrap()
        }
        StopLaunch::Unreadable => b"not json".to_vec(),
    };
    for (field, value) in [
        ("id", serde_json::json!(id)),
        ("task", serde_json::json!("stop-fixture")),
        ("state", serde_json::json!("running")),
        ("reason", Value::Null),
        ("exit_code", Value::Null),
        ("finished_at_ms", Value::Null),
        ("pid_context", serde_json::json!(FOREIGN_PID_CONTEXT)),
        ("finalized_by_keeper", serde_json::json!(false)),
    ] {
        record[field] = value;
    }
    fixture.seed_files(
        id,
        &[
            ("record.json", serde_json::to_vec(&record).unwrap()),
            ("launch.json", launch_bytes),
        ],
    );
    let dir = fixture.state.join(id);
    // The foreign PID context makes the saved terminal record necessary
    // once the supervisor acknowledges Stop and closes the socket.
    foreign_supervisor(
        dir.join("record.json"),
        dir.join("ctl.sock"),
        record,
        shutdown,
    )
}

#[test]
fn bulk_stop_awaits_final_record_with_unreadable_launch_metadata() {
    let fixture = Fixture::new();
    let id = "0000000000c5";
    let supervisor = stop_supervisor(
        &fixture,
        id,
        StopLaunch::Unreadable,
        ForeignShutdown::FinalizeAfter(Duration::from_millis(500)),
    );
    let (ok, report) = fixture.bulk(&["--task", "stop-fixture"]);
    supervisor.join().unwrap();
    assert!(ok, "{report}");
    assert_eq!(report["complete"], true);
    assert_eq!(result_ids(&report), vec![id.to_string()]);
    let result = &report["results"][0];
    assert_eq!(result["selected_state"], "running");
    assert_eq!(result["status"], "finished");
    assert_eq!(result["job"]["state"], "stopped");
    assert_eq!(result["job"]["finalized_by_keeper"], true);
}

#[test]
fn single_stop_awaits_final_record_with_unreadable_launch_metadata() {
    let fixture = Fixture::new();
    let id = "0000000000c6";
    let supervisor = stop_supervisor(
        &fixture,
        id,
        StopLaunch::Unreadable,
        ForeignShutdown::FinalizeAfter(Duration::from_millis(500)),
    );
    let output = fixture.command(&["stop", id]).output().unwrap();
    supervisor.join().unwrap();

    assert!(output.status.success(), "{output:?}");
    let result = parse(&output);
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "stopped", "{result}");
    assert_eq!(result["job"]["reason"], "requested", "{result}");
    assert_eq!(result["job"]["finalized_by_keeper"], true, "{result}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn single_stop_reports_unverified_cleanup_with_unreadable_launch_metadata() {
    let fixture = Fixture::new();
    let id = "0000000000c7";
    let supervisor = stop_supervisor(
        &fixture,
        id,
        StopLaunch::Unreadable,
        ForeignShutdown::PastFinalizationWindow,
    );
    let output = fixture.command(&["stop", id]).output().unwrap();
    supervisor.join().unwrap();

    let result = parse(&output);
    assert_eq!(output.status.code(), Some(1), "{result}");
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "unknown", "{result}");
    assert_eq!(result["job"]["reason"], "requested", "{result}");
    assert!(result["job"]["error"]
        .as_str()
        .unwrap()
        .contains("cleanup is not verified"));
    assert!(output.stderr.is_empty(), "{output:?}");
}

fn single_stop_timeout(
    fixture: &Fixture,
    id: &str,
    command: &mut Command,
    metadata: StopLaunch,
) -> Output {
    let (acknowledgment, receipt) = mpsc::channel();
    let (finished, wait_for_finish) = mpsc::channel();
    let supervisor = stop_supervisor(
        fixture,
        id,
        metadata,
        ForeignShutdown::KeepEndpointOpen {
            acknowledgment,
            finished: wait_for_finish,
        },
    );
    let mut child = scopeguard_child(
        command
            .env("COLUMNS", "80")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let acknowledged_at = receipt.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_for(Duration::from_secs(18), || child.0.try_wait().unwrap());
    let elapsed = acknowledged_at.elapsed();
    drop(finished);
    supervisor.join().unwrap();

    match metadata {
        // The template's 100 ms grace plus 2 s, not the 12 s fallback.
        StopLaunch::Readable => assert!(
            (Duration::from_millis(2100)..Duration::from_secs(12)).contains(&elapsed),
            "returned after {elapsed:?}"
        ),
        StopLaunch::Unreadable => assert!(
            elapsed >= Duration::from_secs(12),
            "returned after {elapsed:?}"
        ),
    }
    child.finish()
}

fn assert_single_stop_timeout_message(output: &Output, id: &str) {
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        format!(
            "proclease: timed out waiting for job {id} to stop. Last observed state was stopping."
        )
    );
}

#[test]
fn single_stop_exits_nonzero_after_stored_grace_while_stopping() {
    let fixture = Fixture::new();
    let id = "0000000000cf";
    let output = single_stop_timeout(
        &fixture,
        id,
        &mut fixture.command(&["stop", id]),
        StopLaunch::Readable,
    );
    let result = parse(&output);
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "stopping", "{result}");
    assert_eq!(result["job"]["reason"], "requested", "{result}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_single_stop_timeout_message(&output, id);
}

#[test]
fn single_stop_waits_full_fallback_and_exits_nonzero_while_stopping() {
    let fixture = Fixture::new();
    let id = "0000000000c8";
    let output = single_stop_timeout(
        &fixture,
        id,
        &mut fixture.command(&["stop", id]),
        StopLaunch::Unreadable,
    );
    let result = parse(&output);
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "stopping", "{result}");
    assert_eq!(result["job"]["reason"], "requested", "{result}");
    assert_eq!(output.status.code(), Some(1), "{result}");
    assert_single_stop_timeout_message(&output, id);
}

#[test]
fn single_stop_timeout_reports_human_output() {
    let fixture = Fixture::new();
    let id = "0000000000c9";
    let output = single_stop_timeout(
        &fixture,
        id,
        fixture.cli().args(["--color", "never", "stop", id]),
        StopLaunch::Unreadable,
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with(id) && line.contains("stopping")),
        "{stdout}"
    );
    assert!(!stdout.contains("timed out"), "{stdout}");
    assert_single_stop_timeout_message(&output, id);
}

#[test]
fn single_stop_timeout_preserves_exit_status_with_broken_stderr() {
    let fixture = Fixture::new();
    let id = "0000000000ca";
    let cli = fixture.command(&["stop", id]);
    // Create the pipe after spawning a separate process. A concurrent spawn
    // in the test runner cannot inherit its read end before close-on-exec.
    let mut command = Command::new("/usr/bin/python3");
    command
        .arg("-c")
        .arg(
            r#"
import os
import sys

reader, writer = os.pipe()
os.close(reader)
try:
    os.write(writer, b"x")
except BrokenPipeError:
    pass
else:
    raise RuntimeError("expected a broken stderr pipe")
os.dup2(writer, 2)
os.close(writer)
os.execv(sys.argv[1], sys.argv[1:])
"#,
        )
        .arg(cli.get_program())
        .args(cli.get_args());
    let output = single_stop_timeout(&fixture, id, &mut command, StopLaunch::Unreadable);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let result = parse(&output);
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "stopping", "{result}");
}

#[test]
fn single_stop_exits_nonzero_when_the_final_state_is_unknown() {
    let fixture = Fixture::new();
    let (mut record, mut launch) = fixture.finished_template();
    let id = "0000000000c4";
    launch["id"] = serde_json::json!(id);
    for (field, value) in [
        ("id", serde_json::json!(id)),
        ("state", serde_json::json!("running")),
        ("reason", Value::Null),
        ("exit_code", Value::Null),
        ("finished_at_ms", Value::Null),
        ("pid_context", serde_json::json!(FOREIGN_PID_CONTEXT)),
        ("finalized_by_keeper", serde_json::json!(false)),
    ] {
        record[field] = value;
    }
    fixture.seed_files(
        id,
        &[
            ("record.json", serde_json::to_vec(&record).unwrap()),
            ("launch.json", serde_json::to_vec(&launch).unwrap()),
        ],
    );
    let dir = fixture.state.join(id);
    let supervisor = foreign_supervisor(
        dir.join("record.json"),
        dir.join("ctl.sock"),
        record,
        ForeignShutdown::PastFinalizationWindow,
    );
    let output = fixture.command(&["stop", id]).output().unwrap();
    supervisor.join().unwrap();

    let result = parse(&output);
    assert_eq!(result["job"]["id"], id, "{result}");
    assert_eq!(result["job"]["state"], "unknown", "{result}");
    assert_eq!(result["job"]["reason"], "requested", "{result}");
    assert!(result["job"]["error"]
        .as_str()
        .unwrap()
        .contains("cleanup is not verified"));
    assert_eq!(output.status.code(), Some(1), "{result}");
}

#[test]
fn live_job_with_foreign_pid_context_has_no_metrics_but_remains_controllable() {
    let fixture = Fixture::new();
    let (id, path) = fixture.start("resource-child", "30s");
    ready(&path);
    // Control: in its own PID context the same job is attributed.
    wait(|| {
        let view = fixture.call(&["list", "--resources"]);
        view["jobs"][0]["resources"]["processes"]
            .as_u64()
            .is_some_and(|count| count > 0)
            .then_some(())
    });
    let file = fixture.state.join(&id).join("record.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    record["pid_context"] = serde_json::json!(FOREIGN_PID_CONTEXT);
    fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
    let view = fixture.call(&["list", "--resources"]);
    assert_eq!(view["jobs"][0]["id"], id);
    // The control endpoint is reachable, so state is still observed.
    assert_eq!(view["jobs"][0]["state"], "running");
    assert!(view["jobs"][0]["resources"].is_null());
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "stopped");
    // Accepting Stop, the guardian re-saved its in-memory record, restoring
    // its own context, so this shutdown was observed from a matching context.
    // `stop_waits_for_final_record_when_pid_context_stays_foreign` covers a
    // context that stays foreign through shutdown.
    let record: Value = wait(|| {
        let record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        (record["finalized_by_keeper"] == true).then_some(record)
    });
    assert_ne!(record["pid_context"], FOREIGN_PID_CONTEXT);
}

#[test]
fn denied_control_socket_launches_nothing_and_keeps_the_key_unused() {
    use std::os::unix::fs::PermissionsExt;
    // Root bypasses the directory permission used to deny the socket.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("launched");
    let retained = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "retained",
        "--",
        "/bin/sleep",
        "30",
    ];
    let existing = fixture.call(&retained)["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let fresh = [
        "run",
        "--grace",
        "100ms",
        "--key",
        "fresh",
        "--",
        "/usr/bin/touch",
        marker.to_str().unwrap(),
    ];
    let before = job_dirs(&fixture);
    fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o500)).unwrap();
    let denied = fixture.command(&fresh).output();
    let mut reuse: Vec<&str> = retained.to_vec();
    reuse.insert(7, "--reuse");
    let reused = fixture.command(&reuse).output();
    fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o700)).unwrap();
    let denied = denied.unwrap();
    assert!(!denied.status.success());
    let error = parse(&denied)["error"].as_str().unwrap().to_owned();
    assert!(
        error.contains("cannot bind a Unix control socket in the state directory")
            && error.contains("Access was denied")
            && error.contains("Only detached ProcLease jobs require a Unix-domain control socket")
            && error.contains("nothing was launched and no job was recorded"),
        "{error}"
    );
    assert!(!error.contains("allowAllUnixSockets"));
    assert_eq!(job_dirs(&fixture), before);
    assert!(!marker.exists());
    assert!(fs::read_dir(&fixture.state)
        .unwrap()
        .flatten()
        .all(|entry| !entry.file_name().to_string_lossy().starts_with(".probe-")));
    // Read-only reuse of a retained job does not need the capability check.
    let reused = reused.unwrap();
    assert!(reused.status.success(), "{reused:?}");
    let reused = parse(&reused);
    assert_eq!(
        (reused["reused"].clone(), reused["job"]["id"].clone()),
        (serde_json::json!(true), serde_json::json!(existing))
    );
    // The denied key was never consumed.
    let launched = fixture.call(&fresh);
    assert_eq!(launched["reused"], false);
    fixture.terminal(launched["job"]["id"].as_str().unwrap());
    assert!(marker.exists());
}

#[test]
fn slow_partial_control_request_cannot_starve_expiry() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let fixture = Fixture::new();
    // Only the guardian's control socket is needed; interpreter startup must
    // not consume this deliberately short lease before the client connects.
    let result = fixture.call(&[
        "run",
        "--ttl",
        "700ms",
        "--grace",
        "100ms",
        "--",
        "/bin/sleep",
        "30",
    ]);
    let id = result["job"]["id"].as_str().unwrap().to_owned();
    let socket = fixture.state.join(&id).join("ctl.sock");
    let writer = thread::spawn(move || {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if stream.write_all(b" ").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    let start = Instant::now();
    assert_eq!(fixture.terminal(&id)["state"], "expired");
    let elapsed = start.elapsed();
    writer.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(1500),
        "slow client delayed expiry by {elapsed:?}"
    );
}

#[test]
fn metadata_write_failure_does_not_abandon_service_group() {
    use std::os::unix::fs::PermissionsExt;
    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    // Root bypasses this permission fault. CI runs the suite as an ordinary user.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let ready_path = fixture.dir.path().join("fault.json");
    let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
    let result = fixture.call(&[
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--log-limit",
        "1",
        "--",
        "/usr/bin/python3",
        service.to_str().unwrap(),
        "gated-flood",
        ready_path.to_str().unwrap(),
    ]);
    let id = result["job"]["id"].as_str().unwrap();
    let info = ready(&ready_path);
    let dir = fixture.state.join(id);
    let _restore = RestorePermissions(dir.clone());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    // Release output only after installing the fault, rather than guessing
    // how quickly the interpreter and this test will be scheduled.
    fs::write(ready_path.with_extension("release"), b"go").unwrap();
    assert_port_closed(&info);
    // The guardian's cleanup runs despite its failed save, and the keeper's
    // cleanup guard does not depend on writing into the same broken directory.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let (second_id, second_path) = fixture.start("stubborn", "5s");
    let second_info = ready(&second_path);
    let job = fixture.job(&second_id);
    let record_path = fixture.state.join(&second_id).join("record.json");
    fs::set_permissions(&record_path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        unsafe { libc::kill(job["guardian_pid"].as_u64().unwrap() as i32, libc::SIGKILL) },
        0
    );
    assert_port_closed(&second_info);
    fs::set_permissions(record_path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn shutdown_output_truncation_is_reported_in_terminal_state() {
    let fixture = Fixture::new();
    let ready_path = fixture.dir.path().join("shutdown.json");
    let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
    let result = fixture.call(&[
        "run",
        "--ttl",
        "20s",
        "--grace",
        "200ms",
        "--log-limit",
        "1",
        "--",
        "/usr/bin/python3",
        service.to_str().unwrap(),
        "shutdown-output",
        ready_path.to_str().unwrap(),
    ]);
    let id = result["job"]["id"].as_str().unwrap();
    ready(&ready_path);
    assert_eq!(fixture.job(id)["logs_truncated"], false);
    assert_eq!(fixture.call(&["stop", id])["job"]["logs_truncated"], true);
    assert_eq!(fixture.call(&["logs", id])["logs_truncated"], true);
    assert_eq!(
        fs::metadata(fixture.state.join(id).join("output.log"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn grace_window_controls_return_lifecycle_results() {
    let fixture = Fixture::new();
    let result = fixture.call(&[
        "run",
        "--ttl",
        "20s",
        "--grace",
        "3s",
        // Wait until the fixture ignores TERM before sending the first stop.
        "--wait-for-log",
        "ignoring TERM",
        "--",
        "/bin/sh",
        "-c",
        "trap '' TERM; printf 'ignoring TERM\\n'; exec /bin/sleep 20",
    ]);
    let id = result["job"]["id"].as_str().unwrap().to_owned();
    let mut first_stop = fixture.command(&["stop", &id]);
    let first = thread::spawn(move || first_stop.output().unwrap());
    // Observe the atomic shutdown record directly so polling does not spend
    // the grace window spawning list commands on a slow test runner.
    let record_path = fixture.state.join(&id).join("record.json");
    wait(|| {
        let record: Value = serde_json::from_slice(&fs::read(&record_path).ok()?).ok()?;
        (record["state"] == "stopping").then_some(())
    });
    let extend = fixture
        .command(&["extend", &id, "--by", "1s"])
        .output()
        .unwrap();
    assert!(!extend.status.success());
    assert!(parse(&extend)["error"]
        .as_str()
        .unwrap()
        .contains("already stopping"));
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "stopped");
    let first = first.join().unwrap();
    assert!(first.status.success());
    assert_eq!(parse(&first)["job"]["state"], "stopped");
}

#[test]
fn grace_ends_once_the_group_exits_but_term_resistant_groups_get_all_of_it() {
    let fixture = Fixture::new();
    let stop = |args: &[&str]| -> (Duration, Value) {
        let mut run = vec!["run", "--ttl", "30s"];
        run.extend_from_slice(args);
        let id = fixture.call(&run)["job"]["id"].as_str().unwrap().to_owned();
        let started = Instant::now();
        let stopped = fixture.call(&["stop", &id]);
        (started.elapsed(), stopped["job"].clone())
    };
    // A service that exits on TERM does not wait out a long grace.
    let (elapsed, job) = stop(&["--grace", "8s", "--", "/bin/sleep", "30"]);
    assert_eq!(job["state"], "stopped", "{job}");
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    // A group that ignores TERM still gets the whole grace before KILL.
    let (elapsed, job) = stop(&[
        "--grace",
        "1500ms",
        "--",
        "/bin/sh",
        "-c",
        "trap '' TERM; exec /bin/sleep 30",
    ]);
    assert_eq!(job["state"], "stopped", "{job}");
    assert!(elapsed >= Duration::from_millis(1_400), "{elapsed:?}");
}

#[test]
fn earlier_boot_records_are_finished_and_collected_but_other_machines_are_not() {
    let fixture = Fixture::new();
    let (template, launch) = fixture.finished_template();
    let Some(machine) = template.get("machine_context").and_then(Value::as_str) else {
        // Hosts without a complete machine and boot identity save none, and
        // nothing is inferred for them.
        assert!(template.get("boot_context").is_none(), "{template}");
        eprintln!("skipped: this host has no machine/boot context");
        return;
    };
    let machine = machine.to_owned();
    let boot = template["boot_context"].as_str().unwrap().to_owned();
    let earlier = format!("v1:{}", "0".repeat(64));
    assert_ne!(boot, earlier);
    // Live PIDs prove that nothing here is decided from saved PIDs, and that
    // nothing is signalled. A foreign PID context is what Linux sees after a
    // reboot.
    let seed =
        |id: &str, state: &str, machine: &str, saved_boot: &str, finished: Value, age: Duration| {
            fixture.seed_history(id, &template, &launch, 1);
            let mut record = template.clone();
            for (field, value) in [
                ("id", serde_json::json!(id)),
                ("state", serde_json::json!(state)),
                ("keeper_pid", serde_json::json!(std::process::id())),
                (
                    "guardian_pid",
                    serde_json::json!(unsafe { libc::getpgrp() }),
                ),
                ("command_pid", serde_json::json!(std::process::id())),
                ("pid_context", serde_json::json!(FOREIGN_PID_CONTEXT)),
                ("machine_context", serde_json::json!(machine)),
                ("boot_context", serde_json::json!(saved_boot)),
                ("finished_at_ms", finished),
            ] {
                record[field] = value;
            }
            if state != "exited" {
                record["reason"] = Value::Null;
                record["exit_code"] = Value::Null;
            }
            record
                .as_object_mut()
                .unwrap()
                .remove("finalized_by_keeper");
            let path = fixture.state.join(id).join("record.json");
            fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };
    let day = Duration::from_secs(25 * 60 * 60);
    seed(
        "0000000000b1",
        "running",
        &machine,
        &earlier,
        Value::Null,
        Duration::ZERO,
    );
    seed(
        "0000000000b2",
        "running",
        &machine,
        &earlier,
        Value::Null,
        day,
    );
    seed(
        "0000000000b3",
        "exited",
        &machine,
        &earlier,
        serde_json::json!(1),
        day,
    );
    let other = format!("v1:{}", "1".repeat(64));
    seed(
        "0000000000b4",
        "running",
        &other,
        &earlier,
        Value::Null,
        day,
    );

    seed(
        "0000000000b5",
        "running",
        &machine,
        "v1:corrupt",
        Value::Null,
        day,
    );

    // Retention collects earlier-boot history past its age, active or not,
    // and dates an incomplete record by its last lifecycle write.
    let preview = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(
        preview["candidates"],
        serde_json::json!(["0000000000b3", "0000000000b2"]),
        "{preview}"
    );
    let report = fixture.call(&["prune"]);
    assert_eq!(
        report["removed"],
        serde_json::json!(["0000000000b3", "0000000000b2"])
    );

    // A recent earlier-boot record is shown finished in the default view,
    // with no exact completion time, and is not rewritten.
    let path = fixture.state.join("0000000000b1/record.json");
    let persisted = fs::read(&path).unwrap();
    let jobs = fixture.call(&["list"])["jobs"].clone();
    let job = |id: &str| {
        jobs.as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} missing: {jobs}"))
    };
    let earlier_job = job("0000000000b1");
    assert_eq!(earlier_job["state"], "interrupted", "{earlier_job}");
    assert!(earlier_job["finished_at_ms"].is_null());
    assert!(
        earlier_job["error"]
            .as_str()
            .unwrap()
            .contains("earlier boot of this machine"),
        "{earlier_job}"
    );
    assert_eq!(
        fixture.call(&["stop", "0000000000b1"])["job"]["state"],
        "interrupted"
    );
    assert_eq!(fs::read(&path).unwrap(), persisted);
    // Another machine sharing the state directory proves nothing: its job
    // stays unverified and protected, and is never controlled from here.
    assert_eq!(job("0000000000b4")["state"], "unknown");
    assert!(fixture.state.join("0000000000b4").exists());
    assert!(!fixture
        .command(&["stop", "0000000000b4"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(job("0000000000b5")["state"], "unknown");
    assert!(fixture.state.join("0000000000b5").exists());
    for id in ["0000000000b1", "0000000000b4", "0000000000b5"] {
        fs::remove_dir_all(fixture.state.join(id)).unwrap();
    }
}

#[test]
fn empty_launch_reservation_does_not_block_keyed_runs() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fixture.call(&["list"]);
    let empty = fixture.state.join("0123456789ab");
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700)).unwrap();
    let args = [
        "run",
        "--ttl",
        "20s",
        "--grace",
        "100ms",
        "--key",
        "orphan-safe",
        "--",
        "/bin/sleep",
        "20",
    ];
    let first = fixture.call(&args);
    let second = fixture.call(&args);
    assert_eq!(first["job"]["id"], second["job"]["id"]);
    assert_eq!(second["reused"], true);
    assert_eq!(fixture.call(&["list"])["warnings"], serde_json::json!([]));
    assert!(
        empty.exists(),
        "read-only orphan classification must not delete state"
    );
    // A kill during the first atomic write leaves only a private UUID temp file.
    let pending = empty.join(".0123456789abcdef0123456789abcdef.tmp");
    fs::write(&pending, b"partial launch metadata").unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fixture.call(&args)["job"]["id"], first["job"]["id"]);
    assert_eq!(fixture.call(&["list"])["warnings"], serde_json::json!([]));
    assert!(pending.exists(), "classification must preserve temp files");
    // A directory with a temp-looking name is not an atomic-write artifact.
    fs::remove_file(&pending).unwrap();
    fs::create_dir(&pending).unwrap();
    assert!(!fixture.command(&args).output().unwrap().status.success());
    fs::remove_dir(&pending).unwrap();
    // Nor is a symlink, even if it has exactly the generated temporary name.
    std::os::unix::fs::symlink("missing", &pending).unwrap();
    assert!(!fixture.command(&args).output().unwrap().status.success());
    fs::remove_file(&pending).unwrap();
    // Nonempty unknown state is ambiguous and must still fail closed.
    fs::write(empty.join("unfinished"), b"unknown").unwrap();
    let output = fixture.command(&args).output().unwrap();
    assert!(!output.status.success());
    assert!(parse(&output)["error"]
        .as_str()
        .unwrap()
        .contains("cannot safely resolve"));
}

#[test]
fn retry_context_separates_arguments_from_environment_and_verifies_legacy_records() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new();
    let cwd = fixture.dir.path().to_owned();
    let launch_in = |target: &Fixture, args: &[&str], extra: &[(&str, &str)]| {
        let mut command = target.command(args);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(extra.iter().copied())
            .current_dir(&cwd);
        command.output().unwrap()
    };
    let run = |argv: &[&str], extra: &[(&str, &str)]| {
        let mut args = vec!["run", "--grace", "100ms", "--key", "aliased", "--"];
        args.extend_from_slice(argv);
        launch_in(&fixture, &args, extra)
    };
    let rejected = |output: Output| {
        assert!(!output.status.success());
        assert!(parse(&output)["error"]
            .as_str()
            .unwrap()
            .contains("different launch context"));
    };
    // Earlier versions hashed these two contexts to the same bytes.
    let long = ["/usr/bin/true", "A", "value"];
    let short = ["/usr/bin/true"];
    let first = run(&long, &[]);
    assert!(first.status.success());
    let id = parse(&first)["job"]["id"].as_str().unwrap().to_owned();
    fixture.terminal(&id);
    rejected(run(&short, &[("A", "value")]));
    let retry = parse(&run(&long, &[]));
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], id.as_str());

    // A record written with the earlier encoding remains usable for its exact
    // context, but its ambiguous hash alone does not identify a launch.
    let path = fixture.state.join(&id).join("launch.json");
    let mut launch: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(launch["fingerprint"].as_str().unwrap().starts_with("v2:"));
    let mut digest = Sha256::new();
    digest.update(launch["cwd"].as_str().unwrap().as_bytes());
    digest.update([0]);
    for arg in launch["argv"].as_array().unwrap() {
        digest.update(arg.as_str().unwrap().as_bytes());
        digest.update([0]);
    }
    // The platform can add entries at process start (macOS sets
    // __CF_USER_TEXT_ENCODING), so observe the inherited environment through a
    // separate, isolated job instead of assuming it.
    let probe = Fixture::new();
    let shown = parse(&launch_in(
        &probe,
        &["run", "--grace", "100ms", "--", "/usr/bin/env"],
        &[],
    ));
    let probe_id = shown["job"]["id"].as_str().unwrap();
    assert_eq!(probe.terminal(probe_id)["state"], "exited");
    let observed = fs::read_to_string(probe.state.join(probe_id).join("output.log")).unwrap();
    let mut env: Vec<_> = observed
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| *key != "_" && *key != "SHLVL")
        .collect();
    env.sort();
    assert!(env.contains(&("PATH", "/usr/bin:/bin")), "{observed}");
    for (key, value) in env {
        for part in [key, value] {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
    }
    launch["fingerprint"] = serde_json::json!(format!("{:x}", digest.finalize()));
    fs::write(&path, serde_json::to_vec(&launch).unwrap()).unwrap();
    let legacy = parse(&run(&long, &[]));
    assert_eq!(legacy["reused"], true);
    assert_eq!(legacy["job"]["id"], id.as_str());
    rejected(run(&short, &[("A", "value")]));
    rejected(run(&long, &[("B", "changed")]));
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let text = fs::read_to_string(&path).unwrap()
        + &fs::read_to_string(fixture.state.join(&id).join("record.json")).unwrap();
    assert!(
        !text.contains("/usr/bin:/bin"),
        "environment must not be persisted"
    );
}

#[test]
fn overdue_startup_expires_without_starting_the_command() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("late-start");
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "late-start",
        "--",
        "/usr/bin/touch",
        marker.to_str().unwrap(),
    ];
    // A generous lease lets the template complete even on a slow host.
    let (record, launch) = fixture.template(&args);
    assert_eq!(record["state"], "exited", "{record}");
    assert_eq!(record["exit_code"], 0, "{record}");
    assert!(marker.exists(), "the template command must have run");
    fs::remove_file(&marker).unwrap();
    // A committed launch whose supervisor starts after the persisted deadline,
    // as after a slow or suspended startup, without depending on timing: the
    // seeded 30s lease began 60s ago.
    let id = "0000000000e1";
    fixture.seed_starting(id, &record, &launch, now_ms() - 60_000);
    let (output, record) = fixture.keep(id);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(record["state"], "expired");
    assert_eq!(record["reason"], "deadline");
    assert!(record["command_pid"].is_null());
    assert!(record["guardian_pid"].is_u64());
    assert!(record["finished_at_ms"].is_u64());
    // The guardian wrote the terminal state; only the keeper's later final
    // write, after reaping the guardian and observing its group absent, marks
    // it finalized.
    assert_eq!(record["finalized_by_keeper"], true, "{record}");
    assert!(
        !marker.exists(),
        "an overdue lease must not run its command"
    );
    let retry = fixture.call(&args);
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], id);
    assert_eq!(retry["job"]["state"], "expired");
    assert!(!marker.exists());
}

#[test]
fn guardian_setup_failure_is_a_failed_launch() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("setup-fault");
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "setup-fault",
        "--",
        "/usr/bin/touch",
        marker.to_str().unwrap(),
    ];
    let (record, launch) = fixture.template(&args);
    fs::remove_file(&marker).unwrap();
    let id = "0000000000e2";
    fixture.seed_starting(id, &record, &launch, now_ms());
    // An existing non-socket path makes the guardian's control bind fail
    // before it spawns the command.
    fs::write(fixture.state.join(id).join("ctl.sock"), b"").unwrap();
    let (output, record) = fixture.keep(id);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(record["state"], "failed");
    assert_eq!(record["reason"], "launch_failed");
    assert!(record["command_pid"].is_null());
    assert_eq!(record["finalized_by_keeper"], true, "{record}");
    assert!(record["error"]
        .as_str()
        .unwrap()
        .contains("cannot bind control socket"));
    let diagnostic = fs::read_to_string(fixture.state.join(id).join("supervisor.log")).unwrap();
    assert!(
        diagnostic.contains("cannot bind control socket"),
        "{diagnostic}"
    );
    assert!(!marker.exists());
    let retry = fixture.command(&args).output().unwrap();
    assert!(
        !retry.status.success(),
        "a failed launch must not report success"
    );
    let retry = parse(&retry);
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], id);
    assert_eq!(retry["job"]["state"], "failed");
    assert!(!marker.exists());
}

#[test]
fn ordinary_retry_releases_a_launch_interrupted_before_keeper_claim() {
    use std::{
        ffi::CString,
        io::Read,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        process::Stdio,
    };

    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("started");
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "pre-claim-interruption",
        "--",
        "/bin/sh",
        "-c",
        "echo started >> \"$1\"",
        "test-service",
        marker.to_str().unwrap(),
    ];
    let (record, launch) = fixture.template(&args);
    fs::remove_file(&marker).unwrap();
    let id = "0000000000e3";
    let token = "00000000000000000000000000000001";
    let seed = |token: &str| {
        fixture.seed_starting(id, &record, &launch, now_ms() - 6_000);
        let gate = fixture.state.join(id).join("startup.json");
        fs::write(&gate, serde_json::to_vec(token).unwrap()).unwrap();
        fs::set_permissions(gate, fs::Permissions::from_mode(0o600)).unwrap();
    };
    seed(token);

    // Invalid metadata must release both locks promptly even if opening the
    // path as a regular file would wait indefinitely for a FIFO writer.
    let launch_path = fixture.state.join(id).join("launch.json");
    let saved_launch = fs::read(&launch_path).unwrap();
    fs::remove_file(&launch_path).unwrap();
    let path = CString::new(launch_path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let mut prune = ReapedChild(
        fixture
            .command(&["prune"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        let status = prune.0.try_wait().unwrap();
        if status.is_some() || Instant::now() >= deadline {
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    // Restore the valid file before asserting the result, so fixture teardown
    // can still list the registry if this check detects a blocked prune.
    fs::remove_file(&launch_path).unwrap();
    fs::write(&launch_path, saved_launch).unwrap();
    assert_eq!(
        status.expect("prune blocked on launch metadata").code(),
        Some(1)
    );
    let mut stdout = String::new();
    prune
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert!(report["removed"].as_array().unwrap().is_empty());
    assert!(report["warnings"][0]
        .as_str()
        .unwrap()
        .contains("must be a regular file"));

    // A valid prefix followed by excess data cannot authorize removal.
    let gate = fixture.state.join(id).join("startup.json");
    let mut malformed = serde_json::to_vec(token).unwrap();
    malformed.extend_from_slice(b"  garbage");
    fs::write(&gate, malformed).unwrap();
    let output = fixture.command(&["prune"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let prune = parse(&output);
    assert!(prune["removed"].as_array().unwrap().is_empty());
    assert!(prune["warnings"][0]
        .as_str()
        .unwrap()
        .contains("token is too large"));
    let retained = fixture.call(&args);
    assert_eq!(retained["reused"], true);
    assert_eq!(retained["job"]["id"], id);
    assert_eq!(retained["job"]["state"], "unknown");
    assert!(!marker.exists());
    fs::write(&gate, serde_json::to_vec(token).unwrap()).unwrap();

    let mut reuse = vec!["run", "--reuse"];
    reuse.extend_from_slice(&args[1..]);
    let output = fixture.command(&reuse).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(parse(&output)["error"]
        .as_str()
        .unwrap()
        .contains("no retained job"));
    assert!(!marker.exists());
    assert!(!fixture.state.join(id).exists());

    // Even if the same short ID is allocated again, a late keeper from the
    // earlier attempt cannot claim the replacement or start its command.
    seed("00000000000000000000000000000002");
    let late = fixture
        .command(&["__keeper", id, "--startup-token", token])
        .output()
        .unwrap();
    assert_eq!(late.status.code(), Some(1), "{late:?}");
    assert!(parse(&late)["error"]
        .as_str()
        .unwrap()
        .contains("reservation is unavailable"));
    assert!(!marker.exists());

    let started = fixture.call(&args);
    assert_eq!(started["reused"], false);
    let new_id = started["job"]["id"].as_str().unwrap();
    assert_eq!(fixture.terminal(new_id)["state"], "exited");
    let retry = fixture.call(&args);
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], new_id);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "started\n");
}

#[test]
fn unspawned_keeper_is_a_failed_collectable_launch_but_uncertain_startup_is_kept() {
    use std::os::unix::process::CommandExt;
    // Root bypasses the process limit used to make the keeper spawn fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("no-keeper");
    let args = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "no-keeper",
        "--",
        "/usr/bin/touch",
        marker.to_str().unwrap(),
    ];
    let mut limited = fixture.command(&args);
    // Applied only to the CLI process: this user already has more than one
    // process, so the CLI's keeper fork fails after launch metadata commits.
    unsafe {
        limited.pre_exec(|| {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = 1;
            if libc::setrlimit(libc::RLIMIT_NPROC, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = limited.output().unwrap();
    assert!(!output.status.success());
    let failed = parse(&output);
    assert_eq!(failed["job"]["state"], "failed", "{failed}");
    assert_eq!(failed["job"]["reason"], "launch_failed");
    assert_eq!(failed["job"]["keeper_pid"], 0);
    assert!(failed["job"]["error"]
        .as_str()
        .unwrap()
        .contains("cannot start supervisor"));
    let id = failed["job"]["id"].as_str().unwrap().to_owned();
    let retry = fixture.command(&args).output().unwrap();
    assert!(
        !retry.status.success(),
        "a failed launch must not be reused as success"
    );
    let retry = parse(&retry);
    assert_eq!(retry["reused"], true);
    assert_eq!(retry["job"]["id"], id.as_str());
    assert_eq!(retry["job"]["state"], "failed");
    assert!(!marker.exists());

    // Uncertain outcomes keep the conservative protection, even without a
    // recorded keeper PID: a startup that never acknowledged, unknown state, a
    // non-launch failure, and a launch failure with a recorded guardian.
    let path = fixture.state.join(&id).join("record.json");
    let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let launch: Value =
        serde_json::from_slice(&fs::read(fixture.state.join(&id).join("launch.json")).unwrap())
            .unwrap();
    let mut protected = Vec::new();
    for (index, (state, reason, guardian)) in [
        ("starting", Value::Null, Value::Null),
        ("unknown", Value::Null, Value::Null),
        (
            "interrupted",
            serde_json::json!("supervision_lost"),
            Value::Null,
        ),
        (
            "failed",
            serde_json::json!("launch_failed"),
            serde_json::json!(unsafe { libc::getpgrp() }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let seeded = format!("0000000000f{index}");
        let mut uncertain = record.clone();
        uncertain["state"] = serde_json::json!(state);
        uncertain["reason"] = reason;
        uncertain["guardian_pid"] = guardian;
        uncertain["created_at_ms"] = serde_json::json!(0);
        let mut launch = launch.clone();
        launch["key"] = Value::Null;
        fixture.seed_history(&seeded, &uncertain, &launch, 1);
        protected.push(seeded);
    }

    let mut aged = record;
    aged["finished_at_ms"] = serde_json::json!(1);
    fs::write(&path, serde_json::to_vec(&aged).unwrap()).unwrap();
    let preview = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(preview["candidates"], serde_json::json!([id]));
    let report = fixture.call(&["prune"]);
    assert_eq!(report["removed"], serde_json::json!([id]));
    assert!(!fixture.state.join(&id).exists());
    for seeded in protected {
        assert!(
            fixture.state.join(&seeded).exists(),
            "uncertain job {seeded} was collected"
        );
    }
}

impl Fixture {
    /// Start the fixture service with declared labels and a chosen grace.
    fn start_labeled(&self, owner: &str, task: &str, mode: &str, grace: &str) -> (String, Value) {
        let marker = self
            .dir
            .path()
            .join(format!("r-{}.json", uuid::Uuid::new_v4().simple()));
        let service = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service.py");
        let result = self.call(&[
            "run",
            "--ttl",
            "60s",
            "--grace",
            grace,
            "--owner",
            owner,
            "--task",
            task,
            "--",
            "/usr/bin/python3",
            service.to_str().unwrap(),
            mode,
            marker.to_str().unwrap(),
        ]);
        let id = result["job"]["id"].as_str().unwrap().to_owned();
        (id, ready(&marker))
    }
    fn bulk(&self, args: &[&str]) -> (bool, Value) {
        let mut full = vec!["stop", "--all"];
        full.extend_from_slice(args);
        let output = self.command(&full).output().unwrap();
        (output.status.success(), parse(&output))
    }
}

fn result_ids(value: &Value) -> Vec<String> {
    let mut ids: Vec<String> = value["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

fn sorted(ids: &[&String]) -> Vec<String> {
    let mut ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    ids.sort();
    ids
}

fn port_open(info: &Value) -> bool {
    let address: SocketAddr = format!("127.0.0.1:{}", info["port"].as_u64().unwrap())
        .parse()
        .unwrap();
    TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
}

#[test]
fn stop_requires_exactly_one_target_and_single_id_json_is_unchanged() {
    let fixture = Fixture::new();
    let (id, info) = fixture.start_labeled("a", "t", "normal", "100ms");
    for args in [
        vec!["stop"],
        vec!["stop", "--owner", "a"],
        vec!["stop", "--task", "t"],
        vec!["stop", "--dry-run"],
        vec!["stop", &id, "--all"],
        vec!["stop", &id, "--owner", "a"],
        vec!["stop", &id, "--task", "t"],
        vec!["stop", &id, "--dry-run"],
    ] {
        let output = fixture.command(&args).output().unwrap();
        // Argument errors are usage errors (clap exit 2), not lifecycle failures.
        assert_eq!(output.status.code(), Some(2), "{args:?} must be rejected");
    }
    assert_eq!(fixture.job(&id)["state"], "running");
    assert!(port_open(&info));
    let single = fixture.call(&["stop", &id]);
    let mut keys: Vec<_> = single.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["job", "reused", "schema_version"]);
    assert_eq!(single["schema_version"], 1);
    assert_eq!(single["reused"], false);
    assert_eq!(single["job"]["state"], "stopped");
    assert_port_closed(&info);
}

#[test]
fn bulk_stop_filters_dry_run_and_cleans_stubborn_groups() {
    let fixture = Fixture::new();
    let (a, a_info) = fixture.start_labeled("a", "t1", "stubborn", "100ms");
    let (b, b_info) = fixture.start_labeled("a", "t2", "stubborn", "100ms");
    let (c, c_info) = fixture.start_labeled("b", "t1", "normal", "100ms");
    let deadlines: Vec<_> = [&a, &b, &c]
        .iter()
        .map(|id| fixture.job(id)["expires_at_ms"].clone())
        .collect();

    let (ok, dry) = fixture.bulk(&["--owner", "a", "--task", "t1", "--dry-run"]);
    assert!(ok, "{dry}");
    assert_eq!(dry["schema_version"], 1);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["complete"], true);
    assert_eq!(dry["filters"]["owner"], "a");
    assert_eq!(result_ids(&dry), sorted(&[&a]));
    assert_eq!(dry["results"][0]["status"], "would_stop");
    assert_eq!(dry["results"][0]["job"]["task"], "t1");
    let (ok, dry_all) = fixture.bulk(&["--dry-run"]);
    assert!(ok);
    assert_eq!(result_ids(&dry_all), sorted(&[&a, &b, &c]));
    for (id, deadline) in [&a, &b, &c].iter().zip(&deadlines) {
        let job = fixture.job(id);
        assert_eq!(job["state"], "running");
        assert_eq!(&job["expires_at_ms"], deadline);
    }
    for info in [&a_info, &b_info, &c_info] {
        assert!(port_open(info));
    }

    // Exact AND: owner "a" with task "t1" selects only A.
    let (ok, scoped) = fixture.bulk(&["--owner", "a", "--task", "t1"]);
    assert!(ok, "{scoped}");
    assert_eq!(scoped["dry_run"], false);
    assert_eq!(result_ids(&scoped), sorted(&[&a]));
    assert_eq!(scoped["results"][0]["status"], "finished");
    assert_eq!(scoped["results"][0]["ok"], true);
    assert_eq!(scoped["results"][0]["selected_state"], "running");
    assert_eq!(scoped["results"][0]["job"]["state"], "stopped");
    assert_port_closed(&a_info);
    for (id, deadline) in [(&b, &deadlines[1]), (&c, &deadlines[2])] {
        let job = fixture.job(id);
        assert_eq!(job["state"], "running");
        assert_eq!(&job["expires_at_ms"], deadline);
    }
    // A label prefix or a non-matching task never widens the selection.
    let (ok, none) = fixture.bulk(&["--owner", "", "--task", "t"]);
    assert!(ok);
    assert!(none["results"].as_array().unwrap().is_empty());

    let (ok, rest) = fixture.bulk(&[]);
    assert!(ok, "{rest}");
    assert_eq!(result_ids(&rest), sorted(&[&b, &c]));
    assert!(rest["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["job"]["state"] == "stopped"));
    assert_port_closed(&b_info);
    assert_port_closed(&c_info);
    let child = b_info["child"].as_u64().unwrap() as i32;
    wait(|| (unsafe { libc::kill(child, 0) } == -1).then_some(()));

    // Repeating is an empty success; finished history is retained.
    let (ok, again) = fixture.bulk(&[]);
    assert!(ok);
    assert_eq!(again["complete"], true);
    assert!(again["results"].as_array().unwrap().is_empty());
    for id in [&a, &b, &c] {
        assert_eq!(fixture.job(id)["state"], "stopped");
    }
}

#[test]
fn bulk_stop_is_parallel_bounded_and_ignores_later_launches() {
    let fixture = Fixture::new();
    let jobs: Vec<_> = (0..4)
        .map(|_| fixture.start_labeled("a", "t", "stubborn", "1500ms"))
        .collect();
    let mut command = fixture.command(&["stop", "--all"]);
    let started = Instant::now();
    let bulk = thread::spawn(move || {
        let output = command.output().unwrap();
        (output, Instant::now())
    });
    // Every selected job reaches stopping before any can finish its grace.
    wait(|| {
        jobs.iter()
            .all(|(id, _)| fixture.job(id)["state"] != "running")
            .then_some(())
    });
    let (late, late_info) = fixture.start_labeled("a", "t", "normal", "100ms");
    let (output, finished) = bulk.join().unwrap();
    let elapsed = finished - started;
    let value = parse(&output);
    assert!(output.status.success(), "{value}");
    let ids: Vec<&String> = jobs.iter().map(|(id, _)| id).collect();
    assert_eq!(result_ids(&value), sorted(&ids));
    assert!(!result_ids(&value).contains(&late));
    // Sequential grace alone would take at least 6s.
    assert!(elapsed >= Duration::from_millis(1400), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(5000), "{elapsed:?}");
    for (_, info) in &jobs {
        assert_port_closed(info);
    }
    assert_eq!(fixture.job(&late)["state"], "running");
    assert!(port_open(&late_info));
}

#[test]
fn bulk_stop_reports_unverified_and_unreadable_records_but_stops_the_rest() {
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let (live, live_info) = fixture.start_labeled("a", "t", "normal", "100ms");
    // An unverified job: a finished record rewritten as running, naming an
    // unrelated process owned by this test. Its supervisor is long gone.
    let (record, launch) = fixture.finished_template();
    let unrelated = OwnedChild(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let mut stale = record.clone();
    stale["state"] = serde_json::json!("running");
    stale["created_at_ms"] = serde_json::json!(0);
    stale["finished_at_ms"] = Value::Null;
    stale["owner"] = serde_json::json!("a");
    stale["task"] = serde_json::json!("t");
    stale["guardian_pid"] = serde_json::json!(unrelated.0.id());
    stale["command_pid"] = serde_json::json!(unrelated.0.id());
    let unknown = "0000000000aa";
    stale["id"] = serde_json::json!(unknown);
    let mut stale_launch = launch.clone();
    stale_launch["id"] = serde_json::json!(unknown);
    fixture.seed_files(
        unknown,
        &[
            ("record.json", serde_json::to_vec(&stale).unwrap()),
            ("launch.json", serde_json::to_vec(&stale_launch).unwrap()),
        ],
    );
    let corrupt = "0000000000bb";
    fixture.seed_files(corrupt, &[("record.json", b"not json".to_vec())]);

    // A filter cannot prove that an unreadable record does not match.
    let (ok, dry) = fixture.bulk(&["--owner", "nobody", "--dry-run"]);
    assert!(!ok);
    assert_eq!(dry["complete"], false);
    assert!(dry["results"].as_array().unwrap().is_empty());
    assert!(dry["warnings"][0].as_str().unwrap().contains(corrupt));
    let (ok, dry) = fixture.bulk(&["--dry-run"]);
    assert!(!ok);
    assert_eq!(result_ids(&dry), sorted(&[&live, &unknown.to_owned()]));
    assert_eq!(fixture.job(&live)["state"], "running");

    let (ok, value) = fixture.bulk(&["--owner", "a"]);
    assert!(!ok, "{value}");
    assert_eq!(value["complete"], false);
    let results = value["results"].as_array().unwrap();
    let by_id = |id: &str| results.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(by_id(&live)["status"], "finished");
    assert_eq!(by_id(&live)["job"]["state"], "stopped");
    assert_eq!(by_id(unknown)["status"], "unverified");
    assert_eq!(by_id(unknown)["ok"], false);
    assert!(by_id(unknown)["error"]
        .as_str()
        .unwrap()
        .contains("refusing"));
    assert!(value["warnings"][0].as_str().unwrap().contains(corrupt));
    assert_port_closed(&live_info);
    let mut unrelated = unrelated;
    assert!(unrelated.0.try_wait().unwrap().is_none());
    // Teardown must not try to manage the seeded records.
    fs::remove_dir_all(fixture.state.join(unknown)).unwrap();
    fs::remove_dir_all(fixture.state.join(corrupt)).unwrap();
}

#[test]
fn abandoned_stopping_job_is_unverified_on_repeated_bulk_stops() {
    let fixture = Fixture::new();
    let (mut record, mut launch) = fixture.finished_template();
    let id = "0000000000ac";
    launch["id"] = serde_json::json!(id);
    record["id"] = serde_json::json!(id);
    record["state"] = serde_json::json!("stopping");
    record["reason"] = serde_json::json!("requested");
    record["guardian_pid"] = Value::Null;
    record["command_pid"] = Value::Null;
    record["exit_code"] = Value::Null;
    record["finished_at_ms"] = Value::Null;
    record["finalized_by_keeper"] = serde_json::json!(false);
    let persisted = serde_json::to_vec(&record).unwrap();
    fixture.seed_files(
        id,
        &[
            ("record.json", persisted.clone()),
            ("launch.json", serde_json::to_vec(&launch).unwrap()),
        ],
    );

    // A fresh stopping record can still be waiting for its keeper's write.
    assert_eq!(fixture.job(id)["state"], "stopping");
    let path = fixture.state.join(id).join("record.json");
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();

    // The endpoint is gone and the group cannot be checked. Both invocations
    // must report the uncertainty, instead of entering the shutdown wait.
    for _ in 0..2 {
        let (ok, result) = fixture.bulk(&[]);
        assert!(!ok, "{result}");
        assert_eq!(result["warnings"], serde_json::json!([]));
        let jobs = result["results"].as_array().unwrap();
        assert_eq!(jobs.len(), 1, "{result}");
        let job = &jobs[0];
        assert_eq!(job["id"], id);
        assert_eq!(job["status"], "unverified", "{result}");
        assert_eq!(job["selected_state"], "unknown");
        assert_eq!(job["job"]["state"], "unknown");
        assert!(job["job"]["finished_at_ms"].is_null());
    }
    assert_eq!(fs::read(&path).unwrap(), persisted);
    assert!(fixture.call(&["prune", "--dry-run"])["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn bulk_stop_waits_for_stopping_jobs_and_concurrent_bulk_stops_agree() {
    let fixture = Fixture::new();
    let first = fixture.call(&[
        "run",
        "--ttl",
        "20s",
        "--grace",
        "700ms",
        "--",
        // Ignoring TERM keeps this job stopping for its whole grace, so the
        // window observed below cannot end early.
        "/bin/sh",
        "-c",
        "trap '' TERM; exec /bin/sleep 20",
    ])["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (second, _) = fixture.start_labeled("a", "t", "stubborn", "700ms");
    let mut single = fixture.command(&["stop", &first]);
    let single = thread::spawn(move || single.output().unwrap());
    wait(|| (fixture.job(&first)["state"] == "stopping").then_some(()));
    let mut other = fixture.command(&["stop", "--all"]);
    let other = thread::spawn(move || other.output().unwrap());
    let (ok, value) = fixture.bulk(&[]);
    assert!(ok, "{value}");
    let other = other.join().unwrap();
    assert!(other.status.success(), "{}", parse(&other));
    for value in [value, parse(&other)] {
        for result in value["results"].as_array().unwrap() {
            assert_eq!(result["status"], "finished");
            assert_eq!(result["job"]["state"], "stopped");
        }
    }
    assert!(single.join().unwrap().status.success());
    assert_eq!(fixture.job(&first)["state"], "stopped");
    assert_eq!(fixture.job(&second)["state"], "stopped");
}

/// Restores a fixture file on drop, so teardown sees valid state even when an
/// assertion fails while the file is deliberately corrupted.
struct Restore(PathBuf, Vec<u8>);
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, &self.1);
    }
}

#[test]
fn record_naming_another_job_cannot_redirect_bulk_stop() {
    let fixture = Fixture::new();
    let (a, a_info) = fixture.start_labeled("o", "A", "normal", "100ms");
    let (b, b_info) = fixture.start_labeled("o", "B", "normal", "100ms");
    let b_deadline = fixture.job(&b)["expires_at_ms"].clone();
    let path = fixture.state.join(&a).join("record.json");
    let original = fs::read(&path).unwrap();
    let restore = Restore(path.clone(), original.clone());
    let mut corrupted: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(corrupted["task"], "A");
    corrupted["id"] = serde_json::json!(b);
    fs::write(&path, serde_json::to_vec(&corrupted).unwrap()).unwrap();

    let (ok, value) = fixture.bulk(&["--task", "A"]);
    assert!(!ok, "{value}");
    assert_eq!(value["complete"], false);
    assert!(value["results"].as_array().unwrap().is_empty(), "{value}");
    let warning = value["warnings"][0].as_str().unwrap();
    assert!(warning.starts_with(&a) && warning.contains("different job"));
    // An unfiltered view selects B once, from its own record, never via A.
    let (ok, dry) = fixture.bulk(&["--dry-run"]);
    assert!(!ok);
    assert_eq!(result_ids(&dry), sorted(&[&b]));
    let job = fixture.job(&b);
    assert_eq!(job["state"], "running");
    assert_eq!(job["expires_at_ms"], b_deadline);
    assert!(port_open(&b_info));
    assert!(port_open(&a_info));
    drop(restore);
    assert_eq!(fixture.job(&a)["state"], "running");
}

/// A test-owned endpoint at a seeded job's control socket. It accepts every
/// connection and trickles one byte at a time without ever ending a reply.
struct Trickler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    dir: PathBuf,
}

impl Trickler {
    fn new(dir: PathBuf) -> Self {
        use std::{io::Write, os::unix::net::UnixListener, sync::atomic::Ordering};
        let listener = UnixListener::bind(dir.join("ctl.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let mut streams = Vec::new();
            while !flag.load(Ordering::Relaxed) {
                if let Ok((stream, _)) = listener.accept() {
                    stream.set_nonblocking(true).unwrap();
                    streams.push(stream);
                }
                streams.retain_mut(|stream| match stream.write(b" ") {
                    Ok(_) => true,
                    Err(error) => error.kind() == std::io::ErrorKind::WouldBlock,
                });
                thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            stop,
            thread: Some(thread),
            dir,
        }
    }
}

impl Drop for Trickler {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Teardown must not try to manage the seeded record.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn trickling_control_endpoint_is_bounded_while_healthy_jobs_stop() {
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let (healthy, healthy_info) = fixture.start_labeled("a", "trickle", "stubborn", "100ms");
    let (record, launch) = fixture.finished_template();
    let unrelated = OwnedChild(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let fake = "0000000000cc";
    let mut seeded = record.clone();
    for (field, value) in [
        ("id", serde_json::json!(fake)),
        ("state", serde_json::json!("running")),
        ("created_at_ms", serde_json::json!(now_ms())),
        ("expires_at_ms", serde_json::json!(now_ms() + 60_000)),
        ("finished_at_ms", Value::Null),
        ("reason", Value::Null),
        ("owner", serde_json::json!("a")),
        ("task", serde_json::json!("trickle")),
        ("guardian_pid", serde_json::json!(unrelated.0.id())),
        ("command_pid", serde_json::json!(unrelated.0.id())),
    ] {
        seeded[field] = value;
    }
    let mut seeded_launch = launch.clone();
    seeded_launch["id"] = serde_json::json!(fake);
    fixture.seed_files(
        fake,
        &[
            ("record.json", serde_json::to_vec(&seeded).unwrap()),
            ("launch.json", serde_json::to_vec(&seeded_launch).unwrap()),
        ],
    );
    let _endpoint = Trickler::new(fixture.state.join(fake));

    let started = Instant::now();
    let (ok, value) = fixture.bulk(&["--task", "trickle"]);
    let elapsed = started.elapsed();
    assert!(!ok, "{value}");
    assert_eq!(value["complete"], false);
    // Two Stop attempts, each with an absolute 2s exchange bound.
    assert!(elapsed >= Duration::from_millis(3_900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(7_000), "{elapsed:?}");
    let results = value["results"].as_array().unwrap();
    let by_id = |id: &str| results.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(by_id(&healthy)["status"], "finished");
    assert_eq!(by_id(&healthy)["job"]["state"], "stopped");
    assert_eq!(by_id(fake)["status"], "failed");
    assert!(by_id(fake)["error"].as_str().unwrap().contains("2s bound"));
    assert_port_closed(&healthy_info);

    // A single-ID stop is bounded by the same exchange limit.
    let started = Instant::now();
    let output = fixture.command(&["stop", fake]).output().unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_millis(4_000));
    let mut unrelated = unrelated;
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

#[test]
fn altered_launch_grace_or_metadata_cannot_abort_other_stops() {
    let fixture = Fixture::new();
    let (huge, huge_info) = fixture.start_labeled("g", "grace", "normal", "100ms");
    let (broken, broken_info) = fixture.start_labeled("g", "grace", "normal", "100ms");
    let (normal, normal_info) = fixture.start_labeled("g", "grace", "normal", "100ms");
    let (single, single_info) = fixture.start_labeled("g", "single", "normal", "100ms");
    let set_huge_grace = |id: &str| {
        let path = fixture.state.join(id).join("launch.json");
        let mut launch: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        launch["grace_ms"] = serde_json::json!(u64::MAX);
        fs::write(&path, serde_json::to_vec(&launch).unwrap()).unwrap();
    };
    set_huge_grace(&huge);
    set_huge_grace(&single);
    fs::write(fixture.state.join(&broken).join("launch.json"), b"not json").unwrap();

    let (ok, value) = fixture.bulk(&["--task", "grace"]);
    assert!(ok, "{value}");
    assert_eq!(value["complete"], true);
    assert_eq!(result_ids(&value), sorted(&[&huge, &broken, &normal]));
    for result in value["results"].as_array().unwrap() {
        assert_eq!(result["status"], "finished");
        assert_eq!(result["job"]["state"], "stopped");
    }
    for info in [&huge_info, &broken_info, &normal_info] {
        assert_port_closed(info);
    }
    assert!(port_open(&single_info));
    let stopped = fixture.call(&["stop", &single]);
    assert_eq!(stopped["job"]["state"], "stopped");
    assert_port_closed(&single_info);
}

#[test]
fn bulk_human_output_summarizes_and_escapes_failures() {
    let fixture = Fixture::new();
    let (live, live_info) = fixture.start_labeled("h", "human", "normal", "100ms");
    let (record, launch) = fixture.finished_template();
    let unknown = "0000000000dd";
    let mut stale = record.clone();
    for (field, value) in [
        ("id", serde_json::json!(unknown)),
        ("state", serde_json::json!("running")),
        ("created_at_ms", serde_json::json!(0)),
        ("finished_at_ms", Value::Null),
        ("owner", serde_json::json!("h")),
        ("task", serde_json::json!("human")),
        ("name", serde_json::json!("x\u{1b}[31my\u{7}")),
        // A live keeper PID keeps supervision unverified rather than
        // observed absent. It is never signalled.
        ("keeper_pid", serde_json::json!(std::process::id())),
        ("guardian_pid", Value::Null),
        ("command_pid", Value::Null),
    ] {
        stale[field] = value;
    }
    let mut stale_launch = launch.clone();
    stale_launch["id"] = serde_json::json!(unknown);
    fixture.seed_files(
        unknown,
        &[
            ("record.json", serde_json::to_vec(&stale).unwrap()),
            ("launch.json", serde_json::to_vec(&stale_launch).unwrap()),
        ],
    );
    let corrupt = "0000000000de";
    fixture.seed_files(corrupt, &[("record.json", b"not json".to_vec())]);
    let output = Command::new(env!("CARGO_BIN_EXE_proclease"))
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["stop", "--all", "--task", "human"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stdout.contains("Stopped 1 of 2 selected jobs."), "{stdout}");
    assert!(
        stderr.contains(&format!(
            "{unknown}: unverified: supervisor unavailable; refusing"
        )),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("Warning: {corrupt}:")), "{stderr}");
    for text in [&stdout, &stderr] {
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
    }
    assert_eq!(fixture.job(&live)["state"], "stopped");
    assert_port_closed(&live_info);
    fs::remove_dir_all(fixture.state.join(unknown)).unwrap();
    fs::remove_dir_all(fixture.state.join(corrupt)).unwrap();
}

impl Fixture {
    /// A seeded running job served by a test-owned trickling endpoint.
    fn seed_trickler(&self, id: &str, task: &str, record: &Value, launch: &Value) -> Trickler {
        let mut seeded = record.clone();
        for (field, value) in [
            ("id", serde_json::json!(id)),
            ("state", serde_json::json!("running")),
            ("created_at_ms", serde_json::json!(now_ms())),
            ("expires_at_ms", serde_json::json!(now_ms() + 60_000)),
            ("finished_at_ms", Value::Null),
            ("reason", Value::Null),
            ("owner", serde_json::json!("r")),
            ("task", serde_json::json!(task)),
            ("guardian_pid", Value::Null),
            ("command_pid", Value::Null),
        ] {
            seeded[field] = value;
        }
        let mut seeded_launch = launch.clone();
        seeded_launch["id"] = serde_json::json!(id);
        self.seed_files(
            id,
            &[
                ("record.json", serde_json::to_vec(&seeded).unwrap()),
                ("launch.json", serde_json::to_vec(&seeded_launch).unwrap()),
            ],
        );
        Trickler::new(self.state.join(id))
    }
    fn sleeper(&self, task: &str) -> String {
        let result = self.call(&[
            "run",
            "--ttl",
            "60s",
            "--grace",
            "10ms",
            "--owner",
            "r",
            "--task",
            task,
            "--",
            "/bin/sleep",
            "60",
        ]);
        result["job"]["id"].as_str().unwrap().to_owned()
    }
}

#[test]
fn bulk_stop_retains_selected_records_under_completion_retention_pressure() {
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    // One hundred newer finished records make every job completed by this
    // bulk stop the oldest, so each keeper's own completion prune would
    // collect it while dispatch is still delayed by the trickling endpoint.
    let newer = now_ms() + 600_000;
    let history: Vec<String> = (0..100).map(|i| format!("{:012x}", 0x100 + i)).collect();
    for (index, id) in history.iter().enumerate() {
        fixture.seed_history(id, &record, &launch, newer + index as u64);
    }
    let real: Vec<String> = (0..3).map(|_| fixture.sleeper("retain")).collect();
    let fake = "0000000000cf";
    let _endpoint = fixture.seed_trickler(fake, "retain", &record, &launch);

    let (ok, value) = fixture.bulk(&["--task", "retain"]);
    assert!(!ok, "{value}");
    let results = value["results"].as_array().unwrap();
    assert_eq!(results.len(), 4, "{value}");
    for result in results {
        if result["id"] == fake {
            assert_eq!(result["status"], "failed", "{result}");
            assert!(result["error"].as_str().unwrap().contains("2s bound"));
        } else {
            assert!(real.iter().any(|id| result["id"] == id.as_str()));
            assert_eq!(result["status"], "finished", "{result}");
            assert_eq!(result["job"]["state"], "stopped", "{result}");
            assert!(result["error"].is_null(), "{result}");
        }
    }
    // Once keepers exit, normal count-based retention resumes and collects
    // the oldest finished jobs, here the three just stopped.
    wait_for(Duration::from_secs(10), || {
        fixture.supervisors().is_empty().then_some(())
    });
    let report = fixture.call(&["prune"]);
    assert_eq!(report["deferred"], false, "{report}");
    for id in &real {
        assert!(!fixture.state.join(id).exists(), "{id} retained: {report}");
    }
    for id in &history {
        assert!(fixture.state.join(id).exists());
    }
}

#[test]
fn retention_protection_is_crash_released_and_never_blocks_launches() {
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let (record, launch) = fixture.finished_template();
    let old = now_ms() - 60_000;
    let history: Vec<String> = (0..101).map(|i| format!("{:012x}", 0x200 + i)).collect();
    for (index, id) in history.iter().enumerate() {
        fixture.seed_history(id, &record, &launch, old + index as u64);
    }
    let fake = "0000000000ce";
    let _endpoint = fixture.seed_trickler(fake, "slow", &record, &launch);
    let spawn_bulk = || {
        let mut command = fixture.command(&["stop", "--all", "--task", "slow"]);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        OwnedChild(command.spawn().unwrap())
    };
    let mut bulk = spawn_bulk();

    // Freeze this exact child once it holds protection, so the checks below do
    // not depend on its short dispatch window. Holding the root launch lock
    // here means the child is not inside its root-locked selection; as it is
    // the only possible holder, a contended exclusive probe proves its shared
    // guard is active. Check it again after the acknowledged stop: the child
    // could have dropped protection and queued its final prune in between.
    // Kill/reap a missed child before releasing the root lock, or its pending
    // lock acquisition could leave it suspended while holding that lock.
    wait_for(Duration::from_secs(3), || {
        let root = fs::File::open(fixture.state.join(".lock")).ok()?;
        root.lock().unwrap();
        let guard = fs::File::open(fixture.state.join(".retention")).ok()?;
        match guard.try_lock() {
            Ok(()) => return None,
            Err(fs::TryLockError::WouldBlock) => (),
            Err(error) => panic!("{error}"),
        }
        let pid = bulk.0.id() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) },
            pid
        );
        assert!(libc::WIFSTOPPED(status), "bulk not stopped: {status}");
        match guard.try_lock() {
            Ok(()) => {
                bulk.0.kill().unwrap();
                bulk.0.wait().unwrap();
                bulk = spawn_bulk();
                return None;
            }
            Err(fs::TryLockError::WouldBlock) => (),
            Err(error) => panic!("{error}"),
        }
        Some(())
    });

    // While the bulk stop holds protection, explicit collection is deferred.
    let report = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(report["deferred"], true, "{report}");
    let report = fixture.call(&["prune"]);
    assert_eq!(report["deferred"], true, "{report}");
    assert!(report["removed"].as_array().unwrap().is_empty());
    assert!(fixture.state.join(&history[0]).exists());
    // Launches (which also run collection under the root lock) progress and
    // are excluded from the already fixed selection.
    let started = Instant::now();
    let later = fixture.sleeper("slow");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(bulk.0.try_wait().unwrap().is_none(), "bulk ended too early");
    let report = fixture.call(&["prune", "--dry-run"]);
    assert_eq!(report["deferred"], true, "{report}");

    // A killed holder cannot leave protection behind. SIGKILL also ends a
    // stopped process, and no finalizer runs.
    bulk.0.kill().unwrap();
    bulk.0.wait().unwrap();
    let report = fixture.call(&["prune"]);
    assert_eq!(report["deferred"], false, "{report}");
    assert_eq!(
        report["removed"],
        serde_json::json!([history[0]]),
        "{report}"
    );
    assert_eq!(fixture.job(&later)["state"], "running");

    // Protection that cannot be verified fails before any job is contacted.
    let guard = fixture.state.join(".retention");
    let target = fixture.dir.path().join("elsewhere");
    fs::remove_file(&guard).unwrap();
    std::os::unix::fs::symlink(&target, &guard).unwrap();
    let output = fixture
        .command(&["stop", "--all", "--task", "slow"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = parse(&output)["error"].as_str().unwrap().to_owned();
    assert!(error.contains("retention guard"), "{error}");
    assert!(!target.exists());
    assert_eq!(fixture.job(&later)["state"], "running");
    let (_, dry) = fixture.bulk(&["--dry-run", "--task", "slow"]);
    assert_eq!(dry["results"].as_array().unwrap().len(), 2, "{dry}");
    fs::remove_file(&guard).unwrap();
    let job = fixture.call(&["stop", &later])["job"].clone();
    assert_eq!(job["state"], "stopped");
}

// Readiness observation (`run --wait-for-port/--wait-for-log`).

/// A loopback port with no listener at the time of the call.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn service_path() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/service.py")
        .to_str()
        .unwrap()
        .to_owned()
}

impl Fixture {
    fn ready_path(&self) -> PathBuf {
        self.dir
            .path()
            .join(format!("r-{}.json", uuid::Uuid::new_v4().simple()))
    }
    /// The same CLI invocation without `--json`.
    fn human(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_proclease"));
        cmd.arg("--state-dir").arg(&self.state).args(args);
        cmd
    }
    fn only_job(&self) -> Value {
        wait(|| {
            let jobs = self.call(&["list", "--all"])["jobs"].clone();
            let jobs = jobs.as_array().unwrap();
            (jobs.len() == 1 && jobs[0]["state"] == "running").then(|| jobs[0].clone())
        })
    }
    fn no_jobs(&self) -> bool {
        self.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
            && fs::read_dir(&self.state)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().to_string())
                        .all(|name| {
                            !(name.len() == 12 && name.chars().all(|c| c.is_ascii_hexdigit()))
                        })
                })
                .unwrap_or(true)
    }
}

fn release(ready: &std::path::Path, suffix: &str) {
    fs::write(ready.with_extension(suffix), b"").unwrap();
}

#[test]
fn readiness_waits_for_delayed_port_and_boundary_log_text() {
    let fixture = Fixture::new();
    let port = free_port().to_string();
    let ready = fixture.ready_path();
    let service = service_path();
    let child = fixture
        .command(&[
            "run",
            "--ttl",
            "30s",
            "--grace",
            "100ms",
            "--wait-for-port",
            &port,
            "--wait-for-log",
            "READY-TOKEN",
            "--wait-timeout",
            "12s",
            "--",
            "/usr/bin/python3",
            &service,
            "staged",
            ready.to_str().unwrap(),
            "--port",
            &port,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = scopeguard_child(child);
    let job = fixture.only_job();
    // Nothing listens yet, so the wait cannot have succeeded.
    assert!(child.0.try_wait().unwrap().is_none());
    release(&ready, "release");
    let info = ready_file(&ready);
    assert!(port_open(&info));
    // The port alone is insufficient; the log criterion is still pending.
    assert!(child.0.try_wait().unwrap().is_none());
    release(&ready, "release2");
    let output = child.finish();
    assert!(output.status.success(), "{}", describe(&output));
    let result = parse(&output);
    let readiness = &result["readiness"];
    assert_eq!(readiness["status"], "ready", "{result}");
    assert_eq!(readiness["ready"], true);
    assert_eq!(readiness["port"]["satisfied"], true);
    assert_eq!(readiness["port"]["address"], format!("127.0.0.1:{port}"));
    assert_eq!(readiness["log"]["satisfied"], true);
    assert_eq!(readiness["timeout_ms"], 12_000);
    assert!(result.get("error").is_none());
    assert_eq!(result["reused"], false);
    assert_eq!(result["job"]["id"], job["id"]);
    assert_eq!(result["job"]["state"], "running");
    // Readiness never changes the lease, which dates from launch.
    let current = fixture.job(job["id"].as_str().unwrap());
    assert_eq!(current["expires_at_ms"], job["expires_at_ms"]);
    assert_eq!(
        current["expires_at_ms"].as_u64().unwrap() - current["created_at_ms"].as_u64().unwrap(),
        30_000
    );
}

#[test]
fn readiness_timeout_requires_both_criteria_and_keeps_job_supervised() {
    let fixture = Fixture::new();
    let port = free_port().to_string();
    let ready = fixture.ready_path();
    release(&ready, "release");
    let service = service_path();
    let output = fixture
        .command(&[
            "run",
            "--ttl",
            "30s",
            "--grace",
            "100ms",
            "--wait-for-port",
            &port,
            "--wait-for-log",
            "READY-TOKEN",
            "--wait-timeout",
            "3s",
            "--",
            "/usr/bin/python3",
            &service,
            "staged",
            ready.to_str().unwrap(),
            "--port",
            &port,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let result = parse(&output);
    let readiness = &result["readiness"];
    assert_eq!(readiness["status"], "timed_out", "{result}");
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["port"]["satisfied"], true, "{result}");
    assert_eq!(readiness["log"]["satisfied"], false);
    assert!(readiness["waited_ms"].as_u64().unwrap() >= 3_000);
    assert_eq!(result["error"], "readiness not confirmed: timed_out");
    let id = result["job"]["id"].as_str().unwrap();
    assert_eq!(result["job"]["state"], "running");
    // Still supervised under the original deadline; nothing was killed.
    let current = fixture.job(id);
    assert_eq!(current["state"], "running");
    assert_eq!(current["expires_at_ms"], result["job"]["expires_at_ms"]);
    assert_eq!(
        current["expires_at_ms"].as_u64().unwrap() - current["created_at_ms"].as_u64().unwrap(),
        30_000
    );
    assert!(port_open(&ready_file(&ready)));
    assert_eq!(fixture.call(&["stop", id])["job"]["state"], "stopped");
}

#[test]
fn readiness_rechecks_a_port_that_closed_before_the_log_matched() {
    let fixture = Fixture::new();
    let port = free_port().to_string();
    let ready = fixture.ready_path();
    let service = service_path();
    // The fixture accepts only the first readiness connection, closes its
    // listener, then prints the token while still running.
    let output = fixture
        .command(&[
            "run",
            "--ttl",
            "30s",
            "--grace",
            "100ms",
            "--wait-for-port",
            &port,
            "--wait-for-log",
            "PORT-CLOSED-READY",
            "--wait-timeout",
            "3s",
            "--",
            "/usr/bin/python3",
            &service,
            "accept-once",
            ready.to_str().unwrap(),
            "--port",
            &port,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let result = parse(&output);
    let readiness = &result["readiness"];
    assert_eq!(readiness["status"], "timed_out", "{result}");
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["log"]["satisfied"], true, "{result}");
    assert_eq!(readiness["port"]["satisfied"], false, "{result}");
    // The earlier accepted connection really happened, and the job is still
    // running under its original lease.
    assert!(!port_open(&ready_file(&ready)));
    let id = result["job"]["id"].as_str().unwrap();
    let current = fixture.job(id);
    assert_eq!(current["state"], "running");
    assert_eq!(current["expires_at_ms"], result["job"]["expires_at_ms"]);
    assert_eq!(fixture.call(&["stop", id])["job"]["state"], "stopped");
}

#[test]
fn readiness_stops_promptly_for_exit_expiry_and_terminal_retries() {
    let fixture = Fixture::new();
    let port = free_port().to_string();
    // Early exit: the port never opens; the wait ends with the job, not the budget.
    let started = Instant::now();
    let output = fixture
        .command(&[
            "run",
            "--grace",
            "100ms",
            "--wait-for-port",
            &port,
            "--wait-timeout",
            "60s",
            "--",
            "/usr/bin/false",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(started.elapsed() < Duration::from_secs(20));
    let result = parse(&output);
    let status = result["readiness"]["status"].as_str().unwrap();
    assert!(
        ["job_stopping", "job_finished"].contains(&status),
        "{result}"
    );
    assert_eq!(result["readiness"]["ready"], false);
    assert_eq!(result["job"]["reason"], "command_exit");
    let id = result["job"]["id"].as_str().unwrap();
    assert_eq!(fixture.terminal(id)["state"], "failed");

    // Expiry before readiness.
    let started = Instant::now();
    let output = fixture
        .command(&[
            "run",
            "--ttl",
            "1s",
            "--grace",
            "100ms",
            "--wait-for-port",
            &port,
            "--wait-timeout",
            "60s",
            "--",
            "/bin/sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(started.elapsed() < Duration::from_secs(20));
    let result = parse(&output);
    let status = result["readiness"]["status"].as_str().unwrap();
    assert!(
        ["lease_expired", "job_stopping", "job_finished"].contains(&status),
        "{result}"
    );
    let id = result["job"]["id"].as_str().unwrap();
    assert_eq!(fixture.terminal(id)["state"], "expired");

    // A finished keyed job whose retained log matches is never ready.
    let echo = [
        "run",
        "--grace",
        "100ms",
        "--key",
        "echo-1",
        "--",
        "/bin/echo",
        "hello-ready",
    ];
    let first = fixture.call(&echo);
    let id = first["job"]["id"].as_str().unwrap().to_owned();
    fixture.terminal(&id);
    let mut retry = echo.to_vec();
    retry.splice(1..1, ["--wait-for-log", "hello-ready"]);
    let output = fixture.command(&retry).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let result = parse(&output);
    assert_eq!(result["reused"], true);
    assert_eq!(result["job"]["id"], id.as_str());
    assert_eq!(result["readiness"]["status"], "job_finished", "{result}");
    assert_eq!(result["readiness"]["log"]["satisfied"], false);
    assert_eq!(
        fixture.call(&["list", "--all"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn invalid_readiness_flags_launch_nothing() {
    let fixture = Fixture::new();
    let long = "x".repeat(513);
    for flags in [
        vec!["--wait-for-port", "0"],
        vec!["--wait-for-port", "70000"],
        vec!["--wait-for-port", "3000", "--wait-timeout", "0s"],
        vec!["--wait-for-port", "3000", "--wait-timeout", "6m"],
        vec!["--wait-for-port", "3000", "--wait-timeout", "forever"],
        vec!["--wait-timeout", "5s"],
        vec!["--wait-for-log", ""],
        vec!["--wait-for-log", "a\nb"],
        vec!["--wait-for-log", long.as_str()],
    ] {
        let mut args = vec!["run", "--ttl", "30s"];
        args.extend(&flags);
        args.extend(["--", "/bin/sleep", "30"]);
        let output = fixture.command(&args).output().unwrap();
        assert!(!output.status.success(), "{flags:?}");
        if flags[1] != "70000" {
            // Validation errors use the JSON error envelope, without a job.
            let result = parse(&output);
            assert!(result["error"].is_string(), "{flags:?}: {result}");
            assert!(result.get("job").is_none(), "{flags:?}: {result}");
        }
        assert!(fixture.no_jobs(), "{flags:?} launched a job");
    }
}

#[test]
fn keyed_readiness_retry_is_observational_and_wait_releases_launch_lock() {
    use std::io::{BufRead, BufReader};
    let fixture = Fixture::new();
    let ready = fixture.ready_path();
    let service = service_path();
    let base = [
        "run",
        "--ttl",
        "30s",
        "--grace",
        "100ms",
        "--key",
        "preview-1",
        "--",
        "/usr/bin/python3",
        service.as_str(),
        "normal",
        ready.to_str().unwrap(),
    ];
    let first = fixture.call(&base);
    let id = first["job"]["id"].as_str().unwrap().to_owned();
    ready_file(&ready);

    // Readiness flags are invocation-time checks, not launch identity.
    let mut with_log = base.to_vec();
    with_log.splice(1..1, ["--wait-for-log", "service-ready"]);
    let result = fixture.call(&with_log);
    assert_eq!(result["reused"], true);
    assert_eq!(result["job"]["id"], id.as_str());
    assert_eq!(
        result["job"]["expires_at_ms"],
        first["job"]["expires_at_ms"]
    );
    assert_eq!(result["readiness"]["status"], "ready", "{result}");

    // An unreachable port: the human-mode retry announces its wait only
    // after releasing the launch lock.
    let unbound = free_port().to_string();
    let mut with_port = base.to_vec();
    with_port.splice(1..1, ["--wait-for-port", unbound.as_str()]);
    let child = fixture
        .human(&with_port)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = scopeguard_child(child);
    let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert!(line.starts_with("Waiting up to 30s"), "{line}");
    assert!(line.contains(&id), "{line}");
    // Another launch completes while that wait is in progress.
    let other = fixture.call(&["run", "--grace", "100ms", "--", "/bin/sleep", "30"]);
    let other_id = other["job"]["id"].as_str().unwrap();
    assert!(child.0.try_wait().unwrap().is_none());
    // Stopping the job ends the wait promptly, unready, with the job ID.
    assert_eq!(fixture.call(&["stop", &id])["job"]["state"], "stopped");
    let output = child.finish();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut rest).unwrap();
    assert_eq!(output.status.code(), Some(1), "{rest}");
    assert!(
        rest.contains("Readiness not confirmed (job_stopping)")
            || rest.contains("Readiness not confirmed (job_finished)"),
        "{rest}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(&id));

    // A retry against the retained stopped job never reports it ready and
    // never creates or renews a job.
    let output = fixture.command(&with_log).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result = parse(&output);
    assert_eq!(result["reused"], true);
    assert_eq!(result["job"]["state"], "stopped");
    assert_eq!(result["readiness"]["status"], "job_finished");
    let jobs = fixture.call(&["list", "--all"])["jobs"].clone();
    let mut ids: Vec<_> = jobs
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    let mut expected = vec![id.clone(), other_id.to_owned()];
    expected.sort();
    assert_eq!(ids, expected);
    fixture.call(&["stop", other_id]);
}

/// A spawned CLI process that is always reaped, killing it first if a test
/// assertion fails while it is still waiting.
struct ReapedChild(std::process::Child);

fn scopeguard_child(child: std::process::Child) -> ReapedChild {
    ReapedChild(child)
}

impl ReapedChild {
    fn finish(&mut self) -> Output {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        if let Some(mut pipe) = self.0.stdout.take() {
            std::io::Read::read_to_end(&mut pipe, &mut stdout).unwrap();
        }
        if let Some(mut pipe) = self.0.stderr.take() {
            std::io::Read::read_to_end(&mut pipe, &mut stderr).unwrap();
        }
        let status = self.0.wait().unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

impl Drop for ReapedChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn describe(output: &Output) -> String {
    format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[track_caller]
fn ready_file(path: &std::path::Path) -> Value {
    ready(path)
}

// Foreground sessions (`run --foreground`) with file-based control.

/// A `run --foreground --json` invocation owned by the test. Its stdout lines
/// are collected as they arrive. If a test fails while it still runs, it gets
/// SIGTERM (the ordinary bounded cleanup) and is killed only after that; it is
/// always reaped, so its PID is never reused while this value lives.
struct Session {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
    stderr: PathBuf,
}

impl Session {
    fn start(fixture: &Fixture, options: &[&str], command: &[&str]) -> Self {
        use std::io::BufRead;
        let mut args = vec!["run", "--foreground", "--grace", "100ms", "--owner", "test"];
        args.extend_from_slice(options);
        args.push("--");
        args.extend_from_slice(command);
        let stderr = fixture
            .dir
            .path()
            .join(format!("fg-{}.err", uuid::Uuid::new_v4().simple()));
        let mut child = fixture
            .command(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            lines,
            stderr,
        }
    }
    #[track_caller]
    fn startup(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("no startup report; stderr: {}", self.diagnostics()));
        serde_json::from_str(&line).unwrap()
    }
    fn diagnostics(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.stderr).unwrap_or_default()).into_owned()
    }
    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
    #[track_caller]
    fn exit_within(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let status = wait_for(timeout, || self.child.try_wait().unwrap());
        // Nothing follows the single startup report on stdout.
        assert!(
            matches!(
                self.lines.recv_timeout(Duration::from_secs(5)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            ),
            "unexpected extra stdout"
        );
        status
    }
    /// Signal the unreaped child this test spawned.
    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
            thread::sleep(Duration::from_millis(35));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn service_command<'a>(service: &'a str, mode: &'a str, ready: &'a str) -> [&'a str; 4] {
    ["/usr/bin/python3", service, mode, ready]
}

#[test]
fn foreground_holds_the_session_until_exit_and_never_uses_a_socket() {
    let fixture = Fixture::new();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m", "--wait-for-log", "phase-one"],
        &["/bin/sh", "-c", "echo phase-one; sleep 1; echo phase-two"],
    );
    let started = session.startup();
    assert_eq!(started["readiness"]["ready"], true, "{started}");
    let job = &started["job"];
    assert_eq!(job["mode"], "foreground");
    assert_eq!(job["transport"], "file");
    let id = job["id"].as_str().unwrap().to_owned();
    let dir = fixture.state.join(&id);
    // The invocation is held after startup; the job is controlled by files.
    assert!(session.running(), "returned right after startup");
    assert!(dir.join("ctl.lock").exists());
    assert!(!dir.join("ctl.sock").exists());
    assert!(fs::read_dir(&fixture.state)
        .unwrap()
        .flatten()
        .all(|entry| !entry.file_name().to_string_lossy().starts_with(".probe-")));
    let status = session.exit_within(Duration::from_secs(15));
    assert_eq!(status.code(), Some(0), "{}", session.diagnostics());
    let record = fixture.terminal(&id);
    assert_eq!(record["state"], "exited");
    assert_eq!(record["finalized_by_keeper"], true);
    assert!(!dir.join("ctl.lock").exists() && !dir.join("ctl.d").exists());
    let logs = fixture.call(&["logs", &id]);
    assert_eq!(logs["lines"], serde_json::json!(["phase-one", "phase-two"]));

    // A failing command ends the session with a failure status.
    let mut failing = Session::start(&fixture, &["--ttl", "1m"], &["/bin/sh", "-c", "exit 3"]);
    let id = failing.startup()["job"]["id"].as_str().unwrap().to_owned();
    assert_eq!(failing.exit_within(Duration::from_secs(15)).code(), Some(1));
    let record = fixture.terminal(&id);
    assert_eq!(
        (record["state"].clone(), record["exit_code"].clone()),
        ("failed".into(), 3.into())
    );
}

#[test]
fn foreground_controls_from_other_invocations_never_renew_the_lease() {
    let fixture = Fixture::new();
    let service = service_path();
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m", "--log-limit", "2000"],
        &service_command(&service, "flood", ready.to_str().unwrap()),
    );
    let id = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    let first = fixture.job(&id);
    assert_eq!(first["state"], "running");
    // Observation, logs and list never renew the lease.
    thread::sleep(Duration::from_millis(100));
    fixture.call(&["logs", &id]);
    assert_eq!(fixture.job(&id)["expires_at_ms"], first["expires_at_ms"]);
    // Capture stays bounded while the session holds the job.
    wait(|| (fixture.job(&id)["logs_truncated"] == true).then_some(()));
    // An explicit extension from a separate invocation is applied once.
    let extended = fixture.call(&["extend", &id, "--by", "1m"]);
    assert_eq!(
        extended["job"]["expires_at_ms"].as_u64().unwrap(),
        first["expires_at_ms"].as_u64().unwrap() + 60_000
    );
    assert_eq!(
        fixture.job(&id)["expires_at_ms"],
        extended["job"]["expires_at_ms"]
    );
    let over = fixture
        .command(&["extend", &id, "--by", "24h"])
        .output()
        .unwrap();
    assert!(!over.status.success());
    assert!(describe(&over).contains("24h"), "{}", describe(&over));
    let stopped = fixture.call(&["stop", &id]);
    assert_eq!(stopped["job"]["state"], "stopped");
    assert_eq!(stopped["job"]["logs_truncated"], true);
    assert_eq!(
        session.exit_within(Duration::from_secs(15)).code(),
        Some(0),
        "{}",
        session.diagnostics()
    );
    assert_port_closed(&info);
    let output = fixture.command(&["stop", &id]).output().unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    let error = fixture
        .command(&["extend", &id, "--by", "1m"])
        .output()
        .unwrap();
    assert!(!error.status.success());
}

#[test]
fn foreground_expiry_and_frontend_signals_clean_the_owned_group() {
    let fixture = Fixture::new();
    let service = service_path();

    // Expiry ends the session; a TERM-resistant child is still killed.
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "2s"],
        &service_command(&service, "stubborn", ready.to_str().unwrap()),
    );
    let id = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    assert_eq!(session.exit_within(Duration::from_secs(15)).code(), Some(0));
    assert_eq!(fixture.terminal(&id)["state"], "expired");
    assert_port_closed(&info);

    // An ordinary interrupt stops the job with bounded cleanup before exit.
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m"],
        &service_command(&service, "stubborn", ready.to_str().unwrap()),
    );
    let id = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    session.signal(libc::SIGINT);
    let status = session.exit_within(Duration::from_secs(15));
    assert_eq!(status.code(), Some(130), "{}", session.diagnostics());
    // The frontend returned only after the keeper's final record. An
    // ordinary signal is an orderly request, recorded as a requested stop.
    let record: Value =
        serde_json::from_slice(&fs::read(fixture.state.join(&id).join("record.json")).unwrap())
            .unwrap();
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["reason"], "requested", "{record}");
    assert!(record["error"].is_null(), "{record}");
    assert_eq!(record["finalized_by_keeper"], true, "{record}");
    assert_port_closed(&info);

    // Abrupt loss of the frontend still closes the keeper's liveness pipe,
    // without a stop request: that is lost supervision, not a stop.
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m"],
        &service_command(&service, "stubborn", ready.to_str().unwrap()),
    );
    let id = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    session.signal(libc::SIGKILL);
    session.exit_within(Duration::from_secs(5));
    fixture.terminal(&id);
    // On macOS a derived view can report the group gone before the keeper's
    // final write adds its note, so read the persisted final record.
    let path = fixture.state.join(&id).join("record.json");
    let record = wait(|| {
        let record: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        (record["state"] != "stopping").then_some(record)
    });
    assert_eq!(record["state"], "interrupted", "{record}");
    assert_eq!(record["reason"], "supervision_lost", "{record}");
    assert!(
        record["error"]
            .as_str()
            .unwrap()
            .contains("foreground session ended"),
        "{record}"
    );
    assert_port_closed(&info);
}

/// A pipe whose buffer is already full and which the test does not read, so
/// any write the CLI makes to it blocks.
struct FullPipe {
    reader: std::io::PipeReader,
    prefilled: usize,
}

impl FullPipe {
    /// The pipe and its write end, filled while non-blocking and then made
    /// blocking again before it is handed to the CLI.
    fn new() -> (Self, std::io::PipeWriter) {
        use std::{io::Write, os::fd::AsRawFd};
        let (reader, mut writer) = std::io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let mut prefilled = 0;
        for chunk in [65_536, 4_096, 512, 1] {
            let bytes = vec![b'x'; chunk];
            loop {
                match writer.write(&bytes) {
                    Ok(written) => prefilled += written,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
        }
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        let pipe = Self { reader, prefilled };
        assert_eq!(pipe.unread(), prefilled);
        (pipe, writer)
    }
    /// Bytes buffered in the pipe and not yet read.
    fn unread(&self) -> usize {
        use std::os::fd::AsRawFd;
        let mut count: libc::c_int = 0;
        assert_eq!(
            unsafe { libc::ioctl(self.reader.as_raw_fd(), libc::FIONREAD, &mut count) },
            0
        );
        count as usize
    }
    /// Everything written after the prefill. Only call once the writer exited.
    fn drain(mut self) -> String {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut self.reader, &mut bytes).unwrap();
        String::from_utf8_lossy(&bytes[self.prefilled..]).into_owned()
    }
}

/// Lines from a pipe that the test does drain, sent as they arrive.
fn drained_lines(pipe: impl std::io::Read + Send + 'static) -> std::sync::mpsc::Receiver<String> {
    use std::io::BufRead;
    let (sender, lines) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in std::io::BufReader::new(pipe).lines() {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    lines
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Blocked {
    Stdout,
    Stderr,
}

/// One ordinary signal must end a foreground session within its documented
/// bound while stdout or stderr is a full pipe that nobody reads. The blocked
/// pipe is not read until the exit, the job's final record, the supervisors'
/// absence and the closed service port have all been verified.
fn first_signal_ends_session_despite_blocked_output(blocked: Blocked, json: bool, signal: i32) {
    let fixture = Fixture::new();
    let service = service_path();
    let ready = fixture.ready_path();
    let (full, writer) = FullPipe::new();
    let mut args = vec!["--state-dir", fixture.state.to_str().unwrap()];
    if json {
        args.push("--json");
    }
    args.extend([
        "run",
        "--foreground",
        "--ttl",
        "2m",
        "--grace",
        "100ms",
        "--owner",
        "test",
        "--",
    ]);
    args.extend(service_command(
        &service,
        "stubborn",
        ready.to_str().unwrap(),
    ));
    let mut command = Command::new(env!("CARGO_BIN_EXE_proclease"));
    command.args(&args).stdin(std::process::Stdio::null());
    match blocked {
        Blocked::Stdout => command
            .stdout(std::process::Stdio::from(writer))
            .stderr(std::process::Stdio::piped()),
        Blocked::Stderr => command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(writer)),
    };
    let mut child = scopeguard_child(command.spawn().unwrap());
    // Close this process's copies of the write ends, so the drained pipe
    // reaches end-of-file exactly when the CLI exits.
    drop(command);
    let drained = match blocked {
        Blocked::Stdout => drained_lines(child.0.stderr.take().unwrap()),
        Blocked::Stderr => drained_lines(child.0.stdout.take().unwrap()),
    };
    let id = fixture.only_job()["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    if blocked == Blocked::Stderr && json {
        // The single startup object was written; nothing else goes to stdout.
        let line = drained
            .recv_timeout(Duration::from_secs(20))
            .expect("startup report");
        let started: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(started["job"]["id"], id.as_str(), "{started}");
    }
    // Let the CLI reach its blocking write; the pipe stays full throughout.
    thread::sleep(Duration::from_millis(500));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "the session returned early"
    );
    assert_eq!(
        full.unread(),
        full.prefilled,
        "the CLI wrote to a full pipe"
    );

    // Exactly one ordinary signal.
    let signalled = Instant::now();
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, signal) }, 0);
    // The documented bound is the stop bound (100 ms grace + 2 s) plus 3 s.
    let status = wait_for(Duration::from_secs(10), || child.0.try_wait().unwrap());
    let elapsed = signalled.elapsed();
    assert_eq!(status.code(), Some(128 + signal), "{blocked:?} json={json}");
    assert!(elapsed < Duration::from_millis(6_500), "{elapsed:?}");

    // Still undrained: the keeper finished the job before the CLI exited.
    assert_eq!(full.unread(), full.prefilled);
    let record: Value =
        serde_json::from_slice(&fs::read(fixture.state.join(&id).join("record.json")).unwrap())
            .unwrap();
    // Every ordinary signal is recorded as a requested stop.
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["reason"], "requested", "{record}");
    assert!(record["error"].is_null(), "{record}");
    assert!(fixture.supervisors().is_empty());
    assert_port_closed(&info);

    // Only now read the blocked pipe. A signal after the startup report was
    // claimed never adds a second stdout object.
    let late: Vec<String> = drained.iter().collect();
    let rest = full.drain();
    match blocked {
        Blocked::Stdout => assert!(!rest.contains("received before startup"), "{rest}"),
        Blocked::Stderr if json => assert!(late.is_empty(), "{late:?}"),
        Blocked::Stderr => {}
    }
}

#[test]
fn foreground_first_signal_cleanup_never_waits_for_blocked_stdout() {
    first_signal_ends_session_despite_blocked_output(Blocked::Stdout, true, libc::SIGINT);
}

#[test]
fn foreground_first_signal_cleanup_never_waits_for_blocked_stderr() {
    // JSON mode: only the signal path writes to stderr.
    first_signal_ends_session_despite_blocked_output(Blocked::Stderr, true, libc::SIGTERM);
    // Human mode: the holding notice itself blocks the main thread on stderr.
    first_signal_ends_session_despite_blocked_output(Blocked::Stderr, false, libc::SIGHUP);
}

#[test]
fn foreground_keeper_loss_is_reported_and_never_finalized() {
    let fixture = Fixture::new();
    let service = service_path();
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m"],
        &service_command(&service, "stubborn", ready.to_str().unwrap()),
    );
    let started = session.startup();
    let id = started["job"]["id"].as_str().unwrap().to_owned();
    let info = ready_file(&ready);
    let keeper = fixture.job(&id)["keeper_pid"].as_u64().unwrap() as u32;
    // Signal only a live keeper of this fixture, identified by its argv.
    assert!(fixture.supervisors().contains(&keeper));
    assert_eq!(unsafe { libc::kill(keeper as i32, libc::SIGKILL) }, 0);
    let status = session.exit_within(Duration::from_secs(15));
    assert_eq!(status.code(), Some(1), "{}", session.diagnostics());
    assert_port_closed(&info);
    let record = fixture.job(&id);
    assert_ne!(record["finalized_by_keeper"], true, "{record}");
    assert!(
        matches!(
            record["state"].as_str().unwrap(),
            "interrupted" | "unknown" | "stopping"
        ),
        "{record}"
    );
}

#[test]
fn foreground_keys_are_mode_bound_and_reuse_never_attaches() {
    let fixture = Fixture::new();
    let service = service_path();
    let ready = fixture.ready_path();
    let command = service_command(&service, "normal", ready.to_str().unwrap());
    let options = ["--ttl", "1m", "--key", "fg-key"];
    let mut session = Session::start(&fixture, &options, &command);
    let id = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    ready_file(&ready);
    let run = |extra: &[&str]| {
        let mut args = vec!["run"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--grace", "100ms", "--owner", "test"]);
        args.extend_from_slice(&options);
        args.push("--");
        args.extend_from_slice(&command);
        let started = Instant::now();
        let output = fixture.command(&args).output().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "attached");
        output
    };
    // The same key cannot switch a foreground job to detached mode.
    for extra in [&[][..], &["--reuse"][..]] {
        let output = run(extra);
        assert!(!output.status.success());
        assert!(
            describe(&output).contains("differs: mode"),
            "{}",
            describe(&output)
        );
    }
    // Matching foreground retries return the job immediately.
    for extra in [&["--foreground"][..], &["--foreground", "--reuse"][..]] {
        let output = run(extra);
        assert!(output.status.success(), "{}", describe(&output));
        let value = parse(&output);
        assert_eq!(
            (value["job"]["id"].as_str(), value["reused"].as_bool()),
            (Some(id.as_str()), Some(true))
        );
    }
    assert_eq!(job_count(&fixture), 1);
    assert!(session.running());
    fixture.call(&["stop", &id]);
    assert_eq!(session.exit_within(Duration::from_secs(15)).code(), Some(0));
}

#[test]
fn bulk_stop_covers_mixed_socket_and_file_jobs() {
    let fixture = Fixture::new();
    let service = service_path();
    let (detached, detached_ready) = fixture.start("normal", "1m");
    let ready = fixture.ready_path();
    let mut session = Session::start(
        &fixture,
        &["--ttl", "1m"],
        &service_command(&service, "stubborn", ready.to_str().unwrap()),
    );
    let foreground = session.startup()["job"]["id"].as_str().unwrap().to_owned();
    let infos = [ready_file(&detached_ready), ready_file(&ready)];
    assert_eq!(fixture.job(&detached)["transport"], "socket");
    let result = fixture.call(&["stop", "--all"]);
    assert_eq!(result["complete"], true, "{result}");
    let mut ids = result_ids(&result);
    ids.sort();
    let mut expected = vec![detached.clone(), foreground.clone()];
    expected.sort();
    assert_eq!(ids, expected);
    for entry in result["results"].as_array().unwrap() {
        assert_eq!(entry["job"]["state"], "stopped", "{entry}");
    }
    assert_eq!(session.exit_within(Duration::from_secs(15)).code(), Some(0));
    for info in &infos {
        assert_port_closed(info);
    }
}
