//! `nix-archive EXPORT.json`: record John's config-cleanup "archive" decisions in the
//! ledger after tools/config-archive.ts removed the declarations. Each record gets
//! disposition archived, a reason, and its search.nixos.org link (`nixos_search`) —
//! the key tools/flownotes-archive.ts copies into flownotes so the package warns
//! wherever it turns up again. A package with no record gets a new [[inbox.nix]].
use crate::goals::key;
use crate::ledger::Ledger;
use anyhow::{Context, Result};
use serde::Deserialize;
use toml_edit::{Item, Table, value};

#[derive(Deserialize)]
struct Export {
    exported: String,
    decisions: Vec<Decision>,
}
#[derive(Deserialize)]
struct Decision {
    pkg: String,
    expr: String,
    at: String,
    url: String,
    group: String,
    decision: String,
}

pub fn archive(ledger: &mut Ledger, json: &str, skip: &[String]) -> Result<String> {
    let export: Export = serde_json::from_str(json).context("Not an apptrack-config-cleanup.json export")?;
    let day = export.exported.get(..10).unwrap_or("").to_string();
    let mut doc = ledger.document();
    if doc.get("inbox").is_none() { doc["inbox"] = Item::Table(Table::new()); }
    if doc["inbox"].get("nix").is_none() {
        doc["inbox"]["nix"] = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let (mut archived, mut created, mut already) = (0, 0, 0);
    for d in export.decisions.iter().filter(|d| d.decision == "archive" && !skip.contains(&d.pkg)) {
        let reason = format!("Config cleanup {day}: {}", d.group.to_lowercase());
        let wanted = [key(&d.expr), key(&d.pkg)];
        let rows = doc["inbox"]["nix"].as_array_of_tables_mut().context("inbox.nix must be [[inbox.nix]] tables")?;
        let found = rows.iter_mut().find(|t| {
            ["package", "config_expression", "name"].iter()
                .filter_map(|k| t.get(k).and_then(Item::as_str))
                .any(|v| wanted.contains(&key(v)))
        });
        let table = match found {
            Some(t) => t,
            None => {
                let mut t = Table::new();
                t["name"] = value(&d.pkg);
                t["package"] = value(&d.expr);
                t["config_file"] = value(format!("~/repos/config/{}", d.at.split(':').next().unwrap_or("")));
                rows.push(t);
                created += 1;
                rows.iter_mut().last().unwrap()
            }
        };
        if table.get("disposition").and_then(Item::as_str) == Some("archived") { already += 1; continue; }
        table["disposition"] = value("archived");
        table["archived_because"] = value(&reason);
        table["archived_on"] = value(&day);
        table["nixos_search"] = value(&d.url);
        archived += 1;
    }
    ledger.save(doc)?;
    Ok(format!("{archived} archived ({created} new inbox.nix records), {already} already archived"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn archives_existing_and_creates_missing_records_keeping_comments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.toml");
        fs::write(&path, "schema_version = 1\n[inbox]\n# keep me\n[[inbox.nix]]\nname = 'CudaText'\npackage = 'pkgs.unstable.cudatext-gtk'\ndisposition = 'using'\n")?;
        let mut ledger = Ledger::open(&path)?;
        let json = r#"{"exported":"2026-12-15T15:10:31Z","decisions":[
          {"pkg":"cudatext-gtk","expr":"pkgs.unstable.cudatext-gtk","at":"home/gui-apps.nix:46","url":"https://search.nixos.org/packages?channel=unstable&query=cudatext-gtk","group":"Untried rival","decision":"archive"},
          {"pkg":"featherpad","expr":"pkgs.unstable.featherpad","at":"home/gui-apps.nix:49","url":"https://search.nixos.org/packages?channel=unstable&query=featherpad","group":"No goal slot","decision":"archive"},
          {"pkg":"gram","expr":"pkgs.unstable.gram","at":"home/gui-apps.nix:42","url":"u","group":"x","decision":"archive"},
          {"pkg":"ripgrep","expr":"ripgrep","at":"home/cli-tools.nix:1","url":"u","group":"x","decision":"keep"}]}"#;
        let report = archive(&mut ledger, json, &["gram".into()])?;
        assert_eq!(report, "2 archived (1 new inbox.nix records), 0 already archived");
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("# keep me"));
        assert!(text.contains("nixos_search = \"https://search.nixos.org/packages?channel=unstable&query=cudatext-gtk\""), "{text}");
        assert!(text.contains("name = \"featherpad\""));
        assert!(!text.contains("gram"));
        assert!(archive(&mut Ledger::open(&path)?, json, &["gram".into()])?.ends_with("2 already archived"));
        Ok(())
    }
}
