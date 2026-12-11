use crate::ledger::{App, expand_path};
use std::{fs, os::unix::fs::PermissionsExt};

fn numeric_version(value: &str) -> Option<Vec<u64>> {
    let value = value.strip_prefix('v').unwrap_or(value);
    (!value.is_empty())
        .then(|| value.split('.').map(str::parse).collect::<Result<Vec<_>, _>>().ok())
        .flatten()
}

pub fn effective_version(app: &App) -> &str {
    let mut versions: Vec<_> = app
        .version
        .iter()
        .chain(app.installations.iter().filter_map(|item| item.version.as_ref()))
        .map(String::as_str)
        .collect();
    if !app.tags.iter().any(|tag| tag == "multi-install") {
        return app.version.as_deref().unwrap_or("unknown");
    }
    versions.sort_by(|left, right| match (numeric_version(left), numeric_version(right)) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => std::cmp::Ordering::Equal,
    });
    versions.last().copied().unwrap_or("unknown")
}

pub fn observations(app: &App) -> Vec<String> {
    app.installed_paths
        .iter()
        .map(|raw| {
            let path = expand_path(raw);
            match fs::metadata(&path) {
                Ok(meta) if !meta.is_file() => format!("! not a file: {raw}"),
                Ok(meta) if meta.permissions().mode() & 0o111 == 0 => {
                    format!("! not executable: {raw}")
                }
                Ok(_) => raw.clone(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => format!("! missing: {raw}"),
                Err(e) => format!("! unreadable: {raw} ({e})"),
            }
        })
        .collect()
}

pub fn health(app: &App) -> &'static str {
    if app.installed_paths.is_empty() {
        if app.installed == Some(false) {
            "not installed"
        } else {
            "unverified"
        }
    } else {
        let obs = observations(app);
        if obs.iter().any(|s| s.starts_with('!')) {
            "! check paths"
        } else if app.installed == Some(false) {
            "! present, marked absent"
        } else {
            "paths present"
        }
    }
}

/// A cheap map-level observation, not a repair or discovery pass. Recorded
/// paths must all exist. Pathless Flatpaks can only be affirmed by an exact
/// AppTrack receipt; `r`/a new run refreshes that state after external changes.
pub fn exists_on_disk(app: &App) -> bool {
    if app.installed == Some(false) {
        return false;
    }
    if !app.installed_paths.is_empty() {
        return app
            .installed_paths
            .iter()
            .all(|raw| fs::metadata(expand_path(raw)).is_ok());
    }
    app.installed == Some(true)
        && app.provenance.managed_by_apptrack
        && app.provenance.source == "flatpak"
}

pub fn presence_marker(app: &App) -> &'static str {
    let realized = exists_on_disk(app)
        || crate::nix_strategy::realization_state(app) == Some(true);
    if matches!(
        (crate::nix_strategy::declaration_state(app), crate::nix_strategy::realization_state(app)),
        (Ok(Some(declared)), Some(nix_realized)) if declared != nix_realized
    ) {
        "iP"
    } else if realized {
        // `!!`: installed, but the latest launch check on this NixOS generation failed.
        // Tray/bar apps legitimately have no window, so only real failures flag.
        match current_launch(app) {
            Some(run) if !matches!(run.verdict.as_str(), "renders" | "alive-no-window") => "!!",
            _ => "\\/",
        }
    } else if app.trial.as_ref().is_some_and(|t| t.would_run()) {
        // `[+`: not installed, but a throwaway trial install ran.
        "[+"
    } else {
        "[]"
    }
}

/// `(!)` beside a name: not installed, and every trial AppTrack ran (with the
/// activated and, if tried, the candidate nix-ld) failed to get it running.
pub fn cannot_install(app: &App) -> bool {
    let trials: Vec<_> = [&app.trial, &app.trial_candidate].into_iter().flatten().collect();
    !exists_on_disk(app) && !trials.is_empty() && trials.iter().all(|t| !t.would_run())
}

fn current_system() -> Option<String> {
    std::fs::read_link("/run/current-system").ok().map(|p| p.display().to_string())
}

/// The latest launch check's best run, if it was made on the running NixOS generation.
/// (The artifact hash is compared in the doctor report only; hashing AppImages per
/// frame would stall the map.)
pub fn current_launch(app: &App) -> Option<&crate::ledger::LaunchRun> {
    let check = app.launch_check.as_ref()?;
    (Some(&check.system) == current_system().as_ref()).then(|| check.best()).flatten()
}

