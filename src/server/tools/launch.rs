//! Starting and stopping the game process.
//!
//! The rest of this server drives a game that is already up: it speaks BRP to a port it was
//! configured with, and nothing in it can make such a game exist. That gap is why every launch
//! used to be a hand-written shell command outside the agent -- a `Start-Process` with the
//! arguments spelled out again, which is a place for a typo, a forgotten `--sujet`, or a second
//! copy of a game that was already running.
//!
//! This module closes the gap with two deliberately narrow tools:
//!
//! - `launch` starts the binary **detached**: no shell, no console window of its own (its stdio
//!   goes to a log file this module names), and it outlives this server. It waits for BRP and
//!   answers with the pid, the port, whether the game is ready and which frame it is on.
//! - `kill` stops a process **this server started**. A pid it did not start is refused unless
//!   the caller passes `force`, because the other `genesia.exe` on the machine is somebody
//!   else's instance and closing it ends their test.
//!
//! A port that already answers BRP is never launched over: the reply is a refusal that carries
//! the pid of the process holding it, which is the useful answer -- the caller wanted a game on
//! that port, and one is already there.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sysinfo::{Pid, System};
use tracing::{info, warn};

/// How long `launch` watches for BRP when the caller does not say.
pub const DEFAULT_WAIT_MS: u64 = 2_000;
/// The longest `launch` waits before answering. A game that is still loading keeps running and
/// the reply says so; waiting longer than a minute only makes the agent think the call hung.
pub const MAX_WAIT_MS: u64 = 60_000;
/// How often a wait looks at the game while it is starting: the port, the process, the frame.
const POLL: Duration = Duration::from_millis(200);
/// How long one BRP request to a game may take before the probe calls the port unanswering.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// How long a connection to the game's port may take: a host that does not answer the connection
/// is not a game that took a request. Short, because Windows drops a SYN to a port nothing
/// listens on rather than refusing it, so a probe of a free port costs this timeout in full.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);

/// The processes this server started, by pid.
///
/// The point of the set is `kill`'s refusal: a pid in it is this session's game, a pid outside
/// it is not, and the second kind is never closed without `force`. Pids are remembered for the
/// life of the server process, which is the life of the agent session that launched them.
#[derive(Debug, Default)]
pub struct LaunchState {
    started: Mutex<HashSet<u32>>,
    /// One HTTP client for every probe and quit request. Building a client per request costs more
    /// than the poll interval it is meant to watch, and a shared one keeps the connection to a
    /// starting game alive, which is what makes the readiness poll cheap.
    http: std::sync::OnceLock<reqwest::Client>,
}

impl LaunchState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<u32>> {
        self.started.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The shared client, built on first use. `None` means the build failed, which is a broken
    /// TLS/HTTP stack rather than a game that is down.
    fn http(&self) -> Option<&reqwest::Client> {
        if self.http.get().is_none() {
            if let Ok(client) = reqwest::Client::builder()
                .timeout(PROBE_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
            {
                let _ = self.http.set(client);
            }
        }
        self.http.get()
    }

    fn remember(&self, pid: u32) {
        self.lock().insert(pid);
    }

    fn forget(&self, pid: u32) {
        self.lock().remove(&pid);
    }

    fn is_ours(&self, pid: u32) -> bool {
        self.lock().contains(&pid)
    }

    /// The pids this server started that are still processes, oldest first: what a refusal names
    /// so the caller can see whether the pid it asked about is simply one this session lost.
    fn ours_alive(&self) -> Vec<u32> {
        let mut pids: Vec<u32> = self.lock().iter().copied().collect();
        pids.sort_unstable();
        pids.retain(|pid| process_present(*pid).is_some());
        pids
    }
}

/// What `launch` accepts, after the request struct has been read.
pub struct Launch<'a> {
    pub exe: &'a str,
    pub cwd: Option<&'a str>,
    pub args: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub wait_ms: u64,
    /// The BRP port the new game is expected to open.
    pub port: u16,
    /// The port this server itself talks to, so the reply can say when they differ.
    pub server_port: u16,
}

