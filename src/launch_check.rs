//! Does the app open a window and stay up? Launch exactly what `o` would run,
//! inside a headless labwc, sandboxed, and record a verdict with a screenshot.
//!
//! Stage: `WLR_BACKENDS=headless labwc` with an empty config dir (John's autostart
//! never runs) on a short private XDG_RUNTIME_DIR (Wayland sockets cap at 108 bytes).
//! Sandbox per launch: bwrap with the real filesystem read-only, a throwaway HOME,
//! tmpfs over /tmp and the real session's runtime dir (no route to John's desktop or
//! session bus), network off, own pid namespace, and a private `dbus-run-session`.
//! Single-instance apps therefore cannot hand off to a running copy and fake a pass.
//!
//! Ladder: spawned → window mapped (lswt sees a new toplevel) → still alive after
//! settling → screenshot (grim). Failures keep a classified stderr tail. When the
//! nix-ld launch does not render, the same launch is retried through an FHS env
//! (`steam-run`, from the repo flake's steam-run-free) to say which context works;
//! that is evidence for John, never an automatic launch change.
use crate::ledger::{Ledger, expand_path};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use toml_edit::{ArrayOfTables, Item, Table, value};

const WINDOW_TIMEOUT: Duration = Duration::from_secs(12);
const SETTLE: Duration = Duration::from_secs(3);
const TOOLS: [&str; 5] = ["labwc", "lswt", "grim", "bwrap", "dbus-run-session"];

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| candidate.is_file())
}

pub(crate) fn network_allowed() -> bool {
    std::env::var("APPTRACK_LAUNCH_NET").is_ok_and(|v| v == "1")
}

pub(crate) fn missing_tools() -> Vec<&'static str> {
    TOOLS.iter().copied().filter(|t| on_path(t).is_none()).collect()
}

/// A headless labwc owned by this process; dropped means stopped and swept.
struct Stage {
    runtime: tempfile::TempDir,
    _config: tempfile::TempDir,
    labwc: Child,
}

impl Stage {
    fn start() -> Result<Self> {
        // Short path: the Wayland socket must fit sun_path.
        let runtime = tempfile::Builder::new().prefix("at-").tempdir_in("/tmp")?;
        fs::set_permissions(runtime.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let config = tempfile::Builder::new().prefix("at-cfg-").tempdir_in("/tmp")?;
        let display_file = runtime.path().join("x-display");
        let log = fs::File::create(runtime.path().join("labwc.log"))?;
        let labwc = Command::new("labwc")
            .arg("-C")
            .arg(config.path())
            .arg("-s")
            .arg(format!("sh -c 'printf %s \"$DISPLAY\" > {}'", display_file.display()))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", config.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("Cannot start headless labwc")?;
        let mut stage = Self { runtime, _config: config, labwc };
        let started = Instant::now();
        while !stage.runtime.path().join("wayland-0").exists() {
            if let Some(status) = stage.labwc.try_wait()? {
                bail!("Headless labwc exited ({status}): {}", tail(&stage.runtime.path().join("labwc.log"), 5));
            }
            ensure!(started.elapsed() < Duration::from_secs(10), "Headless labwc did not open a Wayland socket in 10s");
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(stage)
    }

    fn env<'a>(&'a self, command: &'a mut Command) -> &'a mut Command {
        command.env("XDG_RUNTIME_DIR", self.runtime.path()).env("WAYLAND_DISPLAY", "wayland-0")
    }

    /// Xwayland's DISPLAY, when labwc started it.
    fn x_display(&self) -> Option<String> {
        fs::read_to_string(self.runtime.path().join("x-display")).ok().filter(|d| !d.is_empty())
    }

    fn windows(&self) -> Vec<(String, String)> {
        let Ok(output) = self.env(&mut Command::new("lswt")).arg("-j").stderr(Stdio::null()).output() else {
            return vec![];
        };
        parse_lswt(&String::from_utf8_lossy(&output.stdout))
    }

    fn screenshot(&self, target: &Path) -> Result<()> {
        let status = self.env(&mut Command::new("grim")).arg(target).stderr(Stdio::null()).status()?;
        ensure!(status.success(), "grim failed: {status}");
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.labwc.kill();
        let _ = self.labwc.wait();
    }
}

/// `(app_id, title)` for each toplevel in `lswt -j` output.
pub(crate) fn parse_lswt(json: &str) -> Vec<(String, String)> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json) else { return vec![] };
    let list = parsed.get("toplevels").and_then(|v| v.as_array()).cloned().or_else(|| parsed.as_array().cloned()).unwrap_or_default();
    list.iter()
        .map(|t| {
            let field = |keys: &[&str]| keys.iter().find_map(|k| t.get(*k).and_then(|v| v.as_str())).unwrap_or("").to_string();
            (field(&["app-id", "app_id"]), field(&["title"]))
        })
        .collect()
}

