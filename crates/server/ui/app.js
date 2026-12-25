"use strict";

/* ===== constants ===== */
// Category names come from TRACKER_CATEGORIES in .env (via /api/summary).
// Without it the category panel and tags stay hidden.
let CATS = {};
const catsOn = () => Object.keys(CATS).length > 0;
const hue = id => (Number(id) * 137) % 360;
function setCats(list) {
  CATS = Object.fromEntries((list ?? []).map(c => [c.id, c.name]));
  $("#cats").hidden = !catsOn();
}
const MARKS = {
  viewed:         {label:"Viewed",         c:"var(--viewed)",        hint:"Seen it, skip next time"},
  view_later:     {label:"View later",     c:"var(--watch)",   hint:"Look at it properly later"},
  download_later: {label:"Download later", c:"var(--get)",     hint:"Grab the .torrent later"},
  downloaded:     {label:"Downloaded",     c:"var(--got)",     hint:"Already have it"},
};
/* ===== key bindings ===== */
// Single-character keys only. Enter, Esc, the arrows and Option stay fixed.
const KEY_DEFAULTS = {
  next:"j", prev:"k", open:"l", site:"o", search:"/",
  viewed:"1", view_later:"2", download_later:"3", downloaded:"4", unmark:"0", bulk:"!", undo:"u",
  rate:"r", select:"x", blur:"b", titles:"t", help:"?", swipe:"s", review:"i", rail:"[", tools:"]", now:"q",
  lbPrev:"h", lbNext:"l", lbReveal:"v", lbFull:"f",
};
// The viewer has its own keys, so a key can mean one thing there and another in the list.
const inViewer = a => a.startsWith("lb");
function loadKeys() {
  const keys = {...KEY_DEFAULTS};
  try {
    const saved = JSON.parse(localStorage.getItem("bbt_keymap")) ?? {};
    for (const [a, k] of Object.entries(saved)) if (a in keys && typeof k === "string" && k.length === 1) keys[a] = k;
  } catch { /* defaults */ }
  return keys;
}
let KEYS = loadKeys();
const keyName = k => k === " " ? "Space" : k === "!" ? "Shift 1" : k;
const keyOf = a => keyName(KEYS[a]);
// Shift 1 is "!" on US keyboards; match the physical key so other layouts work too.
const hit = (a, e) => e.key === KEYS[a] || (KEYS[a] === "!" && e.shiftKey && e.code === "Digit1");
const VIEWS = [
  ["new","New","var(--new)"],["ratio","Ratio","var(--ratio)"],["top","Most seeded","var(--top)"],["view_later","View later","var(--watch)"],["download_later","Download later","var(--get)"],
  ["downloaded","Downloaded","var(--got)"],["viewed","Viewed","var(--viewed)"],["all","Everything","var(--faint)"],
];
const DAY = 86400, ICT = 7 * 3600;
const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

/* ===== state ===== */
function loadCats() {
  try {
    const saved = JSON.parse(localStorage.getItem("bbt_cats"));
    if (Array.isArray(saved)) return new Set(saved.map(Number).filter(c => c in CATS));
  } catch { /* fall through */ }
  return new Set(Object.keys(CATS).map(Number));
}
function saveCats() {
  // Without category names every saved id looks unknown: saving now would wipe the choice.
  if (!catsOn()) return;
  const categories = [...S.cats];
  localStorage.setItem("bbt_cats", JSON.stringify(categories));
  api("PUT", "/api/prefs", {categories}).catch(e => toast(`Couldn't save categories. ${e.message}`, false));
}
const S = {
  view:location.hash === "#ratio" ? "ratio" : "new", cats:loadCats(), range:"0", from:"", sort:"new", q:"",
  grid:false, free:false, sticky:localStorage.getItem("bbt_sticky")==="1",
  items:[], summary:null, lastVisit:null, focus:null, sel:new Set(), undos:[], drawer:null,
  syncing:false, downloading:new Set(), refreshing:new Set(), loadSeq:0, keys:localStorage.getItem("bbt_keys") !== "0",
};
const $ = s => document.querySelector(s);
const touch = () => matchMedia("(pointer: coarse)").matches;
// Touch screens get touch words and no key hints; a keyboard on a tablet brings them back.
function markTouch() { document.documentElement.classList.toggle("touch", touch()); }
markTouch(); matchMedia("(pointer: coarse)").addEventListener("change", () => { markTouch(); renderKeys(); });
const main = $("#main");

/* ===== api ===== */
// Posters and screenshots come through bbt's saved copies, which the browser keeps.
const pic = u => `/img?u=${encodeURIComponent(u)}`;
async function api(method, path, body) {
  let res;
  try { res = await fetch(path, {method, headers: body ? {"content-type":"application/json"} : {}, body: body ? JSON.stringify(body) : undefined}); }
  catch { throw new Error("Can't reach bbt. Check that the server is running."); }
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(plainError(data.error || `${res.status} ${res.statusText}`));
  return data;
}
// Server and tracker errors in plain words: no URLs or library text on screen.
function plainError(raw) {
  const m = String(raw ?? "");
  if (/^(Transmission|bbt)\b/.test(m)) return m; // bbt's own words about the torrent client and its helper
  if (/timed out|timeout/i.test(m)) return "The tracker didn't answer in time. Try again in a minute.";
  if (/error sending request|connection|connect error|dns|refused|unreachable/i.test(m)) return "Can't reach the tracker. Check the connection, then try again.";
  if (/not logged in|login failed/i.test(m)) return "Couldn't log in to the tracker. Check the username and password in .env.";
  if (/unread mail/i.test(m)) return "You have unread mail on the tracker. Read it on the site, then download again.";
  if (/unexpected response|layout not recognised/i.test(m)) return "The tracker sent a page bbt doesn't recognise. Try again later.";
  const t = m.replace(/\s*\(?(for url\s*)?\(?https?:\/\/[^\s)]+\)?/gi, "").replace(/^(tracker|error):\s*/i, "").trim();
  return t ? t[0].toUpperCase() + t.slice(1) + (/[.!?]$/.test(t) ? "" : ".") : "Something went wrong.";
}

/* ===== timings ===== */
// What only the browser can time goes into bbt's timing log (perf.log next to the database,
// summed up at /api/perf): every Download click, and any picture that took over three seconds.
// Numbers only: no addresses and no titles.
const SLOW_IMG_MS = 3000;
const perfOut = [], clickSeen = new Map(); // torrent id -> what to do with its download's timing
let perfT;
const wholeMs = t => Math.max(0, Math.round(t));
function perfSend(ev) {
  if (perfOut.length < 200) perfOut.push(ev); // a page of dead pictures is not worth a flood
  perfT ??= setTimeout(perfFlush, 1500);
}
function perfFlush() {
  clearTimeout(perfT); perfT = null;
  if (!perfOut.length) return;
  fetch("/api/perf", {method:"POST", keepalive:true, headers:{"content-type":"application/json"}, body:JSON.stringify({events:perfOut.splice(0, 50)})}).catch(() => {});
  if (perfOut.length) perfT = setTimeout(perfFlush, 1500);
}
addEventListener("pagehide", perfFlush);
// The browser's own record of each request: when it was asked for, when it left, when the answer came.
if (window.PerformanceObserver) new PerformanceObserver(list => {
  for (const e of list.getEntries()) {
    const at = e.name.startsWith(location.origin) ? e.name.slice(location.origin.length) : "";
    const dl = at.match(/^\/api\/torrents\/(\d+)\/(?:check|download)$/);
    if (dl) clickSeen.get(+dl[1])?.(e);
    else if (at.startsWith("/img?") && e.duration >= SLOW_IMG_MS) perfSend({type:"image", ms:wholeMs(e.duration), queued_ms:e.requestStart ? wholeMs(e.requestStart - e.startTime) : undefined});
  }
}).observe({type:"resource"});
// One Download click, counted from the click: the request leaving the browser, the answer
// starting, and the torrent sent, saved, or held back for a choice. A time the browser can't
// tell is left out.
async function clickTimed(id, t0, seen, entry) {
  const e = await Promise.race([entry, new Promise(r => setTimeout(r, 3000))]);
  if (clickSeen.get(id) === seen.got) clickSeen.delete(id);
  const since = t => t ? wholeMs(t - t0) : undefined;
  perfSend({type:"click", id, sent_ms:since(e?.requestStart), first_byte_ms:since(e?.responseStart || seen.first), saved_ms:since(seen.saved), ok:!!seen.ok});
}

/* ===== time ===== */
const nowSec = () => Math.floor(Date.now() / 1000);
const startOfDayIct = t => Math.floor((t + ICT) / DAY) * DAY - ICT;
function cutoff() {
  if (S.range === "last") return S.lastVisit ?? nowSec() - DAY;
  if (S.range === "custom") return S.from ? Math.floor(Date.parse(S.from + "T00:00:00+07:00") / 1000) : startOfDayIct(nowSec());
  return startOfDayIct(nowSec()) - Number(S.range) * DAY;
}
const dayKey = t => new Date((t + ICT) * 1000).toISOString().slice(0, 10);
function dayLabel(k) {
  const today = dayKey(nowSec()), yest = dayKey(nowSec() - DAY);
  if (k === today) return "Today";
  if (k === yest) return "Yesterday";
  return new Date(k + "T12:00:00+07:00").toLocaleDateString("en-GB", {weekday:"short", day:"numeric", month:"short"});
}
// One formatter for all: making it is the slow part of writing a date, and a list writes thousands.
function dateFmt(opts) {
  const f = new Intl.DateTimeFormat("en-GB", {...opts, timeZone:"Asia/Bangkok"});
  return t => Number.isFinite(t * 1000) ? f.format(t * 1000) : "";
}
const fmtTime = dateFmt({hour:"2-digit", minute:"2-digit"});
const fmtWhen = dateFmt({day:"numeric", month:"short", hour:"2-digit", minute:"2-digit"});
function fmtAgo(t) {
  const m = (nowSec() - t) / 60;
  return m < 1 ? "just now" : m < 60 ? Math.round(m) + " min ago" : m < 1440 ? Math.round(m / 60) + " h ago" : Math.round(m / 1440) + " d ago";
}
function fmtSize(b) {
  const gb = b / 1073741824;
  return gb >= 1 ? gb.toFixed(2) + " GB" : (b / 1048576).toFixed(0) + " MB";
}

/* ===== text ===== */
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"}[c]));
const siteUrl = it => S.summary?.details_url?.replace("{id}", it.id).replace("{hash_id}", it.hash_id) ?? null;
const clean = t => t.replace(/\s*@[A-Za-z]+\s*$/, ""); // drop the site tag at the end
const code = it => (it.title.match(/^[A-Z0-9]{2,}-\d+/) || [clean(it.title).split(/\s+/).slice(0, 3).join(" ")])[0];
const grad = it => `linear-gradient(160deg,hsl(${hue(it.category)} 45% 38%),hsl(${(hue(it.category) + 40) % 360} 35% 18%))`;
// No poster from the tracker: the first image on its details page stands in.
const posterUrl = it => it.poster_url || detailsCache.get(it.id)?.images?.[0];
function poster(it) {
  const url = posterUrl(it);
  const img = url ? `<img src="${esc(pic(url))}" alt="" loading="lazy" referrerpolicy="no-referrer" onerror="this.remove()">` : "";
  return `<div class="poster" style="--g:${grad(it)}"><span>${esc(code(it))}</span>${img}</div>`;
}

// Only New and Everything are filtered by date ("From"); the sorted lists hold everything.
const dated = () => S.view === "new" || S.view === "all";
// Lists that keep every torrent whatever its mark, so marks show as tags and rows stay put.
const mixedView = () => S.view === "all";
// Lists of unmarked torrents only: any mark takes a row out.
const unmarkedView = () => S.view === "new" || S.view === "top" || S.view === "ratio";
// Lists in their own order, which Sort doesn't change.
const ownOrder = () => S.view === "top" || S.view === "ratio";
function rangeText() {
  if (S.range === "last") return S.lastVisit ? "since your last visit" : "in the last day";
  if (S.range === "custom") return S.from ? `since ${new Date(S.from + "T12:00:00+07:00").toLocaleDateString("en-GB", {day:"numeric", month:"short"})}` : "today";
  return {"0":"today", "2":"in the last 3 days", "6":"in the last 7 days"}[S.range] ?? "in this date range";
}
// Unsorted torrents the date range hides, in the selected categories.
function olderNew() {
  const by = S.summary?.counts.older_new_by_category ?? {};
  return Object.entries(by).reduce((a, [k, n]) => a + (!catsOn() || S.cats.has(+k) ? n : 0), 0);
}
// "matching “x”, free" etc.: the filters that narrow a list beyond its date range.
function filterText() {
  const parts = [];
  if (S.q) parts.push(`matching “${esc(S.q)}”`);
  if (S.free) parts.push("free");
  if (catsOn() && S.cats.size < Object.keys(CATS).length) parts.push(`in ${S.cats.size} ${S.cats.size === 1 ? "category" : "categories"}`);
  return parts.join(", ");
}
function backlogHTML() {
  const n = olderNew(), from = S.summary?.counts.older_new_from;
  if (!n || !from) return "";
  const day = new Date((from + ICT) * 1000).toLocaleDateString("en-GB", {day: "numeric", month: "short", timeZone: "UTC"});
  return `<p class="backlog"><b>${plural(n, "older torrent")}</b> ${n === 1 ? "is" : "are"} still unsorted, back to ${day}.</p><button data-act="showolder">Show ${n === 1 ? "it" : `all ${n}`}</button>`;
}
// Widen the range to the oldest unsorted torrent, so nothing waits out of sight.
function showOlder() {
  const from = S.summary?.counts.older_new_from;
  if (!from) return;
  S.range = $("#range").value = "custom"; S.from = $("#from").value = dayKey(from); $("#customWrap").hidden = false;
  showView("new");
}
function syncRange() {
  const on = dated();
  $("#range").disabled = !on; $("#from").disabled = !on; $("#sort").disabled = ownOrder();
  for (const c of [$("#range"), $("#from"), $("#sort")]) c.closest(".field").classList.toggle("off", c.disabled);
  $("#rangeField").title = on ? "" : "From only filters New and Everything";
  $("#sort").title = S.view === "top" ? "Most seeded keeps the tracker's order" : S.view === "ratio" ? "Ratio is ranked by its own score" : "";
}

/* ===== loading ===== */
function listQuery() {
  const p = new URLSearchParams({view: S.view, sort: S.sort, limit: "5000"});
  if (S.view === "new" || S.view === "all") p.set("from", cutoff());
  if (catsOn() && S.cats.size !== Object.keys(CATS).length) p.set("cats", [...S.cats].join(",") || "0");
  if (S.q) p.set("q", S.q);
  if (S.free) p.set("free", "true");
  if (S.sticky) p.set("sticky", "true");
  return p;
}
async function load(summary) { // `summary`: one read just now, at start-up
  const seq = ++S.loadSeq;
  lastLoad = Date.now();
  try {
    const [sum, list] = await Promise.all([summary ?? api("GET", `/api/summary?from=${cutoff()}`), api("GET", `/api/torrents?${listQuery()}`)]);
    if (seq !== S.loadSeq) return;
    S.summary = sum; S.items = list.torrents;
    // The first summary failed at start-up: now the names are here, load again with them.
    if (!catsOn() && sum.categories?.length) { setCats(sum.categories); S.cats = loadCats(); return load(); }
    S.pos = new Map(S.items.map((it, i) => [it.id, i + 1])); // places, for ranked sorts
    banner(null);
    render();
  } catch (e) {
    banner(`Can't load torrents. ${e.message}`);
  }
}
async function refreshSummary() {
  try { S.summary = await api("GET", `/api/summary?from=${cutoff()}`); renderNav(); renderBins(); renderSyncText(); } catch { /* list still usable */ }
}
function banner(msg) {
  let b = $(".banner");
  if (!msg) { b?.remove(); return; }
  if (!b) { b = document.createElement("div"); b.className = "banner"; b.setAttribute("role", "alert"); main.prepend(b); }
  b.textContent = msg;
}

/* ===== grouping ===== */
let flat = [];
function groups() {
  if (S.view === "top") {
    const at = S.summary?.top?.fetched_at;
    return [{key:"top", label:`On the tracker${at ? `, read ${fmtAgo(at)}` : ""}`, items:S.items}];
  }
  if (S.view === "ratio") return [{key:"ratio", label:"Best to download now", sub:ratioWatchText(), items:S.items}];
  if (S.sort !== "new") return [{key:"all", label:VIEWS.find(v => v[0] === S.view)[1], items:S.items}];
  const m = new Map();
  for (const it of S.items) { const k = dayKey(it.uploaded_at); if (!m.has(k)) m.set(k, []); m.get(k).push(it); }
  return [...m].map(([k, items]) => ({key:k, label:dayLabel(k), items}));
}

/* ===== render ===== */
// Another upload of the same release: show how you sorted it (or that it exists).
function otherTag(it) {
  if (!it.others?.length) return "";
  const o = it.others.find(o => o.mark) ?? it.others[0];
  const label = o.mark ? `Other upload ${MARKS[o.mark].label.toLowerCase()}` : "Also uploaded";
  const tip = it.others.map(o => `${o.title} (${o.mark ? MARKS[o.mark].label : "New"})`).join("\n");
  return `<span class="tag ${o.mark ? "state" : ""}" ${o.mark ? `style="--state:${MARKS[o.mark].c}"` : ""} title="${esc(tip)}">${label}</span>`;
}
// A copy in the catalog: of this torrent, or of another upload of its release.
const DK_STATE = {found:"files found", partial:"some files missing", missing:"files not found", unchecked:"not looked for yet"};
const diskState = c => !c.complete && c.state !== "found" ? "unfinished" : DK_STATE[c.state];
const diskWhere = c => `${c.drive ?? "Unknown drive"}${c.connected || !c.drive ? "" : " (not connected)"}`;
const diskLine = c => `${c.exact ? "This torrent" : "Another upload"}: ${c.path ?? c.name}\n${diskWhere(c)}, ${diskState(c)}`;
function diskTag(it) {
  if (!it.disk?.length) return "";
  const c = it.disk.find(c => c.exact) ?? it.disk[0], where = c.drive ?? "disk";
  const label = !c.exact ? `Same release on ${where}` : c.state === "found" ? `On ${where}` : !c.complete ? `Unfinished on ${where}` : c.state === "unchecked" ? `On ${where}` : c.state === "missing" ? `Missing from ${where}` : `Partly on ${where}`;
  return `<span class="tag state" style="--state:var(--got)" title="${esc(it.disk.map(diskLine).join("\n\n"))}">${esc(label)}</span>`;
}
// A download that is being checked, or that waits for you to choose its files.
function ckTag(it) {
  const c = CK.get(it.id);
  if (!c) return "";
  if (c.phase === "told") return `<button type="button" class="tag state ck-wait" style="--state:var(--watch)">Your copy was not used</button>`;
  return c.data ? `<button type="button" class="tag state ck-wait" style="--state:var(--new)">Waiting for your choice</button>` : `<span class="tag state" style="--state:var(--watch)">Checking…</span>`;
}
const freeTag = it => `<span class="tag free">${/^\d+%$/.test(it.free) && it.free !== "100%" ? `Free ${esc(it.free)}` : "Free"}</span>`;
function tags(it) {
  const mark = mixedView() && it.mark ? `<span class="tag state" style="--state:${MARKS[it.mark].c}">${MARKS[it.mark].label}</span>` : "";
  return `${ratioTags(it)}${catsOn() ? `<span class="tag">${esc(CATS[it.category] ?? `Category ${it.category}`)}</span>` : ""}${it.sticky ? '<span class="tag sticky">Sticky</span>' : ""}${it.free ? freeTag(it) : ""}${it.multiplier ? `<span class="tag free">${esc(it.multiplier)} up</span>` : ""}${mark}${ckTag(it)}${otherTag(it)}${diskTag(it)}${it.rating ? `<span class="stars" title="Your rating: ${it.rating} of 5">★${it.rating}</span>` : ""}<span>${esc(it.uploader ?? "")}</span>`;
}
const stateOf = it => it.mark ?? "new";
const stateAttr = it => ({viewed:"viewed", view_later:"watch", download_later:"get", downloaded:"got", new:"new"})[stateOf(it)];
// One number column, and it follows the sort: seeders by default, else what you sorted by.
const STATS = {seed:["Seeds", "seeders"], leech:["Leech", "leechers"], snatch:["Snatched", "snatched"]};
// Sorted by a ranking model, the number column shows each torrent's place.
const ranked = () => !ownOrder() && S.sort.startsWith("rank:");
const stat = () => S.view === "top" ? STATS.seed : S.view === "ratio" ? ["Leech/seed", null] : ranked() ? ["Rank", null] : STATS[S.sort] ?? STATS.seed;
const RATIO_HOURS = 8;
// What the fast reads of the newest pages are doing, for the Ratio list.
function ratioWatchText() {
  const r = S.summary?.refresh;
  if (!r?.enabled || !r.watch) return "Background reading of the newest pages is off, so counts only change when you sync.";
  if (r.paused) return "Background reading is paused: resume it from the status line.";
  if (r.quiet_until) return `bbt isn't reading the tracker during quiet hours, until ${fmtTime(r.quiet_until)}.`;
  return r.watch_at ? `Newest page read ${fmtAgo(r.watch_at)}; bbt reads it every 2 minutes.` : "bbt reads the newest page every 2 minutes.";
}
// Ratio list: leechers to seeders, and leechers joining (or leaving) over the last hour.
function trendHTML(it) {
  const d = it.leech_change;
  if (!d) return "";
  return `<span class="trend ${d > 0 ? "up" : "down"}" title="${d > 0 ? "+" : ""}${d} leechers in the last hour">${d > 0 ? "▲" : "▼"}${Math.abs(d)}</span>`;
}
const swarmHTML = it => `<b>${it.leechers}</b>/${it.seeders}${trendHTML(it)}`;
function ratioTags(it) {
  if (S.view !== "ratio") return "";
  const busy = S.downloading.has(it.id);
  return `<span class="tag swarm${staleCls(it)}"${staleTip(it)} title="Leechers / seeders">${it.leechers} leech · ${it.seeders} seed${trendHTML(it)}</span>`
    + `<button type="button" class="dl" data-dl="${it.id}" ${busy ? "disabled" : ""}>${busy ? "Working…" : "Download"}</button>`;
}
// Counts older than this are dimmed: background refreshing keeps New and Top newer.
const STALE_S = 5 * 3600;
let lastLoad = 0; // when the list was last loaded, for the reload every few minutes
const stale = it => it.stats_at && nowSec() - it.stats_at > STALE_S;
const staleCls = it => stale(it) ? " stale" : "";
const staleTip = it => stale(it) ? ` title="Counts from ${fmtAgo(it.stats_at)}"` : "";
function rowHTML(it, byDay) {
  const [, key] = stat();
  return `<div class="row${S.focus === it.id ? " focus" : ""}${S.sel.has(it.id) ? " picked" : ""}" data-id="${it.id}" data-state="${stateAttr(it)}" role="option" aria-selected="${S.sel.has(it.id)}"${S.focus === it.id ? ' aria-current="true"' : ""}>
  <i class="bar"></i><label class="selbox"><input class="sel" type="checkbox" tabindex="-1" aria-label="Select ${esc(clean(it.title))}" ${S.sel.has(it.id) ? "checked" : ""}></label>
  ${poster(it)}
  <div class="meta"><div class="title" title="${esc(it.title)}">${esc(clean(it.title))}</div><div class="tags">${tags(it)}</div></div>
  <div class="num">${fmtSize(it.size_bytes)}<small>${it.files} file${it.files === 1 ? "" : "s"}</small></div>
  <div class="num c-stat${key === "seeders" && it.seeders > 200 ? " hot" : ""}${key ? staleCls(it) : ""}"${key ? staleTip(it) : ` title="Score ${it.score == null ? "none" : it.score.toPrecision(3)}"`}>${key ? it[key] : S.view === "ratio" ? swarmHTML(it) : `#${S.pos?.get(it.id) ?? ""}`}</div>
  <div class="time c-time">${byDay ? fmtTime(it.uploaded_at) : fmtAgo(it.uploaded_at).replace(" ago", "")}</div></div>`;
}
// Upload age in a few characters: hours on the first day, then days.
function ageShort(t) {
  const s = Math.max(0, nowSec() - t);
  return s < DAY ? `${Math.max(1, Math.floor(s / 3600))}h` : `${Math.floor(s / DAY)}d`;
}
function cardHTML(it) {
  return `<div class="card${S.focus === it.id ? " focus" : ""}${S.sel.has(it.id) ? " picked" : ""}" data-id="${it.id}" data-state="${stateAttr(it)}" role="option" aria-selected="${S.sel.has(it.id)}"${S.focus === it.id ? ' aria-current="true"' : ""}>
  ${poster(it)}<i class="flag"></i>${it.free ? freeTag(it) : ""}<label class="selbox"><input class="sel" type="checkbox" tabindex="-1" aria-label="Select ${esc(clean(it.title))}" ${S.sel.has(it.id) ? "checked" : ""}></label>
  <div class="title">${esc(clean(it.title))}</div><div class="tags">${it.rating ? `<span class="stars">★${it.rating}</span>` : ""}<span>${fmtSize(it.size_bytes)}</span><span class="${staleCls(it).trim()}"${staleTip(it)}>${S.view === "ratio" ? `${it.leechers} leech · ${it.seeders} seed` : `${it.seeders} seeding`}</span><span title="Uploaded ${fmtWhen(it.uploaded_at)}">${ageShort(it.uploaded_at)}</span></div></div>`;
}
let shown = [];
/* Long lists are drawn in stages: the rows on screen (and a margin) at once, the rest in
   batches straight after, so a 5000-row list shows as fast as a short one. */
const FIRST_ROWS = 150, FILL_ROWS = 200;
let pending = null, fillT; // {items:[{key, it}], byDay}: rows not drawn yet, in list order
const BLOCK_ROWS = 50; // rows the browser skips together while they are off screen (.rows)
function listHTML(items, byDay) {
  if (S.grid) return items.map(cardHTML).join("");
  let html = "";
  for (let i = 0; i < items.length; i += BLOCK_ROWS) {
    const block = items.slice(i, i + BLOCK_ROWS);
    html += `<div class="rows" role="presentation" style="--n:${block.length}">${block.map(it => rowHTML(it, byDay)).join("")}</div>`;
  }
  return html;
}
// A row leaves the list; its block must not hold its place.
function dropRow(el) {
  const block = el.closest(".rows");
  el.remove();
  if (!block) return;
  const n = block.childElementCount;
  if (!n) return block.remove();
  block.style.setProperty("--n", n); block.classList.add("cut");
}
function gheadHTML(g) {
  const nNew = g.items.filter(i => !i.mark).length;
  return `<h3>${esc(g.label)}</h3>
      <span class="sub">${plural(g.items.length, "torrent")}${nNew && S.view !== "new" && S.view !== "ratio" ? `, <b>${nNew} new</b>` : ""}${g.sub ? ` · ${esc(g.sub)}` : ""}</span>
      <span class="act">${bulkable() && nNew ? bulkButton(g.key, nNew) : ""}</span>`;
}
const sectionHTML = (g, items, byDay) => `<section class="group" data-g="${esc(g.key)}"><div class="ghead">${gheadHTML(g)}</div>
      <div ${S.grid ? 'class="cards" ' : ""}role="listbox" aria-multiselectable="true" aria-label="${esc(g.label)}">${listHTML(items, byDay)}</div></section>`;
const colheadHTML = byDay => S.grid ? "" : `<div class="colhead">${colheadCells(byDay)}</div>`;
function colheadCells(byDay) {
  const total = S.summary?.counts.total ?? 0;
  return `<span></span><span></span><span></span><span class="l">${S.view === "all" && total > flat.length && flat.length < 5000 ? `Title · ${flat.length} uploaded ${rangeText()}, of ${total} in bbt` : flat.length >= 5000 ? "Title · first 5000 shown" : "Title"}</span><span>Size</span><span class="c-stat">${stat()[0]}</span><span class="c-time">${byDay ? "Time" : "Age"}</span>`;
}
const sectionEl = key => main.querySelector(`.group[data-g="${CSS.escape(key)}"]`);
// Draw up to n more of the waiting rows, each into its day's section (made when first needed).
function fillRows(n) {
  clearTimeout(fillT);
  if (!pending) return;
  const batch = pending.items.splice(0, n);
  for (let i = 0; i < batch.length;) {
    const key = batch[i].key; let j = i;
    while (j < batch.length && batch[j].key === key) j++;
    const items = batch.slice(i, j).map(b => b.it), sec = sectionEl(key);
    if (sec) sec.querySelector("[role=listbox]").insertAdjacentHTML("beforeend", listHTML(items, pending.byDay));
    else {
      const g = shown.find(x => x.key === key);
      if (g) main.insertAdjacentHTML("beforeend", sectionHTML(g, items, pending.byDay));
    }
    i = j;
  }
  if (pending.items.length) fillT = setTimeout(() => fillRows(FILL_ROWS), 0);
  else { pending = null; renderFooter(); }
}
const flushRows = () => { while (pending) fillRows(Infinity); };
// A torrent's row, drawing the waiting rows first if it isn't on the page yet.
function rowEl(id) {
  const sel = `[data-id="${id}"]`;
  let el = main.querySelector(sel);
  if (!el && pending) { flushRows(); el = main.querySelector(sel); }
  return el;
}
// Which row or poster is the current one: the keys and the buttons apply to it.
function paintFocus(el) {
  for (const was of main.querySelectorAll("[data-id].focus")) if (was !== el) { was.classList.remove("focus"); was.removeAttribute("aria-current"); }
  el?.classList.add("focus"); el?.setAttribute("aria-current", "true");
}
// The drawn rows of these torrents. Finding one means looking through the page, so for more than
// a few it is looked through once.
function rowEls(ids) {
  if (ids.length < 4) return new Map(ids.map(id => [id, main.querySelector(`[data-id="${id}"]`)]).filter(r => r[1]));
  const want = new Set(ids), out = new Map();
  for (const el of main.querySelectorAll("[data-id]")) { const id = +el.dataset.id; if (want.has(id)) out.set(id, el); }
  return out;
}
// What follows the list. It waits for the last row: the older-page loader reads the
// tracker when it scrolls into view, so it must never sit under a half-drawn list.
function renderFooter() {
  const oldest = S.summary?.coverage_from;
  if (S.view === "all" && S.sort === "new" && S.summary?.counts.total) {
    main.insertAdjacentHTML("beforeend", olderHTML());
    const el = $("#older"); if (el) olderObserver.observe(el);
  } else if (oldest && S.view === "new" && flat.length && cutoff() < oldest - 3600) {
    main.insertAdjacentHTML("beforeend", `<p class="coverage">bbt has every upload back to ${fmtWhen(oldest)}. Earlier ones aren't loaded yet, so this list can't go further back. Open Everything and scroll to the end to load older pages.</p>`);
  }
}
function renderChrome() {
  renderNav(); renderBins(); renderTarget(); renderSyncText(); syncRange();
  if (S.drawer) renderDrawer();
  if (SW.open) renderSwipe();
}
function render() {
  clearTimeout(fillT); pending = null;
  const gs = groups(); shown = gs; flat = gs.flatMap(g => g.items);
  if (S.focus && !flat.some(i => i.id === S.focus)) S.focus = null;
  if (!S.focus && flat.length) S.focus = flat[0].id;
  const byDay = S.sort === "new" && !ownOrder();
  const keepBanner = $(".banner");
  if (!flat.length) {
    const total = S.summary?.counts.total ?? 0;
    const label = VIEWS.find(v => v[0] === S.view)[1];
    let msg;
    if (catsOn() && !S.cats.size) msg = `<h3>No categories selected</h3><p>Tick at least one category on the left to see torrents.</p><button data-act="allcats">Select all categories</button>`;
    else if (S.q || S.free) msg = `<h3>No matches</h3><p>Nothing in ${label}${S.q ? ` matches “${esc(S.q)}”` : ""}${S.free ? `${S.q ? " and is" : " is"} free` : ""}${dated() ? ` ${rangeText()}` : ""}.</p><button data-act="clearfilters">Clear ${S.q && S.free ? "search and Free only" : S.q ? "search" : "Free only"}</button>`;
    else if (S.view === "top") msg = TOP.busy ? `<h3>Reading the tracker…</h3><p>Loading the ${TOP_PAGES} most seeded pages, a few seconds apart.</p>`
      : S.summary?.top?.fetched_at && !TOP.msg ? `<h3>All caught up</h3><p>Every torrent on the tracker's most seeded pages is marked.</p>`
      : `<h3>Nothing in Most seeded yet</h3><p>${esc(TOP.msg || "Open this list again to read it from the tracker.")}</p><button data-act="top">Read it now</button>`;
    else if (S.view === "ratio") msg = `<h3>Nothing worth grabbing right now</h3><p>Ratio holds unmarked uploads from the last ${RATIO_HOURS} hours with at least one leecher for every two seeders. ${ratioWatchText()}</p>`;
    else if (!total) msg = `<h3>No torrents yet</h3><p>Sync to fetch the latest uploads from tracker.</p><button data-act="sync">Sync now</button>`;
    else if (S.view === "new") msg = olderNew()
      ? `<h3>All caught up ${rangeText()}</h3>${tallyHTML()}${ACTIVITY}${backlogHTML()}<button data-act="sync" class="ghost">Sync now</button>`
      : `<h3>All caught up</h3>${tallyHTML()}${ACTIVITY}<p>Nothing new ${rangeText()}. Sync to check the tracker for new uploads.</p><button data-act="sync">Sync now</button>`;
    else msg = `<h3>Nothing in ${label}</h3><p>${MARKS[S.view] ? `Press ${keyOf(S.view)} on a torrent to add it here.` : "Try a wider date range."}</p>`;
    main.innerHTML = `<div class="empty">${msg}</div>`;
    fillActivity();
  } else {
    main.classList.toggle("has-colhead", !S.grid);
    main.classList.toggle("mixed", mixedView()); // the lists where states differ
    // Draw at once everything up to the focused torrent and past the bottom of the screen
    // (a row is at least 79px tall, a line of posters more than 40px for each one in it unless
    // the window is very wide), then the rest in batches.
    const focusAt = flat.findIndex(i => i.id === S.focus);
    let budget = Math.max(FIRST_ROWS, focusAt + 60, Math.ceil((main.scrollTop + main.clientHeight) / (S.grid ? 40 : 79)) + 60);
    const rest = [];
    let html = colheadHTML(byDay);
    for (const g of gs) {
      const now = budget > 0 ? g.items.slice(0, budget) : [];
      budget -= now.length;
      if (now.length) html += sectionHTML(g, now, byDay);
      for (const it of g.items.slice(now.length)) rest.push({key: g.key, it});
    }
    setHTML(main, html); sizeCards();
    if (rest.length) { pending = {items: rest, byDay}; fillT = setTimeout(() => fillRows(FILL_ROWS), 0); }
  }
  if (!pending) renderFooter();
  if (keepBanner) main.prepend(keepBanner);
  renderChrome();
}
/* After a mark or rating, change just those rows (and the counts in their day headings)
   instead of drawing the whole list again. */