/// Start the game, wait for BRP, and answer in the shape the agent reads.
pub async fn launch(state: &LaunchState, request: Launch<'_>) -> Value {
    let Launch { exe, cwd, args, env, wait_ms, port, server_port } = request;
    let wait_ms = wait_ms.clamp(POLL.as_millis() as u64, MAX_WAIT_MS);

    // The executable: resolved against `cwd` when it is relative, so a caller may pass
    // `target/debug/genesia.exe` with `cwd` set to the worktree it belongs to.
    let cwd_given = cwd.map(PathBuf::from);
    if let Some(dir) = &cwd_given {
        if !dir.is_dir() {
            return refusal(json!({
                "launched": false,
                "exe": exe,
                "cwd": dir.display().to_string(),
            }), format!("no such working directory: {} — nothing was started", dir.display()));
        }
    }
    let exe_path = match (PathBuf::from(exe), &cwd_given) {
        (path, _) if path.is_absolute() => path,
        (path, Some(dir)) => dir.join(path),
        (path, None) => path,
    };
    if !exe_path.is_file() {
        return refusal(json!({
            "launched": false,
            "exe": exe_path.display().to_string(),
        }), format!(
            "no such executable: {} — `launch` needs the path of the game binary, absolute or \
             relative to `cwd` (for example <worktree>/target/debug/genesia.exe); nothing was started",
            exe_path.display()
        ));
    }
    let cwd_path = cwd_given.or_else(|| exe_path.parent().map(Path::to_path_buf));

    // A game already on the port is the answer, not an obstacle: never start a second one.
    let listening = pid_listening_on(port);
    let before = probe(state, port).await;
    if before.occupied || listening.is_some() {
        let pid = listening;
        let how = match (&before.instance, before.frame) {
            (Some(instance), Some(frame)) => format!(" (instance {instance}, frame {frame})"),
            (_, Some(frame)) => format!(" (frame {frame})"),
            _ => String::new(),
        };
        let holder = match pid {
            Some(pid) => format!("pid {pid} is listening on it"),
            None => "something is listening on it, and netstat did not name its process".to_string(),
        };
        let kill_hint = match pid {
            Some(pid) => format!(", or `kill` pid {pid} if it is yours and stale"),
            None => String::new(),
        };
        let why = format!(
            "port {port} is already taken: {holder}{how}; nothing was started. Use the game that is \
             there (`status`, `commands`){kill_hint}. Set `port` to another value to start a second \
             instance on a free port."
        );
        return refusal(json!({
            "launched": false,
            "already_running": true,
            "pid": pid,
            "port": port,
            "ready": before.ready,
            "frame": before.frame,
            "instance": before.instance,
            "detail": before.detail,
        }), why);
    }

    let log = match log_path(&exe_path) {
        Ok(path) => path,
        Err(e) => {
            return refusal(
                json!({ "launched": false, "port": port }),
                format!("could not open the launch log under {}: {e}; nothing was started", launch_log_dir().display()),
            )
        }
    };

    let pid = match spawn_detached(&exe_path, cwd_path.as_deref(), args, env, &log) {
        Ok(pid) => pid,
        Err(e) => {
            return refusal(json!({
                "launched": false,
                "exe": exe_path.display().to_string(),
                "port": port,
                "log": log.display().to_string(),
            }), format!("could not start {}: {e}; the log is {}", exe_path.display(), log.display()))
        }
    };
    state.remember(pid);
    info!("launched {} as pid {pid} (port {port}), log {}", exe_path.display(), log.display());

    // Watch until BRP answers, the process goes away, or the budget runs out. Each poll reads
    // the port and the process, so a game that dies at once is reported as dead rather than as
    // one that is still loading.
    let started = Instant::now();
    let deadline = started + Duration::from_millis(wait_ms);
    let mut answer = probe(state, port).await;
    let mut alive = process_present(pid).is_some();
    while !answer.ready.unwrap_or(false) && alive {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        // Never sleep past the budget: `wait_ms` is what the caller allowed, and `waited_ms` in
        // the reply says what it actually took, one probe's latency included.
        tokio::time::sleep(POLL.min(deadline - now)).await;
        answer = probe(state, port).await;
        alive = process_present(pid).is_some();
    }
    let waited_ms = started.elapsed().as_millis() as u64;
    let ready = answer.ready.unwrap_or(false);
    if !alive {
        // Its pid was this launch's, and it is gone: do not offer `kill` on a freed pid.
        state.forget(pid);
    }

    let mut body = json!({
        "launched": true,
        "pid": pid,
        "port": port,
        "server_port": server_port,
        "ready": ready,
        "frame": answer.frame,
        "instance": answer.instance,
        "alive": alive,
        "waited_ms": waited_ms,
        "exe": exe_path.display().to_string(),
        "cwd": cwd_path.as_ref().map(|dir| dir.display().to_string()),
        "args": args,
        "env": env,
        "log": log.display().to_string(),
    });
    let port_note = if port == server_port {
        String::new()
    } else {
        format!(
            " This server talks to port {server_port}, so set BEVY_BRP_PORT={port} for this server \
             if its tools are to reach this game."
        )
    };
    body["message"] = Value::from(match (alive, ready) {
        (true, true) => format!(
            "launched pid {pid} on port {port}; BRP is ready at frame {} after {waited_ms} ms.{port_note}",
            answer.frame.map_or_else(|| "?".to_string(), |frame| frame.to_string())
        ),
        (true, false) => format!(
            "launched pid {pid} on port {port}, and it is running, but BRP did not answer within \
             {waited_ms} ms ({}). The game may still be loading: call `status` again, and read the \
             log if it stays silent.{port_note}",
            answer.detail
        ),
        (false, _) => format!(
            "pid {pid} exited within {waited_ms} ms of starting; nothing answers port {port}. The \
             log says why: {}",
            log.display()
        ),
    });
    body
}