fn sha256_file(path: &std::path::Path) -> Option<String> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(path).ok()?, &mut hash).ok()?;
    Some(format!("{:x}", hash.finalize()))
}

fn ago(unix: Option<i64>) -> String {
    let Some(at) = unix else { return "at an unrecorded time".into() };
    let days = (crate::update::timestamp() - at).max(0) / 86_400;
    match days {
        0 => "today".into(),
        1 => "yesterday".into(),
        n => format!("{n} days ago"),
    }
}

/// Launch-check and trial evidence, with whether it still applies.
pub fn runs_section(app: &App) -> String {
    let mut lines = Vec::new();
    if let Some(check) = &app.launch_check {
        let system = current_system();
        let stale_system = system.as_ref() != Some(&check.system);
        // Same identity rule as the launch check: the AppImage after appimage-run, else the program.
        let changed = check.artifact_sha256.as_ref().and_then(|expected| {
            let launch = app.launch.as_ref()?;
            let words: Vec<&String> = std::iter::once(&launch.program).chain(&launch.args).collect();
            let artifact = match words.iter().position(|w| w.ends_with("appimage-run")) {
                Some(at) => expand_path(words[at + 1..].iter().find(|w| !w.starts_with('-'))?),
                None => expand_path(&check.program),
            };
            Some(sha256_file(&artifact).as_ref() != Some(expected))
        });
        for run in &check.runs {
            lines.push(format!("launch check ({}) {}: {}", run.context, run.verdict, run.detail));
        }
        if let Some(fix) = &check.suggested_launch {
            lines.push(format!(
                "renders via {}: launch `{} {}` · apply with `apptrack {} launch-fix --apply`",
                fix.context,
                fix.program,
                fix.args.join(" "),
                app.name
            ));
        }
        lines.push(format!(
            "checked {}{}{}",
            ago(check.checked_at_unix),
            if stale_system { " · on an older NixOS generation: re-run" } else { " · this NixOS generation" },
            match changed {
                Some(true) => " · binary changed since: re-run",
                Some(false) => " · same binary",
                None => "",
            }
        ));
    }
    for (label, trial) in [("trial", &app.trial), ("trial with candidate nix-ld", &app.trial_candidate)] {
        let Some(trial) = trial else { continue };
        lines.push(format!(
            "{label} {} {}: {} ({}){}",
            trial.release.as_deref().unwrap_or(""),
            trial.verdict,
            trial.detail.lines().next().unwrap_or(""),
            ago(trial.tried_at_unix),
            match trial.gui {
                Some(true) if !app.launch.as_ref().is_some_and(|l| l.gui) => " · opens a window: GUI, not flagged GUI in this record",
                Some(true) => " · GUI",
                Some(false) => " · terminal",
                None => "",
            }
        ));
        if let Some(fix) = &trial.suggested_launch {
            lines.push(format!("  rendered only with launch `{fix}`; after installing, `apptrack {} launch-check` then `launch-fix --apply`", app.name));
        }
        if !trial.needs_libs.is_empty() {
            lines.push(format!("  needs from nix-ld: {}", trial.needs_libs.join(", ")));
            if !trial.needs_packages.is_empty() {
                lines.push(format!(
                    "  add to nix-ld: {} (`apptrack nix-ld-suggest` for the block)",
                    trial.needs_packages.iter().map(|p| format!("pkgs.{p}")).collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    // Self-sufficiency: what the installed executable asks of the system up front.
    // An app that links glibc and dlopens its display libraries needs nothing
    // outside itself; that is a virtue worth seeing, not just a runtime detail.
    let launched = app.launch.as_ref().map(|l| expand_path(&l.program));
    let installed: Vec<_> = app.installed_paths.iter().map(|p| expand_path(p)).filter(|p| p.is_file()).collect();
    // Describe what `o` runs (hatchzip's GUI, not its CLI) when that is installed.
    let target = installed.iter().find(|p| Some(*p) == launched.as_ref()).or(installed.first());
    if let Some(path) = target {
        if let Some((stack, needed)) = crate::runtime_probe::describe(&path) {
            lines.push(format!("stack: {stack} · links {needed} librar{} at startup", if needed == 1 { "y" } else { "ies" }));
        }
    }
    if lines.is_empty() {
        "not checked; `apptrack <app> launch-check` (installed) or `<app> trial` (not installed)".into()
    } else {
        lines.join("\n")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallVerdict {
    Ready,
    Review,
    Unavailable,
}

impl InstallVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready | Self::Review => "Installs",
            Self::Unavailable => "Not Installable by Apptrack",
        }
    }
}

pub struct InstallAssessment {
    pub verdict: InstallVerdict,
    pub reason: &'static str,
}

pub fn install_assessment(app: &App) -> InstallAssessment {
    use InstallVerdict::{Ready, Review, Unavailable};
    let Some(recipe) = &app.recipe else {
        return InstallAssessment { verdict: Unavailable, reason: "No reviewed AppTrack install recipe." };
    };
    if app.disposition == crate::ledger::Disposition::Archived {
        return InstallAssessment { verdict: Unavailable, reason: "Move this archived record to Considering before installing." };
    }
    // Measured evidence outranks the installer-shape heuristics below.
    if let Some(run) = current_launch(app) {
        return match run.verdict.as_str() {
            "renders" => InstallAssessment { verdict: Ready, reason: "Launch check renders on this NixOS generation; see Runs." },
            "alive-no-window" => InstallAssessment { verdict: Ready, reason: "Launch check: runs without a window (tray/bar); see Runs." },
            _ => InstallAssessment { verdict: Review, reason: "Launch check failed on this NixOS generation; see Runs for the cause." },
        };
    }
    if !exists_on_disk(app) {
        if let Some(trial) = &app.trial {
            return if trial.would_run() {
                InstallAssessment { verdict: Ready, reason: "Trial install ran (throwaway tree); see Runs." }
            } else {
                InstallAssessment { verdict: Review, reason: "Trial install did not run; see Runs for the cause." }
            };
        }
    }
    if matches!(recipe.installer.as_str(), "appimage" | "appimage-appdir") {
        return InstallAssessment { verdict: Review, reason: "AppImage needs a NixOS launch and bundled-library check." };
    }
    if recipe.source == "flatpak" {
        return InstallAssessment { verdict: Ready, reason: "Reviewed Flatpak install recipe." };
    }
    if app.launch.as_ref().map(|launch| launch.gui)
        .unwrap_or_else(|| app.tags.iter().any(|tag| tag == "gui"))
    {
        return InstallAssessment { verdict: Review, reason: "GUI binary needs a NixOS runtime-library and launch check." };
    }
    if matches!(recipe.source.as_str(), "cargo" | "bun") {
        return InstallAssessment { verdict: Ready, reason: "Reviewed local package install recipe." };
    }
    if recipe.asset.contains("musl") {
        return InstallAssessment { verdict: Ready, reason: "Reviewed musl x86_64 executable recipe." };
    }
    if recipe.asset.contains("gnu") {
        return InstallAssessment { verdict: Review, reason: "GNU-linked release may need nix-ld; launch is untested." };
    }
    if recipe.source == "github"
        && recipe.installer == "binary-copy"
        && app.tags.iter().any(|tag| matches!(tag.as_str(), "tui" | "cli"))
    {
        return InstallAssessment { verdict: Ready, reason: "Reviewed direct CLI/TUI executable recipe." };
    }
    InstallAssessment { verdict: Review, reason: "Native release needs a dependency and NixOS launch check." }
}

fn disk_label(app: &App) -> &'static str {
    match health(app) {
        "paths present" => "Present",
        "! present, marked absent" => "Present (ledger says absent)",
        "! check paths" => "Check paths",
        "not installed" => "Not present",
        "unverified" if exists_on_disk(app) || crate::nix_strategy::realization_state(app) == Some(true) => "Present",
        _ => "Unknown",
    }
}

pub fn report(app: &App, raw_record: &str) -> String {
    report_with_sections(app, raw_record, true, true)
}

pub fn report_with_sections(app: &App, raw_record: &str, source_open: bool, record_open: bool) -> String {
    let observations = observations(app);
    let removed_by_apptrack = app.installed == Some(false)
        && app.provenance.removed_at_unix.is_some();
    let nix_config_removed = app.provenance.source == "nix"
        && app.provenance.config_removed_at_unix.is_some()
        || app.installations.iter().any(|item| {
            item.source == "nix" && item.config_removed_at_unix.is_some()
        });
    let multi_install = if app.tags.iter().any(|tag| tag == "multi-install") {
        let sources = app
            .installations
            .iter()
            .map(|item| {
                let location = item.config_file.as_deref().map(|file| {
                    format!(
                        " @ {file}{}",
                        item.config_line.map(|line| format!(":{line}")).unwrap_or_default()
                    )
                }).unwrap_or_default();
                format!(
                    "{}{} {}{}{}",
                    item.source,
                    item.package.as_deref().map(|package| format!(":{package}")).unwrap_or_default(),
                    item.version.as_deref().unwrap_or("unknown"),
                    if item.preferred { " (selected)" } else { "" },
                    location,
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        format!("\nmulti-install: allowed · {sources}")
    } else {
        String::new()
    };
    let nix_realized = crate::nix_strategy::realization_state(app);
    let nix_declared = crate::nix_strategy::declaration_state(app);
    let nix_state = match (&nix_declared, nix_realized) {
        (Ok(Some(declared)), Some(realized)) => format!(
            "\nNix declaration: {} · realization: {}",
            if *declared { "present" } else { "absent" },
            if realized { "present" } else { "absent" },
        ),
        (Err(error), _) if app.provenance.source == "nix" || app.tags.iter().any(|tag| tag == "multi-install") => format!("\nNix declaration: unverified ({error})"),
        _ => String::new(),
    };
    let removal_authority = if removed_by_apptrack {
        "none (AppTrack-managed installation was removed)"
    } else if nix_config_removed {
        "none (exact Nix declaration was removed; realization remains human-controlled)"
    } else if matches!(nix_declared, Ok(Some(true))) {
        "exact Home Manager declaration is separately editable after confirmation"
    } else if app.provenance.managed_by_apptrack {
        "claimed in ledger; installer receipt must be verified before removal"
    } else {
        "none (imported/unmanaged)"
    };
    let suggested_action = if removed_by_apptrack {
        "none; archived managed installation was removed successfully"
    } else if nix_config_removed && nix_realized == Some(true) {
        "run your normal rebuild when ready; AppTrack will only observe whether realization converges"
    } else if nix_config_removed {
        "none; Nix declaration and recorded realization are absent"
    } else if app.tags.iter().any(|tag| tag == "multi-install") {
        "none; recovery-floor and current-overlay installations are expected"
    } else if health(app).starts_with('!') {
        "inspect the recorded paths and provenance; reinstall through the recorded source if needed"
    } else {
        "review unknown evidence; no automatic changes"
    };
    let source = if source_open {
        let recipe = app.recipe.as_ref().map(|recipe| match recipe.source.as_str() {
            "cargo" | "bun" => format!(
                "{} / {}\n  Package: {}\n  Binaries: {}\n  Root: {}",
                recipe.source,
                recipe.installer,
                recipe.package.as_deref().unwrap_or("unknown"),
                if recipe.bins.is_empty() { "unknown".into() } else { recipe.bins.join(", ") },
                recipe.root.as_deref().unwrap_or("default"),
            ),
            "flatpak" => format!(
                "flatpak / {}\n  Package: {}\n  Remote: {}",
                recipe.installer,
                recipe.package.as_deref().unwrap_or("unknown"),
                recipe.remote.as_deref().unwrap_or("default"),
            ),
            _ => format!(
                "{} / {}\n  Asset: {}\n  Destination: {}",
                recipe.source, recipe.installer, recipe.asset, recipe.destination,
            ),
        }).unwrap_or_else(|| "none".into());
        format!(
            "Source [open] (s collapse)\n  Recorded: {}\n  Repository: {}\n  Package: {}\n  Installer: {}\n  Config: {}{}{}\n  Recipe: {}\n  AppTrack removal authority: {}\n  Suggested action: {}",
            app.provenance.source,
            app.provenance.repo.as_deref().unwrap_or("unknown"),
            app.provenance.package.as_deref().unwrap_or("unknown"),
            app.provenance.installer.as_deref().unwrap_or("unknown"),
            app.provenance.config_file.as_deref().unwrap_or("not recorded"),
            app.provenance.config_line.map(|n| format!(":{n}")).unwrap_or_default(),
            nix_state,
            recipe,
            removal_authority,
            suggested_action,
        )
    } else {
        "Source [closed] (s expand)".into()
    };
    let ledger_record = if record_open {
        format!("Complete Ledger Record [open] (l collapse)\n{raw_record}")
    } else {
        "Complete Ledger Record [closed] (l expand)".into()
    };
    let observed_paths = if observations.is_empty() && removed_by_apptrack {
        "no installed paths recorded; AppTrack removal receipt says absent".into()
    } else if observations.is_empty() && app.installed == Some(false) {
        "no installed paths recorded; ledger says not installed".into()
    } else if observations.is_empty() {
        "no installed paths recorded; installation not verified".into()
    } else {
        observations.join("\n")
    };
    let assessment = install_assessment(app);
    format!(
        "App: {}\nOn Disk: {}\nStatus: {}\nledger installed: {}\neffective version: {}{}\noutcome: {}\nreview: {}\narchived because: {}\n\nPresent:\n{}\n\nInstall: {}\n{}\n\nRuns:\n{}\n\n{}\n\n{}",
        app.name,
        disk_label(app),
        match app.disposition {
            crate::ledger::Disposition::Using => "Using",
            crate::ledger::Disposition::Considering => "Considering",
            crate::ledger::Disposition::Archived => "Archived",
        },
        app.installed.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into()),
        effective_version(app),
        multi_install,
        app.outcome,
        if app.review.is_empty() { "not recorded" } else { &app.review },
        if !app.archived_because.is_empty() {
            &app.archived_because
        } else if app.disposition == crate::ledger::Disposition::Archived && !app.review.is_empty() {
            &app.review
        } else {
            "not recorded"
        },
        observed_paths,
        assessment.verdict.label(),
        assessment.reason,
        runs_section(app),
        source,
        ledger_record,
    )
}

#[cfg(test)]
mod run_evidence_tests {
    use super::*;
    use crate::ledger::{LaunchCheck, LaunchRun, Trial};

    fn app_with(path: &std::path::Path) -> App {
        let toml = format!(
            "[[apps]]\nidentity = \"x\"\nname = \"x\"\ncategory = \"c\"\ndisposition = \"considering\"\ninstalled_paths = [{path:?}]\n[apps.recipe]\nsource = \"github\"\nrepo = \"x/x\"\nasset = \"x\"\ninstaller = \"binary-copy\"\ndestination = {path:?}\n[apps.launch]\nprogram = {path:?}\nargs = []\ngui = true\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("l.toml");
        std::fs::write(&file, format!("schema_version = 1\n{toml}")).unwrap();
        crate::ledger::Ledger::open(&file).unwrap().apps.remove(0)
    }

    #[test]
    fn markers_follow_current_launch_checks_and_trials() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("tool");
        std::fs::write(&installed, b"bin").unwrap();
        let system = current_system().unwrap_or_default();
        let check = |verdict: &str, system: &str| LaunchCheck {
            system: system.into(),
            runs: vec![LaunchRun { context: "nix-ld".into(), verdict: verdict.into(), detail: String::new() }],
            ..Default::default()
        };
        let mut app = app_with(&installed);
        assert_eq!(presence_marker(&app), "\\/");
        app.launch_check = Some(check("failed", &system));
        if !system.is_empty() {
            assert_eq!(presence_marker(&app), "!!");
            assert_eq!(install_assessment(&app).verdict, InstallVerdict::Review);
        }
        app.launch_check = Some(check("failed", "/nix/store/older-generation"));
        assert_eq!(presence_marker(&app), "\\/", "a check from another generation is stale, not a verdict");
        app.launch_check = Some(check("alive-no-window", &system));
        assert_eq!(presence_marker(&app), "\\/");

        let mut absent = app_with(&dir.path().join("missing"));
        assert_eq!(presence_marker(&absent), "[]");
        absent.trial = Some(Trial { verdict: "renders".into(), ..Default::default() });
        assert_eq!(presence_marker(&absent), "[+");
        absent.trial = Some(Trial { verdict: "recipe-broken".into(), ..Default::default() });
        assert_eq!(presence_marker(&absent), "[]");
        assert!(runs_section(&absent).contains("recipe-broken"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;

    #[test]
    fn install_verdict_separates_clear_recipes_runtime_review_and_missing_recipes() -> anyhow::Result<()> {
        let mut app: App = toml::from_str(
            "identity = 'name:tool'\nname = 'tool'\ncategory = 'Tools'\ndisposition = 'considering'\n",
        )?;
        app.tags = vec!["tui".into()];
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Unavailable);
        app.recipe = Some(crate::update::Recipe {
            source: "github".into(), installer: "binary-copy".into(), asset: "tool-linux-amd64".into(),
            ..Default::default()
        });
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Ready);
        app.recipe.as_mut().unwrap().installer = "appimage".into();
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Review);
        app.recipe.as_mut().unwrap().installer = "tar.gz".into();
        app.recipe.as_mut().unwrap().asset = "tool-x86_64-unknown-linux-gnu.tar.gz".into();
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Review);
        app.recipe.as_mut().unwrap().asset = "tool-x86_64-unknown-linux-musl.tar.gz".into();
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Ready);
        app.tags = vec!["gui".into()];
        app.recipe.as_mut().unwrap().source = "cargo".into();
        app.recipe.as_mut().unwrap().installer = "cargo-install".into();
        app.launch = Some(crate::ledger::Launch { program: "tool".into(), args: vec![], gui: false });
        assert_eq!(install_assessment(&app).verdict, InstallVerdict::Ready);
        Ok(())
    }

    #[test]
    fn detail_report_uses_short_labels_and_closed_source_and_record() -> anyhow::Result<()> {
        let app: App = toml::from_str(
            "identity = 'name:tool'\nname = 'tool'\ncategory = 'Tools'\ndisposition = 'considering'\n",
        )?;
        let raw = "hidden ledger evidence";
        let closed = report_with_sections(&app, raw, false, false);
        assert!(closed.contains("On Disk: Unknown\nStatus: Considering"));
        assert!(closed.contains("\nPresent:\n"));
        assert!(closed.contains("Install: Not Installable by Apptrack"));
        assert!(closed.contains("Source [closed]"));
        assert!(closed.contains("Complete Ledger Record [closed]"));
        assert!(!closed.contains(raw));
        assert!(report_with_sections(&app, raw, true, true).contains(raw));
        Ok(())
    }

    #[test]
    fn disk_presence_requires_observed_paths_or_a_managed_flatpak_receipt() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let present = dir.path().join("present");
        fs::write(&present, "ok")?;
        let missing = dir.path().join("missing");
        let ledger_path = dir.path().join("ledger.toml");
        fs::write(
            &ledger_path,
            format!(
                r#"schema_version = 1
[[apps]]
identity = "name:present"
name = "present"
category = "Tools"
disposition = "using"
installed_paths = [{present:?}]
[[apps]]
identity = "name:missing"
name = "missing"
category = "Tools"
disposition = "using"
installed_paths = [{missing:?}]
[[apps]]
identity = "flatpak:managed"
name = "managed"
category = "Tools"
disposition = "using"
installed = true
[apps.provenance]
source = "flatpak"
managed_by_apptrack = true
"#,
                present = present.to_string_lossy(),
                missing = missing.to_string_lossy(),
            ),
        )?;
        let ledger = Ledger::open(&ledger_path)?;
        assert!(exists_on_disk(&ledger.apps[0]));
        assert!(!exists_on_disk(&ledger.apps[1]));
        assert!(exists_on_disk(&ledger.apps[2]));
        Ok(())
    }

    #[test]
    fn completed_removal_is_not_reported_as_imported_or_unverified() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ledger_path = dir.path().join("ledger.toml");
        fs::write(
            &ledger_path,
            r#"schema_version = 1
[[apps]]
identity = "cargo:tool"
name = "tool"
category = "Tools"
disposition = "archived"
installed = false
installed_paths = []
archived_because = "done"
[apps.provenance]
source = "cargo"
installer = "cargo-install"
package = "tool"
managed_by_apptrack = false
removed_at_unix = 123
"#,
        )?;
        let ledger = Ledger::open(&ledger_path)?;
        let report = report(&ledger.apps[0], &ledger.record(0));
        assert!(report.contains("AppTrack removal receipt says absent"));
        assert!(report.contains("none (AppTrack-managed installation was removed)"));
        assert!(report.contains("removed successfully"));
        assert!(!report.contains("imported/unmanaged"));
        Ok(())
    }

    #[test]
    fn multi_install_uses_highest_numeric_version_without_flagging_older_sources() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ledger_path = dir.path().join("ledger.toml");
        fs::write(
            &ledger_path,
            r#"schema_version = 1
[[apps]]
identity = "name:agent"
name = "agent"
category = "Tools"
tags = ["multi-install"]
disposition = "using"
version = "2.1.266"
[apps.provenance]
source = "nix"
[[apps.installations]]
source = "nix"
version = "2.1.266"
[[apps.installations]]
source = "bun"
version = "2.1.273"
preferred = true
"#,
        )?;
        let ledger = Ledger::open(&ledger_path)?;
        assert_eq!(effective_version(&ledger.apps[0]), "2.1.273");
        let report = report(&ledger.apps[0], &ledger.record(0));
        assert!(report.contains("multi-install: allowed"));
        assert!(report.contains("effective version: 2.1.273"));
        Ok(())
    }
}
