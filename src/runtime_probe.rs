//! Will an installed executable run here, and through which launch context?
//!
//! Two kinds of evidence, never merged:
//! - static: the ELF interpreter, DT_NEEDED closure and RUNPATH, resolved against
//!   the active nix-ld library directory without executing anything;
//! - run (opt-in): `<bin> --version` under each available context with a timeout.
//!
//! Satisfied linkage is not a successful launch. dlopen'ed libraries (Wayland,
//! EGL, xkbcommon for most Rust GUIs) are reported as candidates, not verdicts.
//! Shape follows ref/unpakt/compat (ELF facts + host library lookup) without its
//! goblin dependency; symbol-version checks remain the agreed next step.
use crate::ledger::{Ledger, expand_path};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use toml_edit::{Array, ArrayOfTables, Item, Table, value};

const NIX_LD_DEFAULT: &str = "/run/current-system/sw/share/nix-ld/lib";
const RUN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ElfFacts {
    pub interpreter: Option<String>,
    pub needed: Vec<String>,
    pub runpath: Vec<String>,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}
fn cstr(b: &[u8], o: usize) -> Option<String> {
    let tail = b.get(o..)?;
    let end = tail.iter().position(|&c| c == 0)?;
    String::from_utf8(tail[..end].to_vec()).ok()
}

/// 64-bit little-endian ELF only (the installers' own invariant). Truncated or
/// foreign input yields `None`, never a panic.
pub(crate) fn parse_elf(b: &[u8]) -> Option<ElfFacts> {
    if b.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (phoff, phentsize, phnum) = (u64_at(b, 32)? as usize, u16_at(b, 54)? as usize, u16_at(b, 56)? as usize);
    let mut facts = ElfFacts::default();
    let mut loads = Vec::new();
    let mut dynamic = None;
    for i in 0..phnum {
        let p = phoff.checked_add(i.checked_mul(phentsize)?)?;
        let (kind, offset, vaddr, filesz) = (u32_at(b, p)?, u64_at(b, p + 8)?, u64_at(b, p + 16)?, u64_at(b, p + 32)?);
        match kind {
            1 => loads.push((vaddr, offset, filesz)),
            2 => dynamic = Some((offset as usize, filesz as usize)),
            3 => facts.interpreter = cstr(b, offset as usize),
            _ => {}
        }
    }
    let Some((dyn_off, dyn_size)) = dynamic else { return Some(facts) };
    let mut strtab = None;
    let mut needed = Vec::new();
    let mut runpath = Vec::new();
    for entry in (dyn_off..dyn_off.checked_add(dyn_size)?).step_by(16) {
        let (tag, val) = (u64_at(b, entry)?, u64_at(b, entry + 8)?);
        match tag {
            0 => break,
            1 => needed.push(val),
            5 => strtab = Some(val),
            15 | 29 => runpath.push(val),
            _ => {}
        }
    }
    let strtab = strtab?;
    let base = loads
        .iter()
        .find(|(vaddr, _, size)| (*vaddr..vaddr + size).contains(&strtab))
        .map(|(vaddr, offset, _)| (strtab - vaddr + offset) as usize)?;
    facts.needed = needed.iter().filter_map(|o| cstr(b, base + *o as usize)).collect();
    facts.runpath = runpath
        .iter()
        .filter_map(|o| cstr(b, base + *o as usize))
        .flat_map(|s| s.split(':').map(str::to_string).collect::<Vec<_>>())
        .filter(|s| !s.is_empty())
        .collect();
    Some(facts)
}

/// Sonames named in the binary's strings but absent from DT_NEEDED: likely dlopen.
fn dlopen_candidates(b: &[u8], needed: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for run in b.split(|c| !(c.is_ascii_alphanumeric() || b"._+-".contains(c))) {
        let Ok(s) = std::str::from_utf8(run) else { continue };
        if let Some(at) = s.find(".so") {
            let tail = &s[at + 3..];
            if s.starts_with("lib")
                && at > 3
                && (tail.is_empty() || (tail.starts_with('.') && tail[1..].split('.').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))))
                && !needed.iter().any(|n| n == s)
            {
                out.insert(s.to_string());
            }
        }
    }
    out
}

