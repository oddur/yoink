//! Deploy-time healthcheck polling. Four probe kinds, see [`Probe`]:
//! an HTTP probe (`DockerOps::healthcheck`, a one-shot curl container
//! against the container's name on the shared network), a TCP-connect
//! probe, a command that runs in the new container with `docker exec`,
//! and the Docker health status of the image HEALTHCHECK. Each polls
//! until healthy or the budget runs out. Backoff matches Kamal's
//! poller: `sleep min(attempt, time_left)`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use thiserror::Error;
use tokio::time::{Instant, sleep};
use tracing::debug;

use crate::base::caddy_version::MIN_CADDY_VERSION_TEXT;
use crate::base::host::Host;
use crate::config::{HealthcheckMode, ServiceRun};
use crate::docker_ops::{DockerError, DockerOps, HealthStatus};

/// Lines of command output that a failure message keeps.
const OUTPUT_TAIL_LINES: usize = 10;
/// Characters of one output line that a failure message keeps.
const OUTPUT_LINE_CHARS: usize = 200;
/// The shortest time that one command attempt gets, also when the
/// budget is almost spent.
const MIN_COMMAND_ATTEMPT: Duration = Duration::from_secs(1);
/// The longest time that one command attempt gets. A command that does
/// not exit in this time is a failed attempt, and the poll tries again.
const MAX_COMMAND_ATTEMPT: Duration = Duration::from_secs(10);

/// The kind of deploy probe that ran. The deploy log names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    Http,
    Tcp,
    Command,
    DockerHealth,
}

impl ProbeKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Tcp => "TCP",
            Self::Command => "command",
            Self::DockerHealth => "Docker health",
        }
    }
}

impl std::fmt::Display for ProbeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// The deploy probe of one service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe<'a> {
    Http { port: u16, path: &'a str },
    Tcp { port: u16 },
    Command(&'a [String]),
    DockerHealth,
}

impl Probe<'_> {
    #[must_use]
    pub const fn kind(&self) -> ProbeKind {
        match self {
            Self::Http { .. } => ProbeKind::Http,
            Self::Tcp { .. } => ProbeKind::Tcp,
            Self::Command(_) => ProbeKind::Command,
            Self::DockerHealth => ProbeKind::DockerHealth,
        }
    }
}

/// Pick the probe for `run`. `healthcheck_cmd` and `healthcheck:
/// docker` need no port, and config load makes sure that at most one
/// of them is set. They win over `healthcheck_path`, which then sets
/// only the Caddy active health URI. Without them, `port` with
/// `healthcheck_path` is the HTTP probe, and `port` alone is the TCP
/// probe. `None`: no port and no other probe, so no gate.
#[must_use]
pub fn probe_for(run: &ServiceRun) -> Option<Probe<'_>> {
    if let Some(cmd) = run.healthcheck_cmd.as_deref() {
        return Some(Probe::Command(cmd));
    }
    if run.healthcheck == Some(HealthcheckMode::Docker) {
        return Some(Probe::DockerHealth);
    }
    let port = run.port?;
    Some(match run.healthcheck_path.as_deref() {
        Some(path) => Probe::Http { port, path },
        None => Probe::Tcp { port },
    })
}

/// The result of one failed command check: its exit code and the last
/// lines of its output (stdout, then stderr), bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutput {
    pub exit_code: Option<i64>,
    pub tail: Vec<String>,
}

impl CheckOutput {
    fn new(exit_code: Option<i64>, output: &str) -> Self {
        Self {
            exit_code,
            tail: output_tail(output),
        }
    }
}

impl std::fmt::Display for CheckOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.exit_code {
            Some(code) => write!(f, "last exit code: {code}")?,
            None => f.write_str("last exit code: unknown")?,
        }
        if self.tail.is_empty() {
            return f.write_str(", no output");
        }
        write!(f, ", last {} output line(s):", self.tail.len())?;
        for line in &self.tail {
            write!(f, "\n    {line}")?;
        }
        Ok(())
    }
}

/// The last [`OUTPUT_TAIL_LINES`] lines of `output` that are not
/// empty, each cut to [`OUTPUT_LINE_CHARS`] characters.
fn output_tail(output: &str) -> Vec<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
    lines[start..]
        .iter()
        .map(|l| {
            if l.chars().count() > OUTPUT_LINE_CHARS {
                let cut: String = l.chars().take(OUTPUT_LINE_CHARS).collect();
                format!("{cut}...")
            } else {
                (*l).to_string()
            }
        })
        .collect()
}

