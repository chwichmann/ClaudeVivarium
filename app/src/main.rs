//! Claude Vivarium - a screensaver that shows the live state of your local Claude Code sessions.
//!
//!   run [--windowed] [--demo] [--themes x] ...   the screensaver (full screen, locks on input)
//!   daemon [--idle N] [--now]                    idle watcher: starts the screensaver, records CPU/memory
//!   selftest [--out DIR]                         checks + PNGs of every theme
//!   sessions [--demo] [--watch] [--remote]       print the session state as JSON
//!   sessions --stream [--claude-dir DIR]         one JSON line per change, for another computer (SSH)
//!   share --out FILE / sessions --follow FILE    the same through a file (sessions of another user)
//!   render ...                                   render themes to PNG files without a window
//!   bench --theme x --seconds 30                 measure CPU use and frame times in a real window
//! Windows also understands the screen saver switches /s, /p <hwnd>, /c and --install, --uninstall,
//! --record, --now.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod args;
mod cpu;
mod gpu;
mod platform;
mod remote;
mod render;
mod run;
mod signals;

use std::path::PathBuf;

use args::Args;
use run::{Mode, Options};
use vivarium_core::config::{self, Config};

const USAGE: &str = "\
Claude Vivarium (Rust version)

  claude-vivarium-rs run                      full screen, locks the screen on any key or click
  claude-vivarium-rs run --windowed --demo    preview in a window with made-up sessions
                                              (N / Right / Space = next theme, Down = choose a theme,
                                              Esc = close)
      --themes all|name|a,b|all,-x   --theme-minutes N   --hide-text   --max-minutes N
      --mouse-move hint|wake         --no-system-monitor --no-lock (close without locking)
      --renderer gpu|cpu             default: GPU, or CPU when there is no real graphics card
  claude-vivarium-rs daemon [--idle SECONDS] [--now]   idle watcher (Linux, macOS)
  claude-vivarium-rs selftest [--out DIR]     check fonts, sessions, graphics; write PNGs of all themes
  claude-vivarium-rs sessions [--demo] [--watch] [--remote]   --remote: with the [remote] hosts
  claude-vivarium-rs sessions --stream [--claude-dir DIR]     for another computer's screensaver (SSH)
  claude-vivarium-rs share --out FILE [--claude-dir DIR]      keep the state in FILE (service as another user)
  claude-vivarium-rs sessions --follow FILE|DIR               like --stream, from the file(s) of share
  claude-vivarium-rs render --demo --sysmon --themes all --times 6,24 --size 1920x1200 --out preview
  claude-vivarium-rs bench --theme meerkats --seconds 30 [--fps 25] [--size 1680x1050] [--fullscreen]
";

fn options(args: &Args, cfg: &Config, mode: Mode) -> Result<Options, String> {
    let mouse_wakes = match args.value("--mouse-move") {
        Some("wake") => true,
        Some("hint") => false,
        Some(v) => return Err(format!("--mouse-move: hint or wake, not '{v}'")),
        None => cfg.mouse_wakes,
    };
    let test = std::env::var("VIVARIUM_TEST").ok(); // "<seconds>;<folder>": save each window as PNG, then exit
    let shot = test.as_deref().and_then(|t| {
        let (secs, dir) = t.split_once(';')?;
        Some((secs.trim().parse().ok()?, PathBuf::from(dir)))
    });
    Ok(Options {
        mode,
        demo: args.flag("--demo"),
        no_lock: args.flag("--no-lock"),
        themes: args.value("--themes").map(str::to_string).unwrap_or_else(|| cfg.themes.clone()),
        theme_minutes: args.num("--theme-minutes", cfg.theme_minutes)?,
        max_minutes: args.num("--max-minutes", cfg.max_minutes)?,
        mouse_wakes,
        hide_text: args.flag("--hide-text") || cfg.hide_text,
        system_monitor: cfg.system_monitor && !args.flag("--no-system-monitor"),
        other_monitors_theme: cfg.other_monitors_theme,
        monitors: cfg.monitors,
        adaptive_fps: cfg.adaptive_fps,
        fps: args.num("--fps", vivarium_core::governor::FPS as f64)?.clamp(1.0, 240.0) as u32,
        window_size: args.size("--size", (1280, 800))?,
        window_physical: false,
        renderer: args.value("--renderer").map(str::to_string),
        bench: None,
        shot,
        seed: None,
        open_picker: args.flag("--picker"),
        remote_hosts: if args.flag("--no-remote") { Vec::new() } else { cfg.remote_hosts.clone() },
        remote_command: cfg.remote_command.clone(),
        remote_identity: cfg.remote_identity.clone(),
        remote_monitor_seconds: cfg.remote_monitor_seconds,
    })
}

