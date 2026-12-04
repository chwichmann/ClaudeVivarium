//! Sessions of other computers, read over SSH: for every host one background thread runs
//! `ssh <host> claude-vivarium-rs sessions --stream` and keeps the latest line. The other computer
//! does all the reading (including whether a session's process still runs); this side only shows.
//! A lost connection is retried with a growing pause; after `STALE` seconds without data the host is
//! shown as one red "no connection" creature instead of its old sessions.
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vivarium_core::sessions::{self, Session, State};
use vivarium_core::sysmon::{self, SysData};

use crate::platform::log;

/// seconds without a line before the sessions of a host count as lost (the other side sends at
/// least every `KEEPALIVE` seconds)
const STALE: f64 = 20.0;
pub const KEEPALIVE: f64 = 5.0;
/// What runs on the other computer unless the settings or a forced command say otherwise: what the
/// share service keeps (sessions of another user) if there is such a folder, else the login's own.
const DEFAULT_COMMAND: &str = concat!(
    "PATH=\"$HOME/.local/bin:/usr/local/bin:$PATH\"; ",
    "if [ -r /run/claude-vivarium ] && [ -x /run/claude-vivarium ]; ",
    "then exec claude-vivarium-rs sessions --follow /run/claude-vivarium; ",
    "else exec claude-vivarium-rs sessions --stream; fi"
);

#[derive(Default)]
struct HostState {
    sessions: Vec<Session>,
    last: Option<Instant>,
    error: String,
    /// CPU / memory history of that computer (kept across reconnects)
    sys: SysData,
    sys_last: Option<Instant>,
}

struct Host {
    target: String,
    label: String,
    state: Arc<Mutex<HostState>>,
    child: Arc<Mutex<Option<Child>>>,
}

pub struct Remote {
    hosts: Vec<Host>,
    stop: Arc<AtomicBool>,
    started: Instant,
}

/// "user@server" -> "server"
fn label_of(target: &str) -> String {
    target.rsplit('@').next().unwrap_or(target).to_string()
}

fn ssh_command(target: &str, command: &str, identity: &str) -> Command {
    let mut c = Command::new("ssh");
    if !identity.is_empty() {
        let key = match identity.strip_prefix("~/").or_else(|| identity.strip_prefix("~\\")) {
            Some(rest) => sessions::home_dir().join(rest),
            None => identity.into(),
        };
        // no agent: it would offer its keys first - e.g. the normal, unrestricted key of the same login,
        // whose session would then run the default command instead of the key's forced one
        c.arg("-i").arg(key).args(["-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none"]);
    }
    c.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=10"])
        .args(["-o", "ServerAliveCountMax=3", "--", target, command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console popping up over the screensaver
    }
    c
}

/// One connection: run ssh, store every line, return when it ends (with the reason).
fn connect_once(host: &Host, command: &str, identity: &str, stop: &AtomicBool) -> String {
    let mut child = match ssh_command(&host.target, command, identity).spawn() {
        Ok(c) => c,
        Err(e) => return format!("cannot start ssh: {e}"),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    *host.child.lock().unwrap() = Some(child);
    // ssh's own messages ("Permission denied", "Could not resolve hostname", ...): keep the last one
    let err_text = Arc::new(Mutex::new(String::new()));
    let err_thread = stderr.map(|mut e| {
        let err_text = err_text.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = e.read_to_string(&mut s);
            if let Some(l) = s.lines().map(str::trim).filter(|l| !l.is_empty()).last() {
                *err_text.lock().unwrap() = l.chars().take(160).collect();
            }
        })
    });
    let mut got = false;
    if let Some(out) = stdout {
        for line in BufReader::new(out).lines() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let Ok(line) = line else { break };
            // also on error lines: the computer answers even when its sessions cannot be read
            if let Some(d) = sysmon::parse_stream(&line) {
                let mut st = host.state.lock().unwrap();
                sysmon::merge(&mut st.sys, &d);
                st.sys_last = Some(Instant::now());
            }
            if let Some(why) = sessions::stream_error(&line) {
                let mut st = host.state.lock().unwrap();
                if st.error != why {
                    log(&format!("remote {}: {why}", host.target));
                }
                st.error = why;
                st.last = None;
                continue;
            }
            if let Some(list) = sessions::parse_stream(&line, &host.label) {
                if !got {
                    log(&format!("remote {}: connected, {} session(s)", host.target, list.len()));
                    got = true;
                }
                let mut st = host.state.lock().unwrap();
                st.sessions = list;
                st.last = Some(Instant::now());
                st.error.clear();
            }
        }
    }
    let status = host.child.lock().unwrap().take().map(|mut c| {
        let _ = c.kill();
        c.wait()
    });
    if let Some(t) = err_thread {
        let _ = t.join();
    }
    let err = err_text.lock().unwrap().clone();
    match (err.is_empty(), status) {
        (false, _) => err,
        (true, Some(Ok(s))) if !s.success() => format!("ssh ended with {s}"),
        _ if got => "connection ended".into(),
        _ => "no data (is claude-vivarium-rs installed there?)".into(),
    }
}

