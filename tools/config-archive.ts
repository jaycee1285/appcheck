// Why: apply John's config-cleanup page export to ~/repos/config by removing exact
// one-line declarations, failing closed on anything ambiguous. Never rebuilds.
// Usage: bun tools/config-archive.ts EXPORT.json [--apply] [--skip pkg,pkg]
import { readFileSync, writeFileSync, renameSync } from "node:fs";
import { join } from "node:path";

const HOME = process.env.HOME!;
const CONFIG = process.env.APPTRACK_NIX_CONFIG ?? join(HOME, "repos/config");
const [exportPath] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
const apply = process.argv.includes("--apply");
const skipArg = process.argv.indexOf("--skip");
const skip = new Set(skipArg > 0 ? process.argv[skipArg + 1].split(",") : []);
const decisions = JSON.parse(readFileSync(exportPath, "utf8")).decisions as
  { pkg: string; expr: string; at: string; decision: string }[];

const strip = (line: string) => line.replace(/#.*$/, "").trim();
const edits = new Map<string, { remove: Set<number>; text: string[] }>();
const report: string[] = [];
let failed = 0;
for (const d of decisions) {
  if (d.decision === "keep" || skip.has(d.pkg)) continue;
  const [file, lineStr] = d.at.split(":");
  const want = Number(lineStr);
  const path = join(CONFIG, file);
  if (!edits.has(path)) edits.set(path, { remove: new Set(), text: readFileSync(path, "utf8").split("\n") });
  const e = edits.get(path)!;
  const hits = e.text.map((l, i) => [strip(l), i + 1] as const).filter(([l]) => l === d.expr).map(([, n]) => n);
  const pick = hits.length === 1 ? hits[0] : hits.includes(want) ? want : null;
  if (pick === null) {
    failed++;
    report.push(`  FAIL ${d.pkg}: ${hits.length} exact lines for "${d.expr}" in ${file} (wanted :${want})`);
    continue;
  }
  e.remove.add(pick);
  report.push(`  ${d.decision.padEnd(7)} ${file}:${pick}${pick !== want ? ` (was :${want})` : ""}  ${e.text[pick - 1].trim()}`);
}
console.log(report.join("\n"));
console.log(`${[...edits.values()].reduce((n, e) => n + e.remove.size, 0)} lines to remove, ${failed} refused`);
if (failed) { console.log("Refusing to write while anything is ambiguous; use --skip."); process.exit(1); }
if (!apply) { console.log("Dry run. Re-run with --apply."); process.exit(0); }
for (const [path, e] of edits) {
  if (!e.remove.size) continue;
  const out = e.text.filter((_, i) => !e.remove.has(i + 1)).join("\n");
  writeFileSync(path + ".apptrack-tmp", out);
  renameSync(path + ".apptrack-tmp", path);
}
console.log("Applied. Nothing rebuilt.");
