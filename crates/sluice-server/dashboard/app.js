"use strict";
// All content is inserted as text nodes; nothing from the server is parsed as HTML.
const $ = (id) => document.getElementById(id);
const el = (tag, attrs = {}, ...kids) => {
  const n = attrs.svg ? document.createElementNS("http://www.w3.org/2000/svg", tag) : document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "svg" || v == null || v === false) continue;
    if (k.startsWith("on")) n.addEventListener(k.slice(2), v);
    else n.setAttribute(k, v === true ? "" : v);
  }
  for (const c of kids.flat(Infinity)) if (c != null && c !== false) n.append(c.nodeType ? c : String(c));
  return n;
};
const svg = (tag, attrs, ...kids) => el(tag, { svg: 1, ...attrs }, ...kids);

let key = sessionStorage.getItem("sluice-key") || "";
let me = null, timer = 0, generation = 0;

async function api(path, method = "GET", body) {
  const r = await fetch("/admin/v1" + path, {
    method,
    headers: { ...(key && { authorization: "Bearer " + key }), ...(method !== "GET" && { "content-type": "application/json" }) },
    body: method === "GET" ? undefined : JSON.stringify(body || {}),
  });
  const v = await r.json().catch(() => ({}));
  if (!r.ok) throw Object.assign(new Error(v.error?.message || r.statusText), { status: r.status });
  return v;
}

// ---- formatting ----
const num = (v) => (v == null ? "–" : Number(v).toLocaleString());
const nano = (v, cur) => (v / 1e9).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 6 }) + (cur ? " " + cur : "");
const money = (v) => (v == null ? "–" : Number(v).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 6 }));
const when = (ms) => (ms ? new Date(ms).toLocaleString() : "–");
const mb = (b) => (b == null ? "–" : (b / 1048576).toFixed(1) + " MB");
const ms = (v) => (v == null ? "–" : v >= 1000 ? (v / 1000).toFixed(2) + " s" : Math.round(v) + " ms");
const pct = (v) => (v == null ? "–" : (v * 100).toFixed(1) + "%");
const badge = (kind, text) => el("span", { class: "badge " + kind }, { good: "✓ ", warn: "⚠ ", bad: "✕ " }[kind] || "", text);
const state = (s) => badge({ ok: "good", closed: "good", settled: "good", approved: "good", half_open: "warn", uncertain: "warn", pending: "warn", held: "warn", cancelled: "warn", open: "bad", disabled: "bad", error: "bad", interrupted: "bad", rejected: "bad" }[s] || "", s ?? "–");
const yes = (b, t = "yes", f = "no") => badge(b ? "good" : "bad", b ? t : f);

// ---- building blocks ----
const card = (title, ...kids) => el("section", { class: "card" }, title && el("h2", {}, title), ...kids);
const tile = (label, value, sub) => el("div", { class: "card" }, el("div", { class: "muted" }, label), el("div", { class: "tile-v" }, value), sub && el("div", { class: "muted" }, sub));
const tiles = (...t) => el("div", { class: "tiles" }, ...t);
const json = (v) => el("pre", {}, JSON.stringify(v, null, 2));
/** cols: [heading, row => value, "num" | "wrap" | undefined] */
function table(rows, cols, empty = "Nothing yet.") {
  if (!rows?.length) return el("p", { class: "muted" }, empty);
  return el("div", { class: "scroll" }, el("table", {},
    el("thead", {}, el("tr", {}, cols.map((c) => el("th", { class: c[2], scope: "col" }, c[0])))),
    el("tbody", {}, rows.map((r) => el("tr", {}, cols.map((c) => el("td", { class: c[2] }, c[1](r) ?? "–")))))));
}
function toast(text) {
  $("toast").textContent = text;
  $("toast").classList.add("on");
  clearTimeout(toast.t);
  toast.t = setTimeout(() => $("toast").classList.remove("on"), 5000);
}
/** Button that runs an action, reports the result, and refreshes the page. */
const act = (label, fn, { confirm: q, danger, refresh = true } = {}) =>
  el("button", { type: "button", class: danger && "danger", onclick: async (e) => {
    if (q && !confirm(q)) return;
    e.target.disabled = true;
    try { const r = await fn(); if (r !== false) toast(label + ": done"); if (refresh) show(); }
    catch (x) { toast(label + " failed: " + x.message); }
    finally { e.target.disabled = false; }
  } }, label);
const field = (label, name, attrs = {}) => el("label", {}, label, el("input", { name, ...attrs }));
const choose = (label, name, opts) => el("label", {}, label, el("select", { name }, opts.map((o) => el("option", { value: o }, o))));
/** Form whose submit handler receives an object of non-empty values. */
const form = (label, fields, fn) => el("form", { class: "row", onsubmit: async (e) => {
  e.preventDefault();
  try { await fn(Object.fromEntries([...new FormData(e.target)].filter(([, v]) => v !== "")), e.target); }
  catch (x) { toast(label + " failed: " + x.message); }
} }, ...fields, el("button", {}, label));
const go = (label, hash) => el("a", { href: hash }, label);