/// Name the UI stack from DT_NEEDED and fingerprints in the binary. The point is
/// prediction: apps that link little and dlopen their display libraries (winc:
/// Slint/winit drawn on the CPU; kantor: GPUI/wgpu) run on a bare chmod +x under
/// nix-ld, while WebKitGTK, Qt, GTK4, Electron and .NET bring dozens of
/// version-pinned libraries, schemas or a whole folder with them.
pub(crate) fn stack(bytes: &[u8], needed: &[String]) -> String {
    let has = |prefix: &str| needed.iter().any(|n| n.starts_with(prefix));
    // One linear pass into printable tokens (as `strings` would), then needles
    // match tokens: a naive window scan per needle took minutes on 100 MB ELFs.
    let tokens: Vec<&str> = bytes
        .split(|b| !(b.is_ascii_alphanumeric() || b"_./:-".contains(b)))
        .filter(|run| run.len() >= 4)
        .filter_map(|run| std::str::from_utf8(run).ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mentions = |word: &str| tokens.iter().any(|t| t.contains(word));
    if has("libwebkit2gtk") || has("libwebkitgtk") {
        return "WebKitGTK (Tauri-style)".into();
    }
    if has("libQt6") || has("libQt5") {
        return "Qt".into();
    }
    if has("libgtk-4") {
        return "GTK4".into();
    }
    if has("libgtk-3") {
        return "GTK3".into();
    }
    if has("libflutter") {
        return "Flutter".into();
    }
    if mentions("DOTNET_ROOT") {
        return ".NET".into();
    }
    if mentions("Electron") && mentions("chrome://") {
        return "Electron".into();
    }
    // Fingerprint crate *source paths* left in panic/debug strings
    // (`…/cpui-render-0.1.4/src`, `…/zed/crates/gpui/src`), never bare words:
    // a bare "slint" matched winc 38 times, yet winc is cpui on winit.
    // Registry (`/name-0.x`), workspace (`crates/name/src`) and vendored
    // (`vendor/name`, kantor's `vendor/gpui-pre-wgpu`) layouts.
    let krate = |name: &str| {
        mentions(&format!("/{name}-0.")) || mentions(&format!("/{name}-1.")) || mentions(&format!("crates/{name}/src")) || mentions(&format!("vendor/{name}"))
    };
    let ui = [
        ("cpui-render", "cpui"),
        ("gpui", "gpui"),
        ("i-slint-core", "slint"),
        ("iced_core", "iced"),
        ("iced", "iced"),
        ("egui", "egui"),
        ("makepad-platform", "makepad"),
        ("floem", "floem"),
        ("freya-core", "freya"),
        ("winit", "winit"),
    ]
    .into_iter()
    .find(|(name, _)| krate(name))
    .map(|(_, label)| label);
    // GPU backends win: tiny-skia also rasterises icons inside GPU apps (kantor).
    let render = if krate("wgpu") || krate("wgpu-core") || mentions("gfx-rs/wgpu") || mentions("gpui-pre-wgpu") {
        Some("wgpu")
    } else if krate("glutin") || krate("femtovg") {
        Some("GL")
    } else if krate("softbuffer") || krate("tiny-skia") {
        Some("CPU-drawn")
    } else {
        None
    };
    let libc_only = needed.iter().all(|n| ["libc.so", "libm.so", "libdl.so", "libpthread.so", "libgcc_s.so", "librt.so", "libutil.so", "ld-linux"].iter().any(|p| n.starts_with(p)));
    match (ui, render) {
        (Some(ui), Some(render)) => format!("Rust native ({ui}, {render})"),
        (Some(ui), None) => format!("Rust native ({ui})"),
        _ if libc_only => "self-contained (glibc only)".into(),
        _ => "native".into(),
    }
}

fn read_head(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The library directories a nix-ld launch searches, in order.
pub(crate) struct Runtime {
    pub nix_ld: Option<PathBuf>,
    pub nix_ld_dirs: Vec<PathBuf>,
}

impl Runtime {
    pub fn active() -> Self {
        let nix_ld = std::env::var_os("NIX_LD").map(PathBuf::from).filter(|p| p.exists());
        let dirs = std::env::var("NIX_LD_LIBRARY_PATH").unwrap_or_else(|_| NIX_LD_DEFAULT.into());
        let mut nix_ld_dirs: Vec<PathBuf> =
            dirs.split(':').filter(|d| !d.is_empty()).map(PathBuf::from).filter(|d| d.is_dir()).collect();
        // nix-ld execs glibc's real ld.so, whose built-in default path is its own
        // store lib directory: libc, libm and the loader itself come from there.
        if let Some(loader_dir) = nix_ld.as_ref().and_then(|p| fs::canonicalize(p).ok()).and_then(|p| p.parent().map(Path::to_path_buf)) {
            if !nix_ld_dirs.contains(&loader_dir) {
                nix_ld_dirs.push(loader_dir);
            }
        }
        Self { nix_ld, nix_ld_dirs }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Linkage {
    pub verdict: &'static str,
    pub detail: String,
    pub missing: Vec<String>,
    pub dlopen_missing: Vec<String>,
}

fn resolve(soname: &str, origin: &Path, runpath: &[String], runtime: &Runtime) -> Option<PathBuf> {
    runpath
        .iter()
        .map(|dir| PathBuf::from(dir.replace("$ORIGIN", &origin.to_string_lossy()).replace("${ORIGIN}", &origin.to_string_lossy())))
        .chain(runtime.nix_ld_dirs.iter().cloned())
        .map(|dir| dir.join(soname))
        .find(|candidate| candidate.exists())
}

/// Resolve the whole DT_NEEDED closure. Each provider is searched with its own
/// RUNPATH first (Nix store libraries carry theirs), then the nix-ld directory.
pub(crate) fn linkage(path: &Path, runtime: &Runtime) -> Result<Linkage> {
    let bytes = read_head(path, 1 << 30)?;
    let facts = parse_elf(&bytes).context("Not a 64-bit little-endian ELF")?;
    let dlopen: Vec<String> = dlopen_candidates(&bytes, &facts.needed).into_iter().collect();
    let Some(interpreter) = facts.interpreter.clone() else {
        return Ok(Linkage {
            verdict: "static",
            detail: "No program interpreter: statically linked, no library requirements.".into(),
            ..Default::default()
        });
    };
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<(String, PathBuf, Vec<String>, String)> = facts
        .needed
        .iter()
        .map(|n| (n.clone(), path.parent().unwrap_or(Path::new("/")).to_path_buf(), facts.runpath.clone(), "executable".to_string()))
        .collect();
    while let Some((soname, origin, runpath, wanted_by)) = queue.pop_front() {
        if !seen.insert(soname.clone()) {
            continue;
        }
        match resolve(&soname, &origin, &runpath, runtime) {
            None => missing.push(format!("{soname} (needed by {wanted_by})")),
            Some(found) => {
                let real = fs::canonicalize(&found).unwrap_or(found);
                if let Ok(lib) = read_head(&real, 64 << 20) {
                    if let Some(lib_facts) = parse_elf(&lib) {
                        let lib_origin = real.parent().unwrap_or(Path::new("/")).to_path_buf();
                        for next in lib_facts.needed {
                            queue.push_back((next, lib_origin.clone(), lib_facts.runpath.clone(), soname.clone()));
                        }
                    }
                }
            }
        }
    }
    let dlopen_missing: Vec<String> = dlopen
        .iter()
        .filter(|s| resolve(s, path.parent().unwrap_or(Path::new("/")), &facts.runpath, runtime).is_none())
        .cloned()
        .collect();
    let nix_linked = interpreter.starts_with("/nix/store/");
    let (verdict, detail) = if nix_linked {
        ("nix-linked", format!("Interpreter {interpreter} is in the Nix store; runs without nix-ld."))
    } else if runtime.nix_ld.is_none() {
        ("no-loader", format!("FHS interpreter {interpreter}, but NIX_LD is unset in this session: needs nix-ld, steam-run or patchelf."))
    } else if missing.is_empty() {
        ("nix-ld-satisfied", format!(
            "FHS interpreter {interpreter} via nix-ld; all {} libraries in the DT_NEEDED closure resolve.",
            seen.len()
        ))
    } else {
        ("nix-ld-missing", format!("FHS interpreter {interpreter} via nix-ld; {} libraries do not resolve.", missing.len()))
    };
    Ok(Linkage { verdict, detail, missing, dlopen_missing })
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| candidate.is_file())
}

/// Run `<prefix…> <bin> --version` with no stdin and a hard timeout.
fn run_once(prefix: &[&str], bin: &Path) -> String {
    let mut command = Command::new(prefix.first().map(Path::new).unwrap_or(bin));
    command.args(prefix.iter().skip(1));
    if !prefix.is_empty() {
        command.arg(bin);
    }
    // Files, not pipes: a forked daemon holding a pipe open must not hang the probe.
    let (Ok(stdout), Ok(stderr)) = (tempfile::tempfile(), tempfile::tempfile()) else {
        return "could not create output capture".into();
    };
    let (Ok(out_handle), Ok(err_handle)) = (stdout.try_clone(), stderr.try_clone()) else {
        return "could not create output capture".into();
    };
    command.arg("--version").stdin(Stdio::null()).stdout(out_handle).stderr(err_handle);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return format!("could not start: {error}"),
    };
    let started = Instant::now();
    let read = |mut file: fs::File| {
        use std::io::Seek;
        let mut text = String::new();
        let _ = file.rewind();
        let _ = file.take(64 * 1024).read_to_string(&mut text);
        text
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = read(stdout);
                if out.trim().is_empty() {
                    out = read(stderr);
                }
                let line = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                let line: String = line.chars().take(120).collect();
                return match status.code() {
                    Some(0) => format!("ok: {line}"),
                    Some(code) => format!("exit {code}: {line}"),
                    None => format!("killed by signal: {line}"),
                };
            }
            Ok(None) if started.elapsed() > RUN_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return format!("still running after {}s (a GUI may ignore --version); killed", RUN_TIMEOUT.as_secs());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return format!("wait failed: {error}"),
        }
    }
}