fn tail(path: &Path, lines: usize) -> String {
    let mut text = String::new();
    if let Ok(file) = fs::File::open(path) {
        let _ = file.take(256 * 1024).read_to_string(&mut text);
    }
    // The private session bus and its portals are chatty; their lines are never the cause.
    let all: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| !l.starts_with("dbus-daemon[") && !l.contains("xdg-desktop-portal") && !l.contains("atk-bridge") && !l.contains("AT-SPI"))
        .collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Name the failure from its stderr, most specific first.
pub(crate) fn classify(stderr: &str, signal: bool) -> String {
    let lower = stderr.to_ascii_lowercase();
    if let Some(at) = stderr.find("error while loading shared libraries: ") {
        let rest = &stderr[at + 38..];
        return format!("missing library {}", rest.split(':').next().unwrap_or(rest).trim());
    }
    // dlopen failures (tray indicators, plugins) name the soname before this phrase.
    if let Some(line) = stderr.lines().find(|l| l.contains(": cannot open shared object file")) {
        let soname = line.split(": cannot open shared object file").next().unwrap_or(line).rsplit([' ', ':']).next().unwrap_or("").trim();
        if !soname.is_empty() {
            return format!("missing library {soname} (loaded at runtime)");
        }
    }
    if stderr.contains("FUSERMOUNT_PROG") {
        return "AppImage launched directly; needs appimage-run".into();
    }
    // Ledger mistakes, not app failures: a terminal app marked GUI, or a CLI as the target.
    if lower.contains("requires a tty") || lower.contains("not a tty") || lower.contains("not a terminal") {
        return "needs a terminal: launch is marked GUI but this is a terminal app".into();
    }
    if (lower.contains("usage:") || lower.contains("\ncommands:")) && (lower.contains("--help") || lower.contains("options:")) {
        return "printed usage: launch points at a CLI, not the GUI".into();
    }
    // Most specific first: the first matching needle wins.
    for (needle, label) in [
        ("err_internet_disconnected", "network needed at startup (sandbox has none; retry with APPTRACK_LAUNCH_NET=1)"),
        ("no gsettings schemas", "GSettings schemas missing (app needs its share/ tree or XDG_DATA_DIRS)"),
        ("settings schema", "GSettings schema missing (app needs its share/ tree)"),
        ("the application to execute does not exist", ".NET apphost without its .dll (app needs its whole folder)"),
        ("createsurfaceerror", "wgpu found no graphics backend (Vulkan/GL surface)"),
        ("could not load the qt platform plugin", "Qt platform plugin failed"),
        ("cannot open display", "no usable display (X11-only?)"),
        ("failed to create display", "no usable display"),
        ("egl", "EGL/GL initialisation"),
        ("glx", "GLX initialisation"),
        ("vulkan", "Vulkan initialisation"),
        ("no such file or directory", "missing file at startup"),
        ("permission denied", "permission denied (sandbox or read-only path)"),
        ("network", "network needed at startup (sandbox has none; retry with APPTRACK_LAUNCH_NET=1)"),
    ] {
        if lower.contains(needle) {
            return label.into();
        }
    }
    if signal || lower.contains("segmentation fault") || lower.contains("panicked") {
        return "crashed".into();
    }
    "exited; see stderr".into()
}

/// One way of launching: environment to set, environment to drop, and a program
/// prefix (`appimage-run`, `steam-run`). Contexts chain: a prefix found necessary
/// (tmop needed appimage-run) carries into later retries (and X11).
#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchContext {
    pub name: &'static str,
    pub set: Vec<(String, String)>,
    pub unset: Vec<String>,
    /// (name written into a launch record, resolved path used to run it)
    pub prefix: Vec<(String, PathBuf)>,
}

impl LaunchContext {
    fn retry(&self, name: &'static str) -> Self {
        Self { name, ..self.clone() }
    }
    fn with_set(mut self, key: &str, value: &str) -> Self {
        self.set.retain(|(k, _)| k != key);
        self.unset.retain(|k| k != key);
        self.set.push((key.into(), value.into()));
        self
    }
    fn with_unset(mut self, key: &str) -> Self {
        self.set.retain(|(k, _)| k != key);
        if !self.unset.iter().any(|k| k == key) {
            self.unset.push(key.into());
        }
        self
    }
}

/// John's real session variables, as labwc exports them to every app `o` starts
/// (`~/.config/labwc/environment`, or APPTRACK_SESSION_ENV). labwc never sets
/// XDG_SESSION_TYPE; apps that insist on it fail in the real session, so the
/// baseline must not invent it. Lines that expand variables are skipped.
pub(crate) fn session_env() -> Vec<(String, String)> {
    let path = std::env::var("APPTRACK_SESSION_ENV").map(|p| expand_path(&p)).unwrap_or_else(|_| expand_path("~/.config/labwc/environment"));
    parse_session_env(&fs::read_to_string(path).unwrap_or_default())
}

