//! Starting, restarting, watching and stopping one java application.
//!
//! Replaces `internal/app.go`.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use walkdir::WalkDir;

use crate::env::EnvironmentVars;
use crate::logging;
use crate::profile::Profile;

/// Java main class used to ask the database which computation applications are
/// configured for this container.
pub const LIST_COMP_APPS: &str = "mil.usace.army.opendcs.support.ListCompApps";

/// How long a java application gets to react to SIGTERM before it is killed.
/// Container runtimes normally allow PID 1 30 seconds, leave room to stop
/// every application we are supervising.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);

/// Environment variable holding the delay, in seconds, before an application
/// that exited is started again. The delay doubles for every consecutive
/// failure, so this is only the first one.
pub const RESTART_DELAY_SECONDS: &str = "RESTART_DELAY_SECONDS";

/// Environment variable holding how many times an application that keeps
/// failing is restarted before it is left alone. `0` turns restarting off, which
/// is what the Go version did: a dead application stays dead until the last one
/// goes and the container runtime replaces the pod.
pub const MAX_RESTART_ATTEMPTS: &str = "MAX_RESTART_ATTEMPTS";

/// How an application that has exited is brought back.
///
/// A computation application that cannot talk to the database exits
/// immediately, so restarting it the moment it dies would start a java virtual
/// machine every few seconds for hours. The delay doubles instead, and an
/// application that keeps failing is given up on so the container can exit and
/// be replaced rather than pretend to be healthy forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// How long to wait before the first restart of a failing application.
    pub initial_delay: Duration,
    /// Ceiling for the doubled delay.
    pub max_delay: Duration,
    /// An application that has been running this long is healthy again: its
    /// next failure starts the doubling over from `initial_delay`.
    pub stable_after: Duration,
    /// How many times an application is restarted while it keeps failing.
    pub max_restarts: u32,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_secs(5),
            max_delay: Duration::from_secs(5 * 60),
            stable_after: Duration::from_secs(5 * 60),
            max_restarts: 10,
        }
    }
}

impl RestartPolicy {
    /// Reads the tunables out of the current environment, this is what the
    /// program uses.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads from an arbitrary source so the policy can be tested without
    /// mutating global process state, like `EnvironmentVars::from_lookup`.
    ///
    /// Public for the tests in `tests/app.rs`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut policy = Self::default();
        if let Some(delay) = seconds(&get, RESTART_DELAY_SECONDS) {
            // Never above the cap, the startup summary would otherwise promise a
            // delay the policy then refuses to use.
            policy.initial_delay = delay.min(policy.max_delay);
        }
        if let Some(attempts) = count(&get, MAX_RESTART_ATTEMPTS) {
            policy.max_restarts = attempts;
        }
        policy
    }

    /// How long to wait before the restart that follows `attempt` consecutive
    /// failures, where the failure that just happened is attempt one.
    ///
    /// Public for the tests in `tests/app.rs`.
    pub fn delay_for(&self, attempt: u32) -> Duration {
        // checked_pow and saturating_mul keep a long failure streak, and a
        // policy read from the environment, away from an absurd delay.
        let factor = 2u32
            .checked_pow(attempt.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.initial_delay
            .saturating_mul(factor)
            .min(self.max_delay)
    }

    /// Whether a run that failed as attempt `attempt` is worth restarting.
    fn restarts(&self, attempt: u32) -> bool {
        attempt <= self.max_restarts
    }
}

fn seconds(get: &impl Fn(&str) -> Option<String>, name: &str) -> Option<Duration> {
    let value = get(name)?;
    match value.trim().parse::<u64>() {
        Ok(value) => Some(Duration::from_secs(value)),
        Err(err) => {
            // A mistyped variable is not a reason to refuse to run, but it had
            // better be visible in the container log.
            logging::log(format_args!(
                "Ignoring {name}={value}: {err}, expecting a number of seconds"
            ));
            None
        }
    }
}