function tip(e, text) {
  let t = $("tip");
  if (!text) return t?.remove();
  if (!t) document.body.append((t = el("div", { id: "tip" })));
  t.textContent = text;
  const b = e.target.getBoundingClientRect();
  t.style.left = Math.min(innerWidth - t.offsetWidth - 8, Math.max(8, b.x + b.width / 2 - t.offsetWidth / 2)) + "px";
  t.style.top = Math.max(8, b.y - t.offsetHeight - 6) + "px";
}
const hover = (text) => ({ tabindex: 0, role: "img", "aria-label": text, onmouseenter: (e) => tip(e, text), onfocus: (e) => tip(e, text), onmouseleave: (e) => tip(e), onblur: (e) => tip(e) });

/** Columns over days. rows: [{label, value}] */
function columns(rows, fmt) {
  const W = 600, H = 190, L = 56, B = 22, T = 14, max = Math.max(...rows.map((r) => r.value), 0);
  if (!max) return el("p", { class: "muted" }, "No spending in this period.");
  const mag = 10 ** Math.floor(Math.log10(max)), top = Math.ceil(max / mag) * mag;
  const y = (v) => T + (H - T - B) * (1 - v / top), step = (W - L) / rows.length, w = Math.min(24, step - 2);
  return svg("svg", { viewBox: `0 0 ${W} ${H}` },
    [0, top / 2, top].map((v) => [svg("line", { class: "grid", x1: L, x2: W, y1: y(v), y2: y(v) }), svg("text", { x: L - 6, y: y(v) + 4, "text-anchor": "end" }, fmt(v))]),
    rows.map((r, i) => {
      const x = L + step * i + (step - w) / 2, h = y(0) - y(r.value), c = Math.min(4, h);
      return [svg("rect", { class: "hit", x: L + step * i, y: T, width: step, height: H - T - B, ...hover(`${r.label}: ${fmt(r.value)}`) }),
        h > 0 && svg("path", { class: "bar", "pointer-events": "none", d: `M${x},${y(0)}v${-(h - c)}q0,${-c} ${c},${-c}h${w - 2 * c}q${c},0 ${c},${c}v${h - c}z` }),
        (i === rows.length - 1 || i % Math.ceil(rows.length / 7) === 0) && svg("text", { x: x + w / 2, y: H - 6, "text-anchor": "middle" }, r.label.slice(5))];
    }));
}
/** Horizontal bars with the value at the tip. */
function bars(rows, fmt) {
  const max = Math.max(...rows.map((r) => r.value), 0);
  if (!max) return el("p", { class: "muted" }, "No data in this period.");
  const W = 600, h = 28, L = 210;
  return svg("svg", { viewBox: `0 0 ${W} ${rows.length * h}` }, rows.map((r, i) => {
    const w = Math.max(2, (W - L - 90) * r.value / max), c = Math.min(4, w), y = i * h + 6;
    return [svg("text", { class: "val", x: L - 8, y: y + 12, "text-anchor": "end" }, r.label.length > 32 ? r.label.slice(0, 31) + "…" : r.label),
      svg("rect", { class: "hit", x: 0, y: i * h, width: W, height: h, ...hover(`${r.label}: ${fmt(r.value)}`) }),
      svg("path", { class: "bar", "pointer-events": "none", d: `M${L},${y}h${w - c}q${c},0 ${c},${c}v${16 - 2 * c}q0,${c} ${-c},${c}h${-(w - c)}z` }),
      svg("text", { class: "val", x: L + w + 6, y: y + 12 }, fmt(r.value))];
  }));
}
function meter(used, held, limit, plain) {
  const f = limit ? (used + held) / limit : 0;
  const part = (v, c) => { const i = el("i", { class: c }); i.style.width = Math.min(100, limit ? (100 * v) / limit : 0) + "%"; return i; };
  return el("div", { class: "meter" + (plain ? "" : f >= 1 ? " full" : f >= 0.8 ? " hot" : ""), role: "meter", "aria-valuenow": Math.round(f * 100), "aria-valuemin": 0, "aria-valuemax": 100, "aria-label": `${Math.round(f * 100)}% used` }, part(used), part(held, "held"));
}
const usageCols = (name) => [[name, (r) => r.group], ["Attempts", (r) => num(r.attempts), "num"], ["Input tokens", (r) => num(r.input_tokens), "num"], ["Output tokens", (r) => num(r.output_tokens), "num"], ["Reasoning", (r) => num(r.reasoning_tokens), "num"], ["Settled", (r) => money(r.settled), "num"], ["Unresolved", (r) => money(r.unresolved), "num"]];
const asBars = (rows) => (rows || []).slice(0, 8).map((r) => ({ label: r.group, value: Number(r.settled) }));
const budgetRows = (rows, cur) => table(rows, [
  ["Limit", (b) => b.id], ["Applies to", (b) => b.entity_key], ["Window", (b) => b.window], ["Metric", (b) => b.metric],
  ["Used", (b) => (b.metric === "cost" ? nano(b.used) : num(b.used)), "num"], ["Reserved", (b) => (b.metric === "cost" ? nano(b.held) : num(b.held)), "num"],
  ["Maximum", (b) => (b.metric === "cost" ? nano(b.value, cur) : num(b.value)), "num"], ["", (b) => meter(b.used, b.held, b.value)], ["Kind", (b) => (b.hard ? "hard" : "warning only")], ["Resets", (b) => when(b.resets_at_ms)],
], "No limits have been used yet.");
const requestCols = [["Time", (r) => when(r.at)], ["Request", (r) => go(r.id, "#traces/" + r.id)], ["Tenant", (r) => r.tenant], ["Model", (r) => r.model], ["Status", (r) => state(r.status)], ["Error", (r) => r.error_code], ["Cost", (r) => money(r.cost), "num"], ["In / out", (r) => num(r.input_tokens) + " / " + num(r.output_tokens), "num"], ["First token", (r) => ms(r.ttft_ms), "num"], ["Duration", (r) => ms(r.duration_ms), "num"]];
let lastCpu = null;

