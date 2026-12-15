// Why: John judges which ~/repos/config declarations to archive on a phone page;
// cards come from Sonnet inventories in ~/syncthing/apptrack/config-cleanup/.
// Usage: bun tools/config-review.ts  ->  build/config.html (+ copy to :9673 home)
import { readFileSync, mkdirSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";

const HOME = process.env.HOME!;
const DIR = join(HOME, "syncthing/apptrack/config-cleanup");
const OUT = join(import.meta.dir, "..", "build");
type Inv = {
  pkg: string; expr: string; file: string; line: number; kind: string; config_lines?: number;
  ledger: string | null; slots?: { slot: string; light: number | null; current: boolean }[];
  rival_current?: string | null; fuzzel: number | null; bash: number | null; dupes?: string[];
  nixos_search: string; suggest: string; why: string;
};
const all: Inv[] = ["inventory-cli.json", "inventory-gui.json"].flatMap((f) => JSON.parse(readFileSync(join(DIR, f), "utf8")));
const infra = (x: Inv) => /infrastructure/i.test(x.why ?? "");
const idle = (x: Inv) => !(x.fuzzel! > 0) && !(x.bash! > 0);
// Only what's worth a decision: rule hits, dupes, and zero-use non-infrastructure.
const groups: [string, (x: Inv) => boolean, string][] = [
  ["Untried rival of a daily driver, no recorded use", (x) => x.suggest === "archive?", "archive"],
  ["Declared twice", (x) => x.suggest === "dupe", "dedupe"],
  ["No goal slot, no recorded use", (x) => x.suggest === "keep" && !infra(x) && idle(x) && !x.slots?.length, "keep"],
  ["In a goal slot, no recorded use", (x) => x.suggest === "keep" && !infra(x) && idle(x) && !!x.slots?.length, "keep"],
];
const items: any[] = [];
for (const [group, test, start] of groups) {
  for (const x of all.filter(test).sort((a, b) => a.file.localeCompare(b.file) || a.line - b.line)) {
    items.push({
      i: items.length, group, start, pkg: x.pkg, expr: x.expr, at: `${x.file}:${x.line}`, kind: x.kind,
      slots: (x.slots ?? []).map((s) => s.slot + (s.current ? " ◆" : s.light ? ` ●${s.light}` : " ○")).join(", "),
      rival: x.rival_current ?? "", use: `fuzzel ${x.fuzzel ?? "–"} · bash ${x.bash ?? "–"}`,
      dupes: (x.dupes ?? []).join(", "), ledger: x.ledger ?? "", url: x.nixos_search, why: x.why,
    });
  }
}

let theme: Record<string, string> = {};
try { theme = JSON.parse(readFileSync(join(HOME, "syncthing/themes/active.json"), "utf8")).colors ?? {}; } catch {}
const c = (k: string, d: string) => theme[k] ?? d;

const html = `<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Config cleanup</title>
<style>
:root{--bg:${c("base00", "#f7f7f7")};--panel:${c("base01", "#e3e3e3")};--line:${c("base02", "#b9b9b9")};--dim:${c("base04", "#525252")};--fg:${c("base05", "#464646")};--strong:${c("base07", "#101010")}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.4 "IBM Plex Sans",system-ui,sans-serif;padding:12px 16px 120px}
h1{font-size:17px;margin:0 0 4px;color:var(--strong)}.q{margin:0 0 10px;color:var(--dim)}
.group{margin:18px 0 6px;padding:8px 10px;background:var(--panel);border-radius:6px;font-weight:600;color:var(--strong)}
.card{border:1px solid var(--line);border-radius:6px;padding:8px 10px;margin:6px 0;display:flex;gap:10px;align-items:flex-start}
.card.archive{border-style:dashed}.card.archive .name{text-decoration:line-through}
.grow{flex:1;min-width:0}.name{font-weight:600;color:var(--strong)}.meta{font:12px "IBM Plex Mono",monospace;color:var(--dim);overflow-wrap:anywhere}
a{color:var(--dim)}
button{font:inherit;min-height:44px;min-width:92px;border:1px solid var(--line);background:var(--bg);color:var(--fg);border-radius:6px;padding:0 10px;font-weight:600}
button.archive{background:var(--strong);color:var(--bg)}button.dedupe{border-style:dashed}
nav{position:fixed;right:12px;bottom:12px;display:flex;gap:8px;align-items:center;background:var(--bg);padding:8px;border:1px solid var(--line);border-radius:8px}
nav button{min-width:44px}nav span{font:12px "IBM Plex Mono",monospace;color:var(--dim)}
</style></head><body>
<h1>Config cleanup — ${items.length} declarations worth a look</h1>
<p class="q"><b>Keep this declaration, or archive it?</b> Tap to cycle keep → archive → dedupe. "No recorded use" means no fuzzel launches and no bash history; keybind and menu launches don't show, so GUI zeros are weak. Archive = remove from config, archived in AppTrack under its search.nixos.org link.</p>
<div id="page"></div>
<nav><button id="all">all</button><span id="pos"></span><button id="prev">←</button><button id="next">→</button><button id="exp">Export</button></nav>
<script>
const ITEMS=${JSON.stringify(items)};
const KEY="apptrack-config-v1";const PER=10;const STATES=["keep","archive","dedupe"];
let st={page:0,all:false,v:{}};
try{Object.assign(st,JSON.parse(localStorage.getItem(KEY)||"{}"))}catch(e){}
const save=()=>{try{localStorage.setItem(KEY,JSON.stringify(st))}catch(e){}};
const pages=Math.ceil(ITEMS.length/PER);
const esc=s=>String(s).replace(/[&<>"]/g,ch=>({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;"}[ch]));
const val=it=>st.v[it.i]||it.start;
function render(){
  const list=st.all?ITEMS:ITEMS.slice(st.page*PER,st.page*PER+PER);
  let html="",g=null;
  for(const it of list){
    if(it.group!==g){g=it.group;html+='<div class="group">'+esc(g)+'</div>'}
    const v=val(it);
    const bits=[it.at,it.kind,it.use,it.slots&&("slots "+it.slots),it.rival&&("daily: "+it.rival),it.dupes&&("also "+it.dupes),it.ledger].filter(Boolean);
    html+='<div class="card '+v+'"><div class="grow"><span class="name">'+esc(it.pkg)+'</span> <a class="meta" href="'+esc(it.url)+'" target="_blank">nixos ↗</a><div class="meta">'+esc(bits.join(" · "))+'</div><div class="meta">'+esc(it.why)+'</div></div><button class="'+v+'" data-i="'+it.i+'">'+v+'</button></div>';
  }
  document.getElementById("page").innerHTML=html;
  document.getElementById("pos").textContent=st.all?"all "+ITEMS.length:(st.page+1)+"/"+pages;
  document.getElementById("all").textContent=st.all?"pages":"all";
}
document.addEventListener("click",e=>{
  const b=e.target.closest("button");if(!b)return;
  if(b.dataset.i){const it=ITEMS[b.dataset.i];st.v[it.i]=STATES[(STATES.indexOf(val(it))+1)%3]}
  else if(b.id==="prev"){st.page=Math.max(0,st.page-1);scrollTo(0,0)}
  else if(b.id==="next"){st.page=Math.min(pages-1,st.page+1);scrollTo(0,0)}
  else if(b.id==="all"){st.all=!st.all}
  else if(b.id==="exp"){
    const out={exported:new Date().toISOString(),decisions:ITEMS.map(it=>({pkg:it.pkg,expr:it.expr,at:it.at,ledger:it.ledger,url:it.url,group:it.group,decision:val(it)}))};
    const a=document.createElement("a");a.href=URL.createObjectURL(new Blob([JSON.stringify(out,null,1)],{type:"application/json"}));a.download="apptrack-config-cleanup.json";a.click();return}
  save();render();
});
document.addEventListener("keydown",e=>{if(e.key==="ArrowLeft")document.getElementById("prev").click();if(e.key==="ArrowRight")document.getElementById("next").click()});
render();
</script></body></html>`;

mkdirSync(OUT, { recursive: true });
writeFileSync(join(OUT, "config.html"), html);
const served = join(HOME, "repos/wordsapart/build");
if (existsSync(served)) {
  mkdirSync(join(served, "apptrack-config"), { recursive: true });
  writeFileSync(join(served, "apptrack-config/index.html"), html);
}
const count: Record<string, number> = {};
for (const it of items) count[it.group] = (count[it.group] ?? 0) + 1;
console.log(`${items.length} cards, ${Math.ceil(items.length / 10)} pages`, count);