fn count(get: &impl Fn(&str) -> Option<String>, name: &str) -> Option<u32> {
    let value = get(name)?;
    match value.trim().parse::<u32>() {
        Ok(value) => Some(value),
        Err(err) => {
            logging::log(format_args!(
                "Ignoring {name}={value}: {err}, expecting a whole number"
            ));
            None
        }
    }
}

/// What the supervisor should do with an application, as reported by
/// [`TsdbApp::observe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    /// java is alive.
    Running,
    /// java is gone and the application may be started again.
    RestartDue,
    /// java is gone and the restart policy wants another `Duration` to pass
    /// before it is started again.
    Waiting(Duration),
    /// java is gone and it will not be started again, either because it was
    /// stopped deliberately or because every restart failed.
    Stopped,
}

/// Where an application is in its restart cycle.
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// There is a java process to watch.
    Running,
    /// Not running, [`TsdbApp::observe`] reports [`AppState::RestartDue`] once
    /// `retry_at` has passed.
    Waiting { retry_at: Instant },
    /// Not running and not going to run again.
    Stopped,
}

/// One java application, started as a child process of this program.
pub struct TsdbApp {
    pub profile: Profile,
    install_dir: PathBuf,
    user_dir: PathBuf,
    app_class: String,
    class_path: String,
    policy: RestartPolicy,
    child: Option<Child>,
    phase: Phase,
    /// When the current java process was started, for
    /// [`RestartPolicy::stable_after`].
    started_at: Option<Instant>,
    /// Runs that ended too soon to count as healthy, reset by one that did not.
    failures: u32,
    /// Threads copying java's output. They finish on their own when java
    /// closes its stdout/stderr; joining them could block on a grandchild that
    /// inherited the pipes, so they are only kept alive.
    output_pumps: Vec<JoinHandle<()>>,
}

impl TsdbApp {
    /// Collects everything needed to start `app_class` for `profile`.
    pub fn new(
        profile: Profile,
        env: &EnvironmentVars,
        app_class: &str,
        policy: RestartPolicy,
    ) -> Result<Self> {
        Ok(Self {
            profile,
            install_dir: env.install_dir.clone(),
            user_dir: env.user_dir.clone(),
            app_class: app_class.to_string(),
            class_path: build_class_path(&env.user_dir, &env.install_dir)?,
            policy,
            child: None,
            phase: Phase::Stopped,
            started_at: None,
            failures: 0,
            output_pumps: Vec::new(),
        })
    }

    /// Starts the application in the background, both the first time and every
    /// time the supervisor asks for it back.
    ///
    /// A failed start is reported and counted like a failed run, so the
    /// application is tried again later instead of being forgotten.
    pub fn start(&mut self) -> Result<()> {
        match self.try_start() {
            Ok(()) => Ok(()),
            Err(err) => {
                match self.schedule_retry(false) {
                    Some(delay) => logging::app_event(
                        "error",
                        &self.profile.office,
                        &self.profile.app_name,
                        &format!(
                            "Unable to start: {err:#}, trying again in {}",
                            whole_seconds(delay)
                        ),
                    ),
                    None => logging::app_event(
                        "error",
                        &self.profile.office,
                        &self.profile.app_name,
                        &format!("Unable to start: {err:#}, not trying again"),
                    ),
                }
                Err(err)
            }
        }
    }

    fn try_start(&mut self) -> Result<()> {
        let prop_file = write_prop_file(
            &self.profile,
            &self.install_dir,
            &self.user_dir,
            &self.class_path,
        )?;
        let java = find_java()?;
        let mut command = java_command(&java, &prop_file, &self.app_class, &self.profile);

        logging::app_event(
            "info",
            &self.profile.office,
            &self.profile.app_name,
            "Starting application",
        );
        logging::log(format_args!("Command was {}", describe_command(&command)));

        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("unable to start {}", self.label()))?;

        // The Go version copied java's stdout through as unlabelled lines
        // because the applications emit their own structured log records.
        let stdout = child
            .stdout
            .take()
            .context("java stdout pipe was not created")?;
        let stderr = child
            .stderr
            .take()
            .context("java stderr pipe was not created")?;
        // The pumps of the previous run are done once java closed its pipes, and
        // a restart must not accumulate them.
        self.output_pumps.retain(|pump| !pump.is_finished());
        self.output_pumps
            .push(pump_output(stdout, &self.profile, "info"));
        self.output_pumps
            .push(pump_output(stderr, &self.profile, "error"));
        self.child = Some(child);
        self.phase = Phase::Running;
        self.started_at = Some(Instant::now());