/// Sonames this binary's DT_NEEDED closure lacks under the *activated* nix-ld
/// directory, ignoring any NIX_LD_LIBRARY_PATH override (candidate trials set one).
pub(crate) fn missing_under_activated(path: &Path) -> Vec<String> {
    let nix_ld = Some(PathBuf::from("/run/current-system/sw/share/nix-ld/lib/ld.so")).filter(|p| p.exists());
    let mut dirs = vec![PathBuf::from(NIX_LD_DEFAULT)];
    if let Some(loader_dir) = nix_ld.as_ref().and_then(|p| fs::canonicalize(p).ok()).and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(loader_dir);
    }
    let runtime = Runtime { nix_ld, nix_ld_dirs: dirs };
    match linkage(path, &runtime) {
        Ok(link) => link.missing.into_iter().map(|m| m.split(' ').next().unwrap_or(&m).to_string()).collect(),
        Err(_) => vec![],
    }
}

/// `<bin> --version`, 5s, no stdin: "ok: …", "exit N: …", or why it did not run.
pub(crate) fn run_version(bin: &Path) -> String {
    run_once(&[], bin)
}

pub(crate) struct BinaryReport {
    pub path: PathBuf,
    pub sha256: String,
    pub linkage: Result<Linkage>,
    pub runs: BTreeMap<&'static str, String>,
}

