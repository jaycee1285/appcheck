//! Try before install: put uninstalled apps through a real install into a
//! throwaway tree, run every installed binary through the headless launch check
//! (a window flags it GUI, whatever its launch record says), fall back to
//! `--version`, and record what happened on the real record.
//!
//! Modes:
//! - default: uninstalled forge recipes, activated nix-ld → `[apps.trial]`.
//! - `--candidate`: same, but run with NIX_LD_LIBRARY_PATH pointed at a candidate
//!   library set (`nix build ./nixld-candidate`) → `[apps.trial_candidate]`, so
//!   "works today" is never overwritten by "works after adding libraries".
//! - `--discover`: also recipe-less GitHub records, with an automatic asset pick.
//!   The pick is trial evidence only and is never saved as a recipe (ambiguity
//!   still goes to John).
//!
//! The real ledger gains only trial receipts: no recipe, launch, provenance or
//! installed path changes, and nothing lands in `~/.local/bin`. The throwaway
//! tree (under `~/.cache/apptrack`, visible read-only inside the launch sandbox)
//! is removed afterwards; screenshots and the contact sheet stay in
//! `~/syncthing/tmp/apptrack-trial-<unix>/`.
use crate::{
    archive, batch,
    launch_check,
    ledger::{Disposition, Ledger, expand_path},
    update,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use toml_edit::{Array, Item, Table, value};

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub candidate: bool,
    pub discover: bool,
    /// Also build cargo recipes into the trial tree (slow; run inside
    /// `nix develop ./nixld-candidate#build` so crates find their -dev libraries).
    pub cargo: bool,
    /// Only the cargo recipes (forge and discovered records are skipped).
    pub cargo_only: bool,
    /// Only records whose every trial so far failed (the `(!)` set): a final pass.
    pub failed_only: bool,
}

/// Why an app was or was not tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Candidacy {
    Try,
    TryCargo,
    Discover(String),
    Installed,
    NotForge(String),
}

fn github_repo(identity: &str) -> Option<String> {
    let rest = identity.strip_prefix("https://github.com/")?;
    let mut parts = rest.trim_end_matches('/').split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    (update::safe_name(owner) && update::safe_name(repo) && parts.next().is_none()).then(|| format!("{owner}/{repo}"))
}