        logging::log(format_args!("App started"));
        Ok(())
    }

    /// Reports what to do with this application next, reaping the java process
    /// once it has exited. Replaces the `active` flag the Go version set from a
    /// waiter goroutine.
    pub fn observe(&mut self) -> AppState {
        match self.phase {
            Phase::Stopped => AppState::Stopped,
            Phase::Waiting { retry_at } => {
                let now = Instant::now();
                if now >= retry_at {
                    AppState::RestartDue
                } else {
                    AppState::Waiting(retry_at - now)
                }
            }
            Phase::Running => self.watch(),
        }
    }

    /// Whether the supervisor still intends to start this application again,
    /// without touching the java process.
    pub fn will_restart(&self) -> bool {
        matches!(self.phase, Phase::Waiting { .. })
    }

    /// How long until the pending restart is due, `None` when nothing is
    /// waiting to come back.
    pub fn restart_in(&self) -> Option<Duration> {
        match self.phase {
            Phase::Waiting { retry_at } => Some(retry_at.saturating_duration_since(Instant::now())),
            _ => None,
        }
    }

    fn watch(&mut self) -> AppState {
        let Some(mut child) = self.child.take() else {
            self.phase = Phase::Stopped;
            return AppState::Stopped;
        };
        match child.try_wait() {
            Ok(None) => {
                self.child = Some(child);
                if self.failures > 0 && self.is_stable() {
                    self.failures = 0;
                    logging::log(format_args!(
                        "App {} has stayed up long enough, restart attempts reset",
                        self.label()
                    ));
                }
                AppState::Running
            }
            Ok(Some(status)) => self.report_exit(status),
            Err(err) => {
                // The process may still be running, but a child we cannot wait
                // on is a child we cannot supervise, so it is treated as gone.
                logging::log(format_args!(
                    "App {} could not be waited on: {err}",
                    self.label()
                ));
                self.report_death("it could not be waited on")
            }
        }
    }

    fn report_exit(&mut self, status: ExitStatus) -> AppState {
        if !status.success() {
            logging::app_event(
                "error",
                &self.profile.office,
                &self.profile.app_name,
                &format!("App failed with {status}"),
            );
        }
        self.report_death(&format!("with {status}"))
    }

    /// Shared tail of every "this run is over" path: say so and either schedule
    /// the restart or give up on the application.
    fn report_death(&mut self, why: &str) -> AppState {
        logging::log(format_args!("App {} has died {why}", self.label()));
        let healthy = self.is_stable();
        self.started_at = None;
        match self.schedule_retry(healthy) {
            Some(delay) => {
                logging::app_event(
                    "info",
                    &self.profile.office,
                    &self.profile.app_name,
                    &format!(
                        "Restarting in {} (restart {} of {})",
                        whole_seconds(delay),
                        self.failures,
                        self.policy.max_restarts
                    ),
                );
                if delay.is_zero() {
                    AppState::RestartDue
                } else {
                    AppState::Waiting(delay)
                }
            }
            None => {
                logging::app_event(
                    "error",
                    &self.profile.office,
                    &self.profile.app_name,
                    &format!(
                        "Giving up after {} failed attempt(s), it is not coming back",
                        self.failures
                    ),
                );
                AppState::Stopped
            }
        }
    }

    /// Accounts for a run that did not work out and decides whether to try
    /// again. A run that lasted [`RestartPolicy::stable_after`] starts a new
    /// streak instead of extending the old one. Returns how long to wait before
    /// the next attempt, or `None` when this application is done trying.
    fn schedule_retry(&mut self, was_healthy: bool) -> Option<Duration> {
        self.failures = if was_healthy {
            1
        } else {
            self.failures.saturating_add(1)
        };
        if !self.policy.restarts(self.failures) {
            self.phase = Phase::Stopped;
            return None;
        }
        let delay = self.policy.delay_for(self.failures);
        self.phase = Phase::Waiting {
            retry_at: Instant::now() + delay,
        };
        Some(delay)
    }

    /// Whether the current java process has been up long enough to count as
    /// healthy.
    fn is_stable(&self) -> bool {
        self.started_at
            .is_some_and(|started| started.elapsed() >= self.policy.stable_after)
    }

    /// Asks java to shut down and only kills it if it ignores the request. The
    /// application is not restarted after this, it was asked to stop.
    pub fn shutdown(&mut self) {
        self.phase = Phase::Stopped;
        self.started_at = None;
        self.failures = 0;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let label = self.label();

        if let Ok(Some(_)) = child.try_wait() {
            return;
        }

        let pid = child.id();
        logging::log(format_args!("Sending SIGTERM to {label} (pid {pid})"));
        // SAFETY: kill(2) is async-signal-safe and the pid is our own child.
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
            let err = std::io::Error::last_os_error();
            logging::log(format_args!("Unable to signal {label} (pid {pid}): {err}"));
        }

        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(err) => {
                    logging::log(format_args!(
                        "Unable to wait for {label} (pid {pid}): {err}"
                    ));
                    break;
                }
            }
        }

        logging::log(format_args!(
            "{label} did not stop within {}s, killing it",
            SHUTDOWN_GRACE.as_secs()
        ));
        let _ = child.kill();
        let _ = child.wait();
    }

    /// `OFFICE/appName`, the label the Go version used in its log messages.
    pub fn label(&self) -> String {
        format!("{}/{}", self.profile.office, self.profile.app_name)
    }
}