// ---- pages: [id, title, render, auto-refresh seconds] ----
const pages = [
  ["overview", "Overview", async () => {
    const o = await api("/overview"), t = o.traffic || {}, p = o.process, c = o.cache;
    let cpu = "–";
    if (p) {
      if (lastCpu && o.now > lastCpu.at) cpu = ((100000 * (p.cpu_seconds - lastCpu.s)) / (o.now - lastCpu.at)).toFixed(1) + "%";
      lastCpu = { at: o.now, s: p.cpu_seconds };
    }
    const seen = c ? c.hits + c.semantic_hits + c.misses : 0;
    return [
      tiles(tile("Requests per second", t.requests_per_second?.toFixed(2) ?? "–", "last minute"), tile("Active requests", num(o.active_requests)), tile("Active streams", num(o.active_streams)),
        tile("Spent today", money(o.today?.settled ?? 0), o.currency), tile("Unresolved today", money(o.today?.unresolved ?? 0), "reserved or uncertain"), tile("Spent this month", money(o.month?.settled ?? 0), o.currency),
        tile("Tokens today", num((o.today?.input_tokens || 0) + (o.today?.output_tokens || 0))), tile("Cache hit ratio", seen ? pct((c.hits + c.semantic_hits) / seen) : "–", c && "saved " + money(c.saved)),
        tile("First token", ms(t.mean_ttft_ms), "mean"), tile("Latency p50 / p95 / p99", [t.p50_ms, t.p95_ms, t.p99_ms].map((v) => (v == null ? "–" : num(v))).join(" / "), "ms, last 5 minutes"), tile("Error rate", pct(t.error_rate), "last 5 minutes"),
        p && tile("Memory", mb(p.rss_bytes)), p && tile("CPU", cpu, "of one core")),
      el("div", { class: "two" },
        card(`Settled cost by day (${o.currency}, last 14 days, UTC)`, columns([...o.by_day].sort((a, b) => (a.group < b.group ? -1 : 1)).map((r) => ({ label: r.group, value: Number(r.settled) })), money)),
        card(`Settled cost by model today (${o.currency})`, bars(asBars(o.by_model), money))),
      card("Model use today", table(o.by_model, usageCols("Model"))),
      o.budgets && card("Global budgets", budgetRows(o.budgets, o.currency)),
      o.providers && card("Provider health", table(o.providers, [["Provider", (r) => r.name], ["Circuit", (r) => state(r.circuit?.state || "closed")], ["Last check", (r) => (r.last_check ? yes(r.last_check.ok, "reachable", r.last_check.error || "failed") : "not checked")], ["Models", (r) => num(r.models), "num"]])),
    ];
  }, 5],
  ["live", "Live Requests", async () => {
    const [l, r] = [await api("/requests/live"), await api("/requests?limit=50")];
    return [card("In progress", table(l.data, [["Request", (x) => x.id], ["Tenant", (x) => x.tenant], ["Asked for", (x) => x.requested], ["Model", (x) => x.model], ["Phase", (x) => x.phase], ["Stream", (x) => (x.stream ? "yes" : "no")], ["Running", (x) => ms(l.now - x.started_at), "num"]], "No requests are running.")), card("Recent", table(r.data, requestCols))];
  }, 2],
  ["providers", "Providers", async () => [card(null, table((await api("/providers")).data, [
    ["Provider", (p) => p.name], ["Type", (p) => p.type], ["Address", (p) => p.base_url], ["Configured", (p) => yes(p.enabled, "enabled", "disabled")], ["Credential", (p) => yes(!p.missing_credential, "present", "missing")],
    ["Circuit", (p) => state(p.circuit?.state || "closed")], ["Last check", (p) => (p.last_check ? yes(p.last_check.ok, `${p.last_check.models} models`, p.last_check.error) : "–"), "wrap"], ["In use", (p) => `${p.max_concurrency - p.available_permits} / ${p.max_concurrency}`, "num"],
    ["", (p) => el("span", { class: "row" }, act("Test", () => api(`/providers/${encodeURIComponent(p.name)}/test`, "POST")), p.circuit?.state === "disabled" ? act("Enable", () => api(`/providers/${encodeURIComponent(p.name)}/enable`, "POST")) : act("Disable", () => api(`/providers/${encodeURIComponent(p.name)}/disable`, "POST"), { danger: true, confirm: `Stop sending requests to ${p.name}?` }))],
  ], "No providers are configured.")), card("Add a provider", el("p", { class: "muted" }, "Appends to the configuration file. Enter the name of an environment variable, never a key."), form("Add", [field("Name", "name", { required: true }), choose("Type", "type", ["openai-compatible", "openai", "openai-responses", "anthropic", "gemini", "ollama", "openrouter", "ninerouter", "llama-cpp", "vllm"]), field("Base URL", "base_url", { required: true, size: 34 }), field("Key variable", "api_key_env", { placeholder: "PROVIDER_API_KEY" })], async (v) => { await api("/providers", "POST", { ...v, discover_models: true }); toast("Provider added"); show(); }))], 10],
  ["models", "Model Registry", async () => [card(null, table((await api("/models")).data, [
    ["Model", (m) => m.id], ["Price in / out per 1M", (m) => (m.free ? "free" : m.pricing ? `${m.pricing.input} / ${m.pricing.output}` : "unknown"), "num"], ["Context", (m) => num(m.context_window), "num"], ["Capabilities", (m) => m.capabilities.join(", "), "wrap"],
    ["Quality", (m) => m.quality.toFixed(2), "num"], ["Success", (m) => pct(m.stats.success), "num"], ["First token", (m) => ms(m.stats.ttft_ms), "num"], ["Tokens/s", (m) => m.stats.tokens_per_second?.toFixed(1), "num"], ["Circuit", (m) => state(m.circuit?.state || "closed")],
    ["", (m) => (m.circuit?.state === "disabled" ? act("Enable", () => api("/models/enable", "POST", { id: m.id })) : act("Disable", () => api("/models/disable", "POST", { id: m.id }), { danger: true }))],
  ], "No models are known. Add [[models]] entries or enable discovery."))], 15],
  ["routing", "Routing Rules", async () => {
    const r = await api("/routing");
    return [card("Aliases", table(Object.entries(r.aliases), [["Alias", (a) => a[0]], ["Strategy", (a) => a[1]?.strategy || r.routing.strategy], ["Models", (a) => a[1]?.models?.join(", ") || "all eligible", "wrap"], ["Constraints", (a) => [a[1]?.free_only && "free only", a[1]?.local_only && "local only", a[1]?.min_quality && "quality ≥ " + a[1].min_quality, a[1]?.require?.length && "needs " + a[1].require.join(", ")].filter(Boolean).join("; ") || "none", "wrap"]])),
      card("Canaries", table(r.routing.canaries, [["Name", (c) => c.name], ["Alias", (c) => c.alias], ["Model", (c) => c.model], ["Share", (c) => c.percent + "%", "num"], ["Results", (c) => JSON.stringify(r.canary_stats[c.name] || {}), "wrap"], ["", (c) => act("Reset", () => api(`/routing/canaries/${encodeURIComponent(c.name)}/reset`, "POST"))]], "No canaries are configured.")),
      card("Settings", el("p", { class: "muted" }, "Change these on the ", go("Configuration", "#config"), " page."), json(r.routing))];
  }],
  ["simulator", "Routing Simulator", async () => {
    const out = el("div");
    return [card(null, el("p", { class: "muted" }, "Explains which model would serve a prompt. No provider is called and nothing is spent."), form("Explain", [el("label", { class: "full" }, "Prompt", el("textarea", { name: "prompt", required: true })), field("Model or alias", "model", { placeholder: "sluice-auto" })], async (v) => {
      const r = await api("/routing/simulate", "POST", v), d = r.decision;
      out.replaceChildren(tiles(tile("Selected", d.selected?.model || "none"), tile("Category", r.classification.category), tile("Level", d.level + " of 6"), tile("Risk", d.risk), tile("Confidence", pct(d.confidence)), tile("Most it could cost", money(d.selected?.max_cost))),
        card("Candidates in order", table([d.selected, ...d.fallbacks].filter(Boolean), [["Model", (c) => c.model], ["Score", (c) => c.score.toFixed(3), "num"], ["Likely cost", (c) => money(c.estimated_cost), "num"], ["Maximum cost", (c) => money(c.max_cost), "num"]], "No model is eligible.")),
        card("Excluded", table(d.excluded, [["Model", (e) => e.model], ["Reason", (e) => e.reason, "wrap"]], "None.")), card("Notes", json({ notes: d.notes, strategy: d.strategy, features: r.classification })));
    })), out];
  }],
  ["budget", "Budget & Spending", async () => {
    const [b, c] = [await api("/budgets"), await api("/costs")];
    const u = await api("/budgets/unresolved?limit=100").catch(() => ({ data: [] }));
    return [card("Controls", b.frozen && el("p", {}, badge("bad", "Frozen: " + b.frozen)), el("div", { class: "row" }, b.frozen ? act("Unfreeze spending", () => api("/budgets/unfreeze", "POST")) : act("Freeze spending", () => api("/budgets/freeze", "POST", { reason: "frozen from the dashboard" }), { danger: true, confirm: "Refuse every paid request until unfrozen?" }), act("Verify counters", async () => { const r = await api("/budgets/verify", "POST"); toast(r.ok ? "Counters match the ledger" : "Mismatch: " + r.mismatches.join("; ")); return false; }, { refresh: false }))),
      card("Limits", budgetRows(b.data, b.currency)),
      card("Add or replace a limit", form("Save", [choose("Scope", "scope", ["global", "tenant", "team", "project", "user", "api_key", "session", "provider", "model", "request"]), field("ID (* = each)", "id", { value: "*", size: 14 }), choose("Window", "window", ["day", "hour", "week", "month", "total"]), choose("Metric", "metric", ["cost", "total_tokens", "input_tokens", "output_tokens", "reasoning_tokens"]), field("Limit", "limit", { required: true, size: 10 })], async (v) => { await api("/budgets", "POST", v); toast("Limit saved"); show(); })),
      card(`Settled cost by day (${c.currency}, last 30 days, UTC)`, columns([...c.day].sort((x, y) => (x.group < y.group ? -1 : 1)).map((r) => ({ label: r.group, value: Number(r.settled) })), money)),
      card("By provider", table(c.provider, usageCols("Provider"))), card("By tenant", table(c.tenant, usageCols("Tenant"))),
      card("Unresolved charges", el("p", { class: "muted" }, "The provider may have billed these. They stay counted at their maximum until reconciled."), table(u.data, [["Reservation", (r) => r.id], ["Created", (r) => when(r.created_at)], ["Model", (r) => r.model], ["State", (r) => state(r.state)], ["Reason", (r) => r.note], ["Counted", (r) => money(r.cost), "num"],
        ["", (r) => el("span", { class: "row" }, act("Set cost", async () => { const a = prompt("True cost in " + c.currency); if (!a) return false; await api(`/budgets/reconcile/${r.id}`, "POST", { amount: a }); }), act("Release", () => api(`/budgets/reconcile/${r.id}`, "POST", {}), { confirm: "Record that this was not billed?" }))]], "None."))];
  }],
  ["tokens", "Token Usage", async () => {
    const c = await api("/costs"), t = c.total[0] || {};
    return [tiles(tile("Input tokens", num(t.input_tokens || 0), "30 days"), tile("Output tokens", num(t.output_tokens || 0)), tile("Cached input", num(t.cached_tokens || 0)), tile("Reasoning", num(t.reasoning_tokens || 0))),
      card("Tokens by model (30 days)", bars(c.model.slice(0, 8).map((r) => ({ label: r.group, value: r.input_tokens + r.output_tokens })), num)), card("By model", table(c.model, usageCols("Model"))), card("By user", table(c.user, usageCols("User"))), card("By purpose", table(c.purpose, usageCols("Purpose")))];
  }],
  ["cache", "Cache Stats", async () => {
    const { stats: s, config } = await api("/cache"), n = s.hits + s.semantic_hits + s.misses;
    return [tiles(tile("Hit ratio", n ? pct((s.hits + s.semantic_hits) / n) : "–"), tile("Hits", num(s.hits)), tile("Semantic hits", num(s.semantic_hits)), tile("Misses", num(s.misses)), tile("Coalesced", num(s.coalesced)), tile("Entries", num(s.entries)), tile("Memory", mb(s.bytes)), tile("Evictions", num(s.evictions)), tile("Cost avoided", money(s.saved))),
      card("Controls", act("Clear cache", () => api("/cache/clear", "POST"), { danger: true, confirm: "Discard every cached response?" })), card("Settings", json(config))];
  }, 5],
  ["circuits", "Circuit Breakers", async () => {
    const c = await api("/circuits");
    return [card(null, table(c.data, [["Target", (b) => b.key], ["State", (b) => state(b.state)], ["Recent failures", (b) => num(b.recent_failures), "num"], ["Last error", (b) => b.last_error], ["Open until", (b) => when(b.open_until)], ["Cooling down until", (b) => when(b.cooldown_until)], ["Why", (b) => b.cooldown_reason], ["", (b) => act("Reset", () => api("/circuits/reset", "POST", { key: b.key }))]], "No target has had a problem.")), card("Settings", json(c.config))];
  }, 5],
  ["mcp", "MCP Servers", async (arg) => {
    const m = await api("/mcp/servers");
    const out = [!m.enabled && card(null, el("p", {}, "The tool gateway is off. Set mcp.enabled = true to use it.")), card(null, table(m.data, [["Server", (s) => go(s.name, "#mcp/" + s.name)], ["Transport", (s) => s.config.transport], ["Enabled", (s) => yes(s.config.enabled)], ["Isolated", (s) => (s.config.transport === "stdio" ? yes(s.config.sandbox.isolate) : "remote")], ["Network", (s) => (s.config.transport === "stdio" ? (s.config.sandbox.network ? "allowed" : "blocked") : "remote")], ["Known tools", (s) => num(s.known_tools), "num"]], "No servers are configured.")),
      card("Changed tool schemas", table(m.data.flatMap((s) => s.schemas).filter((s) => s.pending_fingerprint), [["Tool", (s) => s.server + "__" + s.tool], ["Accepted", (s) => json(s.definition), "wrap"], ["Now offered", (s) => json(s.pending_definition), "wrap"], ["", (s) => act("Accept", () => api(`/mcp/servers/${encodeURIComponent(s.server)}/accept`, "POST", { tool: s.tool }), { confirm: "Accept the new definition? Read the description carefully first." })]], "None. Changed tools are blocked until reviewed here."))];
    if (arg) { const s = await api("/mcp/servers/" + encodeURIComponent(arg)); out.push(card(`Tools on ${arg} (protocol ${s.protocol})`, table(s.tools, [["Tool", (t) => t.tool], ["Description", (t) => t.definition.description, "wrap"], ["Risk", (t) => t.risk], ["Allowed", (t) => yes(t.allowed)], ["Schema", (t) => yes(t.pinned, "accepted", "changed")]]))); }
    return out;
  }],
  ["approvals", "Tool Approvals", async () => {
    const a = await api("/mcp/approvals");
    return [card(null, el("p", { class: "muted" }, "Each approval covers one exact call: the same user, session, tool, and arguments."), table(a.data, [["Requested", (r) => when(r.created_at)], ["Tool", (r) => r.tool], ["Risk", (r) => r.risk], ["Arguments", (r) => json(r.arguments), "wrap"], ["User", (r) => r.user], ["Status", (r) => (r.status === "pending" && r.expires_at < a.now ? "expired" : state(r.status))], ["Uses", (r) => `${r.uses} / ${r.max_uses}`, "num"], ["Expires", (r) => when(r.expires_at)],
      ["", (r) => r.status === "pending" && r.expires_at > a.now && el("span", { class: "row" }, act("Approve", () => api(`/mcp/approvals/${r.id}/approve`, "POST")), act("Reject", () => api(`/mcp/approvals/${r.id}/reject`, "POST"), { danger: true }))]], "No tool call has needed approval."))];
  }, 5],
  ["sessions", "Sessions", async () => [card(null, table((await api("/sessions")).data, [["Session", (s) => s.id], ["Tenant", (s) => s.tenant], ["Requests", (s) => num(s.requests), "num"], ["Tokens", (s) => num(s.tokens), "num"], ["Cost", (s) => money(s.cost), "num"], ["Last model", (s) => s.model], ["Started", (s) => when(s.first_at)], ["Last active", (s) => when(s.last_at)]], "Sessions appear when clients send a session header."))]],
  ["traces", "Request Traces", async (id) => {
    if (id) {
      const { request: r, reservations } = await api("/traces/" + encodeURIComponent(id)), d = r.detail, total = Math.max(1, r.duration_ms * 1000);
      return [el("p", {}, go("← All requests", "#traces")), tiles(tile("Status", state(r.status)), tile("Model", r.model || "none"), tile("Cost", money(r.cost)), tile("First token", ms(r.ttft_ms)), tile("Duration", ms(r.duration_ms)), tile("Cache", d.cache || "–")),
        d.error && card("Error", el("p", {}, d.error)), card("Attempts", table(reservations, [["#", (a) => a.attempt, "num"], ["Purpose", (a) => a.purpose], ["Model", (a) => a.model], ["State", (a) => state(a.state)], ["Reserved", (a) => money(a.reserved_cost), "num"], ["Accounted", (a) => money(a.cost), "num"], ["Note", (a) => a.note]], "No provider was called.")),
        card("Timeline", table(d.spans, [["Step", (s) => s.name], ["Started", (s) => (s.start_us / 1000).toFixed(2) + " ms", "num"], ["Took", (s) => (s.duration_us / 1000).toFixed(2) + " ms", "num"], ["Share", (s) => meter(s.duration_us, 0, total, true)]])),
        card("Routing decision", json(d.decision)), card("Details", json({ classification: d.classification, context: d.context, validation: d.validation, trace_id: r.trace_id, config_version: d.config_version }))];
    }
    return [form("Open", [field("Request ID", "id", { size: 40, required: true })], async (v) => { location.hash = "#traces/" + v.id; }), card(null, table((await api("/requests?limit=200")).data, requestCols))];
  }],
  ["replay", "Replay Inspector", async (id) => {
    const l = await api("/replay"), out = el("div");
    const run = async (rid, against) => { const r = await api(`/replay/${encodeURIComponent(rid)}?against=${against}`, "POST"); out.replaceChildren(tiles(tile("Same model", yes(r.same_model)), tile("Same classification", yes(r.same_classification)), tile("Side effects", "none")), card("Original", json(r.original)), card("Replayed", json(r.replayed)), card("Recorded response check", json(r.recorded_response_validation))); };
    if (id) await run(id, "recorded");
    return [!l.capture_enabled && card(null, el("p", {}, "Prompt capture is off, so new requests cannot be replayed. Set telemetry.capture_prompts = true; captured prompts are encrypted at rest.")),
      card(null, table(l.data, [["Request", (r) => r.request_id], ["Tenant", (r) => r.tenant], ["Captured", (r) => when(r.at)], ["", (r) => el("span", { class: "row" }, act("Replay as recorded", () => run(r.request_id, "recorded"), { refresh: false }), act("Replay with current configuration", () => run(r.request_id, "current"), { refresh: false }))]], "No captured requests.")), out];
  }],
  ["keys", "API Keys", async () => {
    const out = el("div");
    const reveal = (r) => out.replaceChildren(card("New key", el("p", {}, "Copy it now. It cannot be shown again."), el("div", { class: "secret" }, r.secret)));
    return [out, card("Create a key", form("Create", [field("Name", "name"), field("Tenant", "tenant", { value: "default" }), field("User", "user"), choose("Role", "role", ["developer", "viewer", "auditor", "tenant_admin", "operator", "super_admin"]), field("Expires in days", "days", { type: "number", min: 1 }), field("Requests per minute", "rpm", { type: "number", min: 1 }), choose("Models", "free", ["all permitted", "free only"])], async (v) => {
      reveal(await api("/keys", "POST", { name: v.name || "", tenant: v.tenant, user: v.user, role: v.role, expires_at: v.days ? Date.now() + v.days * 864e5 : null, options: { requests_per_minute: v.rpm ? Number(v.rpm) : null, free_only: v.free === "free only" } }));
    })), card(null, table((await api("/keys")).data, [["ID", (k) => k.id], ["Name", (k) => k.name], ["Tenant", (k) => k.tenant], ["User", (k) => k.user], ["Role", (k) => k.role], ["Created", (k) => when(k.created_at)], ["Expires", (k) => when(k.expires_at)], ["Status", (k) => (k.revoked_at ? badge("bad", "revoked") : k.expires_at && k.expires_at < Date.now() ? badge("bad", "expired") : badge("good", "active"))],
      ["", (k) => !k.revoked_at && el("span", { class: "row" }, act("Rotate", async () => reveal(await api(`/keys/${k.id}/rotate`, "POST", { grace_seconds: 3600 })), { confirm: "Issue a replacement? The old key keeps working for one hour.", refresh: false }), act("Revoke", () => api(`/keys/${k.id}/revoke`, "POST"), { danger: true, confirm: `Revoke ${k.name || k.id} immediately?` }))]]))];
  }],
  ["users", "Users & Tenants", async () => {
    const [t, u] = [await api("/tenants"), await api("/users")];
    const put = (x, enabled) => api("/users", "POST", { ...x, enabled });
    return [card("Tenants", table(t.data, [["ID", (x) => x.id], ["Name", (x) => x.display_name], ["Status", (x) => yes(x.enabled, "enabled", "disabled")], ["Policy", (x) => (x.policy ? json(x.policy) : "defaults"), "wrap"], ["", (x) => act(x.enabled ? "Disable" : "Enable", () => api("/tenants", "POST", { id: x.id, display_name: x.display_name, enabled: !x.enabled }), { danger: x.enabled, confirm: x.enabled && `Refuse all requests from ${x.id}?` })]]), form("Add tenant", [field("ID", "id", { required: true }), field("Name", "display_name")], async (v) => { await api("/tenants", "POST", { display_name: "", enabled: true, ...v }); show(); })),
      card("Users", table(u.data, [["ID", (x) => x.id], ["Name", (x) => x.display_name], ["Tenant", (x) => x.tenant], ["Team", (x) => x.team], ["Role", (x) => x.role], ["Status", (x) => yes(x.enabled, "enabled", "disabled")], ["", (x) => act(x.enabled ? "Disable" : "Enable", () => put(x, !x.enabled), { danger: x.enabled })]], "No users."), form("Add user", [field("ID", "id", { required: true }), field("Name", "display_name"), field("Tenant", "tenant", { value: "default", required: true }), field("Team", "team"), choose("Role", "role", ["developer", "viewer", "auditor", "tenant_admin", "operator", "super_admin"])], async (v) => { await api("/users", "POST", v); show(); }))];
  }],
  ["config", "Configuration", async () => {
    const [c, h] = [await api("/config"), await api("/config/history")];
    const box = el("textarea", { "aria-label": "New configuration in TOML", placeholder: "Paste a complete sluice.toml here" }), out = el("div");
    return [tiles(tile("Active version", c.version), tile("File", c.file || "none"), tile("Checksum", c.checksum.slice(0, 12))),
      card("Replace the configuration", box, el("div", { class: "row" }, act("Validate", async () => { const r = await api("/config/validate", "POST", { toml: box.value }); out.replaceChildren(json(r)); return false; }, { refresh: false }), act("Save and apply", () => api("/config", "PUT", { toml: box.value }), { confirm: "Overwrite the configuration file and apply it now?" }), act("Reload file", () => api("/config/reload", "POST"))), out),
      card("History", table(h.data, [["Version", (v) => v.version, "num"], ["Applied", (v) => when(v.created_at)], ["Origin", (v) => v.origin], ["By", (v) => v.actor], ["Checksum", (v) => v.checksum.slice(0, 12)], ["", (v) => (v.version === h.active ? badge("good", "active") : act("Roll back", () => api(`/config/rollback/${v.version}`, "POST"), { confirm: `Restore version ${v.version}?` }))]])),
      card("Active values (secrets masked)", json(c.config))];
  }],
  ["audit", "Audit Logs", async () => [card("Integrity", act("Verify signatures", async () => { const r = await api("/audit/verify", "POST"); toast(r.valid ? `${r.entries} entries verified` : `Tampering at entry ${r.first_bad_seq}: ${r.reason}`); return false; }, { refresh: false })), card(null, table((await api("/audit?limit=200")).data, [["#", (a) => a.seq, "num"], ["Time", (a) => when(a.at)], ["Actor", (a) => a.actor], ["Tenant", (a) => a.tenant], ["Action", (a) => a.action], ["Target", (a) => a.target], ["Detail", (a) => (a.detail ? JSON.stringify(a.detail) : ""), "wrap"]]))]],
  ["health", "System Health", async () => {
    const [s, r] = [await api("/system"), await fetch("/health/ready").then((x) => x.json())];
    return [tiles(tile("Ready", yes(r.status === "ok")), tile("Database", yes(r.database)), tile("Coordination", yes(r.coordination, s.coordination.mode)), tile("Uptime", Math.floor(s.uptime_seconds / 60) + " min"), tile("Memory", mb(s.rss_bytes)), tile("Database size", mb(s.database.bytes)), tile("Write backlog", num(s.database.backlog)), tile("Waiting requests", num(s.waiting))), card("Details", json(s))];
  }, 5],
];