/// Stop a process. `force` allows a pid this server did not start; `quit_first` asks the game to
/// close cleanly before terminating it, and is on unless the caller turns it off.
pub async fn kill(state: &LaunchState, pid: u32, force: bool, quit_first: bool, port: u16) -> Value {
    if pid == std::process::id() {
        return refusal(
            json!({ "pid": pid, "killed": false }),
            format!("pid {pid} is this bevy-fairy server itself; refusing to kill it"),
        );
    }
    let ours = state.is_ours(pid);
    if !ours && !force {
        let started = state.ours_alive();
        let known = if started.is_empty() {
            "this server has started no game in this session".to_string()
        } else {
            format!("it started: {}", started.iter().map(u32::to_string).collect::<Vec<_>>().join(", "))
        };
        return refusal(json!({
            "pid": pid,
            "killed": false,
            "ours": false,
            "started_here": started,
        }), format!(
            "pid {pid} was not started by this bevy-fairy server ({known}); refusing to close another \
             session's instance. Pass `force: true` only when you know this pid is yours."
        ));
    }

    let Some(name) = process_present(pid) else {
        state.forget(pid);
        return json!({
            "pid": pid,
            "killed": false,
            "exited": true,
            "how": "already gone",
            "message": format!("pid {pid} was not running; nothing to close"),
        });
    };

    // Ask the game to close itself first: `bevy_fairy/quit` runs a clean shutdown, and a game
    // that saves on exit should not be terminated out from under its save. Whether the reply to
    // that request was read is not the test -- a game that quits at once may never send one --
    // so what decides `how` is that the process ended after being asked, and `quit_asked` says
    // whether the request itself was accepted.
    let mut how = "none";
    let mut quit_asked: Option<bool> = None;
    if quit_first && pid_listening_on(port) == Some(pid) {
        let asked = ask_to_quit(state, port).await;
        quit_asked = Some(asked);
        if wait_for_exit(pid, Duration::from_secs(3)).await {
            how = "quit";
        }
    }
    if how == "none" && wait_for_exit(pid, Duration::from_millis(200)).await {
        // It left on its own between the check above and here.
        how = "already gone";
    }
    if how == "none" {
        if !terminate(pid) {
            return refusal(json!({
                "pid": pid,
                "killed": false,
                "name": name,
                "how": "none",
            }), format!(
                "could not terminate pid {pid} ({name}): the system refused the request. It may be \
                 a process this user cannot end, or it may already be gone; `status` says whether a \
                 game still answers"
            ));
        }
        how = "terminated";
        let _ = wait_for_exit(pid, Duration::from_secs(2)).await;
    }

    let exited = process_present(pid).is_none();
    if exited {
        state.forget(pid);
        info!("closed pid {pid} ({name}) by {how}");
    } else {
        warn!("pid {pid} ({name}) did not exit after {how}");
    }
    json!({
        "pid": pid,
        "name": name,
        "killed": exited,
        "exited": exited,
        "how": how,
        "quit_asked": quit_asked,
        "port": port,
        "message": if exited {
            format!("pid {pid} ({name}) is closed ({how})")
        } else {
            format!("pid {pid} ({name}) was asked to close ({how}) and is still running")
        },
    })
}