#[derive(Debug, Error)]
pub enum HealthcheckError {
    #[error("docker error: {0}")]
    Docker(#[from] DockerError),
    #[error(
        "healthcheck timed out after {budget:?} ({attempts} attempts; last status: {last_http_status:?}{})",
        fmt_last_error(.last_error.as_deref())
    )]
    TimedOut {
        budget: Duration,
        attempts: u32,
        /// Most recent HTTP status a probe returned, if any. A later
        /// probe error does not clear it.
        last_http_status: Option<u16>,
        /// Most recent probe error seen during the budget, if any,
        /// with the number of the attempt that hit it. A probe error
        /// is retried like a non-200, so this is the only place it
        /// surfaces.
        last_error: Option<String>,
    },
    /// A command or Docker health probe did not pass in the budget.
    #[error(
        "{} timed out after {budget:?} ({attempts} attempts{}{})",
        check_name(*.probe),
        fmt_timed_out_check(*.probe, .last.as_ref()),
        fmt_last_error(.last_error.as_deref())
    )]
    CheckTimedOut {
        probe: ProbeKind,
        budget: Duration,
        attempts: u32,
        /// The most recent failed check. A later probe error does not
        /// clear it.
        last: Option<CheckOutput>,
        last_error: Option<String>,
    },
    /// The command exited 127 (not found), 126 (not executable) with
    /// "permission denied" in the output, or 126 or 127 in two attempts
    /// in a row. Another attempt gets the same result, so the poll
    /// stops.
    #[error(
        "command healthcheck cannot run {program:?} in the container (exit code 126 or 127 \
         means not executable or not found; {check})"
    )]
    CommandNotRunnable { program: String, check: CheckOutput },
    #[error("Docker reports the container unhealthy{}", fmt_last_check(.last.as_ref()))]
    DockerUnhealthy { last: Option<CheckOutput> },
    #[error(
        "run.healthcheck is docker, but the container has no Docker HEALTHCHECK: \
         add HEALTHCHECK to the image, or use run.healthcheck_cmd"
    )]
    NoDockerHealthcheck,
    /// The new proxy answered, but `caddy version` in it shows a Caddy
    /// older than [`MIN_CADDY_VERSION_TEXT`]. Such a Caddy fails each
    /// `/load` while its admin API listens on the unix socket.
    #[error(
        "the proxy runs Caddy {major}.{minor}.{patch}; the proxy needs Caddy {MIN_CADDY_VERSION_TEXT} or later \
         (Caddy 2.6.0 and earlier cannot load a config while the admin API listens on a unix \
         socket, caddyserver/caddy#5056). Set proxy.image to caddy:2 or a tag of {MIN_CADDY_VERSION_TEXT} or later"
    )]
    CaddyTooOld { major: u32, minor: u32, patch: u32 },
}

fn fmt_last_error(last_error: Option<&str>) -> String {
    last_error.map_or_else(String::new, |e| format!("; last probe error: {e}"))
}

fn fmt_last_check(last: Option<&CheckOutput>) -> String {
    last.map_or_else(String::new, |c| format!("; {c}"))
}

/// The name of a command or Docker health probe in a timeout message.
const fn check_name(probe: ProbeKind) -> &'static str {
    match probe {
        ProbeKind::DockerHealth => "Docker HEALTHCHECK",
        ProbeKind::Http | ProbeKind::Tcp | ProbeKind::Command => "command healthcheck",
    }
}

/// The last check of a timeout message. A Docker health probe without
/// a check result says that Docker ran no check.
fn fmt_timed_out_check(probe: ProbeKind, last: Option<&CheckOutput>) -> String {
    match (probe, last) {
        (ProbeKind::DockerHealth, None) => "; Docker ran no check yet; the HEALTHCHECK interval \
             may be longer than healthcheck_timeout"
            .to_string(),
        _ => fmt_last_check(last),
    }
}

/// Outcome of one probe attempt: healthy (caller stops polling), a
/// non-200 HTTP status, a failed check with its output, no result yet,
/// or a failed probe (ssh blip, docker API error). The timeout message
/// reports the latest of each. An `Err` from the attempt ends the poll.
enum AttemptOutcome {
    Healthy,
    Unhealthy(u16),
    CheckFailed(CheckOutput),
    Waiting,
    ProbeFailed(String),
}

