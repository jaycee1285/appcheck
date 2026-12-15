//! Goal slots: a job John needs done, per surface (`<goal>:<gui|tui>`).
//! The point is the alternatives list — when an app bothers him, what else fills
//! that slot and how did each one fare. Marks live on the record itself:
//!
//!   [apps.goals]                     (or [inbox.nix.goals])
//!   "file-manager:tui" = { light = 3, because = "fights my keybinds" }
//!
//! light: 1 green, 2 yellow, 3 red — how much it bothers him; absent = untried.
//! `current` marks the one in use; at most one per slot. Per slot, not per app,
//! because an app can be a fine editor and a hated IDE at once.
use crate::ledger::{Ledger, normalize_identity};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value, value};

#[derive(Clone, Debug, PartialEq)]
pub struct Goal {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Holder {
    App(usize),
    Nix(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub holder: Holder,
    pub goal: String,
    pub surface: String,
    pub name: String,
    pub description: String,
    pub light: Option<u8>,
    pub current: bool,
    pub because: String,
}

impl Member {
    pub fn slot(&self) -> String {
        format!("{}:{}", self.goal, self.surface)
    }
    /// What to look at next: current, then untried, then green → red.
    pub fn rank(&self) -> (u8, u8) {
        (!self.current as u8, self.light.unwrap_or(0))
    }
}

fn rows_mut<'a>(doc: &'a mut DocumentMut, holder: Holder) -> Option<&'a mut Table> {
    match holder {
        Holder::App(i) => doc.get_mut("apps")?.as_array_of_tables_mut()?.get_mut(i),
        Holder::Nix(i) => doc.get_mut("inbox")?.get_mut("nix")?.as_array_of_tables_mut()?.get_mut(i),
    }
}

fn text(table: &Table, key: &str) -> String {
    table.get(key).and_then(Item::as_str).unwrap_or("").to_string()
}

fn members_of(table: &Table, holder: Holder, out: &mut Vec<Member>) {
    let Some(goals) = table.get("goals") else { return };
    let entries: Vec<(String, Option<u8>, bool, String)> = match goals {
        Item::Table(t) => t.iter().map(|(slot, item)| {
            let get = |k: &str| item.get(k);
            (
                slot.to_string(),
                get("light").and_then(Item::as_integer).and_then(|n| u8::try_from(n).ok()).filter(|n| (1..=3).contains(n)),
                get("current").and_then(Item::as_bool).unwrap_or(false),
                get("because").and_then(Item::as_str).unwrap_or("").to_string(),
            )
        }).collect(),
        Item::Value(Value::InlineTable(t)) => t.iter().map(|(slot, v)| {
            let get = |k: &str| v.as_inline_table().and_then(|t| t.get(k));
            (
                slot.to_string(),
                get("light").and_then(Value::as_integer).and_then(|n| u8::try_from(n).ok()).filter(|n| (1..=3).contains(n)),
                get("current").and_then(Value::as_bool).unwrap_or(false),
                get("because").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        }).collect(),
        _ => return,
    };
    for (slot, light, current, because) in entries {
        let Some((goal, surface)) = slot.split_once(':') else { continue };
        out.push(Member {
            holder, goal: goal.into(), surface: surface.into(),
            name: text(table, "name"), description: text(table, "description"),
            light, current, because,
        });
    }
}

impl Ledger {
    /// `[[goals]]` in file order, plus any slot id used on a record but never declared.
    pub fn goals(&self) -> (Vec<Goal>, Vec<Member>) {
        let doc = self.document();
        let mut goals: Vec<Goal> = doc.get("goals").and_then(Item::as_array_of_tables)
            .map(|rows| rows.iter().filter_map(|t| {
                let id = t.get("id")?.as_str()?.to_string();
                let name = t.get("name").and_then(Item::as_str).unwrap_or(&id).to_string();
                Some(Goal { id, name })
            }).collect())
            .unwrap_or_default();
        let mut members = Vec::new();
        if let Some(rows) = doc.get("apps").and_then(Item::as_array_of_tables) {
            for (i, t) in rows.iter().enumerate() { members_of(t, Holder::App(i), &mut members); }
        }
        if let Some(rows) = doc.get("inbox").and_then(|i| i.get("nix")).and_then(Item::as_array_of_tables) {
            for (i, t) in rows.iter().enumerate() { members_of(t, Holder::Nix(i), &mut members); }
        }
        for m in &members {
            if !goals.iter().any(|g| g.id == m.goal) {
                goals.push(Goal { id: m.goal.clone(), name: m.goal.clone() });
            }
        }
        (goals, members)
    }

    /// Set one slot's mark. `current = true` clears it on every other holder of the slot.
    pub fn mark_goal(&mut self, holder: Holder, slot: &str, light: Option<u8>, current: bool, because: &str) -> Result<()> {
        let mut doc = self.document();
        if current {
            let (_, members) = self.goals();
            for m in members.iter().filter(|m| m.slot() == slot && m.current && m.holder != holder) {
                let entry = slot_entry(&mut doc, m.holder, slot)?;
                entry.remove("current");
            }
        }
        let entry = slot_entry(&mut doc, holder, slot)?;
        match light {
            Some(n) => { entry.insert("light", Value::from(n as i64)); }
            None => { entry.remove("light"); }
        }
        if current { entry.insert("current", Value::from(true)); } else { entry.remove("current"); }
        if because.trim().is_empty() { entry.remove("because"); } else { entry.insert("because", Value::from(because.trim())); }
        self.save(doc)
    }
}

/// The inline table for one slot on one record, created if missing.
fn slot_entry<'a>(doc: &'a mut DocumentMut, holder: Holder, slot: &str) -> Result<&'a mut InlineTable> {
    let table = rows_mut(doc, holder).context("Goal record no longer exists; reload")?;
    if table.get("goals").is_none() {
        let mut goals = Table::new();
        goals.set_implicit(false);
        table.insert("goals", Item::Table(goals));
    }
    let goals = table.get_mut("goals").and_then(Item::as_table_like_mut).context("`goals` must be a table")?;
    if goals.get(slot).is_none() {
        goals.insert(slot, value(InlineTable::new()));
    }
    goals.get_mut(slot).and_then(Item::as_value_mut).and_then(Value::as_inline_table_mut)
        .with_context(|| format!("goals.\"{slot}\" must be an inline table"))
}