fn sha256(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Every executable this app's record points at: managed paths plus companions,
/// else the launch program. AppImages are routed to appimage-run and not assessed here.
fn targets(ledger: &Ledger, index: usize) -> Result<(Vec<PathBuf>, Option<String>)> {
    let app = &ledger.apps[index];
    let installer = app.provenance.installer.clone().or_else(|| app.recipe.as_ref().map(|r| r.installer.clone()));
    if matches!(installer.as_deref(), Some("appimage" | "appimage-appdir")) {
        return Ok((vec![], Some("AppImage launches through appimage-run, which supplies its own FHS; nix-ld linkage does not apply. Unassessed.".into())));
    }
    let mut paths: Vec<PathBuf> = app.installed_paths.iter().map(|p| expand_path(p)).collect();
    if paths.is_empty() {
        if let Some(launch) = &app.launch {
            let program = expand_path(&launch.program);
            paths.push(if program.is_absolute() { program } else { on_path(&launch.program).unwrap_or(program) });
        }
    }
    paths.sort();
    paths.dedup();
    let regular: Vec<_> = paths.into_iter().filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file())).collect();
    anyhow::ensure!(!regular.is_empty(), "No installed regular file is recorded for {}", app.name);
    Ok((regular, None))
}

pub fn probe(ledger: &mut Ledger, index: usize, run: bool) -> Result<String> {
    let runtime = Runtime::active();
    let (paths, note) = targets(ledger, index)?;
    let steam_run = on_path("steam-run");
    let mut reports = Vec::new();
    for path in &paths {
        let linkage = linkage(path, &runtime);
        let mut runs = BTreeMap::new();
        if run {
            runs.insert("direct", run_once(&[], path));
            if let Some(steam) = &steam_run {
                runs.insert("steam-run", run_once(&[&steam.to_string_lossy()], path));
            }
        }
        reports.push(BinaryReport { path: path.clone(), sha256: sha256(path)?, linkage, runs });
    }
    let text = render(&ledger.apps[index].name, &runtime, steam_run.is_some(), run, note.as_deref(), &reports);
    save(ledger, index, &runtime, run, note.as_deref(), &reports)?;
    Ok(text)
}