pub(crate) fn candidacy(app: &crate::ledger::App) -> Candidacy {
    let Some(recipe) = &app.recipe else {
        if app.installed_paths.iter().any(|p| expand_path(p).exists()) {
            return Candidacy::Installed;
        }
        return match github_repo(&app.identity) {
            Some(repo) => Candidacy::Discover(repo),
            None => Candidacy::NotForge("no recipe".into()),
        };
    };
    if recipe.source == "cargo" && recipe.installer == "cargo-install" {
        let root = expand_path(recipe.root.as_deref().unwrap_or("~/.cargo"));
        return if !recipe.bins.is_empty() && recipe.bins.iter().all(|bin| root.join("bin").join(bin).exists()) {
            Candidacy::Installed
        } else {
            Candidacy::TryCargo
        };
    }
    if !matches!(recipe.source.as_str(), "github" | "gitlab" | "codeberg") || !update::supported_installer(&recipe.installer) {
        return Candidacy::NotForge(format!("{} {}", recipe.source, recipe.installer));
    }
    if expand_path(&recipe.destination).exists() {
        return Candidacy::Installed;
    }
    Candidacy::Try
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Rewrite one record so its recipe and launch point into the trial tree.
/// Launch words that name the old destination, or a companion beside it, follow.
/// A record without a launch gets one aimed at the destination, so the window
/// check can tell GUI from CLI.
pub(crate) fn retarget(app: &mut Table, root: &Path) -> Result<()> {
    let recipe = app.get_mut("recipe").and_then(Item::as_table_mut).context("No recipe")?;
    let old_dest = expand_path(recipe.get("destination").and_then(Item::as_str).context("No destination")?);
    let installer = recipe.get("installer").and_then(Item::as_str).unwrap_or_default().to_string();
    let name = old_dest.file_name().context("Destination has no name")?.to_owned();
    let new_dest = root.join(if installer == "appimage-appdir" { "appdirs" } else { "bin" }).join(&name);
    fs::create_dir_all(new_dest.parent().unwrap())?;
    recipe["destination"] = value(new_dest.to_string_lossy().as_ref());
    let companions: Vec<String> = recipe
        .get("companions")
        .and_then(Item::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(file_name).collect())
        .unwrap_or_default();
    let old_parent = old_dest.parent().map(Path::to_path_buf);
    let map = |word: &str| -> String {
        let expanded = expand_path(word);
        if expanded == old_dest {
            return new_dest.to_string_lossy().into_owned();
        }
        if expanded.parent().map(Path::to_path_buf) == old_parent && companions.iter().any(|c| expanded.file_name().is_some_and(|n| n.to_string_lossy() == *c)) {
            return new_dest.with_file_name(expanded.file_name().unwrap()).to_string_lossy().into_owned();
        }
        word.to_string()
    };
    match app.get_mut("launch").and_then(Item::as_table_mut) {
        Some(launch) => {
            if let Some(program) = launch.get("program").and_then(Item::as_str).map(str::to_string) {
                launch["program"] = value(map(&program));
            }
            if let Some(args) = launch.get("args").and_then(Item::as_array) {
                let mapped: Array = args.iter().filter_map(|v| v.as_str()).map(map).collect();
                launch["args"] = value(mapped);
            }
        }
        None => app["launch"] = Item::Table(default_launch(&new_dest, &installer)),
    }
    // The trial record must not claim the real installation's paths.
    app["installed_paths"] = value(Array::new());
    Ok(())
}

/// Cargo recipes install under `root/bin`; move the root into the trial tree and
/// follow launch words that named the old root's binaries.
pub(crate) fn retarget_cargo(app: &mut Table, root: &Path) -> Result<PathBuf> {
    let recipe = app.get_mut("recipe").and_then(Item::as_table_mut).context("No recipe")?;
    let old_root = expand_path(recipe.get("root").and_then(Item::as_str).unwrap_or("~/.cargo"));
    let first_bin = recipe.get("bins").and_then(Item::as_array).and_then(|a| a.get(0)).and_then(|v| v.as_str()).context("Cargo recipe has no bins")?.to_string();
    let new_root = root.join("cargo");
    fs::create_dir_all(new_root.join("bin"))?;
    recipe["root"] = value(new_root.to_string_lossy().as_ref());
    let map = |word: &str| -> String {
        let expanded = expand_path(word);
        match expanded.strip_prefix(old_root.join("bin")) {
            Ok(rest) => new_root.join("bin").join(rest).to_string_lossy().into_owned(),
            Err(_) => word.to_string(),
        }
    };
    let dest = new_root.join("bin").join(&first_bin);
    match app.get_mut("launch").and_then(Item::as_table_mut) {
        Some(launch) => {
            if let Some(program) = launch.get("program").and_then(Item::as_str).map(str::to_string) {
                launch["program"] = value(map(&program));
            }
            if let Some(args) = launch.get("args").and_then(Item::as_array) {
                let mapped: Array = args.iter().filter_map(|v| v.as_str()).map(map).collect();
                launch["args"] = value(mapped);
            }
        }
        None => app["launch"] = Item::Table(default_launch(&dest, "cargo-install")),
    }
    app["installed_paths"] = value(Array::new());
    Ok(dest)
}

fn default_launch(dest: &Path, installer: &str) -> Table {
    let mut launch = Table::new();
    let dest = dest.to_string_lossy().into_owned();
    match installer {
        "appimage" => {
            launch["program"] = value("appimage-run");
            launch["args"] = value(Array::from_iter([dest.as_str()]));
        }
        "appimage-appdir" => {
            launch["program"] = value("appimage-run");
            launch["args"] = value(Array::from_iter(["-w", dest.as_str()]));
        }
        _ => {
            launch["program"] = value(dest);
            launch["args"] = value(Array::new());
        }
    }
    launch["gui"] = value(true);
    launch
}

/// Rank Linux assets for an automatic trial pick: native archives first (musl
/// before gnu), then .deb, bare binaries, and AppImages last (the repo's rule).
pub(crate) fn rank_assets(names: &[String]) -> Vec<(String, &'static str)> {
    let mut ranked: Vec<(u8, String, &'static str)> = names
        .iter()
        .filter(|n| crate::intake::matches_machine(n) || n.ends_with("_amd64.deb"))
        .filter_map(|n| crate::intake::installer(n).map(|kind| (n, kind)))
        .filter(|(n, _)| !n.to_ascii_lowercase().contains("debug"))
        .map(|(n, kind)| {
            let lower = n.to_ascii_lowercase();
            let rank = match kind {
                "tar.gz" | "tar.xz" | "zip" if lower.contains("musl") => 0,
                "tar.gz" | "tar.xz" | "zip" => 1,
                "deb" => 2,
                "binary-copy" => 3,
                _ => 4,
            };
            (rank, n.clone(), kind)
        })
        .collect();
    ranked.sort();
    ranked.into_iter().map(|(_, n, k)| (n, k)).collect()
}

/// Choose the primary member: the repo's own name, else the only one, else the first.
pub(crate) fn pick_members(members: &[String], repo: &str) -> (String, Vec<String>) {
    let want = repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase();
    let primary = members
        .iter()
        .find(|m| file_name(m).to_ascii_lowercase() == want)
        .or_else(|| members.iter().find(|m| file_name(m).to_ascii_lowercase().starts_with(&want)))
        .unwrap_or(&members[0])
        .clone();
    let mut seen: BTreeSet<String> = BTreeSet::from([file_name(&primary)]);
    let companions = members
        .iter()
        .filter(|m| **m != primary && seen.insert(file_name(m)))
        .take(3)
        .cloned()
        .collect();
    (primary, companions)
}

/// GUI-typical packaging, worth a second attempt when the first pick (usually a
/// native tarball) turned out to be a CLI or did not render.
const RETRY_KINDS: [&str; 2] = ["appimage", "deb"];

/// Build a trial-only recipe for a GitHub repo, downloading the chosen asset once
/// (reused by the install) to inspect archive members. Kinds already tried are
/// skipped; after the first attempt only AppImage/.deb are considered.
fn discover(ledger: &Ledger, index: usize, repo: &str, root: &Path, cancel: &AtomicBool, tried: &BTreeSet<&'static str>) -> Result<(Table, PathBuf, &'static str)> {
    let release = update::release_cancellable(repo, cancel)?;
    // A renamed or transferred repo still answers at its old name, but its assets
    // carry the canonical owner/repo; the planner rightly insists they agree.
    let canonical = release
        .assets
        .first()
        .and_then(|a| a.api_url.strip_prefix("https://api.github.com/repos/"))
        .and_then(|rest| {
            let mut parts = rest.split('/');
            Some(format!("{}/{}", parts.next()?, parts.next()?))
        })
        .unwrap_or_else(|| repo.to_string());
    let repo = canonical.as_str();
    let names: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();
    let (asset, kind) = rank_assets(&names)
        .into_iter()
        .find(|(_, kind)| !tried.contains(kind) && (tried.is_empty() || RETRY_KINDS.contains(kind)))
        .context(if tried.is_empty() { "No Linux x86_64 release asset to try" } else { "No other asset kind to try" })?;
    let bin = root.join("bin");
    fs::create_dir_all(&bin)?;
    let command = repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase();
    let mut recipe = update::Recipe {
        source: "github".into(),
        repo: repo.into(),
        asset: asset.clone(),
        installer: kind.into(),
        destination: bin.join(&command).to_string_lossy().into_owned(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        member: update::is_archive(kind).then(|| "pending".into()),
        ..Default::default()
    };
    let mut app = ledger.apps[index].clone();
    app.recipe = Some(recipe.clone());
    let plan = update::make_plan(&app, index, release.clone())?;
    let downloads = root.join("downloads");
    fs::create_dir_all(&downloads)?;
    let artifact = downloads.join(format!("{index}-{asset}"));
    update::download_cancellable(&plan, &artifact, cancel)?;
    update::verify_download(&artifact, &plan)?;
    if update::is_archive(kind) {
        let members = archive::binaries(&artifact, kind, &recipe.arch)?;
        ensure!(!members.is_empty(), "No x86_64 ELF executable in {asset}");
        let (primary, companions) = pick_members(&members, repo);
        recipe.destination = bin.join(file_name(&primary)).to_string_lossy().into_owned();
        recipe.member = Some(primary);
        recipe.companions = companions;
    }
    let mut table = Table::new();
    for (key, val) in [
        ("source", &recipe.source),
        ("repo", &recipe.repo),
        ("asset", &recipe.asset),
        ("installer", &recipe.installer),
        ("destination", &recipe.destination),
        ("os", &recipe.os),
        ("arch", &recipe.arch),
    ] {
        table[key] = value(val.as_str());
    }
    if let Some(member) = &recipe.member {
        table["member"] = value(member);
    }
    if !recipe.companions.is_empty() {
        table["companions"] = value(recipe.companions.iter().map(String::as_str).collect::<Array>());
    }
    Ok((table, artifact, kind))
}

/// Replace one trial record's recipe and launch with a discovered pick.
/// Where a recipe's primary executable lands: Cargo installs to `root/bin/<bin>`.
fn recipe_dest(recipe: &Table) -> PathBuf {
    let text = |key: &str| recipe.get(key).and_then(Item::as_str).unwrap_or_default().to_string();
    if text("source") == "cargo" {
        let bin = recipe.get("bins").and_then(Item::as_array).and_then(|a| a.get(0)).and_then(|v| v.as_str()).unwrap_or_default();
        expand_path(&text("root")).join("bin").join(bin)
    } else {
        PathBuf::from(text("destination"))
    }
}

/// No-prompt dialog for the Cargo source review helpers.
struct Quiet<'a>(&'a AtomicBool);

impl crate::dialog::Dialog for Quiet<'_> {
    fn message(&self, _: String) {}
    fn prompt(&self, _: &str, _: &str) -> Result<Option<String>> {
        Ok(None)
    }
    fn choose(&self, _: &str, _: &[String], _: Option<usize>) -> Result<Option<usize>> {
        Ok(None)
    }
    fn cancel_flag(&self) -> &AtomicBool {
        self.0
    }
}

/// A Rust repo with no Linux release binary: build it from source at its pinned
/// HEAD (`cargo install --git --rev`), trial only.
fn source_recipe(repo: &str, root: &Path, cancel: &AtomicBool) -> Result<Table> {
    let (package, bins, commit) = crate::cargo_intake::source_pick(repo, &Quiet(cancel))?;
    let cargo_root = root.join("cargo");
    fs::create_dir_all(cargo_root.join("bin"))?;
    let mut table = Table::new();
    table["source"] = value("cargo");
    table["repo"] = value(repo);
    table["installer"] = value("cargo-install");
    table["package"] = value(package);
    table["registry"] = value("git");
    table["root"] = value(cargo_root.to_string_lossy().as_ref());
    table["bins"] = value(bins.iter().map(String::as_str).collect::<Array>());
    table["branch"] = value(commit);
    Ok(table)
}

fn set_trial_recipe(trial: &mut Ledger, index: usize, recipe: Table) -> Result<()> {
    let installer = recipe.get("installer").and_then(Item::as_str).unwrap_or_default().to_string();
    let dest = recipe_dest(&recipe);
    let mut doc = trial.document();
    let app = doc["apps"].as_array_of_tables_mut().context("apps must be tables")?.get_mut(index).context("Missing app")?;
    app["recipe"] = Item::Table(recipe);
    app["launch"] = Item::Table(default_launch(&dest, &installer));
    app["installed_paths"] = value(Array::new());
    let _lock = trial.write_lock()?;
    trial.save_locked(doc)
}

#[derive(Debug, Default, Clone)]
struct Outcome {
    release: Option<String>,
    asset: Option<String>,
    picked: bool,
    stage: &'static str,
    verdict: String,
    detail: String,
    gui: Option<bool>,
    screenshot: Option<String>,
    /// The launch context that rendered when the recorded launch did not.
    winner: Option<launch_check::LaunchContext>,
    /// That context applied to the real record's launch (`launch-fix` form).
    suggested_launch: Option<String>,
    needs_libs: Vec<String>,
    needs_packages: Vec<String>,
}

impl Outcome {
    fn failed(stage: &'static str, verdict: &str, detail: String) -> Self {
        Self { stage, verdict: verdict.into(), detail, ..Default::default() }
    }
    /// For keeping the best of several attempts.
    fn rank(&self) -> u8 {
        match self.verdict.as_str() {
            v if v.starts_with("renders") => 5,
            "runs" => 4,
            "alive-no-window" => 3,
            "recipe-broken" | "no-asset" => 0,
            _ => 1,
        }
    }
}

struct Pass<'a> {
    root: &'a Path,
    out: &'a Path,
    cargo_dests: &'a BTreeMap<usize, PathBuf>,
    progress: &'a dyn Fn(String),
    cancel: &'a AtomicBool,
}

