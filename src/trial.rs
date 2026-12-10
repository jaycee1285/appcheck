//! Try before install: put every uninstalled forge recipe through a real install
//! into a throwaway tree, then the launch check (GUI) or `--version` (terminal),
//! and record what happened on the real record as `[apps.trial]`.
//!
//! The real ledger gains only trial receipts: no recipe, launch, provenance or
//! installed path changes, and nothing lands in `~/.local/bin`. The throwaway
//! tree (under `~/.cache/apptrack`, not tmpfs-backed and visible read-only inside
//! the launch sandbox) is removed afterwards; screenshots and the contact sheet
//! stay in `~/syncthing/tmp/apptrack-trial-<unix>/`.
use crate::{
    batch,
    launch_check,
    ledger::{Disposition, Ledger, expand_path},
    update,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::atomic::AtomicBool,
};
use toml_edit::{Array, Item, Table, value};

/// Why an app was or was not tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Candidacy {
    Try,
    Installed,
    NotForge(String),
}

pub(crate) fn candidacy(app: &crate::ledger::App) -> Candidacy {
    let Some(recipe) = &app.recipe else { return Candidacy::NotForge("no recipe".into()) };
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
    if let Some(launch) = app.get_mut("launch").and_then(Item::as_table_mut) {
        if let Some(program) = launch.get("program").and_then(Item::as_str).map(str::to_string) {
            launch["program"] = value(map(&program));
        }
        if let Some(args) = launch.get("args").and_then(Item::as_array) {
            let mapped: Array = args.iter().filter_map(|v| v.as_str()).map(map).collect();
            launch["args"] = value(mapped);
        }
    }
    // The trial record must not claim the real installation's paths.
    app["installed_paths"] = value(Array::new());
    Ok(())
}

#[derive(Debug, Default)]
struct Outcome {
    release: Option<String>,
    asset: Option<String>,
    stage: &'static str,
    verdict: String,
    detail: String,
    screenshot: Option<String>,
}

pub fn trial(ledger: &mut Ledger, only: Option<usize>) -> Result<String> {
    trial_with(ledger, only, &|line| eprintln!("{line}"), &AtomicBool::new(false))
}

