//! Which nixpkgs attribute ships a missing shared library? Answered by nix-index's
//! `nix-locate` against John's indexed database, so a `needs_libs` receipt turns
//! into "add `pkgs.libgbm`" without anyone mapping sonames by hand.
//!
//! Verified against the hand-made mappings of 2026-12-10: libgbm.so.1 → libgbm.out,
//! libgssapi_krb5.so.2 → krb5.lib (the library lives in the `lib` output),
//! libgstallocators-1.0.so.0 → gst_all_1.gst-plugins-base.out, libQt6Qml.so.6 →
//! kdePackages.qtdeclarative.out. Without nix-locate (or its database) every lookup
//! is simply empty: hints are help, never a requirement.
use std::{
    collections::BTreeMap,
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
};

fn cache() -> &'static Mutex<BTreeMap<String, Vec<String>>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, Vec<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The output stays named, `.out` included: `out` is not always the default
/// (gstreamer's default is `bin`, so plain `gst_all_1.gstreamer` would link no
/// libraries), and `krb5.lib` must say `lib`. `pkg.out` is always correct.
pub(crate) fn attribute(line: &str) -> Option<String> {
    let attr = line.trim();
    if attr.is_empty() || attr.contains(char::is_whitespace) {
        return None;
    }
    Some(attr.to_string())
}

/// Candidate attributes for one soname, best first (nix-locate's order, with
/// headless/minimal variants like `graphviz-nox` after the plain package).
pub fn packages_for(soname: &str) -> Vec<String> {
    if soname.is_empty() || !soname.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)) {
        return vec![];
    }
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(soname).cloned()) {
        return hit;
    }
    let found = Command::new("nix-locate")
        .args(["--minimal", "--at-root", "--whole-name", &format!("/lib/{soname}")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            let mut attrs: Vec<String> = String::from_utf8_lossy(&o.stdout).lines().filter_map(attribute).collect();
            attrs.dedup();
            attrs.sort_by_key(|a| (a.contains("-nox") || a.contains("minimal") || a.contains("headless"), a.len()));
            attrs
        })
        .unwrap_or_default();
    if let Ok(mut c) = cache().lock() {
        c.insert(soname.to_string(), found.clone());
    }
    found
}

/// "pkgs.libgbm" for a soname, if nix-locate knows one.
pub fn hint(soname: &str) -> Option<String> {
    packages_for(soname).into_iter().next().map(|a| format!("pkgs.{a}"))
}

/// A "missing library X" detail, extended with the package that ships X.
pub fn annotate(detail: &str) -> String {
    let Some(rest) = detail.split("missing library ").nth(1) else { return detail.to_string() };
    let soname = rest.split([' ', ')', ',']).next().unwrap_or("");
    match hint(soname) {
        Some(package) if !detail.contains(&package) => format!("{detail} → add {package} to nix-ld"),
        _ => detail.to_string(),
    }
}

/// Is this soname already in the activated nix-ld directory?
pub fn in_activated_nix_ld(soname: &str) -> bool {
    std::path::Path::new("/run/current-system/sw/share/nix-ld/lib").join(soname).exists()
}

/// A paste-ready `programs.nix-ld.libraries` block: every library a non-archived
/// app's trials or launch checks found missing, minus what the activated nix-ld
/// already has, grouped by the nixpkgs attribute that ships it, each line naming
/// the apps it would help. Read-only.
pub fn suggest(ledger: &crate::ledger::Ledger) -> String {
    let mut wanted: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for app in &ledger.apps {
        if app.disposition == crate::ledger::Disposition::Archived {
            continue;
        }
        let mut sonames: Vec<String> = [&app.trial, &app.trial_candidate].into_iter().flatten().flat_map(|t| t.needs_libs.clone()).collect();
        for run in app.launch_check.iter().flat_map(|c| &c.runs) {
            if let Some(rest) = run.detail.split("missing library ").nth(1) {
                sonames.push(rest.split([' ', ')', ',']).next().unwrap_or("").to_string());
            }
        }
        for soname in sonames.into_iter().filter(|s| !s.is_empty() && !in_activated_nix_ld(s)) {
            wanted.entry(soname).or_default().insert(app.name.clone());
        }
    }
    if wanted.is_empty() {
        return "Nothing to add: every library a trial or launch check found missing is already in the activated nix-ld.".into();
    }
    let mut by_package: BTreeMap<String, (Vec<String>, std::collections::BTreeSet<String>)> = BTreeMap::new();
    let mut unmatched = Vec::new();
    for (soname, apps) in &wanted {
        match packages_for(soname).into_iter().next() {
            Some(package) => {
                let entry = by_package.entry(package).or_default();
                entry.0.push(soname.clone());
                entry.1.extend(apps.iter().cloned());
            }
            None => unmatched.push(format!("{soname} ({})", apps.iter().cloned().collect::<Vec<_>>().join(", "))),
        }
    }
    let mut out = String::from("# Add to programs.nix-ld.libraries (~/repos/config/modules/nix-ld.nix):\n");
    for (package, (sonames, apps)) in &by_package {
        out.push_str(&format!(
            "{package} # {} · {}\n",
            sonames.join(", "),
            apps.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !unmatched.is_empty() {
        out.push_str(&format!("\n# No nixpkgs attribute ships these (bundled or private libraries):\n# {}\n", unmatched.join("\n# ")));
    }
    out.push_str("\n# AppImages do not read nix-ld; their libraries go in appimage-run's extraPkgs.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs_stay_named_because_out_is_not_always_the_default() {
        assert_eq!(attribute("gst_all_1.gstreamer.out").as_deref(), Some("gst_all_1.gstreamer.out"), "default output is bin");
        assert_eq!(attribute("krb5.lib").as_deref(), Some("krb5.lib"));
        assert_eq!(attribute("libgbm.out").as_deref(), Some("libgbm.out"));
        assert_eq!(attribute("  "), None);
        assert!(packages_for("bad name; rm -rf").is_empty(), "unsafe sonames never reach a command");
    }
}