/// Read-only ledger sweep: static linkage for every recorded executable, one
/// line per app. Executes nothing and writes no receipts.
pub fn sweep(ledger: &Ledger) -> String {
    let runtime = Runtime::active();
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut lines = Vec::new();
    let mut stacks: Vec<String> = Vec::new();
    for (index, app) in ledger.apps.iter().enumerate() {
        if app.disposition == crate::ledger::Disposition::Archived {
            continue;
        }
        let verdict = match targets(ledger, index) {
            Err(_) => "not-installed".to_string(),
            Ok((_, Some(_))) => "appimage-unassessed".to_string(),
            Ok((paths, None)) => {
                let mut worst = "static".to_string();
                let mut notes = Vec::new();
                for path in &paths {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    match linkage(path, &runtime) {
                        Err(_) => {
                            worst = "not-elf".into();
                            notes.push(format!("{name}: not an ELF (script/wrapper)"));
                        }
                        Ok(link) => {
                            let rank = |v: &str| ["static", "nix-linked", "nix-ld-satisfied", "not-elf", "no-loader", "nix-ld-missing"].iter().position(|x| *x == v).unwrap_or(0);
                            if rank(link.verdict) > rank(&worst) {
                                worst = link.verdict.into();
                            }
                            if !link.missing.is_empty() {
                                notes.push(format!("{name}: missing {}", link.missing.join(", ")));
                            }
                            if !link.dlopen_missing.is_empty() {
                                notes.push(format!("{name}: dlopen? {}", link.dlopen_missing.join(", ")));
                            }
                        }
                    }
                }
                if !notes.is_empty() {
                    lines.push(format!("{:<22} {worst:<17} {}", app.name, notes.join(" · ")));
                }
                // Stack and direct-library count of the primary executable, beside
                // the latest launch verdict: does the stack predict "just runs"?
                if let Some((stack, needed)) = paths.first().and_then(|p| describe(p)) {
                    let launched = app.launch_check.as_ref().and_then(|c| c.best()).map(|r| r.verdict.clone()).unwrap_or_else(|| "-".into());
                    stacks.push(format!("{:<22} {:<34} {:>3}  {launched}", app.name, stack, needed));
                }
                worst
            }
        };
        *tally.entry(verdict).or_default() += 1;
    }
    let mut out = String::from("Runtime sweep (static only; nothing executed, nothing saved)\n");
    for (verdict, count) in &tally {
        out.push_str(&format!("  {count:>4}  {verdict}\n"));
    }
    if !stacks.is_empty() {
        stacks.sort_by(|a, b| a[23..].cmp(&b[23..]));
        out.push_str(&format!("\n{:<22} {:<34} {:>3}  {}\n", "Installed app", "UI stack", "lib", "launch check"));
        out.push_str(&stacks.join("\n"));
        out.push('\n');
    }
    if !lines.is_empty() {
        out.push_str("\nFindings\n");
        out.push_str(&lines.join("\n"));
    }
    out
}