/// A delay written the way an operator sets it in the environment: whole
/// seconds.
fn whole_seconds(duration: Duration) -> String {
    format!("{}s", duration.as_secs())
}

/// Every jar under the user directory followed by every jar under the install
/// directory, in the platform's java class path format.
///
/// Public for the tests in `tests/app.rs`.
pub fn build_class_path(user_dir: &Path, install_dir: &Path) -> Result<String> {
    let mut jars: Vec<String> = Vec::new();
    for root in [user_dir, install_dir] {
        if !root.is_dir() {
            bail!(
                "Directory doesn't exist in this environment: {}",
                root.display()
            );
        }
        // sort_by_file_name matches filepath.WalkDir's lexical order so the
        // class path, and therefore the java behavior, is reproducible.
        for entry in WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|entry| match entry {
                Ok(entry) => Some(entry),
                Err(err) => {
                    // One unreadable directory is not a reason to lose the
                    // whole class path.
                    logging::log(format_args!("Unable to scan for jars: {err}"));
                    None
                }
            })
        {
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.path().extension().is_some_and(|ext| ext == "jar") {
                jars.push(entry.path().display().to_string());
            }
        }
    }
    Ok(jars.join(":"))
}

/// Name of the java `@argfile` for one profile. It is written next to the
/// profile, which is the working directory unless configured otherwise.
///
/// Public for the tests in `tests/app.rs`.
pub fn prop_file_path(profile: &Profile) -> PathBuf {
    profile
        .profile_file
        .parent()
        .unwrap_or(Path::new(""))
        .join(format!("args-{}-{}", profile.office, profile.app_name))
}