impl Pass<'_> {
    /// Install one record into the trial tree, then window-check it and fall back
    /// to `--version`. Every step's failure is a named outcome, never an abort.
    fn install_and_check(&self, trial: &mut Ledger, index: usize, ready: Option<PathBuf>, reports: &mut Vec<launch_check::AppReport>) -> Result<Outcome> {
        let name = trial.apps[index].name.clone();
        let progress = self.progress;
        progress(format!("{name}: checking release…"));
        let mut outcome = match batch::check_one(trial, index, self.cancel) {
            Ok(batch::Plan::Cargo(plan)) => {
                progress(format!("{name}: cargo building {} {} into the trial tree (slow)…", plan.package, plan.release));
                let release = Some(plan.release.clone());
                if let Err(error) = crate::cargo_strategy::apply(trial, &plan, self.cancel, |line| progress(format!("{name}: {line}"))) {
                    // Keep the compiler's own words: a missing -sys library is the usual cause.
                    let detail = format!("{error:#}");
                    // The first real compiler or build-script error, not cargo's "failed to compile" wrapper.
                    let cause = detail.lines().map(str::trim).find(|l| (l.starts_with("error[") || l.starts_with("error:") || l.contains("Package ") && l.contains("was not found")) && !l.contains("could not compile") && !l.contains("failed to compile")).unwrap_or("").to_string();
                    return Ok(Outcome { release, ..Outcome::failed("install", "build-failed", if cause.is_empty() { detail } else { cause }) });
                }
                Outcome { release, stage: "installed", ..Default::default() }
            }
            Ok(batch::Plan::Github(plan) | batch::Plan::Gitlab(plan) | batch::Plan::Codeberg(plan)) => {
                let release = Some(plan.release.clone());
                let asset = Some(plan.asset.name.clone());
                progress(format!("{name}: installing {} ({} MB) into the trial tree…", plan.release, plan.asset.size / 1_000_000));
                let result = update::apply_in(trial, &plan, &self.root.join("staging"), &|_| {}, |plan, target| match &ready {
                    Some(artifact) => fs::copy(artifact, target).map(|_| ()).map_err(Into::into),
                    None => update::download_cancellable(plan, target, self.cancel),
                });
                if let Some(artifact) = &ready {
                    let _ = fs::remove_file(artifact);
                }
                if let Err(error) = result {
                    return Ok(Outcome { release, asset, ..Outcome::failed("install", "install-failed", format!("{error:#}")) });
                }
                Outcome { release, asset, stage: "installed", ..Default::default() }
            }
            Ok(_) => unreachable!("trial candidates are forge or cargo recipes"),
            Err(error) => return Ok(Outcome::failed("plan", "recipe-broken", format!("{error:#}"))),
        };

        let app = &trial.apps[index];
        let recipe = app.recipe.as_ref().unwrap();
        let dest = self.cargo_dests.get(&index).cloned().unwrap_or_else(|| {
            if recipe.source == "cargo" {
                expand_path(recipe.root.as_deref().unwrap_or("~/.cargo")).join("bin").join(recipe.bins.first().map(String::as_str).unwrap_or_default())
            } else {
                expand_path(&recipe.destination)
            }
        });
        let appimage = matches!(recipe.installer.as_str(), "appimage" | "appimage-appdir");
        let companions: Vec<PathBuf> = recipe.companions.iter().map(|c| dest.with_file_name(file_name(c))).collect();
        let (checked, _, _) = launch_check::run_batch(trial, &[index], self.out, &[], progress, false)?;
        let best = checked.first().and_then(|r| r.runs.iter().find(|run| run.verdict == "renders").or(r.runs.first())).map(|run| (run.context, run.verdict, run.detail.clone(), run.screenshot.clone()));
        outcome.winner = checked.first().and_then(|r| r.winner.clone());
        reports.extend(checked);
        match best {
            Some((context, "renders", detail, shot)) => {
                outcome.stage = "launched";
                outcome.verdict = if matches!(context, "session" | "nix-ld") { "renders".into() } else { format!("renders (via {context})") };
                outcome.detail = detail;
                outcome.gui = Some(true);
                outcome.screenshot = shot.map(|p| p.display().to_string());
            }
            other => {
                let answer = if appimage { String::new() } else { crate::runtime_probe::run_version(&dest) };
                if answer.starts_with("ok") {
                    outcome.stage = "ran";
                    outcome.verdict = "runs".into();
                    outcome.detail = answer;
                    outcome.gui = Some(false);
                } else if let Some((_, verdict, detail, shot)) = other {
                    outcome.stage = "launched";
                    outcome.verdict = verdict.to_string();
                    outcome.detail = detail;
                    outcome.screenshot = shot.map(|p| p.display().to_string());
                } else {
                    outcome.verdict = "unchecked".into();
                    outcome.detail = "launch check could not start it".into();
                }
            }
        }
        // What the activated nix-ld still lacks for this binary (and its companions).
        if !appimage {
            let mut needs: BTreeSet<String> = crate::runtime_probe::missing_under_activated(&dest).into_iter().collect();
            for companion in &companions {
                needs.extend(crate::runtime_probe::missing_under_activated(companion));
            }
            outcome.needs_libs = needs.into_iter().collect();
            // Which nixpkgs attribute ships each missing library (nix-locate).
            let mut packages: Vec<String> = outcome.needs_libs.iter().filter_map(|so| crate::nixpkgs_hint::packages_for(so).into_iter().next()).collect();
            packages.dedup();
            outcome.needs_packages = packages;
        }
        Ok(outcome)
    }
}