function patchRows(ids) {
  const gs = groups(), next = gs.flatMap(g => g.items);
  if (!next.length || !main.querySelector(".group")) return render();
  shown = gs; flat = next;
  if (S.focus && !flat.some(i => i.id === S.focus)) S.focus = null;
  if (!S.focus) S.focus = flat[0].id;
  const byDay = S.sort === "new" && !ownOrder(), byId = new Map(flat.map(i => [i.id, i]));
  if (pending) pending.items = pending.items.filter(p => byId.has(p.it.id));
  for (const [id, el] of rowEls(ids)) {
    const it = byId.get(id);
    if (!it) { dropRow(el); continue; }
    const img = el.querySelector(".poster img");
    el.insertAdjacentHTML("afterend", S.grid ? cardHTML(it) : rowHTML(it, byDay));
    const now = el.nextElementSibling; el.remove();
    const fresh = now.querySelector(".poster img");
    if (img && fresh && img.src === fresh.src) fresh.replaceWith(img); // no flash while it reloads
  }
  const f = main.querySelector(`[data-id="${S.focus}"]`);
  paintFocus(f);
  for (const sec of main.querySelectorAll(".group")) {
    const g = gs.find(x => x.key === sec.dataset.g);
    if (!g) sec.remove(); else sec.querySelector(".ghead").innerHTML = gheadHTML(g);
  }
  const ch = main.querySelector(".colhead"); if (ch) ch.innerHTML = colheadCells(byDay);
  renderChrome();
}
function renderNav() {
  const c = S.summary?.counts;
  const n = k => !c ? "" : k === "new" ? c.new : k === "all" ? c.total : k === "top" ? S.summary.top?.count || "" : k === "ratio" ? S.summary.ratio?.count || "" : c[k];
  const [, label, col] = VIEWS.find(v => v[0] === S.view);
  $("#railBtn").innerHTML = `<i class="dot" style="background:${col}"></i>${label}<span class="n">${n(S.view)}</span>`;
  $("#views").innerHTML = "<h2>Lists</h2>" + VIEWS.map(([k, l, col]) => `<button data-view="${k}" aria-current="${S.view === k}" style="--c:${col}"><i class="dot"></i>${l}<span class="n">${n(k)}</span></button>`).join("");
  const byCat = c?.new_by_category ?? {};
  const all = S.cats.size === Object.keys(CATS).length, none = S.cats.size === 0;
  $("#cats").innerHTML = `<div class="cats-head"><h2>Categories</h2><button data-cats="all" ${all ? "disabled" : ""}>All</button><button data-cats="none" ${none ? "disabled" : ""}>None</button></div>` + Object.entries(CATS).map(([k, l]) => `<label><input type="checkbox" data-cat="${k}" ${S.cats.has(+k) ? "checked" : ""}><span>${esc(l)}</span><span class="n">${byCat[k] || ""}</span></label>`).join("");
}
// On touch the first row is focused but unseen, so the bins wait for a tap on a torrent.
const blind = () => touch() && !S.picked && !S.sel.size;
function pick() { if (!S.picked) { S.picked = true; renderBins(); } }
function renderBins() {
  const c = S.summary?.counts ?? {};
  $("#bins").innerHTML = Object.entries(MARKS).map(([k, m]) => `<button class="bin" data-s="${{viewed:"viewed", view_later:"watch", download_later:"get", downloaded:"got"}[k]}" data-mark="${k}" ${blind() ? "disabled" : ""}><kbd>${keyOf(k)}</kbd><span class="lbl">${m.label}<small>${m.hint}</small></span><span class="count">${c[k] ?? 0}</span></button>`).join("");
}
function renderTarget() {
  const t = $("#target"), it = flat.find(i => i.id === S.focus);
  const what = S.sel.size ? `${S.sel.size} selected` : it ? esc(code(it)) : "—";
  t.classList.toggle("rating", !!rateArmed);
  t.innerHTML = rateArmed ? `${S.sel.size ? `Rate ${S.sel.size} selected` : "Rate it"}<b>1–5, or 0 to clear</b>` : blind() && flat.length ? `Applies to<b>Tap a torrent first</b>`
    : `Applies to<b>${what}</b>${S.sel.size ? `<button type="button" class="linkbtn" data-clear>Clear</button>` : ""}`;
  main.classList.toggle("blind", blind());
  const idle = blind() || !targets().length;
  for (const b of $("#bins").children) b.disabled = idle;
}
const syncFailed = ls => /^error/.test(ls?.stop_reason ?? "");
function stopText(reason) {
  if (/^error/.test(reason ?? "")) return `failed. ${plainError(reason)}`;
  return {"reached cutoff": "caught up with the previous sync", "page cap reached, older items skipped": "stopped at the 12-page limit, older uploads skipped",
    "empty page": "stopped at an empty page", "page layout not recognised": "stopped: the tracker page looked different"}[reason] ?? reason ?? "";
}
function renderSyncText() {
  if (S.syncing) return;
  const ls = S.summary?.last_sync;
  $("#syncText").textContent = !ls ? "Not synced yet"
    : syncFailed(ls) ? `Sync failed at ${fmtWhen(ls.finished_at)}. ${plainError(ls.stop_reason)}`
    : `Synced ${fmtWhen(ls.finished_at)}, ${ls.new_count} new${/page cap/.test(ls.stop_reason ?? "") ? ". Older uploads were skipped." : ""}`;
  $("#sLast").textContent = !ls ? "Never" : syncFailed(ls) ? `${fmtWhen(ls.finished_at)}: ${stopText(ls.stop_reason)}`
    : `${fmtWhen(ls.finished_at)}: ${plural(ls.pages, "page")}, ${ls.new_count} new, ${stopText(ls.stop_reason)}`;
  renderSyncBtn();
  renderRefreshText();
}
// What background refreshing is doing, under the sync button.
function renderRefreshText() {
  const r = S.summary?.refresh, el = $("#refreshText");
  el.hidden = !r?.enabled;
  if (!r?.enabled) return;
  const p = r.pass, paused = !!r.paused;
  el.classList.toggle("paused", paused);
  el.innerHTML = paused
    ? `<span>Counts stopped refreshing. ${esc(plainError(r.paused.reason))}</span><button type="button" data-act="resume">Resume</button>`
    : r.quiet_until ? `<span>Counts refresh again at ${fmtTime(r.quiet_until)}, after quiet hours.</span>`
    : p && !p.finished_at ? `<span>Refreshing counts: page ${p.next_page + 1} of about ${p.max_pages}.</span>`
    : p ? `<span>Counts refreshed ${fmtWhen(p.finished_at)}. Next at ${fmtTime(r.next_pass_at)}.</span>`
    : `<span>Counts refresh in the background.</span>`;
}
$("#refreshText").addEventListener("click", async e => {
  if (!e.target.closest("[data-act=resume]")) return;
  try { S.summary.refresh = await api("POST", "/api/refresh/resume"); renderRefreshText(); }
  catch (err) { toast(`Couldn't resume. ${err.message}`, false); }
});
// bbt waits 10 minutes between syncs; the button counts down instead of failing.
let syncTick;
async function checkSyncWait() {
  try { const st = await api("GET", "/api/sync"); S.syncUntil = nowSec() + st.cooldown_seconds; } catch { S.syncUntil = 0; }
  renderSyncBtn();
}
const syncWaitMin = () => Math.ceil(Math.max(0, (S.syncUntil ?? 0) - nowSec()) / 60);
function renderSyncBtn() {
  const btn = $("#syncBtn"), min = syncWaitMin();
  clearTimeout(syncTick);
  if (S.syncing) return;
  btn.disabled = min > 0;
  btn.textContent = min > 0 ? `Sync again in ${min} min` : "Sync now";
  btn.title = min > 0 ? "bbt waits 10 minutes between syncs to go easy on the tracker" : "";
  if (min > 0) syncTick = setTimeout(renderSyncBtn, 15000);
}

/* ===== drawer ===== */
// Screenshots come from the torrent's details page: a tracker request unless bbt has
// them cached. So they load only on a deliberate open, or once focus rests on a torrent.
const detailsCache = new Map(), detailsBusy = new Map(); // id -> "load" | "tracker"
const FOLLOW_MS = 600, SLOW_MS = 400;
let followT;
// A screenshot read waits its turn at the tracker (bbt spaces them 3 seconds apart), and the
// browser opens only six connections to bbt. Stepping through torrents used to leave one waiting
// read per torrent, which filled them all, and a Download click then waited for a free one. Two
// go at a time; the rest wait here, the torrent on screen first, then the one asked for last.
const DETAILS_MAX = 2, detailsWait = []; // [id, go]
let detailsOut = 0;
function detailsTurn(id) {
  if (detailsOut < DETAILS_MAX) { detailsOut++; return Promise.resolve(); }
  return new Promise(go => detailsWait.push([id, go]));
}
function detailsDone() {
  if (!detailsWait.length) { detailsOut--; return; }
  const shown = [S.drawer, SW.open ? SW.cur : null, IR.open ? irCur()?.id : null];
  const i = detailsWait.findIndex(w => shown.includes(w[0]));
  detailsWait.splice(i < 0 ? detailsWait.length - 1 : i, 1)[0][1]();
}
function shotsNote(id) {
  const busy = detailsBusy.get(id);
  if (busy === "tracker") return `<p class="note fetching">Fetching screenshots from the tracker…</p>`;
  if (busy === "load") return `<p class="note">Loading screenshots…</p>`;
  return `<p class="note">Screenshots load when you stay on this torrent.</p>`;
}
// Rebuilding a panel recreates its images, which then flash and shift the layout while
// they load again: the ones already showing are put back instead.
const imgAt = i => i.getAttribute("src") ?? i.dataset.src;
function setHTML(el, html) {
  const old = new Map([...el.querySelectorAll("img")].map(i => [imgAt(i), i]));
  el.innerHTML = html;
  for (const img of el.querySelectorAll("img")) {
    const o = old.get(imgAt(img));
    if (o) { img.replaceWith(o); old.delete(imgAt(img)); }
  }
  old.forEach(dropImg); // gone: they stop loading, so they don't hold up the new ones
  queueShots(el);
}
function renderDrawer() {
  const it = S.items.find(i => i.id === S.drawer);
  if (!it) return closeDrawer();
  const hadFocus = $("#drawer").contains(document.activeElement); // re-rendering would drop it
  const ckKey = ckFocusKey(), ck = CK.get(it.id), busy = S.downloading.has(it.id);
  const d = detailsCache.get(it.id);
  const shots = !d ? shotsNote(it.id)
    : d.error ? `<p class="err" title="${esc(d.error)}">Couldn't get screenshots${/disabled/.test(d.error) ? " because tracker access is off (check .env)." : /not in the database/.test(d.error) ? " because this torrent is no longer in bbt." : `. ${esc(d.error)}`} <button class="linkbtn" data-act="retry">Try again</button></p>`
    : d.images.length ? `<div class="shots">${d.images.map((u, i) => `<a href="${esc(u)}" data-shot="${i}" aria-label="View screenshot ${i + 1} of ${d.images.length}"><img data-src="${esc(pic(u))}" alt="" referrerpolicy="no-referrer"></a>`).join("")}</div>`
    : `<p class="note">No screenshots on tracker for this torrent.</p>`;
  setHTML($("#drawerIn"), `<header><span>${catsOn() ? esc(CATS[it.category] ?? `Category ${it.category}`) + " " : ""}<span style="color:var(--faint)">#${it.id}</span></span><button class="close" aria-label="Close details" data-act="close"><svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg></button></header>
  <div class="big">${poster(it)}<div style="display:flex;flex-direction:column;gap:10px"><h4 tabindex="-1">${esc(clean(it.title))}</h4>
  <dl><dt>Uploaded</dt><dd>${fmtWhen(it.uploaded_at)}</dd><dt>By</dt><dd>${esc(it.uploader ?? "Anonymous")}</dd><dt>Size</dt><dd>${fmtSize(it.size_bytes)}, ${it.files} file${it.files === 1 ? "" : "s"}</dd></dl></div></div>
  <div class="ckbox" id="ckBox">${checkHTML(it)}</div>
  <dl><dt>Seeding</dt><dd>${it.seeders}</dd><dt>Leeching</dt><dd>${it.leechers}</dd><dt>Snatched</dt><dd>${it.snatched}</dd><dt>Free download</dt><dd>${it.free ? esc(it.free) : "No"}</dd><dt>Counts updated</dt><dd>${fmtAgo(it.stats_at)} <button class="linkbtn" data-act="refresh" ${S.refreshing.has(it.id) ? "disabled" : ""}>${S.refreshing.has(it.id) ? "Refreshing…" : "Refresh"}</button></dd></dl>
  ${othersHTML(it)}
  ${diskHTML(it)}
  ${historyHTML(it)}
  <div class="shotwrap">${shots}</div>
  <div class="rate-row"><div class="rate" role="group" aria-label="Your rating">${[5, 4, 3, 2, 1].map(n => `<button data-rate="${n}" class="${it.rating >= n ? "on" : ""}" aria-pressed="${it.rating === n}" aria-label="${n} star${n === 1 ? "" : "s"}">★</button>`).join("")}</div><span class="note">${it.rating ? `${it.rating} of 5. ${touch() ? "Tap" : "Click"} it again to clear.` : touch() ? "Not rated." : `Not rated. Press ${keyOf("rate")} then 1–5.`}</span></div>
  <div class="states" role="group" aria-label="Sort into">${[["", {label:"New", c:"var(--new)"}], ...Object.entries(MARKS)].map(([k, m]) => `<button data-set="${k}" style="--c:${m.c}" aria-pressed="${(it.mark ?? "") === k}"><kbd>${keyOf(k || "unmark")}</kbd>${m.label}</button>`).join("")}</div>
  <div class="acts"><button class="primary" data-act="download" ${busy || ck?.data ? "disabled" : ""}>${ck?.phase === "told" ? "Sent to Transmission" : ck?.data ? "Waiting for your choice" : busy ? "Checking…" : "Download"}</button>${siteUrl(it) ? `<a href="${siteUrl(it)}" target="_blank" rel="noreferrer">Open on the tracker</a>` : ""}</div>
  <p class="note">Download gets the .torrent, checks it against what you have, hands it to Transmission and marks the torrent Downloaded. bbt asks first when you already have part of it.</p>`);
  if (ckKey && $("#ckBox " + ckKey)) $("#ckBox " + ckKey).focus();
  else if (hadFocus) $("#drawerIn h4").focus();
}
function othersHTML(it) {
  if (!it.others?.length) return "";
  return `<section class="others"><h5>Other uploads of ${esc(it.release)}</h5><ul>${it.others.map(o => `<li><button class="linkbtn" data-other="${o.id}">${esc(clean(o.title))}</button><span style="color:${o.mark ? MARKS[o.mark].c : "var(--new)"}">${o.mark ? MARKS[o.mark].label : "New"}</span></li>`).join("")}</ul>
  <button class="linkbtn" data-act="allreleases">Show every upload of ${esc(it.release)}</button></section>`;
}
// Where the catalog has this torrent, or another upload of its release.
function diskHTML(it) {
  if (!it.disk?.length) return "";
  return `<section class="others dk-copies"><h5>On disk</h5><ul>${it.disk.map(c => `<li><span><b>${esc(diskWhere(c))}</b> · ${c.exact ? "" : "another upload, "}${diskState(c)}</span><span class="dk-name">${esc(c.path ?? c.name)}</span></li>`).join("")}</ul></section>`;
}
// Every mark change, from the server's log; loaded once per torrent until marks change.
const historyCache = new Map();
const ACTIVITY = `<div class="activity" data-activity></div>`;
let activity = null; // {today, days: Map(day -> n)}, cleared when marks change
function historyHTML(it) {
  const h = historyCache.get(it.id);
  if (!h) { loadHistory(it.id); return ""; }
  if (h.loading || h.error || !h.changes.length) return "";
  const name = m => m ? MARKS[m].label : "New";
  return `<section class="history"><h5>Sorting history, newest first</h5><ol>${h.changes.slice(0, 8).map(c => `<li><span>${name(c.mark)}</span><time>${fmtWhen(c.at)}</time></li>`).join("")}</ol>${h.changes.length > 8 ? `<p class="note">and ${h.changes.length - 8} earlier</p>` : ""}</section>`;
}
async function loadHistory(id) {
  historyCache.set(id, {loading: true});
  try { historyCache.set(id, await api("GET", `/api/torrents/${id}/history`)); }
  catch (e) { historyCache.set(id, {error: e.message}); }
  if (S.drawer === id) renderDrawer();
}
// Marks changed: other uploads' labels and histories are out of date.
function marksChanged(ids, mark) {
  historyCache.clear(); activity = null;
  const set = new Set(ids);
  for (const it of S.items) for (const o of it.others ?? []) if (set.has(o.id)) o.mark = mark;
}
// Everything, searched for the release code, from the day of its oldest upload if that is outside the range.
function showRelease(it) {
  if (!it?.release) return;
  const oldest = Math.min(it.uploaded_at, ...it.others.map(o => o.uploaded_at));
  if (oldest < cutoff()) {
    S.range = $("#range").value = "custom"; S.from = $("#from").value = dayKey(oldest); $("#customWrap").hidden = false;
  }
  S.q = $("#q").value = it.release;
  showView("all");
}
function showDrawer(on) { $("#drawer").classList.toggle("open", on); document.body.classList.toggle("details", on); }
function openDrawer(id, {delay = 0, focus = false} = {}) {
  const was = $("#drawer").classList.contains("open");
  S.drawer = id; showDrawer(true);
  if (!was) scrollFocus(); // beside the list it narrows it, which moves the posters around
  clearTimeout(followT);
  peekDetails(id).then(hit => {
    if (hit || S.drawer !== id || detailsBusy.has(id)) return;
    if (delay) { clearTimeout(followT); followT = setTimeout(() => { if (S.drawer === id) fetchDetails(id); }, delay); }
    else fetchDetails(id);
  });
  prefetchAround(id);
  renderDrawer();
  if (focus) $("#drawerIn h4")?.focus();
}
// The torrents either side of the open one: their saved screenshots load in the
// background, so stepping to them shows pictures at once. Never a tracker read.
function prefetchAround(id) {
  const i = flat.findIndex(x => x.id === id);
  if (i < 0) return;
  const near = [flat[i + 1], flat[i - 1], flat[i + 2]].filter(Boolean);
  // Only what shows at the top of their details; the rest loads as it is scrolled to.
  const want = () => { if (S.drawer === id) preloadNext("drawer", byTurns(near.map(it => [posterUrl(it), ...(detailsCache.get(it.id)?.images ?? [])]), 6)); };
  want();
  for (const it of near) peekDetails(it.id).then(hit => { if (hit) want(); });
}
// Screenshots the server saved earlier: answered at once and never a tracker request.
const peekMiss = new Set();
async function peekDetails(id) {
  if (detailsCache.has(id)) return true;
  if (detailsBusy.has(id) || peekMiss.has(id)) return false;
  try {
    const d = await api("GET", `/api/torrents/${id}/details?saved=true`);
    if (!d.images) { peekMiss.add(id); return false; }
    if (!detailsCache.has(id)) { detailsCache.set(id, d); detailsChanged(id); }
    return true;
  } catch { return false; }
}
async function fetchDetails(id) {
  detailsBusy.set(id, "load");
  // A cache hit answers at once; anything slower is a trip to the tracker.
  const slow = setTimeout(() => { detailsBusy.set(id, "tracker"); detailsChanged(id); }, SLOW_MS);
  await detailsTurn(id);
  try {
    const d = await api("GET", `/api/torrents/${id}/details`);
    detailsCache.set(id, d);
    if (d.counts) applyCounts(id, d.counts); // a fresh page brings live counts
  } catch (e) { detailsCache.set(id, {error: e.message}); }
  detailsDone();
  clearTimeout(slow); detailsBusy.delete(id);
  detailsChanged(id);
}
function applyCounts(id, counts) {
  const it = S.items.find(i => i.id === id);
  if (it) { Object.assign(it, counts); patchRows([id]); }
}
// Read the details page again for live counts: one tracker request, only when asked.
async function refreshCounts(id) {
  if (S.refreshing.has(id)) return;
  S.refreshing.add(id); if (S.drawer === id) renderDrawer();
  try {
    const d = await api("POST", `/api/torrents/${id}/refresh`);
    if (d.counts) applyCounts(id, d.counts);
    else toast("The tracker page didn't show counts.", false);
  } catch (e) { toast(`Couldn't refresh counts. ${e.message}`, false); }
  S.refreshing.delete(id);
  detailsChanged(id);
}
function detailsChanged(id) {
  // A torrent without a tracker poster gets its first image as one once its details are in.
  const it = S.items.find(i => i.id === id);
  if (it && !it.poster_url && posterUrl(it)) {
    const p = main.querySelector(`[data-id="${id}"] > .poster`);
    if (p && !p.querySelector("img")) p.outerHTML = poster(it);
  }
  if (S.drawer === id) renderDrawer();
  if (SW.open && SW.cur === id) renderSwMedia();
  else if (SW.open) swPrefetch();
  if (IR.open) irDetailsChanged(id);
}
function closeDrawer() {
  const inside = $("#drawer").contains(document.activeElement);
  const was = $("#drawer").classList.contains("open");
  clearTimeout(followT); S.drawer = null; showDrawer(false); wants.delete("drawer");
  if (was) scrollFocus();
  if (inside) main.focus({preventScroll: true});
}