pub fn trial_with(ledger: &mut Ledger, only: Option<usize>, progress: &dyn Fn(String), cancel: &AtomicBool) -> Result<String> {
    let mut lines = Vec::new();
    let mut indices = Vec::new();
    let mut not_tried: BTreeMap<String, usize> = BTreeMap::new();
    for (index, app) in ledger.apps.iter().enumerate() {
        if only.is_some_and(|o| o != index) || (only.is_none() && app.disposition == Disposition::Archived) {
            continue;
        }
        match candidacy(app) {
            Candidacy::Try => indices.push(index),
            Candidacy::Installed if only.is_some() => anyhow::bail!("{} is already installed at its recipe destination", app.name),
            Candidacy::Installed => {}
            Candidacy::NotForge(why) => {
                if only.is_some() {
                    anyhow::bail!("{} cannot be tried: {why}", app.name);
                }
                *not_tried.entry(why).or_default() += 1;
            }
        }
    }
    ensure!(!indices.is_empty(), "Nothing to try: every forge recipe is already installed");

    let cache = expand_path("~/.cache/apptrack");
    fs::create_dir_all(&cache)?;
    let root = tempfile::Builder::new().prefix("trial-").tempdir_in(&cache)?;
    let mut doc = ledger.document();
    for &index in &indices {
        let app = doc["apps"].as_array_of_tables_mut().context("apps must be tables")?.get_mut(index).context("Missing app")?;
        retarget(app, root.path())?;
    }
    let trial_path = root.path().join("ledger.toml");
    fs::write(&trial_path, doc.to_string())?;
    let mut trial = Ledger::open(&trial_path)?;

    let mut outcomes: BTreeMap<usize, Outcome> = BTreeMap::new();
    let mut installed = Vec::new();
    for &index in &indices {
        ensure!(!cancel.load(std::sync::atomic::Ordering::Acquire), "Trial cancelled; nothing was installed for real");
        let name = trial.apps[index].name.clone();
        progress(format!("{name}: checking release…"));
        let plan = match batch::check_one(&trial, index, cancel) {
            Ok(batch::Plan::Github(plan) | batch::Plan::Gitlab(plan) | batch::Plan::Codeberg(plan)) => plan,
            Ok(_) => unreachable!("trial candidates are forge recipes"),
            Err(error) => {
                progress(format!("{name}: plan failed"));
                outcomes.insert(index, Outcome { stage: "plan", verdict: "recipe-broken".into(), detail: format!("{error:#}"), ..Default::default() });
                continue;
            }
        };
        let release = plan.release.clone();
        let asset = plan.asset.name.clone();
        progress(format!("{name}: installing {release} ({} MB) into the trial tree…", plan.asset.size / 1_000_000));
        let result = update::apply_in(&mut trial, &plan, &root.path().join("downloads"), &|_| {}, |plan, target| {
            update::download_cancellable(plan, target, cancel)
        });
        match result {
            Ok(()) => {
                installed.push(index);
                outcomes.insert(index, Outcome { release: Some(release), asset: Some(asset), stage: "installed", ..Default::default() });
            }
            Err(error) => {
                progress(format!("{name}: install failed"));
                outcomes.insert(index, Outcome { release: Some(release), asset: Some(asset), stage: "install", verdict: "install-failed".into(), detail: format!("{error:#}"), ..Default::default() });
            }
        }
    }
    let _ = fs::remove_dir_all(root.path().join("downloads"));

    let out = launch_check::out_dir("trial")?;
    let gui: Vec<usize> = installed.iter().copied().filter(|&i| trial.apps[i].launch.as_ref().is_some_and(|l| l.gui)).collect();
    let extra: Vec<String> = outcomes
        .iter()
        .filter(|(_, o)| o.stage != "installed")
        .map(|(i, o)| format!("{}: {} — {}", ledger.apps[*i].name, o.verdict, o.detail.lines().next().unwrap_or("")))
        .collect();
    let (reports, _, _) = launch_check::run_batch(&mut trial, &gui, &out, &extra, progress)?;
    for report in &reports {
        let best = report.runs.iter().find(|r| r.verdict == "renders").unwrap_or(&report.runs[0]);
        let outcome = outcomes.get_mut(&report.index).unwrap();
        outcome.stage = "launched";
        outcome.verdict = if best.context == "fhs" { format!("{} (fhs only)", best.verdict) } else { best.verdict.to_string() };
        outcome.detail = best.detail.clone();
        outcome.screenshot = best.screenshot.as_ref().map(|p| p.display().to_string());
    }
    // Terminal apps (and GUI launches the check could not run): does the program answer?
    for &index in &installed {
        let outcome = outcomes.get_mut(&index).unwrap();
        if outcome.stage == "launched" {
            continue;
        }
        let dest = expand_path(&trial.apps[index].recipe.as_ref().unwrap().destination);
        let app = &trial.apps[index];
        if app.recipe.as_ref().is_some_and(|r| matches!(r.installer.as_str(), "appimage" | "appimage-appdir")) {
            outcome.verdict = "installed".into();
            outcome.detail = "AppImage terminal launch not exercised".into();
            continue;
        }
        let answer = crate::runtime_probe::run_version(&dest);
        outcome.stage = "ran";
        outcome.verdict = if answer.starts_with("ok") { "runs".into() } else { "cli-failed".into() };
        outcome.detail = answer;
    }

    save(ledger, &outcomes)?;
    drop(trial);
    drop(root); // sweep the throwaway installs

    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for (index, outcome) in &outcomes {
        *tally.entry(outcome.verdict.clone()).or_default() += 1;
        lines.push(format!("{:<22} {:<18} {}", ledger.apps[*index].name, outcome.verdict, outcome.detail.lines().next().unwrap_or("")));
    }
    let mut text = format!("Trial · {} uninstalled forge recipe(s), nothing installed for real\n", outcomes.len());
    for (verdict, count) in &tally {
        text.push_str(&format!("  {count:>3}  {verdict}\n"));
    }
    if !not_tried.is_empty() {
        text.push_str("Not tried (not a forge release recipe): ");
        text.push_str(&not_tried.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", "));
        text.push('\n');
    }
    text.push('\n');
    text.push_str(&lines.join("\n"));
    text.push_str(&format!("\n\nReceipts: [apps.trial] on each record · Contact sheet: {}", out.join("index.html").display()));
    Ok(text)
}

fn save(ledger: &mut Ledger, outcomes: &BTreeMap<usize, Outcome>) -> Result<()> {
    let mut doc = ledger.document();
    let system = std::fs::read_link("/run/current-system").map(|p| p.display().to_string()).unwrap_or_default();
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
        receipt["stage"] = value(outcome.stage);
        receipt["verdict"] = value(&outcome.verdict);
        receipt["detail"] = value(&outcome.detail);
        if let Some(shot) = &outcome.screenshot {
            receipt["screenshot"] = value(shot);
        }
        receipt["system"] = value(&system);
        app["trial"] = Item::Table(receipt);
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
}
