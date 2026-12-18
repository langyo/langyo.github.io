/* Live refresh for the home activity panel (schema v4).
   The production container rewrites /data/github.json hourly (service/); this
   module hydrates the server-rendered panel in place. The Pages mirror has no
   such file, the fetch fails, and the baked values stay. Same-origin only,
   all text lands via textContent - never innerHTML. */
const KEY = "hk-gh-live", AGE = 36e5, NS = "http://www.w3.org/2000/svg";
const Q = (s, r) => (r || document).querySelector(s);
const el = (t, c, x) => { const n = document.createElement(t); if (c) n.className = c; if (x != null) n.textContent = x; return n; };
const fmt = (v) => String(v == null ? "" : v);
const cache = () => { try { const c = JSON.parse(sessionStorage.getItem(KEY)); if (c && Date.now() - c.at < AGE && c.j) return c.j; } catch (e) {} return null; };
async function snapshot() {
  const hit = cache();
  if (hit) return hit;
  const res = await fetch("/data/github.json?t=" + Date.now(), { cache: "no-store" });
  if (!res.ok) throw 0;
  const j = await res.json();
  if (!j || !(j.days || []).length) throw 0;
  try { sessionStorage.setItem(KEY, JSON.stringify({ at: Date.now(), j })); } catch (e) {}
  return j;
}
function readouts(j) {
  const cells = document.querySelectorAll(".hk-gh__readout");
  if (cells.length < 4) return;
  const r = j.repos || {}, t = j.totals || {}, p = j.profile || {};
  const vals = [fmt(r.total), fmt(t.stars), fmt(p.followers), fmt(t.contributions_year)];
  cells.forEach((li, i) => { const v = Q(".hk-gh__readout-v", li); if (v && vals[i]) v.textContent = vals[i]; });
  if (r.public != null) {
    let sub = Q(".hk-gh__readout-sub", cells[0]);
    if (!sub) { sub = el("span", "hk-gh__readout-sub"); cells[0].appendChild(sub); }
    sub.textContent = fmt(r.public) + " PUB · " + fmt(r.private) + " PRI";
  }
}
function dial(j) {
  const svg = Q(".hk-gh__dial-svg"), days = j.days || [];
  if (!svg || !days.length) return;
  let max = 0, peak = -1;
  days.forEach((d, i) => { const c = +d.c || 0; if (c > max) { max = c; peak = i; } });
  if (max < 1) max = 1;
  svg.textContent = "";
  days.forEach((d, i) => {
    const c = +d.c || 0, k = c / max;
    const l = document.createElementNS(NS, "line");
    l.setAttribute("class", "hk-gh__dial-day" + (i === peak ? " hk-gh__dial-day--peak" : ""));
    l.setAttribute("x1", 110);
    l.setAttribute("y1", 36);
    l.setAttribute("x2", 110);
    l.setAttribute("y2", 36 - Math.round(k * 26 + 2));
    l.setAttribute("transform", "rotate(" + Math.round((i * 360) / 366 * 100) / 100 + " 110 110)");
    l.setAttribute("opacity", Math.round((0.35 + k * 0.65) * 100) / 100);
    l.setAttribute("title", String(d.d || "").slice(5) + " · " + c);
    svg.appendChild(l);
  });
}
function dialMeta(j) {
  const s = j.streak || {}, b = j.best_day || {}, cur = +s.current || 0, best = +s.longest || 0, peak = +b.c || 0;
  const num = Q(".hk-gh__dial-num");
  if (num && j.totals) num.textContent = fmt(j.totals.contributions_year);
  const meta = Q(".hk-gh__dial .hk-gh__meta");
  if (meta) meta.textContent = "STREAK " + (cur ? cur + "D" : "—") + " · BEST " + (best ? best + "D" : "—") + " · PEAK " + (peak || "—");
}
function langs(j) {
  const ul = Q(".hk-gh__langs"), list = (j.langs || []).slice(0, 6);
  if (!ul || !list.length) return;
  let max = 1;
  list.forEach((l) => { const n = +l.n || 0; if (n > max) max = n; });
  ul.textContent = "";
  list.forEach((lang) => {
    const n = +lang.n || 0, li = el("li", "hk-gh__lang");
    li.style.setProperty("--v", Math.min(100, Math.round((n / max) * 100)) + "%");
    const dots = el("span", "hk-gh__lang-dots");
    const lit = Math.max(0, Math.min(10, Math.round((n / max) * 10)));
    for (let i = 0; i < 10; i++) dots.appendChild(el("i", "hk-gh__lang-dot" + (i < lit ? " hk-gh__lang-dot--on" : "")));
    li.append(el("span", "hk-gh__lang-name", lang.l || ""), dots, el("span", "hk-gh__lang-n", String(n)));
    ul.appendChild(li);
  });
}
function repos(j) {
  const ul = Q(".hk-gh__repos"), list = (j.top_repos || []).slice(0, 6);
  if (!ul || !list.length) return;
  ul.textContent = "";
  list.forEach((r) => {
    const a = el("a", "hk-gh__link");
    a.href = r.url || "https://github.com/" + (j.login || "langyo");
    a.target = "_blank";
    a.rel = "noopener noreferrer";
    a.append(
      el("span", "hk-gh__repo-name", r.name || ""),
      el("span", "hk-gh__repo-tag " + (r.private ? "hk-gh__repo-tag--pri" : "hk-gh__repo-tag--pub"), r.private ? "PRI" : "PUB"),
      el("span", "hk-gh__repo-stars", "★ " + (+r.stars || 0)),
    );
    ul.appendChild(el("li", "hk-gh__repo")).appendChild(a);
  });
}
function synced(j) {
  const metas = document.querySelectorAll(".hk-gh__side .hk-gh__meta");
  if (metas.length) metas[metas.length - 1].textContent = "SYNCED " + fmt(j.fetched_at).slice(0, 10).replace(/-/g, ".") + " · SCOPE " + fmt(j.scope).toUpperCase();
  const gh = Q(".hk-gh");
  if (gh && j.scope) gh.dataset.scope = fmt(j.scope).toUpperCase();
}
(async () => {
  try {
    if (!Q(".hk-gh")) return;
    const j = await snapshot();
    readouts(j);
    dial(j);
    dialMeta(j);
    langs(j);
    repos(j);
    synced(j);
  } catch (e) {}
})();