pub fn trial(ledger: &mut Ledger, only: Option<usize>, options: Options) -> Result<String> {
    trial_with(ledger, only, options, &|line| eprintln!("{line}"), &AtomicBool::new(false))
}

pub fn trial_with(ledger: &mut Ledger, only: Option<usize>, options: Options, progress: &dyn Fn(String), cancel: &AtomicBool) -> Result<String> {
    if options.candidate {
        let dirs = std::env::var("NIX_LD_LIBRARY_PATH").unwrap_or_default();
        ensure!(
            !dirs.is_empty() && dirs != "/run/current-system/sw/share/nix-ld/lib",
            "--candidate needs NIX_LD_LIBRARY_PATH pointed at a candidate set: `nix build ./nixld-candidate` then NIX_LD_LIBRARY_PATH=$PWD/result/lib"
        );
    }
    let mut indices = Vec::new();
    let mut discovered: BTreeMap<usize, String> = BTreeMap::new();
    let mut not_tried: BTreeMap<String, usize> = BTreeMap::new();
    for (index, app) in ledger.apps.iter().enumerate() {
        if only.is_some_and(|o| o != index) || (only.is_none() && app.disposition == Disposition::Archived) {
            continue;
        }
        let candidacy = candidacy(app);
        if options.failed_only && !crate::doctor::cannot_install(app) {
            continue;
        }
        if options.cargo_only && candidacy != Candidacy::TryCargo {
            continue;
        }
        match candidacy {
            Candidacy::Try => indices.push(index),
            Candidacy::TryCargo if options.cargo || only.is_some() => indices.push(index),
            Candidacy::TryCargo => *not_tried.entry("cargo (use --cargo inside nixld-candidate#build)".into()).or_default() += 1,
            Candidacy::Discover(repo) if options.discover || only.is_some() => {
                indices.push(index);
                discovered.insert(index, repo);
            }
            Candidacy::Discover(_) => *not_tried.entry("no recipe (use --discover)".into()).or_default() += 1,
            Candidacy::Installed if only.is_some() => anyhow::bail!("{} is already installed", app.name),
            Candidacy::Installed => {}
            Candidacy::NotForge(why) => {
                if only.is_some() {
                    anyhow::bail!("{} cannot be tried: {why}", app.name);
                }
                *not_tried.entry(why).or_default() += 1;
            }
        }
    }
    ensure!(!indices.is_empty(), "Nothing to try");

    let cache = expand_path("~/.cache/apptrack");
    fs::create_dir_all(&cache)?;
    let root = tempfile::Builder::new().prefix("trial-").tempdir_in(&cache)?;
    let mut doc = ledger.document();
    let mut cargo_dests: BTreeMap<usize, PathBuf> = BTreeMap::new();
    for &index in &indices {
        // Discovered records get their recipe per attempt (set_trial_recipe).
        if discovered.contains_key(&index) {
            continue;
        }
        let app = doc["apps"].as_array_of_tables_mut().context("apps must be tables")?.get_mut(index).context("Missing app")?;
        if ledger.apps[index].recipe.as_ref().is_some_and(|r| r.source == "cargo") {
            cargo_dests.insert(index, retarget_cargo(app, root.path())?);
        } else {
            retarget(app, root.path())?;
        }
    }
    let trial_path = root.path().join("ledger.toml");
    fs::write(&trial_path, doc.to_string())?;
    let mut trial = Ledger::open(&trial_path)?;

    let out = launch_check::out_dir(if options.candidate { "trial-candidate" } else { "trial" })?;
    let pass = Pass { root: root.path(), out: &out, cargo_dests: &cargo_dests, progress, cancel };
    let table = if options.candidate { "trial_candidate" } else { "trial" };
    let mut outcomes: BTreeMap<usize, Outcome> = BTreeMap::new();
    let mut reports = Vec::new();
    for &index in &indices {
        // Checkpoint: a run killed mid-sweep (cargo builds can exhaust memory)
        // keeps every receipt it already earned.
        if !outcomes.is_empty() {
            save(ledger, &outcomes, table)?;
        }
        ensure!(!cancel.load(Ordering::Acquire), "Trial cancelled; nothing was installed for real");
        let name = ledger.apps[index].name.clone();
        let mut repo = discovered.get(&index).cloned();
        let mut tried: BTreeSet<&'static str> = BTreeSet::new();
        let mut best: Option<Outcome> = None;
        for _attempt in 0..3 {
            let mut ready = None;
            if let Some(repo) = &repo {
                progress(format!("{name}: picking a Linux asset from {repo}…"));
                match discover(ledger, index, repo, root.path(), cancel, &tried) {
                    Ok((recipe, artifact, kind)) => {
                        tried.insert(kind);
                        set_trial_recipe(&mut trial, index, recipe)?;
                        ready = Some(artifact);
                    }
                    Err(error) => {
                        // No Linux binary at all: a Rust repo can still be built from source.
                        let source = (best.is_none() && tried.is_empty() && options.cargo)
                            .then(|| source_recipe(repo, root.path(), cancel));
                        match source {
                            Some(Ok(recipe)) => {
                                progress(format!("{name}: no Linux binary ({error:#}); building from source"));
                                tried.insert("cargo-install");
                                set_trial_recipe(&mut trial, index, recipe)?;
                            }
                            other => {
                                if best.is_none() {
                                    let why = match other {
                                        Some(Err(source_error)) => format!("{error:#}; no source build either: {source_error:#}"),
                                        _ => format!("{error:#}"),
                                    };
                                    best = Some(Outcome { picked: true, ..Outcome::failed("discover", "no-asset", why) });
                                }
                                break;
                            }
                        }
                    }
                }
            }
            let mut outcome = pass.install_and_check(&mut trial, index, ready, &mut reports)?;
            outcome.picked = repo.is_some();
            // Rewrite a winning context against the real record's own launch, so it
            // is ready for `launch-fix` once the app is installed for real.
            if let (Some(ctx), Some(real)) = (&outcome.winner, ledger.apps[index].launch.as_ref()) {
                if repo.is_none() {
                    let fix = launch_check::suggest_launch(ctx, &real.program, &real.args);
                    outcome.suggested_launch = Some(format!("{} {}", fix.program, fix.args.join(" ")));
                }
            }
            // A reviewed recipe whose asset vanished upstream (renamed): with
            // --discover, try the repo's current assets instead and say so.
            let vanished = outcome.verdict == "recipe-broken" && outcome.detail.contains("found 0");
            if vanished && repo.is_none() && options.discover {
                if let Some(found) = github_repo(&ledger.apps[index].identity) {
                    outcome.detail = format!("{} (recipe asset gone upstream; rediscovering)", outcome.detail);
                    best = Some(outcome);
                    repo = Some(found);
                    continue;
                }
            }
            if best.as_ref().is_none_or(|b| outcome.rank() > b.rank()) {
                if let Some(previous) = &best {
                    if previous.verdict == "recipe-broken" {
                        outcome.detail = format!("{} · reviewed recipe's asset is gone; this is an automatic pick", outcome.detail);
                    }
                }
                best = Some(outcome);
            }
            // Only discovered picks get another kind of asset, and only until something renders.
            if repo.is_none() || best.as_ref().is_some_and(|b| b.rank() >= 5) {
                break;
            }
        }
        outcomes.insert(index, best.expect("at least one attempt"));
    }
    let _ = fs::remove_dir_all(root.path().join("downloads"));
    let skipped: Vec<String> = outcomes
        .iter()
        .filter(|(i, _)| !reports.iter().any(|r| r.index == **i))
        .map(|(i, o)| format!("{}: {} — {}", ledger.apps[*i].name, o.verdict, o.detail.lines().next().unwrap_or("")))
        .collect();
    launch_check::write_sheet(&out, &reports, &skipped)?;

    save(ledger, &outcomes, table)?;
    drop(trial);
    drop(root); // sweep the throwaway installs

    Ok(summary(ledger, &outcomes, &not_tried, &out, options))
}