// The Ratio list's own Download buttons follow the download without redrawing the list.
function dlButtons(id) {
  const busy = S.downloading.has(id);
  for (const b of main.querySelectorAll(`[data-dl="${id}"]`)) { b.disabled = busy; b.textContent = busy ? "Working…" : "Download"; }
}
// A download never waits for pictures. The browser opens only six connections to bbt, and
// pictures still loading can hold every one of them (a list of new posters, a card, the viewer:
// not all go through the queue below). So they let go of theirs while `ask` sends its request,
// and carry on once it is on its way. None was showing yet, so nothing on screen changes.
function aheadOfPictures(ask) {
  const held = [];
  for (const img of new Set([...document.images, ...imgBusy.keys()])) {
    const src = img.getAttribute("src");
    if (!src || img.complete) continue;
    img.removeAttribute("src"); // stops the transfer; unlike an empty src, no error event
    held.push([img, src]);
  }
  setTimeout(() => { for (const [img, src] of held) if (!img.hasAttribute("src") && (img.isConnected || imgBusy.has(img))) img.setAttribute("src", src); }, 200);
  return ask();
}
// The browser saves a .torrent file answered by bbt, under the name bbt gives it.
async function saveTorrent(res, id) {
  if (!res.ok) throw new Error(plainError((await res.json().catch(() => ({}))).error || res.statusText));
  const star = (res.headers.get("content-disposition") || "").match(/filename\*=UTF-8''([^;]+)/);
  const name = star ? decodeURIComponent(star[1]) : `tracker-${id}.torrent`;
  const url = URL.createObjectURL(await res.blob());
  const a = Object.assign(document.createElement("a"), {href: url, download: name});
  document.body.append(a); a.click(); a.remove(); URL.revokeObjectURL(url);
  return name;
}
async function download(id) {
  // Each torrent has its own button; the server puts downloads ahead of its other tracker requests.
  if (S.downloading.has(id)) return;
  if (CK.get(id)?.data) return ckOpen(id); // already checked: it waits for a choice
  const t0 = performance.now(), seen = {}, at = [S.focus, S.drawer];
  const entry = new Promise(got => clickSeen.set(id, seen.got = got));
  CK.set(id, {}); S.downloading.add(id); ckChanged(id); dlButtons(id);
  try {
    let d;
    try { d = await aheadOfPictures(() => api("POST", `/api/torrents/${id}/check`, {})); }
    catch (e) {
      if (!/can't read this \.torrent/i.test(e.message)) throw e;
      // A .torrent bbt can't read can't be checked: it is saved as it is, for the watch folder.
      const name = await saveTorrent(await aheadOfPictures(() => fetch(`/api/torrents/${id}/download`)), id);
      CK.delete(id); seen.saved = performance.now(); seen.ok = true;
      return await ckDone(id, `Saved ${name}. bbt couldn't read it, so it wasn't checked.`);
    }
    seen.first = performance.now();
    if (ckAsks(d)) {
      ckStart(id, d); seen.saved = performance.now(); seen.ok = true;
      // You may have gone on sorting while it was checked: then it waits at its row.
      return ckOpen(id, S.focus === at[0] && S.drawer === at[1] && !SW.open && !IR.open);
    }
    // Nothing in common with what you have: no question.
    CK.delete(id);
    const said = await ckDeliver(id, d);
    seen.saved = performance.now(); seen.ok = true;
    await ckDone(id, said);
  } catch (e) {
    CK.delete(id);
    toast(`Download failed. ${e.message}`, false);
  } finally {
    S.downloading.delete(id); ckChanged(id); dlButtons(id);
    clickTimed(id, t0, seen, entry);
  }
}

/* ===== the download check =====
   Download gets the .torrent and asks bbt what it has in common with the torrents on your
   disks. With nothing in common it goes straight to Transmission. Otherwise it waits in the
   details, beside the list, until you have chosen which files to leave out. */
const CK = new Map(); // torrent id -> {} while checking, then {phase:"review"|"sending"|"told", data, choice:Map(file idx -> "get"|"skip"|"use"), showAll, error, told}
const CK_SHOW = 5;
const CK_ICON = `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M12 7.5v5.5M12 16.4v.1"/></svg>`;
const ckBase = p => p.split("/").pop();
// Leaving files out needs Transmission's remote control; a watch folder takes all or nothing.
const ckCanPick = d => d.transmission.on && !d.transmission.error;
const ckAsks = d => !!(d.transmission.has || d.same || d.release.length || d.files.some(f => f.copy));
// "Use my copy" puts the file you have in place for Transmission, as a second name for the
// same space on disk. It needs the copy on the drive Transmission saves to, and bbt's helper
// running beside Transmission to do it.
const ckUsable = (d, f) => ckCanPick(d) && !!f.copy?.usable;
const ckCanUse = (d, f) => ckUsable(d, f) && !!d.agent?.on;
// What bbt would do: seed from a copy that is proved to be the same file; else leave out a
// file you have, unless its torrent has left Transmission and nothing has looked at the copy since.
const ckSuggest = (d, f) => f.copy?.proved && ckCanUse(d, f) ? "use" : f.copy?.in_client ? "skip" : "get";
const listAnd = a => a.length > 1 ? `${a.slice(0, -1).join(", ")} and ${a.at(-1)}` : a[0] ?? "";
// The covers and notes go the way of the main files: left out when every one of those is,
// wanted when any is downloaded or taken from your copy. Until you choose for them yourself.
function ckFollow(c) {
  const files = c.data.files, main = files.filter(f => !f.small);
  if (c.smallOwn || !main.length) return;
  const out = main.every(f => c.choice.get(f.idx) === "skip");
  for (const f of files) if (f.small) c.choice.set(f.idx, out ? "skip" : "get");
}
function ckStart(id, d) {
  const c = {phase:"review", data:d, choice:new Map(d.files.map(f => [f.idx, ckSuggest(d, f)])), showAll:false, error:"", smallOwn:false};
  ckFollow(c);
  CK.set(id, c);
}
// Small files are counted apart, so "3 files" means the files the check lists.
function ckTally(c) {
  const t = {get:0, getBytes:0, skip:0, use:0, useBytes:0, small:0, smallBytes:0, bytes:0};
  for (const f of c.data.files) {
    const pick = c.choice.get(f.idx), get = pick === "get";
    if (get) t.bytes += f.size_bytes;
    if (pick === "use") { t.use++; t.useBytes += f.size_bytes; }
    else if (f.small) { if (get) { t.small++; t.smallBytes += f.size_bytes; } }
    else if (get) { t.get++; t.getBytes += f.size_bytes; }
    else t.skip++;
  }
  return t;
}
const ckGetText = t => t.get ? `${plural(t.get, "file")}, ${fmtBytes(t.getBytes)}${t.small ? ` and ${plural(t.small, "smaller one")}` : ""}` : `${plural(t.small, "smaller file")}, ${fmtBytes(t.smallBytes)}`;
function ckFileHTML(id, f, c) {
  const pick = c.choice.get(f.idx), m = f.copy;
  const opts = [...(ckCanUse(c.data, f) ? [["use", "Use my copy"]] : []), ["skip", "Skip"], ["get", "Download"]];
  const then = pick === "use" ? (m.proved ? "Transmission checks your copy and seeds from it. No download, and no second copy on disk." : "Transmission checks your copy. If it turns out to be another file, the torrent stays paused and nothing is downloaded.") : pick === "skip" ? (m.in_client ? "Not downloaded." : "Not downloaded. Nothing has looked at your copy since its torrent left Transmission.") : `Downloads it again: ${fmtBytes(f.size_bytes)} more.`;
  return `<li class="ck-file">
    <span class="f">${esc(ckBase(f.path))}</span><span class="s">${fmtBytes(f.size_bytes)}</span>
    <div class="ck-match"><span class="tag state" style="--state:${m.proved ? "var(--got)" : "var(--watch)"}" title="${m.proved ? "The two torrents' checksums agree: the same file, byte for byte." : "Exactly the same size. The checksums can't be compared, so it is not proved."}">${m.proved ? "Identical" : "Same size"}</span><b>${esc(diskWhere(m))}</b><span class="p t">${esc(m.path)}</span>${m.in_client ? "" : "<span>Its torrent is no longer in Transmission.</span>"}${m.more ? `<span>And ${m.more === 1 ? "1 more copy" : `${m.more} more copies`}.</span>` : ""}</div>
    ${ckCanPick(c.data) ? `<div class="ck-choice" role="radiogroup" aria-label="${esc(ckBase(f.path))}">${opts.map(([o, label]) => `<label><input type="radio" name="ck${id}-${f.idx}" value="${o}" data-ckfile="${f.idx}" ${pick === o ? "checked" : ""}><span>${label}</span></label>`).join("")}</div>
    <p class="ck-then">${then}</p>` : ""}</li>`;
}
// In the check: how to get the helper that puts your copy in place.
function ckHelper(a) {
  if (hpBusy(a)) return "Starting bbt's helper, which does that. It scans your disks first…";
  if (hpCan(a)) return `That needs bbt's helper, which isn't running. <button class="linkbtn" data-hp>Start it</button>${HP.error ? ` ${esc(HP.error)}` : ""}`;
  return `That needs bbt's helper. To start it with a button, run this once on the Mac that has Transmission, in bbt's folder: <code>${HP_SETUP}</code>. Then <button class="linkbtn" data-ck="again">check again</button>.`;
}
function checkHTML(it) {
  const c = CK.get(it.id);
  if (!c?.data) return "";
  if (c.phase === "told") return ckToldHTML(c);
  const d = c.data, tx = d.transmission, can = ckCanPick(d), seen = d.same;
  // Asked just now, Transmission's word stands; else the last scan's.
  if (tx.has || (!can && seen?.in_client)) {
    const where = tx.has ? `${tx.has.added_at ? `Added ${fmtWhen(tx.has.added_at)}, ` : ""}${tx.has.doing}${tx.has.percent < 100 ? ` at ${tx.has.percent}%` : ""}, in <span class="p">${esc(tx.has.folder)}</span>.` : `On ${esc(diskWhere(seen))} at the last scan: <span class="p t">${esc(seen.path ?? seen.name)}</span>.`;
    return `<section class="check" aria-label="Download check"><div class="ck-head">${CK_ICON}<h5 tabindex="-1">This torrent is already in Transmission</h5><p>${where}</p></div>
    <div class="ck-foot"><div class="acts${it.mark === "downloaded" ? " one" : ""}">${it.mark === "downloaded" ? `<button class="primary" data-ck="close">Close</button>` : `<button class="primary" data-ck="keep">Mark Downloaded</button><button data-ck="cancel">Not now</button>`}</div><p class="hint">Nothing was sent: Transmission would only say it has it.</p></div></section>`;
  }
  const owned = d.files.filter(f => f.copy), fresh = d.files.filter(f => !f.copy && !f.small), small = d.files.filter(f => f.small);
  const bytes = list => list.reduce((n, f) => n + f.size_bytes, 0), mainN = owned.length + fresh.length, haveAll = owned.length === mainN;
  const head = owned.length ? (haveAll ? `You already have ${mainN === 1 ? "this file" : `all ${mainN} of these files`}` : `You already have ${owned.length} of these ${mainN} files`)
    : d.release.length ? "You have this release from another upload" : "You had this torrent before";
  const usable = owned.filter(f => ckUsable(d, f)), helper = !!d.agent?.on;
  const sets = can && owned.length > 1 ? `<div class="sets">Set all to <button class="linkbtn" data-ckset="suggest">bbt's suggestion</button>${helper && usable.length ? `<button class="linkbtn" data-ckset="use">use my copy</button>` : ""}<button class="linkbtn" data-ckset="skip">skip</button><button class="linkbtn" data-ckset="get">download</button></div>` : "";
  const shown = c.showAll ? fresh : fresh.slice(0, CK_SHOW);
  const t = ckTally(c), nothing = !t.bytes && !t.use, sending = c.phase === "sending";
  const will = [t.use ? `use your copy of <b>${plural(t.use, "file")}, ${fmtBytes(t.useBytes)}</b>` : "", t.bytes ? `download <b>${ckGetText(t)}</b>` : "", t.skip ? `skip <b>${t.skip}</b>` : ""].filter(Boolean);
  const room = tx.room, over = room && t.bytes > room.free_bytes;
  const all = bytes(d.files);
  const foot = can ? `
      ${c.error ? `<p class="ck-err" role="alert">${CK_ICON}<span>${esc(c.error)} Nothing was sent, and your choices are kept. <button class="linkbtn" data-ck="save">Save the .torrent file instead</button> (that way every file downloads).</span></p>` : ""}
      <p class="ck-sum">${nothing ? (haveAll ? "Nothing to download: you have it all." : "Nothing is chosen to download.") : `Transmission will ${listAnd(will)}.${t.bytes ? "" : " Nothing is downloaded, and it takes no more room on disk."}`}</p>
      ${!t.bytes || !room ? "" : `<p class="ck-space${over ? " over" : ""}">${over ? `That is ${fmtBytes(t.bytes - room.free_bytes)} more than the ${fmtBytes(room.free_bytes)} free in ` : `Takes ${fmtBytes(t.bytes)} of the ${fmtBytes(room.free_bytes)} free in `}<span class="p">${esc(room.folder)}</span>.</p>`}
      <div class="acts">${nothing ? `<button class="primary" data-ck="keep">Mark Downloaded, send nothing</button>` : `<button class="primary" data-ck="send" ${sending ? "disabled" : ""}>${sending ? "Sending…" : c.error ? "Try again" : "Send to Transmission"}</button>`}<button data-ck="cancel">Not now</button></div>
      ${t.skip && !nothing ? `<p class="hint">A skipped file can still leave a few MB on disk where it shares a piece with a file you download.</p>` : ""}
      ${usable.length && !helper ? `<p class="hint">bbt could seed ${usable.length === 1 ? "the file you have" : `${usable.length} of the files you have`} from your copy, with no download and no second copy on disk. ${ckHelper(d.agent)}</p>` : ""}`
    : `
      <p class="ck-warn" role="status">${CK_ICON}<span>${tx.on ? esc(tx.error) : "bbt has no address for Transmission (TRANSMISSION_RPC_URL in .env)."} Without it bbt can't leave files out. <button class="linkbtn" data-ck="again">Check again</button></span></p>
      <p class="ck-sum">Saving the .torrent file downloads <b>every file, ${fmtBytes(all)}</b>.</p>
      <div class="acts"><button class="primary" data-ck="save">Save the .torrent file</button><button data-ck="cancel">Not now</button></div>
      ${haveAll ? `<p class="hint"><button class="linkbtn" data-ck="keep">Mark Downloaded, save nothing</button></p>` : ""}`;
  return `<section class="check" aria-label="Download check">
    <div class="ck-head">${CK_ICON}<h5 tabindex="-1">${head}</h5><p>Nothing has gone to Transmission yet.${can && owned.length ? ` Choose what it does with ${owned.length === 1 ? "it" : "them"}.` : ""}</p></div>
    ${seen ? `<div class="ck-group"><p class="ck-then">This torrent was on ${esc(diskWhere(seen))}: <span class="p t">${esc(seen.path ?? seen.name)}</span>. It is no longer in Transmission.</p></div>` : ""}
    ${owned.length ? `<div class="ck-group"><div class="ck-gh"><h6>You have ${owned.length === 1 ? "this" : "these"}<span>${plural(owned.length, "file")} · ${fmtBytes(bytes(owned))}</span></h6>${sets}</div>
      <ul class="ck-files">${owned.map(f => ckFileHTML(it.id, f, c)).join("")}</ul></div>` : ""}
    ${d.release.length ? `<div class="ck-group"><div class="ck-gh"><h6>Other uploads of this release<span>other files</span></h6></div>
      <ul class="ck-files">${d.release.map(r => `<li class="ck-file"><span class="f">${esc(r.name)}</span><span class="s">${fmtBytes(r.size_bytes)}</span><div class="ck-match"><b>${esc(diskWhere(r))}</b><span>${diskState(r)}</span><span class="p t">${esc(r.path ?? "")}</span></div></li>`).join("")}</ul></div>` : ""}
    ${fresh.length ? `<div class="ck-group"><div class="ck-gh"><h6>${owned.length ? "New to you" : "In this torrent"}<span>${plural(fresh.length, "file")} · ${fmtBytes(bytes(fresh))}</span></h6>${can && fresh.length > 1 ? `<div class="sets"><button class="linkbtn" data-cknew="all">all</button><button class="linkbtn" data-cknew="none">none</button></div>` : ""}</div>
      ${shown.map(f => `<label class="ck-new${can ? "" : " still"}">${can ? `<input type="checkbox" data-ckpick="${f.idx}" ${c.choice.get(f.idx) === "get" ? "checked" : ""}>` : "<i></i>"}<span class="f">${esc(ckBase(f.path))}</span><span class="s">${fmtBytes(f.size_bytes)}</span></label>`).join("")}
      ${fresh.length > CK_SHOW ? `<p class="ck-more"><button class="linkbtn" data-ck="more">${c.showAll ? "Show fewer" : `Show ${fresh.length - CK_SHOW} more`}</button></p>` : ""}</div>` : ""}
    ${small.length ? `<div class="ck-group"><label class="ck-new lone${can ? "" : " still"}">${can ? `<input type="checkbox" data-cksmall ${small.every(f => c.choice.get(f.idx) === "get") ? "checked" : ""}>` : "<i></i>"}<span class="f plain" title="${esc(small.slice(0, 12).map(f => ckBase(f.path)).join("\n"))}${small.length > 12 ? "\n…" : ""}">${plural(small.length, "smaller file")}</span><span class="s">${fmtBytes(bytes(small))}</span></label></div>` : ""}
    <div class="ck-foot">${foot}
      <p class="hint">${d.scanned_at ? `Compared with what the scan found ${fmtAgo(d.scanned_at)}.` : "No scan has looked at your disks yet, so bbt only knows what Transmission says."}</p>
    </div></section>`;
}
// Sent, but a copy could not be put in place. The torrent now sits in Transmission waiting
// for you, so this stays, and the torrent stays in its list, until you have seen it.
function ckToldHTML(c) {
  const r = c.told, n = r.failed.length;
  return `<section class="check" aria-label="Download check"><div class="ck-head">${CK_ICON}<h5 tabindex="-1">Sent to Transmission, but bbt couldn't use your copy of ${n === 1 ? "a file" : `${n} files`}</h5><p>The torrent is in Transmission, paused. Nothing has been downloaded.</p></div>
    <div class="ck-group"><ul class="ck-files">${r.failed.map(f => `<li class="ck-file"><span class="f">${esc(ckBase(f.path))}</span><p class="ck-then t">Not used: ${esc(f.error.replace(/\.$/, ""))}.</p></li>`).join("")}</ul></div>
    <div class="ck-foot"><p class="ck-sum">Starting the torrent in Transmission downloads ${n === 1 ? "this file" : "these files"}. To try your copy again, remove the torrent there, then download it here once more.</p>
      ${r.reused ? `<p class="hint">Your copy of ${plural(r.reused, "other file")} is in place, and Transmission is checking it.</p>` : ""}
      <div class="acts one"><button class="primary" data-ck="seen">Mark Downloaded</button></div></div></section>`;
}
// What became of a torrent sent with files taken from your copy.
function ckSentText(t, r) {
  if (!r.reused) return `Sent to Transmission: ${ckGetText(t)}${t.skip ? `, ${t.skip} skipped` : ""}.`;
  const rest = [t.bytes ? `will download ${ckGetText(t)}` : "", t.skip ? `skips ${t.skip}` : ""].filter(Boolean);
  return `Sent to Transmission. It is checking your copy of ${plural(r.reused, "file")}${rest.length ? `, and ${listAnd(rest)}` : ""}.`;
}
// The control that has focus inside the check, to find again after a redraw.
function ckFocusKey() {
  const a = document.activeElement;
  if (!a || !$("#ckBox")?.contains(a)) return null;
  const v = a.dataset;
  return v.ckfile ? `[name="${a.name}"][value="${a.value}"]` : v.ckpick ? `[data-ckpick="${v.ckpick}"]` : "cksmall" in v ? "[data-cksmall]" : v.ck ? `[data-ck="${v.ck}"]` : v.ckset ? `[data-ckset="${v.ckset}"]` : v.cknew ? `[data-cknew="${v.cknew}"]` : ".check h5";
}
// A choice changed: only the check is drawn again, so the rest of the details stay put.
function ckRedraw() {
  const it = S.items.find(i => i.id === S.drawer), box = $("#ckBox");
  if (!it || !box) return;
  const key = ckFocusKey();
  box.innerHTML = checkHTML(it);
  if (key) (box.querySelector(key) ?? box.querySelector(".check h5"))?.focus();
}
// A check started, stopped or ended: its row's tag and the details follow.
function ckChanged(id) {
  if (main.querySelector(`[data-id="${id}"]`) && S.items.some(i => i.id === id)) patchRows([id]);
  if (S.drawer === id) renderDrawer();
}
function ckOpen(id, take = true) {
  if (!take || !S.items.some(i => i.id === id)) {
    ckChanged(id);
    return toast("bbt found something you already have in a torrent. It waits for your choice.", false);
  }
  S.focus = id; ckChanged(id); renderTarget();
  if (S.drawer !== id) openDrawer(id);
  $("#drawerIn").scrollTop = 0;
  // Focus in the check also keeps the sorting keys from landing on this torrent by accident.
  $("#ckBox .check h5")?.focus({preventScroll: true});
  $("#announce").textContent = "bbt found something you already have. Nothing has been sent yet.";
}
// Hand a checked torrent over with nothing left out. Transmission if bbt can reach it, else
// the file bbt kept, saved for the watch folder: the same download either way.
async function ckDeliver(id, d) {
  let why = "";
  if (ckCanPick(d)) {
    try {
      const r = await api("POST", `/api/torrents/${id}/send`, {hash: d.hash, skip: []});
      return r.duplicate ? "Transmission already has this torrent. Nothing changed." : d.scanned_at ? "Sent to Transmission. Nothing in it that you already have." : "Sent to Transmission. No scan has looked at your disks yet, so it wasn't compared.";
    } catch (e) { why = e.message; }
  } else if (d.transmission.on) why = d.transmission.error;
  const name = await saveTorrent(await fetch(`/api/torrents/${id}/file`), id);
  return why ? `${why} Saved ${name} instead.` : `Saved ${name}`;
}
// The torrent is on its way, or you have it: mark it Downloaded, then say what happened.
async function ckDone(id, said) {
  const it = S.items.find(i => i.id === id), marks = it && it.mark !== "downloaded";
  if (marks) await aheadOfPictures(() => setMark([id], "downloaded"));
  // Not in the list on screen any more (you changed lists meanwhile): marked all the same.
  else if (!it) await api("POST", "/api/marks", {ids: [id], mark: "downloaded"}).then(refreshSummary, () => {});
  toast(said, !!marks);
}
async function ckSend(id) {
  const c = CK.get(id);
  if (c?.phase !== "review") return;
  const picked = k => c.data.files.filter(f => c.choice.get(f.idx) === k).map(f => f.idx), t = ckTally(c);
  const reuse = picked("use"), skip = c.data.files.filter(f => !["get", "use"].includes(c.choice.get(f.idx))).map(f => f.idx);
  c.phase = "sending"; c.error = ""; S.downloading.add(id); ckRedraw(); dlButtons(id);
  try {
    const r = await api("POST", `/api/torrents/${id}/send`, {hash: c.data.hash, skip, reuse});
    S.downloading.delete(id);
    if (r.failed?.length) {
      // It is in Transmission all the same, but marking it now would take it off the screen
      // along with what went wrong: it is marked when you have read that.
      c.phase = "told"; c.told = r; ckChanged(id);
      if (S.drawer === id) $("#ckBox .check h5")?.focus({preventScroll: true});
      return toast("Sent to Transmission, paused. bbt couldn't use your copy.", false);
    }
    CK.delete(id); ckChanged(id);
    await ckDone(id, r.duplicate ? "Transmission already has this torrent. Nothing changed." : ckSentText(t, r));
  } catch (e) {
    c.phase = "review"; c.error = e.message; S.downloading.delete(id);
    S.drawer === id ? ckRedraw() : toast(`Not sent. ${e.message}`, false);
  } finally { dlButtons(id); }
}
async function ckSave(id) {
  const c = CK.get(id);
  if (!c?.data) return;
  try {
    const name = await saveTorrent(await fetch(`/api/torrents/${id}/file`), id);
    CK.delete(id); ckChanged(id);
    await ckDone(id, `Saved ${name}. Every file in it downloads.`);
  } catch (e) { toast(`Couldn't save the file. ${e.message}`, false); }
}
async function ckKeep(id) {
  CK.delete(id); ckChanged(id);
  await ckDone(id, "Marked Downloaded. Nothing was sent to Transmission.");
}
function ckCancel(id, quiet = false) {
  CK.delete(id); ckChanged(id);
  if (!quiet) toast("Not sent. bbt kept the .torrent file, so checking again asks the tracker nothing.", false);
}
function ckClick(e) {
  const id = S.drawer, c = CK.get(id);
  if (!c?.data) return false;
  const el = e.target.closest("[data-ck],[data-ckset],[data-cknew]");
  if (!el) return false;
  const v = el.dataset, files = c.data.files;
  if (v.ck === "send") ckSend(id);
  else if (v.ck === "keep") ckKeep(id);
  else if (v.ck === "cancel") ckCancel(id);
  else if (v.ck === "close") ckCancel(id, true);
  else if (v.ck === "seen") { CK.delete(id); ckChanged(id); ckDone(id, "Marked Downloaded. The torrent is paused in Transmission."); }
  else if (v.ck === "save") ckSave(id);
  else if (v.ck === "again") { CK.delete(id); download(id); }
  else if (v.ck === "more") { c.showAll = !c.showAll; ckRedraw(); }
  else if (v.ckset) {
    for (const f of files) {
      const to = v.ckset === "suggest" ? ckSuggest(c.data, f) : v.ckset;
      if (f.copy && (to !== "use" || ckCanUse(c.data, f))) c.choice.set(f.idx, to);
    }
    ckFollow(c); ckRedraw();
  }
  else if (v.cknew) { for (const f of files) if (!f.copy && !f.small) c.choice.set(f.idx, v.cknew === "all" ? "get" : "skip"); ckFollow(c); ckRedraw(); }
  return true;
}
function ckPick(e) {
  const c = CK.get(S.drawer), el = e.target, v = el.dataset;
  if (c?.phase !== "review") return;
  if (v.ckfile) c.choice.set(+v.ckfile, el.value);
  else if (v.ckpick) c.choice.set(+v.ckpick, el.checked ? "get" : "skip");
  else if ("cksmall" in v) { c.smallOwn = true; for (const f of c.data.files) if (f.small) c.choice.set(f.idx, el.checked ? "get" : "skip"); }
  else return;
  ckFollow(c); ckRedraw();
}

/* ===== screenshot viewer ===== */
const V = {images: [], i: 0, opener: null, full: false, dragged: false};
const viewerOpen = () => !$("#lightbox").hidden;
function showShot() {
  const n = V.images.length, url = V.images[V.i];
  zoomReset(false);
  $("#lbImg").src = pic(url);
  $("#lbStage").scrollTo(0, 0);
  $("#lbOpen").href = url;
  $("#lbCount").textContent = `${V.i + 1} / ${n}`;
  $(".lb-prev").hidden = $(".lb-next").hidden = n < 2;
  for (const d of [-1, 1]) new Image().src = pic(V.images[(V.i + d + n) % n]); // preload neighbours
}
// With Blur posters on, screenshots stay blurred until shown on purpose (v or a click).
const viewerBlurred = () => document.body.classList.contains("blur") && !$("#lightbox").classList.contains("reveal");
function revealShots(on) {
  $("#lightbox").classList.toggle("reveal", on);
  $("#lbReveal").hidden = !viewerBlurred();
  $("#lbImg").title = viewerBlurred() ? `Click to show (${keyOf("lbReveal")})` : V.full ? `Drag to move, click to fit (${keyOf("lbFull")})` : `Click for full size (${keyOf("lbFull")})`;
}
function openViewer(images, i) {
  if (!images.length) return;
  V.images = images; V.i = i; V.opener = document.activeElement;
  $("#lightbox").hidden = false; revealShots(false); showShot(); $(".lb-close").focus();
}
function closeViewer() { zoomReset(false); setFull(false); revealShots(false); $("#lightbox").hidden = true; $("#lbImg").removeAttribute("src"); V.opener?.focus?.(); }
function setFull(on) {
  if (on) zoomReset(false);
  V.full = on; V.dragged = false; $("#lightbox").classList.toggle("full", on);
  $("#lbSize").setAttribute("aria-pressed", on); $("#lbSize").textContent = on ? "Fit to screen" : "Full size";
  revealShots($("#lightbox").classList.contains("reveal"));
}
function stepViewer(d) { const n = V.images.length; if (n > 1) { V.i = (V.i + d + n) % n; showShot(); } }
$("#lightbox").addEventListener("click", e => {
  const act = e.target.closest("[data-lb]")?.dataset.lb;
  if (act === "prev") stepViewer(-1);
  else if (act === "next") stepViewer(1);
  else if (act === "size") setFull(!V.full);
  else if (act === "reveal") revealShots(true);
  else if (e.target.id === "lbImg") { if (viewerBlurred()) revealShots(true); else if (!V.dragged && !V.touch) setFull(!V.full); }
  else if (act === "close" || e.target.id === "lightbox" || (e.target.id === "lbStage" && !V.full && !V.dragged)) closeViewer();
});
// drag to move a full-size image; a click without movement toggles the size
$("#lbStage").addEventListener("mousedown", e => {
  if (!V.full || e.button !== 0) return;
  e.preventDefault();
  const st = $("#lbStage"), x = e.clientX, y = e.clientY, sl = st.scrollLeft, stp = st.scrollTop;
  V.dragged = false; st.classList.add("drag");
  const move = m => {
    if (Math.abs(m.clientX - x) + Math.abs(m.clientY - y) > 4) V.dragged = true;
    st.scrollLeft = sl - (m.clientX - x); st.scrollTop = stp - (m.clientY - y);
  };
  const up = () => { st.classList.remove("drag"); removeEventListener("mousemove", move); removeEventListener("mouseup", up); };
  addEventListener("mousemove", move); addEventListener("mouseup", up);
});
// Touch: pinch to zoom, drag to pan while zoomed, double-tap to zoom in or back out.
// A one-finger swipe changes the screenshot only at normal size.
const Z = {s:1, x:0, y:0, pts:new Map(), start:null, pinched:false, tapT:0, tapX:0, tapY:0};
function zoomApply(animate) {
  const img = $("#lbImg");
  img.style.transition = animate ? "transform .2s ease" : "none";
  img.style.transform = Z.s === 1 ? "" : `translate(${Z.x}px, ${Z.y}px) scale(${Z.s})`;
  $("#lightbox").classList.toggle("zoomed", Z.s > 1);
}
function zoomReset(animate) { Z.s = 1; Z.x = Z.y = 0; zoomApply(animate); }
// Where the image sits unzoomed (transform-origin is its top-left corner).
function zoomBase() { const r = $("#lbImg").getBoundingClientRect(); return {left: r.left - Z.x, top: r.top - Z.y}; }
// Scale to s while the picture point under (fromX, fromY) moves to (toX, toY).
function zoomAround(s, from, to, st) {
  const ux = (from.x - st.base.left - st.x) / st.s, uy = (from.y - st.base.top - st.y) / st.s;
  Z.s = s; Z.x = to.x - st.base.left - s * ux; Z.y = to.y - st.base.top - s * uy;
}
const touchMid = () => {
  const p = [...Z.pts.values()];
  return p.length > 1 ? {x: (p[0].x + p[1].x) / 2, y: (p[0].y + p[1].y) / 2, d: Math.hypot(p[0].x - p[1].x, p[0].y - p[1].y)} : {...p[0], d: 0};
};
function zoomStart() { Z.start = {s: Z.s, x: Z.x, y: Z.y, base: zoomBase(), m: touchMid()}; }
const stage = $("#lbStage");
stage.addEventListener("pointerdown", e => {
  V.touch = e.pointerType === "touch"; // touch taps also fire mouse events, so ask the pointer
  if (!V.touch || V.full) return;
  if (!Z.pts.size) { V.dragged = false; Z.pinched = false; }
  Z.pts.set(e.pointerId, {x: e.clientX, y: e.clientY});
  if (Z.pts.size > 1) Z.pinched = true;
  zoomStart();
});
stage.addEventListener("pointermove", e => {
  if (!Z.pts.has(e.pointerId)) return;
  Z.pts.set(e.pointerId, {x: e.clientX, y: e.clientY});
  const st = Z.start, m = touchMid();
  if (Z.pts.size > 1 || Math.hypot(m.x - st.m.x, m.y - st.m.y) > 8) V.dragged = true;
  if (Z.pts.size > 1 && st.m.d) { zoomAround(Math.min(6, Math.max(1, st.s * m.d / st.m.d)), st.m, m, st); zoomApply(false); }
  else if (Z.s > 1) { Z.x = st.x + m.x - st.m.x; Z.y = st.y + m.y - st.m.y; zoomApply(false); }
});
const zoomEnd = e => {
  if (!Z.pts.has(e.pointerId)) return;
  const st = Z.start;
  Z.pts.delete(e.pointerId);
  if (Z.pts.size) return zoomStart(); // one finger lifted: carry on with the other
  if (Z.s < 1.05) zoomReset(true);
  if (e.type === "pointercancel" || Z.pinched) return;
  const dx = e.clientX - st.m.x, dy = e.clientY - st.m.y;
  if (Z.s === 1 && Math.abs(dx) > 40 && Math.abs(dx) > Math.abs(dy)) return stepViewer(dx < 0 ? 1 : -1);
  if (V.dragged || e.target.id !== "lbImg") return;
  const now = Date.now();
  if (now - Z.tapT < 300 && Math.hypot(e.clientX - Z.tapX, e.clientY - Z.tapY) < 30) {
    Z.tapT = 0;
    if (Z.s > 1) zoomReset(true);
    else { const p = {x: e.clientX, y: e.clientY}; zoomAround(2.5, p, p, {s: 1, x: 0, y: 0, base: zoomBase()}); zoomApply(true); }
  } else { Z.tapT = now; Z.tapX = e.clientX; Z.tapY = e.clientY; }
};
stage.addEventListener("pointerup", zoomEnd);
stage.addEventListener("pointercancel", zoomEnd);

/* ===== session tally: what you sorted since opening bbt ===== */
const tally = (() => { try { return JSON.parse(sessionStorage.getItem("bbt_tally")) ?? {}; } catch { return {}; } })();
function count(mark, n) {
  if (!mark) return;
  tally[mark] = Math.max(0, (tally[mark] ?? 0) + n);
  sessionStorage.setItem("bbt_tally", JSON.stringify(tally));
}
function tallyHTML() {
  const done = Object.keys(MARKS).filter(k => tally[k]);
  const sum = done.reduce((a, k) => a + tally[k], 0);
  if (!sum) return "";
  const words = {viewed:"viewed", view_later:"to view later", download_later:"to download", downloaded:"downloaded"};
  const jump = tally.download_later ? `<button data-view="download_later" class="ghost">Open Download later</button>` : "";
  return `<p class="tally">You sorted <b>${plural(sum, "torrent")}</b> this session: ${done.map(k => `<span style="color:${MARKS[k].c}">${tally[k]} ${words[k]}</span>`).join(", ")}.</p>${jump}`;
}

/* ===== sorting calendar: torrents sorted per day over the last 12 weeks ===== */
async function fillActivity() {
  const els = document.querySelectorAll("[data-activity]");
  if (!els.length) return;
  if (!activity) {
    try {
      const r = await api("GET", `/api/activity?days=84&offset=${-new Date().getTimezoneOffset() * 60}`);
      activity = {today: r.today, days: new Map(r.days.map(d => [d.day, d.n]))};
    } catch { return; }
  }
  const html = activityHTML(activity);
  for (const el of document.querySelectorAll("[data-activity]")) el.innerHTML = html;
}
function activityHTML({today, days}) {
  const n = d => days.get(d) ?? 0;
  const date = d => new Date(d * 864e5); // read with getUTC*: day numbers already include the zone
  // Columns are weeks, Monday on top; the last column is this week.
  const monday = today - (date(today).getUTCDay() + 6) % 7;
  const first = monday - 11 * 7;
  const max = Math.max(1, ...days.values());
  // Square root, so one big day doesn't wash out the ordinary ones.
  const level = v => v ? Math.min(4, Math.ceil(Math.sqrt(v / max) * 4)) : 0;
  const fmt = d => date(d).toLocaleDateString(undefined, {weekday: "short", day: "numeric", month: "short", timeZone: "UTC"});
  let cells = "";
  for (let d = first; d < monday + 7; d++) {
    const v = n(d);
    cells += d > today ? `<i class="future"></i>` : `<i class="l${level(v)}${d === today ? " today" : ""}" title="${fmt(d)}: ${v ? `${v} sorted` : "nothing sorted"}"></i>`;
  }
  // A streak survives a day you haven't sorted yet: it counts back from yesterday then.
  let streak = 0;
  for (let d = n(today) ? today : today - 1; n(d); d--) streak++;
  let total = 0;
  for (const v of days.values()) total += v;
  const line = streak > 1 ? `<b>${streak}-day streak</b>${n(today) ? "" : ". Sort one today to keep it"}`
    : n(today) ? `<b>${plural(n(today), "torrent")}</b> sorted today` : `Nothing sorted today yet`;
  return `<div class="cal" role="img" aria-label="${plural(total, "torrent")} sorted in the last 12 weeks">${cells}</div><p>${line} · ${plural(total, "torrent")} in 12 weeks</p>`;
}

/* ===== marking ===== */
let toastT;
function hideToast() { clearTimeout(toastT); $("#toast").classList.remove("show"); }
// The toast sits just above whatever controls are at the bottom, so it never covers them.
function placeToast() {
  const sheet = $("#drawer").classList.contains("open") && matchMedia("(max-width:760px)").matches ? $("#drawer .states") : null;
  const anchor = SW.open ? $("#swActs") : IR.open ? (matchMedia("(max-width:760px)").matches ? $("#irFoot") : $("#irActs")) : sheet ?? $(".bar-wrap");
  const top = anchor?.getBoundingClientRect().top;
  $("#toast").style.bottom = top > 0 ? `${Math.round(innerHeight - top + 10)}px` : "";
}
function toast(msg, undo = true) {
  placeToast();
  $("#toastMsg").textContent = msg; $("#undoBtn").hidden = !undo;
  $("#toast").classList.add("show"); clearTimeout(toastT);
  toastT = setTimeout(() => $("#toast").classList.remove("show"), touch() ? 8000 : 4500);
}
const leaves = mark => !mixedView() && (unmarkedView() ? mark !== null : mark !== S.view);
async function setMark(ids, mark, {advance = false} = {}) {
  const here = new Set(S.items.map(i => i.id));
  ids = ids.filter(id => here.has(id));
  if (!ids.length) return;
  const idx = flat.findIndex(i => i.id === S.focus), set = new Set(ids);
  const leaving = leaves(mark);
  if (leaving || advance) {
    const rest = flat.slice(idx + 1).find(i => !set.has(i.id)) || flat.slice(0, Math.max(idx, 0)).reverse().find(i => !set.has(i.id));
    S.focus = leaving ? rest?.id ?? null : (flat[idx + 1]?.id ?? S.focus);
  }
  selClear();
  // The rows leave while bbt saves the mark, not after it has: the key answers at once.
  const nodes = leaving && ids.length < 60 && !reduced() ? [...rowEls(ids).values()] : [];
  nodes.forEach(n => n.classList.add("leaving"));
  const gone = nodes.length ? new Promise(r => setTimeout(r, 260)) : null;
  let res;
  try {
    const save = api("POST", "/api/marks", {ids, mark});
    saving = Promise.allSettled([saving, save]);
    res = await save;
  } catch (e) { nodes.forEach(n => n.classList.remove("leaving")); toast(`Couldn't save. ${e.message}`, false); return load(); }
  const change = {kind: "mark", previous: res.previous, mark};
  pushUndo(change);
  count(mark, ids.length);
  await gone;
  if (change.undone) return; // Undo was quicker: the list is loaded again, with them in it
  marksChanged(ids, mark);
  if (leaving) S.items = S.items.filter(i => !set.has(i.id));
  else S.items.forEach(i => { if (set.has(i.id)) i.mark = mark; });
  patchRows(ids); scrollFocus(); refreshSummary().then(() => document.querySelector(`.bin[data-mark="${mark}"]`)?.classList.add("bump"));
  const where = mark ? MARKS[mark].label : "New";
  toast(`${plural(ids.length, "torrent")} moved to ${where}`);
}
// Every change can be undone, newest first, back through the last UNDO_MAX of them.
const UNDO_MAX = 50;
function pushUndo(u) { if (u.previous?.length) { S.undos.push(u); if (S.undos.length > UNDO_MAX) S.undos.shift(); } }
let undoChain = Promise.resolve();
let saving = Promise.resolve(); // marks on their way to bbt: Undo waits for them, or it would take back the change before
const undo = () => (undoChain = undoChain.then(() => saving).then(undoOne)); // presses in a row undo one change each, in order
async function undoOne() {
  const u = S.undos.pop();
  if (!u) return toast("Nothing left to undo", false);
  u.undone = true;
  const {kind, previous: prev, mark} = u;
  if (kind === "mark") count(mark, -prev.length);
  const key = kind === "mark" ? "mark" : "stars";
  const byValue = new Map();
  for (const p of prev) { const k = p[key] ?? ""; if (!byValue.has(k)) byValue.set(k, []); byValue.get(k).push(p.id); }
  try { for (const [v, ids] of byValue) await api("POST", kind === "mark" ? "/api/marks" : "/api/ratings", {ids, [key]: v === "" ? null : v}); }
  catch (e) { toast(`Undo failed. ${e.message}`, false); }
  S.focus = prev[0].id; historyCache.clear();
  await load(); scrollFocus();
  if (IR.open) await irRequeue({keep:true, undone: prev.map(p => p.id)}); // they are waiting in the queue again
  const left = S.undos.length;
  toast(left ? `Change undone. ${plural(left, "more change")} to undo` : "Change undone. Nothing left to undo", left > 0);
}
/* ===== selecting: the checkboxes, the select key, and dragging a box ===== */
// Select one or let go of it, and show that on its row or poster.
function selOne(id, on, el) {
  on ? S.sel.add(id) : S.sel.delete(id);
  if (!el) return;
  el.classList.toggle("picked", on); el.setAttribute("aria-selected", on);
  const box = el.querySelector(".sel"); if (box) box.checked = on;
}
function selSet(ids, on) { const els = rowEls(ids); for (const id of ids) selOne(id, on, els.get(id)); }
function selFlip(id) { selSet([id], !S.sel.has(id)); renderTarget(); }
function selClear() { if (S.sel.size) selSet([...S.sel], false); }

/* Press the mouse on the list and drag: a box opens, and every torrent it touches is selected.
   Shift adds to what is selected, Cmd or Ctrl turns each one over, Esc puts all back as it was.
   The corner where it began is a place in the list, not on the screen, so it stays there while
   the list scrolls. A finger scrolls the list as ever: there the checkboxes select. */
const BX = {on: false, press: null, ended: false};
const BX_START = 5, BX_EDGE = 56; // px to move before it is a drag; px from the edge where the list scrolls
// The rows or posters that lie in this part of the screen, by id, in list order. Nothing is
// measured but the ones at its edges: it is asked for on every frame, over thousands.
function boxed(l, t, r, b) {
  const out = new Map(), rect = el => el.getBoundingClientRect();
  // Of things that lie below each other, `step` side by side: the first for which `past` holds.
  const first = (els, step, past) => {
    let lo = 0, hi = Math.ceil(els.length / step);
    while (lo < hi) { const m = (lo + hi) >> 1; past(rect(els[m * step])) ? hi = m : lo = m + 1; }
    return lo;
  };
  const take = (els, cols, c0, c1) => {
    const end = first(els, cols, x => x.top >= b);
    for (let i = first(els, cols, x => x.bottom > t); i < end; i++)
      for (let c = c0; c <= c1; c++) { const el = els[i * cols + c]; if (el) out.set(+el.dataset.id, el); }
  };
  document.body.offsetHeight; // measuring a list that isn't laid out yet is slow in Safari
  for (const list of main.querySelectorAll(".group [role=listbox]")) {
    const at = rect(list), els = list.children;
    if (at.bottom <= t || !els.length) continue;
    if (at.top >= b) break;
    if (!S.grid) { for (const block of els) { const k = rect(block); if (k.bottom > t && k.top < b) take(block.children, 1, 0, 0); } continue; }
    const top = rect(els[0]).top;
    let cols = 1; while (cols < els.length && rect(els[cols]).top === top) cols++;
    let c0 = -1, c1 = -1;
    for (let c = 0; c < cols; c++) { const k = rect(els[c]); if (k.right > l && k.left < r) { if (c0 < 0) c0 = c; c1 = c; } }
    if (c0 >= 0) take(els, cols, c0, c1);
  }
  return out;
}
function bxDraw() {
  const m = main.getBoundingClientRect(), y0 = BX.y - main.scrollTop;
  const l = Math.min(BX.x, BX.px), r = Math.max(BX.x, BX.px), t = Math.min(y0, BX.py), b = Math.max(y0, BX.py);
  const now = boxed(l, t, r, b), was = BX.now, n = S.sel.size;
  for (const [id, el] of now) if (!was.has(id)) selOne(id, BX.how !== "flip" || !BX.before.has(id), el);
  // Out of the box again: as it was before. A list drawn anew meanwhile has other rows.
  for (const [id, el] of was) if (!now.has(id)) selOne(id, BX.how !== "only" && BX.before.has(id), el.isConnected ? el : main.querySelector(`[data-id="${id}"]`));
  BX.now = now;
  if (S.sel.size !== n) renderTarget();
  // The box is drawn no further than the list.
  const s = $("#band").style, x = Math.max(l, m.left), y = Math.max(t, m.top);
  s.transform = `translate(${x}px, ${y}px)`; s.width = `${Math.max(0, Math.min(r, m.right) - x)}px`; s.height = `${Math.max(0, Math.min(b, m.bottom) - y)}px`;
}
// Once a frame while dragging: near the top or bottom edge the list scrolls, faster further out.
function bxFrame(at) {
  if (!BX.on) return;
  const m = main.getBoundingClientRect(), ms = Math.min(50, at - (BX.at || at)); BX.at = at;
  const over = BX.py < m.top + BX_EDGE ? BX.py - m.top - BX_EDGE : BX.py > m.bottom - BX_EDGE ? BX.py - m.bottom + BX_EDGE : 0;
  if (over) main.scrollTop += Math.sign(over) * Math.min(4000, 150 + Math.abs(over) * 18) * ms / 1000;
  if (BX.moved || main.scrollTop !== BX.top) { BX.moved = false; BX.top = main.scrollTop; bxDraw(); }
  requestAnimationFrame(bxFrame);
}
function bxStart() {
  const {x, y, how, pointer} = BX.press;
  if (how === "only") selClear();
  Object.assign(BX, {on: true, press: null, how, before: BX.press.before, x, y, now: new Map(), at: 0, top: -1, moved: true});
  try { main.setPointerCapture(pointer); } catch { /* let go already */ }
  getSelection()?.removeAllRanges();
  $("#band").hidden = false;
  requestAnimationFrame(bxFrame);
}
function bxEnd(keep) {
  BX.press = null;
  if (!BX.on) return;
  if (keep && BX.moved) bxDraw(); // where the mouse was let go
  BX.on = false;
  if (!keep) { selClear(); selSet([...BX.before], true); }
  $("#band").hidden = true;
  BX.ended = true; setTimeout(() => { BX.ended = false; }, 0); // the click that comes with letting go
  if (keep && S.sel.size) pick();
  renderTarget();
  $("#announce").textContent = S.sel.size ? `${plural(S.sel.size, "torrent")} selected.` : "Nothing selected.";
}
main.addEventListener("pointerdown", e => {
  if (e.pointerType !== "mouse" || e.button || BX.on || e.target.closest("button, a, select, input:not(.sel)")) return;
  const m = main.getBoundingClientRect();
  if (main.scrollHeight > main.clientHeight && e.clientX > m.right - 14) return; // the scroll bar
  BX.press = {x: e.clientX, y: e.clientY + main.scrollTop, sy: e.clientY, how: e.metaKey || e.ctrlKey ? "flip" : e.shiftKey ? "add" : "only", before: new Set(S.sel), pointer: e.pointerId};
});
addEventListener("pointermove", e => {
  if (!BX.on && !BX.press) return;
  if (!(e.buttons & 1)) return bxEnd(true); // let go where bbt couldn't see it
  BX.px = e.clientX; BX.py = e.clientY; BX.moved = true;
  if (BX.press && Math.hypot(e.clientX - BX.press.x, e.clientY - BX.press.sy) > BX_START) bxStart();
});
addEventListener("pointerup", () => bxEnd(true));
for (const ev of ["pointercancel", "blur", "contextmenu"]) addEventListener(ev, () => bxEnd(ev === "blur"));
addEventListener("pointerdown", () => { BX.ended = false; }, true); // a new press is a click of its own
addEventListener("click", e => { if (BX.ended) { e.preventDefault(); e.stopPropagation(); } }, true);
addEventListener("keydown", e => { if (!BX.on) return; e.preventDefault(); e.stopPropagation(); if (e.key === "Escape") bxEnd(false); }, true);
// The drag selects torrents, not words, and carries no poster off. Not with user-select: none,
// as Safari then looks through the whole list for words it may select each time the mouse moves.
main.addEventListener("selectstart", e => { if (BX.press || BX.on) e.preventDefault(); });
main.addEventListener("dragstart", e => e.preventDefault());

/* By touch: hold a torrent to select it, then a tap adds or takes out, until none is left. */
const HOLD_MS = 420;
let holdT = 0, holdAt;
main.addEventListener("pointerdown", e => {
  clearTimeout(holdT);
  const el = e.pointerType !== "mouse" && e.isPrimary && !e.target.closest("button, a, .selbox") && e.target.closest("[data-id]");
  if (!el) return;
  holdAt = [e.clientX, e.clientY];
  holdT = setTimeout(() => { BX.ended = true; navigator.vibrate?.(10); selFlip(+el.dataset.id); }, HOLD_MS); // `ended`: letting go is no tap
});
addEventListener("pointermove", e => { if (holdT && holdAt && Math.hypot(e.clientX - holdAt[0], e.clientY - holdAt[1]) > 10) { clearTimeout(holdT); holdT = 0; } });
for (const ev of ["pointerup", "pointercancel"]) addEventListener(ev, () => { clearTimeout(holdT); holdT = 0; });
main.addEventListener("contextmenu", e => { if (touch() && e.target.closest("[data-id]")) e.preventDefault(); }); // Android's own menu for a held picture

const targets = () => S.sel.size ? [...S.sel] : S.focus ? [S.focus] : [];
// Safari doesn't scroll to a row it hasn't drawn yet unless the list was laid out first: reading a size does that.
function showRow(el) { if (el) { document.body.offsetHeight; el.scrollIntoView({block:"nearest"}); } }
function scrollFocus() { if (S.focus) showRow(rowEl(S.focus)); }
// How wide a poster is now: with it the browser knows how tall the ones off screen are (.card).
function sizeCards() {
  const cards = S.grid && main.querySelector(".cards"); if (!cards) return;
  const w = parseFloat(getComputedStyle(cards).gridTemplateColumns) + "px"; // the first column
  if (parseFloat(w) && main.style.getPropertyValue("--card") !== w) main.style.setProperty("--card", w);
}
new ResizeObserver(sizeCards).observe(main);
function gridCols() {
  const cards = [...main.querySelectorAll(".card")];
  if (!cards.length) return 1;
  const top = cards[0].offsetTop;
  return Math.max(1, cards.findIndex(c => c.offsetTop !== top) === -1 ? cards.length : cards.findIndex(c => c.offsetTop !== top));
}
function move(d) {
  const i = flat.findIndex(x => x.id === S.focus);
  const n = flat[Math.max(0, Math.min(flat.length - 1, i + d))];
  if (!n) return;
  S.focus = n.id;
  const el = rowEl(n.id);
  paintFocus(el); showRow(el);
  pick(); renderTarget(); announce(n);
  if (S.drawer) openDrawer(n.id, {delay: FOLLOW_MS});
}
/* ===== bulk "mark viewed" =====
   Only unmarked torrents, and only in the lists that hold them (New, Everything),
   so a curated list can never be swept into Viewed. Big batches need a second press. */
const BULK_CONFIRM = 20;
let bulkArm = null; // {g, timer}
const bulkable = () => S.view === "new" || S.view === "all";
const bulkIdsOf = g => shown.find(x => x.key === g)?.items.filter(i => !i.mark).map(i => i.id) ?? [];
// Rows are not tab stops (j/k move focus), so a live region reads the focused torrent.
function announce(it) {
  const i = flat.indexOf(it);
  $("#announce").textContent = `${clean(it.title)}. ${fmtSize(it.size_bytes)}. ${MARKS[it.mark]?.label ?? "New"}. ${i + 1} of ${flat.length}.`;
}
const groupOf = id => shown.find(g => g.items.some(i => i.id === id))?.key;
function bulkButton(g, n) {
  const armed = bulkArm?.g === g;
  return `<button data-bulk="${esc(g)}" class="${armed ? "armed" : ""}">${armed ? `Confirm: mark ${n} viewed` : `Mark ${n} viewed`}</button>`;
}
function disarmBulk() {
  if (!bulkArm) return;
  const {g} = bulkArm; clearTimeout(bulkArm.timer); bulkArm = null; hideToast();
  const b = main.querySelector(`[data-bulk="${CSS.escape(g)}"]`);
  if (b) b.outerHTML = bulkButton(g, bulkIdsOf(g).length);
}
function bulkViewed(g) {
  if (!bulkable() || g == null) return;
  const ids = bulkIdsOf(g);
  if (!ids.length) return;
  if (ids.length > BULK_CONFIRM && bulkArm?.g !== g) {
    disarmBulk();
    bulkArm = {g, timer: setTimeout(disarmBulk, 5000)};
    const b = main.querySelector(`[data-bulk="${CSS.escape(g)}"]`);
    if (b) b.outerHTML = bulkButton(g, ids.length);
    return toast(touch() ? `Tap Confirm to move ${plural(ids.length, "torrent")} to Viewed.` : `Move ${plural(ids.length, "torrent")} to Viewed? Press ${keyOf("bulk")} again or click Confirm.`, false);
  }
  disarmBulk();
  setMark(ids, "viewed"); // its own toast (with Undo) replaces the confirm prompt
}

/* ===== swipe mode: one new torrent at a time =====
   Pass, Later and Keep are the Viewed, View later and Download later marks.
   The pile is the New list as filtered when swipe mode opens. A card is on the pile
   while it has no mark, so Undo puts it straight back on top. */
const SW = {open:false, order:[], pending:new Set(), cur:null, photo:0, revealed:false, fetchT:null, drag:false, leaving:false, pf:null, pfStop:false};
const SW_DIR = {viewed:[-1, 0], view_later:[0, -1], download_later:[1, 0], downloaded:[0, 1]};
const SW_STAMP = {viewed:"Pass", view_later:"Later", download_later:"Keep"};
const reduced = () => matchMedia("(prefers-reduced-motion: reduce)").matches;
/* ===== image review =====
   One image at a time: Keep or Skip. A torrent's images are its poster, then its screenshots
   (swSlides). One kept image sends the torrent to Download later; every image skipped sends it
   to Viewed. Nothing is marked until Apply posts one batch per mark, so each batch is one entry
   in the usual undo list. The queue is what the bar picks from bbt's own lists: no tracker read. */
const IR = {
  open:false, Q:[], byId:new Map(), slides:new Map(), ti:0, ii:0,
  // "id:i" -> keep | skip; "id:*" -> one image of the torrent was kept under the first-Keep rule
  D:new Map(), undo:[], done:new Set(), marked:0, // marked: torrents this session sent to the server
  src:new Set(["new"]), since:"3d", order:"new", n:{},
  firstKeep:localStorage.getItem("bbt_ir_first_keep") !== "0",
  loading:true, error:null, finished:false, busy:false, drag:false, pending:false, applying:false,
  // held: staying on a torrent because its screenshots may still turn up
  revealed:false, held:false, fetchFor:null, fetchT:null, verT:null, sumT:null,
  dirty:new Set(), dirtyT:0, sumSoonT:0, run:0, warmRun:0, warmTotal:0, warmDone:0, undoBase:0, lastShot:null, said:"",
};
const IR_SRC = [["new","New","var(--new)"], ["view_later","View later","var(--watch)"], ["download_later","Download later","var(--get)"], ["top","Most seeded (30+)", "var(--top)"]];
// Days back from the start of today, counted as the From menu counts them.
const IR_SINCE = {all:null, today:0, "3d":2, "7d":6};
const IR_SEEDS = 30, IR_LINE = 110; // what counts as most seeded; the drag that decides
// Most seeded offers torrents not yet passed on or downloaded, whatever list they wait in.
const IR_INBOX = new Set([null, "view_later", "download_later"]);
const IR_V = {download_later:["Download later", "var(--get)"], viewed:["Viewed", "var(--viewed)"]};
const IR_OPEN = ["Open", "var(--faint)"], IR_NONE = ["No images", "var(--faint)"];
// Known image count for "Fewest images": torrents whose screenshots aren't looked up yet go last.
const irCount = it => (detailsCache.has(it.id) ? 0 : 1000) + swSlides(it).length;
const IR_SORT = {
  new: (a, b) => b.uploaded_at - a.uploaded_at || a.id - b.id,
  seed: (a, b) => b.seeders - a.seeders || b.uploaded_at - a.uploaded_at,
  few: (a, b) => irCount(a) - irCount(b) || b.uploaded_at - a.uploaded_at,
  code: (a, b) => (a.release ?? code(a)).localeCompare(b.release ?? code(b), undefined, {numeric:true}) || a.uploaded_at - b.uploaded_at,
};
function swPile() {
  const byId = new Map(S.items.map(i => [i.id, i]));
  return SW.order.map(id => byId.get(id)).filter(it => it && !it.mark && !SW.pending.has(it.id));
}
const swCurrent = () => swPile()[0];
const swSlides = it => [...new Set([posterUrl(it), ...(detailsCache.get(it.id)?.images ?? [])].filter(Boolean))];
const swBlurred = () => document.body.classList.contains("blur") && !SW.revealed;
function swInfo(it) {
  return `<h2 class="title" title="${esc(it.title)}">${esc(clean(it.title))}</h2><div class="tags">${tags(it)}</div>
  <div class="sw-stats"><span><b>${fmtSize(it.size_bytes)}</b> ${plural(it.files, "file")}</span><span><b>${it.seeders}</b> seeding</span><span><b>${it.leechers}</b> leeching</span><span><b>${it.snatched}</b> snatched</span><span>${fmtAgo(it.uploaded_at)}</span>${siteUrl(it) ? `<a class="sw-site" href="${esc(siteUrl(it))}" target="_blank" rel="noreferrer">Open on the tracker<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"/></svg></a>` : ""}</div>`;
}
function swCardHTML(it, under) {
  const url = under ? swSlides(it)[0] : null;
  return `<article class="sw-card${under ? " under" : ""}" ${under ? 'aria-hidden="true"' : 'id="swCard"'} data-id="${it.id}">
  <div class="sw-media" style="--g:${grad(it)}"><span class="sw-code">${esc(code(it))}</span>${url ? `<img src="${esc(pic(url))}" alt="" referrerpolicy="no-referrer" draggable="false" onerror="this.remove()">` : ""}</div>
  ${under ? "" : Object.entries(SW_STAMP).map(([k, l]) => `<span class="sw-stamp" data-stamp="${k}" aria-hidden="true">${l}</span>`).join("")}
  <div class="sw-info">${swInfo(it)}</div></article>`;
}
// Preload the next few cards: their details (one tracker page each, one at a time, after
// the current card's) and every screenshot (image hosts, not the tracker).
const swBuffer = () => Math.max(0, Math.min(5, +(localStorage.getItem("bbt_sw_buffer") ?? 2) || 0));
const ratios = new Map(); // image address -> width / height, once the browser has the picture
/* Pictures fetched before they are shown, a couple at a time. The browser opens only six
   connections to bbt, so asking for a whole torrent's screenshots at once (some have hundreds)
   made every other picture, the one on screen included, wait behind them. Each caller now says
   what it will show next, in order; a newer list replaces its older one, so moving on never
   waits behind pictures nobody is looking at. Screenshots in the details panel wait the same
   way (data-src) until they are scrolled near, and go before anything fetched ahead. Four at
   most at once, so the lists' own requests always find a free connection. The picture on a
   card or in the viewer loads directly, beside these. */
const IMG_MAX = 4, AHEAD_MAX = 2;
const preloaded = new Set(); // fetched or being fetched
const wants = new Map(); // caller -> addresses still to fetch, most wanted first
const nearShots = new Set(); // screenshots scrolled near, waiting to load
const imgBusy = new Map(); // picture loading -> what it fetches for (shot or ahead)
const shotSeen = new IntersectionObserver(es => {
  for (const e of es) e.isIntersecting ? nearShots.add(e.target) : nearShots.delete(e.target);
  pumpAhead();
}, {root: $("#drawerIn"), rootMargin: "300px 0px"});
function queueShots(el) {
  for (const img of el.querySelectorAll("img[data-src]")) shotSeen.observe(img);
}
function dropImg(img) {
  shotSeen.unobserve(img); nearShots.delete(img);
  if (!imgBusy.delete(img)) return;
  img.onload = img.onerror = null; img.removeAttribute("src"); // stops the transfer
  pumpAhead();
}
function preloadNext(who, urls) {
  wants.set(who, urls.filter(u => u && !preloaded.has(u)));
  pumpAhead();
}
function startImg(img, src, kind, done) {
  imgBusy.set(img, kind);
  img.onload = img.onerror = () => { img.onload = img.onerror = null; imgBusy.delete(img); done?.(); pumpAhead(); };
  img.src = src;
}
function pumpAhead() {
  while (imgBusy.size < IMG_MAX) {
    const shot = nearShots.values().next().value;
    if (shot) {
      nearShots.delete(shot); shotSeen.unobserve(shot);
      const src = shot.dataset.src; delete shot.dataset.src;
      startImg(shot, src, "shot");
      continue;
    }
    if ([...imgBusy.values()].filter(k => k === "ahead").length >= AHEAD_MAX) return;
    let url;
    for (const [who, list] of wants) {
      while (list.length && preloaded.has(list[0])) list.shift();
      if (list.length) { url = list.shift(); wants.delete(who); wants.set(who, list); break; } // the callers take turns
    }
    if (!url) return;
    preloaded.add(url);
    const im = new Image();
    startImg(im, pic(url), "ahead", () => { if (im.naturalWidth) ratios.set(url, im.naturalWidth / im.naturalHeight); });
  }
}
// The next pictures of each torrent in turn: the first few of every one before the rest of any.
function byTurns(lists, cap = Infinity) {
  const out = [], n = Math.min(cap, Math.max(0, ...lists.map(l => l.length)));
  for (let i = 0; i < n; i++) for (const l of lists) if (i < l.length) out.push(l[i]);
  return out;
}
// The pictures after the one showing, then round to the ones before it.
const fromHere = (slides, i) => [...slides.slice(i + 1), ...slides.slice(0, i)];
function swPrefetch() {
  // Either mode: the torrent on screen first, then the next few (irAhead in image review).
  const ahead = SW.open ? swPile().slice(0, 1 + swBuffer()) : IR.open ? irAhead() : null;
  if (!ahead) return;
  for (const it of ahead.slice(1)) peekDetails(it.id);
  const here = SW.open ? fromHere(swSlides(ahead[0]), SW.photo) : IR.open && irCur() ? fromHere(irSlides(IR.ti), IR.ii) : [];
  preloadNext("stage", byTurns([here, ...ahead.slice(1).map(swSlides)]));
  const now = detailsCache.get(ahead[0]?.id);
  if (SW.pf || SW.pfStop || !now || now.error) return; // the card on screen goes first, and an error stops it
  const next = ahead.slice(1).find(it => !detailsCache.has(it.id) && !detailsBusy.has(it.id));
  if (!next) return;
  SW.pf = next.id;
  fetchDetails(next.id).then(() => {
    SW.pf = null;
    if (detailsCache.get(next.id)?.error) SW.pfStop = true; // a captcha or a warning: stop asking
    swPrefetch();
  });
}
function renderSwMedia() {
  const it = swCurrent(), m = $("#swCard .sw-media");
  if (!it || !m || it.id !== SW.cur) return;
  const slides = swSlides(it), d = detailsCache.get(it.id), busy = detailsBusy.get(it.id);
  SW.photo = Math.min(SW.photo, Math.max(0, slides.length - 1));
  const url = slides[SW.photo];
  const note = busy === "tracker" ? `<span class="sw-note fetching">Fetching screenshots from the tracker…</span>`
    : busy === "load" ? `<span class="sw-note">Loading screenshots…</span>`
    : d?.error ? `<span class="sw-note">Couldn't get screenshots</span>`
    : !d ? `<span class="sw-note">Screenshots load when you stay on this card</span>`
    : !d.images.length ? `<span class="sw-note">No screenshots on the tracker</span>` : "";
  m.classList.toggle("revealed", SW.revealed);
  setHTML(m, `<span class="sw-code">${esc(code(it))}</span>${url ? `<img src="${esc(pic(url))}" alt="" referrerpolicy="no-referrer" draggable="false" onerror="this.remove()">` : ""}
  ${slides.length > 1 ? `<div class="sw-bars" aria-hidden="true">${slides.map((_, i) => `<i class="${i === SW.photo ? "on" : ""}"></i>`).join("")}</div>` : ""}${note}
  ${url ? `<button class="sw-zoom" data-sw="zoom" aria-label="View full screen"><svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M14 4h6v6M10 20H4v-6M20 4l-6 6M4 20l6-6"/></svg></button>` : ""}
  ${url && swBlurred() ? `<button class="sw-reveal" data-sw="reveal">${touch() ? "Show" : `Show (${esc(keyOf("lbReveal"))})`}</button>` : ""}`);
  swPrefetch();
}
function swHint() {
  const h = $("#swHint"); if (!h) return;
  h.classList.toggle("rating", !!rateArmed && SW.open);
  h.textContent = rateArmed && SW.open ? "Rate it: press 1–5, or 0 to clear."
    : touch() ? "Tap the sides to flip screenshots, or the corner button to zoom."
    : `Space: next screenshot. Enter: full size. ${keyOf("site")}: tracker page. ${keyOf("undo")}: undo. ${keyOf("rate")}: rate. Esc: leave.`;
}
function renderSwipe() {
  if (!SW.open || SW.drag || SW.leaving) return;
  const pile = swPile(), it = pile[0], total = SW.order.length;
  $("#swCount").textContent = it ? `${total - pile.length} sorted · ${pile.length} to go` : `All ${total} sorted`;
  $("#swProg").style.width = `${total ? (total - pile.length) / total * 100 : 0}%`;
  for (const b of $("#swActs").querySelectorAll("button")) b.disabled = !it;
  if (!it) {
    SW.cur = null; clearTimeout(SW.fetchT);
    const f = filterText();
    $("#swDeck").innerHTML = `<div class="empty sw-done"><h3>All caught up</h3>${tallyHTML()}${ACTIVITY}<p>You've sorted every new torrent ${f ? `${f} ` : ""}${rangeText()}.</p>${f && (S.q || S.free) ? `<button data-act="clearfilters">Clear ${S.q && S.free ? "search and Free only" : S.q ? "search" : "Free only"}</button>` : backlogHTML()}<button data-sw="close" class="ghost">Back to the list</button></div>`;
    fillActivity();
    return;
  }
  if (it.id !== SW.cur) {
    SW.cur = it.id; SW.photo = 0; SW.revealed = false;
    $("#swDeck").innerHTML = (pile[1] ? swCardHTML(pile[1], true) : "") + swCardHTML(it, false);
    $("#swAnnounce").textContent = `${clean(it.title)}. ${fmtSize(it.size_bytes)}. ${pile.length} left.`;
    // Screenshots are a tracker request, so only a card you stay on asks for them.
    clearTimeout(SW.fetchT);
    peekDetails(it.id).then(hit => {
      if (hit || SW.cur !== it.id || detailsBusy.has(it.id)) return;
      clearTimeout(SW.fetchT); SW.fetchT = setTimeout(() => { if (SW.cur === it.id) fetchDetails(it.id); }, FOLLOW_MS);
    });
  } else {
    $("#swCard .sw-info").innerHTML = swInfo(it); // a rating changed
  }
  renderSwMedia();
}
async function openSwipe() {
  if (S.view !== "new" && S.view !== "all") { S.view = "new"; S.focus = null; S.sel.clear(); setRail(false); await load(); }
  const fresh = flat.filter(i => !i.mark).map(i => i.id);
  // Start at the focused torrent, then wrap round to the ones above it.
  const at = Math.max(0, fresh.indexOf(S.focus));
  SW.order = [...fresh.slice(at), ...fresh.slice(0, at)];
  if (!SW.order.length) return toast(`Nothing new to swipe ${rangeText()}. Pick an earlier From date.`, false);
  closeDrawer(); armRate(false);
  Object.assign(SW, {open:true, cur:null, drag:false, leaving:false}); SW.pending.clear();
  $("#swipe").hidden = false; document.body.classList.add("swiping"); $("#vSwipe").ariaPressed = "true";
  renderSwipe(); swHint(); $("#swipe").focus();
}
function closeSwipe() {
  if (!SW.open) return;
  SW.open = false; clearTimeout(SW.fetchT); armRate(false); wants.delete("stage");
  $("#swipe").hidden = true; document.body.classList.remove("swiping"); $("#vSwipe").ariaPressed = "false"; $("#swDeck").innerHTML = "";
  $(".top").classList.remove("more"); $("#moreBtn").ariaExpanded = "false";
  const next = swPile()[0]; if (next) S.focus = next.id;
  render(); scrollFocus(); main.focus({preventScroll: true});
}
function swDecide(mark) {
  const it = swCurrent();
  if (!it || SW.leaving) return;
  const card = $("#swCard"), [dx, dy] = SW_DIR[mark];
  SW.pending.add(it.id); S.focus = it.id;
  setMark([it.id], mark).finally(() => { SW.pending.delete(it.id); renderSwipe(); });
  const next = () => { SW.leaving = false; renderSwipe(); };
  if (!card || reduced()) return next();
  SW.leaving = true;
  card.style.transition = "transform .22s ease-in, opacity .22s ease-in";
  card.style.transform = `translate(${dx * 110}vw, ${dy * 110}vh) rotate(${dx * 16}deg)`;
  card.style.opacity = "0";
  const s = card.querySelector(`[data-stamp="${mark}"]`); if (s) s.style.opacity = 1;
  setTimeout(next, 200);
}
function swStep(d) {
  const it = swCurrent(); if (!it) return;
  const n = swSlides(it).length, i = SW.photo + d;
  if (i >= 0 && i < n) { SW.photo = i; renderSwMedia(); }
}
function swReveal() { SW.revealed = true; renderSwMedia(); }
function swFull() {
  const it = swCurrent(), slides = it ? swSlides(it) : [];
  if (!slides.length) return;
  openViewer(slides, SW.photo);
  if (SW.revealed) revealShots(true);
}
function swipeKey(e) {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const k = e.key;
  if ((k === "Enter" || k === " ") && e.target.closest?.("button")) return; // a focused button handles these itself
  if (!S.keys && !["Escape", "Enter", " ", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(k)) return;
  const it = swCurrent();
  if (rateArmed && /^[0-5]$/.test(k)) { armRate(false); e.preventDefault(); if (it) setRating([it.id], k === "0" ? null : +k); return; }
  if (rateArmed) armRate(false);
  const mark = k === "ArrowLeft" ? "viewed" : k === "ArrowRight" ? "download_later" : k === "ArrowUp" ? "view_later" : Object.keys(MARKS).find(m => hit(m, e));
  if (mark) { e.preventDefault(); return swDecide(mark); }
  if (k === "Escape" || hit("swipe", e)) return closeSwipe();
  if (k === " " || hit("lbNext", e)) { e.preventDefault(); swStep(1); }
  else if (hit("lbPrev", e)) swStep(-1);
  else if (k === "Enter" || hit("open", e)) { e.preventDefault(); swFull(); }
  else if (hit("lbReveal", e)) swReveal();
  else if (hit("site", e) && it && siteUrl(it)) window.open(siteUrl(it), "_blank", "noreferrer");
  else if (hit("undo", e)) undo();
  else if (hit("rate", e) && it) armRate(true);
  else if (hit("blur", e)) { setBlur(!document.body.classList.contains("blur")); renderSwMedia(); }
  else if (hit("titles", e)) setHideTitles(!document.body.classList.contains("hide-titles"));
  else if (hit("help", e)) $("#help").showModal();
}
$("#swipe").addEventListener("click", e => {
  const v = e.target.closest("[data-view]");
  if (v) { closeSwipe(); return showView(v.dataset.view); }
  const a = e.target.closest("[data-sw]")?.dataset.sw;
  if (e.target.closest("[data-act=clearfilters]")) { closeSwipe(); S.q = ""; $("#q").value = ""; S.free = false; $("#freeOnly").checked = false; return load(); }
  if (e.target.closest("[data-act=showolder]")) { closeSwipe(); return showOlder(); }
  if (a === "close") closeSwipe();
  else if (a === "reveal") swReveal();
  else if (a === "zoom") swFull();
  else if (MARKS[a]) swDecide(a);
});
// Drag the card: past the line it's a decision, short of it the card springs back.
// A tap without a drag reveals a blurred image, or flips screenshots (left third back, the rest forward).
const SW_LINE = 110;
const clamp01 = v => Math.max(0, Math.min(1, v));
$("#swDeck").addEventListener("pointerdown", e => {
  const card = e.target.closest("#swCard");
  if (!card || e.button !== 0 || e.target.closest("button, a") || SW.leaving) return;
  const x0 = e.clientX, y0 = e.clientY;
  let dx = 0, dy = 0, moved = false;
  card.setPointerCapture(e.pointerId); card.style.transition = "none";
  const stamp = (k, v) => { const s = card.querySelector(`[data-stamp="${k}"]`); if (s) s.style.opacity = v; };
  const up = () => -dy > Math.abs(dx);
  const move = m => {
    dx = m.clientX - x0; dy = m.clientY - y0;
    if (!moved && Math.hypot(dx, dy) < 6) return;
    moved = true; SW.drag = true;
    card.style.transform = `translate(${dx}px, ${dy}px) rotate(${dx / 20}deg)`;
    stamp("viewed", up() ? 0 : clamp01(-dx / SW_LINE));
    stamp("download_later", up() ? 0 : clamp01(dx / SW_LINE));
    stamp("view_later", up() ? clamp01(-dy / SW_LINE) : 0);
  };
  const done = ev => {
    card.removeEventListener("pointermove", move); card.removeEventListener("pointerup", done); card.removeEventListener("pointercancel", done);
    SW.drag = false;
    const cancelled = ev.type === "pointercancel";
    if (!moved) {
      if (cancelled || !e.target.closest(".sw-media")) return;
      if (swBlurred() && swSlides(swCurrent() ?? {}).length) return swReveal();
      const r = card.getBoundingClientRect();
      return swStep(ev.clientX < r.left + r.width / 3 ? -1 : 1);
    }
    const mark = cancelled ? null : up() && -dy > SW_LINE ? "view_later" : dx < -SW_LINE ? "viewed" : dx > SW_LINE ? "download_later" : null;
    if (mark) return swDecide(mark);
    card.style.transition = "transform .2s ease"; card.style.transform = "";
    for (const s of card.querySelectorAll("[data-stamp]")) s.style.opacity = 0;
  };
  card.addEventListener("pointermove", move); card.addEventListener("pointerup", done); card.addEventListener("pointercancel", done);
});

/* ===== image review: one image at a time ===== */
const irCur = () => IR.Q[IR.ti];
// A torrent's images, remembered until its screenshots change (irDetailsChanged drops the entry).
function irSlides(ti) {
  const it = IR.Q[ti];
  let s = IR.slides.get(it.id);
  if (!s) IR.slides.set(it.id, s = swSlides(it));
  return s;
}
const irImgKey = (ti, i) => IR.Q[ti].id + ":" + i;
const irAuto = ti => IR.Q[ti].id + ":*";
const irHasKeep = ti => irSlides(ti).some((_, i) => IR.D.get(irImgKey(ti, i)) === "keep");
const irHasOpen = ti => irSlides(ti).some((_, i) => !irState(ti, i));
// An image's decision: keep, skip, or auto (skipped because one image of the torrent was kept
// under the first-Keep rule). Auto is worked out, not stored, so screenshots that arrive later
// are covered too, and one undo takes the keep and its skips back together.
const irState = (ti, i) => IR.D.get(irImgKey(ti, i)) ?? (IR.D.get(irAuto(ti)) && irHasKeep(ti) ? "auto" : null);
// "images": something to show. "none": looked up, nothing to show. "wait": no poster, and its
// screenshots aren't looked up yet.
function irKind(ti) { return irSlides(ti).length ? "images" : detailsCache.has(IR.Q[ti].id) ? "none" : "wait"; }
// download_later once an image is kept; viewed once every image is skipped and no more can turn up.
function irVerdict(ti) {
  if (irHasKeep(ti)) return "download_later";
  if (!detailsCache.has(IR.Q[ti].id)) return null;
  const s = irSlides(ti);
  return s.length && s.every((_, i) => irState(ti, i)) ? "viewed" : null;
}
// The image at or after (ti, ii), going in direction d, that can be shown and (with `open`) still
// waits for a decision. Torrents without images are passed. With `wait`, a torrent whose
// screenshots may still turn up is a stop: ["wait", ti].
function irSeek(ti, ii, d, {open = false, wait = false} = {}) {
  const n = IR.Q.length;
  if (!n) return null;
  for (let s = 0; s <= n; s++) {
    const t = ((ti + d * s) % n + n) % n, id = IR.Q[t].id, kind = irKind(t);
    if (kind !== "images") { if (wait && kind === "wait") return ["wait", t]; continue; }
    const m = irSlides(t).length, to = s === n ? ii : d > 0 ? m : -1;
    for (let i = s === 0 ? ii : d > 0 ? 0 : m - 1; i < m && i >= 0 && i !== to; i += d) if (!open || !irState(t, i)) return [t, i];
    if (open && wait && !detailsCache.has(id) && !IR.D.get(id + ":*") && !irHasOpen(t)) return ["wait", t];
  }
  return null;
}
// Where the position goes: a new torrent forgets the reveal and any pending read of the last one.
function irPlace(ti, ii) {
  if (ti !== IR.ti) {
    IR.revealed = false; IR.held = false;
    if (IR.fetchFor != null) { IR.fetchFor = null; clearTimeout(IR.fetchT); }
  }
  IR.ti = ti; IR.ii = ii;
}
// After a decision: on to the next image waiting for one, round the queue if need be. A torrent
// whose screenshots are still coming holds the review here until they have.
function irAdvance() {
  const ti = IR.ti;
  if (!IR.Q.length) return irFinish();
  const nx = irSeek(ti, IR.ii, 1, {open:true, wait:true});
  if (!nx) { IR.ii = Math.min(IR.ii, Math.max(0, irSlides(ti).length - 1)); return irFinish(); }
  IR.finished = false;
  if (nx[0] !== "wait" || nx[1] !== ti) irPlace(nx[0] === "wait" ? nx[1] : nx[0], nx[0] === "wait" ? 0 : nx[1]);
  if (nx[0] === "wait") IR.held = true;
  irRender();
}
// Everything in the queue is decided: the summary follows in a moment unless something else happens first.
function irFinish() {
  IR.finished = true; clearTimeout(IR.sumT);
  irRender();
  const c = irCounts();
  if (c.dl + c.vw) IR.sumT = setTimeout(() => { if (IR.open && IR.finished && !document.querySelector("dialog[open]") && !viewerOpen()) irSummary(); }, 1000);
}
function irConclude(ti, before) {
  const after = irVerdict(ti);
  if (!before && after) irFlash(ti, after);
}
// A short overlay on the stage: the torrent's verdict, and how many of its images were kept.
function irFlash(ti, v) {
  const [label, color] = IR_V[v], s = irSlides(ti), kept = s.filter((_, i) => irState(ti, i) === "keep").length;
  $("#irStage .ir-verdict")?.remove(); clearTimeout(IR.verT);
  const el = document.createElement("div");
  el.className = "ir-verdict"; el.style.setProperty("--c", color);
  el.innerHTML = `<div><div class="disp">${label}</div><p>${esc(code(IR.Q[ti]))} · ${kept ? `${kept} of ${s.length} kept` : `nothing kept from ${s.length}`}</p></div>`;
  $("#irStage").append(el);
  IR.verT = setTimeout(() => el.remove(), 950);
  $("#irAnnounce").textContent = `${code(IR.Q[ti])}: ${label}.`;
}
// Returns false when there was nothing to decide, so a dragged card can spring back.
function irDecide(v) {
  if (IR.busy || IR.drag) return false;
  const ti = IR.ti, it = IR.Q[ti];
  if (!it || irKind(ti) !== "images" || IR.ii >= irSlides(ti).length) return false;
  const was = irState(ti, IR.ii);
  if (was === v || (was === "auto" && v === "skip")) return false; // that is its decision already
  clearTimeout(IR.sumT); IR.finished = false; IR.held = false;
  const before = irVerdict(ti), k = irImgKey(ti, IR.ii), change = [[k, IR.D.get(k)]];
  // The first-Keep rule is remembered per torrent, so it holds for screenshots still to come.
  if (v === "keep" && IR.firstKeep && !IR.D.get(irAuto(ti))) { const a = irAuto(ti); change.push([a, IR.D.get(a)]); IR.D.set(a, true); }
  IR.D.set(k, v);
  IR.undo.push(change);
  const run = IR.run, card = $("#irCard"), dx = v === "keep" ? 1 : -1;
  const next = () => {
    IR.busy = false;
    if (run !== IR.run) return;
    irConclude(ti, before);
    irUpdateLi(ti);
    irAdvance();
  };
  if (!card || reduced()) { next(); return true; }
  // The card flies out the way it was decided, then the next one takes its place.
  IR.busy = true;
  card.style.transition = ""; void card.offsetWidth;
  card.style.transform = `translateX(${dx * 120}%) rotate(${dx * 12}deg)`; card.style.opacity = "0";
  const stamp = card.querySelector(dx > 0 ? ".ir-stamp.k" : ".ir-stamp.s"); if (stamp) stamp.style.opacity = 1;
  setTimeout(next, 200);
  return true;
}
// Look at the previous or next image, decided or not, without deciding anything.
function irLook(d) {
  if (IR.busy || IR.drag) return;
  const nx = irSeek(IR.ti, IR.ii + d, d);
  if (!nx) return;
  clearTimeout(IR.sumT); IR.finished = false; IR.held = false;
  irPlace(nx[0], nx[1]); irRender();
}
// The tally list: jump to a torrent, at its first image without a decision.
function irJump(ti, ii = -1) {
  clearTimeout(IR.sumT); IR.finished = false; IR.held = false;
  const s = irSlides(ti), first = s.findIndex((_, i) => !irState(ti, i));
  irPlace(ti, ii >= 0 && ii < s.length ? ii : Math.max(0, first));
  irSheet(false); irRender();
}
function irUndo() {
  if (IR.busy || IR.drag) return;
  const u = IR.undo.pop();
  // Nothing of this review left: marks applied from here undo the usual way, newest first.
  if (!u) return S.undos.length > IR.undoBase ? undo() : toast("Nothing left to undo", false);
  clearTimeout(IR.sumT); IR.finished = false; IR.held = false;
  for (const [k, v] of u) v ? IR.D.set(k, v) : IR.D.delete(k);
  const [id, i] = u[0][0].split(":"), ti = IR.byId.get(+id);
  if (ti != null) { irPlace(ti, +i); irUpdateLi(ti); }
  irRender();
  toast(IR.undo.length ? `Undone. ${plural(IR.undo.length, "more decision")} to undo.` : "Undone. Nothing left to undo.", false);
}
function irReveal() {
  if (IR.revealed) return;
  IR.revealed = true;
  $("#irCard")?.classList.add("revealed"); irRenderActs();
}
function irFull() {
  const ti = IR.ti;
  if (!irCur() || irKind(ti) !== "images") return;
  openViewer(irSlides(ti), IR.ii);
  if (IR.revealed || !document.body.classList.contains("blur")) revealShots(true);
}
// The next few torrents behind the one on screen, for swPrefetch.
function irAhead() {
  const n = IR.Q.length, out = [];
  for (let s = 0; s < n && out.length < 1 + swBuffer(); s++) { const t = (IR.ti + s) % n; if (irKind(t) !== "none") out.push(IR.Q[t]); }
  return out;
}
// Screenshots for the torrent on screen: saved ones at once; otherwise one tracker read, but only
// once it's clear the torrent is stayed on (a torrent with nothing to show asks at once).
function irWantDetails(it, now) {
  const id = it.id;
  if (detailsCache.has(id) || detailsBusy.has(id) || IR.fetchFor === id) return;
  IR.fetchFor = id;
  peekDetails(id).then(hit => {
    if (IR.fetchFor !== id || hit || detailsBusy.has(id)) return;
    clearTimeout(IR.fetchT);
    IR.fetchT = setTimeout(() => {
      IR.fetchFor = null;
      if (IR.open && irCur()?.id === id && !detailsCache.has(id) && !detailsBusy.has(id)) fetchDetails(id);
    }, now ? 0 : FOLLOW_MS);
  });
}
function irDetailsChanged(id) {
  IR.slides.delete(id);
  if (!IR.open) return;
  const ti = IR.ti;
  if (irCur()?.id === id) {
    if (IR.fetchFor === id) { IR.fetchFor = null; clearTimeout(IR.fetchT); }
    if (!IR.busy && !IR.drag) {
      const before = irHasKeep(ti) ? "download_later" : null, s = irSlides(ti), held = IR.held;
      IR.held = false;
      // No images to show, or held here for its screenshots, or decided as far as they go: carry on.
      if (irKind(ti) === "none" || held || (irState(ti, IR.ii) && s.every((_, i) => irState(ti, i)))) { irConclude(ti, before); irAdvance(); }
      else irRender();
    } else IR.pending = true;
  }
  irDirty(id);
  swPrefetch();
}

/* ---- the queue ---- */
function irQuery(view, from, sort = "new") {
  const p = new URLSearchParams({view, sort, limit: "5000"});
  if (from != null && (view === "new" || view === "all")) p.set("from", from); // the marked lists keep everything
  if (catsOn() && S.cats.size !== Object.keys(CATS).length) p.set("cats", [...S.cats].join(",") || "0");
  if (S.q) p.set("q", S.q);
  if (S.free) p.set("free", "true");
  if (S.sticky) p.set("sticky", "true");
  return p;
}
// One read per selected source, plus Everything by seeders for Most seeded.
async function irFetch() {
  const from = IR_SINCE[IR.since] == null ? null : startOfDayIct(nowSec()) - IR_SINCE[IR.since] * DAY;
  const views = [...IR.src].filter(s => s !== "top"), top = IR.src.has("top");
  const jobs = views.map(s => api("GET", `/api/torrents?${irQuery(s, from)}`));
  if (top) jobs.push(api("GET", `/api/torrents?${irQuery("all", from, "seed")}`));
  const lists = await Promise.all(jobs);
  const byId = new Map(), n = {}, inRange = it => from == null || it.uploaded_at >= from;
  views.forEach((s, j) => {
    n[s] = 0;
    for (const it of lists[j].torrents) if (inRange(it) && !IR.done.has(it.id)) { n[s]++; if (!byId.has(it.id)) byId.set(it.id, it); }
  });
  if (top) {
    n.top = 0;
    for (const it of lists[views.length].torrents) if (inRange(it) && !IR.done.has(it.id) && it.seeders >= IR_SEEDS && IR_INBOX.has(it.mark ?? null)) { n.top++; if (!byId.has(it.id)) byId.set(it.id, it); }
  }
  return {items: [...byId.values()], n};
}
// Build the queue again: on a change in the bar (from the top), or after marks changed underneath
// (keep the place). Decisions belong to torrents, so they survive with the torrents that stay in.
async function irRequeue({keep = false, undone = []} = {}) {
  for (const id of undone) IR.done.delete(id); // undone marks put them back in the queue
  const run = ++IR.run; ++IR.warmRun;
  const was = keep ? irCur()?.id : undefined, ii = IR.ii;
  Object.assign(IR, {busy:false, drag:false, pending:false, finished:false, fetchFor:null, loading:!IR.Q.length});
  clearTimeout(IR.fetchT); clearTimeout(IR.sumT); clearTimeout(IR.verT);
  $("#irStage .ir-verdict")?.remove(); IR.slides.clear();
  irRender();
  let data;
  try { data = await irFetch(); }
  catch (e) {
    if (run !== IR.run) return;
    Object.assign(IR, {error:e.message, loading:false, Q:[], byId:new Map(), n:{}});
    $("#irList").innerHTML = ""; irRenderChips();
    return irRender();
  }
  if (run !== IR.run) return;
  IR.error = null; IR.loading = false; IR.n = data.n;
  IR.Q = data.items; IR.Q.sort(IR_SORT[IR.order]); IR.byId = new Map(IR.Q.map((t, ti) => [t.id, ti]));
  const start = was != null ? IR.byId.get(was) ?? 0 : 0;
  const nx = irSeek(start, was != null ? ii : 0, 1, {open:true, wait:true});
  IR.ti = start; IR.ii = was != null && IR.Q[start] ? Math.min(ii, Math.max(0, irSlides(start).length - 1)) : 0; // it may have left the queue
  if (nx) { if (nx[0] === "wait") IR.held = true; [IR.ti, IR.ii] = nx[0] === "wait" ? [nx[1], 0] : nx; }
  else IR.finished = IR.Q.length > 0;
  irRenderList(); irRenderChips(); irRender();
  irWarm();
}
// Count images ahead: the saved screenshots of every torrent in the queue, a few hundred torrents
// per request and never a tracker read, so the totals and the tally are right and "Fewest images"
// can sort.
const WARM_BATCH = 400;
async function irWarm() {
  const run = ++IR.warmRun, todo = IR.Q.map(t => t.id).filter(id => !detailsCache.has(id) && !peekMiss.has(id));
  IR.warmTotal = todo.length; IR.warmDone = 0;
  irRenderSum();
  while (todo.length) {
    const ids = todo.splice(0, WARM_BATCH);
    let images;
    try { ({images} = await api("POST", "/api/details/saved", {ids})); } catch { break; }
    if (run !== IR.warmRun) return;
    for (const id of ids) {
      if (detailsCache.has(id)) continue; // looked up on its own meanwhile
      if (images[id]) { detailsCache.set(id, {images: images[id], cached: true}); detailsChanged(id); }
      else if (!detailsBusy.has(id)) peekMiss.add(id);
    }
    IR.warmDone += ids.length;
    irRenderSum();
  }
  if (run !== IR.warmRun) return;
  IR.warmTotal = IR.warmDone = 0;
  if (IR.order === "few" && !IR.error && !IR.loading) irResort();
  irRenderSum();
}
// Now that every count is known, put the queue in that order; the torrent on screen stays there.
function irResort() {
  const cur = irCur()?.id, ii = IR.ii;
  IR.Q.sort(IR_SORT[IR.order]); IR.byId = new Map(IR.Q.map((t, ti) => [t.id, ti]));
  if (cur != null) { IR.ti = IR.byId.get(cur) ?? 0; IR.ii = ii; }
  irRenderList(); irRender();
}
function irCounts() {
  const c = {total: IR.Q.length, imgs:0, dec:0, dl:0, vw:0, open:0, none:0, marks:0};
  IR.Q.forEach((it, ti) => {
    const s = irSlides(ti);
    c.imgs += s.length;
    for (let i = 0; i < s.length; i++) if (IR.D.has(irImgKey(ti, i))) c.dec++;
    const v = irVerdict(ti);
    if (v === "download_later") c.dl++; else if (v === "viewed") c.vw++; else if (s.length) c.open++; else if (detailsCache.has(it.id)) c.none++; else c.open++;
    if (v && it.mark !== v) c.marks++;
  });
  return c;
}

/* ---- render ---- */
const IR_ZERO = {total:0, imgs:0, dec:0, dl:0, vw:0, open:0, none:0, marks:0};
const irN = (n, word) => `<b>${n}</b> ${n === 1 ? word : word + "s"}`;
const irMarks = n => `${n} ${n === 1 ? "mark" : "marks"}`;
function irRender() {
  const c = IR.loading || IR.error ? IR_ZERO : irCounts();
  if (IR.drag || IR.busy) IR.pending = true;
  else {
    IR.pending = false;
    if (IR.loading) irRenderMsg("Loading the queue…");
    else if (IR.error) irRenderMsg(`Can't load torrents. ${IR.error}`, true);
    else if (!irCur() || IR.finished) irRenderEnd(c);
    else { irRenderHead(); irRenderStage(); }
  }
  irRenderTop(); irRenderTally(c); irRenderActs(); irMarkCurrent(); irRenderSum(c);
  swPrefetch();
}
function irRenderMsg(text, retry) {
  $("#irHead").innerHTML = "";
  setHTML($("#irFrame"), `<div class="ir-msg"><p>${esc(text)}</p>${retry ? '<button type="button" class="ir-ghost" data-ir="reload">Try again</button>' : ""}</div>`);
}
function irRenderEnd(c) {
  const n = c.dl + c.vw;
  const line = [c.dl ? `${plural(c.dl, "torrent")} to Download later` : "", c.vw ? `${plural(c.vw, "torrent")} to Viewed` : "", c.none ? `${plural(c.none, "torrent")} without images, left as ${c.none === 1 ? "it is" : "they are"}` : ""].filter(Boolean).join(" · ");
  $("#irHead").innerHTML = "";
  setHTML($("#irFrame"), `<div class="ir-end"><h3>${!c.total ? "Nothing to review" : n ? "Queue cleared" : "Nothing left to decide"}</h3>
    ${c.total ? `<p>${line}.</p>` : "<p>Pick more sources or a longer date range above.</p>"}
    ${n ? `<p>Nothing is marked until you apply ${n === 1 ? "it" : "them"}.</p><button type="button" class="ir-primary" data-ir="summary">Review and apply</button>` : ""}
    ${IR.marked ? `<p class="ir-muted">${plural(IR.marked, "torrent")} marked this session.</p>` : ""}
    <button type="button" class="ir-ghost" data-ir="close">Back to the list</button></div>`);
}
function irRenderTop() {
  const c = IR.loading || IR.error ? IR_ZERO : irCounts(), done = c.dl + c.vw + c.none;
  $("#irCount").textContent = c.total ? `${done} of ${c.total} decided` : "";
  $("#irProg").style.width = `${c.total ? done / c.total * 100 : 0}%`;
  irBlurState();
}
function irBlurState() {
  const on = document.body.classList.contains("blur"), b = $("#irBlur");
  b.setAttribute("aria-pressed", on); b.textContent = on ? "Blur on" : "Blur off";
}
function irPipLabel(ti, i, n) {
  const d = irState(ti, i), what = i === 0 && posterUrl(IR.Q[ti]) ? "Poster" : `Screenshot ${i + (posterUrl(IR.Q[ti]) ? 0 : 1)}`;
  return `${what}, image ${i + 1} of ${n}${d === "keep" ? ", kept" : d === "skip" ? ", skipped" : d === "auto" ? ", skipped because one was kept" : ", not decided yet"}`;
}
function irRenderHead() {
  const ti = IR.ti, it = IR.Q[ti], s = irSlides(ti);
  setHTML($("#irHead"), `<div class="ir-ht"><div class="ir-meta">${catsOn() ? `<span>${esc(CATS[it.category] ?? `Category ${it.category}`)}</span>` : ""}<span>${fmtSize(it.size_bytes)}</span><span><b>${it.seeders}</b> seeding</span><span class="ir-age">${fmtAgo(it.uploaded_at)}</span><span>Torrent ${ti + 1} of ${IR.Q.length}</span></div>
    <h3 class="ir-title" title="${esc(it.title)}">${esc(clean(it.title))}</h3></div>
    <div class="ir-pips" role="group" aria-label="Images of this torrent">${s.map((_, i) => `<button type="button" class="ir-pip${irState(ti, i) ? ` ${irState(ti, i)}` : ""}${i === IR.ii ? " cur" : ""}" data-pip="${i}" aria-label="${irPipLabel(ti, i, s.length)}"${i === IR.ii ? ' aria-current="true"' : ""}></button>`).join("")}</div>`);
}
function irImgLoad() {
  if (!this.naturalWidth) return;
  ratios.set(new URL(this.src).searchParams.get("u"), this.naturalWidth / this.naturalHeight);
  irSizeCard();
}
function irRenderStage() {
  const ti = IR.ti, it = IR.Q[ti], id = it.id, kind = irKind(ti), s = irSlides(ti);
  IR.ii = Math.max(0, Math.min(IR.ii, s.length - 1));
  const busy = detailsBusy.get(id), err = detailsCache.get(id)?.error;
  let html;
  if (kind !== "images") {
    html = `<div class="ir-msg"><p>${busy === "tracker" ? "Fetching screenshots from the tracker…" : busy === "load" ? "Loading screenshots…" : "Looking up this torrent's screenshots…"}</p></div>`;
  } else {
    const i = IR.ii, url = s[i], d = irState(ti, i), poster = i === 0 && !!posterUrl(it);
    // Decided as far as we know, with screenshots still to come: say so, and stay until they have.
    const waiting = !detailsCache.has(id) && !IR.D.get(irAuto(ti)) && !irHasOpen(ti);
    html = `<div class="ir-card${IR.revealed ? " revealed" : ""}${IR.held ? " held" : ""}" id="irCard">${url ? `<img src="${esc(pic(url))}" alt="" draggable="false" referrerpolicy="no-referrer" onerror="this.closest('.ir-card')?.classList.add('noimg')">` : ""}
      <span class="ir-tag${err ? " err" : ""}">${poster ? "Poster" : `Screenshot ${i + (posterUrl(it) ? 0 : 1)}`} · ${i + 1}/${s.length}${d === "keep" ? " · kept" : d ? " · skipped" : ""}${err ? " · couldn't get its screenshots" : ""}</span>
      ${err ? '<button type="button" class="ir-retry" data-ir="retry">Try again</button>' : ""}
      <span class="ir-stamp k" aria-hidden="true">KEEP</span><span class="ir-stamp s" aria-hidden="true">SKIP</span></div>
      ${waiting && d ? `<span class="ir-note${busy ? " fetching" : ""}">${busy === "tracker" ? "Fetching screenshots from the tracker…" : busy === "load" ? "Loading screenshots…" : "Waiting for its screenshots…"}</span>` : ""}`;
  }
  setHTML($("#irFrame"), html);
  if (kind === "images") {
    const img = $("#irCard img");
    if (img) { img.onload = irImgLoad; if (img.complete && img.naturalWidth) irImgLoad.call(img); }
    irSizeCard();
  }
  irWantDetails(it, kind === "wait");
  irSay(it, s);
}
// The card is as large as the stage allows at the picture's shape; the shape is known once the
// browser has the picture, which the preloads usually arranged beforehand.
function irSizeCard() {
  const card = $("#irCard"), st = $("#irStage");
  if (!card || !st.clientWidth || !irCur()) return;
  const ti = IR.ti, poster = IR.ii === 0 && !!IR.Q[ti].poster_url, url = irSlides(ti)[IR.ii];
  const r = ratios.get(url) ?? (poster ? 2 / 3 : IR.lastShot ?? 16 / 9);
  if (!poster && ratios.has(url)) IR.lastShot = r;
  const W = st.clientWidth, H = st.clientHeight;
  let w = W, h = w / r;
  if (h > H) { h = H; w = h * r; }
  card.style.width = `${Math.max(1, Math.floor(w))}px`; card.style.height = `${Math.max(1, Math.floor(h))}px`;
}
function irSay(it, s) {
  const key = it.id + ":" + IR.ii;
  if (IR.said === key) return;
  IR.said = key;
  const d = irState(IR.ti, IR.ii);
  $("#irAnnounce").textContent = `${clean(it.title)}. Torrent ${IR.ti + 1} of ${IR.Q.length}. Image ${IR.ii + 1} of ${s.length}${d ? `, ${d === "keep" ? "kept" : "skipped"}` : ""}.`;
}
function irRenderActs() {
  const shown = !!irCur() && !IR.finished && !IR.loading && !IR.error && irKind(IR.ti) === "images";
  const act = a => $(`#irActs [data-ir="${a}"]`);
  act("skip").disabled = act("keep").disabled = !shown || IR.busy;
  act("prev").disabled = !shown || !irSeek(IR.ti, IR.ii - 1, -1);
  act("next").disabled = !shown || !irSeek(IR.ti, IR.ii + 1, 1);
  act("full").disabled = !shown;
  act("undo").disabled = !IR.undo.length && S.undos.length <= IR.undoBase;
  act("reveal").hidden = !(shown && document.body.classList.contains("blur") && !IR.revealed);
}
function irRenderTally(c) {
  const n = c.dl + c.vw, a = $("#irApply");
  $("#irTally").innerHTML = `<div style="--c:var(--get)"><b>${c.dl}</b><span>Download later</span></div><div style="--c:var(--viewed)"><b>${c.vw}</b><span>Viewed</span></div><div style="--c:var(--faint)"><b>${c.open}</b><span>Still open</span></div>`;
  $("#irLCount").textContent = IR.loading || IR.error ? "" : `${plural(c.dec, "decision")}${c.none ? ` · ${plural(c.none, "torrent")} without images` : ""}`;
  a.textContent = IR.applying ? "Applying…" : c.marks ? `Apply ${irMarks(c.marks)}` : "Apply marks";
  a.disabled = !n || IR.applying;
  $("#irListBtn").textContent = $("#irLed").classList.contains("open") ? "Hide list" : `List${c.total ? ` (${c.total})` : ""}`;
}
function irRenderSum(c) {
  c ??= IR.loading || IR.error ? IR_ZERO : irCounts();
  const f = filterText();
  $("#irQtext").innerHTML = [c.total ? irN(c.total, "torrent") : "", c.imgs ? irN(c.imgs, "image") : "", IR.warmTotal ? `counting images ${Math.min(IR.warmDone, IR.warmTotal)}/${IR.warmTotal}` : "", c.none ? `${plural(c.none, "torrent")} without images` : "", f].filter(Boolean).join(" · ");
}
function irRenderChips() {
  const focus = document.activeElement?.dataset?.src; // the chips come back whole: keep the one that was focused
  $("#irSrc").innerHTML = IR_SRC.map(([k, l, col]) => `<button type="button" class="ir-chip" style="--c:${col}" data-src="${k}" aria-pressed="${IR.src.has(k)}"><i aria-hidden="true"></i>${l}${IR.src.has(k) && IR.n[k] != null ? ` <b>${IR.n[k]}</b>` : ""}</button>`).join("");
  if (focus) $(`#irSrc [data-src="${focus}"]`)?.focus();
}
// Key hints in the review, in the keys as bound now.
function irRenderKeys() {
  const kbd = k => `<kbd>${esc(k)}</kbd>`;
  $("#irActs [data-ir=undo] kbd").textContent = keyOf("undo");
  $("#irActs [data-ir=reveal] kbd").textContent = keyOf("lbReveal");
  $("#irHint").innerHTML = `<span>${kbd("←")} skip</span><span>${kbd("→")} or ${kbd("Space")} keep</span><span>${kbd("↑")} ${kbd("↓")} look without deciding</span><span>${kbd(keyOf("undo"))} undo</span><span>${kbd(keyOf("blur"))} blur</span><span>${kbd(keyOf("lbReveal"))} show</span><span>${kbd("Enter")} full size</span><span>${kbd("Esc")} leave</span>`;
  $("#irBlur").title = `Blur images (${keyOf("blur")})`;
  $("#irActs [data-ir=undo]").title = `Undo the last keep or skip (${keyOf("undo")})`;
  $("#irActs [data-ir=reveal]").title = `Show a blurred image (${keyOf("lbReveal")})`;
  $("#irActs [data-ir=prev]").title = "Previous image (↑)";
  $("#irActs [data-ir=next]").title = "Next image (↓)";
  $("#irActs [data-ir=full]").title = "Full size (Enter)";
}
function irLiHTML(ti, cur) {
  const t = IR.Q[ti], v = irVerdict(ti), kind = irKind(ti), s = irSlides(ti);
  const [label, col] = v ? IR_V[v] : kind === "none" ? IR_NONE : IR_OPEN;
  return `<button type="button" class="ir-li${cur ? " cur" : ""}" data-ti="${ti}"${cur ? ' aria-current="true"' : ""}>${poster(t)}<span class="t">${esc(clean(t.title))}</span><span class="row2"><span class="pips" aria-hidden="true">${s.map((_, i) => `<i class="${irState(ti, i) ?? ""}"></i>`).join("")}</span><span class="v" style="--c:${col}">${label}</span></span></button>`;
}
// One torrent's line in the tally, after its decisions or images changed.
// The whole tally list, as the queue is (re)built. A row that had the keyboard's focus keeps it.
function irRenderList() {
  const f = document.activeElement?.closest?.(".ir-li"), id = f ? IR.Q[+f.dataset.ti]?.id : null;
  $("#irList").innerHTML = IR.Q.map((_, ti) => irLiHTML(ti, false)).join("");
  if (id != null) $(`#irList [data-ti="${IR.byId.get(id)}"]`)?.focus();
}
function irUpdateLi(ti) {
  const el = $("#irList").children[ti]; // drawn in the queue's order
  if (el) el.outerHTML = irLiHTML(ti, el.classList.contains("cur"));
}
function irMarkCurrent() {
  const list = $("#irList"), old = list.querySelector(".ir-li.cur"), next = list.querySelector(`[data-ti="${IR.ti}"]`);
  if (old === next) return;
  // The list follows the review only while it shows it: left to scroll on its own, it stays put.
  const follow = old && irVisible(list, old);
  old?.classList.remove("cur"); old?.removeAttribute("aria-current");
  next?.classList.add("cur"); next?.setAttribute("aria-current", "true");
  if (follow) next?.scrollIntoView({block:"nearest"});
}
function irVisible(box, el) {
  const b = box.getBoundingClientRect(), r = el.getBoundingClientRect();
  return b.height > 0 && r.top >= b.top - 1 && r.bottom <= b.bottom + 1;
}
// Tallies and lines that depend on a torrent's images: brought up to date once a frame at most.
function irDirty(id) {
  IR.dirty.add(id);
  if (IR.dirtyT) return;
  IR.dirtyT = requestAnimationFrame(() => {
    IR.dirtyT = 0;
    const ids = [...IR.dirty]; IR.dirty.clear();
    for (const x of ids) { const ti = IR.byId.get(x); if (ti != null) irUpdateLi(ti); }
    irRenderSum();
  });
}
function irSheet(on) {
  const led = $("#irLed");
  on = on ?? !led.classList.contains("open");
  led.classList.toggle("open", on);
  $("#irListBtn").setAttribute("aria-expanded", String(on));
  $("#irListBtn").textContent = on ? "Hide list" : `List${IR.Q.length ? ` (${IR.Q.length})` : ""}`;
  if (on) $("#irList .ir-li.cur")?.scrollIntoView({block:"nearest"});
}

/* ---- apply ---- */
function irGroups() {
  const g = {download_later: [], viewed: []};
  IR.Q.forEach((t, ti) => { const v = irVerdict(ti); if (v) g[v].push(t); });
  return g;
}
function irSummary() {
  const g = irGroups();
  // Torrents that already carry their verdict are decided too; nothing needs sending for them.
  const same = [...g.download_later, ...g.viewed].filter(t => t.mark === irVerdict(IR.byId.get(t.id))).length;
  const kept = []; let total = 0, open = 0;
  IR.Q.forEach((_, ti) => { if (!irVerdict(ti) && irKind(ti) !== "none") open++; irSlides(ti).forEach((u, i) => { total++; if (irState(ti, i) === "keep") kept.push(u); }); });
  const n = g.download_later.length + g.viewed.length - same;
  const blur = document.body.classList.contains("blur");
  $("#irSumBody").innerHTML = `<p>${[g.download_later.length ? `${irN(g.download_later.length, "torrent")} to <b style="color:${MARKS.download_later.c}">Download later</b>` : "",
    g.viewed.length ? `${irN(g.viewed.length, "torrent")} to <b style="color:${MARKS.viewed.c}">Viewed</b>` : "",
    same ? `${plural(same, "torrent")} already marked that way` : "", open ? `${plural(open, "torrent")} left as ${open === 1 ? "it" : "they"} ${open === 1 ? "is" : "are"}` : ""]
    .filter(Boolean).join(" · ") || "Nothing is decided yet."}.</p>
    <p>You kept ${kept.length ? `<b>${kept.length}</b> of ${plural(total, "image")} (${total ? Math.round(kept.length / total * 100) : 0}%)` : `none of ${plural(total, "image")}`}. Kept images aren't saved: they only decide each torrent's mark.</p>
    ${kept.length ? `<div class="ir-sumgrid">${kept.slice(0, 24).map(u => `<div><img src="${esc(pic(u))}" alt="" loading="lazy" referrerpolicy="no-referrer"></div>`).join("")}</div>
    <p class="ir-muted">${kept.length > 24 ? `${kept.length - 24} more kept. ` : ""}${blur ? `<button type="button" class="linkbtn" id="irSumShow" aria-pressed="false">Show the kept images</button>` : ""}</p>` : ""}`;
  $("#irSumApply").textContent = n ? `Apply ${irMarks(n)}` : "Done";
  const d = $("#irSummary");
  d.returnValue = ""; d.classList.remove("reveal");
  d.showModal();
}
$("#irSummary").addEventListener("click", e => {
  const b = e.target.closest("#irSumShow");
  if (!b) return;
  const on = !$("#irSummary").classList.contains("reveal");
  $("#irSummary").classList.toggle("reveal", on);
  b.setAttribute("aria-pressed", String(on)); b.textContent = on ? "Hide the kept images" : "Show the kept images";
});
$("#irSummary").addEventListener("close", () => { if ($("#irSummary").returnValue === "apply") irApply(); });
// Confirming the summary: one request per mark, so each batch is one change in the usual undo list.
async function irApply() {
  if (IR.applying) return;
  const g = irGroups();
  // Decided torrents are through for this session once handled, whether or not their mark changes.
  const settled = new Set([...g.download_later, ...g.viewed].map(t => t.id));
  const batches = Object.entries(g).map(([mark, items]) => [mark, items.filter(t => t.mark !== mark).map(t => t.id)]).filter(([, ids]) => ids.length);
  IR.applying = true; irRenderTally(irCounts());
  const done = new Set(); let failed = null, sent = 0;
  for (const [mark, ids] of batches) {
    try {
      const res = await api("POST", "/api/marks", {ids, mark});
      pushUndo({kind:"mark", previous:res.previous, mark}); count(mark, ids.length);
      marksChanged(ids, mark);
      S.items.forEach(i => { if (ids.includes(i.id)) i.mark = mark; });
      ids.forEach(id => done.add(id)); sent += ids.length; IR.marked += ids.length;
    } catch (e) { failed = e.message; break; }
  }
  IR.applying = false;
  if (!failed) for (const id of settled) done.add(id);
  if (!IR.open) return;
  for (const id of done) { IR.done.add(id); irForget(id); }
  await irRequeue({keep:true});
  if (failed) return toast(`Couldn't save. ${failed}`, false);
  if (sent) toast(batches.filter(([, ids]) => done.has(ids[0])).map(([mark, ids]) => `${plural(ids.length, "torrent")} moved to ${MARKS[mark].label}`).join(", "));
}
// Take a torrent's decisions out of the review: applied, so there is nothing left to decide.
function irForget(id) {
  for (const k of IR.D.keys()) if (k.startsWith(id + ":")) IR.D.delete(k);
  IR.undo = IR.undo.filter(u => u.every(([k]) => k.split(":")[0] !== String(id)));
}

/* ---- open and close ---- */
async function openReview() {
  if (IR.open) return;
  closeDrawer(); setRail(false); armRate(false);
  $(".top").classList.remove("more"); $("#moreBtn").ariaExpanded = "false";
  Object.assign(IR, {open:true, loading:true, error:null, applying:false, undoBase:S.undos.length});
  IR.D.clear(); IR.undo = []; IR.done.clear(); IR.marked = 0; IR.slides.clear(); IR.said = "";
  $("#review").hidden = false; $("#vReview").ariaPressed = "true";
  $("#irFirstKeep").checked = IR.firstKeep;
  irRenderChips(); irRenderKeys();
  await irRequeue();
  $("#review").focus();
}
// Leaving loses what isn't applied, so that is asked first (in the page: a dialog, never confirm()).
function irRequestClose() {
  const c = IR.loading || IR.error ? IR_ZERO : irCounts();
  if (!c.dec) return closeReview();
  const d = $("#irLeave");
  $("#irLeaveMsg").textContent = `${plural(c.dec, "decision")} from this review ${c.dec === 1 ? "is" : "are"}n't marked yet. Leaving loses ${c.dec === 1 ? "it" : "them"}.`;
  d.returnValue = ""; d.showModal();
}
$("#irLeave").addEventListener("close", () => { if ($("#irLeave").returnValue === "leave") closeReview(); });
async function closeReview() {
  if (!IR.open) return;
  IR.open = false; ++IR.run; ++IR.warmRun; wants.delete("stage");
  clearTimeout(IR.fetchT); clearTimeout(IR.sumT); clearTimeout(IR.verT);
  Object.assign(IR, {busy:false, drag:false, pending:false, applying:false, fetchFor:null});
  $("#review").hidden = true; $("#vReview").ariaPressed = "false";
  $("#irLed").classList.remove("open"); $("#irQbar").classList.remove("open"); $("#irQbtn").setAttribute("aria-expanded", "false");
  $("#irStage .ir-verdict")?.remove();
  // The list underneath is out of date wherever marks were applied: read it again.
  const last = irCur(); if (last) S.focus = last.id;
  IR.Q = []; IR.byId = new Map(); IR.slides.clear();
  await load(); scrollFocus(); main.focus({preventScroll:true});
}
// Keys in the review. The usual key map, with the arrows, Space, Enter and Esc fixed.
function irKey(e) {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const k = e.key, t = e.target;
  if (t.closest?.("select, input")) { if (k === "Escape") t.blur(); return; } // the control handles its own keys
  if ((k === "Enter" || k === " ") && t.closest?.("button, a")) return;      // a focused button presses itself
  if (!S.keys && !["Escape", "Enter", " ", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(k)) return;
  clearTimeout(IR.sumT);
  if (k === "ArrowLeft") { e.preventDefault(); irDecide("skip"); }
  else if (k === "ArrowRight" || k === " ") { e.preventDefault(); irDecide("keep"); }
  else if (k === "ArrowDown" || k === "ArrowUp") { e.preventDefault(); irLook(k === "ArrowDown" ? 1 : -1); }
  else if (k === "Escape") { if ($("#irLed").classList.contains("open")) return irSheet(false); e.preventDefault(); irRequestClose(); }
  else if (hit("review", e)) irRequestClose();
  else if (k === "Enter" || hit("open", e)) { e.preventDefault(); irFull(); }
  else if (hit("undo", e)) { e.preventDefault(); irUndo(); }
  else if (hit("lbReveal", e)) { e.preventDefault(); irReveal(); }
  else if (hit("blur", e)) { setBlur(!document.body.classList.contains("blur")); irRenderTop(); irRenderActs(); }
  else if (hit("titles", e)) setHideTitles(!document.body.classList.contains("hide-titles"));
  else if (hit("help", e)) $("#help").showModal();
}

/* ---- events ---- */
$("#review").addEventListener("click", e => {
  const el = e.target.closest("[data-ir], [data-src], [data-ti], [data-pip]");
  if (!el) return;
  clearTimeout(IR.sumT);
  if (el.dataset.src) { IR.src.has(el.dataset.src) ? IR.src.delete(el.dataset.src) : IR.src.add(el.dataset.src); return irRequeue(); }
  if (el.dataset.ti != null) return irJump(+el.dataset.ti);
  if (el.dataset.pip != null) { IR.finished = false; IR.held = false; irPlace(IR.ti, +el.dataset.pip); return irRender(); }
  switch (el.dataset.ir) {
    case "close": return irRequestClose();
    case "skip": return irDecide("skip");
    case "keep": return irDecide("keep");
    case "undo": return irUndo();
    case "reveal": return irReveal();
    case "prev": return irLook(-1);
    case "next": return irLook(1);
    case "full": return irFull();
    case "summary": return irSummary();
    case "list": return irSheet();
    case "reload": return irRequeue();
    case "retry": { const id = irCur().id; detailsCache.delete(id); IR.slides.delete(id); return fetchDetails(id); }
  }
});
$("#irSince").onchange = e => { IR.since = e.target.value; irRequeue(); };
$("#irOrder").onchange = e => { IR.order = e.target.value; irRequeue(); };
$("#irFirstKeep").onchange = e => { IR.firstKeep = e.target.checked; localStorage.setItem("bbt_ir_first_keep", e.target.checked ? "1" : "0"); };
$("#irBlur").onclick = () => { setBlur(!document.body.classList.contains("blur")); irRenderTop(); irRenderActs(); };
// On a phone the queue builder folds away behind its summary line.
$("#irQbtn").onclick = () => { const on = $("#irQbar").classList.toggle("open"); $("#irQbtn").setAttribute("aria-expanded", String(on)); };
// A tap beside the tally sheet closes it.
$("#review").addEventListener("pointerdown", e => {
  if ($("#irLed").classList.contains("open") && !e.target.closest("#irLed")) irSheet(false);
});
// Drag the picture: past the line it's a decision, with its stamp; short of it the card springs
// back. A tap shows a blurred picture, or steps to the previous (left third) or next image.
$("#irStage").addEventListener("pointerdown", e => {
  const card = e.target.closest("#irCard");
  if (!card || e.button !== 0 || e.target.closest("button, a") || IR.busy) return;
  const x0 = e.clientX, y0 = e.clientY;
  let dx = 0, dy = 0, moved = false;
  card.setPointerCapture(e.pointerId); card.style.transition = "none";
  const stamp = (k, v) => { const s = card.querySelector(`.ir-stamp.${k}`); if (s) s.style.opacity = v; };
  const move = m => {
    dx = m.clientX - x0; dy = m.clientY - y0;
    if (!moved && Math.hypot(dx, dy) < 6) return;
    moved = true; IR.drag = true;
    card.style.transform = `translateX(${dx}px) rotate(${dx / 20}deg)`;
    stamp("k", dx > 0 ? clamp01(dx / IR_LINE) : 0);
    stamp("s", dx < 0 ? clamp01(-dx / IR_LINE) : 0);
  };
  const done = ev => {
    card.removeEventListener("pointermove", move); card.removeEventListener("pointerup", done); card.removeEventListener("pointercancel", done);
    IR.drag = false;
    if (!moved) { if (ev.type !== "pointercancel" && irKind(IR.ti) === "images") irTap(ev, card); return IR.pending ? irRender() : irRenderActs(); }
    const back = () => { card.style.transition = ""; card.style.transform = ""; for (const s of card.querySelectorAll(".ir-stamp")) s.style.opacity = 0; };
    if (ev.type === "pointercancel" || Math.abs(dx) <= IR_LINE || Math.abs(dx) < Math.abs(dy)) { back(); return IR.pending ? irRender() : undefined; }
    for (const s of card.querySelectorAll(".ir-stamp")) s.style.opacity = 0;
    // irDecide flies the card on from where it was let go; with nothing to decide, it springs back.
    if (!irDecide(dx > 0 ? "keep" : "skip")) back();
  };
  card.addEventListener("pointermove", move); card.addEventListener("pointerup", done); card.addEventListener("pointercancel", done);
});
function irTap(ev, card) {
  if (document.body.classList.contains("blur") && !IR.revealed) return irReveal();
  const r = card.getBoundingClientRect();
  irLook(ev.clientX < r.left + r.width / 3 ? -1 : 1);
}
new ResizeObserver(() => { if (IR.open) irSizeCard(); }).observe($("#irStage"));

/* ===== older pages (Everything, scroll to the end) ===== */
const O = {busy:false, msg:"", budgetLeft:null, error:false};
function olderBlocked() {
  const oldest = S.summary?.coverage_from;
  if (oldest && oldest <= cutoff()) return `Reached the start of your From date (${fmtWhen(cutoff())}). Pick an earlier date to load more.`;
  if (O.budgetLeft === 0) return "Daily limit reached: 120 older pages. More tomorrow.";
  return null;
}
function olderHTML() {
  const blocked = olderBlocked();
  const text = O.busy ? "Loading one older page from tracker…" : S.syncing ? "Waiting for the sync to finish…" : blocked ?? (O.msg || "Scroll here to load older uploads, one tracker page at a time.");
  const btn = !O.busy && !S.syncing && !blocked ? `<button data-act="older">Load older</button>` : "";
  return `<div class="older" id="older" aria-live="polite"><span>${esc(text)}</span>${btn}</div>`;
}
const olderObserver = new IntersectionObserver(entries => {
  if (entries.some(e => e.isIntersecting) && !O.error) loadOlder();
}, {root: main, rootMargin: "200px"});
async function loadOlder() {
  if (O.busy || S.syncing || olderBlocked()) return;
  O.busy = true; O.error = false;
  const el = $("#older"); if (el) el.outerHTML = olderHTML();
  try {
    const r = await api("POST", "/api/older");
    O.budgetLeft = r.budget_left;
    if (r.status === "done") O.msg = `Read tracker page ${r.page + 1}: ${r.added} older upload${r.added === 1 ? "" : "s"} added. ${r.budget_left} page${r.budget_left === 1 ? "" : "s"} left today.`;
  } catch (e) {
    O.msg = `Couldn't load older uploads. ${e.message}`; O.error = true;
  } finally {
    O.busy = false;
  }
  await load();
}

/* ===== ratings ===== */
async function setRating(ids, stars) {
  ids = ids.filter(id => S.items.some(i => i.id === id));
  if (!ids.length) return;
  let res;
  try { res = await api("POST", "/api/ratings", {ids, stars}); }
  catch (e) { return toast(`Couldn't save rating. ${e.message}`, false); }
  pushUndo({kind: "rating", previous: res.previous});
  S.items.forEach(i => { if (ids.includes(i.id)) i.rating = stars; });
  selClear();
  if (S.sort === "rating") await load(); else patchRows(ids);
  const what = ids.length === 1 ? "" : ` ${ids.length} torrents`;
  toast(stars ? `Rated${what} ${stars} star${stars === 1 ? "" : "s"}` : `Rating cleared${what ? " on" + what : ""}`);
}
// `r` arms rating; the decision bar shows the prompt for exactly as long as it stays armed.
const RATE_MS = 4000;
let rateArmed = 0, rateT;
function armRate(on) {
  rateArmed = on ? Date.now() : 0; clearTimeout(rateT);
  if (on) rateT = setTimeout(() => armRate(false), RATE_MS);
  renderTarget(); swHint();
}

/* ===== most seeded ===== */
// Opening Most seeded reads the tracker's seeders-sorted list again (3 pages), at
// most every 10 minutes; in between it shows the copy from the last read.
const TOP_PAGES = 3;
const TOP = {busy:false, msg:""};
async function refreshTop() {
  if (TOP.busy || S.syncing) return;
  await load(); // the copy from the last read, straight away
  if (S.view !== "top") return;
  TOP.busy = true;
  if (!S.items.length) render();
  else banner(`Reading the ${TOP_PAGES} most seeded pages from the tracker…`);
  try {
    const r = await api("POST", "/api/top");
    TOP.msg = r.status === "cooling_down" ? `Read less than 10 minutes ago. bbt reads it again in ${Math.ceil(r.seconds_left / 60)} min.` : "";
  } catch (e) {
    TOP.msg = `Couldn't read the tracker. ${e.message}`;
    if (S.view === "top") toast(TOP.msg, false);
  } finally {
    TOP.busy = false;
    if (S.view === "top") { banner(null); await load(); }
  }
}

/* ===== sync ===== */
const SYNC_TICK_MS = 4000;
// Reload the list without moving what is on screen: torrents arriving above the first
// visible row push it down, so scroll by the same amount.
async function loadKeepingPlace() {
  const top = main.getBoundingClientRect().top, below = els => [...els].find(e => e.getBoundingClientRect().bottom > top);
  // The block first, then the row in it: measuring rows that aren't drawn is slow in Safari.
  const block = S.grid ? main : below(main.querySelectorAll(".rows"));
  const anchor = block && below(block.querySelectorAll("[data-id]"));
  const id = anchor?.dataset.id, was = anchor?.getBoundingClientRect().top;
  await load();
  // Rows off screen are laid out at an estimated height (content-visibility), and those
  // near the screen take their real height a frame or two later: line up again each frame.
  const put = () => { const now = id && rowEl(id); document.body.offsetHeight; const d = now ? now.getBoundingClientRect().top - was : 0; if (d) { main.scrollTop += d; if (BX.on) BX.y += d; } return d; };
  put();
  for (let i = 0; i < 4; i++) { await new Promise(r => requestAnimationFrame(r)); if (!put() && i) break; }
}
async function doSync() {
  if (S.syncing) return;
  if (syncWaitMin() > 0) return toast(`bbt waits 10 minutes between syncs. Try again in ${syncWaitMin()} min.`, false);
  S.syncing = true;
  const prog = $("#syncProg"), text = $("#syncText"), btn = $("#syncBtn");
  prog.hidden = false; prog.classList.add("busy"); btn.disabled = true;
  text.textContent = "Syncing: reading up to 12 pages, about 40 seconds…";
  const older = $("#older"); if (older) older.outerHTML = olderHTML();
  let msg;
  // Each page is saved as it is read: show what has arrived while the rest comes in.
  const tick = setInterval(loadKeepingPlace, SYNC_TICK_MS);
  try {
    const r = await api("POST", "/api/sync");
    msg = r.status === "cooling_down"
      ? `Sync again in ${Math.ceil(r.seconds_left / 60)} min: bbt waits 10 minutes between syncs.`
      : `Synced just now: ${r.new_count} new from ${plural(r.pages, "page")}.${r.complete ? "" : ` It ${stopText(r.stop)}.`}`;
  } catch (e) {
    msg = `Sync failed. ${e.message}`;
  } finally {
    clearInterval(tick);
    S.syncing = false; prog.hidden = true; prog.classList.remove("busy"); btn.disabled = false;
  }
  await loadKeepingPlace();
  text.textContent = msg;
  checkSyncWait();
}
// Background refreshing changes counts on the server: pick them up every few minutes
// while bbt is on screen. Swipe and review keep their own queue, so only the status updates.
// The Ratio list is live: bbt reads the newest pages every few minutes, so check bbt
// (not the tracker) every 15 seconds.
const RELOAD_MS = 5 * 60 * 1000, RATIO_RELOAD_MS = 15 * 1000;
function reloadIfDue() {
  const every = S.view === "ratio" ? RATIO_RELOAD_MS : RELOAD_MS;
  if (document.visibilityState !== "visible" || S.syncing || Date.now() - lastLoad < every) return;
  lastLoad = Date.now();
  if (SW.open || IR.open || document.activeElement?.matches("input, textarea, select")) refreshSummary();
  else loadKeepingPlace();
}
setInterval(reloadIfDue, 5 * 1000);
document.addEventListener("visibilitychange", reloadIfDue);
async function maybeSyncOnOpen() {
  if (localStorage.getItem("bbt_sync_on_open") !== "1") return; // off unless turned on
  try {
    const st = await api("GET", "/api/sync");
    const stale = !st.last_sync || nowSec() - st.last_sync.finished_at > 3600;
    if (stale && !st.running && st.cooldown_seconds === 0) doSync();
  } catch { /* ignore */ }
}

/* ===== events ===== */
main.addEventListener("click", e => {
  if (e.target.closest("[data-act=sync]")) return doSync();
  if (e.target.closest("[data-act=top]")) { TOP.msg = ""; return refreshTop(); }
  const jump = e.target.closest("[data-view]"); if (jump) return showView(jump.dataset.view);
  if (e.target.closest("[data-act=clearfilters]")) { S.q = ""; $("#q").value = ""; S.free = false; $("#freeOnly").checked = false; return load(); }
  if (e.target.closest("[data-act=showolder]")) return showOlder();
  if (e.target.closest("[data-act=allcats]")) { S.cats = new Set(Object.keys(CATS).map(Number)); saveCats(); return load(); }
  if (e.target.closest("[data-act=older]")) { O.error = false; return loadOlder(); }
  const bulk = e.target.closest("[data-bulk]"); if (bulk) return bulkViewed(bulk.dataset.bulk);
  const dl = e.target.closest("[data-dl]"); if (dl) { const id = +dl.dataset.dl; download(id); return; }
  const r = e.target.closest("[data-id]"); if (!r) return;
  if (e.target.matches(".selbox")) return; // the label forwards its click to the checkbox
  const id = +r.dataset.id;
  if (e.target.classList.contains("sel")) { selFlip(id); return; }
  if (touch() && S.sel.size) return selFlip(id);
  // One click focuses the torrent and opens its details.
  if (S.focus !== id) {
    S.focus = id; paintFocus(r); renderTarget();
  }
  pick();
  if (S.drawer !== id) openDrawer(id);
});
$("#target").addEventListener("click", e => { if (e.target.closest("[data-clear]")) { selClear(); renderTarget(); } });
$("#bins").addEventListener("click", e => { const b = e.target.closest(".bin"); if (b) setMark(targets(), b.dataset.mark, {advance:true}); });
$("#drawerIn").addEventListener("change", ckPick);
$("#drawerIn").addEventListener("click", e => {
  if (e.target.closest("#ckBox") && ckClick(e)) return;
  const star = e.target.closest("[data-rate]");
  if (star) { const it = S.items.find(i => i.id === S.drawer); const n = +star.dataset.rate; return setRating([S.drawer], it?.rating === n ? null : n); }
  const shot = e.target.closest("[data-shot]");
  if (shot) { e.preventDefault(); return openViewer(detailsCache.get(S.drawer)?.images ?? [], +shot.dataset.shot); }
  const b = e.target.closest("[data-set]"); if (b) return setMark([S.drawer], b.dataset.set || null);
  if (e.target.closest("[data-act=close]")) return closeDrawer();
  if (e.target.closest("[data-act=retry]")) { detailsCache.delete(S.drawer); return openDrawer(S.drawer); }
  if (e.target.closest("[data-act=download]")) return download(S.drawer);
  if (e.target.closest("[data-act=refresh]")) return refreshCounts(S.drawer);
  const other = e.target.closest("[data-other]");
  if (other) {
    const id = +other.dataset.other;
    if (S.items.some(i => i.id === id)) { S.focus = id; render(); scrollFocus(); return openDrawer(id, {focus: true}); }
    return showRelease(S.items.find(i => i.id === S.drawer));
  }
  if (e.target.closest("[data-act=allreleases]")) return showRelease(S.items.find(i => i.id === S.drawer));
});
function showView(v) { S.view = v; S.focus = null; S.picked = false; S.sel.clear(); main.scrollTop = 0; setRail(false); v === "top" ? refreshTop() : load(); }
// Below 760px the rail is a sheet and the toolbar controls fold into View.
function setRail(on) {
  $("#rail").classList.toggle("open", on); $("#scrim").hidden = !on; $("#railBtn").ariaExpanded = String(on);
  if (on) $("#views [aria-current=true]")?.focus();
}
$("#railBtn").onclick = () => setRail(true);
// Wide screens can hide the sidebar for good (remembered); the Lists button then opens it
// over the list, as on phones, and the details sit beside the list on narrower windows.
const RAIL_HIDDEN = "bbt_rail_hidden";
const railHidden = () => document.body.classList.contains("norail");
function setRailHidden(on) {
  document.body.classList.toggle("norail", on);
  on ? localStorage.setItem(RAIL_HIDDEN, "1") : localStorage.removeItem(RAIL_HIDDEN);
  setRail(false); renderRailHide(); scrollFocus();
}
function renderRailHide() {
  const label = railHidden() ? "Keep the sidebar open" : "Hide the sidebar";
  $("#railHide").ariaLabel = label; $("#railHide").title = `${label} (${keyOf("rail")})`;
}
function toggleRail() {
  if (matchMedia("(max-width:760px)").matches) setRail(!$("#rail").classList.contains("open")); // a sheet on phones
  else setRailHidden(!railHidden());
}
document.body.classList.toggle("norail", localStorage.getItem(RAIL_HIDDEN) === "1");
$("#railHide").onclick = () => setRailHidden(!railHidden());
// The toolbar can shrink to the search box on wide screens (remembered); its keys still work.
// Phones fold it behind View already.
const TOOLS_MIN = "bbt_tools_min";
const toolsMin = () => document.body.classList.contains("notools");
function setToolsMin(on) {
  document.body.classList.toggle("notools", on);
  on ? localStorage.setItem(TOOLS_MIN, "1") : localStorage.removeItem(TOOLS_MIN);
  renderToolsBtn(); scrollFocus();
}
function renderToolsBtn() {
  const b = $("#toolsBtn"), label = toolsMin() ? "Show the toolbar" : "Minimize the toolbar";
  b.ariaLabel = label; b.title = `${label} (${keyOf("tools")})`; b.ariaExpanded = String(!toolsMin());
}
document.body.classList.toggle("notools", localStorage.getItem(TOOLS_MIN) === "1");
$("#toolsBtn").onclick = () => setToolsMin(!toolsMin());
$("#railClose").onclick = () => { setRail(false); $("#railBtn").focus(); };
$("#scrim").onclick = () => setRail(false);
$("#moreBtn").onclick = () => { const on = $(".top").classList.toggle("more"); $("#moreBtn").ariaExpanded = String(on); };
$("#views").addEventListener("click", e => { const b = e.target.closest("[data-view]"); if (b) showView(b.dataset.view); });
$("#cats").addEventListener("change", e => { const c = +e.target.dataset.cat; e.target.checked ? S.cats.add(c) : S.cats.delete(c); saveCats(); load(); });
$("#cats").addEventListener("click", e => {
  const b = e.target.closest("[data-cats]"); if (!b) return;
  S.cats = b.dataset.cats === "all" ? new Set(Object.keys(CATS).map(Number)) : new Set();
  saveCats(); load();
});
// Sort, range and layout survive a reload.
const keep = (k, v) => localStorage.setItem(k, v);
$("#range").onchange = e => { S.range = e.target.value; keep("bbt_range", S.range); $("#customWrap").hidden = S.range !== "custom"; load(); };
$("#from").onchange = e => { S.from = e.target.value; keep("bbt_from", S.from); load(); };
$("#sort").onchange = e => { S.sort = e.target.value; keep("bbt_sort", S.sort); load().then(scrollFocus); };
let qT; $("#q").oninput = e => { clearTimeout(qT); qT = setTimeout(() => { S.q = e.target.value.trim(); load(); }, 250); };
$("#freeOnly").onchange = e => { S.free = e.target.checked; load(); };
const setBlur = on => {
  document.body.classList.toggle("blur", on); $("#blurT").checked = on;
  if (viewerOpen()) revealShots($("#lightbox").classList.contains("reveal"));
};
$("#blurT").onchange = e => setBlur(e.target.checked);
const setHideTitles = on => { document.body.classList.toggle("hide-titles", on); $("#hideT").checked = on; };
$("#hideT").onchange = e => setHideTitles(e.target.checked);
// hold Option/Alt to read blurred titles; let go to blur them again
const peek = on => document.body.classList.toggle("peek", on);
addEventListener("keydown", e => { if (e.key === "Alt") peek(true); });
addEventListener("keyup", e => { if (e.key === "Alt") peek(false); });
addEventListener("blur", () => peek(false));
// Away for a while: blur posters and titles, and cover anything shown on purpose.
// Nothing unblurs on return, so whoever touches the mouse next doesn't see them.
const awayMin = () => Math.max(0, +(localStorage.getItem("bbt_away_min") ?? 0) || 0);
let lastActive = Date.now(), awayT;
function goAway() {
  clearTimeout(awayT); awayT = null;
  peek(false); setBlur(true); setHideTitles(true);
  if (viewerOpen()) revealShots(false);
  if (SW.open && SW.revealed) { SW.revealed = false; renderSwMedia(); }
  if (IR.open) { IR.revealed = false; irRender(); }
}
function armAway() {
  clearTimeout(awayT); awayT = null;
  const ms = awayMin() * 60e3;
  if (!ms) return;
  // Fires when the quiet time is up, counted from the last thing done, not from when it was set.
  awayT = setTimeout(() => Date.now() - lastActive >= ms ? goAway() : armAway(), Math.max(0, lastActive + ms - Date.now()));
}
function active() {
  const ms = awayMin() * 60e3;
  if (ms && Date.now() - lastActive >= ms) goAway(); // a timer held back in a background tab
  lastActive = Date.now();
  if (ms && !awayT) armAway();
}
for (const ev of ["pointermove", "pointerdown", "keydown", "wheel", "touchstart", "scroll"])
  addEventListener(ev, active, {capture: true, passive: true});
document.addEventListener("visibilitychange", () => { if (!document.hidden) active(); });
function setGrid(on) {
  S.grid = on; keep("bbt_grid", on ? "1" : "0");
  $("#vGrid").ariaPressed = String(on); $("#vList").ariaPressed = String(!on);
}
$("#vList").onclick = () => { setGrid(false); render(); scrollFocus(); };
$("#vGrid").onclick = () => { setGrid(true); render(); scrollFocus(); };
$("#vSwipe").onclick = openSwipe;
$("#vReview").onclick = openReview;
$("#syncBtn").onclick = doSync;
$("#helpBtn").onclick = () => $("#help").showModal();
// The long pages have their way out in sight at the top, and close with a click beside them.
for (const id of ["help", "settings", "syncPage", "diskPage", "rankReport"]) {
  const d = $("#" + id); let beside = false;
  d.insertAdjacentHTML("afterbegin", `<form method="dialog" class="dlg-x"><button aria-label="Close"><svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg></button></form>`);
  const out = e => { const r = d.getBoundingClientRect(); return e.target === d && (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom); };
  d.addEventListener("pointerdown", e => { beside = out(e); });
  d.addEventListener("click", e => { if (beside && out(e)) d.close(); });
}
$("#setBtn").onclick = () => $("#settings").showModal();

/* ===== now: what waits and what runs =====
   A small panel that stays open beside the list. bbt's side (tracker requests, downloads,
   pictures it is reading from their hosts) is asked for once a second; the browser's side
   (pictures and screenshot reads held here) is read from this page. Torrent ids only. */
const NOW_OPEN = "bbt_now_open";
const NOW = {t: null, server: null, took: null, asked: 0, busy: false};
const secs = ms => ms < 950 ? `${Math.round(ms / 100) / 10} s` : ms < 60e3 ? `${Math.round(ms / 1000)} s` : `${Math.floor(ms / 60e3)} min ${Math.round(ms % 60e3 / 1000)} s`;
const NOW_KIND = {download:"Download", details:"Screenshots", counts:"Counts", watch:"New uploads", sync:"Sync", top:"Most seeded", older:"Older page", backfill:"Older uploads", pass:"Count refresh", pass_old:"Count refresh (old)"};
const NOW_STATE = {waiting:"waiting its turn", gap:"waiting out the gap", tracker:"at the tracker"};
const nowLi = (go, what, when) => `<li class="${go ? "go" : "wait"}"><span>${esc(what)}</span><span>${esc(when)}</span></li>`;
const nowList = (title, rows, none) => `<h5>${title}</h5>${rows.length ? `<ul>${rows.join("")}</ul>` : `<div class="none">${none}</div>`}`;
function renderNow() {
  if ($("#now").hidden) return;
  const sv = NOW.server, late = NOW.busy ? performance.now() - NOW.asked : 0;
  const ping = $("#nowPing");
  ping.textContent = late > 1500 ? `bbt hasn't answered for ${secs(late)}` : NOW.took == null ? "" : `bbt answered in ${Math.round(NOW.took)} ms`;
  ping.classList.toggle("late", late > 1500 || NOW.took > 1000);
  // downloads: bbt's, then any clicked here that bbt hasn't got yet
  const runs = sv?.downloads ?? [], atBbt = new Set(runs.map(r => r.id));
  const dls = runs.map(r => nowLi(r.state !== "countdown", `#${r.id} ${r.state === "countdown" ? "the tracker's countdown" : "asking the tracker"}`, secs(r.ms)));
  for (const id of S.downloading) if (!atBbt.has(id)) dls.push(nowLi(false, `#${id} clicked, not at bbt yet`, ""));
  const reqs = (sv?.requests ?? []).map(q => nowLi(q.state === "tracker",
    `${NOW_KIND[q.kind] ?? q.kind}${q.id ? ` #${q.id}` : ""}${q.step ? ` (${q.step})` : ""}: ${NOW_STATE[q.state] ?? q.state}`, secs(q.ms)));
  // screenshot reads held in this page
  const reads = [];
  for (const [id, why] of detailsBusy) if (!detailsWait.some(w => w[0] === id)) reads.push(nowLi(true, `#${id} asked`, why === "tracker" ? "from the tracker" : ""));
  for (const [id] of detailsWait) reads.push(nowLi(false, `#${id} waiting here`, ""));
  // pictures
  const kinds = [...imgBusy.values()], shots = kinds.filter(k => k === "shot").length, ahead = kinds.length - shots;
  // A poster far down the list has its address but isn't asked for until it is scrolled near,
  // and the browser doesn't say which is which: count the ones near the screen.
  let other = 0;
  for (const img of document.images) {
    if (img.complete || !img.hasAttribute("src") || imgBusy.has(img)) continue;
    if (img.loading === "lazy") {
      const r = (img.closest("[data-id]") ?? img).getBoundingClientRect();
      if (r.bottom < -2500 || r.top > innerHeight + 2500 || !r.width) continue;
    }
    other++;
  }
  const aheadWait = [...wants.values()].reduce((n, l) => n + l.length, 0);
  const pics = [];
  if (shots) pics.push(nowLi(true, "Screenshots in details", `${shots} loading`));
  if (ahead) pics.push(nowLi(true, "Fetched ahead", `${ahead} loading`));
  if (other) pics.push(nowLi(true, "Posters and the picture shown", `about ${other} loading`));
  if (nearShots.size) pics.push(nowLi(false, "Screenshots near the screen", `${nearShots.size} waiting`));
  if (aheadWait) pics.push(nowLi(false, "To fetch ahead", `${aheadWait} waiting`));
  if (sv?.images_fetching) pics.push(nowLi(true, "bbt reading from image hosts", `${sv.images_fetching}`));
  $("#nowBody").innerHTML = nowList("Downloads", dls, "None")
    + nowList("Tracker requests", reqs, sv ? "None" : "…")
    + nowList("Screenshot reads from this page", reads, "None")
    + nowList("Pictures", pics, "None loading or waiting");
}
async function askNow() {
  if (NOW.busy) return renderNow(); // still waiting for the last answer: that wait is shown
  NOW.busy = true; NOW.asked = performance.now();
  try { NOW.server = await api("GET", "/api/now"); NOW.took = performance.now() - NOW.asked; }
  catch { NOW.server = null; NOW.took = null; }
  NOW.busy = false;
  renderNow();
}
function setNow(on) {
  $("#now").hidden = !on; $("#nowBtn").ariaExpanded = String(on);
  localStorage.setItem(NOW_OPEN, on ? "1" : "0");
  clearInterval(NOW.t); NOW.t = null;
  if (!on) return;
  NOW.t = setInterval(() => { if (!document.hidden) askNow(); }, 1000);
  renderNow(); askNow();
}
$("#nowBtn").onclick = () => setNow($("#now").hidden);
$("#nowClose").onclick = () => setNow(false);

/* ===== sync page ===== */
const SP = {data: null, timer: null, busy: false};
const fmtDay = dateFmt({day:"numeric", month:"short", year:"numeric"});
const SP_KINDS = {sync:"Sync", top:"Most seeded", pass:"Counts, last 14 days", pass_old:"Counts, older", older:"Older page (scroll)", backfill:"Load older uploads"};
const dayInput = t => new Date((t + ICT) * 1000).toISOString().slice(0, 10);
const inputDay = v => Math.floor(Date.parse(v + "T00:00:00+07:00") / 1000);
function spNow(d) {
  const r = d.refresh, lines = [];
  if (!r.enabled) lines.push("Background refreshing is off (BBT_REFRESH in .env).");
  else if (r.paused) lines.push(`<span class="warn">Stopped: ${esc(plainError(r.paused.reason))}</span>`);
  else if (r.quiet_until) lines.push(`Quiet hours: background work starts again at ${fmtTime(r.quiet_until)}.`);
  const pass = (p, next, what) => !p ? "" : !p.finished_at
    ? `${what}: page ${p.next_page - (p.start_page ?? 0) + 1} of about ${Math.max(1, p.max_pages - (p.start_page ?? 0))}.`
    : `${what}: refreshed ${fmtWhen(p.finished_at)}${next ? `, next ${fmtWhen(next)}` : ""}.`;
  const b = d.backfill;
  if (b?.status === "running") lines.push("Loading older uploads (below).");
  lines.push(pass(r.pass, r.next_pass_at, "Counts, last 14 days"));
  lines.push(pass(r.pass_old, r.next_pass_old_at, "Counts, older days"));
  const ls = d.sync.last_sync;
  lines.push(d.sync.running ? "A sync or list read is running." : ls ? `Last sync ${fmtWhen(ls.finished_at)}: ${ls.new_count} new.${r.enabled ? " Background sync every 15 minutes." : ""}` : "Not synced yet.");
  lines.push(d.top_fetched_at ? `Most seeded read ${fmtWhen(d.top_fetched_at)}.` : "Most seeded not read yet.");
  return `<section class="sp-card"><h4>Now</h4>${lines.filter(Boolean).map(l => `<p>${l}</p>`).join("")}
    <p class="hint">Today: ${plural(r.requests_today ?? 0, "tracker request")} · background pace up to ${r.per_min} a minute${r.quiet ? ` · quiet ${String(r.quiet.from).padStart(2, "0")}:00–${String(r.quiet.to).padStart(2, "0")}:00` : ""}</p></section>`;
}
function spCoverage(d) {
  const c = d.coverage;
  if (!c.from) return `<section class="sp-card"><h4>What bbt has</h4><p>Nothing yet: sync once first.</p></section>`;
  const days = c.days, max = Math.max(1, ...days.map(x => x.uploads));
  const cls = h => h < 5 ? "fresh" : h < 24 ? "mid" : "";
  const n = Math.round((d.now - c.from) / DAY);
  return `<section class="sp-card"><h4>What bbt has</h4>
    <p>Every upload from <b>${fmtDay(c.from)}</b> to now: ${plural(n, "day")}, ${(c.torrents ?? 0).toLocaleString("en-GB")} torrents, about ${Math.round(c.uploads_per_day)} a day.</p>
    <div class="sp-bars" role="img" aria-label="Uploads per day, coloured by how fresh their counts are">${days.map(x => `<i class="${cls(x.age_h)}" style="height:${Math.max(4, Math.round(x.uploads / max * 100))}%" title="${fmtDay(x.day)}: ${x.uploads} uploads, counts about ${x.age_h < 1 ? "under an hour" : Math.round(x.age_h) + " h"} old"></i>`).join("")}</div>
    <div class="sp-axis"><span>${days.length ? fmtDay(days[0].day) : ""}</span><span>today</span></div>
    <div class="sp-key"><span><i class="fresh"></i>counts under 5 h old</span><span><i class="mid"></i>under a day</span><span><i></i>older</span></div></section>`;
}
function spEstimate(d, target) {
  const c = d.coverage, per = c.uploads_per_day || 300;
  const days = Math.max(0, (c.from - target) / DAY), pages = Math.ceil(days * per / 50);
  const mins = Math.ceil(pages * (d.refresh.gap_secs ?? 30) / 60), left = d.budget.left;
  const spread = pages > left ? ` Today's budget covers ${left}; the rest continues ${pages - left > d.budget.per_day ? `over ${Math.ceil((pages - left) / d.budget.per_day)} more days` : "tomorrow"}.` : "";
  return pages ? `About ${plural(pages, "page")}, ${Math.round(days * per).toLocaleString("en-GB")} torrents, ${mins < 60 ? plural(mins, "minute") : `${(mins / 60).toFixed(1)} hours`} at the background pace.${spread}` : "bbt already has every upload from then.";
}
function spOlder(d) {
  const c = d.coverage, b = d.backfill;
  if (!c.from) return "";
  const head = `<h4>Load older uploads</h4>`;
  if (b && (b.status === "running" || b.status === "waiting")) {
    const span = Math.max(1, b.from - b.target), done = Math.min(1, Math.max(0, (b.from - c.from) / span));
    return `<section class="sp-card">${head}
      <p>Going back to <b>${fmtDay(b.target)}</b>: reached ${fmtDay(c.from)} · ${plural(b.pages, "page")} · ${b.added} new torrents</p>
      <div class="sp-prog" role="progressbar" aria-valuenow="${Math.round(done * 100)}" aria-valuemin="0" aria-valuemax="100"><i style="width:${Math.round(done * 100)}%"></i></div>
      <div class="sp-row"><span class="hint">${b.status === "waiting" ? "Today's page budget is used up: it carries on tomorrow." : d.refresh.paused ? "Held while background work is stopped." : d.refresh.quiet_until ? `Held for quiet hours until ${fmtTime(d.refresh.quiet_until)}.` : `One page every ${d.refresh.gap_secs ?? 30} seconds or so.`} ${d.budget.left} of ${d.budget.per_day} pages left today.</span><button type="button" data-sp="stop">Stop</button></div></section>`;
  }
  const min = d.now - d.budget.max_days_back * DAY, def = Math.max(min, c.from - 7 * DAY);
  const last = b?.status === "done" ? `<p class="hint">Last run: loaded back to ${fmtDay(b.target)}, ${plural(b.pages, "page")}, ${b.added} new torrents.</p>`
    : b?.status === "stopped" ? `<p class="hint">Last run stopped at ${fmtDay(c.from)} after ${plural(b.pages, "page")}.</p>` : "";
  return `<section class="sp-card">${head}
    <div class="sp-row"><label for="spTarget">Go back to</label><input type="date" id="spTarget" min="${dayInput(min)}" max="${dayInput(c.from - DAY)}" value="${dayInput(def)}">
    <button type="button" class="primary" data-sp="start" ${d.budget.left ? "" : "disabled"}>Start</button></div>
    <p id="spEst">${spEstimate(d, def)}</p>
    <p class="hint">${d.budget.left} of ${d.budget.per_day} older pages left today, shared with scrolling to the end of Everything. Runs in the background at the background pace; you can close this page.</p>${last}</section>`;
}
function spActivity(d) {
  if (!d.activity.length) return `<section class="sp-card"><h4>Recent activity</h4><p class="hint">Nothing yet.</p></section>`;
  return `<section class="sp-card"><h4>Recent activity</h4><div class="rr-wrap"><table class="sp-log"><thead><tr><th>When</th><th>What</th><th class="n">Pages</th><th class="n">New</th><th>How it ended</th></tr></thead><tbody>
    ${d.activity.map(a => `<tr class="${/^stopped:/.test(a.detail) ? "bad" : ""}"><td>${fmtWhen(a.started_at)}${a.finished_at - a.started_at > 90 ? `<br><span class="hint">to ${fmtTime(a.finished_at)}</span>` : ""}</td><td>${esc(SP_KINDS[a.kind] ?? a.kind)}</td><td class="n">${a.pages}</td><td class="n">${a.new_count || ""}</td><td>${esc(/^stopped:/.test(a.detail) ? "Stopped: " + plainError(a.detail.slice(8)) : a.detail)}</td></tr>`).join("")}
    </tbody></table></div></section>`;
}
function renderSyncPage() {
  const d = SP.data; if (!d) return;
  const r = d.refresh, wait = Math.ceil(d.sync.cooldown_seconds / 60);
  $("#spActs").innerHTML = `<button type="button" data-sp="sync" ${d.sync.running || wait || SP.busy ? "disabled" : ""}>${wait ? `Sync again in ${wait} min` : "Sync now"}</button>
    <button type="button" data-sp="top" ${d.sync.running || SP.busy ? "disabled" : ""}>Refresh most seeded</button>
    ${r.enabled ? r.paused ? `<button type="button" data-sp="resume">Resume background</button>` : `<button type="button" data-sp="pause">Pause background</button>` : ""}`;
  // Keep a date being picked: only the parts around it are redrawn.
  const picked = $("#spTarget")?.value;
  $("#spBody").innerHTML = spNow(d) + spCoverage(d) + spOlder(d) + spActivity(d);
  const inp = $("#spTarget");
  if (inp && picked && picked >= inp.min && picked <= inp.max) { inp.value = picked; $("#spEst").textContent = spEstimate(d, inputDay(picked)); }
}
async function loadSyncPage() {
  try { SP.data = await api("GET", "/api/syncpage"); renderSyncPage(); }
  catch (e) { $("#spBody").innerHTML = `<p class="err">Couldn't load the sync page. ${esc(e.message)}</p>`; }
}
function openSyncPage() {
  const dlg = $("#syncPage");
  if (!dlg.open) dlg.showModal();
  loadSyncPage();
  clearInterval(SP.timer);
  SP.timer = setInterval(() => { if (dlg.open && document.visibilityState === "visible" && !dlg.querySelector("input:focus")) loadSyncPage(); }, 5000);
}
$("#spBtn").onclick = openSyncPage;
$("#syncPage").addEventListener("close", () => { clearInterval(SP.timer); if (location.hash === "#sync") history.replaceState(null, "", location.pathname); loadKeepingPlace(); });
$("#syncPage").addEventListener("input", e => { if (e.target.id === "spTarget" && e.target.value && SP.data) $("#spEst").textContent = spEstimate(SP.data, inputDay(e.target.value)); });
$("#syncPage").addEventListener("click", async e => {
  const act = e.target.closest("[data-sp]")?.dataset.sp; if (!act || SP.busy) return;
  SP.busy = true; renderSyncPage();
  try {
    if (act === "start") {
      const v = $("#spTarget").value;
      if (!v) throw new Error("Pick a date first.");
      await api("POST", "/api/backfill", {target: inputDay(v)});
    } else if (act === "stop") await api("POST", "/api/backfill/stop");
    else if (act === "pause") await api("POST", "/api/refresh/pause");
    else if (act === "resume") await api("POST", "/api/refresh/resume");
    else if (act === "top") await api("POST", "/api/top");
    else if (act === "sync") { SP.busy = false; await loadSyncPage(); doSync().then(loadSyncPage); return; }
  } catch (err) { toast(plainError(err.message), false); }
  finally { SP.busy = false; }
  await loadSyncPage();
});
if (location.hash === "#sync") openSyncPage();

/* ===== disks: where your torrents are =====
   Filled by `bbt-server scan`, run on the machine that has the disks. bbt itself sees none. */
const DK = {data: null, q: "", vol: "", state: "", sort: "new"};
const DK_SHOW = 100;
const fmtBytes = b => b >= 1099511627776 ? (b / 1099511627776).toFixed(2) + " TB" : b && b < 1048576 ? Math.max(1, Math.round(b / 1024)) + " KB" : fmtSize(b);
const DK_FILTERS = {found:"On disk", gaps:"Missing or unfinished", unchecked:"Not looked for yet", gone:"Not in Transmission"};
const dkVol = id => DK.data.volumes.find(v => v.id === id);
// A path without its drive's own folder in front.
const dkInside = (path, vol) => vol && vol.mount !== "/" && path.startsWith(vol.mount + "/") ? path.slice(vol.mount.length) : path;
function dkStatus(h) {
  if (!h.in_client) return ["gone", "Not in Transmission"];
  if (!h.files) return ["none", "No file chosen"];
  if (h.state === "found") return ["found", "On disk"];
  // Transmission's own record says so, even for a drive that is away.
  if (!h.complete) return ["gaps", "Unfinished"];
  if (h.state === "unchecked") return ["unchecked", "Not looked for yet"];
  return ["gaps", h.state === "missing" ? "Files not found" : "Some files missing"];
}
function dkDrives(d) {
  const sum = d.held.reduce((n, h) => n + h.size_bytes, 0), tied = d.held.filter(h => h.torrent_id).length;
  return `<section class="sp-card"><h4>Drives</h4><div class="rr-wrap"><table class="sp-log dk-vols"><thead><tr><th>Drive</th><th>Format</th><th class="n">Torrents</th><th class="n">Their size</th><th class="n">Free</th><th>Seen</th></tr></thead><tbody>
    ${d.volumes.filter(v => v.connected || v.torrents).map(v => `<tr class="${v.connected ? "" : "bad"}"><td title="${esc(v.mount)}">${esc(v.name)}</td><td>${v.fs ? esc(v.fs) + (v.writable === false ? ", read-only" : "") : "—"}</td><td class="n">${v.torrents}</td><td class="n">${fmtBytes(v.bytes)}</td><td class="n">${v.free_bytes != null && v.total_bytes ? `<span>${fmtBytes(v.free_bytes)}</span> <span>of ${fmtBytes(v.total_bytes)}</span>` : "—"}</td><td>${v.connected ? "Connected" : v.seen_at ? `Last connected ${fmtWhen(v.seen_at)}` : "Not connected during a scan yet"}</td></tr>`).join("")}
    </tbody></table></div>
    <p class="hint">${plural(d.held.length, "torrent")}, ${fmtBytes(sum)} chosen to download; ${tied} tied to a torrent in bbt's lists. Sizes leave out files you deselected. A drive that was not connected keeps what bbt last knew about it.</p></section>`;
}
/* ===== held twice: free the room of a second copy =====
   /api/dedup lists the files more than one torrent holds, with what bbt may do about each as
   things stand. Nothing happens before Review and its confirmation. Then bbt's helper reads both
   copies in full and, only if every byte is the same, shares their space or removes one. */
const TW = {data: null, error: null, choice: new Map(), trash: true, timer: 0, looking: false, sending: false, askError: null};
const TW_OK = `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M8 12.5l2.8 2.8L16 9.5"/></svg>`;
const TW_GONE = "#F3A3B6";
const twKey = g => g.files.map(f => `${f.hash}:${f.idx}`).join("|");
// A copy that is a second name for another takes no room: there is nothing to do with it.
const twOwn = g => g.files.map((f, i) => [f, i]).filter(([f]) => !f.shared);
const twOneDrive = g => twOwn(g).every(([f]) => f.volume_id === twOwn(g)[0][0].volume_id);
const twRunning = () => !!TW.data?.run?.running;
const twCopies = n => n === 1 ? "1 copy" : `${n} copies`;
const twPairs = n => n === 1 ? "1 file" : `${n} files`;
const twDrive = f => f.drive ?? "a drive bbt has not seen";
const twSum = (list, size = x => x.size_bytes) => list.reduce((n, x) => n + size(x), 0);
// Why nothing at all can be changed now, or "".
function twCant() {
  const d = TW.data;
  if (!d.transmission.on) return "bbt has no address for Transmission (TRANSMISSION_RPC_URL in .env), so it can't tell it which files go.";
  if (d.transmission.error) return `${d.transmission.error} Nothing can be changed until it answers.`;
  return "";
}
const twOptions = g => g.why ? [] : g.share ? ["share", "leave"] : [...g.keep.map(i => "keep:" + i), "leave"];
// On one drive it matters little which copy stays: the one you have had longest is suggested.
// Across two drives bbt doesn't guess: which drive should keep the file is yours to say.
const twSuggest = g => g.why ? undefined : g.share ? "share" : twOneDrive(g) && g.keep.length ? "keep:" + g.keep[0] : undefined;
function twChoice(g) {
  const k = twKey(g);
  if (!TW.choice.has(k)) TW.choice.set(k, twSuggest(g));
  const c = TW.choice.get(k);
  return twOptions(g).includes(c) ? c : undefined;
}
function twLabel(g, o) {
  if (o === "share") return "Share the space";
  if (o === "leave") return twOwn(g).length === 2 ? "Leave both" : "Leave them";
  const i = +o.slice(5), f = g.files[i];
  const alone = f.drive && twOwn(g).filter(([x]) => x.drive === f.drive).length === 1;
  return !twOneDrive(g) && alone ? `Keep on ${f.drive}` : `Keep copy ${i + 1}`;
}
// What becomes of the torrent whose copy goes.
const twAfter = f => f.others
  ? `Its torrent keeps its other ${f.others === 1 ? "file" : `${f.others} files`} and stops asking for this one.`
  : `Its torrent has nothing else, so it leaves Transmission${f.doing === "seeding" ? " and stops seeding" : ""}. bbt keeps the .torrent.`;
function twThen(g, c) {
  const own = twOwn(g);
  if (!c) return `Choose which ${twOneDrive(g) ? "copy stays" : "drive keeps it"}, or leave ${own.length === 2 ? "both" : "them"}.`;
  if (c === "leave") return "Nothing changes.";
  if (c === "share") return `bbt compares ${own.length === 2 ? "the two" : "them"} byte for byte. If they match, the names share one file. Every torrent keeps seeding.`;
  const gone = own.filter(([, i]) => i !== +c.slice(5)), which = listAnd(gone.map(([, i]) => i + 1));
  const where = [...new Set(gone.map(([f]) => twDrive(f)))];
  const how = TW.trash ? `moves ${gone.length === 1 ? "copy" : "copies"} ${which} to the Trash on ${listAnd(where)}` : `deletes ${gone.length === 1 ? "copy" : "copies"} ${which}`;
  return `bbt compares ${own.length === 2 ? "the two" : "them"} byte for byte. If they match, it ${how}. ${gone.length === 1 ? twAfter(gone[0][0]) : ""}`;
}
// What the choices made so far add up to.
function twTally() {
  const t = {share: [], remove: [], freed: new Map(), open: 0, items: []};
  const add = (drive, n) => t.freed.set(drive, (t.freed.get(drive) ?? 0) + n);
  const key = f => ({hash: f.hash, idx: f.idx});
  for (const g of TW.data.groups) {
    if (g.why) continue;
    const c = twChoice(g), own = twOwn(g);
    if (!c) { t.open++; continue; }
    if (c === "leave") continue;
    if (c === "share") {
      t.share.push(g); add(twDrive(own[0][0]), g.size_bytes * (own.length - 1));
      t.items.push({keep: key(own[0][0]), action: "share"});
    } else {
      const stays = +c.slice(5);
      for (const [f, i] of own) if (i !== stays) { t.remove.push({g, f}); add(twDrive(f), g.size_bytes); }
      t.items.push({keep: key(g.files[stays]), action: "remove"});
    }
  }
  t.bytes = [...t.freed.values()].reduce((a, b) => a + b, 0);
  return t;
}
const twPerDrive = map => listAnd([...map].map(([drive, n]) => `${fmtBytes(n)} on ${esc(drive)}`));
function twCopy(f, i, c) {
  const stays = c?.startsWith("keep:") ? +c.slice(5) : null, goes = stays != null && !f.shared && i !== stays;
  const fate = f.shared ? `<span class="tag" title="A second name for another of these files, taking no room of its own.">Shares its room</span>`
    : c === "share" ? `<span class="tag state" style="--state:var(--got)">Shares one file</span>`
    : goes ? `<span class="tag state" style="--state:${TW_GONE}">${TW.trash ? "To the Trash" : "Deleted"}</span>`
    : stays != null ? `<span class="tag">Stays</span>` : "<span></span>";
  const doing = f.doing ? ` · ${f.doing}${f.uploaded ? `, ${fmtBytes(f.uploaded)} uploaded` : ""}` : "";
  return `<li class="tw-copy${goes ? " goes" : ""}"><span class="k" aria-hidden="true">${i + 1}</span><span class="p dk-name"><span class="sr">Copy ${i + 1}: </span>${esc(f.at ?? f.path)}</span>${fate}
    <span class="t"><b>${esc(twDrive(f))}</b> · <span class="dk-name">${esc(f.torrent)}</span> · ${f.others ? `1 of ${f.others + 1} files` : "its only file"}${doing}</span></li>`;
}
function twGroup(g, gi, off) {
  const c = off ? undefined : twChoice(g);
  const top = `<div class="tw-top"><b>${fmtBytes(g.size_bytes)} × ${g.files.length}</b><span class="tag state" style="--state:var(${g.proved ? "--got" : "--watch"})">${g.proved ? "Identical" : "Same size"}</span><span class="dk-name">${esc(g.files[0].path.split("/").pop())}</span></div>`;
  const copies = `<ul class="tw-copies">${g.files.map((f, i) => twCopy(f, i, g.why ? undefined : c)).join("")}</ul>`;
  if (g.why) return `<div class="tw">${top}${copies}<p class="tw-then why">${esc(g.why)}</p></div>`;
  const choice = `<div class="ck-choice" role="radiogroup" aria-label="${esc(g.files[0].path.split("/").pop())}">${twOptions(g).map(o => `<label><input type="radio" name="tw${gi}" value="${o}" data-g="${gi}" ${c === o ? "checked" : ""} ${off ? "disabled" : ""}><span>${esc(twLabel(g, o))}</span></label>`).join("")}</div>`;
  // One of two copies is on a drive this Mac can't write to: only the other can go.
  const fixed = !g.share && twOwn(g).length === 2 && g.keep.length === 1 ? ` ${esc(twDrive(g.files[g.keep[0]]))} can only be read from this Mac, so only the other copy can go.` : "";
  return `<div class="tw${c || off ? "" : " open"}">${top}${choice}${copies}<p class="tw-then">${esc(twThen(g, twChoice(g)))}${fixed}</p></div>`;
}
// How a run went, in a few words.
function twRunHead(run) {
  const done = run.steps.filter(s => s.state === "done");
  const freed = twSum(done.filter(s => s.action === "share" || !run.trash)), binned = twSum(done.filter(s => s.action === "remove" && run.trash));
  return freed ? `Freed ${fmtBytes(freed)}` : binned ? `${fmtBytes(binned)} moved to the Trash` : "Nothing was changed";
}
function twStep(run, s, i) {
  const title = `<b><span class="dk-name">${esc(s.at ?? s.name)}</span> <span>${fmtBytes(s.size_bytes)}${s.drive ? ` · ${esc(s.drive)}` : ""}</span></b>`;
  const other = `the copy in <span class="dk-name">${esc(s.keep_torrent)}</span>`;
  let text, no = false;
  if (s.state === "waiting") text = "Waiting its turn.";
  else if (s.state === "comparing") {
    const read = i === run.at ? Math.min(run.read_bytes, s.size_bytes) : 0;
    text = `<span class="tw-prog" role="status"><i style="--p:${(read / s.size_bytes * 100).toFixed(1)}%"></i><span>Comparing with ${other}… ${fmtBytes(read)} of ${fmtBytes(s.size_bytes)}</span></span>`;
  } else if (s.state === "acting") text = `<strong>Every byte matched.</strong> ${s.action === "share" ? "Sharing the space…" : run.trash ? "Moving it to the Trash…" : "Deleting it…"}`;
  else if (s.state === "done" && s.action === "share") text = `<strong>Every byte matched.</strong> It now shares one file with ${other}: ${fmtBytes(s.size_bytes)} freed. Both torrents keep seeding.`;
  else if (s.state === "done") text = `<strong>Every byte matched.</strong> ${run.trash ? `It is in the Trash${s.drive ? ` on ${esc(s.drive)}` : ""}: ${fmtBytes(s.size_bytes)} comes back when you empty it.` : `It is deleted: ${fmtBytes(s.size_bytes)} freed.`} ${s.gone ? "Its torrent had nothing else, so it left Transmission. bbt keeps the .torrent." : "Its torrent keeps the rest and no longer asks for this one."}`;
  else if (s.state === "differ") { no = true; text = `<strong>Left alone.</strong> It differs from ${other}, first at ${fmtBytes(s.differ_at)} in. bbt no longer lists the two as one file.`; }
  else if (s.state === "skipped") { no = true; text = `<strong>Not started.</strong> ${esc(s.note ?? "")}`; }
  else { no = true; text = `<strong>Left alone.</strong> ${esc(s.note ?? "")}`; }
  return `<li class="${no ? "no" : ""}">${title}<span>${text}</span></li>`;
}
function twRun(run) {
  if (!run) return "";
  const n = run.steps.length, binned = new Map();
  for (const s of run.steps) if (s.state === "done" && s.action === "remove" && run.trash) binned.set(s.drive ?? "its drive", (binned.get(s.drive ?? "its drive") ?? 0) + s.size_bytes);
  const head = run.running ? (run.at >= n ? "Looking at the disks again…" : `Working: ${run.at + 1} of ${n}`) : twRunHead(run);
  const stop = run.running && run.at < n ? `<button type="button" data-tw="stop" ${run.stopping ? "disabled" : ""}>${run.stopping ? "Stopping after this one…" : "Stop after this one"}</button>` : "";
  return `<div class="tw-note${run.running ? " busy" : ""}">${run.running ? CK_ICON : TW_OK}<h5 tabindex="-1" id="twRunHead"><span>${head}${run.running || !run.finished_at ? "" : `<small>${fmtAgo(run.finished_at)}</small>`}</span>${stop}</h5>
    ${run.running ? `<p class="hint">You can close this page and keep using bbt. Transmission keeps running.</p>` : ""}
    ${!run.running && binned.size ? `<p>In the Trash: ${twPerDrive(binned)}. The space comes back when you empty the Trash with the drive connected.</p>` : ""}
    <ul class="tw-steps">${run.steps.map((s, i) => twStep(run, s, i)).join("")}</ul></div>`;
}
function twPlan() {
  const d = TW.data;
  if (twRunning() || !d.groups.some(g => !g.why)) return "";
  const cant = !d.agent.on ? "Nothing can be changed while bbt's helper is away." : twCant() ? "Nothing can be changed while Transmission isn't answering." : "";
  if (cant) return `<div class="tw-plan"><div><p>${cant}</p></div><button type="button" class="primary" disabled>Review</button></div>`;
  const t = twTally(), open = t.open ? `${twPairs(t.open)} on two drives ${t.open === 1 ? "waits" : "wait"} for your choice` : "";
  if (!t.items.length) return `<div class="tw-plan"><div><p>Nothing chosen.</p>${open ? `<p class="hint">${open}</p>` : ""}</div><button type="button" class="primary" disabled>Review</button></div>`;
  const what = [t.share.length && `${twPairs(t.share.length)} will share ${t.share.length === 1 ? "its" : "their"} space`, t.remove.length && `${twCopies(t.remove.length)} ${t.remove.length === 1 ? "goes" : "go"} ${TW.trash ? "to the Trash" : "for good"}`, open].filter(Boolean);
  return `<div class="tw-plan"><div><p>Frees <b>${fmtBytes(t.bytes)}</b>: ${twPerDrive(t.freed)}.</p><p class="hint">${what.join(" · ")}</p></div>
    <button type="button" class="primary" data-tw="review">Review</button></div>`;
}
const TW_SECTIONS = [
  ["share", "Where two names can share one file", "Nothing is removed, and every torrent keeps seeding."],
  ["same", "Both on one drive", "This drive can't share one file between two names, so one copy has to go."],
  ["cross", "On two drives", "bbt doesn't guess which drive should keep it. Removing a copy that is seeding ends its seeding."],
  ["blocked", "Can't be done right now", ""],
];
const twSection = g => g.why ? "blocked" : g.share ? "share" : twOneDrive(g) ? "same" : "cross";
function twHTML() {
  const d = TW.data;
  if (!d) return `<section class="sp-card"><h4>Held twice</h4><p class="hint">${TW.error ? `Couldn't load this list. ${esc(TW.error)}` : "Loading…"}</p></section>`;
  const run = twRun(d.run);
  if (!d.group_count) return `<section class="sp-card"><h4>Held twice</h4><p class="hint">No big file is held by more than one torrent.</p>${run}</section>`;
  const off = twRunning() || !d.agent.on || !!twCant();
  // While a run is going its own files are listed above, as they are worked through.
  const busy = new Set(twRunning() ? d.run.steps.flatMap(s => [`${s.keep.hash}:${s.keep.idx}`, `${s.other.hash}:${s.other.idx}`]) : []);
  const shown = d.groups.map((g, gi) => [g, gi]).filter(([g]) => !g.files.some(f => busy.has(`${f.hash}:${f.idx}`)));
  const helper = d.agent.on ? "" : `<div class="tw-note off">${CK_ICON}<h5>bbt's helper isn't running, so bbt can look but not touch</h5>${hpHTML(d.agent)}</div>`;
  const client = d.agent.on && twCant() ? `<div class="tw-note off">${CK_ICON}<h5>Transmission isn't answering</h5><p>${esc(twCant())}</p></div>` : "";
  const secs = TW_SECTIONS.map(([key, title, sub]) => {
    const list = shown.filter(([g]) => twSection(g) === key);
    if (!list.length) return "";
    return `<div class="tw-sec"><div class="tw-gh"><h5>${title}<span>${twPairs(list.length)} · ${fmtBytes(twSum(list, ([g]) => g.size_bytes * (twOwn(g).length - 1)))} to free</span></h5>${sub ? `<p>${sub}</p>` : ""}</div>${list.map(([g, gi]) => twGroup(g, gi, off)).join("")}</div>`;
  }).join("");
  return `<section class="sp-card"><h4>Held twice</h4>
    <p><b>${plural(d.group_count, "big file")}</b> ${d.group_count === 1 ? "is" : "are"} held by more than one torrent. Keeping one copy of each would free <b>${fmtBytes(d.extra_bytes)}</b>.</p>
    <p class="hint">${d.proved_bytes ? `${fmtBytes(d.proved_bytes)} of that is certain: the torrents' own checksums agree. For the rest only` : "Only"} the size matches. Either way bbt reads every copy start to end before it touches one, and leaves them alone if a single byte differs. Files you deselected are not counted, nor is a file that shares its room with another.</p>
    ${run}${helper}${client}${secs}
    ${d.group_count > d.groups.length ? `<p class="hint">and ${d.group_count - d.groups.length} smaller ones</p>` : ""}
    ${twPlan()}</section>`;
}
function renderDkActs() {
  const on = TW.data?.agent.on, scans = DK.data?.scanned_at || DK.data?.volumes.length;
  const busy = TW.looking || twRunning() || mvRunning();
  const why = busy ? "Wait until bbt is done with your disks" : scans ? "" : "There are no scan results to clear";
  $("#dkActs").innerHTML = `<button type="button" id="dkForget" ${why ? `disabled title="${why}"` : ""}>Clear scan results</button>` + (on ? ` <button type="button" data-tw="look" ${TW.looking || twRunning() ? "disabled" : ""}>${TW.looking ? "Looking…" : "Look again"}</button>` : "");
}
// Redraw the list alone, keeping the choice that had the keyboard.
function renderTwice() {
  const box = $("#twBox"); if (!box) return;
  const a = document.activeElement, key = a?.dataset?.g ? `[name="${a.name}"][value="${a.value}"]` : a?.dataset?.tw ? `[data-tw="${a.dataset.tw}"]` : null;
  box.innerHTML = twHTML();
  if (key && box.contains(a) === false) box.querySelector(key)?.focus({preventScroll: true});
  renderDkActs();
}
function twAskHTML() {
  const t = twTally(), rm = t.remove.length, sh = t.share.length;
  const verb = rm ? `${TW.trash ? "Move" : "Delete"} ${twCopies(rm)}${sh ? `, share ${sh}` : TW.trash ? " to the Trash" : ""}` : "Share the space";
  return `<h3 id="twAskTitle">Free ${fmtBytes(t.bytes)}?</h3>
    <p>bbt reads every copy first, start to end. Copies that differ by a single byte are left alone, and no longer listed as one file.</p>
    ${rm ? `<h6>${TW.trash ? "Moved to the Trash" : "Deleted for good"}<span>${twCopies(rm)} · ${fmtBytes(twSum(t.remove, r => r.g.size_bytes))}</span></h6><ul>${t.remove.map(({g, f}) => `<li><span class="dk-name">${esc(f.at ?? f.path)}</span><small>${esc(twDrive(f))} · ${fmtBytes(g.size_bytes)} · ${twAfter(f)}</small></li>`).join("")}</ul>` : ""}
    ${sh ? `<h6>Sharing one file<span>${twPairs(sh)} · ${fmtBytes(twSum(t.share, g => g.size_bytes * (twOwn(g).length - 1)))} · nothing is removed</span></h6><ul>${t.share.map(g => `<li><span class="dk-name">${esc(g.files[0].path.split("/").pop())}</span><small>Every torrent keeps seeding.</small></li>`).join("")}</ul>` : ""}
    ${rm ? `<label class="good"><input type="checkbox" id="twForGood" ${TW.trash ? "" : "checked"}> Delete for good instead of moving to the Trash</label>
    <p class="last">${TW.trash ? "Each copy goes to the Trash of its own drive, where you can still put it back. The space comes back when you empty the Trash with that drive connected." : "A deleted copy can't be brought back. The copy that stays will have just been read in full."}${t.remove.some(r => r.f.others) ? " A file next to a removed one in the same torrent can show as a few MB short if Transmission ever checks it again." : ""}</p>` : ""}
    ${TW.askError ? `<p class="ck-err" role="alert">${CK_ICON}<span>${esc(TW.askError)}</span></p>` : ""}
    <div class="foot"><button type="button" data-tw="close">Not yet</button><button type="button" class="${rm ? "danger" : "primary"}" data-tw="go" ${TW.sending ? "disabled" : ""}>${TW.sending ? "Starting…" : verb}</button></div>`;
}
/* ----- bbt's helper: the part that runs on the Mac with the disks -----
   Every page that needs it is told {on, can_start, starting}. Once the Mac was set up for it,
   a button starts it. Before that, the command that sets it up is shown. */
const HP = {busy: false, error: ""};
const HP_SETUP = "cargo run --release -p bbt-server -- agent --install";
const hpBusy = a => HP.busy || !!a?.starting;
const hpCan = a => !!a?.can_start || hpBusy(a);
function hpHTML(a, label = "Start the helper") {
  if (!hpCan(a)) return `<p>To start it with a button, run this once on the Mac that has Transmission, in bbt's folder:</p><pre>${HP_SETUP}</pre>`;
  return `<p><button type="button" class="primary" data-hp ${hpBusy(a) ? "disabled" : ""}>${hpBusy(a) ? "Starting…" : label}</button></p>
    <p class="hint" role="status">${hpBusy(a) ? "Starting it on the Mac. It scans your disks first. After an update of bbt it is also built first, which takes a minute or two." : "It scans your disks once when it starts, and stays until you log out of the Mac."}</p>
    ${HP.error && !hpBusy(a) ? `<p class="ck-err" role="alert">${CK_ICON}<span>${esc(HP.error)}</span></p>` : ""}`;
}
function hpDraw() {
  if ($("#diskPage").open) renderDiskPage();
  for (const [id, c] of CK) if (c.data) ckChanged(id);
}
// Start it, and follow it until it takes work or has stopped again. True when it is there.
async function hpStart() {
  if (HP.busy) return false;
  HP.busy = true; HP.error = ""; hideToast(); hpDraw();
  let on = false;
  try {
    let a = await api("POST", "/api/agent/start", {});
    while (!a.on && a.starting) { await new Promise(r => setTimeout(r, 1000)); a = await api("GET", "/api/agent"); }
    if (!a.on) throw new Error(`bbt's helper stopped before it was ready.${a.said ? ` It said: ${a.said}` : ""}`);
    on = true;
  } catch (e) { HP.error = e.message; }
  HP.busy = false;
  // A download check that is open keeps your choices, and can now offer your copies.
  if (on) for (const c of CK.values()) if (c.data) c.data.agent = {on: true};
  if ($("#diskPage").open) await dkReload();
  hpDraw();
  toast(on ? "bbt's helper is running." : HP.error, false);
  return on;
}
document.addEventListener("click", e => { if (e.target.closest("[data-hp]")) hpStart(); });
async function twLoad() {
  try { TW.data = await api("GET", "/api/dedup"); TW.error = null; }
  catch (e) { TW.error = e.message; }
}
// While a run is going, ask how far it is once a second; when it ends, look at everything anew.
function twWatch() {
  clearTimeout(TW.timer);
  if (!twRunning() || !$("#diskPage").open) return;
  TW.timer = setTimeout(async () => {
    await twLoad();
    if (twRunning()) renderTwice();
    else { await dkReload(); toast(`${twRunHead(TW.data.run)}.`, false); $("#twRunHead")?.focus({preventScroll: true}); }
    twWatch();
  }, 1000);
}
async function twAct(act) {
  if (act === "review") { TW.askError = null; $("#twAsk").innerHTML = twAskHTML(); $("#twAsk").showModal(); }
  else if (act === "close") $("#twAsk").close();
  else if (act === "stop") { try { await api("POST", "/api/dedup/stop", {}); await twLoad(); renderTwice(); } catch (e) { toast(e.message, false); } }
  else if (act === "look") {
    TW.looking = true; renderDiskPage();
    try { await api("POST", "/api/agent/scan", {}); } catch (e) { toast(e.message, false); }
    TW.looking = false; await dkReload();
  } else if (act === "go") {
    TW.sending = true; TW.askError = null; $("#twAsk").innerHTML = twAskHTML();
    try {
      const {run} = await api("POST", "/api/dedup", {trash: TW.trash, items: twTally().items});
      TW.data.run = run; $("#twAsk").close(); renderTwice(); twWatch();
      $("#twRunHead")?.scrollIntoView({block: "nearest"});
    } catch (e) { TW.askError = e.message; await twLoad(); renderTwice(); }
    TW.sending = false;
    if ($("#twAsk").open) $("#twAsk").innerHTML = twAskHTML();
  }
}
/* ===== your torrents: find them, and move them to another drive or folder =====
   /api/moves says of each torrent what Transmission does with it and why it can't be moved, if
   it can't. A move copies, reads the copy back, tells Transmission, and only then removes the
   original. */
const MV = {data: null, error: null, torrents: {}, sel: new Set(), last: null, dest: "", folder: "", typing: false, trash: false, timer: 0, sending: false, stopping: false, askError: null, hidden: null};
const MV_GO = `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M4 12h15M13 6l6 6-6 6"/></svg>`;
const MV_WAIT = `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="9"/></svg>`;
const DK_SORTS = {new: "Newest first", old: "Oldest first", big: "Biggest first"};
const mvRunning = () => !!MV.data?.run?.running;
// Why nothing at all can be moved now.
function mvCant() {
  if (MV.error) return ["Moving isn't available", MV.error];
  if (!MV.data.transmission.on) return ["bbt can't reach Transmission, so nothing can be moved", "Set TRANSMISSION_RPC_URL in .env: bbt has to tell it where the files went."];
  if (MV.data.transmission.error) return ["Transmission isn't answering, so nothing can be moved", MV.data.transmission.error];
  return null;
}
const mvOff = () => !MV.data || mvRunning() || twRunning() || !MV.data.agent.on || !!mvCant();
const mvWhy = h => (MV.torrents[h.hash] ?? {why: "Not known yet"}).why;
const mvDoing = h => { const d = MV.torrents[h.hash]?.doing; return d ? d[0].toUpperCase() + d.slice(1) : dkStatus(h)[1]; };
const mvFolderOf = h => { const at = dkInside(h.path ?? "", dkVol(h.volume_id)); return at.slice(0, at.lastIndexOf("/")) || "/"; };
// The folders a drive's torrents are in, the most used first.
function mvFolders(id) {
  const n = new Map();
  for (const h of DK.data.held) if (h.volume_id === id && h.path) n.set(mvFolderOf(h), (n.get(mvFolderOf(h)) ?? 0) + 1);
  return [...n].sort((a, b) => b[1] - a[1]).map(([f]) => f);
}
const mvDestWhy = v => !v.connected ? "not connected" : v.writable === false ? "read-only" : null;
const mvTidy = f => f.trim().replace(/(.)\/+$/, "$1");
function mvTally() {
  const picked = DK.data.held.filter(h => MV.sel.has(h.hash) && !mvWhy(h)), to = dkVol(+MV.dest), folder = mvTidy(MV.folder);
  const go = to ? picked.filter(h => h.volume_id !== to.id || mvFolderOf(h) !== folder) : picked;
  const cross = to ? go.filter(h => h.volume_id !== to.id) : [], need = twSum(cross), frees = new Map();
  for (const h of cross) { const d = dkVol(h.volume_id).name; frees.set(d, (frees.get(d) ?? 0) + h.size_bytes - h.shared_bytes); }
  return {picked, go, cross, need, frees, to, folder, there: picked.length - go.length, left: to?.free_bytes == null ? null : to.free_bytes - need};
}
function dkHits() {
  const q = DK.q.trim().toLowerCase(), when = h => h.added_at ?? 0;
  return DK.data.held.filter(h => (!q || h.name.toLowerCase().includes(q) || (h.path ?? "").toLowerCase().includes(q)) && (!DK.vol || h.volume_id === +DK.vol) && (!DK.state || dkStatus(h)[0] === DK.state))
    .sort((a, b) => DK.sort === "big" ? b.size_bytes - a.size_bytes : DK.sort === "old" ? when(a) - when(b) : when(b) - when(a));
}
function dkRows() {
  const hits = dkHits(), rows = hits.slice(0, DK_SHOW), off = mvOff();
  if (!hits.length) return `<p class="hint">No torrent fits.</p>`;
  const can = rows.filter(h => !mvWhy(h)), all = can.length > 0 && can.every(h => MV.sel.has(h.hash));
  return `<label class="mv-row head"><input type="checkbox" id="mvAll" ${all ? "checked" : ""} ${off || !can.length ? "disabled" : ""}><span>${can.length ? `Select the ${can.length} here that can move` : "None of these can be moved now"}</span><span class="sz">Size</span><span class="st">State</span></label>
    ${rows.map(h => { const v = dkVol(h.volume_id), why = MV.data && !mvRunning() ? mvWhy(h) : null, sel = MV.sel.has(h.hash) && !why, bad = dkStatus(h)[0] !== "found";
      return `<label class="mv-row${why ? " no" : ""}${sel ? " on" : ""}"><input type="checkbox" data-mv-t="${h.hash}" ${sel ? "checked" : ""} ${why || off ? "disabled" : ""}><span class="nm"><span class="dk-name">${esc(h.name)}</span><small title="${esc(h.path ?? "")}">${v ? `<b>${esc(v.name)}</b> ` : ""}<span class="dk-name">${h.path ? esc(mvFolderOf(h)) : "Not placed yet"}</span></small></span><span class="sz">${fmtBytes(h.size_bytes)}</span><span class="st" title="${h.checked_at ? `Looked for ${fmtWhen(h.checked_at)}` : "Never looked for"}">${esc(why ?? (bad ? dkStatus(h)[1] : mvDoing(h)))}</span></label>`; }).join("")}
    <p class="hint">${hits.length > DK_SHOW ? `Showing ${DK_SHOW} of ${hits.length}. Search to narrow it down.` : plural(hits.length, "torrent")}</p>`;
}
function mvRunHead(run) {
  const done = run.steps.filter(s => s.state === "done");
  if (!run.running) return done.length ? `Moved ${plural(done.length, "torrent")}, ${fmtBytes(twSum(done))}` : "Nothing was moved";
  if (run.at < run.steps.length) return `Moving ${run.at + 1} of ${run.steps.length}`;
  return run.steps.some(s => s.state === "settling") ? "Waiting to remove the originals" : "Looking at the disks again…";
}
function mvStep(run, s, i) {
  const seeds = MV.torrents[s.hash]?.doing === "seeding", from = esc(s.from_drive), to = esc(run.to.drive), read = i === run.at ? run.read_bytes : 0;
  let icon = MV_WAIT, cls = "", text = "Waiting its turn.";
  const bar = n => `<span class="tw-prog" role="status"><i style="--p:${(Math.min(1, n / Math.max(1, s.size_bytes)) * 100).toFixed(1)}%"></i></span>`;
  if (s.state === "copying") {
    icon = MV_GO; cls = "busy";
    const back = read > s.size_bytes, n = Math.min(s.size_bytes, back ? read - s.size_bytes : read);
    text = s.same_drive ? "Moving it to the other folder." : `${bar(n)}${back ? "Reading the copy back and comparing it" : `Copying to ${to}`}: ${fmtBytes(n)} of ${fmtBytes(s.size_bytes)}.${seeds ? ` Still seeding from ${from}.` : ""}`;
  } else if (s.state === "switching") { icon = MV_GO; cls = "busy"; text = "Telling Transmission the new place."; }
  else if (s.state === "settling") { icon = TW_OK; cls = "done"; text = `${seeds ? "Seeding from" : "Now on"} ${to}. The original goes once Transmission has written that down, within about 6 minutes.`; }
  else if (s.state === "done" && s.original_left) { icon = CK_ICON; cls = "no"; text = `Moved to ${to}, but the original stayed. ${esc(s.note)} You can remove it yourself.`; }
  else if (s.state === "done") { icon = TW_OK; cls = "done"; text = `${seeds ? "Seeding from" : "Now on"} ${to}.${s.same_drive ? "" : run.trash ? ` The original is in the Trash on ${from}.` : ` ${fmtBytes(s.frees_bytes)} freed on ${from}.`}`; }
  else if (s.state === "failed") { icon = CK_ICON; cls = "no"; text = esc(s.note ?? "It was left where it is."); }
  else if (s.state === "skipped") text = `Not started. ${esc(s.note ?? "")}`;
  return `<li class="${cls}">${icon}<span class="dk-name nm">${esc(s.name)}</span><span class="sz">${fmtBytes(s.size_bytes)}</span><span class="sub">${text}</span></li>`;
}
function mvRun() {
  const run = MV.data?.run;
  if (!run || (!run.running && MV.hidden === run.started_at)) return "";
  const good = run.steps.every(s => s.state === "done" && !s.original_left), n = st => run.steps.filter(s => s.state === st).length;
  const rest = run.running ? "You can close this page. The move carries on as long as bbt and its helper run." : [n("failed") && `${n("failed")} not moved`, n("skipped") && `${n("skipped")} not started`].filter(Boolean).join(" · ");
  return `<div class="tw-note${run.running ? " busy" : good ? "" : " off"}">${run.running ? MV_GO : good ? TW_OK : CK_ICON}<h5 tabindex="-1" id="mvRunHead"><span>${mvRunHead(run)}${run.finished_at ? `<small>${fmtAgo(run.finished_at)}</small>` : ""}</span>${run.running ? "" : `<button type="button" data-mv="hide">Hide</button>`}</h5>
    ${rest ? `<p class="hint">${rest}</p>` : ""}<ul class="mv-steps">${run.steps.map((s, i) => mvStep(run, s, i)).join("")}</ul></div>`;
}
function mvNote() {
  if (MV.error || mvRunning() || !MV.data) return MV.error ? `<div class="tw-note off">${CK_ICON}<h5>Moving isn't available</h5><p>${esc(MV.error)}</p></div>` : "";
  if (!MV.data.agent.on) return `<div class="tw-note off">${CK_ICON}<h5>bbt's helper isn't running, so nothing can be moved</h5>${hpHTML(MV.data.agent)}</div>`;
  const cant = mvCant();
  return cant ? `<div class="tw-note off">${CK_ICON}<h5>${cant[0]}</h5><p>${esc(cant[1])}</p></div>` : "";
}
function mvPlan() {
  const run = MV.data?.run;
  if (run?.running) {
    if (run.at >= run.steps.length) return "";
    return `<div class="tw-plan"><div class="mv-l"><p><b>Moving ${run.at + 1} of ${run.steps.length}.</b> <span class="dk-name">${esc(run.steps[run.at].name)}</span></p><p class="hint">${run.stopping ? "Stopping…" : "Stop now throws away the half-made copy. The original stays as it is."}</p></div>
      <div class="mv-acts"><button type="button" data-mv="after" ${run.stopping ? "disabled" : ""}>Stop after this one</button><button type="button" data-mv="stop" ${MV.stopping ? "disabled" : ""}>Stop now</button></div></div>`;
  }
  if (mvOff()) return "";
  const t = mvTally(), v = t.to;
  if (!t.picked.length) return "";
  let line = "Choose where they go.", ok = false;
  const short = text => `<span class="mv-short">${text}</span>`;
  if (v && mvDestWhy(v)) line = short(`${esc(v.name)} is ${mvDestWhy(v)}.`);
  else if (v && !t.folder.startsWith("/")) line = short(t.folder ? "Start the folder with /." : "Name a folder.");
  else if (v && !t.go.length) line = "Already there.";
  else if (v && t.left != null && t.left < 0) line = short(`${esc(v.name)} is ${fmtBytes(-t.left)} short: ${fmtBytes(v.free_bytes)} free, ${fmtBytes(t.need)} needed. Untick some.`);
  else if (v) {
    ok = true;
    line = t.cross.length ? `${t.left != null ? `Leaves ${fmtBytes(t.left)} free on ${esc(v.name)} · ` : ""}frees ${twPerDrive(t.frees)}` : "Same drive: it takes a moment, and nothing is copied.";
    if (t.there) line += ` · ${t.there} already there`;
  }
  const folders = v ? mvFolders(v.id) : [], typing = MV.typing || !folders.length;
  return `<div class="tw-plan"><div class="mv-l"><div class="mv-to"><b>Move ${plural(t.picked.length, "torrent")}, ${fmtBytes(twSum(t.picked))}, to</b>
      <select id="mvDest" aria-label="Drive to move to"><option value="">Choose a drive</option>${DK.data.volumes.filter(d => d.connected || d.torrents).map(d => { const no = mvDestWhy(d); return `<option value="${d.id}" ${+MV.dest === d.id ? "selected" : ""} ${no ? "disabled" : ""}>${esc(d.name)}${no ? ` (${no})` : d.free_bytes != null ? `, ${fmtBytes(d.free_bytes)} free` : ""}</option>`; }).join("")}</select>
      ${!v ? "" : typing ? `<input type="text" id="mvFolder" aria-label="Folder on ${esc(v.name)}" value="${esc(MV.folder)}" placeholder="/folder" spellcheck="false" autocapitalize="off">` : `<select id="mvFolderSel" aria-label="Folder on ${esc(v.name)}">${folders.map(f => `<option value="${esc(f)}" ${MV.folder === f ? "selected" : ""}>${esc(f)}</option>`).join("")}<option value="">Another folder…</option></select>`}</div>
      <p class="hint">${line}</p></div>
    <div class="mv-acts"><button type="button" data-mv="none">Clear</button><button type="button" class="primary" data-mv="review" ${ok ? "" : "disabled"}>Review</button></div></div>`;
}
function mvAskHTML() {
  const t = mvTally(), to = esc(t.to.name), shares = t.cross.filter(h => h.shared_bytes), seeds = t.cross.some(h => MV.torrents[h.hash]?.doing === "seeding");
  return `<h3 id="mvAskTitle">Move ${plural(t.go.length, "torrent")} to ${to}?</h3>
    <dl class="mv-way"><dt>Into</dt><dd>${to} <span class="dk-name">${esc(t.folder)}</span></dd>${t.cross.length ? `<dt>Copies</dt><dd>${fmtBytes(t.need)}${t.left != null ? `, leaving ${fmtBytes(t.left)} free` : ""}</dd><dt>Frees</dt><dd>${twPerDrive(t.frees)}${MV.trash ? ", once you empty the Trash" : ""}</dd>` : ""}</dl>
    <h6>${plural(t.go.length, "torrent")}</h6><ul>${t.go.map(h => `<li><span class="dk-name">${esc(h.name)}</span><small>${fmtBytes(h.size_bytes)} · ${plural(h.files, "file")} · from ${esc(dkVol(h.volume_id).name)} <span class="dk-name">${esc(mvFolderOf(h))}</span>${h.volume_id === t.to.id ? " · same drive, nothing is copied" : ""}</small></li>`).join("")}</ul>
    ${t.cross.length ? `<h6>One torrent after another</h6><ol><li>bbt copies it${seeds ? " while Transmission keeps seeding the original" : ""}.</li><li>It reads the copy back and compares every byte.</li><li>Transmission is told the new place. A paused torrent stays paused.</li><li>Once Transmission has written that down, the original is ${MV.trash ? "put in the Trash" : "deleted"}.</li></ol>
    ${shares.map(h => `<p class="last"><span class="dk-name">${esc(h.name)}</span> shares ${fmtBytes(h.shared_bytes)} with another torrent on ${esc(dkVol(h.volume_id).name)}. That part takes room on ${to} but frees none, because the other torrent still uses it.</p>`).join("")}
    <label class="good"><input type="checkbox" id="mvTrash" ${MV.trash ? "checked" : ""}><span>Put the originals in the Trash instead of deleting them. The room comes back when you empty it.</span></label>` : ""}
    ${MV.askError ? `<p class="ck-err" role="alert">${CK_ICON}<span>${esc(MV.askError)}</span></p>` : ""}
    <div class="foot"><button type="button" data-mv="close">Not yet</button><button type="button" class="primary" data-mv="go" ${MV.sending ? "disabled" : ""}>${MV.sending ? "Starting…" : `Move ${plural(t.go.length, "torrent")}`}</button></div>`;
}
// Redraw the run, the list and the bar, not the search box, and keep the keyboard's place.
function renderMoves() {
  if (!$("#mvRun")) return;
  const a = document.activeElement, key = a?.dataset?.mvT ? `[data-mv-t="${a.dataset.mvT}"]` : a?.dataset?.mv ? `[data-mv="${a.dataset.mv}"]` : a?.id?.startsWith("mv") ? "#" + a.id : null, at = a?.id === "mvFolder" ? a.selectionStart : null;
  $("#mvRun").innerHTML = mvRun() + mvNote(); $("#dkList").innerHTML = dkRows(); $("#mvPlan").innerHTML = mvPlan();
  const all = $("#mvAll"); if (all) all.indeterminate = !all.checked && dkHits().slice(0, DK_SHOW).some(h => MV.sel.has(h.hash) && !mvWhy(h));
  if (key && !a.isConnected) { const el = $("#diskPage").querySelector(key); el?.focus({preventScroll: true}); if (at != null) el?.setSelectionRange(at, at); }
}
async function mvLoad() {
  try { MV.data = await api("GET", "/api/moves"); MV.error = null; if (MV.data.torrents) MV.torrents = MV.data.torrents; }
  catch (e) { MV.error = plainError(e.message); }
}
// While a move is going, ask how far it is once a second; when it ends, look at everything anew.
function mvWatch() {
  clearTimeout(MV.timer);
  if (!mvRunning() || !$("#diskPage").open) return;
  MV.timer = setTimeout(async () => {
    await mvLoad();
    if (mvRunning()) { $("#mvRun").innerHTML = mvRun() + mvNote(); if (!$("#mvPlan").contains(document.activeElement)) $("#mvPlan").innerHTML = mvPlan(); }
    else { MV.stopping = false; await dkReload(); toast(`${mvRunHead(MV.data.run)}.`, false); $("#mvRunHead")?.focus({preventScroll: true}); }
    mvWatch();
  }, 1000);
}
async function mvAct(act) {
  if (act === "none") { MV.sel.clear(); renderMoves(); }
  else if (act === "hide") { MV.hidden = MV.data.run.started_at; renderMoves(); }
  else if (act === "review") { MV.askError = null; $("#mvAsk").innerHTML = mvAskHTML(); $("#mvAsk").showModal(); }
  else if (act === "close") $("#mvAsk").close();
  else if (act === "after" || act === "stop") {
    MV.stopping ||= act === "stop";
    try { await api("POST", "/api/moves/stop", {now: act === "stop"}); await mvLoad(); } catch (e) { MV.stopping = false; toast(plainError(e.message), false); }
    renderMoves();
  } else if (act === "go") {
    const t = mvTally();
    MV.sending = true; MV.askError = null; $("#mvAsk").innerHTML = mvAskHTML();
    try {
      const {run} = await api("POST", "/api/moves", {hashes: t.go.map(h => h.hash), volume_id: t.to.id, folder: t.folder, trash: MV.trash});
      MV.data.run = run; MV.sel.clear(); MV.typing = MV.stopping = false; $("#mvAsk").close(); renderMoves(); mvWatch();
      $("#mvRunHead")?.scrollIntoView({block: "center"});
    } catch (e) { MV.askError = plainError(e.message); }
    MV.sending = false;
    if ($("#mvAsk").open) $("#mvAsk").innerHTML = mvAskHTML();
  }
}
function mvChange(e) {
  const el = e.target, id = el.dataset.mvT;
  if (id) { el.checked ? MV.sel.add(id) : MV.sel.delete(id); MV.last = id; }
  else if (el.id === "mvAll") { for (const h of dkHits().slice(0, DK_SHOW)) if (!mvWhy(h)) el.checked ? MV.sel.add(h.hash) : MV.sel.delete(h.hash); }
  else if (el.id === "mvDest") { MV.dest = el.value; MV.typing = false; MV.folder = el.value ? mvFolders(+el.value)[0] ?? "/" : ""; }
  else if (el.id === "mvFolderSel") {
    if (el.value) MV.folder = el.value;
    else { MV.typing = true; MV.folder = MV.folder.replace(/\/*$/, "/"); renderMoves(); const f = $("#mvFolder"); f.focus(); f.setSelectionRange(f.value.length, f.value.length); return; }
  } else return;
  renderMoves();
}
// Shift and a click take every row between, as in the Finder.
function mvRange(e) {
  const id = e.target.dataset?.mvT; if (!id || !e.shiftKey || !MV.last) return;
  const rows = dkHits().slice(0, DK_SHOW), a = rows.findIndex(h => h.hash === MV.last), b = rows.findIndex(h => h.hash === id);
  if (a < 0) return;
  for (const h of rows.slice(Math.min(a, b), Math.max(a, b) + 1)) if (!mvWhy(h)) e.target.checked ? MV.sel.add(h.hash) : MV.sel.delete(h.hash);
}
function dkFind(d) {
  return `<section class="sp-card"><h4>Your torrents</h4>
    <p>Tick torrents to move them to another drive or folder. They keep seeding from the new place.</p><div id="mvRun"></div>
    <div class="dk-find mv-find"><label class="sr" for="dkQ">Search names and folders</label><input type="search" id="dkQ" placeholder="Search names and folders" value="${esc(DK.q)}">
    <label class="sr" for="dkVolSel">Drive</label><select id="dkVolSel"><option value="">Every drive</option>${d.volumes.filter(v => v.torrents).map(v => `<option value="${v.id}" ${+DK.vol === v.id ? "selected" : ""}>${esc(v.name)}</option>`).join("")}</select>
    <label class="sr" for="dkStateSel">State</label><select id="dkStateSel"><option value="">Any state</option>${Object.entries(DK_FILTERS).map(([k, l]) => `<option value="${k}" ${DK.state === k ? "selected" : ""}>${l}</option>`).join("")}</select>
    <label class="sr" for="dkSortSel">Order</label><select id="dkSortSel">${Object.entries(DK_SORTS).map(([k, l]) => `<option value="${k}" ${DK.sort === k ? "selected" : ""}>${l}</option>`).join("")}</select></div>
    <div id="dkList"></div><div id="mvPlan"></div></section>`;
}
// How to have the disks looked at: a button once the helper is there or can be started.
function dkHowto() {
  const a = TW.data?.agent, busy = TW.looking || twRunning() || mvRunning();
  const reads = `<p class="hint">A scan reads Transmission's own records and looks for each torrent's files. It changes nothing on any disk, and asks the tracker nothing. Scan again when drives or torrents change.</p>`;
  if (a?.on) return `<p>bbt's helper scans them on the Mac that has Transmission.</p><p><button type="button" class="primary" data-tw="look" ${busy ? "disabled" : ""}>${TW.looking ? "Scanning…" : "Scan my disks"}</button></p>${reads}`;
  return `<p>bbt can't see your disks from where it runs. Its helper can, on the Mac that has Transmission.${hpCan(a) ? " It isn't running." : ""}</p>${hpHTML(a, "Start it and scan")}${reads}
  <p class="hint">The helper is also what lets a download use a file you already have ("Use my copy" in the download check), and lets bbt move torrents and free the room of files held twice.${hpCan(a) ? "" : ` To scan just once, without it: <code>cargo run --release -p bbt-server -- scan</code>`}</p>`;
}
function renderDiskPage() {
  const d = DK.data; if (!d) return;
  $("#dkWhen").textContent = d.scanned_at ? `Disks looked at ${fmtAgo(d.scanned_at)}` : "";
  renderDkActs();
  if (!d.held.length) { $("#dkBody").innerHTML = `<section class="sp-card"><h4>Nothing here yet</h4>${dkHowto()}</section>`; return; }
  $("#dkBody").innerHTML = (d.scanned_at ? dkDrives(d) : `<section class="sp-card"><h4>Disks not looked at yet</h4>${dkHowto()}</section>`) + dkFind(d) + `<div id="twBox"></div>`
    + (d.scanned_at ? `<section class="sp-card"><h4>Look again</h4>${dkHowto()}</section>` : "");
  renderTwice(); renderMoves();
}
/* ----- clear scan results: bbt forgets what it found, and touches no disk ----- */
function dkAskHTML(busy, error) {
  return `<h3 id="dkAskTitle">Clear scan results?</h3>
    <p>bbt forgets your drives, where each torrent is, and what is held twice. Tags such as “On Archive” leave the lists, and downloads are no longer checked against what scans found.</p>
    <p>No file on any disk is touched, and Transmission is left alone. Your marks, the kept .torrent files and torrents you downloaded through bbt stay.</p>
    <p class="last">The next scan fills this in again. bbt's helper also scans each time it starts.</p>
    ${error ? `<p class="ck-err" role="alert">${CK_ICON}<span>${esc(error)}</span></p>` : ""}
    <div class="foot"><button type="button" data-dk="close">Not yet</button><button type="button" class="danger" data-dk="forget" ${busy ? "disabled" : ""}>${busy ? "Clearing…" : "Clear scan results"}</button></div>`;
}
$("#dkActs").addEventListener("click", e => { if (e.target.closest("#dkForget")) { $("#dkAsk").innerHTML = dkAskHTML(); $("#dkAsk").showModal(); } });
$("#dkAsk").addEventListener("click", async e => {
  const act = e.target.closest("[data-dk]")?.dataset.dk;
  if (act === "close") $("#dkAsk").close();
  if (act !== "forget") return;
  $("#dkAsk").innerHTML = dkAskHTML(true);
  try { await api("POST", "/api/catalog/forget", {}); }
  catch (err) { $("#dkAsk").innerHTML = dkAskHTML(false, plainError(err.message)); return; }
  MV.sel.clear(); MV.dest = MV.folder = DK.vol = DK.state = "";
  $("#dkAsk").close(); await dkReload(); toast("Scan results cleared.", false);
  loadKeepingPlace();
});
// The drives and torrents, and the files held twice, as they are now.
async function dkReload() {
  try { [DK.data] = await Promise.all([api("GET", "/api/catalog"), twLoad(), mvLoad()]); renderDiskPage(); }
  catch (e) { $("#dkBody").innerHTML = `<p class="err">Couldn't load the disks page. ${esc(e.message)}</p>`; }
}
async function openDiskPage() {
  const dlg = $("#diskPage");
  if (!dlg.open) dlg.showModal();
  await dkReload();
  twWatch(); mvWatch();
  if (TW.data?.agent.starting) hpStart(); // asked for elsewhere: follow it here too
}
$("#dkBtn").onclick = openDiskPage;
$("#diskPage").addEventListener("close", () => { clearTimeout(TW.timer); clearTimeout(MV.timer); if (location.hash === "#disks") history.replaceState(null, "", location.pathname); });
$("#diskPage").addEventListener("change", e => {
  const gi = e.target.dataset.g; if (gi == null) return mvChange(e);
  TW.choice.set(twKey(TW.data.groups[+gi]), e.target.value); renderTwice();
});
$("#diskPage").addEventListener("click", e => { const act = e.target.closest("[data-tw]")?.dataset.tw; if (act) return twAct(act); const mv = e.target.closest("[data-mv]")?.dataset.mv; if (mv) mvAct(mv); else mvRange(e); });
$("#mvAsk").addEventListener("click", e => { const act = e.target.closest("[data-mv]")?.dataset.mv; if (act) mvAct(act); });
$("#mvAsk").addEventListener("change", e => { if (e.target.id === "mvTrash") { MV.trash = e.target.checked; $("#mvAsk").innerHTML = mvAskHTML(); $("#mvTrash").focus(); } });
$("#twAsk").addEventListener("click", e => { const act = e.target.closest("[data-tw]")?.dataset.tw; if (act) twAct(act); });
$("#twAsk").addEventListener("change", e => {
  if (e.target.id !== "twForGood") return;
  TW.trash = !e.target.checked; $("#twAsk").innerHTML = twAskHTML(); $("#twForGood")?.focus(); renderTwice();
});
// Only the list is redrawn, so the search box keeps its place.
$("#diskPage").addEventListener("input", e => {
  if (e.target.id === "dkQ") DK.q = e.target.value;
  else if (e.target.id === "dkVolSel") DK.vol = e.target.value;
  else if (e.target.id === "dkStateSel") DK.state = e.target.value;
  else if (e.target.id === "dkSortSel") DK.sort = e.target.value;
  else if (e.target.id === "mvFolder") MV.folder = e.target.value;
  else return;
  renderMoves();
});
if (location.hash === "#disks") openDiskPage();

/* ===== ranking models ===== */
async function loadModels() {
  try {
    const {models} = await api("GET", "/api/rank/models");
    $("#sortRanked").innerHTML = models.map(m => `<option value="rank:${esc(m.name)}" title="${esc(m.about)}">${esc(m.label)}</option>`).join("");
  } catch { /* the usual sorts still work */ }
}
const rrPct = v => v == null ? "–" : `${Math.round(v * 100)}%`;
const rrNum = v => v == null ? "–" : v.toFixed(2);
function rrSection(sec, top) {
  const rows = [...sec.rows].sort((a, b) => (b.pairwise ?? -1) - (a.pairwise ?? -1));
  const best = Math.max(...rows.filter(r => !r.baseline).map(r => r.pairwise ?? -1));
  const body = !sec.marks ? `<p>Nothing to compare yet.</p>` : `<div class="rr-wrap"><table class="rr">
    <thead><tr><th>Model</th><th title="Share of your marks' weight that landed in the model's top ${Math.round(top * 100)}%. Random is about ${Math.round(top * 100)}%.">Top ${Math.round(top * 100)}%</th><th title="How often a torrent you wanted more was ranked above one you wanted less. Random is 0.50.">Pairwise</th><th title="Share of torrents the model could score.">Scored</th></tr></thead>
    <tbody>${rows.map(r => `<tr class="${r.baseline ? "base" : ""}"><td>${esc(r.label)}${r.baseline ? " (baseline)" : ""}<small>${esc(r.about)}</small></td>
      <td>${rrPct(r.top)}</td>
      <td class="${!r.baseline && r.pairwise === best && best > 0.5 ? "best" : ""}">${r.pairwise == null ? "–" : `<i class="bar" style="width:${Math.round(Math.max(0, r.pairwise - 0.5) * 120)}px"></i>${rrNum(r.pairwise)}`}</td>
      <td>${rrPct(r.coverage)}</td></tr>`).join("")}</tbody></table></div>`;
  return `<section class="rr-sec"><h4><span>${esc(sec.title)}</span><span>${plural(sec.marks, "mark")}, ${sec.key === "live" ? plural(sec.groups, "mark event") : plural(sec.groups, "upload day")}</span></h4><p>${esc(sec.note)}</p>${body}</section>`;
}
async function showRankReport() {
  const body = $("#rankBody"), days = $("#rankDays").value;
  body.innerHTML = `<p class="hint">Loading…</p>`;
  if (!$("#rankReport").open) $("#rankReport").showModal();
  try {
    const r = await api("GET", `/api/rank/report${days ? `?days=${days}` : ""}`);
    body.innerHTML = r.sections.map(s => rrSection(s, r.top_share)).join("")
      + `<p class="hint">Marks count Viewed 0, View later 1, Download later 2, Downloaded 3. Torrents marked Viewed more than 20 at a time are left out. A model is only better than the baselines when it beats them in Live and in the honest backtest.</p>`;
  } catch (e) { body.innerHTML = `<p class="err">Couldn't load the report. ${esc(e.message)}</p>`; }
}
$("#rankBtn").onclick = () => { $("#settings").close(); showRankReport(); };
$("#rankDays").onchange = showRankReport;
$("#undoBtn").onclick = undo;
$("#sOpen").onchange = e => localStorage.setItem("bbt_sync_on_open", e.target.checked ? "1" : "0");
$("#sSticky").onchange = e => { S.sticky = e.target.checked; localStorage.setItem("bbt_sticky", S.sticky ? "1" : "0"); load(); };
$("#sKeys").onchange = e => { S.keys = e.target.checked; localStorage.setItem("bbt_keys", S.keys ? "1" : "0"); };
$("#sBlur").onchange = e => localStorage.setItem("bbt_blur", e.target.checked ? "1" : "0");
$("#sBuffer").onchange = e => localStorage.setItem("bbt_sw_buffer", e.target.value);
$("#sHide").onchange = e => localStorage.setItem("bbt_hide_titles", e.target.checked ? "1" : "0");
$("#sAway").onchange = e => { localStorage.setItem("bbt_away_min", e.target.value); lastActive = Date.now(); armAway(); };
document.addEventListener("keydown", e => {
  if (capturing) return; // the key editor takes this one
  const k = e.key;
  if (viewerOpen()) {
    if (k === "ArrowRight" || hit("lbNext", e)) { e.preventDefault(); stepViewer(1); }
    else if (k === "ArrowLeft" || hit("lbPrev", e)) { e.preventDefault(); stepViewer(-1); }
    // Up and down (j/k or the arrows): scroll a full-size image, otherwise go to the next or previous one.
    else if (k === "ArrowDown" || k === "ArrowUp" || hit("next", e) || hit("prev", e)) {
      e.preventDefault();
      const d = k === "ArrowDown" || hit("next", e) ? 1 : -1, st = $("#lbStage");
      if (V.full && st.scrollHeight > st.clientHeight) st.scrollBy({top: d * st.clientHeight * 0.4, behavior: "smooth"});
      else stepViewer(d);
    }
    else if (hit("lbFull", e)) { e.preventDefault(); setFull(!V.full); }
    else if (hit("lbReveal", e)) { e.preventDefault(); revealShots(true); }
    else if (k === "Escape") closeViewer();
    // Opened from the details panel: the mark keys work as the panel's state buttons do,
    // and close the viewer since the decision is made.
    else if (S.drawer && !SW.open && !IR.open && S.keys && !e.metaKey && !e.ctrlKey && !e.altKey) {
      const m = Object.keys(MARKS).find(m => hit(m, e));
      if (m || hit("unmark", e)) { e.preventDefault(); closeViewer(); setMark([S.drawer], m ?? null); }
    }
    return;
  }
  if (SW.open) { if (!document.querySelector("dialog[open]")) swipeKey(e); return; }
  if (IR.open) { if (!document.querySelector("dialog[open]")) irKey(e); return; }
  if (e.target.matches?.("input[type=search],input[type=text],input[type=number],input[type=date],select")) { if (k === "Escape") e.target.blur(); return; }
  if (document.querySelector("dialog[open]") || e.metaKey || e.ctrlKey || e.altKey) return;
  if (k !== "Escape" && e.target.closest?.("#ckBox")) return; // the check's own controls use the arrows, Space and Enter
  const step = S.grid ? gridCols() : 1;
  // WCAG 2.1.4: single-character shortcuts can be turned off in Settings.
  if (!S.keys && !["Escape", "Enter", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(k)) return;
  if (rateArmed && /^[0-5]$/.test(k)) {
    armRate(false); e.preventDefault();
    return setRating(targets(), k === "0" ? null : +k);
  }
  if (rateArmed) armRate(false);
  if (hit("rate", e)) { if (targets().length) armRate(true); }
  else if (k === "ArrowDown" || hit("next", e)) { e.preventDefault(); move(k === "ArrowDown" ? step : 1); }
  else if (k === "ArrowUp" || hit("prev", e)) { e.preventDefault(); move(k === "ArrowUp" ? -step : -1); }
  else if (S.grid && k === "ArrowRight") move(1);
  else if (S.grid && k === "ArrowLeft") move(-1);
  else if (hit("bulk", e)) bulkViewed(groupOf(S.focus));
  else if (Object.keys(MARKS).some(m => hit(m, e))) setMark(targets(), Object.keys(MARKS).find(m => hit(m, e)), {advance:true});
  else if (hit("unmark", e)) setMark(targets(), null);
  else if (hit("select", e) && S.focus) selFlip(S.focus);
  else if ((k === "Enter" || hit("open", e)) && S.focus) openDrawer(S.focus, {focus: true});
  else if (k === "Escape") { disarmBulk(); setRail(false); closeDrawer(); if (S.sel.size) { selClear(); renderTarget(); } }
  else if (hit("site", e) && S.focus) { const it = S.items.find(i => i.id === S.focus); if (it && siteUrl(it)) window.open(siteUrl(it), "_blank", "noreferrer"); }
  else if (hit("undo", e)) undo();
  else if (hit("blur", e)) setBlur(!document.body.classList.contains("blur"));
  else if (hit("titles", e)) setHideTitles(!document.body.classList.contains("hide-titles"));
  else if (hit("search", e)) { e.preventDefault(); $("#q").focus(); }
  else if (hit("help", e)) $("#help").showModal();
  else if (hit("swipe", e)) openSwipe();
  else if (hit("review", e)) openReview();
  else if (hit("rail", e)) toggleRail();
  else if (hit("tools", e) && !matchMedia("(max-width:760px)").matches) setToolsMin(!toolsMin());
  else if (hit("now", e)) setNow($("#now").hidden);
});

/* ===== key editor (in the Keyboard dialog) ===== */
let capturing = null; // the button waiting for a key
const ACTION_NAMES = {
  next:"Next torrent", prev:"Previous torrent", open:"Open details", site:"Open on the tracker", search:"Search",
  viewed:"Viewed", view_later:"View later", download_later:"Download later", downloaded:"Downloaded",
  unmark:"Back to New", bulk:"Mark the day viewed", undo:"Undo", rate:"Rate", select:"Select",
  blur:"Blur posters", titles:"Blur titles", help:"Keyboard help", swipe:"Swipe mode", review:"Image review", rail:"Hide or show the sidebar", tools:"Minimize or show the toolbar", now:"Show what bbt is doing now",
  lbPrev:"Previous screenshot", lbNext:"Next screenshot", lbReveal:"Show a blurred screenshot", lbFull:"Full size or fit",
};
function saveKeys() {
  const changed = Object.fromEntries(Object.entries(KEYS).filter(([a, k]) => k !== KEY_DEFAULTS[a]));
  if (Object.keys(changed).length) localStorage.setItem("bbt_keymap", JSON.stringify(changed));
  else localStorage.removeItem("bbt_keymap");
}
function renderKeys() {
  for (const b of document.querySelectorAll("#help [data-k]")) {
    const a = b.dataset.k, changed = KEYS[a] !== KEY_DEFAULTS[a];
    b.textContent = keyOf(a);
    b.classList.toggle("changed", changed);
    b.setAttribute("aria-label", `${ACTION_NAMES[a]}: ${keyOf(a)}${changed ? ` (default ${keyName(KEY_DEFAULTS[a])})` : ""}. Press to change.`);
    b.title = changed ? `Default: ${keyName(KEY_DEFAULTS[a])}` : "Click to change";
  }
  $("#kbViewerJK").textContent = `${keyOf("next")} ${keyOf("prev")}`;
  $("#kbReset").disabled = Object.entries(KEYS).every(([a, k]) => k === KEY_DEFAULTS[a]);
  $("#q").placeholder = touch() ? "Search titles or uploaders" : `Search titles or uploaders (${keyOf("search")})`;
  $("#nowBtn").title = touch() ? "What bbt is doing now" : `What bbt is doing now (${keyOf("now")})`;
  $("#helpBtn").title = touch() ? "How to use bbt by touch" : `Keyboard shortcuts (${keyOf("help")})`;
  $("#helpBtn").textContent = touch() ? "Help" : "?";
  $("#lbReveal").textContent = touch() ? "Show image" : `Show image (${keyOf("lbReveal")})`;
  $("#vSwipe").title = `Swipe through new torrents (${keyOf("swipe")})`;
  $("#vReview").title = `Review images one at a time (${keyOf("review")})`;
  irRenderKeys();
  renderRailHide(); renderToolsBtn();
  swHint();
  renderBins();
  if (S.drawer) renderDrawer();
}
const kbMsg = msg => { $("#kbMsg").textContent = msg; };
function stopCapture(msg) {
  if (!capturing) return;
  capturing.classList.remove("capturing"); capturing = null;
  renderKeys();
  if (msg !== undefined) kbMsg(msg);
}
function startCapture(b) {
  stopCapture();
  capturing = b; b.classList.add("capturing"); b.textContent = "Press a key";
  kbMsg(`Press the new key for ${ACTION_NAMES[b.dataset.k]}. Esc cancels.`);
}
function bindKey(a, k) {
  // A key does one thing per place: if another action had it, that action takes this one's old key.
  const other = Object.keys(KEYS).find(o => o !== a && KEYS[o] === k && inViewer(o) === inViewer(a));
  const was = KEYS[a];
  KEYS[a] = k;
  if (other) KEYS[other] = was;
  saveKeys();
  return other ? `${ACTION_NAMES[a]} is now ${keyName(k)}. ${ACTION_NAMES[other]} moved to ${keyName(was)}.` : `${ACTION_NAMES[a]} is now ${keyName(k)}.`;
}
// Capture phase, so the dialog's own Esc and the button's Space/Enter don't fire first.
document.addEventListener("keydown", e => {
  if (!capturing) return;
  if (["Shift", "Alt", "Meta", "Control", "CapsLock"].includes(e.key)) return; // wait for the real key
  e.preventDefault(); e.stopPropagation();
  const b = capturing, a = b.dataset.k;
  if (e.key === "Escape") return stopCapture("No change.");
  if (e.metaKey || e.ctrlKey || e.altKey) return kbMsg("Use one key, without ⌘, Ctrl or Option. Esc cancels.");
  if (e.key.length !== 1) return kbMsg(`${e.key} is fixed. Pick a letter, digit or symbol. Esc cancels.`);
  const msg = bindKey(a, e.key);
  stopCapture(msg);
  b.focus();
}, true);
$("#help").addEventListener("click", e => {
  const b = e.target.closest("[data-k]");
  if (b) return capturing === b ? stopCapture("No change.") : startCapture(b);
  if (e.target.closest("#kbReset")) {
    stopCapture();
    KEYS = {...KEY_DEFAULTS}; saveKeys(); renderKeys();
    kbMsg("All keys are back to their defaults.");
  }
});
$("#help").addEventListener("close", () => { stopCapture(); kbMsg("Click a key to change it."); });

/* ===== boot ===== */
(async function boot() {
  renderKeys();
  setBlur(localStorage.getItem("bbt_blur") !== "0");
  $("#sOpen").checked = localStorage.getItem("bbt_sync_on_open") === "1";
  $("#sSticky").checked = S.sticky;
  $("#sKeys").checked = S.keys;
  $("#sBuffer").value = swBuffer();
  $("#sBlur").checked = localStorage.getItem("bbt_blur") !== "0";
  setHideTitles(localStorage.getItem("bbt_hide_titles") === "1");
  $("#sHide").checked = localStorage.getItem("bbt_hide_titles") === "1";
  $("#sAway").value = $(`#sAway option[value="${awayMin()}"]`) ? String(awayMin()) : "0";
  armAway();
  if (localStorage.getItem(NOW_OPEN) === "1") setNow(true);
  $("#from").max = dayKey(nowSec());
  // Asked together: none waits for another's answer.
  const prefs = api("GET", "/api/prefs").catch(() => null); // without them, the local copy
  let lv = sessionStorage.getItem("bbt_last_visit");
  const visit = lv === null ? api("POST", "/api/visit").then(r => r.previous == null ? "" : String(r.previous), () => "") : null;
  await loadModels();
  const sort = localStorage.getItem("bbt_sort"), range = localStorage.getItem("bbt_range");
  if (sort && $(`#sort option[value="${sort}"]`)) S.sort = $("#sort").value = sort;
  if (range && $(`#range option[value="${range}"]`)) S.range = $("#range").value = range;
  S.from = $("#from").value = localStorage.getItem("bbt_from") || dayKey(nowSec() - 2 * DAY);
  $("#customWrap").hidden = S.range !== "custom";
  setGrid(localStorage.getItem("bbt_grid") === "1");
  // "Since last visit" = the visit before this browser session, so reloads don't reset it.
  if (visit) sessionStorage.setItem("bbt_last_visit", lv = await visit);
  S.lastVisit = lv ? Number(lv) : null;
  let summary;
  try { summary = await api("GET", `/api/summary?from=${cutoff()}`); setCats(summary.categories); } catch { setCats([]); }
  S.cats = loadCats();
  // The database copy wins: it survives browser storage being cleared. Only once the
  // category names are known, or every saved id would be dropped as unknown.
  const saved = catsOn() ? await prefs : null;
  if (Array.isArray(saved?.categories)) {
    S.cats = new Set(saved.categories.filter(c => c in CATS));
    localStorage.setItem("bbt_cats", JSON.stringify([...S.cats]));
  } else if (saved && localStorage.getItem("bbt_cats")) {
    saveCats(); // first run with server prefs: keep what this browser had
  }
  await load(summary);
  checkSyncWait();
  maybeSyncOnOpen();
})();