/// A JSON body and the sentence an agent reads, at the top level where `handler_result` finds it.
fn refusal(body: Value, why: String) -> Value {
    let mut body = body;
    body["error"] = Value::from(why);
    body
}

/// What is on the other end of a BRP port right now.
#[derive(Debug, Default)]
struct PortAnswer {
    /// Something accepted the request: a game, a BRP server, or a listener that did not speak.
    occupied: bool,
    ready: Option<bool>,
    frame: Option<u64>,
    instance: Option<String>,
    /// Why this is the answer, in words.
    detail: String,
}

/// Ask the port for `bevy_fairy/status`, which is both the health check and the readiness report.
/// A refused connection is a free port; every other failure is something being there.
async fn probe(state: &LaunchState, port: u16) -> PortAnswer {
    let Some(client) = state.http() else {
        return PortAnswer {
            occupied: false,
            detail: "the probe's HTTP client could not be built".to_string(),
            ..PortAnswer::default()
        };
    };
    let url = format!("http://127.0.0.1:{port}");
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "bevy_fairy/status" });
    match client.post(&url).json(&call).send().await {
        Ok(response) => {
            let http = response.status();
            let text = response.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if let Some(result) = parsed.get("result") {
                PortAnswer {
                    occupied: true,
                    ready: result.get("ready").and_then(Value::as_bool),
                    frame: result.get("frame").and_then(Value::as_u64),
                    instance: result.get("instance").and_then(Value::as_str).map(str::to_owned),
                    detail: "a game answered bevy_fairy/status".to_string(),
                }
            } else if let Some(error) = parsed.get("error") {
                PortAnswer {
                    occupied: true,
                    detail: format!(
                        "a BRP server answered, but not bevy_fairy/status: {} — the game may run \
                         without this crate's plugin, so it has no frame or ready flag",
                        error.get("message").and_then(Value::as_str).unwrap_or("no message")
                    ),
                    ..PortAnswer::default()
                }
            } else {
                PortAnswer {
                    occupied: true,
                    detail: format!(
                        "port {port} answered HTTP {http} with something that is not a JSON-RPC \
                         reply: {}",
                        text.chars().take(120).collect::<String>()
                    ),
                    ..PortAnswer::default()
                }
            }
        }
        // Only a refused connection means nothing is listening. A timeout is a port something
        // holds and does not answer, which is not a free port to start a second game on.
        Err(e) if e.is_connect() => PortAnswer {
            occupied: false,
            detail: format!("nothing answers port {port}: {e}"),
            ..PortAnswer::default()
        },
        Err(e) => PortAnswer {
            occupied: true,
            detail: format!("port {port} took the connection but did not answer: {e}"),
            ..PortAnswer::default()
        },
    }
}