/// John's verdict, 2026-12-10, for apps every trial lever failed on.
pub const UNRUNNABLE_REASON: &str = "They were more annoying than the best efforts of Opus";

/// Archive every non-archived, uninstalled app whose trials all failed (the `(!)`
/// set). Never-tried apps are not eligible: failing requires having tried.
pub fn archive_unrunnable(ledger: &mut Ledger, apply: bool) -> Result<String> {
    let eligible: Vec<usize> = ledger
        .apps
        .iter()
        .enumerate()
        .filter(|(_, app)| app.disposition != Disposition::Archived && crate::doctor::cannot_install(app))
        .map(|(i, _)| i)
        .collect();
    let mut lines = Vec::new();
    for &index in &eligible {
        let app = &ledger.apps[index];
        let last = app.trial_candidate.as_ref().or(app.trial.as_ref()).unwrap();
        lines.push(format!("{:<22} {:<16} {}", app.name, last.verdict, last.detail.lines().next().unwrap_or("")));
    }
    if apply {
        for &index in &eligible {
            ledger.decide(index, Disposition::Archived, Some(UNRUNNABLE_REASON))?;
        }
    }
    Ok(format!(
        "{}\n\n{} app(s) {} with: \"{UNRUNNABLE_REASON}\"{}",
        lines.join("\n"),
        eligible.len(),
        if apply { "archived" } else { "would be archived" },
        if apply { "" } else { "\nRerun with --apply to archive them." }
    ))
}