fn sessions_cmd(args: &Args, cfg: &Config) -> Result<(), String> {
    use vivarium_core::sessions;
    if let Some(dir) = args.value("--claude-dir") {
        sessions::set_claude_dir(PathBuf::from(dir));
    }
    let mut reader = sessions::Reader::new();
    let start = std::time::Instant::now();
    if args.flag("--stream") {
        return stream(&mut reader, args.flag("--demo"));
    }
    if let Some(file) = args.value("--follow") {
        return follow(std::path::Path::new(file));
    }
    let remote = if args.flag("--remote") && !args.flag("--demo") {
        let r = remote::Remote::start(&cfg.remote_hosts, &cfg.remote_command, &cfg.remote_identity);
        if r.is_none() {
            return Err(format!("--remote: no hosts in the [remote] section of {}", config::path().display()));
        }
        r
    } else {
        None
    };
    if let Some(r) = &remote {
        while !r.settled() && start.elapsed().as_secs() < 15 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    loop {
        let mut data =
            if args.flag("--demo") { sessions::demo_sessions(start.elapsed().as_secs_f64()) } else { reader.read() };
        if let Some(r) = &remote {
            data.extend(r.sessions());
        }
        println!("{}", sessions::to_json(&data));
        if !args.flag("--watch") {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        print!("[2J[H");
    }
}

/// `sessions --stream`: a line whenever something changed, at least every few seconds (so the other
/// side notices a dead connection); ends when the other side goes away.
fn stream(reader: &mut vivarium_core::sessions::Reader, demo: bool) -> Result<(), String> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let mut sys = vivarium_core::sysmon::Feed::start(); // CPU / memory of this computer for the other side
    publish(reader, demo, |line| writeln!(out, "{}", sys.attach(line)).and_then(|_| out.flush()).is_ok())
}

/// Read the sessions every second and hand a `stream_line` to `send` whenever something changed, at
/// least every `KEEPALIVE` seconds. Ends when `send` returns false.
fn publish(reader: &mut vivarium_core::sessions::Reader, demo: bool, mut send: impl FnMut(&str) -> bool) -> Result<(), String> {
    use vivarium_core::sessions;
    let start = std::time::Instant::now();
    let mut last: Option<(Vec<std::rc::Rc<sessions::Session>>, std::time::Instant)> = None;
    loop {
        let data = if demo { sessions::demo_sessions(start.elapsed().as_secs_f64()) } else { reader.read() };
        let due = match &last {
            Some((prev, at)) => *prev != data || at.elapsed().as_secs_f64() >= remote::KEEPALIVE,
            None => true,
        };
        if due {
            if !send(&sessions::stream_line(&data)) {
                return Ok(());
            }
            last = Some((data, std::time::Instant::now()));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// `share --out FILE`: keep the session state in FILE (one `stream_line`, replaced atomically), for
/// `sessions --follow FILE` of another user. Runs as the systemd service claude-vivarium-share@USER,
/// so the user whose sessions these are never has to log in.
fn share_cmd(args: &Args) -> Result<(), String> {
    use vivarium_core::sessions;
    if let Some(dir) = args.value("--claude-dir") {
        sessions::set_claude_dir(PathBuf::from(dir));
    }
    let out = PathBuf::from(args.value("--out").ok_or("share: --out FILE is missing")?);
    let tmp = out.with_extension("tmp");
    let mut reader = sessions::Reader::new();
    let mut failed = false;
    publish(&mut reader, args.flag("--demo"), |line| {
        let ok = std::fs::write(&tmp, format!("{line}\n")).and_then(|_| std::fs::rename(&tmp, &out));
        match ok {
            Ok(()) => failed = false,
            Err(e) if !failed => {
                platform::log(&format!("share: cannot write {}: {e}", out.display()));
                failed = true;
            }
            Err(_) => {}
        }
        true
    })
}

/// `sessions --follow FILE|DIR`: send what `share` keeps in FILE (or in DIR/<user>/sessions.json for
/// every user), like `--stream`, or an error line when the share service has stopped.
fn follow(path: &std::path::Path) -> Result<(), String> {
    use std::io::Write;
    use vivarium_core::sessions;
    let mut out = std::io::stdout().lock();
    // CPU / memory are the same for every user: sampled here, not by the share service
    let mut sys = vivarium_core::sysmon::Feed::start();
    let mut last: Option<(String, std::time::Instant)> = None;
    loop {
        let line = sessions::read_shared(path, 3.0 * remote::KEEPALIVE);
        // the content without the time stamp decides whether it is new
        let key = line.split_once(",\"sessions\"").map(|(_, rest)| rest.to_string()).unwrap_or_else(|| line.clone());
        let due = match &last {
            Some((prev, at)) => *prev != key || at.elapsed().as_secs_f64() >= remote::KEEPALIVE,
            None => true,
        };
        if due {
            if writeln!(out, "{}", sys.attach(&line)).and_then(|_| out.flush()).is_err() {
                return Ok(());
            }
            last = Some((key, std::time::Instant::now()));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn selftest(args: &Args) -> Result<(), String> {
    let out = match args.value("--out") {
        Some(o) => PathBuf::from(o),
        None => vivarium_core::sessions::home_dir().join("Desktop").join("vivarium-selftest"),
    };
    println!("Claude Vivarium {} (Rust), {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    let (sans, mono) = vivarium_core::text::resolved_fonts();
    println!("fonts: {sans}; {mono}");
    println!("settings: {}", config::path().display());
    let ss = vivarium_core::sessions::Reader::new().read();
    println!("sessions: {}", ss.len());
    for s in &ss {
        println!("  {}: {} -> {}, {}, tool calls {}", s.name, s.status, s.state.as_str(), s.cwd, s.tool_events.len());
    }
    let mut smp = vivarium_core::sysmon::Sampler::new();
    smp.sample();
    std::thread::sleep(std::time::Duration::from_secs(1));
    smp.sample();
    let d = smp.data();
    let gib = 1024f64.powi(3);
    match (d.cpu.last(), d.mem.last()) {
        (Some(c), Some(m)) => println!("cpu {c:.1} %, memory {:.1} / {:.1} GB", m / gib, d.mem_total / gib),
        _ => println!("cpu/memory: could NOT be read"),
    }
    for line in platform::os::selftest_lines() {
        println!("{line}");
    }
    for a in gpu::adapters() {
        println!("graphics adapter: {a}");
    }
    let (kind, why) = gpu::choose(args.value("--renderer"));
    println!("drawing with: {why}");
    let mut off = gpu::Offscreen::new(kind);
    off.frame(64, 64, |_| {});
    match off.pixels(64, 64) {
        Ok(_) => println!("test picture: ok"),
        Err(e) => println!("test picture: FAILED - {e}"),
    }
    drop(off);
    let renderer = if kind == gpu::Kind::Cpu { "cpu" } else { "gpu" };
    let list = vec![
        "render".to_string(),
        "--demo".into(),
        "--sysmon".into(),
        "--themes".into(),
        "all".into(),
        "--times".into(),
        "8".into(),
        "--size".into(),
        "1600x1000".into(),
        "--out".into(),
        out.to_string_lossy().to_string(),
        "--renderer".into(),
        renderer.into(),
    ];
    render::render(&Args::new(list))?;
    println!("PNGs written to {}", out.display());
    Ok(())
}

fn bench(args: &Args, cfg: &Config) -> Result<(), String> {
    let full = args.flag("--fullscreen");
    let mut o = options(args, cfg, if full { Mode::Full } else { Mode::Windowed })?;
    o.demo = true;
    o.no_lock = true;
    o.themes = args.value("--theme").or(args.value("--themes")).unwrap_or("meerkats").to_string();
    o.theme_minutes = 0.0;
    o.max_minutes = 0.0;
    o.adaptive_fps = args.flag("--adaptive");
    o.system_monitor = true;
    o.window_size = args.size("--size", (1680, 1050))?;
    o.window_physical = true;
    o.bench = Some(args.num("--seconds", 30.0)?);
    o.seed = Some(1);
    o.shot = None;
    run::run(o)
}

fn dispatch(list: Vec<String>) -> Result<(), String> {
    let first = list.first().map(|s| s.to_lowercase()).unwrap_or_default();
    let args = Args::new(list.clone());
    let cfg = config::load();
    // Windows calls a screen saver with /s, /p <hwnd> or /c[:hwnd] (also seen with a dash)
    let switch = first.strip_prefix('/').or_else(|| first.strip_prefix('-').filter(|r| !r.starts_with('-')));
    if let Some(sw) = switch {
        return match sw.chars().next() {
            Some('s') => run::run(options(&args, &cfg, Mode::Full)?),
            Some('p') => {
                let hwnd = sw.split_once(':').map(|(_, h)| h.to_string()).or_else(|| list.get(1).cloned()).unwrap_or_default();
                let hwnd: isize = hwnd.trim().parse().map_err(|_| format!("/p: '{hwnd}' is not a window handle"))?;
                let mut o = options(&args, &cfg, Mode::Preview(hwnd))?;
                o.fps = 15;
                o.system_monitor = false;
                run::run(o)
            }
            _ => {
                // /c:<hwnd> or /c <hwnd>: the Windows dialog that asks for the settings
                let owner = sw.split_once(':').map(|(_, h)| h.to_string()).or_else(|| list.get(1).cloned());
                platform::os::settings(owner.and_then(|h| h.trim().parse().ok()))
            }
        };
    }
    match first.trim_start_matches("--") {
        "run" => {
            let mode = if args.flag("--windowed") { Mode::Windowed } else { Mode::Full };
            run::run(options(&args, &cfg, mode)?)
        }
        "windowed" => run::run(options(&args, &cfg, Mode::Windowed)?),
        "daemon" => platform::os::daemon(&args),
        "selftest" => selftest(&args),
        "sessions" => sessions_cmd(&args, &cfg),
        "share" => share_cmd(&args),
        "render" => render::render(&args),
        "bench" => bench(&args, &cfg),
        "record" | "now" | "install" | "uninstall" | "hotkey-test" => platform::os::extra(first.trim_start_matches("--"), &cfg),
        "" if cfg!(windows) => platform::os::settings(None), // double click on the .scr: settings
        "settings" => platform::os::settings(None),
        "help" | "h" | "" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command '{other}'\n\n{USAGE}")),
    }
}

/// When the program started (for the start-up timing in the log).
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() {
    STARTED.get_or_init(std::time::Instant::now);
    #[cfg(windows)]
    platform::windows::attach_console();
    if let Err(e) = dispatch(std::env::args().skip(1).collect()) {
        platform::log(&format!("error: {e}"));
        #[cfg(windows)]
        platform::windows::say(&e);
        #[cfg(not(windows))]
        eprintln!("claude-vivarium: {e}");
        std::process::exit(1);
    }
}