/// The process listening on a TCP port, as Windows reports it.
///
/// Read from `netstat -ano` rather than from a socket library: it needs no dependency, it works
/// for a listener on any local address, and it names the pid the caller needs when the port is
/// already taken.
fn pid_listening_on(port: u16) -> Option<u32> {
    let output = Command::new("netstat").args(["-ano", "-p", "TCP"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let wanted = port.to_string();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || !fields[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        if fields[1].rsplit(':').next() == Some(wanted.as_str()) {
            if let Ok(pid) = fields[4].parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

/// The running process's name, or `None` when the pid is not a live process.
///
/// One process is refreshed, not the whole table: this runs on every poll of a launch and every
/// step of a kill, and a full `refresh_processes` on Windows costs more than the poll interval.
fn process_present(pid: u32) -> Option<String> {
    let mut system = System::new();
    let pid = Pid::from_u32(pid);
    if !system.refresh_process(pid) {
        return None;
    }
    system.process(pid).map(|process| process.name().to_string())
}

/// Terminate a process this user can open. `false` means the system refused the request.
fn terminate(pid: u32) -> bool {
    let mut system = System::new();
    let pid = Pid::from_u32(pid);
    if !system.refresh_process(pid) {
        return false;
    }
    system.process(pid).is_some_and(|process| process.kill())
}

/// Ask the game at `port` to close cleanly.
async fn ask_to_quit(state: &LaunchState, port: u16) -> bool {
    let Some(client) = state.http() else {
        return false;
    };
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "bevy_fairy/quit" });
    client
        .post(format!("http://127.0.0.1:{port}"))
        .json(&call)
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

/// Wait, in steps, for a process to stop existing.
async fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if process_present(pid).is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Where a launched game's stdio goes: this tool's own directory, never the game's checkout.
fn launch_log_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|dir| dir.join("bevy-fairy-genesia").join("launch-logs"))
        .unwrap_or_else(|| std::env::temp_dir().join("bevy-fairy-genesia").join("launch-logs"))
}

/// `launch-<unix_ms>-<exe stem>.log`, created fresh for this launch.
fn log_path(exe: &Path) -> std::io::Result<PathBuf> {
    let dir = launch_log_dir();
    std::fs::create_dir_all(&dir)?;
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let stem = exe.file_stem().map(|stem| stem.to_string_lossy().to_string()).unwrap_or_else(|| "game".to_string());
    Ok(dir.join(format!("launch-{unix_ms}-{stem}.log")))
}

#[cfg(windows)]
fn spawn_detached(
    exe: &Path,
    cwd: Option<&Path>,
    args: &[String],
    env: &BTreeMap<String, String>,
    log: &Path,
) -> std::io::Result<u32> {
    use std::os::windows::process::CommandExt;

    // A console of its own would flash a black window on the desktop and vanish with this
    // server; `CREATE_NO_WINDOW` gives the child no console at all. Its output goes to `log`
    // instead, which is also what a crash report is read from afterwards.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let child = command.spawn()?;
    let pid = child.id();
    // Dropping the handle leaves the process running: on Windows a child is not killed by its
    // parent going away, which is the point of launching it from a server that may outlive the
    // call by minutes.
    drop(child);
    Ok(pid)
}

#[cfg(not(windows))]
fn spawn_detached(
    exe: &Path,
    cwd: Option<&Path>,
    args: &[String],
    env: &BTreeMap<String, String>,
    log: &Path,
) -> std::io::Result<u32> {
    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let child = command.spawn()?;
    let pid = child.id();
    drop(child);
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pid_this_server_started_is_its_own_and_a_forgotten_one_is_not() {
        let state = LaunchState::new();
        assert!(!state.is_ours(4321));
        state.remember(4321);
        assert!(state.is_ours(4321));
        state.forget(4321);
        assert!(!state.is_ours(4321));
    }

    /// The refusal is the answer that matters: a body that says nothing was started, and the
    /// sentence where `handler_result` looks for it.
    #[test]
    fn a_refusal_carries_its_sentence_at_the_top_level() {
        let body = refusal(json!({ "launched": false }), "no".to_string());
        assert_eq!(body.get("error").and_then(Value::as_str), Some("no"));
        assert_eq!(body.get("launched").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn a_log_path_is_named_after_the_binary_and_lives_outside_the_checkout() {
        let path = log_path(Path::new("C:/work/genesia/target/debug/genesia.exe")).expect("a log path");
        assert!(path.to_string_lossy().contains("genesia"));
        assert!(path.to_string_lossy().ends_with(".log"));
        assert!(path.starts_with(launch_log_dir()));
    }
}