fn summary(ledger: &Ledger, outcomes: &BTreeMap<usize, Outcome>, not_tried: &BTreeMap<String, usize>, out: &Path, options: Options) -> String {
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut lines = Vec::new();
    let mut unflagged_gui = Vec::new();
    for (index, outcome) in outcomes {
        *tally.entry(outcome.verdict.clone()).or_default() += 1;
        let app = &ledger.apps[*index];
        if outcome.gui == Some(true) && !app.launch.as_ref().is_some_and(|l| l.gui) {
            unflagged_gui.push(app.name.clone());
        }
        lines.push(format!(
            "{:<22} {:<18} {}{}{}",
            app.name,
            outcome.verdict,
            outcome.detail.lines().next().unwrap_or(""),
            if outcome.picked { " [auto-picked asset]" } else { "" },
            if outcome.needs_libs.is_empty() { String::new() } else { format!(" [needs: {}]", outcome.needs_libs.join(", ")) }
        ));
    }
    let mut text = format!(
        "Trial{} · {} app(s), nothing installed for real\n",
        if options.candidate { " with the candidate nix-ld set" } else { "" },
        outcomes.len()
    );
    for (verdict, count) in &tally {
        text.push_str(&format!("  {count:>3}  {verdict}\n"));
    }
    if !unflagged_gui.is_empty() {
        text.push_str(&format!("GUI apps not flagged GUI in the ledger ({}): {}\n", unflagged_gui.len(), unflagged_gui.join(", ")));
    }
    if !not_tried.is_empty() {
        text.push_str("Not tried: ");
        text.push_str(&not_tried.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", "));
        text.push('\n');
    }
    text.push('\n');
    text.push_str(&lines.join("\n"));
    text.push_str(&format!(
        "\n\nReceipts: [apps.{}] on each record · Contact sheet: {}",
        if options.candidate { "trial_candidate" } else { "trial" },
        out.join("index.html").display()
    ));
    text
}