impl Remote {
    /// Start one reader per host. `command` empty = the default command, `identity` empty = ssh's
    /// own choice of key.
    pub fn start(targets: &[String], command: &str, identity: &str) -> Option<Remote> {
        if targets.is_empty() {
            return None;
        }
        let command = if command.trim().is_empty() { DEFAULT_COMMAND.to_string() } else { command.to_string() };
        let stop = Arc::new(AtomicBool::new(false));
        let mut hosts = Vec::new();
        for t in targets {
            let host = Host {
                target: t.clone(),
                label: label_of(t),
                state: Arc::new(Mutex::new(HostState::default())),
                child: Arc::new(Mutex::new(None)),
            };
            let h = Host { target: host.target.clone(), label: host.label.clone(), state: host.state.clone(), child: host.child.clone() };
            let (stop2, command, identity) = (stop.clone(), command.clone(), identity.to_string());
            std::thread::spawn(move || {
                let mut pause = 5u64;
                while !stop2.load(Ordering::Relaxed) {
                    let began = Instant::now();
                    let why = connect_once(&h, &command, &identity, &stop2);
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    if began.elapsed() > Duration::from_secs(60) {
                        pause = 5; // it ran for a while: retry soon
                    }
                    log(&format!("remote {}: {why} - next try in {pause} s", h.target));
                    h.state.lock().unwrap().error = why;
                    for _ in 0..pause * 10 {
                        if stop2.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    pause = (pause * 2).min(60);
                }
            });
            hosts.push(host);
        }
        log(&format!("remote sessions from: {}", targets.join(", ")));
        Some(Remote { hosts, stop, started: Instant::now() })
    }

    /// true once every host has sent data or failed at least once (for `sessions --remote`)
    pub fn settled(&self) -> bool {
        self.hosts.iter().all(|h| {
            let st = h.state.lock().unwrap();
            st.last.is_some() || !st.error.is_empty()
        })
    }

    /// CPU / memory of every host that sent some within the last `STALE` seconds, in the order of
    /// the settings (a host whose program is too old to send them is left out).
    pub fn systems(&self) -> Vec<Rc<SysData>> {
        self.hosts
            .iter()
            .filter_map(|h| {
                let st = h.state.lock().unwrap();
                let fresh = st.sys_last.is_some_and(|t| t.elapsed().as_secs_f64() < STALE);
                (fresh && !st.sys.cpu.is_empty()).then(|| Rc::new(SysData { host: h.label.clone(), ..st.sys.clone() }))
            })
            .collect()
    }

    /// The sessions of all hosts; a host without fresh data shows as one "no connection" creature
    /// (only after `STALE` seconds, so a normal start-up does not flash it).
    pub fn sessions(&self) -> Vec<Rc<Session>> {
        let mut out = Vec::new();
        for h in &self.hosts {
            let st = h.state.lock().unwrap();
            let fresh = st.last.is_some_and(|t| t.elapsed().as_secs_f64() < STALE);
            if fresh {
                out.extend(st.sessions.iter().cloned().map(Rc::new));
            } else if st.last.is_some() || !st.error.is_empty() || self.started.elapsed().as_secs_f64() >= STALE {
                let lost_for = st.last.map(|t| t.elapsed()).unwrap_or_else(|| self.started.elapsed());
                let why = if st.error.is_empty() { "no answer".to_string() } else { st.error.clone() };
                out.push(Rc::new(Session {
                    id: format!("remote:{}", h.target),
                    name: h.label.clone(),
                    cwd: h.target.clone(),
                    status: "no connection".into(),
                    state: State::Blocked,
                    last_text: format!("No connection to {}: {why}", h.target),
                    since: vivarium_core::util::now() - lost_for.as_secs_f64(),
                    ..Session::default()
                }));
            }
        }
        out
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in &self.hosts {
            if let Some(c) = h.child.lock().unwrap().as_mut() {
                let _ = c.kill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label_of("netdocs-agent@sunserver"), "sunserver");
        assert_eq!(label_of("sunserver"), "sunserver");
    }
}