pub(crate) fn parse_session_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (key, value) = l.strip_prefix("export ").unwrap_or(l).split_once('=')?;
            let value = value.trim().trim_matches('"').trim_matches('\'');
            let key = key.trim();
            let ours = ["PATH", "HOME", "DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"].contains(&key);
            (!ours && !value.contains('$') && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct Run {
    pub context: &'static str,
    pub verdict: &'static str,
    pub window: Option<(String, String)>,
    pub detail: String,
    pub stderr: String,
    pub screenshot: Option<PathBuf>,
    pub seconds: f32,
}

fn sandboxed(stage: &Stage, home: &Path, program: &str, args: &[String], context: &LaunchContext) -> Command {
    let runtime = stage.runtime.path();
    let mut command = Command::new("bwrap");
    command.args(["--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
    // Hide the real session (its Wayland socket and session bus) behind an empty tmpfs.
    if let Some(real) = std::env::var_os("XDG_RUNTIME_DIR").filter(|r| Path::new(r) != runtime) {
        command.arg("--tmpfs").arg(real);
    }
    command.arg("--bind").arg(runtime).arg(runtime);
    // Xwayland's socket lives in /tmp/.X11-unix and the tmpfs hides it; with the
    // network unshared its abstract socket is unreachable too. Expose only the
    // stage's own display, never the real session's.
    if let Some(number) = stage.x_display().as_deref().and_then(|d| d.strip_prefix(':')).map(|d| d.split('.').next().unwrap_or(d).to_string()) {
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        if socket.exists() {
            command.args(["--dir", "/tmp/.X11-unix"]).arg("--bind").arg(&socket).arg(&socket);
        }
    }
    // The tmpfs hides anything under /tmp (smoke fixtures): re-expose the launch's
    // own program and path arguments read-only, never the rest of /tmp.
    for path in std::iter::once(program).chain(args.iter().map(String::as_str)) {
        let path = Path::new(path);
        if path.starts_with("/tmp") && !path.starts_with(runtime) {
            if let Some(dir) = path.parent().filter(|d| d.exists()) {
                command.arg("--ro-bind").arg(dir).arg(dir);
            }
        }
    }
    // Network stays off unless asked (APPTRACK_LAUNCH_NET=1): Electron apps that
    // fetch at startup otherwise sit without a window.
    if !network_allowed() {
        command.arg("--unshare-net");
    }
    command.args(["--unshare-pid", "--die-with-parent", "--clearenv"]);
    // Built as a map so a context can override or drop any variable.
    let mut env: BTreeMap<String, std::ffi::OsString> = BTreeMap::new();
    let mut put = |key: &str, val: &std::ffi::OsStr| {
        env.insert(key.to_string(), val.to_os_string());
    };
    put("HOME", home.as_os_str());
    put("XDG_CONFIG_HOME", home.join(".config").as_os_str());
    put("XDG_DATA_HOME", home.join(".local/share").as_os_str());
    put("XDG_CACHE_HOME", home.join(".cache").as_os_str());
    put("XDG_STATE_HOME", home.join(".local/state").as_os_str());
    put("XDG_RUNTIME_DIR", runtime.as_os_str());
    put("WAYLAND_DISPLAY", "wayland-0".as_ref());
    if let Some(display) = stage.x_display() {
        put("DISPLAY", display.as_ref());
    }
    // A candidate library set is usually an out-link symlink (often under /tmp,
    // which the sandbox hides); pass its resolved store paths instead.
    if let Ok(dirs) = std::env::var("NIX_LD_LIBRARY_PATH") {
        let resolved: Vec<String> = dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| fs::canonicalize(d).map(|p| p.display().to_string()).unwrap_or_else(|_| d.to_string()))
            .collect();
        put("NIX_LD_LIBRARY_PATH", resolved.join(":").as_ref());
    }
    for key in ["PATH", "LANG", "LC_ALL", "NIX_LD", "XDG_DATA_DIRS", "LOCALE_ARCHIVE", "FONTCONFIG_FILE"] {
        if let Some(val) = std::env::var_os(key) {
            put(key, &val);
        }
    }
    // John's real session first (what `o` sees), then this context's changes.
    for (key, value) in session_env() {
        env.insert(key, value.into());
    }
    for (key, value) in &context.set {
        env.insert(key.clone(), value.into());
    }
    for key in &context.unset {
        env.remove(key);
    }
    for (key, value) in &env {
        command.arg("--setenv").arg(key).arg(value);
    }
    command.args(["--", "dbus-run-session", "--"]);
    for (_, path) in &context.prefix {
        command.arg(path);
    }
    command.arg(program).args(args);
    command
}

fn run_once(stage: &Stage, program: &str, args: &[String], ctx: &LaunchContext, shot: &Path) -> Result<Run> {
    let context = ctx.name;
    let home = stage.runtime.path().join(format!("home-{context}"));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(home.join(".config"))?;
    let stderr_path = stage.runtime.path().join(format!("stderr-{context}"));
    let before = stage.windows();
    let started = Instant::now();
    let mut child = sandboxed(stage, &home, program, args, ctx)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr_path)?)
        .spawn()
        .context("Cannot start bwrap")?;
    let mut window = None;
    let mut mapped_at = None;
    let exit = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if window.is_none() {
            window = stage.windows().into_iter().find(|w| !before.contains(w));
            if window.is_some() {
                mapped_at = Some(Instant::now());
            }
        }
        if let Some(at) = mapped_at {
            if at.elapsed() >= SETTLE {
                break None;
            }
        } else if started.elapsed() >= WINDOW_TIMEOUT {
            break None;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // Re-read: some apps change their title once loaded.
    if window.is_some() {
        if let Some(latest) = stage.windows().into_iter().find(|w| !before.contains(w)) {
            window = Some(latest);
        }
    }
    let alive = exit.is_none();
    let screenshot = if alive && stage.screenshot(shot).is_ok() { Some(shot.to_path_buf()) } else { None };
    let seconds = started.elapsed().as_secs_f32();
    let _ = child.kill();
    let _ = child.wait();
    let stderr = tail(&stderr_path, 12);
    let (verdict, detail) = match (exit, &window) {
        (None, Some((id, title))) => ("renders", format!("window {id} \"{title}\" mapped and stayed up")),
        (None, None) => ("alive-no-window", format!("running after {}s but no window (tray, prompt, or waiting on something)", WINDOW_TIMEOUT.as_secs())),
        (Some(status), _) => {
            use std::os::unix::process::ExitStatusExt;
            let signal = status.signal().is_some() || status.code().is_some_and(|c| c >= 128);
            if status.success() {
                ("exited-cleanly", "exited 0 without staying up (a launcher, CLI, or single-instance handoff)".into())
            } else {
                ("failed", format!("{status}: {}", crate::nixpkgs_hint::annotate(&classify(&stderr, signal))))
            }
        }
    };
    Ok(Run { context, verdict, window, detail, stderr, screenshot, seconds })
}

pub(crate) struct AppReport {
    pub index: usize,
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub sha256: Option<String>,
    pub runs: Vec<Run>,
    /// The launch that rendered when the recorded one did not.
    pub suggested: Option<SuggestedLaunch>,
    /// The context that rendered, so a trial can rewrite the launch for the real record.
    pub winner: Option<LaunchContext>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SuggestedLaunch {
    pub context: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

/// Rewrite a recorded launch (`program`, `args`, ledger form) for a context:
/// `env -u X K=V … <prefix> program args`, prefixes by bare name.
pub(crate) fn suggest_launch(ctx: &LaunchContext, program: &str, args: &[String]) -> SuggestedLaunch {
    let mut words: Vec<String> = Vec::new();
    for key in &ctx.unset {
        words.push("-u".into());
        words.push(key.clone());
    }
    for (key, value) in &ctx.set {
        words.push(format!("{key}={value}"));
    }
    // A launch already wrapped in appimage-run keeps it once.
    for (name, _) in &ctx.prefix {
        if program != name && !args.iter().any(|a| a == name) {
            words.push(name.clone());
        }
    }
    words.push(program.to_string());
    words.extend(args.iter().cloned());
    if ctx.set.is_empty() && ctx.unset.is_empty() {
        let program = words.remove(0);
        SuggestedLaunch { context: ctx.name, program, args: words }
    } else {
        SuggestedLaunch { context: ctx.name, program: "env".into(), args: words }
    }
}

fn sha256(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    std::io::copy(&mut fs::File::open(path).ok()?, &mut hash).ok()?;
    Some(format!("{:x}", hash.finalize()))
}

fn check_app(stage: &Stage, ledger: &Ledger, index: usize, out: &Path, fhs: Option<&Path>) -> Result<AppReport> {
    let app = &ledger.apps[index];
    let launch = app.launch.as_ref().context("No launch recorded")?;
    let program = {
        let expanded = expand_path(&launch.program);
        if expanded.is_absolute() { expanded } else { on_path(&launch.program).with_context(|| format!("{} is not on PATH", launch.program))? }
    };
    ensure!(program.exists(), "Launch program is missing: {}", program.display());
    let args: Vec<String> = launch.args.iter().map(|a| if a.starts_with('~') { expand_path(a).to_string_lossy().into_owned() } else { a.clone() }).collect();
    // The artifact identity: the AppImage for appimage-run launches, else the program.
    // appimage-run may follow a wrapper (`env -u WAYLAND_DISPLAY appimage-run …`).
    let words: Vec<&str> = std::iter::once(program.to_str().unwrap_or_default()).chain(args.iter().map(String::as_str)).collect();
    let appimage_at = words.iter().position(|w| Path::new(w).file_name().is_some_and(|n| n == "appimage-run"));
    let artifact = if let Some(at) = appimage_at {
        // appimage-run exits 0 silently on a missing file; that must never read as a pass.
        let image = words[at + 1..].iter().find(|a| !a.starts_with('-')).map(PathBuf::from).context("appimage-run launch names no AppImage")?;
        ensure!(image.exists(), "AppImage is missing: {}", image.display());
        Some(image)
    } else {
        Some(program.clone())
    };
    let slug: String = app.name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let program_text = program.to_string_lossy().into_owned();
    let is_appimage = artifact.as_ref() != Some(&program);
    let shot = |ctx: &LaunchContext| out.join(if ctx.name == "session" { format!("{slug}.png") } else { format!("{slug}-{}.png", ctx.name) });

    // The ladder. Each step only runs while nothing has rendered, and inherits
    // what earlier steps found necessary (an appimage-run prefix).
    let mut ctx = LaunchContext { name: "session", ..Default::default() };
    let mut runs = vec![run_once(stage, &program_text, &args, &ctx, &shot(&ctx))?];
    let rendered = |runs: &[Run]| runs.iter().any(|r| r.verdict == "renders");
    let mut winner: Option<LaunchContext> = None;
    // 1. An AppImage launched directly: route it through appimage-run.
    if !rendered(&runs) && runs[0].detail.contains("needs appimage-run") {
        if let Some(runner) = on_path("appimage-run") {
            ctx = ctx.retry("appimage-run");
            ctx.prefix.push(("appimage-run".into(), runner));
            runs.push(run_once(stage, &program_text, &args, &ctx, &shot(&ctx))?);
            if rendered(&runs) {
                winner = Some(ctx.clone());
            }
        }
    }
    // 2. labwc never sets XDG_SESSION_TYPE; some apps will not pick Wayland without it.
    if !rendered(&runs) && !session_env().iter().any(|(k, _)| k == "XDG_SESSION_TYPE") {
        let attempt = ctx.retry("wayland-session").with_set("XDG_SESSION_TYPE", "wayland");
        runs.push(run_once(stage, &program_text, &args, &attempt, &shot(&attempt))?);
        if rendered(&runs) {
            winner = Some(attempt);
        }
    }
    // 3. Force X11 through Xwayland: tmop's bundled glutin rejects Wayland windows.
    if !rendered(&runs) && stage.x_display().is_some() {
        let attempt = ctx
            .retry("xwayland")
            .with_unset("WAYLAND_DISPLAY")
            .with_unset("NIXOS_OZONE_WL")
            .with_set("XDG_SESSION_TYPE", "x11")
            .with_set("QT_QPA_PLATFORM", "xcb")
            .with_set("GDK_BACKEND", "x11")
            .with_set("SDL_VIDEODRIVER", "x11")
            .with_set("ELECTRON_OZONE_PLATFORM_HINT", "x11");
        runs.push(run_once(stage, &program_text, &args, &attempt, &shot(&attempt))?);
        if rendered(&runs) {
            winner = Some(attempt);
        }
    }
    // 4. An FHS environment, for native binaries only (AppImages bring their own).
    if !rendered(&runs) && !is_appimage {
        if let Some(fhs) = fhs {
            let mut attempt = ctx.retry("fhs");
            attempt.prefix.push(("steam-run".into(), fhs.to_path_buf()));
            runs.push(run_once(stage, &program_text, &args, &attempt, &shot(&attempt))?);
            if rendered(&runs) {
                winner = Some(attempt);
            }
        }
    }
    let suggested = winner.as_ref().map(|ctx| suggest_launch(ctx, &launch.program, &launch.args));
    Ok(AppReport {
        index,
        name: app.name.clone(),
        program: program_text,
        args,
        sha256: artifact.as_deref().and_then(sha256),
        runs,
        suggested,
        winner,
    })
}

pub(crate) fn out_dir(kind: &str) -> Result<PathBuf> {
    let base = expand_path(&std::env::var("APPTRACK_LAUNCH_OUT").unwrap_or_else(|_| "~/syncthing/tmp".into()));
    let dir = base.join(format!("apptrack-{kind}-{}", crate::update::timestamp()));
    fs::create_dir_all(&dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    Ok(dir)
}

/// Launch-check `indices` of `ledger` on one stage, save receipts into that
/// ledger, and write the contact sheet (with `extra` lines under "Not launched").
pub(crate) fn run_batch(ledger: &mut Ledger, indices: &[usize], out: &Path, extra: &[String], progress: &dyn Fn(String), sheet: bool) -> Result<(Vec<AppReport>, Vec<String>, bool)> {
    let missing = missing_tools();
    ensure!(
        missing.is_empty(),
        "Launch check needs {} on PATH (installed AppTrack carries them via Home Manager; in the repo use `nix develop`)",
        missing.join(", ")
    );
    let fhs = std::env::var_os("APPTRACK_FHS").map(PathBuf::from).or_else(|| on_path("steam-run"));
    progress("Starting headless labwc…".into());
    let stage = Stage::start()?;
    let mut reports = Vec::new();
    let mut skipped: Vec<String> = extra.to_vec();
    for &index in indices {
        let name = ledger.apps[index].name.clone();
        progress(format!("Launching {name} (sandboxed, headless)…"));
        match check_app(&stage, ledger, index, out, fhs.as_deref()) {
            Ok(report) => {
                progress(format!("{name}: {}", report.runs.iter().map(|r| format!("{} {}", r.context, r.verdict)).collect::<Vec<_>>().join(" · ")));
                reports.push(report);
            }
            Err(error) => {
                progress(format!("{name}: skipped: {error:#}"));
                skipped.push(format!("{name}: {error:#}"));
            }
        }
    }
    drop(stage);
    save(ledger, &reports)?;
    if sheet {
        write_sheet(out, &reports, &skipped)?;
    }
    Ok((reports, skipped, fhs.is_some()))
}

/// Show, and with `apply` write, the launch the ladder found when the recorded one
/// did not render. The receipt keeps the old launch for reversal.
pub fn launch_fix(ledger: &mut Ledger, index: usize, apply: bool) -> Result<String> {
    let app = &ledger.apps[index];
    let fix = app
        .launch_check
        .as_ref()
        .and_then(|c| c.suggested_launch.clone())
        .with_context(|| format!("No suggested launch for {}; run `apptrack {} launch-check` first", app.name, app.name))?;
    let old = app.launch.clone().context("No launch recorded")?;
    let describe = |program: &str, args: &[String]| format!("{program} {}", args.join(" ")).trim().to_string();
    let text = format!(
        "{}\nnow:      {}\nrenders via {}: {}",
        app.name,
        describe(&old.program, &old.args),
        fix.context,
        describe(&fix.program, &fix.args)
    );
    if !apply {
        return Ok(format!("{text}\n\nRerun with --apply to write it."));
    }
    let mut doc = ledger.document();
    let record = doc["apps"].as_array_of_tables_mut().context("apps must be tables")?.get_mut(index).context("Missing app")?;
    record["launch"]["program"] = value(&fix.program);
    record["launch"]["args"] = value(fix.args.iter().map(String::as_str).collect::<toml_edit::Array>());
    if let Some(check) = record.get_mut("launch_check").and_then(Item::as_table_mut) {
        check.remove("suggested_launch");
        check["fixed_from_program"] = value(&old.program);
        check["fixed_from_args"] = value(old.args.iter().map(String::as_str).collect::<toml_edit::Array>());
        check["fixed_at_unix"] = value(crate::update::timestamp());
    }
    let _lock = ledger.write_lock()?;
    ledger.save_locked(doc)?;
    Ok(format!("{text}\n\nApplied. The old launch is kept in [apps.launch_check] fixed_from_*."))
}

/// Every non-archived app whose recorded launch is a GUI, or the one `query` names.
pub fn check(ledger: &mut Ledger, only: Option<usize>) -> Result<String> {
    check_with(ledger, only, &|line| eprintln!("{line}"))
}

pub fn check_with(ledger: &mut Ledger, only: Option<usize>, progress: &dyn Fn(String)) -> Result<String> {
    let indices: Vec<usize> = match only {
        Some(index) => vec![index],
        None => ledger
            .apps
            .iter()
            .enumerate()
            .filter(|(_, a)| a.disposition != crate::ledger::Disposition::Archived && a.launch.as_ref().is_some_and(|l| l.gui))
            .map(|(i, _)| i)
            .collect(),
    };
    let out = out_dir("launch")?;
    let (reports, skipped, fhs) = run_batch(ledger, &indices, &out, &[], progress, true)?;
    Ok(summary(&out, &reports, &skipped, fhs))
}

fn generation() -> String {
    fs::read_link("/run/current-system").map(|p| p.display().to_string()).unwrap_or_else(|_| "unknown".into())
}

fn save(ledger: &mut Ledger, reports: &[AppReport]) -> Result<()> {
    if reports.is_empty() {
        return Ok(());
    }
    let mut doc = ledger.document();
    let system = generation();
    for report in reports {
        let app = doc["apps"]
            .as_array_of_tables_mut()
            .context("apps must be an array of tables")?
            .get_mut(report.index)
            .context("Application disappeared while recording launch check")?;
        let mut receipt = Table::new();
        receipt["checked_at_unix"] = value(crate::update::timestamp());
        receipt["program"] = value(&report.program);
        if let Some(hash) = &report.sha256 {
            receipt["artifact_sha256"] = value(hash);
        }
        receipt["system"] = value(&system);
        receipt["sandbox"] = value("bwrap: ro root, tmp HOME, no network, private dbus; headless labwc");
        let mut runs = ArrayOfTables::new();
        for run in &report.runs {
            let mut entry = Table::new();
            entry["context"] = value(run.context);
            entry["verdict"] = value(run.verdict);
            entry["detail"] = value(&run.detail);
            if let Some((id, title)) = &run.window {
                entry["app_id"] = value(id);
                entry["title"] = value(title);
            }
            if run.verdict != "renders" && !run.stderr.is_empty() {
                entry["stderr_tail"] = value(&run.stderr);
            }
            if let Some(shot) = &run.screenshot {
                entry["screenshot"] = value(shot.display().to_string());
            }
            runs.push(entry);
        }
        receipt["runs"] = Item::ArrayOfTables(runs);
        if let Some(suggested) = &report.suggested {
            let mut table = Table::new();
            table["context"] = value(suggested.context);
            table["program"] = value(&suggested.program);
            table["args"] = value(suggested.args.iter().map(String::as_str).collect::<toml_edit::Array>());
            receipt["suggested_launch"] = Item::Table(table);
        }
        app["launch_check"] = Item::Table(receipt);
    }
    let _lock = ledger.write_lock()?;
    ledger.save_locked(doc)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A contact sheet John can open on his phone from Syncthing.
pub(crate) fn write_sheet(out: &Path, reports: &[AppReport], skipped: &[String]) -> Result<()> {
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <title>AppTrack launch check</title><style>body{font:14px system-ui;margin:12px;background:#111;color:#ddd}\
         .card{border:1px solid #333;border-radius:6px;padding:8px;margin:0 0 12px}\
         img{max-width:100%;display:block;margin-top:6px}.renders{color:#7c7}.failed{color:#e77}\
         pre{white-space:pre-wrap;font-size:12px;color:#aaa}</style><h1>Launch check</h1>",
    );
    for report in reports {
        html.push_str(&format!("<div class=card><b>{}</b><br><small>{} {}</small>", escape(&report.name), escape(&report.program), escape(&report.args.join(" "))));
        for run in &report.runs {
            html.push_str(&format!(
                "<div><span class={}>{} · {}</span> ({:.1}s) {}</div>",
                run.verdict, run.context, run.verdict, run.seconds, escape(&run.detail)
            ));
            if run.verdict != "renders" && !run.stderr.is_empty() {
                html.push_str(&format!("<pre>{}</pre>", escape(&run.stderr)));
            }
            if let Some(shot) = &run.screenshot {
                html.push_str(&format!("<img loading=lazy src='{}'>", escape(&shot.file_name().unwrap_or_default().to_string_lossy())));
            }
        }
        html.push_str("</div>");
    }
    if !skipped.is_empty() {
        html.push_str("<h2>Not launched</h2><ul>");
        for line in skipped {
            html.push_str(&format!("<li>{}</li>", escape(line)));
        }
        html.push_str("</ul>");
    }
    fs::write(out.join("index.html"), html)?;
    Ok(())
}

fn summary(out: &Path, reports: &[AppReport], skipped: &[String], fhs: bool) -> String {
    let mut counts = std::collections::BTreeMap::new();
    let mut lines = Vec::new();
    for report in reports {
        let first = &report.runs[0];
        *counts.entry(first.verdict).or_insert(0) += 1;
        // The ladder's later steps, by name; the fix if one rendered.
        let tail: String = report.runs[1..].iter().map(|r| format!(" · {}: {}", r.context, r.verdict)).collect();
        let fix = report.suggested.as_ref().map(|s| format!("\n{:<22} fix: {} {} (apptrack {} launch-fix --apply)", "", s.program, s.args.join(" "), report.name)).unwrap_or_default();
        lines.push(format!("{:<22} {:<16} {}{tail}{fix}", report.name, first.verdict, first.detail));
    }
    let mut text = format!("Launch check · {} app(s){}\n", reports.len(), if fhs { "" } else { " · no FHS retry (steam-run not on PATH)" });
    for (verdict, count) in counts {
        text.push_str(&format!("  {count:>3}  {verdict}\n"));
    }
    text.push('\n');
    text.push_str(&lines.join("\n"));
    if !skipped.is_empty() {
        text.push_str(&format!("\n\nNot launched ({}):\n{}", skipped.len(), skipped.join("\n")));
    }
    text.push_str(&format!("\n\nContact sheet: {}", out.join("index.html").display()));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lswt_json_shapes_parse() {
        let json = r#"{"toplevels":[{"app-id":"io.github.xevrion.hatchzip","title":"HatchZip"}]}"#;
        assert_eq!(parse_lswt(json), [("io.github.xevrion.hatchzip".to_string(), "HatchZip".to_string())]);
        assert_eq!(parse_lswt(r#"[{"app_id":"x","title":"y"}]"#), [("x".to_string(), "y".to_string())]);
        assert!(parse_lswt("not json").is_empty());
    }

    #[test]
    fn session_env_mirrors_labwc_without_expansions_or_our_own_keys() {
        let labwc = "MOZ_ENABLE_WAYLAND=1\nQT_QPA_PLATFORM=wayland\nexport QT_WAYLAND_DISABLE_WINDOWDECORATION=\"0\"\nXDG_CURRENT_DESKTOP=labwc:wlroots\nPATH=$HOME/bin:$PATH\n# comment\n\nWAYLAND_DISPLAY=wayland-1\n";
        let env = parse_session_env(labwc);
        assert!(env.contains(&("QT_QPA_PLATFORM".into(), "wayland".into())));
        assert!(env.contains(&("QT_WAYLAND_DISABLE_WINDOWDECORATION".into(), "0".into())));
        assert!(env.contains(&("XDG_CURRENT_DESKTOP".into(), "labwc:wlroots".into())));
        assert!(!env.iter().any(|(k, _)| k == "PATH" || k == "WAYLAND_DISPLAY"), "{env:?}");
        assert!(!env.iter().any(|(k, _)| k == "XDG_SESSION_TYPE"), "labwc does not set it, so neither may we");
    }

    #[test]
    fn suggested_launches_reproduce_the_hand_fixes() {
        // ghostex: an AppImage launched directly; appimage-run alone renders.
        let mut ctx = LaunchContext { name: "appimage-run", ..Default::default() };
        ctx.prefix.push(("appimage-run".into(), PathBuf::from("/run/current-system/sw/bin/appimage-run")));
        let ghostex = suggest_launch(&ctx, "~/.local/bin/ghostex", &[]);
        assert_eq!((ghostex.program.as_str(), ghostex.args.as_slice()), ("appimage-run", ["~/.local/bin/ghostex".to_string()].as_slice()));
        // tmop: appimage-run *and* X11, carried forward through the ladder.
        let x11 = ctx.retry("xwayland").with_unset("WAYLAND_DISPLAY").with_set("QT_QPA_PLATFORM", "xcb");
        let tmop = suggest_launch(&x11, "~/.local/bin/tmop", &[]);
        assert_eq!(tmop.program, "env");
        assert_eq!(tmop.args, ["-u", "WAYLAND_DISPLAY", "QT_QPA_PLATFORM=xcb", "appimage-run", "~/.local/bin/tmop"]);
        // An existing appimage-run launch is not wrapped twice.
        let again = suggest_launch(&x11, "appimage-run", &["~/.local/bin/tmop".into()]);
        assert_eq!(again.args, ["-u", "WAYLAND_DISPLAY", "QT_QPA_PLATFORM=xcb", "appimage-run", "~/.local/bin/tmop"]);
    }

    #[test]
    fn stderr_classification_names_the_cause() {
        assert_eq!(
            classify("x: error while loading shared libraries: libgssapi_krb5.so.2: cannot open shared object file", false),
            "missing library libgssapi_krb5.so.2"
        );
        assert_eq!(classify("qt.qpa.plugin: Could not load the Qt platform plugin \"wayland\"", false), "Qt platform plugin failed");
        assert_eq!(classify("Gtk-WARNING **: cannot open display: ", false), "no usable display (X11-only?)");
        assert_eq!(classify("", true), "crashed");
        assert_eq!(
            classify("Failed to load ayatana-appindicator3\nlibayatana-appindicator3.so.1: cannot open shared object file: No such file or directory", true),
            "missing library libayatana-appindicator3.so.1 (loaded at runtime)"
        );
        assert_eq!(classify("Error: $FUSERMOUNT_PROG not set\nopen dir error", false), "AppImage launched directly; needs appimage-run");
        assert!(classify("Error: the dashboard requires a TTY; use --json", false).starts_with("needs a terminal"));
        assert!(classify("Usage: hatchzip <COMMAND>\nCommands:\n  extract\nOptions:\n  -h, --help", false).starts_with("printed usage"));
        assert_eq!(classify("bye", false), "exited; see stderr");
    }
}