/// The UI stack and DT_NEEDED count of one executable.
pub(crate) fn describe(path: &Path) -> Option<(String, usize)> {
    let bytes = read_head(path, 1 << 30).ok()?;
    let facts = parse_elf(&bytes)?;
    Some((stack(&bytes, &facts.needed), facts.needed.len()))
}

fn render(name: &str, runtime: &Runtime, steam: bool, run: bool, note: Option<&str>, reports: &[BinaryReport]) -> String {
    let mut out = format!(
        "Runtime probe · {name}\nnix-ld loader {} · library dirs {}\nsteam-run {}\n",
        runtime.nix_ld.as_ref().map_or("unset".into(), |p| p.display().to_string()),
        if runtime.nix_ld_dirs.is_empty() { "none".into() } else { runtime.nix_ld_dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(":") },
        if steam { "available" } else { "not on PATH" },
    );
    if let Some(note) = note {
        out.push_str(&format!("\n{note}\n"));
    }
    for report in reports {
        out.push_str(&format!("\n{}\n  sha256 {}…\n", report.path.display(), &report.sha256[..12]));
        match &report.linkage {
            Err(error) => out.push_str(&format!("  static  unreadable: {error:#}\n")),
            Ok(link) => {
                out.push_str(&format!("  static  {}: {}\n", link.verdict, link.detail));
                for missing in &link.missing {
                    out.push_str(&format!("          missing {missing}\n"));
                }
                if !link.dlopen_missing.is_empty() {
                    out.push_str(&format!(
                        "  dlopen  named in the binary, not in nix-ld (may matter at runtime): {}\n",
                        link.dlopen_missing.join(", ")
                    ));
                }
            }
        }
        for (context, result) in &report.runs {
            out.push_str(&format!("  run     {context}: {result}\n"));
        }
    }
    if !run {
        out.push_str("\nNothing was executed. Add --run to try `--version` directly and under steam-run (5s timeout each).\n");
    }
    out.push_str("Linkage that resolves is not a launch: graphics, plugins and config remain unknown until run.");
    out
}