fn save(ledger: &mut Ledger, outcomes: &BTreeMap<usize, Outcome>, table: &str) -> Result<()> {
    let mut doc = ledger.document();
    let system = std::fs::read_link("/run/current-system").map(|p| p.display().to_string()).unwrap_or_default();
    let library_set = std::env::var("NIX_LD_LIBRARY_PATH").unwrap_or_default();
    for (index, outcome) in outcomes {
        let app = doc["apps"].as_array_of_tables_mut().context("apps must be tables")?.get_mut(*index).context("Missing app")?;
        let mut receipt = Table::new();
        receipt["tried_at_unix"] = value(update::timestamp());
        if let Some(release) = &outcome.release {
            receipt["release"] = value(release);
        }
        if let Some(asset) = &outcome.asset {
            receipt["asset"] = value(asset);
        }
        if outcome.picked {
            receipt["asset_pick"] = value("automatic, trial only; not a reviewed recipe");
        }
        receipt["stage"] = value(outcome.stage);
        receipt["verdict"] = value(&outcome.verdict);
        receipt["detail"] = value(&outcome.detail);
        if let Some(gui) = outcome.gui {
            receipt["gui"] = value(gui);
        }
        if let Some(fix) = &outcome.suggested_launch {
            receipt["suggested_launch"] = value(fix);
        }
        if let Some(shot) = &outcome.screenshot {
            receipt["screenshot"] = value(shot);
        }
        if !outcome.needs_libs.is_empty() {
            receipt["needs_libs"] = value(outcome.needs_libs.iter().map(String::as_str).collect::<Array>());
            if !outcome.needs_packages.is_empty() {
                receipt["needs_packages"] = value(outcome.needs_packages.iter().map(String::as_str).collect::<Array>());
            }
        }
        receipt["system"] = value(&system);
        if table == "trial_candidate" {
            receipt["library_set"] = value(&library_set);
        }
        app[table] = Item::Table(receipt);
    }
    let _lock = ledger.write_lock()?;
    ledger.save_locked(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_moves_destination_companions_and_launch_words() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut doc: toml_edit::DocumentMut = r#"
[[apps]]
installed_paths = ["~/.local/bin/tool"]
[apps.recipe]
destination = "/home/x/.local/bin/tool"
installer = "deb"
companions = ["usr/bin/tool-gui"]
[apps.launch]
program = "env"
args = ["-u", "WAYLAND_DISPLAY", "/home/x/.local/bin/tool-gui", "--flag"]
"#
        .parse()?;
        let app = doc["apps"].as_array_of_tables_mut().unwrap().get_mut(0).unwrap();
        retarget(app, root.path())?;
        let bin = root.path().join("bin");
        assert_eq!(doc["apps"][0]["recipe"]["destination"].as_str(), Some(bin.join("tool").to_str().unwrap()));
        let args: Vec<_> = doc["apps"][0]["launch"]["args"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(args, ["-u", "WAYLAND_DISPLAY", bin.join("tool-gui").to_str().unwrap(), "--flag"]);
        assert_eq!(doc["apps"][0]["launch"]["program"].as_str(), Some("env"));
        assert!(doc["apps"][0]["installed_paths"].as_array().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn records_without_a_launch_get_one_for_the_window_check() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut doc: toml_edit::DocumentMut = "[[apps]]\n[apps.recipe]\ndestination = \"/x/bin/thing.AppImage\"\ninstaller = \"appimage\"\n".parse()?;
        retarget(doc["apps"].as_array_of_tables_mut().unwrap().get_mut(0).unwrap(), root.path())?;
        assert_eq!(doc["apps"][0]["launch"]["program"].as_str(), Some("appimage-run"));
        assert_eq!(doc["apps"][0]["launch"]["gui"].as_bool(), Some(true));
        Ok(())
    }

    #[test]
    fn automatic_asset_pick_prefers_native_musl_and_leaves_appimage_last() {
        if std::env::consts::ARCH != "x86_64" {
            return;
        }
        let names: Vec<String> = [
            "Tool_1.0_amd64.AppImage",
            "tool-1.0-x86_64-unknown-linux-gnu.tar.gz",
            "tool-1.0-x86_64-unknown-linux-musl.tar.gz",
            "tool_1.0_amd64.deb",
            "tool-1.0-aarch64-unknown-linux-gnu.tar.gz",
            "tool-1.0-x86_64-pc-windows-msvc.zip",
            "SHA256SUMS",
        ]
        .map(String::from)
        .to_vec();
        let ranked: Vec<_> = rank_assets(&names).into_iter().map(|(n, _)| n).collect();
        assert_eq!(ranked, [
            "tool-1.0-x86_64-unknown-linux-musl.tar.gz",
            "tool-1.0-x86_64-unknown-linux-gnu.tar.gz",
            "tool_1.0_amd64.deb",
            "Tool_1.0_amd64.AppImage",
        ]);
    }

    #[test]
    fn member_pick_prefers_the_repo_name() {
        let members: Vec<String> = ["pkg/bin/helper", "pkg/bin/kirei", "pkg/bin/kirei-cli"].map(String::from).to_vec();
        let (primary, companions) = pick_members(&members, "kaecho/kirei");
        assert_eq!(primary, "pkg/bin/kirei");
        assert_eq!(companions, ["pkg/bin/helper", "pkg/bin/kirei-cli"]);
        assert_eq!(github_repo("https://github.com/kaecho/kirei").as_deref(), Some("kaecho/kirei"));
        assert_eq!(github_repo("name:kite"), None);
    }
}