// ---- shell ----
function login(message) {
  clearTimeout(timer);
  $("nav").replaceChildren();
  $("logout").hidden = true;
  $("main").replaceChildren(el("div", { class: "card login" }, el("h1", {}, "Sign in"), el("p", { class: "muted" }, message || "Use a management API key. It is kept only in this browser tab."), form("Sign in", [field("API key", "key", { type: "password", required: true, autocomplete: "off", size: 32 })], async (v) => { key = v.key; sessionStorage.setItem("sluice-key", key); await start(); })));
}
async function show() {
  clearTimeout(timer);
  tip({}, null);
  const [id, ...rest] = location.hash.slice(1).split("/"), arg = decodeURIComponent(rest.join("/"));
  const page = pages.find((p) => p[0] === id) || pages[0], mine = ++generation;
  for (const a of $("nav").children) a.getAttribute("href") === "#" + page[0] ? a.setAttribute("aria-current", "page") : a.removeAttribute("aria-current");
  document.title = page[1] + " · Sluice";
  let body;
  try { body = await page[2](arg); }
  catch (e) {
    if (e.status === 401) return login("That key was not accepted.");
    body = [card(null, badge("bad", e.status === 403 ? "Your role does not include this page." : e.message))];
  }
  if (mine !== generation) return; // a newer navigation finished first
  // Do not replace a form or scrolled table someone is using.
  const busy = $("main").contains(document.activeElement) && /INPUT|TEXTAREA|SELECT/.test(document.activeElement.tagName) && show.last === location.hash;
  if (!busy) $("main").replaceChildren(el("h1", {}, page[1]), ...body.filter(Boolean));
  show.last = location.hash;
  if (page[3]) timer = setTimeout(() => (document.hidden ? (timer = setTimeout(show, 5000)) : show()), page[3] * 1000);
}
async function start() {
  try { me = await api("/whoami"); }
  catch (e) { return login(e.status === 401 && key ? "That key was not accepted." : e.status === 401 ? "" : e.message); }
  $("who").textContent = `${me.user || me.key_id} · ${me.role}`;
  $("logout").hidden = !key;
  $("nav").replaceChildren(...pages.map((p) => el("a", { href: "#" + p[0] }, p[1])));
  api("/budgets").then((b) => ($("frozen").hidden = !b.frozen)).catch(() => {});
  show();
}
$("logout").onclick = () => { key = ""; sessionStorage.removeItem("sluice-key"); login(); };
$("menu").onclick = () => { const o = $("nav").classList.toggle("open"); $("menu").setAttribute("aria-expanded", o); };
$("theme").onclick = () => {
  const r = document.documentElement, dark = r.dataset.theme ? r.dataset.theme === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  r.dataset.theme = dark ? "light" : "dark";
  localStorage.setItem("sluice-theme", r.dataset.theme);
};
if (localStorage.getItem("sluice-theme")) document.documentElement.dataset.theme = localStorage.getItem("sluice-theme");
addEventListener("hashchange", () => { $("nav").classList.remove("open"); scrollTo(0, 0); show(); $("main").focus({ preventScroll: true }); });
start();