fn save(ledger: &mut Ledger, index: usize, runtime: &Runtime, run: bool, note: Option<&str>, reports: &[BinaryReport]) -> Result<()> {
    let mut doc = ledger.document();
    let app = doc["apps"]
        .as_array_of_tables_mut()
        .context("apps must be an array of tables")?
        .get_mut(index)
        .context("Application disappeared while recording runtime probe")?;
    let mut receipt = Table::new();
    receipt["probed_at_unix"] = value(crate::update::timestamp());
    receipt["executed"] = value(run);
    receipt["nix_ld"] = value(runtime.nix_ld.as_ref().map_or("unset".into(), |p| p.display().to_string()));
    receipt["nix_ld_dirs"] = value(runtime.nix_ld_dirs.iter().map(|d| d.display().to_string()).collect::<Array>());
    if let Some(note) = note {
        receipt["note"] = value(note);
    }
    let mut binaries = ArrayOfTables::new();
    for report in reports {
        let mut entry = Table::new();
        entry["path"] = value(report.path.display().to_string());
        entry["sha256"] = value(&report.sha256);
        match &report.linkage {
            Ok(link) => {
                entry["linkage"] = value(link.verdict);
                if !link.missing.is_empty() {
                    entry["missing"] = value(link.missing.iter().map(String::as_str).collect::<Array>());
                }
                if !link.dlopen_missing.is_empty() {
                    entry["dlopen_missing"] = value(link.dlopen_missing.iter().map(String::as_str).collect::<Array>());
                }
            }
            Err(error) => entry["linkage"] = value(format!("unreadable: {error:#}")),
        }
        for (context, result) in &report.runs {
            entry[&format!("run_{}", context.replace('-', "_"))] = value(result);
        }
        binaries.push(entry);
    }
    receipt["binaries"] = Item::ArrayOfTables(binaries);
    app["runtime_probe"] = Item::Table(receipt);
    let _lock = ledger.write_lock()?;
    ledger.save_locked(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal ELF64: PT_INTERP, one PT_LOAD over the whole file, PT_DYNAMIC.
    pub(crate) fn build_elf(interp: Option<&str>, needed: &[&str], runpath: Option<&str>, extra: &[u8]) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut offsets = Vec::new();
        for s in needed.iter().copied().chain(runpath) {
            offsets.push(strtab.len() as u64);
            strtab.extend(s.as_bytes());
            strtab.push(0);
        }
        let phnum = 3u16;
        let ph_off = 64usize;
        let interp_off = ph_off + 56 * phnum as usize;
        let interp_bytes: Vec<u8> = interp.map(|i| [i.as_bytes(), &[0]].concat()).unwrap_or_default();
        let str_off = interp_off + interp_bytes.len();
        let dyn_off = (str_off + strtab.len() + 7) & !7;
        let mut dynamic = Vec::new();
        for (i, _) in needed.iter().enumerate() {
            dynamic.extend(1u64.to_le_bytes());
            dynamic.extend(offsets[i].to_le_bytes());
        }
        if runpath.is_some() {
            dynamic.extend(29u64.to_le_bytes());
            dynamic.extend(offsets[needed.len()].to_le_bytes());
        }
        dynamic.extend(5u64.to_le_bytes());
        dynamic.extend((str_off as u64).to_le_bytes());
        dynamic.extend([0u8; 16]);
        let total = dyn_off + dynamic.len() + extra.len();
        let mut b = vec![0u8; dyn_off];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[16..18].copy_from_slice(&2u16.to_le_bytes());
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[32..40].copy_from_slice(&(ph_off as u64).to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&phnum.to_le_bytes());
        let mut ph = |i: usize, kind: u32, off: usize, size: usize| {
            let p = ph_off + i * 56;
            b[p..p + 4].copy_from_slice(&kind.to_le_bytes());
            b[p + 8..p + 16].copy_from_slice(&(off as u64).to_le_bytes());
            b[p + 16..p + 24].copy_from_slice(&(off as u64).to_le_bytes());
            b[p + 32..p + 40].copy_from_slice(&(size as u64).to_le_bytes());
        };
        ph(0, if interp.is_some() { 3 } else { 0 }, interp_off, interp_bytes.len());
        ph(1, 1, 0, total);
        ph(2, 2, dyn_off, dynamic.len());
        b[interp_off..interp_off + interp_bytes.len()].copy_from_slice(&interp_bytes);
        b[str_off..str_off + strtab.len()].copy_from_slice(&strtab);
        b.extend(dynamic);
        b.extend(extra);
        b
    }

    #[test]
    fn stack_fingerprints_crate_paths_not_bare_words() {
        let libc = vec!["libc.so.6".to_string(), "libm.so.6".to_string()];
        // winc: cpui on winit, CPU-drawn; the bare word "slint" must not win.
        let winc = b"\0islint slint slint\0/home/r/.cargo/registry/src/x/cpui-render-0.1.4/src/lib.rs\0/x/winit-0.30.13/src\0/x/softbuffer-0.4.8/src\0";
        assert_eq!(stack(winc, &libc), "Rust native (cpui, CPU-drawn)");
        // kantor: vendored GPUI on wgpu; tiny-skia for icons must not make it CPU-drawn.
        let kantor = b"\0vendor/gpui-pre-linux/src\0vendor/gpui-pre-wgpu/src\0/x/tiny-skia-0.11.4/src\0";
        assert_eq!(stack(kantor, &["libfontconfig.so.1".to_string()]), "Rust native (gpui, wgpu)");
        assert_eq!(stack(b"", &["libwebkit2gtk-4.1.so.0".to_string()]), "WebKitGTK (Tauri-style)");
        assert_eq!(stack(b"\0plain tool\0", &libc), "self-contained (glibc only)");
    }

    #[test]
    fn parses_interpreter_needed_and_runpath_and_rejects_garbage() {
        let elf = build_elf(Some("/lib64/ld-linux-x86-64.so.2"), &["libfoo.so.1", "libc.so.6"], Some("$ORIGIN/../lib:/opt"), b"");
        let facts = parse_elf(&elf).unwrap();
        assert_eq!(facts.interpreter.as_deref(), Some("/lib64/ld-linux-x86-64.so.2"));
        assert_eq!(facts.needed, ["libfoo.so.1", "libc.so.6"]);
        assert_eq!(facts.runpath, ["$ORIGIN/../lib", "/opt"]);
        assert!(parse_elf(b"not elf").is_none());
        assert!(parse_elf(&elf[..70]).is_none());
    }

    #[test]
    fn closure_resolves_transitively_and_names_the_gap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (bin, lib) = (dir.path().join("bin"), dir.path().join("nix-ld"));
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(&lib)?;
        fs::write(lib.join("libc.so.6"), build_elf(None, &[], None, b""))?;
        fs::write(lib.join("libfontconfig.so.1"), build_elf(None, &["libexpat.so.1", "libc.so.6"], None, b""))?;
        let exe = bin.join("tool-gui");
        fs::write(&exe, build_elf(Some("/lib64/ld-linux-x86-64.so.2"), &["libfontconfig.so.1", "libc.so.6"], None, b"\0libwayland-client.so.0\0libc.so.6\0libxkbcommon.so.0\0"))?;
        fs::write(lib.join("libxkbcommon.so.0"), b"present")?;
        let runtime = Runtime { nix_ld: Some(dir.path().to_path_buf()), nix_ld_dirs: vec![lib.clone()] };
        let link = linkage(&exe, &runtime)?;
        assert_eq!(link.verdict, "nix-ld-missing");
        assert_eq!(link.missing, ["libexpat.so.1 (needed by libfontconfig.so.1)"]);
        assert_eq!(link.dlopen_missing, ["libwayland-client.so.0"]);

        fs::write(lib.join("libexpat.so.1"), build_elf(None, &[], None, b""))?;
        assert_eq!(linkage(&exe, &runtime)?.verdict, "nix-ld-satisfied");
        let unset = Runtime { nix_ld: None, nix_ld_dirs: vec![lib] };
        assert_eq!(linkage(&exe, &unset)?.verdict, "no-loader");
        let static_exe = bin.join("static");
        fs::write(&static_exe, build_elf(None, &[], None, b""))?;
        assert_eq!(linkage(&static_exe, &runtime)?.verdict, "static");
        Ok(())
    }

    #[test]
    fn runpath_origin_is_searched_before_nix_ld() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = dir.path().join("app");
        fs::create_dir_all(app.join("lib"))?;
        fs::write(app.join("lib/libbundled.so"), build_elf(None, &[], None, b""))?;
        let exe = app.join("tool");
        fs::write(&exe, build_elf(Some("/lib64/ld-linux-x86-64.so.2"), &["libbundled.so"], Some("$ORIGIN/lib"), b""))?;
        let runtime = Runtime { nix_ld: Some(dir.path().into()), nix_ld_dirs: vec![] };
        assert_eq!(linkage(&exe, &runtime)?.verdict, "nix-ld-satisfied");
        Ok(())
    }

    #[test]
    fn run_once_reports_success_failure_and_timeout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = |name: &str, body: &str| -> Result<PathBuf> {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            Ok(path)
        };
        assert_eq!(run_once(&[], &script("ok", "echo tool 1.2")?), "ok: tool 1.2");
        assert_eq!(run_once(&[], &script("bad", "echo boom >&2; exit 3")?), "exit 3: boom");
        let started = Instant::now();
        assert!(run_once(&[], &script("hang", "sleep 30")?).starts_with("still running"));
        assert!(started.elapsed() < Duration::from_secs(10));
        Ok(())
    }
}