/// Writes the java options file, `-cp` plus the system properties OpenDCS
/// expects. The file is what keeps the command line under the OS limit.
///
/// Public for the tests in `tests/app.rs`.
pub fn write_prop_file(
    profile: &Profile,
    install_dir: &Path,
    user_dir: &Path,
    class_path: &str,
) -> Result<PathBuf> {
    let path = prop_file_path(profile);
    let mut props_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // The Go version left the tail of the previous contents behind.
        .truncate(true)
        .mode(0o644)
        .open(&path)
        .with_context(|| format!("unable to create {}", path.display()))?;

    writeln!(props_file, "-cp {class_path}").context("unable to write class path")?;
    writeln!(props_file, "-Xms300m").context("unable to write initial heap")?;
    writeln!(props_file, "-Xmx300m").context("unable to write maximum heap")?;
    writeln!(props_file, "-XX:-UseBASE64Intrinsics")
        .context("unable to write disable base64 intrinsics")?;

    // Uncomment if you need to connect VisualVM when this is running in a docker container.
    // writeln!(props_file, "-Dcom.sun.management.jmxremote")?;
    // writeln!(props_file, "-Dcom.sun.management.jmxremote.port=9010")?;
    // writeln!(props_file, "-Dcom.sun.management.jmxremote.local.only=false")?;
    // writeln!(props_file, "-Dcom.sun.management.jmxremote.authenticate=false")?;
    // writeln!(props_file, "-Dcom.sun.management.jmxremote.ssl=false")?;
    let properties = [
        ("DCSTOOL_HOME", install_dir.display().to_string()),
        ("DCSTOOL_USERDIR", user_dir.display().to_string()),
        ("DECODES_INSTALL_DIR", install_dir.display().to_string()),
        ("APP_NAME", profile.app_name.clone()),
        (
            "logback.configurationFile",
            "/opt/opendcs/logback.xml".to_string(),
        ),
        ("LOG_LEVEL", "INFO".to_string()),
    ];
    for (name, value) in properties {
        writeln!(props_file, "-D{name}={value}")
            .with_context(|| format!("unable to write -D{name}"))?;
    }

    Ok(path)
}

/// The java command line for one profile.
///
/// Public for the tests in `tests/app.rs`.
pub fn java_command(java: &Path, prop_file: &Path, app_class: &str, profile: &Profile) -> Command {
    let mut command = Command::new(java);
    command
        .arg(format!("@{}", prop_file.display()))
        .arg(app_class)
        .arg("-P")
        .arg(&profile.profile_file)
        .arg("-a")
        .arg(&profile.app_name);
    command
}

/// Renders a command the way Go's `exec.Cmd.String()` did, for the logs.
///
/// Public for the tests in `tests/app.rs`.
pub fn describe_command(command: &Command) -> String {
    let mut parts = vec![command.get_program().to_string_lossy().into_owned()];
    parts.extend(command.get_args().map(|arg| {
        let arg = arg.to_string_lossy();
        if arg.chars().any(char::is_whitespace) {
            format!("'{arg}'")
        } else {
            arg.into_owned()
        }
    }));
    parts.join(" ")
}

fn find_java() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH is not set, unable to find java")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join("java");
        if is_executable(&candidate) {
            logging::log(format_args!("Found java at '{}'", candidate.display()));
            return Ok(candidate);
        }
    }
    bail!("Unable to find java on the PATH")
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Runs a java application to completion and returns everything it wrote to
/// stdout. Used to ask the database what to start, where stdout is data and
/// therefore captured while diagnostics stay on our stderr.
pub fn run_and_capture(
    profile: &Profile,
    env: &EnvironmentVars,
    app_class: &str,
) -> Result<String> {
    let class_path = build_class_path(&env.user_dir, &env.install_dir)?;
    let prop_file = write_prop_file(profile, &env.install_dir, &env.user_dir, &class_path)?;
    let java = find_java()?;
    let mut command = java_command(&java, &prop_file, app_class, profile);
    logging::log(format_args!("Command was {}", describe_command(&command)));

    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("unable to run {app_class}"))?;
    if !output.status.success() {
        bail!(
            "{app_class} failed with {} and said: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Copies java's output line by line to our own stdout, then reports that the
/// stream ended. Replaces Go's `redirectPipe`.
fn pump_output<R: std::io::Read + Send + 'static>(
    pipe: R,
    profile: &Profile,
    level: &'static str,
) -> JoinHandle<()> {
    let office = profile.office.clone();
    let app_name = profile.app_name.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            match line {
                Ok(line) => logging::java_output(line.trim_end_matches('\r')),
                Err(err) => {
                    logging::log(format_args!(
                        "Unable to read {office}/{app_name} output: {err}"
                    ));
                    break;
                }
            }
        }
        logging::app_event(level, &office, &app_name, "Log output terminated.");
    })
}
