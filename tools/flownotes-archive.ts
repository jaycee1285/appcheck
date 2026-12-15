// Why: an app John archived in AppTrack should warn him in flownoter the next time its
// GitHub repo or nixos search page turns up. flownoter chips any URL found in any
// flownotes archive.json, so this copies archived ledger URLs into one (never deletes).
// Usage: bun tools/flownotes-archive.ts [--apply]   (dry run without --apply)
import { existsSync, readFileSync, writeFileSync, renameSync, readdirSync, mkdirSync } from "node:fs";
import { join, dirname, basename } from "node:path";

const HOME = process.env.HOME!;
const LEDGER = process.env.APPTRACK_FILE ?? join(HOME, "syncthing/apptrack/apptrack.toml");
const FLOW = join(HOME, "syncthing/flownotes");
const MAP = JSON.parse(readFileSync(join(HOME, "syncthing/apptrack/goal-nodes.json"), "utf8"));
const apply = process.argv.includes("--apply");

// Same-link test: port of flownoter's normalizeUrl (src/lib/linkstates.svelte.ts).
const TRACKING = new Set(["utm_source", "utm_medium", "utm_campaign", "utm_term", "utm_content", "utm_id", "gclid", "fbclid", "msclkid", "mc_cid", "mc_eid", "igshid", "ref", "ref_src"]);
const enc = (s: string) => [...s].map((ch) => /[A-Za-z0-9\-._~]/.test(ch) ? ch : [...new TextEncoder().encode(ch)].map((b) => "%" + b.toString(16).toUpperCase().padStart(2, "0")).join("")).join("");
function normalizeUrl(raw: string): string {
  try {
    const u = new URL(raw.trim());
    if (u.protocol !== "http:" && u.protocol !== "https:") return raw;
    let host = u.hostname.toLowerCase();
    while (host.endsWith(".")) host = host.slice(0, -1);
    if (host.startsWith("www.")) host = host.slice(4);
    const port = (u.protocol === "http:" && u.port === "80") || (u.protocol === "https:" && u.port === "443") ? "" : u.port;
    const pairs: [string, string][] = [];
    u.searchParams.forEach((v, k) => { if (!TRACKING.has(k.toLowerCase())) pairs.push([k, v]); });
    pairs.sort((a, b) => (a[0] === b[0] ? (a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0) : a[0] < b[0] ? -1 : 1));
    const q = pairs.map(([k, v]) => `${enc(k)}=${enc(v)}`).join("&");
    let p = u.pathname || "/";
    if (p.length > 1 && p.endsWith("/")) p = p.slice(0, -1);
    return `${u.protocol}//${host}${port ? ":" + port : ""}${p}${q ? "?" + q : ""}`;
  } catch { return raw; }
}

// Every URL already archived anywhere in flownotes.
const archived = new Set<string>();
(function walk(dir: string) {
  for (const d of readdirSync(dir, { withFileTypes: true })) {
    const name = d.name;
    if (name.startsWith(".")) continue;
    const path = join(dir, name);
    if (d.isDirectory()) walk(path);
    else if (name === "archive.json" || name === "links.json") {
      try {
        for (const e of JSON.parse(readFileSync(path, "utf8")).entries ?? [])
          if (e.url && (name === "archive.json" || e.state === "archived")) archived.add(normalizeUrl(e.url));
      } catch (err) { console.error(`skip unreadable ${path}: ${err}`); }
    }
  }
})(FLOW);

const nodeOf = (goal?: string) =>
  Object.entries(MAP.nodes as Record<string, string[]>).find(([, goals]) => goal && goals.includes(goal))?.[0] ?? MAP.fallback;

const ledger = (await import(LEDGER)).default as any;
const records = [...(ledger.apps ?? []), ...(ledger.inbox?.nix ?? [])].filter((r) => r.disposition === "archived");
const today = new Date().toISOString().slice(0, 10);
const plan = new Map<string, any[]>();
let already = 0;
for (const r of records) {
  const urls = [r.identity, r.repo, r.nixos_search].filter((u) => typeof u === "string" && /^https?:\/\//.test(u));
  const goal = Object.keys(r.goals ?? {})[0]?.split(":")[0];
  const node = nodeOf(goal);
  for (const url of new Set(urls.map(normalizeUrl))) {
    if (archived.has(url)) { already++; continue; }
    archived.add(url);
    const reason = (r.archived_because || r.review || "").trim();
    const entry = {
      id: `apptrack-${String(r.name).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "")}${url.includes("search.nixos.org") ? "-nixpkgs" : ""}`,
      subnode: basename(node), state: "archived", url,
      note: `AppTrack archive, copied ${today}${goal ? ` (${Object.keys(r.goals)[0]})` : ""}${reason ? `: ${reason}` : ""}`,
    };
    plan.set(node, [...(plan.get(node) ?? []), entry]);
  }
}

console.log(`${records.length} archived records; ${already} URLs already archived in flownotes`);
for (const [node, entries] of plan) {
  const file = join(FLOW, node, "archive", "archive.json");
  console.log(`  ${node}/archive/archive.json  +${entries.length}${existsSync(file) ? "" : " (new file)"}`);
  for (const e of entries.slice(0, 3)) console.log(`      ${e.id}  ${e.url}`);
  if (!apply) continue;
  const doc = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : { node: basename(node), stage: "archive", entries: [] };
  doc.entries = [...(doc.entries ?? []), ...entries];
  mkdirSync(dirname(file), { recursive: true });
  const text = JSON.stringify(doc, null, 2) + "\n";
  JSON.parse(text); // parse before write
  writeFileSync(file + ".tmp", text);
  renameSync(file + ".tmp", file);
}
console.log(apply ? "Applied." : "Dry run. Re-run with --apply to write.");