// ── Import from the review page's apptrack-goals.json ───────────────────────

#[derive(Deserialize)]
struct Export {
    goals: Vec<ExportGoal>,
    assign: Vec<ExportAssign>,
}
#[derive(Deserialize)]
struct ExportGoal { id: String, name: String }
#[derive(Deserialize)]
struct ExportAssign {
    identity: String,
    name: String,
    source: String,
    slot: String,
    role: String,
    #[serde(default)]
    why: String,
}

pub(crate) fn key(s: &str) -> String {
    let s = normalize_identity(s).to_lowercase();
    s.strip_prefix("pkgs.").map(str::to_string).unwrap_or(s)
}

/// Fold an export in: declare goals, mark slots. Existing marks win — a second
/// import never overwrites a light John set in the TUI. Returns a report.
pub fn import(ledger: &mut Ledger, json: &str) -> Result<String> {
    let export: Export = serde_json::from_str(json).context("Not an apptrack-goals.json export")?;
    let mut doc = ledger.document();

    // Index records by every identity-like field.
    let mut apps: HashMap<String, Holder> = HashMap::new();
    let mut nix: HashMap<String, Holder> = HashMap::new();
    if let Some(rows) = doc.get("apps").and_then(Item::as_array_of_tables) {
        for (i, t) in rows.iter().enumerate() {
            for k in ["identity", "name"] { if !text(t, k).is_empty() { apps.entry(key(&text(t, k))).or_insert(Holder::App(i)); } }
        }
    }
    if let Some(rows) = doc.get("inbox").and_then(|i| i.get("nix")).and_then(Item::as_array_of_tables) {
        for (i, t) in rows.iter().enumerate() {
            for k in ["identity", "repo", "package", "config_expression", "name"] {
                if !text(t, k).is_empty() { nix.entry(key(&text(t, k))).or_insert(Holder::Nix(i)); }
            }
        }
    }

    // Declare goals not yet in [[goals]].
    if doc.get("goals").is_none() {
        doc["goals"] = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let declared = doc["goals"].as_array_of_tables_mut().context("`goals` must be [[goals]] tables")?;
    let mut added_goals = 0;
    for g in &export.goals {
        if declared.iter().any(|t| t.get("id").and_then(Item::as_str) == Some(g.id.as_str())) { continue; }
        let mut t = Table::new();
        t["id"] = value(&g.id);
        t["name"] = value(&g.name);
        declared.push(t);
        added_goals += 1;
    }

    let (mut marked, mut kept, mut missing) = (0, 0, Vec::new());
    for a in &export.assign {
        let index = if a.source == "inbox.nix" { &nix } else { &apps };
        let Some(&holder) = index.get(&key(&a.identity)).or_else(|| index.get(&key(&a.name))) else {
            missing.push(format!("{} ({}, {})", a.name, a.source, a.slot));
            continue;
        };
        if !a.slot.contains(':') { bail!("Slot {:?} for {} has no surface", a.slot, a.name); }
        // A slot already on the record is John's, even an empty (untried) one.
        let exists = rows_mut(&mut doc, holder)
            .and_then(|t| t.get("goals")).and_then(|g| g.get(&a.slot)).is_some();
        if exists { kept += 1; continue; }
        let entry = slot_entry(&mut doc, holder, &a.slot)?;
        match a.role.as_str() {
            "current" => { entry.insert("current", Value::from(true)); }
            // Yellow, not red: an archive reason is often "otherwise good" or
            // "keep in back of mind". Red is John's call, made in the TUI.
            "rejected" => {
                entry.insert("light", Value::from(2));
                if !a.why.trim().is_empty() { entry.insert("because", Value::from(a.why.trim())); }
            }
            _ => {}
        }
        marked += 1;
    }
    ledger.save(doc)?;
    let mut report = format!(
        "Goals: {added_goals} declared, {marked} slots marked, {kept} already marked (left alone), {} unmatched",
        missing.len()
    );
    for m in &missing { report.push_str(&format!("\n  unmatched: {m}")); }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FIXTURE: &str = "schema_version = 1\n\n[[apps]]\nidentity = 'https://github.com/o/yazi'\nname = 'yazi'\ncategory = 'Files'\ndisposition = 'archived'\n# keep me\n\n[[apps]]\nidentity = 'name:thunar'\nname = 'thunar'\ncategory = 'Files'\ndisposition = 'using'\n\n[inbox]\n\n[[inbox.nix]]\nname = 'nnn'\npackage = 'nnn'\ndisposition = 'using'\n";

    fn ledger(text: &str) -> Result<(tempfile::TempDir, Ledger)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.toml");
        fs::write(&path, text)?;
        Ok((dir, Ledger::open(&path)?))
    }

    #[test]
    fn import_marks_slots_across_apps_and_nix_inbox_and_keeps_comments() -> Result<()> {
        let (_d, mut l) = ledger(FIXTURE)?;
        let json = r#"{"goals":[{"id":"file-manager","name":"File manager"}],"assign":[
            {"identity":"https://github.com/O/yazi","name":"yazi","source":"apps","slot":"file-manager:tui","role":"rejected","why":"too clever"},
            {"identity":"name:thunar","name":"thunar","source":"apps","slot":"file-manager:gui","role":"current"},
            {"identity":"pkgs.nnn","name":"nnn","source":"inbox.nix","slot":"file-manager:tui","role":"candidate"},
            {"identity":"ghost","name":"ghost","source":"apps","slot":"file-manager:tui","role":"candidate"}]}"#;
        let report = import(&mut l, json)?;
        assert!(report.contains("1 declared, 3 slots marked"), "{report}");
        assert!(report.contains("unmatched: ghost"), "{report}");
        let text = fs::read_to_string(&l.path)?;
        assert!(text.contains("# keep me"));
        let l = Ledger::open(&l.path)?;
        let (goals, members) = l.goals();
        assert_eq!(goals, vec![Goal { id: "file-manager".into(), name: "File manager".into() }]);
        let yazi = members.iter().find(|m| m.name == "yazi").unwrap();
        assert_eq!((yazi.light, yazi.because.as_str()), (Some(2), "too clever"));
        assert!(members.iter().find(|m| m.name == "thunar").unwrap().current);
        let nnn = members.iter().find(|m| m.name == "nnn").unwrap();
        assert_eq!((nnn.holder, nnn.light, nnn.current), (Holder::Nix(0), None, false));
        Ok(())
    }

    #[test]
    fn reimport_never_overwrites_a_mark() -> Result<()> {
        let (_d, mut l) = ledger(FIXTURE)?;
        l.mark_goal(Holder::App(0), "file-manager:tui", Some(1), false, "grew on me")?;
        l.mark_goal(Holder::App(1), "file-manager:tui", None, false, "")?; // reset to untried
        let json = r#"{"goals":[],"assign":[{"identity":"https://github.com/o/yazi","name":"yazi","source":"apps","slot":"file-manager:tui","role":"rejected","why":"x"},
            {"identity":"name:thunar","name":"thunar","source":"apps","slot":"file-manager:tui","role":"rejected","why":"x"}]}"#;
        assert!(import(&mut l, json)?.contains("0 slots marked, 2 already marked"));
        let (_, m) = Ledger::open(&l.path)?.goals();
        assert_eq!((m[0].light, m[0].because.as_str()), (Some(1), "grew on me"));
        assert_eq!(m[1].light, None, "an untried reset survives re-import");
        Ok(())
    }

    #[test]
    fn current_is_unique_per_slot() -> Result<()> {
        let (_d, mut l) = ledger(FIXTURE)?;
        l.mark_goal(Holder::App(0), "file-manager:gui", None, true, "")?;
        l.mark_goal(Holder::App(1), "file-manager:gui", Some(2), true, "slow thumbnails")?;
        let (_, m) = Ledger::open(&l.path)?.goals();
        let current: Vec<_> = m.iter().filter(|m| m.current).map(|m| m.name.as_str()).collect();
        assert_eq!(current, vec!["thunar"]);
        assert_eq!(m.iter().find(|m| m.name == "yazi").unwrap().light, None);
        Ok(())
    }
}
