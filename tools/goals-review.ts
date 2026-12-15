// Why: John judges Sonnet's draft goal slots on a phone page, not in chat; this
// merges ~/syncthing/apptrack/goals/draft-*.toml into one self-contained page.
// Usage: bun tools/goals-review.ts  ->  build/index.html (serve on :9673)
import { readdirSync, readFileSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const HOME = process.env.HOME!;
const DIR = join(HOME, "syncthing/apptrack/goals");
const OUT = join(import.meta.dir, "..", "build");

// John's seed goals, in his order. Proposed goals follow, sorted by size.
const SEED: Record<string, string> = {
  "agent-harness": "Agent harness",
  "agent-orchestrator": "Agent orchestrator",
  browser: "Browser",
  "file-manager": "File manager",
  "project-cleanup": "Project clean up",
  "disk-space": "Disk space",
  ide: "Basic IDE",
  editor: "Basic editor",
  "file-editor": "Basic file editor (office docs)",
  pkm: "Personal knowledge management",
};
// Near-duplicate ids the three drafts invented independently.
const MERGE: Record<string, string> = {
  "terminal-emulator": "terminal",
  "text-diff": "diff-viewer",
  "office-suite": "file-editor",
  "word-processor": "file-editor",
  spreadsheet: "file-editor",
};

type Assign = {
  identity: string; name: string; line?: number; disposition?: string;
  goals: string[]; role?: string; confidence?: string; why?: string;
};
const names: Record<string, string> = { ...SEED };
const whys: Record<string, string> = {};
const cards: (Assign & { slot: string; goal: string; surface: string; draft: string })[] = [];

for (const f of readdirSync(DIR).filter((f) => /^draft-.*\.toml$/.test(f)).sort()) {
  const t = (await import(join(DIR, f))).default as { proposed_goal?: any[]; assign?: Assign[] };
  for (const g of t.proposed_goal ?? []) {
    const id = MERGE[g.id] ?? g.id;
    names[id] ??= g.name;
    whys[id] = [whys[id], g.why].filter(Boolean).join(" · ");
  }
  for (const a of t.assign ?? []) {
    for (const raw of a.goals ?? []) {
      const [g, surface = "?"] = raw.split(":");
      const goal = MERGE[g] ?? g;
      cards.push({ ...a, slot: `${goal}:${surface}`, goal, surface, draft: f });
    }
  }
}

// Same app in the same slot from two drafts: keep one card.
const seen = new Set<string>();
const unique = cards.filter((c) => {
  const k = `${c.identity}|${c.slot}`;
  if (seen.has(k)) return false;
  seen.add(k);
  return true;
});
const size: Record<string, number> = {};
for (const c of unique) size[c.goal] = (size[c.goal] ?? 0) + 1;
const order = [...Object.keys(SEED), ...Object.keys(size).filter((g) => !(g in SEED)).sort((a, b) => size[b] - size[a])];
const roleRank: Record<string, number> = { current: 0, candidate: 1, rejected: 2 };
unique.sort((a, b) =>
  order.indexOf(a.goal) - order.indexOf(b.goal) || a.surface.localeCompare(b.surface) ||
  (roleRank[a.role ?? "candidate"] ?? 1) - (roleRank[b.role ?? "candidate"] ?? 1) || a.name.localeCompare(b.name));

const goals = order.filter((g) => size[g]).map((id) => ({ id, name: names[id] ?? id, seed: id in SEED, why: whys[id] ?? "", count: size[id] }));
const items = unique.map((c, i) => ({
  i, goal: c.goal, surface: c.surface, slot: c.slot, name: c.name, identity: c.identity,
  line: c.line ?? null, disposition: c.disposition ?? "", role: c.role ?? "candidate",
  confidence: c.confidence ?? "", why: c.why ?? "", source: c.draft === "draft-c.toml" ? "inbox.nix" : "apps",
}));

let theme: Record<string, string> = {};
try { theme = JSON.parse(readFileSync(join(HOME, "syncthing/themes/active.json"), "utf8")).colors ?? {}; } catch {}
const c = (k: string, d: string) => theme[k] ?? d;

const html = `<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Goal slots</title>
<style>
:root{--bg:${c("base00", "#f7f7f7")};--panel:${c("base01", "#e3e3e3")};--line:${c("base02", "#b9b9b9")};--dim:${c("base04", "#525252")};--fg:${c("base05", "#464646")};--strong:${c("base07", "#101010")};--accent:${c("base0d", "#686868")}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.4 "IBM Plex Sans",system-ui,sans-serif;padding:12px 16px 120px}
h1{font-size:17px;margin:0 0 4px;color:var(--strong)}.q{margin:0 0 10px;color:var(--dim)}
.goal{margin:18px 0 6px;padding:8px 10px;background:var(--panel);border-radius:6px;display:flex;gap:8px;align-items:center}
.goal b{color:var(--strong)}.goal small{display:block;color:var(--dim)}.goal .grow{flex:1}
.card{border:1px solid var(--line);border-radius:6px;padding:8px 10px;margin:6px 0;display:flex;gap:10px;align-items:flex-start}
.card.drop,.goal.drop+.cards .card{opacity:.35;text-decoration:line-through}
.card .grow{flex:1;min-width:0}.name{font-weight:600;color:var(--strong)}.meta{font:12px "IBM Plex Mono",monospace;color:var(--dim);overflow-wrap:anywhere}
button{font:inherit;min-height:44px;min-width:44px;border:1px solid var(--line);background:var(--bg);color:var(--fg);border-radius:6px;padding:0 10px}
.role{min-width:92px;font-weight:600}.role.current{background:var(--strong);color:var(--bg)}.role.rejected{border-style:dashed}
nav{position:fixed;right:12px;bottom:12px;display:flex;gap:8px;align-items:center;background:var(--bg);padding:8px;border:1px solid var(--line);border-radius:8px}
nav span{font:12px "IBM Plex Mono",monospace;color:var(--dim)}
</style></head><body>
<h1>Goal slots — draft from three Sonnet passes</h1>
<p class="q"><b>Does each app belong in this slot, in this role?</b> Everything starts kept. Tap the role to cycle current → candidate → rejected; tap ✕ to drop the card; tap a goal's ✕ to drop the whole goal. Export when done.</p>
<div id="page"></div>
<nav><button id="all">all</button><span id="pos"></span><button id="prev">←</button><button id="next">→</button><button id="exp">Export</button></nav>
<script>
const GOALS=${JSON.stringify(goals)};
const ITEMS=${JSON.stringify(items)};
const KEY="apptrack-goals-v1";const PER=10;
let st={page:0,all:false,drop:{},role:{},gdrop:{}};
try{Object.assign(st,JSON.parse(localStorage.getItem(KEY)||"{}"))}catch(e){}
const save=()=>{try{localStorage.setItem(KEY,JSON.stringify(st))}catch(e){}};
const pages=Math.ceil(ITEMS.length/PER);
const esc=s=>String(s).replace(/[&<>"]/g,ch=>({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;"}[ch]));
const ROLES=["current","candidate","rejected"];
function render(){
  const list=st.all?ITEMS:ITEMS.slice(st.page*PER,st.page*PER+PER);
  let html="",g=null;
  for(const it of list){
    if(it.goal!==g){
      if(g!==null)html+="</div>";
      g=it.goal;const gd=GOALS.find(x=>x.id===g);
      html+='<div class="goal'+(st.gdrop[g]?" drop":"")+'"><div class="grow"><b>'+esc(gd.name)+'</b> <span class="meta">'+esc(g)+' · '+gd.count+(gd.seed?" · yours":" · proposed")+'</span>'+(gd.why?'<small>'+esc(gd.why)+'</small>':'')+'</div><button data-g="'+esc(g)+'">✕</button></div><div class="cards">';
    }
    const role=st.role[it.i]||it.role;
    html+='<div class="card'+(st.drop[it.i]?" drop":"")+'"><div class="grow"><span class="name">'+esc(it.name)+'</span> <span class="meta">'+esc(it.surface)+' · '+esc(it.disposition)+' · '+esc(it.source)+(it.line?':'+it.line:'')+(it.confidence?' · '+esc(it.confidence):'')+'</span><div class="meta">'+esc(it.why)+'</div></div><button class="role '+role+'" data-r="'+it.i+'">'+role+'</button><button data-d="'+it.i+'">✕</button></div>';
  }
  if(g!==null)html+="</div>";
  document.getElementById("page").innerHTML=html;
  document.getElementById("pos").textContent=st.all?"all "+ITEMS.length:(st.page+1)+"/"+pages;
  document.getElementById("all").textContent=st.all?"pages":"all";
}
document.addEventListener("click",e=>{
  const b=e.target.closest("button");if(!b)return;
  if(b.dataset.d){st.drop[b.dataset.d]=!st.drop[b.dataset.d]}
  else if(b.dataset.r){const it=ITEMS[b.dataset.r];const cur=st.role[it.i]||it.role;st.role[it.i]=ROLES[(ROLES.indexOf(cur)+1)%3]}
  else if(b.dataset.g){st.gdrop[b.dataset.g]=!st.gdrop[b.dataset.g]}
  else if(b.id==="prev"){st.page=Math.max(0,st.page-1);scrollTo(0,0)}
  else if(b.id==="next"){st.page=Math.min(pages-1,st.page+1);scrollTo(0,0)}
  else if(b.id==="all"){st.all=!st.all}
  else if(b.id==="exp"){exportJson();return}
  save();render();
});
document.addEventListener("keydown",e=>{if(e.key==="ArrowLeft")document.getElementById("prev").click();if(e.key==="ArrowRight")document.getElementById("next").click()});
function exportJson(){
  const keep=ITEMS.filter(it=>!st.drop[it.i]&&!st.gdrop[it.goal]).map(it=>({identity:it.identity,name:it.name,source:it.source,line:it.line,slot:it.slot,role:st.role[it.i]||it.role,why:it.why}));
  const out={exported:new Date().toISOString(),goals:GOALS.filter(g=>!st.gdrop[g.id]).map(g=>({id:g.id,name:g.name})),dropped_goals:Object.keys(st.gdrop).filter(k=>st.gdrop[k]),assign:keep,dropped:ITEMS.filter(it=>st.drop[it.i]&&!st.gdrop[it.goal]).map(it=>({identity:it.identity,slot:it.slot}))};
  const a=document.createElement("a");a.href=URL.createObjectURL(new Blob([JSON.stringify(out,null,1)],{type:"application/json"}));a.download="apptrack-goals.json";a.click();
}
render();
</script></body></html>`;

mkdirSync(OUT, { recursive: true });
writeFileSync(join(OUT, "goals.html"), html);
writeFileSync(join(OUT, "index.html"), html);
console.log(`${goals.length} goals (${goals.filter((g) => g.seed).length} seed), ${items.length} cards, ${Math.ceil(items.length / 10)} pages -> ${OUT}/index.html`);
for (const g of goals) console.log(`  ${g.seed ? "*" : " "} ${g.id} ${g.count}`);