/// Generic backoff loop shared by every probe kind. Calls `attempt_fn`
/// repeatedly until it returns `Healthy` or `budget` elapses. Backoff
/// is `min(attempt_secs, time_left)`, the shape Kamal's poller uses.
async fn poll_until<F, Fut>(
    kind: ProbeKind,
    budget: Duration,
    mut attempt_fn: F,
) -> Result<u32, HealthcheckError>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<AttemptOutcome, HealthcheckError>>,
{
    let deadline = Instant::now() + budget;
    let mut attempt: u32 = 0;
    let mut last_http_status: Option<u16> = None;
    let mut last_check: Option<CheckOutput> = None;
    let mut last_error: Option<String> = None;
    loop {
        attempt += 1;
        match attempt_fn(attempt).await? {
            AttemptOutcome::Healthy => return Ok(attempt),
            AttemptOutcome::Unhealthy(status) => last_http_status = Some(status),
            AttemptOutcome::CheckFailed(check) => last_check = Some(check),
            AttemptOutcome::Waiting => {}
            // A failed probe has no status and does not clear the
            // last real one. The attempt number shows how old the
            // error is.
            AttemptOutcome::ProbeFailed(e) => {
                last_error = Some(format!("attempt {attempt}: {e}"));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(match kind {
                ProbeKind::Http | ProbeKind::Tcp => HealthcheckError::TimedOut {
                    budget,
                    attempts: attempt,
                    last_http_status,
                    last_error,
                },
                ProbeKind::Command | ProbeKind::DockerHealth => HealthcheckError::CheckTimedOut {
                    probe: kind,
                    budget,
                    attempts: attempt,
                    last: last_check,
                    last_error,
                },
            });
        }
        let remaining = deadline - now;
        let backoff = Duration::from_secs(u64::from(attempt)).min(remaining);
        sleep(backoff).await;
    }
}

/// Poll a TCP-connect probe until it succeeds or `budget` elapses.
/// Used for services that don't expose a useful HTTP endpoint —
/// redis (line-protocol on :6379), caddy (TLS on :443), and so on.
/// "Healthy" here means "the new container is accepting TCP
/// connections" — same proxy for "the process is up + listening".
pub async fn poll_tcp(
    ops: &dyn DockerOps,
    host: &Host,
    network: &str,
    container: &str,
    port: u16,
    budget: Duration,
) -> Result<u32, HealthcheckError> {
    poll_until(ProbeKind::Tcp, budget, |attempt| async move {
        match ops.healthcheck_tcp(host, network, container, port).await {
            Ok(()) => {
                debug!(host = %host.address, container, attempt, "tcp probe ok");
                Ok(AttemptOutcome::Healthy)
            }
            Err(e) => {
                debug!(host = %host.address, container, attempt, error = %e, "tcp probe failed");
                Ok(AttemptOutcome::ProbeFailed(e.to_string()))
            }
        }
    })
    .await
}

/// Poll the new container's HTTP healthcheck endpoint until 200 or
/// `budget` elapses. Returns the number of attempts on success.
///
/// A probe that errors (ssh transport blip, daemon 5xx on the one-shot
/// curl container) counts as not-yet, same as `poll_tcp`: one bad
/// probe must not fail a deploy whose app would answer 200 on the
/// next attempt. The last error is kept for the timeout message.
///
/// The exception is a request the daemon rejected with a 4xx (the
/// probe network does not exist, or the probe image is absent and
/// the pull just failed). That is not a blip, so the error ends the
/// poll at once instead of after the whole budget.
pub async fn poll(
    ops: &dyn DockerOps,
    host: &Host,
    network: &str,
    container: &str,
    port: u16,
    path: &str,
    budget: Duration,
) -> Result<u32, HealthcheckError> {
    poll_until(ProbeKind::Http, budget, |attempt| async move {
        match ops.healthcheck(host, network, container, port, path).await {
            Ok(200) => {
                debug!(host = %host.address, container, attempt, "healthcheck 200");
                Ok(AttemptOutcome::Healthy)
            }
            Ok(status) => {
                debug!(host = %host.address, container, attempt, status, "healthcheck non-200");
                Ok(AttemptOutcome::Unhealthy(status))
            }
            Err(e) if e.is_daemon_rejection() => Err(e.into()),
            Err(e) => {
                debug!(host = %host.address, container, attempt, error = %e, "healthcheck probe failed");
                Ok(AttemptOutcome::ProbeFailed(e.to_string()))
            }
        }
    })
    .await
}

/// Run `cmd` in `container` with `docker exec` until it exits 0 or
/// `budget` elapses. Each attempt gets [`MAX_COMMAND_ATTEMPT`] or the
/// rest of the budget, if that is shorter (at least
/// [`MIN_COMMAND_ATTEMPT`]). A command that does not exit in that time
/// is a failed attempt, so one hung attempt does not use the whole
/// budget, and the deploy does not hang. A Docker error is retried, as the
/// TCP probe does: the container can restart while it starts up. See
/// [`not_runnable`] for the exit codes that end the poll at once.
pub async fn poll_command(
    ops: &dyn DockerOps,
    host: &Host,
    container: &str,
    cmd: &[String],
    budget: Duration,
) -> Result<u32, HealthcheckError> {
    let deadline = Instant::now() + budget;
    // True when the previous attempt exited 126 or 127.
    let previous_not_runnable = &AtomicBool::new(false);
    poll_until(ProbeKind::Command, budget, |attempt| async move {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(MAX_COMMAND_ATTEMPT)
            .max(MIN_COMMAND_ATTEMPT);
        let exec = ops.exec_oneshot(host, container, cmd.to_vec());
        let Ok(result) = tokio::time::timeout(left, exec).await else {
            previous_not_runnable.store(false, Ordering::Relaxed);
            debug!(host = %host.address, container, attempt, "command probe did not exit");
            return Ok(AttemptOutcome::ProbeFailed(format!(
                "the command did not exit in {left:?}"
            )));
        };
        match result {
            Ok(out) if out.succeeded() => {
                debug!(host = %host.address, container, attempt, "command probe exit 0");
                Ok(AttemptOutcome::Healthy)
            }
            Ok(out) => {
                debug!(host = %host.address, container, attempt, exit_code = ?out.exit_code, "command probe failed");
                // A line break between the two, so the last stdout line
                // and the first stderr line stay apart. An unknown exit
                // code is a failed attempt, not a pass.
                let output = format!("{}\n{}", out.stdout, out.stderr);
                let code_126_or_127 = matches!(out.exit_code, Some(126 | 127));
                let previous = previous_not_runnable.swap(code_126_or_127, Ordering::Relaxed);
                let check = CheckOutput::new(out.exit_code, &output);
                if code_126_or_127 && (previous || not_runnable(out.exit_code, &output)) {
                    return Err(HealthcheckError::CommandNotRunnable {
                        program: cmd.first().cloned().unwrap_or_default(),
                        check,
                    });
                }
                Ok(AttemptOutcome::CheckFailed(check))
            }
            Err(e) => {
                previous_not_runnable.store(false, Ordering::Relaxed);
                debug!(host = %host.address, container, attempt, error = %e, "command probe error");
                Ok(AttemptOutcome::ProbeFailed(e.to_string()))
            }
        }
    })
    .await
}

/// True when one result shows that the command cannot run, so another
/// attempt gets the same result: exit code 127 (not found), or 126
/// (not executable) with "permission denied" in the output. Exit code
/// 126 also comes from an exec that failed to start for a short time,
/// so 126 alone is a failed attempt. Two results of 126 or 127 in a
/// row also end the poll, see [`poll_command`].
fn not_runnable(exit_code: Option<i64>, output: &str) -> bool {
    match exit_code {
        Some(127) => true,
        Some(126) => output.to_lowercase().contains("permission denied"),
        _ => false,
    }
}

/// Read the Docker health status of `container` until it is `healthy`
/// or `budget` elapses. `unhealthy` of a running container with a
/// failing streak ends the poll at once, as does a container without
/// a HEALTHCHECK. Docker can keep `unhealthy` from before a crash while
/// the container restarts, so `unhealthy` of a container that does not
/// run, or with a failing streak of 0, is not a result yet. The image
/// sets how often Docker runs the check, so a long HEALTHCHECK
/// interval needs a long budget.
pub async fn poll_docker_health(
    ops: &dyn DockerOps,
    host: &Host,
    container: &str,
    budget: Duration,
) -> Result<u32, HealthcheckError> {
    poll_until(ProbeKind::DockerHealth, budget, |attempt| async move {
        let health = match ops.container_health(host, container).await {
            Ok(Some(health)) => health,
            Ok(None) => return Err(HealthcheckError::NoDockerHealthcheck),
            Err(e) => {
                debug!(host = %host.address, container, attempt, error = %e, "health inspect failed");
                return Ok(AttemptOutcome::ProbeFailed(e.to_string()));
            }
        };
        let last = (health.last_exit_code.is_some() || health.last_output.is_some()).then(|| {
            CheckOutput::new(
                health.last_exit_code,
                health.last_output.as_deref().unwrap_or_default(),
            )
        });
        debug!(host = %host.address, container, attempt, status = %health.status, "docker health");
        match health.status {
            HealthStatus::Healthy => Ok(AttemptOutcome::Healthy),
            HealthStatus::Unhealthy if health.running && health.failing_streak != Some(0) => {
                Err(HealthcheckError::DockerUnhealthy { last })
            }
            HealthStatus::Unhealthy | HealthStatus::Starting => {
                Ok(last.map_or(AttemptOutcome::Waiting, AttemptOutcome::CheckFailed))
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_ops::{ContainerHealth, FakeDockerOps};

    fn host() -> Host {
        Host {
            user: "deploy".into(),
            address: "host-a".into(),
            port: None,
        }
    }

    fn daemon_error(status_code: u16, message: &str) -> DockerError {
        DockerError::Bollard {
            host: "host-a".into(),
            error: bollard::errors::Error::DockerResponseServerError {
                status_code,
                message: message.into(),
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn returns_ok_on_immediate_200() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Ok(200));
        let attempts = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn polls_again_then_succeeds() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Ok(503));
        ops.push_healthcheck(Ok(503));
        ops.push_healthcheck(Ok(200));
        let attempts = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_when_never_healthy() {
        let ops = FakeDockerOps::new();
        for _ in 0..50 {
            ops.push_healthcheck(Ok(503));
        }
        let err = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        match err {
            HealthcheckError::TimedOut {
                budget,
                attempts,
                last_http_status,
                last_error,
            } => {
                assert_eq!(budget, Duration::from_secs(3));
                assert!(attempts >= 2, "got {attempts}");
                assert_eq!(last_http_status, Some(503));
                assert_eq!(last_error, None);
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_returns_ok_on_immediate_connect() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck_tcp(Ok(()));
        let attempts = poll_tcp(&ops, &host(), "yoink", "c", 6379, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(attempts, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_retries_then_succeeds() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck_tcp(Err(crate::docker_ops::DockerError::Invalid("nope".into())));
        ops.push_healthcheck_tcp(Err(crate::docker_ops::DockerError::Invalid("nope".into())));
        ops.push_healthcheck_tcp(Ok(()));
        let attempts = poll_tcp(&ops, &host(), "yoink", "c", 6379, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(attempts, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_times_out_when_never_reachable() {
        let refused = || DockerError::Invalid("refused".into());
        let ops = FakeDockerOps::new();
        for _ in 0..50 {
            ops.push_healthcheck_tcp(Err(refused()));
        }
        let err = poll_tcp(&ops, &host(), "yoink", "c", 6379, Duration::from_secs(3))
            .await
            .unwrap_err();
        match err {
            HealthcheckError::TimedOut {
                attempts,
                last_error,
                ..
            } => {
                let last_error = last_error.expect("probe error kept");
                assert_eq!(last_error, format!("attempt {attempts}: {}", refused()));
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_after_probe_error_then_succeeds() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Err(DockerError::Invalid("ssh blip".into())));
        ops.push_healthcheck(Ok(200));
        let attempts = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_message_dates_an_early_probe_error() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Err(DockerError::Invalid("ssh blip".into())));
        for _ in 0..50 {
            ops.push_healthcheck(Ok(503));
        }
        let err = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("last status: Some(503)"), "got {message}");
        assert!(
            message.contains("last probe error: attempt 1: "),
            "got {message}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_rejection_fails_at_once() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Err(daemon_error(404, "network yoink not found")));
        // A second attempt would get this 200. The poll must not make it.
        ops.push_healthcheck(Ok(200));
        let err = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        match err {
            HealthcheckError::Docker(e) => {
                assert!(e.to_string().contains("network yoink not found"), "got {e}");
            }
            other => panic!("expected docker error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_server_error_is_retried() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Err(daemon_error(500, "daemon busy")));
        ops.push_healthcheck(Ok(200));
        let attempts = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_with_last_probe_error_in_message() {
        let ops = FakeDockerOps::new();
        ops.push_healthcheck(Ok(503));
        for _ in 0..50 {
            ops.push_healthcheck(Err(DockerError::Invalid("ssh blip".into())));
        }
        // The 503 from attempt 1 stays the last status: the attempts
        // that errored returned no status.
        let err = poll(
            &ops,
            &host(),
            "yoink",
            "c",
            3000,
            "/h",
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        match err {
            HealthcheckError::TimedOut {
                attempts,
                last_http_status,
                last_error,
                ..
            } => {
                assert!(attempts >= 2, "got {attempts}");
                assert_eq!(last_http_status, Some(503));
                let last_error = last_error.expect("probe error kept");
                assert!(
                    last_error.starts_with(&format!("attempt {attempts}: ")),
                    "got {last_error}"
                );
                assert!(last_error.contains("ssh blip"), "got {last_error}");
                assert!(message.contains("last probe error"), "got {message}");
                assert!(message.contains("ssh blip"), "got {message}");
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    fn exit(code: i64, stdout: &str, stderr: &str) -> crate::docker_ops::ExecResult {
        crate::docker_ops::ExecResult {
            exit_code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    fn pg_isready() -> Vec<String> {
        ["pg_isready", "-h", "127.0.0.1", "-U", "postgres"]
            .map(String::from)
            .to_vec()
    }

    #[tokio::test(start_paused = true)]
    async fn command_is_healthy_after_failed_attempts() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot(Ok(exit(2, "", "no response\n")));
        ops.push_exec_oneshot(Err(DockerError::Invalid("container is restarting".into())));
        ops.push_exec_oneshot(Ok(exit(0, "accepting connections\n", "")));
        let attempts = poll_command(
            &ops,
            &host(),
            "db-1",
            &pg_isready(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        let execs: Vec<_> = ops
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                crate::docker_ops::RecordedCall::ExecOneshot(_, container, cmd) => {
                    Some((container, cmd))
                }
                _ => None,
            })
            .collect();
        assert_eq!(execs, vec![("db-1".to_string(), pg_isready()); 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn failing_command_times_out_with_exit_code_and_output_tail() {
        let ops = FakeDockerOps::new();
        let noisy = (1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        for _ in 0..50 {
            ops.push_exec_oneshot(Ok(exit(1, &noisy, "refused\n")));
        }
        let err = poll_command(&ops, &host(), "db-1", &pg_isready(), Duration::from_secs(3))
            .await
            .unwrap_err();
        let message = err.to_string();
        let HealthcheckError::CheckTimedOut {
            probe,
            attempts,
            last,
            last_error,
            ..
        } = err
        else {
            panic!("expected a check timeout, got {err:?}");
        };
        assert_eq!(probe, ProbeKind::Command);
        assert!(attempts >= 2, "got {attempts}");
        assert_eq!(last_error, None);
        let last = last.expect("last check kept");
        assert_eq!(last.exit_code, Some(1));
        // stdout, then stderr, bounded to the last lines.
        assert_eq!(last.tail.len(), OUTPUT_TAIL_LINES);
        assert_eq!(last.tail.last().map(String::as_str), Some("refused"));
        assert_eq!(last.tail.first().map(String::as_str), Some("line 22"));
        assert!(
            message.starts_with("command healthcheck timed out after 3s"),
            "got {message}"
        );
        assert!(message.contains("last exit code: 1"), "got {message}");
        assert!(message.contains("\n    refused"), "got {message}");
        assert!(!message.contains("line 21\n"), "got {message}");
    }

    /// Regression: an exec without an exit code counted as exit 0.
    #[tokio::test(start_paused = true)]
    async fn unknown_exit_code_is_a_failed_attempt() {
        let ops = FakeDockerOps::new();
        for _ in 0..50 {
            ops.push_exec_oneshot(Ok(crate::docker_ops::ExecResult {
                exit_code: None,
                stdout: "PONG\n".into(),
                stderr: String::new(),
            }));
        }
        let err = poll_command(&ops, &host(), "r-1", &pg_isready(), Duration::from_secs(3))
            .await
            .unwrap_err();
        let message = err.to_string();
        let HealthcheckError::CheckTimedOut { attempts, last, .. } = err else {
            panic!("expected a check timeout, got {err:?}");
        };
        assert!(attempts >= 2, "got {attempts}");
        assert_eq!(last.expect("last check kept").exit_code, None);
        assert!(message.contains("last exit code: unknown"), "got {message}");
    }

    #[test]
    fn output_tail_cuts_long_lines() {
        let long = "x".repeat(OUTPUT_LINE_CHARS + 50);
        let tail = output_tail(&format!("\n{long}\n\n"));
        assert_eq!(tail, vec![format!("{}...", "x".repeat(OUTPUT_LINE_CHARS))]);
    }

    /// A command that does not exit must not hang the deploy: the
    /// attempt ends with the budget.
    #[tokio::test(start_paused = true)]
    async fn command_that_does_not_exit_times_out() {
        let ops = FakeDockerOps::new();
        ops.set_exec_oneshot_delay(Duration::from_secs(3600));
        for _ in 0..5 {
            ops.push_exec_oneshot(Ok(exit(0, "", "")));
        }
        let started = Instant::now();
        let err = poll_command(
            &ops,
            &host(),
            "w-1",
            &["sleep".into()],
            Duration::from_secs(10),
        )
        .await
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
        let HealthcheckError::CheckTimedOut {
            last, last_error, ..
        } = err
        else {
            panic!("expected a check timeout, got {err:?}");
        };
        assert_eq!(last, None);
        let last_error = last_error.expect("timeout kept");
        assert!(last_error.contains("did not exit"), "got {last_error}");
    }

    /// Regression: one attempt that did not exit used the whole budget,
    /// so the poll did not try again.
    #[tokio::test(start_paused = true)]
    async fn hung_attempt_is_a_failed_attempt_and_the_poll_retries() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot_delay(Duration::from_secs(3600));
        ops.push_exec_oneshot(Ok(exit(0, "", "")));
        let started = Instant::now();
        let attempts = poll_command(
            &ops,
            &host(),
            "w-1",
            &["check".into()],
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        // 10 s for the hung attempt and 1 s of backoff.
        assert_eq!(
            started.elapsed(),
            MAX_COMMAND_ATTEMPT + Duration::from_secs(1)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn command_not_found_fails_at_once() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot(Ok(exit(
            127,
            "",
            "exec: \"pg_isready\": executable file not found in $PATH\n",
        )));
        // A second attempt would get this exit 0. The poll must not make it.
        ops.push_exec_oneshot(Ok(exit(0, "", "")));
        let err = poll_command(
            &ops,
            &host(),
            "db-1",
            &pg_isready(),
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(&err, HealthcheckError::CommandNotRunnable { program, .. } if program == "pg_isready"),
            "got {err:?}"
        );
        assert!(
            message.contains("executable file not found"),
            "got {message}"
        );
    }

    /// Regression: exit code 126 ended the poll at once, also when it
    /// came from an exec that failed to start for a short time.
    #[tokio::test(start_paused = true)]
    async fn one_exit_126_without_permission_denied_is_retried() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot(Ok(exit(126, "", "OCI runtime exec failed\n")));
        ops.push_exec_oneshot(Ok(exit(1, "", "")));
        ops.push_exec_oneshot(Ok(exit(126, "", "OCI runtime exec failed\n")));
        ops.push_exec_oneshot(Ok(exit(0, "", "")));
        let attempts = poll_command(
            &ops,
            &host(),
            "db-1",
            &pg_isready(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn exit_126_with_permission_denied_fails_at_once() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot(Ok(exit(
            126,
            "",
            "exec: \"/check.sh\": Permission denied\n",
        )));
        ops.push_exec_oneshot(Ok(exit(0, "", "")));
        let err = poll_command(
            &ops,
            &host(),
            "db-1",
            &["/check.sh".into()],
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, HealthcheckError::CommandNotRunnable { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn two_exit_126_in_a_row_fail_the_poll() {
        let ops = FakeDockerOps::new();
        ops.push_exec_oneshot(Ok(exit(126, "", "")));
        ops.push_exec_oneshot(Ok(exit(126, "", "")));
        ops.push_exec_oneshot(Ok(exit(0, "", "")));
        let err = poll_command(
            &ops,
            &host(),
            "db-1",
            &pg_isready(),
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        let HealthcheckError::CommandNotRunnable { check, .. } = err else {
            panic!("expected not runnable, got {err:?}");
        };
        assert_eq!(check.exit_code, Some(126));
        let execs = ops
            .calls()
            .iter()
            .filter(|c| matches!(c, crate::docker_ops::RecordedCall::ExecOneshot(..)))
            .count();
        assert_eq!(execs, 2);
    }

    fn health(
        status: HealthStatus,
        exit_code: Option<i64>,
        output: Option<&str>,
    ) -> ContainerHealth {
        ContainerHealth {
            status,
            last_exit_code: exit_code,
            last_output: output.map(str::to_string),
            failing_streak: Some(i64::from(status == HealthStatus::Unhealthy)),
            running: true,
        }
    }

    /// Regression: Docker keeps `unhealthy` from before a crash while
    /// the container restarts. That failed the deploy at once, also when
    /// the restarted container became healthy.
    #[tokio::test(start_paused = true)]
    async fn docker_unhealthy_while_restarting_is_not_a_result() {
        let ops = FakeDockerOps::new();
        let restarting = ContainerHealth {
            running: false,
            ..health(HealthStatus::Unhealthy, Some(1), Some("crashed"))
        };
        let no_streak = ContainerHealth {
            failing_streak: Some(0),
            ..health(HealthStatus::Unhealthy, Some(1), Some("old"))
        };
        ops.push_container_health(Ok(Some(restarting)));
        ops.push_container_health(Ok(Some(no_streak)));
        ops.push_container_health(Ok(Some(health(HealthStatus::Healthy, Some(0), None))));
        let attempts = poll_docker_health(&ops, &host(), "c", Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(attempts, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn docker_health_waits_for_healthy() {
        let ops = FakeDockerOps::new();
        ops.push_container_health(Ok(Some(health(HealthStatus::Starting, None, None))));
        ops.push_container_health(Ok(Some(health(
            HealthStatus::Starting,
            Some(1),
            Some("not yet"),
        ))));
        ops.push_container_health(Ok(Some(health(HealthStatus::Healthy, Some(0), Some("ok")))));
        let attempts = poll_docker_health(&ops, &host(), "c", Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(attempts, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn docker_unhealthy_fails_at_once_with_the_check_output() {
        let ops = FakeDockerOps::new();
        ops.push_container_health(Ok(Some(health(
            HealthStatus::Unhealthy,
            Some(1),
            Some("curl: (7) Failed to connect\n"),
        ))));
        let err = poll_docker_health(&ops, &host(), "c", Duration::from_secs(60))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(err, HealthcheckError::DockerUnhealthy { .. }),
            "got {err:?}"
        );
        assert!(message.contains("last exit code: 1"), "got {message}");
        assert!(message.contains("Failed to connect"), "got {message}");
    }

    #[tokio::test(start_paused = true)]
    async fn docker_health_without_healthcheck_is_an_error() {
        let ops = FakeDockerOps::new();
        ops.push_container_health(Ok(None));
        let err = poll_docker_health(&ops, &host(), "c", Duration::from_secs(60))
            .await
            .unwrap_err();
        assert!(
            matches!(err, HealthcheckError::NoDockerHealthcheck),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("no Docker HEALTHCHECK"),
            "got {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn docker_health_times_out_while_starting() {
        let ops = FakeDockerOps::new();
        for _ in 0..50 {
            ops.push_container_health(Ok(Some(health(
                HealthStatus::Starting,
                Some(1),
                Some("warming up"),
            ))));
        }
        let err = poll_docker_health(&ops, &host(), "c", Duration::from_secs(3))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(
                err,
                HealthcheckError::CheckTimedOut {
                    probe: ProbeKind::DockerHealth,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert!(
            message.starts_with("Docker HEALTHCHECK timed out"),
            "got {message}"
        );
        assert!(message.contains("warming up"), "got {message}");
        assert!(!message.contains("ran no check"), "got {message}");
    }

    #[tokio::test(start_paused = true)]
    async fn docker_health_timeout_says_when_docker_ran_no_check() {
        let ops = FakeDockerOps::new();
        for _ in 0..50 {
            ops.push_container_health(Ok(Some(health(HealthStatus::Starting, None, None))));
        }
        let err = poll_docker_health(&ops, &host(), "c", Duration::from_secs(3))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains(
                "Docker ran no check yet; the HEALTHCHECK interval may be longer than \
                 healthcheck_timeout"
            ),
            "got {message}"
        );
    }

    #[test]
    fn probe_for_picks_the_configured_kind() {
        let cmd = vec!["redis-cli".to_string(), "ping".to_string()];
        let run = |f: &dyn Fn(&mut ServiceRun)| {
            let mut run = ServiceRun::default();
            f(&mut run);
            run
        };
        let worker = run(&|r| r.healthcheck_cmd = Some(cmd.clone()));
        assert_eq!(probe_for(&worker), Some(Probe::Command(&cmd)));
        let redis = run(&|r| {
            r.port = Some(6379);
            r.healthcheck_cmd = Some(cmd.clone());
        });
        assert_eq!(probe_for(&redis), Some(Probe::Command(&cmd)));
        // `healthcheck_path` is then only the Caddy health URI.
        let web = run(&|r| {
            r.port = Some(80);
            r.healthcheck_path = Some("/h".into());
            r.healthcheck_cmd = Some(cmd.clone());
        });
        assert_eq!(probe_for(&web), Some(Probe::Command(&cmd)));
        let docker = run(&|r| r.healthcheck = Some(HealthcheckMode::Docker));
        assert_eq!(probe_for(&docker), Some(Probe::DockerHealth));
        let docker_web = run(&|r| {
            r.port = Some(80);
            r.healthcheck_path = Some("/h".into());
            r.healthcheck = Some(HealthcheckMode::Docker);
        });
        assert_eq!(probe_for(&docker_web), Some(Probe::DockerHealth));
        let tcp = run(&|r| r.port = Some(6379));
        assert_eq!(probe_for(&tcp), Some(Probe::Tcp { port: 6379 }));
        let http = run(&|r| {
            r.port = Some(80);
            r.healthcheck_path = Some("/h".into());
        });
        assert_eq!(
            probe_for(&http),
            Some(Probe::Http {
                port: 80,
                path: "/h"
            })
        );
        assert_eq!(probe_for(&ServiceRun::default()), None);
    }
}
