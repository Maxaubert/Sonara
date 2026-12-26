// The runtime fills in its token when it serves this page (settings_page.rs).
const TOKEN = "__SONARA_TOKEN__";
// Keep the token out of the address bar, history and sync: this tab keeps
// it, and a reload gets it back from there (settings_page.rs REOPEN).
try { sessionStorage.setItem("sonara-token", TOKEN); } catch (e) {}
{
  const q = new URLSearchParams(location.search);
  if (q.has("token")) {
    q.delete("token");
    const rest = q.toString();
    history.replaceState(history.state, "", location.pathname + (rest ? "?" + rest : "") + location.hash);
  }
}
// And the ranges and defaults of its whole-number settings, from its
// SCHEMA: {key: {min, max, default}} (#257).
const SCHEMA = /*__SONARA_SCHEMA__*/{};
// The runtime's platform (settings_page.rs): how modifiers are named, and
// whether other apps can be ducked (not on macOS: duck pauses media).
const PLATFORM = /*__SONARA_PLATFORM__*/{"os": "windows", "duck": true};
const MAC = PLATFORM.os === "macos";

const $ = id => document.getElementById(id);
class ApiError extends Error {}

// ---- navigation and search ----------------------------------------------
const navButtons = [...document.querySelectorAll(".side-nav button")];
// The page the last visit left on (#87): read once at startup, applied as soon
// as its nav button exists, and dropped when the user picks a page first.
let wantedPage = null;
try { wantedPage = localStorage.getItem("sonara-page"); } catch (e) {}
function showPage(name, focus, restore) {
  cancelCapture();   // #4: a pending hotkey capture ends when the page changes
  if (!restore) wantedPage = null;
  const found = navButtons.find(b => b.dataset.page === name && !b.hidden && !b.classList.contains("cap-off"));
  const btn = found || navButtons[0];
  navButtons.forEach(b => b === btn ? b.setAttribute("aria-current", "page") : b.removeAttribute("aria-current"));
  document.querySelectorAll(".page").forEach(p => p.classList.toggle("active", p.id === btn.dataset.page));
  $("main").scrollTop = 0;
  if (focus) $(btn.dataset.page).querySelector("h1").focus({preventScroll: true});
  // A fall-back (a page that is not available yet) is not the user's choice.
  if (found) { try { localStorage.setItem("sonara-page", btn.dataset.page); } catch (e) {} }
  return !!found;
}
document.querySelectorAll("h1").forEach(h => h.tabIndex = -1);
navButtons.forEach(b => b.addEventListener("click", () => showPage(b.dataset.page, true)));
$("settings-search").addEventListener("input", e => {
  const q = e.target.value.trim().toLowerCase();
  let matches = 0;
  for (const b of navButtons) {
    const page = $(b.dataset.page);
    const hit = !q || page.textContent.toLowerCase().includes(q) || b.textContent.toLowerCase().includes(q);
    b.hidden = !hit;
    if (hit) matches++;
  }
  $("empty-search").hidden = matches > 0;
  const current = navButtons.find(b => b.getAttribute("aria-current") === "page");
  if (current && current.hidden) { const first = navButtons.find(b => !b.hidden); if (first) showPage(first.dataset.page); }
});

// ---- the API: protocol v1 over HTTP ------------------------------------
async function call(type, body) {
  let r;
  try {
    r = await fetch("/v1/" + type, {
      method: "POST",
      headers: {"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"},
      body: JSON.stringify(body || {}),
      cache: "no-store",
      referrerPolicy: "no-referrer",
    });
  } catch (e) {
    setOffline(true);
    throw e;
  }
  setOffline(false);
  let j = null;
  try { j = await r.json(); } catch (e) {}
  if (!r.ok || !j || !j.ok) {
    const err = new ApiError(j && j.error ? j.error.message : "HTTP " + r.status);
    err.code = j && j.error ? j.error.code : null;
    err.reason = j && j.error ? j.error.reason || null : null;
    throw err;
  }
  return j;
}
const get = key => call("get", {key}).then(j => j.value);
const put = (key, value) => call("set", {key, value}).then(j => j.value);

let offline = false;
function setOffline(down) {
  const b = $("offline-banner");
  if (b.hidden === !down) return;
  b.hidden = !down;
  offline = down;
  renderNow(state.runtime && state.runtime.engine_status);
}

// ---- status: a small toast plus one polite live region -------------------
// The toast is visual only (aria-hidden); the live region says it once.
function announce(msg) {
  const live = $("live");
  live.textContent = "";
  setTimeout(() => { live.textContent = msg; }, 30);
}
let stateT;
function showState(msg, error) {
  // While the engine drawer is open its own status line says it; the toast
  // would cover the drawer's buttons.
  if (!$("engine-form").hidden) { announce(msg); return; }
  const t = $("toast");
  t.classList.toggle("error", !!error);
  setText("toast-text", msg);
  t.classList.add("on");
  announce(msg);
  clearTimeout(stateT);
  stateT = setTimeout(() => t.classList.remove("on"), error ? 5000 : 1800);
}

let state = {};
let mutationSeq = 0;   // a poll that started before a change never overwrites it

async function change(key, value, label, done) {
  try {
    const v = await put(key, value);
    mutationSeq++;
    state[key] = v;
    render();
    showState(done || (label ? label + " saved" : "Saved"));
    return v;
  } catch (e) {
    showState(e instanceof ApiError ? e.message : "Could not reach the runtime", true);
    refresh();
    return undefined;
  }
}

const KEYS = ["volume", "rate", "voice", "engine", "audio_mode", "duck_level", "hotkeys", "runtime",
              "mute_level", "verbosity", "read_mode", "read_mode_before_final", "flush_scope", "minqueue", "background_policy", "summaries", "channel_announce", "announce_voice",
              "channel_prefs", "earcons", "debug_log", "code_speed", "code_pause", "code_step", "question_step", "paths", "pronunciations",
              "remote_hosts", "remote_status"];
let voices = [];
let engineData = null;   // the engine_list reply, when this runtime allows external engines
const profileVoices = {}; // added engine id -> its voices as last fetched (null: the fetch failed)

async function refresh() {
  const seq = mutationSeq;
  let hello;
  try { hello = await call("hello", {}); } catch (e) { return; }
  const got = await Promise.allSettled(KEYS.map(get));
  let vs = voices;
  try { vs = (await call("voices", {})).voices; } catch (e) {}
  let engs = null;
  if ((hello.capabilities || []).includes("engines")) {
    try { engs = await call("engine_list", {}); } catch (e) {}
  }
  // An added engine's voices follow it. They are asked of the provider once
  // (on load, a switch or a save), never by this 3 s poll, so a refused key
  // or an offline host is not asked again and again.
  const cur = got[KEYS.indexOf("engine")];
  if (engs && cur.status === "fulfilled" && engs.engines.some(e => e.id === cur.value)
      && !(cur.value in profileVoices)) {
    profileVoices[cur.value] = null;
    try { profileVoices[cur.value] = (await call("voices", {engine: cur.value})).voices; } catch (e) {}
  }
  for (const [id, own] of Object.entries(profileVoices)) {
    if (own) vs = vs.filter(v => v.engine !== id).concat(own);
  }
  if (seq !== mutationSeq) return;
  engineData = engs;
  const fresh = {hello};
  KEYS.forEach((k, i) => { fresh[k] = got[i].status === "fulfilled" ? got[i].value : undefined; });
  state = fresh;
  // Taken from a poll only: after a local change the kept mode is an old one.
  if (state.read_mode === "final" && state.read_mode_before_final) lastNonFinalReadMode = state.read_mode_before_final;
  voices = vs;
  render();
}

// ---- rendering helpers (never move a control the user is holding) ------
function updateFill(el) {
  const pct = (el.value - el.min) / (el.max - el.min) * 100;
  el.style.setProperty("--fill", pct + "%");
}
function setVal(id, v) {
  const el = $(id);
  if (!el || v === undefined) return;
  if (document.activeElement !== el && String(el.value) !== String(v)) el.value = v;
  if (el.type === "range") updateFill(el);
}
function setText(id, t) {
  const el = $(id);
  if (el && el.textContent !== t) el.textContent = t;
}
// The label of a slider: left alone while the slider is held (#86), as setVal
// leaves the slider itself.
function setOut(sliderId, outId, t) {
  if (document.activeElement !== $(sliderId)) setText(outId, t);
}
function setDisabled(el, off) {
  if (el.disabled !== off) el.disabled = off;
}
function fillSelect(sel, options, selected) {
  // Options are built with createElement and textContent, never HTML. A
  // rebuild only on change and never while the list is in use (#38).
  const sig = JSON.stringify([options, selected]);
  if (sel.dataset.sig === sig || document.activeElement === sel) return;
  sel.dataset.sig = sig;
  sel.textContent = "";
  for (const [value, label] of options) {
    const o = document.createElement("option");
    o.value = value;
    o.textContent = label;
    o.selected = value === selected;
    sel.appendChild(o);
  }
}

// Segmented controls are radio groups: one tab stop, arrow keys move.
function setSegments(id, value) {
  const btns = [...document.querySelectorAll("#" + id + " [role=radio]")];
  const any = btns.some(b => String(b.dataset.value) === String(value));
  btns.forEach((b, i) => {
    const on = String(b.dataset.value) === String(value);
    b.setAttribute("aria-checked", on ? "true" : "false");
    b.tabIndex = on || (!any && i === 0) ? 0 : -1;
  });
}
function wireSegments(id, onPick) {
  const group = $(id);
  const btns = [...group.querySelectorAll("[role=radio]")];
  btns.forEach(b => b.addEventListener("click", () => {
    if (b.getAttribute("aria-checked") === "true") return;
    onPick(b.dataset.value);
  }));
  group.addEventListener("keydown", e => {
    // Arrows skip an option this platform lacks (a disabled button).
    const live = btns.filter(b => !b.disabled);
    const i = live.indexOf(document.activeElement);
    if (i < 0) return;
    let j = null;
    if (e.key === "ArrowRight" || e.key === "ArrowDown") j = (i + 1) % live.length;
    else if (e.key === "ArrowLeft" || e.key === "ArrowUp") j = (i - 1 + live.length) % live.length;
    else if (e.key === "Home") j = 0;
    else if (e.key === "End") j = live.length - 1;
    if (j === null) return;
    e.preventDefault();
    live[j].focus();
    live[j].click();
  });
}
function setSwitch(id, on) {
  const v = on ? "true" : "false";
  if ($(id).getAttribute("aria-checked") !== v) $(id).setAttribute("aria-checked", v);
}
function gate(el, off) {
  // A control whose setting does not apply now is dimmed and locked.
  el.classList.toggle("dim", off);
  el.querySelectorAll("input,select,button,textarea").forEach(c => setDisabled(c, off));
}

// The summary models, fastest first; picking one also picks the command.
const SUMMARY_MODELS = [
  {cmd: "codex", model: "gpt-5.6-luna", label: "GPT-5.6 Luna (fastest)"},
  {cmd: "codex", model: "gpt-5.4-mini", label: "GPT-5.4 Mini (faster)"},
  {cmd: "claude", model: "haiku", label: "Haiku (fast)"},
];

const SUMMARY_GATED = new Set(["prompt-card", "model-row", "timeout-row", "settle-row", "read-row", "minqueue-row"]);
// The Reading choice Result only replaced: seen here, or kept by the runtime.
let lastNonFinalReadMode = "done";

function voiceOptions(engine, withDefault) {
  const own = voices.filter(v => v.engine === engine);
  // An added engine has no voice of Sonara's (#235): "Default" is the
  // profile's own voice, or there is none to fall back to.
  const prof = engineData && engineData.engines.find(e => e.id === engine);
  const dflt = !prof ? "Default"
    : prof.voice ? possessive(prof.label || prof.id) + " own voice (" + prof.voice + ")"
    : "Choose a voice";
  const opts = withDefault ? [["", dflt]] : [];
  // An added engine's voices carry its name, so "Adam (ElevenLabs)" is never
  // taken for a Kokoro voice of the same name.
  return opts.concat(own.map(v => [v.id, v.license_class === "external"
    ? (v.name || v.id) + " (" + engineName(v.engine) + ")"
    : v.name + (v.language ? " (" + v.language + ")" : "") + (v.installed ? "" : ", not installed")]));
}

// The voice a session switch is said in: the reading voice by default, or
// any installed voice of any engine (value "engine	voice").
function renderAnnounceVoice(s) {
  if (s.announce_voice === undefined) return;
  const pick = s.announce_voice;
  const opts = [["", "Same as reading voice"]];
  for (const v of voices) {
    if (v.installed === false) continue;
    opts.push([v.engine + "	" + v.id, (v.name || v.id) + " (" + engineName(v.engine) + ")"]);
  }
  const cur = pick ? pick.engine + "	" + pick.voice : "";
  if (cur && !opts.some(o => o[0] === cur)) opts.push([cur, pick.voice + " (" + engineName(pick.engine) + ")"]);
  fillSelect($("announce-voice-select"), opts, cur);
}

function render() {
  const s = state;
  const ext = (s.hello && s.hello.extensions) || [];
  const agentOn = ext.includes("agent") && s.summaries !== undefined;
  const channelsOn = ext.includes("channels") && s.channel_prefs !== undefined;

  // Engines (#227): only when this runtime allows external engines.
  const enginesOn = !!engineData && ((s.hello && s.hello.capabilities) || []).includes("engines");
  const engNav = navButtons.find(b => b.dataset.page === "engines");
  engNav.classList.toggle("cap-off", !enginesOn);
  if (!enginesOn && engNav.getAttribute("aria-current") === "page") showPage("speech");
  if (enginesOn) renderEngines();
  if (enginesOn && wantedPage) {
    const w = wantedPage;
    wantedPage = null;
    showPage(w, false, true);
  }

  // Speech: the engine picker (#227) lists the built-in engines and the
  // added ones, then "Add new engine"; the line below says how it is doing.
  renderEnginePicker(enginesOn);
  const st = s.runtime && s.runtime.engine_status;
  // Until the runtime reports the new engine the line says it is switching,
  // never the engine it left. A browsed choice keeps its Enter hint.
  if (switching && ((st && st.engine === switching.id) || Date.now() > switching.until)) switching = null;
  if (switching) {
    setText("engine-status", "Switching to " + pickerName(switching.id) + "…");
    $("engine-line").classList.add("busy");
    $("engine-line").classList.remove("bad");
  } else if (!pickerPending) {
    setText("engine-status", engineText(st));
    const bad = !!st && !st.ready && (st.status === "unavailable" || !!st.reason);
    $("engine-line").classList.toggle("bad", bad);
    $("engine-line").classList.toggle("busy", !!st && !st.ready && !bad);
  }
  renderNow(st);
  const vopts = voiceOptions(s.engine, true);
  if (s.voice && !vopts.some(o => o[0] === s.voice)) vopts.push([s.voice, s.voice]);
  fillSelect($("voice-select"), vopts, s.voice || "");
  if (s.rate !== undefined) { setVal("rate", s.rate); setOut("rate", "rate-out", s.rate + " wpm"); }
  document.querySelectorAll(".agent-off").forEach(n => { n.hidden = agentOn; });
  // Rows the summary mode gates are left to renderSummary while the agent is on.
  document.querySelectorAll(".agent-pref").forEach(p => {
    if (!agentOn || !SUMMARY_GATED.has(p.id)) gate(p, !agentOn);
  });
  if (agentOn) {
    setSegments("mute-seg", s.mute_level);
    setSegments("verbosity-seg", s.verbosity);
    // Code reading (#295): only where code is read.
    for (const id of ["codespeed-row", "codepause-row", "codestep-row"]) $(id).hidden = s.verbosity === "skip_code";
    if (s.code_speed !== undefined) { setVal("codespeed", s.code_speed); setOut("codespeed", "codespeed-out", s.code_speed + " %"); }
    if (s.code_pause !== undefined) { setVal("codepause", s.code_pause); setOut("codepause", "codepause-out", seconds(s.code_pause)); }
    setSegments("codestep-seg", s.code_step);
    setSegments("questionstep-seg", s.question_step);
    setSegments("background-seg", s.background_policy);
    const resultOnly = s.read_mode === "final";
    if (!resultOnly && s.read_mode) lastNonFinalReadMode = s.read_mode;
    $("resultonly-switch").setAttribute("aria-checked", String(resultOnly));
    setSegments("readmode-seg", resultOnly ? lastNonFinalReadMode : s.read_mode);
    $("minqueue-row").hidden = resultOnly || s.read_mode !== "queue";
    setText("minqueue-out", String(s.minqueue));
    renderSummary(s.summaries);
    setSegments("flushscope-seg", s.flush_scope);
  }

  // Audio
  if (s.volume !== undefined) { setVal("volume", s.volume); setOut("volume", "volume-out", s.volume + " %"); }
  if (s.audio_mode !== undefined) {
    setSegments("audio-seg", s.audio_mode);
    // No duck on this platform: the option is locked and a note says what
    // `duck` does instead (pauses media).
    if (!PLATFORM.duck) setDisabled(document.querySelector('#audio-seg [data-value="duck"]'), true);
    $("duck-unavailable").hidden = PLATFORM.duck;
    // The duck level applies only while ducking: hidden and locked otherwise.
    gate($("duck-row"), s.audio_mode !== "duck");
    $("duck-row").hidden = s.audio_mode !== "duck";
  }
  if (s.duck_level !== undefined) { setVal("duck", s.duck_level); setOut("duck", "duck-out", s.duck_level + " %"); }
  if (s.earcons) {
    setText("earcons-folder", s.earcons.folder || "None in this runtime");
    $("earcons-folder-box").title = s.earcons.folder || "";
    setText("earcons-custom", s.earcons.custom.length ? "Your own: " + s.earcons.custom.join(", ") : "None yet");
    $("earcons-custom").classList.toggle("on", s.earcons.custom.length > 0);
  } else {
    setText("earcons-custom", "Needs an agent app");
  }

  // Sessions
  $("sessions-off").hidden = channelsOn;
  document.querySelectorAll(".channels-pref").forEach(p => gate(p, !channelsOn));
  if (s.channel_announce !== undefined) setSwitch("announce-switch", s.channel_announce === "on");
  renderAnnounceVoice(s);
  renderSessions(channelsOn ? s.channel_prefs : []);

  // Hotkeys
  if (s.hotkeys) renderHotkeys(s.hotkeys);

  // System
  if (s.debug_log !== undefined) setSwitch("debuglog-switch", s.debug_log === true);
  setSegments("paths-seg", s.paths);
  if (s.pronunciations !== undefined) renderPronunciations(s.pronunciations);
  if (s.remote_hosts !== undefined) renderRemotes(s.remote_hosts, s.remote_status || []);
  if (s.hello) {
    setText("rt-version", s.hello.version);
    setText("rt-protocol", s.hello.protocol.major + "." + s.hello.protocol.minor);
    setText("app-version", "Version " + s.hello.version);
  }
  if (s.runtime) {
    setText("rt-uptime", fmtUptime(s.runtime.uptime_s));
    setText("rt-config", s.runtime.config || "Not saved, kept in memory");
    $("rt-config-box").title = s.runtime.config || "";
    setDisabled($("voice-preview"), !s.runtime.previews);
    // A saved voice this engine lacks waits in config.json: say so, so a
    // migrated choice does not look lost.
    const saved = s.runtime.saved_voice;
    const note = $("voice-saved");
    note.hidden = !saved || saved === s.voice;
    if (!note.hidden) setText("voice-saved", "Saved voice " + saved + " is not available yet. It is kept and applies once it is.");
  }
}

// The sidebar's "Now" card: the engine reading and how it is doing. It
// follows the runtime's status, so it never names the engine it left.
function renderNow(st) {
  let text = "–", cls = "";
  if (offline) { text = "Not connected"; cls = "bad"; }
  else if (switching) text = "Switching to " + pickerName(switching.id);
  else if (st) {
    const name = pickerName(st.engine);
    if (st.ready) { text = "Reading with " + name; cls = "ok"; }
    else {
      text = name + ", " + ((st.reason && REASONS[st.reason]) || ENGINE_STATES[st.status] || st.status);
      cls = st.status === "unavailable" || st.reason ? "bad" : "";
    }
  }
  setText("now-text", text);
  $("now").title = text;
  const dot = $("now-dot");
  const want = "dot" + (cls ? " " + cls : "");
  if (dot.className !== want) dot.className = want;
}

const ENGINE_NAMES = {kokoro: "Kokoro (built in)", onecore: "Windows", macos: "macOS"};
const ENGINE_STATES = {loading: "loading", downloading: "downloading voices",
                       waiting: "download failed, retrying soon", unavailable: "cannot run on this PC"};
function engineText(st) {
  if (!st) return "\u2013";
  const name = engineName(st.engine);
  if (st.ready) return name + ", ready";
  let what = (st.reason && REASONS[st.reason]) || ENGINE_STATES[st.status] || st.status;
  const p = st.progress;
  if (st.status === "downloading" && p && p.total) what += " " + Math.floor(p.done * 100 / p.total) + " %";
  const stand = st.fallback ? ". " + engineName(st.fallback).replace(" (built in)", "") + " reads meanwhile." : "";
  return name + ", " + what + stand;
}

function renderSummary(sm) {
  if (!sm) return;
  const active = sm.enabled ? sm.style : "off";
  setSegments("summary-seg", active);
  // Model list: a model picks its command too ("command|model").
  const opts = SUMMARY_MODELS.map(m => [m.cmd + "|" + m.model, m.label]);
  const cur = sm.command + "|" + sm.model;
  if (!opts.some(o => o[0] === cur)) opts.push([cur, sm.model + " (" + sm.command + ")"]);
  fillSelect($("model-select"), opts, cur);
  // The prompt of the style in force: the user's, else the built-in one.
  const style = sm.style;
  const custom = (sm.prompts || {})[style];
  const effective = custom != null ? custom : ((sm.default_prompts || {})[style] || "");
  const ta = $("prompt-text");
  const sig = style + "|" + effective;
  if (document.activeElement !== ta && ta.dataset.sig !== sig) { ta.value = effective; ta.dataset.sig = sig; }
  ta.dataset.style = style;
  setText("prompt-state", custom != null ? "Custom" : "Default");
  $("prompt-state").classList.toggle("on", custom != null);
  $("prompt-state").title = (custom != null ? "Your own " : "The built-in ") + style + " prompt";
  setDisabled($("prompt-reset"), custom == null);
  gate($("prompt-card"), active === "off");
  gate($("model-row"), active === "off");
  gate($("timeout-row"), active === "off");
  gate($("settle-row"), active === "off");
  const resultOnly = state.read_mode === "final";
  gate($("read-row"), active !== "off" || resultOnly);
  gate($("minqueue-row"), active !== "off" || resultOnly);
  setVal("timeout", sm.timeout);
  setVal("settle", sm.settle_ms);
}

function fmtUptime(sec) {
  if (sec == null) return "–";
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60);
  return h ? h + " h " + m + " min" : m + " min";
}

// ---- sessions ---------------------------------------------------------
let sessionsSig = "";
function buildSessionRow(sess) {
  const row = el("div", "sess-row" + (sess.open ? "" : " closed"));
  row.setAttribute("role", "listitem");
  row.dataset.channel = sess.channel;
  const id = el("div");
  const input = el("input", "fld");
  input.type = "text";
  input.maxLength = 60;
  input.value = sess.label || "";
  input.placeholder = sess.client_label || "Name this session…";
  input.autocomplete = "off";
  const shown = sess.label || sess.client_label || sess.channel.slice(0, 8);
  input.setAttribute("aria-label", "Name of session " + shown);
  const sub = el("div", "sess-sub");
  sub.append(el("span", "where", sess.client_label || "unknown folder"), el("span", "cid", sess.channel.slice(0, 8)));
  sub.append(el("span", "tag" + (sess.reading ? " on" : ""), sess.reading ? "Reading" : sess.open ? "Open" : "Closed"));
  id.append(input, sub);
  input.addEventListener("change", () => changePrefs({channel: sess.channel, label: input.value.trim() || null}, "Name"));
  input.addEventListener("keydown", e => { if (e.key === "Enter") input.blur(); });
  const acts = el("div", "sess-acts");
  // A closed session can be forgotten: its name, audio choice and anything
  // it left unread (channel_prefs forget).
  if (!sess.open) {
    acts.appendChild(actionButton("ghost session-forget", "Forget", "Forget session " + shown, () => forgetSession(sess.channel, shown)));
  }
  // An Audio switch (on = heard); the stored preference is `muted`.
  const audio = el("button", "switch");
  audio.type = "button";
  audio.setAttribute("role", "switch");
  audio.setAttribute("aria-checked", sess.muted ? "false" : "true");
  audio.setAttribute("aria-label", "Audio for session " + shown);
  audio.addEventListener("click", () => changePrefs({channel: sess.channel, muted: audio.getAttribute("aria-checked") === "true"}, "Audio"));
  acts.appendChild(audio);
  row.append(id, acts);
  return row;
}
async function forgetSession(channel, shown) {
  const v = await change("channel_prefs", {channel, forget: true}, null, shown + " forgotten");
  if (v !== undefined) sessionsSig = "";
  render();
  // Focus stays in the list: the next Forget, else the summary.
  const next = document.querySelector("#session-rows-older .session-forget");
  (next || $("sessions-older-sum")).focus();
}
async function changePrefs(update, label) {
  const v = await change("channel_prefs", update, label);
  if (v !== undefined) sessionsSig = "";
  render();
}
function renderSessions(list) {
  const rows = $("session-rows"), older = $("session-rows-older");
  const open = list.filter(x => x.open), closed = list.filter(x => !x.open);
  const sig = JSON.stringify(list);
  $("sessions-empty").hidden = open.length > 0;
  if (sig === sessionsSig) return;
  // Never rebuild under a field the user is editing.
  const ae = document.activeElement;
  if ((rows.contains(ae) || older.contains(ae)) && ae.matches("input, select")) return;
  const refocus = ae && (rows.contains(ae) || older.contains(ae)) ? ae.getAttribute("aria-label") : null;
  sessionsSig = sig;
  rows.textContent = "";
  for (const s of open) rows.appendChild(buildSessionRow(s));
  $("sessions-older").hidden = closed.length === 0;
  setText("sessions-older-sum", "Earlier (" + closed.length + ")");
  older.textContent = "";
  for (const s of closed) older.appendChild(buildSessionRow(s));
  if (refocus) {
    const again = [...document.querySelectorAll("#sessions [aria-label]")].find(n => n.getAttribute("aria-label") === refocus);
    if (again) again.focus();
  }
}

// ---- hotkeys ------------------------------------------------------------
const ACTION_NAMES = {restart: "Back / hold: from the start", flush: "Next / hold: flush", pause: "Pause / resume", mute: "Mute / hold: super mute",
                      next_channel: "Next session", faster: "Faster", slower: "Slower",
                      previous_question: "Back, second key / hold: from the start",
                      next_question: "Next, second key / hold: skip the rest"};
// Intel graphics drivers rotate the screen with Ctrl+Alt+arrows (#283).
const ROTATION_HINT = " Intel graphics uses Ctrl+Alt+arrows to rotate the screen: turn its hotkeys off in Intel Graphics Command Center, or rebind with Win.";
// macOS: Mission Control and Spaces use Ctrl+arrows.
const MISSION_CONTROL_HINT = " macOS may use it for Mission Control or Spaces: change that in System Settings, Keyboard, Keyboard Shortcuts, or rebind with Cmd.";
function renderHotkeys(h) {
  $("hotkeys-inactive").hidden = !!h.active;
  // Ctrl+Option is VoiceOver's modifier (macOS defaults, user decision 2026-11-11).
  $("voiceover-note").hidden = !(MAC && h.bindings.some(b => /^Ctrl\+Option\+/.test(b.combo || "")));
  for (const b of h.bindings) {
    const row = document.querySelector('[data-action="' + b.action + '"]');
    if (!row || row.classList.contains("listen")) continue;
    const kbd = row.querySelector(".kbd");
    const parts = b.key ? b.mods.concat([b.key]) : null;
    const sig = JSON.stringify(parts);
    if (kbd.dataset.sig !== sig) {
      kbd.dataset.sig = sig;
      kbd.textContent = "";
      for (const p of parts || ["unbound"]) {
        const i = document.createElement("i");
        i.textContent = parts ? keyName(p) : p;
        if (!parts) i.className = "unbound";
        kbd.appendChild(i);
      }
      kbd.setAttribute("aria-label", (ACTION_NAMES[b.action] || b.action) + ": " + (b.combo || "unbound") + ". Press to change.");
    }
    // A chord another program owns, or one Windows refused. (An AltGr clash,
    // E16 #160, is reported by doctor, not here.)
    let text = "";
    if (b.error === "already_owned") {
      text = "Another program owns " + (b.combo || "this shortcut") + ". Pick another one.";
      if (/^Ctrl\+Alt\+(Up|Down|Left|Right)$/.test(b.combo || "")) text += ROTATION_HINT;
      if (MAC && /^Ctrl\+.*(Up|Down|Left|Right)$/.test(b.combo || "")) text += MISSION_CONTROL_HINT;
    } else if (b.error === "bound_twice") {
      // #43: one of our own actions holds the chord.
      text = (b.combo || "This shortcut") + " is also bound to " +
        (ACTION_NAMES[b.taken_by] || b.taken_by || "another action") + ". Pick another one.";
    } else if (b.error) {
      text = (MAC ? "macOS" : "Windows") + " refused this shortcut (" + b.error + ").";
    }
    const copy = row.querySelector(".key-copy");
    let warn = copy.querySelector(".warn");
    if (!warn) {
      warn = document.createElement("span");
      warn.className = "warn";
      copy.appendChild(warn);
    }
    if (warn.textContent !== text) warn.textContent = text;
    warn.hidden = !text;
  }
}
// How a key shows on its keycap: "ctrl" is Ctrl, "up" is Up, "s" is S.
// macOS names Alt Option and Win Cmd (the runtime's `combo` reads the same).
const KEY_NAMES = {ctrl: "Ctrl", alt: MAC ? "Option" : "Alt", option: "Option", shift: "Shift",
                   win: MAC ? "Cmd" : "Win", cmd: MAC ? "Cmd" : "Win", pageup: "PgUp", pagedown: "PgDn",
                   leftbracket: "[", rightbracket: "]", period: "."};
// The modifiers a hotkey needs one of (E13), as this platform names them.
const NEEDED_MODS = MAC ? "Ctrl, Option or Cmd" : "Ctrl, Alt or Win";
function keyName(k) {
  return KEY_NAMES[k] || (k.length === 1 ? k.toUpperCase() : k.charAt(0).toUpperCase() + k.slice(1));
}
const KEY_ALIASES = {arrowup: "up", arrowdown: "down", arrowleft: "left", arrowright: "right",
                     ".": "period", "[": "leftbracket", "]": "rightbracket"};
// The key of a capture, as the runtime registers it. A letter is the one the
// layout types (`keyCode` follows it, and AltGr or Option does not change it);
// the position counts only without a key code. The period and the brackets are
// virtual keys on Windows and positions on macOS.
const PUNCT_CODES = {190: "period", 219: "leftbracket", 221: "rightbracket"};
const PUNCT_POSITIONS = {Period: "period", BracketLeft: "leftbracket", BracketRight: "rightbracket"};
const NO_KEY = "unsupported";   // no key's name, so the capture is refused
// Firefox gives a key that types no ASCII character (the Norwegian a-ring, a dead
// key) the US key code of its position: not its virtual key.
const FIREFOX = /\bFirefox\//.test(navigator.userAgent);
function guessedCode(key) { return FIREFOX && !/^[ -~]$/.test(key); }
function capturedKey(e) {
  if (e.keyCode >= 65 && e.keyCode <= 90) return String.fromCharCode(e.keyCode).toLowerCase();
  if ((!e.keyCode || e.keyCode === 229) && /^Key[A-Z]$/.test(e.code)) return e.code.slice(3).toLowerCase();
  if (/^Digit[0-9]$/.test(e.code)) return e.code.slice(5);
  const key = e.key.toLowerCase();
  // The number pad's own characters are other keys than the ones they name.
  if (/^Numpad/.test(e.code) && key.length === 1) return NO_KEY;
  if (MAC && PUNCT_POSITIONS[e.code]) return PUNCT_POSITIONS[e.code];
  if (!MAC && PUNCT_CODES[e.keyCode] && !guessedCode(key)) return PUNCT_CODES[e.keyCode];
  // On macOS a period or bracket elsewhere is not the key registered for it.
  return MAC && ".[]".includes(key) ? NO_KEY : KEY_ALIASES[key] || key;
}
let activeCapture = null;   // one capture at a time (#38)
function cancelCapture() {
  if (!activeCapture) return;
  removeEventListener("keydown", activeCapture.handler, true);
  removeEventListener("blur", activeCapture.handler.leave);
  activeCapture.row.querySelector(".kbd").removeEventListener("focusout", activeCapture.handler.leave);
  activeCapture.row.classList.remove("listen");
  activeCapture.row.querySelector(".kbd").removeAttribute("aria-pressed");
  activeCapture = null;
}
function armCapture(row, action) {
  cancelCapture();
  row.classList.add("listen");
  row.querySelector(".kbd").setAttribute("aria-pressed", "true");
  announce("Press the new shortcut for " + (ACTION_NAMES[action] || action) + ", or Escape to cancel.");
  const h = e => {
    // Tab leaves the capture and moves the focus as everywhere else.
    if (e.key === "Tab" && !e.ctrlKey && !e.altKey && !e.metaKey) { cancelCapture(); return; }
    e.preventDefault();
    e.stopPropagation();
    if (["Control", "Alt", "Shift", "Meta", "AltGraph"].includes(e.key)) return;
    cancelCapture();
    if (e.key === "Escape") { announce("Unchanged."); return; }
    const mods = [];
    if (e.ctrlKey) mods.push("ctrl");
    if (e.altKey) mods.push("alt");
    if (e.shiftKey) mods.push("shift");
    if (e.metaKey) mods.push("win");
    if (!mods.some(m => m === "ctrl" || m === "alt" || m === "win")) {
      // E13: without Ctrl, Alt or Win a global hotkey takes the key away from every app.
      showState("Add " + NEEDED_MODS + ": a hotkey without one would block that key in every app", true);
      return;
    }
    const key = capturedKey(e);
    const valid = state.hotkeys && state.hotkeys.keys;
    if (valid && !valid.includes(key)) { showState('Key "' + e.key + '" is not supported', true); return; }
    const sorted = JSON.stringify([...mods].sort());
    const other = state.hotkeys && state.hotkeys.bindings.find(b =>
      b.action !== action && b.key === key && JSON.stringify([...(b.mods || [])].sort()) === sorted);
    // #43: one chord, one action. Moving it unbinds the other one first.
    if (other && !confirm("Also bound to " + (ACTION_NAMES[other.action] || other.action) + ". Move it here?")) return;
    (async () => {
      if (other && await change("hotkeys", {action: other.action, key: null}, "Shortcut") === undefined) return;
      change("hotkeys", {action, key, mods}, "Shortcut");
    })();
  };
  // Leaving the chip or the window ends the capture (#4): a later Ctrl+V
  // elsewhere must not become a global hotkey.
  h.leave = () => cancelCapture();
  activeCapture = {row, handler: h};
  addEventListener("keydown", h, true);
  addEventListener("blur", h.leave);
  row.querySelector(".kbd").addEventListener("focusout", h.leave);
}
document.querySelectorAll("[data-action]").forEach(row => {
  const action = row.dataset.action;
  const kbd = row.querySelector(".kbd");
  // A click (pointer, or Enter/Space on keyup) arms the capture; the key
  // press that activated it never becomes the shortcut.
  kbd.addEventListener("click", e => {
    if (e.detail === 0) return;   // keyboard activation: handled on keyup
    if (activeCapture && activeCapture.row === row) { cancelCapture(); return; }
    armCapture(row, action);
  });
  kbd.addEventListener("keydown", e => { if (e.key === "Enter" || e.key === " ") e.preventDefault(); });
  kbd.addEventListener("keyup", e => {
    if (activeCapture) return;
    if (e.key === "Enter" || e.key === " ") { e.preventDefault(); armCapture(row, action); }
  });
  row.querySelector(".unbind").addEventListener("click", () => change("hotkeys", {action, key: null}, "Shortcut"));
});
$("keymap-reset").addEventListener("click", () => {
  if (!confirm("Reset every hotkey to the " + (MAC ? "Ctrl+Option" : "Ctrl+Alt") + " defaults?")) return;
  cancelCapture();
  change("hotkeys", "reset", "Hotkeys");
});

// ---- engines (#227): profiles over engine_list/add/remove/test -----------
const KIND_NAMES = {"openai-compatible": "OpenAI or a compatible server", elevenlabs: "ElevenLabs",
                    azure: "Azure Speech", google: "Google Text-to-Speech", gemini: "Gemini (Google AI Studio)",
                    cartesia: "Cartesia",
                    deepgram: "Deepgram", command: "A program on this PC"};
// No model id and no voice in this page (#235): models and voices change at
// the provider, so they come from its own lists (engine_models, voices)
// or are typed in, with a link to where the provider names them.
// Per preset: the usual address of the server, whether it needs a key, and
// whether it needs a model in every request (else it picks its own).
const PRESETS = {
  "openai": {name: "OpenAI", url: "https://api.openai.com/v1", key: true, modelRequired: true,
             voicePage: "https://platform.openai.com/docs/guides/text-to-speech"},
  "kokoro-fastapi": {name: "Kokoro FastAPI", url: "http://127.0.0.1:8880/v1"},
  "localai": {name: "LocalAI", url: "http://127.0.0.1:8080/v1", modelRequired: true},
  "speaches": {name: "Speaches", url: "http://127.0.0.1:8000/v1", modelRequired: true},
  "openedai-speech": {name: "openedai-speech", url: "http://127.0.0.1:8000/v1",
                      voicePage: "https://github.com/matatonic/openedai-speech"},
  "chatterbox-api": {name: "Chatterbox (TTS API)", url: "http://127.0.0.1:4123/v1"},
  "chatterbox-server": {name: "Chatterbox TTS Server", url: "http://127.0.0.1:8004/v1"},
  "generic": {name: "Another compatible server"},
};
// Per kind: the default address (a placeholder), which rows apply, the
// model: "required" (in every request), "optional" (the provider picks its
// own) or absent (none), whether the provider lists its models, and where
// it names its models when it has no list.
const KINDS = {
  "openai-compatible": {url: true, model: true, modelList: true},
  "elevenlabs": {url: "https://api.elevenlabs.io", model: "optional", modelList: true, key: true},
  "azure": {url: "From the region", key: true},
  "google": {url: "https://texttospeech.googleapis.com", key: true},
  "gemini": {url: "https://generativelanguage.googleapis.com", model: "required", modelList: true, key: true},
  "cartesia": {url: "https://api.cartesia.ai", model: "required", key: true,
               modelPage: "https://docs.cartesia.ai"},
  "deepgram": {url: "https://api.deepgram.com", key: true},
};
// Kinds the page never adds or edits: a program on this PC is set up only
// locally (sonara.exe engines add, or engines.json); the runtime refuses it
// over the protocol (E_FORBIDDEN).
const LOCAL_ONLY_KINDS = ["command"];
const PRESET_URLS = Object.values(PRESETS).map(p => p.url).filter(Boolean);
// The options of each kind that get their own field; the rest go to "Other options".
// The placeholder shows an example or what empty means; no helper text (#237).
const KIND_FIELDS = {
  "openai-compatible": [
    {key: "instructions", label: "Instructions", placeholder: "How to speak, for models that take it"},
  ],
  "elevenlabs": [
    {key: "output_format", label: "Audio quality", type: "select", choices: [["", "Default (24 kHz)"], ["pcm_16000", "16 kHz"], ["pcm_22050", "22 kHz"], ["pcm_24000", "24 kHz"], ["pcm_44100", "44.1 kHz (Pro plans)"]]},
    {key: "language_code", label: "Language", placeholder: "en"},
  ],
  "azure": [
    {key: "region", label: "Region", placeholder: "westeurope"},
    {key: "lang", label: "Language", placeholder: "The voice's own"},
  ],
  "google": [
    {key: "language_code", label: "Language", placeholder: "The voice's own"},
    {key: "user_project", label: "Billing project", placeholder: "Google Cloud project id"},
  ],
  "gemini": [
    {key: "language_code", label: "Language", placeholder: "From the text"},
    {key: "style", label: "Style", placeholder: "calm and warm"},
  ],
  "cartesia": [
    {key: "language", label: "Language", placeholder: "en"},
    {key: "api_version", label: "API version", placeholder: "Default"},
  ],
  "deepgram": [],
};
const REASONS = {
  no_key: "no key", auth: "the key was refused", quota: "out of credit", rate_limited: "busy",
  network: "cannot be reached", timeout: "cannot be reached", server: "has a server problem",
  bad_voice: "does not know this voice", bad_config: "its settings do not work",
  format: "sent audio Sonara cannot play",
};
const TEST_REASONS = {
  no_key: "It has no key", auth: "The provider refused the key", quota: "The account is out of credit",
  rate_limited: "The provider is busy", network: "It cannot be reached", timeout: "It did not answer in time",
  server: "It has a server problem", bad_voice: "It does not know this voice",
  bad_config: "Its settings do not work", format: "It sent audio Sonara cannot play",
};

let lastPreset = "";      // the server picked before the current one (the address follows it)
let editing = null;       // the id of the profile the form edits, or null for a new one
const testResults = {};   // id -> {ok, text}, shown under the profile

function engineName(id) {
  // A profile first: off macOS, "macos" may be a user's profile id.
  const p = engineData && engineData.engines.find(e => e.id === id);
  if (p) return p.label ? p.label : id;
  return ENGINE_NAMES[id] || id;
}
function kindText(v) {
  if (v.kind === "openai-compatible") {
    const pr = PRESETS[(v.options || {}).preset || "generic"];
    return pr ? pr.name : v.kind;
  }
  return KIND_NAMES[v.kind] || v.kind;
}
function whereText(v) {
  if (v.kind === "command") return "Runs " + String(v.sends_text_to || "").replace(/^program /, "") + " on this PC";
  if (v.local) return "Runs on this PC";
  return v.sends_text_to ? "Sends text to " + v.sends_text_to : "";
}
function keyText(v) {
  const ref = v.key_ref || "";
  if (ref === "none") return "No key needed";
  if (ref.startsWith("env:")) return "Key from " + ref.slice(4) + (v.key_present ? "" : " (not set)");
  return v.key_present ? "Key saved" : "No key";
}
// What a profile still needs the user to pick (#235): "a model", "a voice".
function missingText(v) {
  const m = (v.missing || []).map(x => "a " + x);
  return m.length ? "Choose " + m.join(" and ") : "";
}
function statusOf(v) {
  if (v.supported === false) return {bad: true, text: "Needs a newer Sonara"};
  if (v.error) return {bad: true, text: v.error};
  const pick = missingText(v);
  if (pick) {
    const fb = v.status && v.status.fallback;
    return {bad: true, text: pick + " (Edit)." + (fb ? " " + engineName(fb).replace(" (built in)", "") + " reads meanwhile." : "")};
  }
  const st = v.status;
  if (!st) return {bad: false, text: ""};
  const needsKey = v.key_ref && v.key_ref !== "none" && !v.key_present;
  if (st.ready && needsKey) return {bad: true, text: "Needs a key before it can read"};
  if (st.ready) return {ok: true, text: "Ready"};
  let t = (st.reason && REASONS[st.reason]) || st.message || st.status;
  t = t.charAt(0).toUpperCase() + t.slice(1);
  if (st.fallback) t += ". " + engineName(st.fallback).replace(" (built in)", "") + " reads meanwhile.";
  return {bad: true, text: t};
}

// Pronunciations (#294): the user's words, each with a remove button.
let pronSig = null;
function renderPronunciations(list) {
  const sig = JSON.stringify(list);
  if (sig === pronSig) return;
  pronSig = sig;
  const ul = $("pron-list");
  // Keep the keyboard where it was: on the next Remove, else the word field.
  const ae = document.activeElement;
  const was = ae && ul.contains(ae) ? [...ul.querySelectorAll("button")].indexOf(ae) : -1;
  ul.replaceChildren();
  if (!list.length) {
    ul.append(el("li", "empty", "None yet. Add a word and how to say it."));
  }
  list.forEach((p, i) => {
    const li = el("li");
    li.append(el("span", "w", p.word), el("span", "s", p.say),
      actionButton("ghost", "Remove", "Remove " + p.word, () =>
        change("pronunciations", list.filter((_, j) => j !== i), "Pronunciations")));
    ul.append(li);
  });
  if (was >= 0) {
    const buttons = ul.querySelectorAll("button");
    (buttons[Math.min(was, buttons.length - 1)] || $("pron-word")).focus();
  }
}
async function addPronunciation() {
  const word = $("pron-word").value.trim(), say = $("pron-say").value.trim();
  if (!word || !say) {
    showState("Type a word and how to say it", true);
    return;
  }
  const list = (state.pronunciations || []).filter(p => p.word !== word).concat([{word, say}]);
  if (await change("pronunciations", list, "Pronunciations") !== undefined) {
    $("pron-word").value = "";
    $("pron-say").value = "";
    $("pron-word").focus();
  }
}

// Other computers whose sessions are read here (protocol 1.19), each with
// how its link does and a remove button.
const LINK_TEXT = {connecting: "Connecting", connected: "Connected", waiting: "Connected", failed: "Not connected"};
let remoteSig = null;
function renderRemotes(hosts, links) {
  const rows = hosts.map(host => {
    const l = links.find(x => x.host === host) || {status: "connecting"};
    return [host, (LINK_TEXT[l.status] || l.status) + (l.message ? ": " + l.message : "")];
  });
  const sig = JSON.stringify(rows);
  if (sig === remoteSig) return;
  remoteSig = sig;
  const ul = $("remote-list");
  // Keep the keyboard where it was: on the next Remove, else the name field.
  const ae = document.activeElement;
  const was = ae && ul.contains(ae) ? [...ul.querySelectorAll("button")].indexOf(ae) : -1;
  ul.replaceChildren();
  if (!rows.length) {
    ul.append(el("li", "empty", "None yet. Add the SSH name of a computer whose sessions you use from here."));
  }
  rows.forEach(([host, text]) => {
    const li = el("li");
    li.append(el("span", "w", host), el("span", "s", text),
      actionButton("ghost", "Remove", "Remove " + host, () =>
        change("remote_hosts", hosts.filter(h => h !== host), "Other computers")));
    ul.append(li);
  });
  if (was >= 0) {
    const buttons = ul.querySelectorAll("button");
    (buttons[Math.min(was, buttons.length - 1)] || $("remote-host")).focus();
  }
}
async function addRemote() {
  const host = $("remote-host").value.trim();
  if (!host) {
    showState("Type the SSH name of the computer", true);
    return;
  }
  const list = (state.remote_hosts || []).filter(h => h !== host).concat([host]);
  if (await change("remote_hosts", list, "Other computers") !== undefined) {
    $("remote-host").value = "";
    $("remote-host").focus();
  }
}

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
}
function actionButton(cls, text, label, onClick) {
  const b = el("button", "btn " + cls, text);
  b.type = "button";
  b.setAttribute("aria-label", label);
  b.addEventListener("click", onClick);
  return b;
}

function buildEngineRow(v) {
  const name = v.label || v.id;
  const current = v.id === state.engine;
  const row = el("div", "eng-row");
  row.setAttribute("role", "listitem");
  row.dataset.engine = v.id;
  // The monogram: the label's first letter (or first two digits).
  const word = (name.match(/[A-Za-z0-9]+/) || ["?"])[0];
  const logo = el("div", "logo", /^[0-9]/.test(word) ? word.slice(0, 2) : word[0].toUpperCase());
  logo.setAttribute("aria-hidden", "true");
  row.appendChild(logo);
  const copy = el("div", "m");
  const title = el("div", "eng-name", name);
  if (current) title.appendChild(el("span", "badge", "In use"));
  const meta = el("div", "eng-meta");
  for (const t of [kindText(v), whereText(v), keyText(v)]) if (t) meta.appendChild(el("span", null, t));
  copy.append(title, meta);
  const st = statusOf(v);
  if (st.text) {
    const line = el("div", "eng-state" + (st.bad ? " bad" : st.ok ? " ok" : ""));
    line.append(el("i", "dot"), el("span", null, st.text));
    line.firstChild.setAttribute("aria-hidden", "true");
    copy.appendChild(line);
  }
  const res = testResults[v.id];
  const out = el("div", "engine-result" + (res && !res.ok ? " bad" : ""), res ? res.text : "");
  out.setAttribute("aria-live", "polite");
  copy.appendChild(out);
  const actions = el("div", "eng-actions");
  const use = actionButton("engine-use", "Use", "Use " + name, () => useEngine(v.id, name));
  use.hidden = current || v.supported === false;
  const test = actionButton("engine-test", "Test", "Test " + name, e => testEngine(v.id, e.currentTarget));
  test.hidden = v.supported === false;
  actions.append(use, test);
  if (LOCAL_ONLY_KINDS.includes(v.kind)) {
    // No Edit: a program on this PC is changed where it was set up.
    const local = el("div", "eng-local", "Edit with ");
    local.append(el("code", null, "sonara.exe engines add"), document.createTextNode(" or engines.json"));
    copy.insertBefore(local, out);
  } else {
    actions.appendChild(actionButton("engine-edit", "Edit", "Edit " + name, () => openForm(v)));
  }
  actions.appendChild(actionButton("engine-remove danger", "Remove", "Remove " + name, () => removeEngine(v)));
  row.append(copy, actions);
  return row;
}

let enginesSig = "";
function renderEngines() {
  const list = engineData ? engineData.engines : [];
  $("engines-empty").hidden = list.length > 0;
  const sig = JSON.stringify([list, state.engine, testResults]);
  if (sig === enginesSig) return;
  const rows = $("profile-rows");
  const ae = document.activeElement;
  const was = ae && rows.contains(ae) ? ae.closest(".eng-row") : null;
  const at = was ? [...rows.children].indexOf(was) : -1;
  enginesSig = sig;
  rows.textContent = "";
  for (const v of list) rows.appendChild(buildEngineRow(v));
  if (was) {
    // Keep the keyboard where it was: the same button, else the first of the
    // engine's row, else of the row now in its place, else Add.
    const own = [...rows.children].find(r => r.dataset.engine === was.dataset.engine);
    const row = own || rows.children[Math.min(at, rows.children.length - 1)];
    const buttons = row ? [...row.querySelectorAll("button")].filter(b => !b.hidden) : [];
    const same = own && buttons.find(b => b.className === ae.className);
    (same || buttons[0] || $("engine-new")).focus();
  }
}

async function loadEngines() {
  try { engineData = await call("engine_list", {}); } catch (e) { return; }
  render();
}

async function useEngine(id, name) {
  const v = await change("engine", id, "Voice engine");
  if (v !== undefined) {
    announce(name + " reads from the next sentence.");
    await loadVoicesFor(id);
    $("voice-select").dataset.sig = "";
    loadEngines();
  }
}

async function testEngine(id, btn) {
  if (btn.getAttribute("aria-busy") === "true") return;
  btn.setAttribute("aria-busy", "true");
  btn.textContent = "Testing…";
  try {
    const r = await call("engine_test", {engine: id, play: true});
    const secs = (r.duration_ms / 1000).toFixed(1);
    testResults[id] = {ok: true, text: "Spoke in " + r.ms + " ms (" + secs + " s of speech, voice " + r.voice + ")."};
  } catch (e) {
    const why = e.reason && TEST_REASONS[e.reason];
    const msg = e instanceof ApiError ? e.message : "Could not reach the runtime";
    testResults[id] = {ok: false, text: why ? why + ". " + msg : msg};
  } finally {
    btn.removeAttribute("aria-busy");
    btn.textContent = "Test";
  }
  announce(testResults[id].text);
  enginesSig = "";
  loadEngines();
}

async function removeEngine(v) {
  const name = v.label || v.id;
  const keyNote = (v.key_ref === "credman" || v.key_ref === "keychain") && v.key_present ? " Its saved key is deleted too." : "";
  if (!confirm("Remove " + name + "?" + keyNote)) return;
  try {
    const r = await call("engine_remove", {engine: v.id});
    mutationSeq++;
    state.engine = r.engine;
    delete testResults[v.id];
    delete profileVoices[v.id];
    if (editing === v.id) closeForm();
    showState(name + " removed");
  } catch (e) {
    showState(e instanceof ApiError ? e.message : "Could not reach the runtime", true);
  }
  loadEngines();
}

// ---- the add/edit form ---------------------------------------------------
// What the form calls each provider: the label a new engine starts with.
const PROVIDER_NAMES = {elevenlabs: "ElevenLabs", azure: "Azure Speech", google: "Google Text-to-Speech",
                        gemini: "Gemini", cartesia: "Cartesia", deepgram: "Deepgram"};
const RESERVED_IDS = ["kokoro", "onecore", "fake"];
const ID_RE = /^[a-z0-9][a-z0-9_-]{0,31}$/;
// Fields whose change can change the voice and model lists (they load
// before a save). Not the address or the region: a key must never go to a
// half-typed host, so those two load the lists on change, once complete.
const VOICE_INPUTS = ["ef-key", "ef-keyenv", "ef-model"];
const formState = {
  auto: {label: true, id: true},   // the label and ID still follow the provider
  dirty: false,                    // changed since it was opened or saved
  busy: false,
  voicesSeq: 0,
  voicesTimer: null,
  voicesNote: "",                  // the last voice-list result announced
  modelsSeq: 0,
  modelsNote: "",                  // the last model-list result announced
};

function optionText(v) { return v == null ? "" : Array.isArray(v) ? v.join("\n") : String(v); }

function providerName() {
  const kind = $("ef-kind").value;
  if (kind === "openai-compatible") {
    const preset = $("ef-preset").value;
    return preset === "generic" ? "Speech server" : (PRESETS[preset] || {}).name || "Speech server";
  }
  return PROVIDER_NAMES[kind] || KIND_NAMES[kind] || kind;
}

// "ElevenLabs'" and "OpenAI's".
function possessive(name) { return name + (/s$/i.test(name) ? "'" : "'s"); }

// The ID made from a label: lowercase, a-z 0-9 - _ only, unique.
function slugify(text) {
  let s = String(text || "").toLowerCase().normalize("NFKD").replace(/[̀-ͯ]/g, "")
    .replace(/[\s./\\:]+/g, "-").replace(/[^a-z0-9_-]/g, "")
    .replace(/[-_]{2,}/g, m => m[0]).replace(/^[-_]+|[-_]+$/g, "");
  if (!s) s = "engine";
  if (RESERVED_IDS.includes(s) || s.startsWith("sonara")) s = "my-" + s;
  return s.slice(0, 32).replace(/[-_]+$/, "");
}
function uniqueId(base) {
  const taken = new Set(engineData ? engineData.engines.map(e => e.id) : []);
  if (!taken.has(base)) return base;
  for (let n = 2; ; n++) {
    const suffix = "-" + n;
    const id = base.slice(0, 32 - suffix.length).replace(/[-_]+$/, "") + suffix;
    if (!taken.has(id)) return id;
  }
}
function syncAutoId() {
  if (editing || !formState.auto.id) return;
  $("ef-id").value = uniqueId(slugify($("ef-label").value.trim() || providerName()));
}

function buildKindFields(kind, options) {
  const box = $("ef-kind-fields");
  box.textContent = "";
  for (const f of KIND_FIELDS[kind] || []) {
    const row = el("div", "f");
    const lab = el("label", null, f.label);
    lab.htmlFor = "ef-opt-" + f.key;
    const ctl = el("div", "control");
    let input;
    if (f.type === "select") {
      input = el("select");
      for (const [value, text] of f.choices) {
        const o = el("option", null, text);
        o.value = value;
        input.appendChild(o);
      }
    } else if (f.type === "lines") {
      input = el("textarea", "fld");
      input.spellcheck = false;
    } else {
      input = el("input", "fld");
      input.type = f.type === "number" ? "number" : "text";
      if (f.type === "number") {
        input.inputMode = "numeric";
        for (const k of ["min", "max", "step"]) if (f[k] != null) input[k] = f[k];
      }
      input.autocomplete = "off";
      input.spellcheck = false;
    }
    if (f.placeholder && f.type !== "select") input.placeholder = f.placeholder;
    input.id = "ef-opt-" + f.key;
    const value = optionText(options[f.key]);
    if (f.type === "select" && value && !f.choices.some(c => c[0] === value)) {
      // A value set elsewhere (the CLI, for example) stays through an edit.
      const o = el("option", null, value);
      o.value = value;
      input.appendChild(o);
    }
    input.value = value;
    ctl.appendChild(input);
    row.append(lab, ctl);
    box.appendChild(row);
  }
}

function keyDefault(kind, preset) {
  if (kind === "openai-compatible") return (PRESETS[preset] || {}).key ? "credman" : "none";
  return "credman";
}

// ---- what is required now -------------------------------------------------
function needsKey() {
  const kind = $("ef-kind").value;
  return kind === "openai-compatible" ? !!(PRESETS[$("ef-preset").value] || {}).key : !!(KINDS[kind] || {}).key;
}
function savedKey() {
  return !!(editing && engineData && (engineData.engines.find(e => e.id === editing) || {}).key_present);
}
// A new engine needs its key; an edit may leave a missing key for later
// (its row says it needs one).
function keyRequiredNow() {
  return !editing && $("ef-keyref").value === "credman" && needsKey();
}
function urlRequired() {
  return $("ef-kind").value === "openai-compatible" && !(PRESETS[$("ef-preset").value] || {}).url;
}
// Whether the kind (or server) takes a model at all, needs one, lists them.
function takesModel() { return !!(KINDS[$("ef-kind").value] || {}).model; }
function modelRequired() {
  const kind = $("ef-kind").value;
  if (kind === "openai-compatible") return !!(PRESETS[$("ef-preset").value] || {}).modelRequired;
  return (KINDS[kind] || {}).model === "required";
}
function hasModelList() { return takesModel() && !!(KINDS[$("ef-kind").value] || {}).modelList; }
// Sonara picks no voice (#235): every engine the page adds needs one.
function voiceRequired() { return !LOCAL_ONLY_KINDS.includes($("ef-kind").value); }
// Where the provider names its voices or models, for one without a list.
function voicePage() {
  return $("ef-kind").value === "openai-compatible" ? (PRESETS[$("ef-preset").value] || {}).voicePage || "" : "";
}
function markRequired(input, on) {
  if (on) input.setAttribute("aria-required", "true");
  else input.removeAttribute("aria-required");
}
function syncRequired() {
  const env = $("ef-keyref").value === "env";
  $("ef-url-req").hidden = !urlRequired();
  markRequired($("ef-url"), urlRequired());
  $("ef-model-req").hidden = !modelRequired();
  markRequired($("ef-model-select"), modelRequired());
  markRequired($("ef-model"), modelRequired());
  $("ef-key-req").hidden = !(keyRequiredNow() || env);
  markRequired($("ef-key"), keyRequiredNow());
  markRequired($("ef-keyenv"), env);
  $("ef-voice-req").hidden = !voiceRequired();
  markRequired($("ef-voice"), voiceRequired());
  markRequired($("ef-voice-other"), voiceRequired());
}

function syncFormRows(prevPreset) {
  const kind = $("ef-kind").value;
  const k = KINDS[kind] || {};
  const preset = $("ef-preset").value;
  const pr = PRESETS[preset] || {};
  $("ef-preset-row").hidden = kind !== "openai-compatible";
  $("ef-url-row").hidden = !k.url;
  $("ef-model-row").hidden = !k.model;
  if (kind === "openai-compatible") {
    // The address follows the server picked, unless the user typed one.
    // When editing, empty means the preset's own address.
    const url = $("ef-url");
    const old = (PRESETS[prevPreset] || {}).url || "";
    if ((old && url.value === old) || (!editing && url.value === "")) url.value = editing ? "" : pr.url || "";
    url.placeholder = pr.url || "http://127.0.0.1:8000/v1";
  } else {
    $("ef-url").placeholder = typeof k.url === "string" ? k.url : "";
  }
  syncSendMode();
  syncKeyRow();
}

function syncKeyRow() {
  const ref = $("ef-keyref").value;
  $("ef-key").hidden = ref !== "credman";
  $("ef-keyenv").hidden = ref !== "env";
  // What the key field holds says itself in its placeholder (#237: no
  // helper text): an edit keeps the saved key while the field is empty.
  const saved = savedKey();
  $("ef-key").placeholder = editing && saved ? "Saved key kept"
    : $("ef-kind").value === "gemini" ? "Paste the key from aistudio.google.com"
    : needsKey() ? "Paste the key" : "Only if the server asks for one";
  $("ef-keyenv").placeholder = "NAME_API_KEY";
  syncRequired();
}

// ---- send to the engine (#235) ----------------------------------------------
// The runtime's default: a sentence at a time for a server on this PC (an
// OpenAI-compatible one at a loopback address), a whole message for the
// cloud. The page shows it preselected and sends send_mode only once the
// user picks one (or the profile already had one).
function loopbackUrl(u) {
  return /^https?:\/\/(127\.[0-9.]+|localhost|\[::1\])(:[0-9]+)?(\/|$)/i.test(u || "");
}
function defaultSendMode() {
  const kind = $("ef-kind").value;
  if (kind !== "openai-compatible") return "message";
  const url = $("ef-url").value.trim() || (PRESETS[$("ef-preset").value] || {}).url || "";
  return loopbackUrl(url) ? "sentence" : "message";
}
function sendMode() { return formState.sendMode || defaultSendMode(); }
function syncSendMode() {
  const mode = sendMode();
  setSegments("ef-send", mode);
  // The options of a full message (#235): a streamed answer's wait for
  // audio (Gemini streams in both modes) and the split limit.
  const kind = $("ef-kind").value;
  $("ef-first-audio-row").hidden = mode !== "message" && kind !== "gemini";
  $("ef-chunk-row").hidden = mode !== "message";
  $("ef-chunk").placeholder = kind === "gemini" ? "2000" : "Default";
}
wireSegments("ef-send", v => {
  formState.sendMode = v;
  syncSendMode();
  markDirty();
});

// ---- the voice and model lists, before and after a save (#235) ------------
// One "list or Other id" select. opts are [value, text] without the "Other"
// entry. The typed-id field is set from `current` unless the user is typing.
function fillIdSelect(sel, other, opts, current, otherText) {
  // A list that arrives while the user is typing another id keeps it open.
  const typing = sel.value === "__other" && !current;
  sel.textContent = "";
  for (const [value, text] of opts.concat([["__other", otherText]])) {
    const o = el("option", null, text);
    o.value = value;
    sel.appendChild(o);
  }
  const listed = !current || opts.some(o => o[0] === current);
  sel.value = typing ? "__other" : !current ? "" : listed ? current : "__other";
  // A typed id is never wiped by a list that arrives meanwhile.
  if (!typing) other.value = listed ? "" : current;
}

function fillVoiceSelect(list, current) {
  const sel = $("ef-voice");
  const prov = providerName();
  // The provider's name on every voice, so "Adam (ElevenLabs)" is never
  // taken for a Kokoro voice of the same name. No voice is preselected.
  const opts = [["", list.length ? "Choose a voice" : "Choose a voice (none listed yet)"]];
  for (const v of list) opts.push([v.id, (v.name || v.id) + " (" + prov + ")"]);
  fillIdSelect(sel, $("ef-voice-other"), opts, current, "Other voice id…");
  $("ef-voice-other").hidden = sel.value !== "__other";
}

function fillModelSelect(list, current) {
  const sel = $("ef-model-select");
  const text = $("ef-model");
  // A provider with no model list: the model is typed.
  const listed = hasModelList();
  sel.hidden = !listed;
  const opts = [["", modelRequired()
    ? (list.length ? "Choose a model" : "Choose a model (none listed yet)")
    : possessive(providerName()) + " own choice"]];
  for (const m of list) opts.push([m.id, m.name && m.name !== m.id ? m.name + " (" + m.id + ")" : m.id]);
  const typed = text.value;
  fillIdSelect(sel, text, opts, current, "Other model id…");
  if (!listed) {
    text.hidden = false;
    text.value = current || typed;
  } else {
    text.hidden = sel.value !== "__other";
  }
  // The label points at the visible control.
  document.querySelector('label[for^="ef-model"]').htmlFor = listed ? "ef-model-select" : "ef-model";
}

function chosenModel() {
  if (!hasModelList()) return $("ef-model").value.trim();
  const v = $("ef-model-select").value;
  return v === "__other" ? $("ef-model").value.trim() : v;
}

function modelsNote(text) {
  setText("ef-model-hint", text);
  if (text !== formState.modelsNote) { formState.modelsNote = text; announce(text); }
}

// The provider's models for the message `msg` (engine_models with the saved
// engine, or the form's draft profile and typed key), or the hint `wait`.
async function loadFormModels(msg, wait) {
  const seq = ++formState.modelsSeq;
  $("ef-model-row").hidden = !takesModel();
  if (!takesModel()) return;
  const prov = providerName();
  if (!hasModelList()) {
    const page = (KINDS[$("ef-kind").value] || {}).modelPage;
    fillModelSelect([], chosenModel());
    setText("ef-model-hint", "Type the model id from " + (page || possessive(prov) + " documentation") + ".");
    return;
  }
  if (wait || !msg) {
    fillModelSelect([], chosenModel());
    setText("ef-model-hint", (wait || "").replace("voices", "models"));
    return;
  }
  setText("ef-model-hint", "Fetching " + possessive(prov) + " models…");
  try {
    const r = await call("engine_models", Object.assign({}, msg, msg.engine ? {refresh: true} : {}));
    if (seq !== formState.modelsSeq) return;
    fillModelSelect(r.models, chosenModel());
    modelsNote(r.error
      ? "Could not fetch the models: " + r.error.message
      : r.models.length ? r.models.length + (r.models.length === 1 ? " model" : " models") + " from " + prov + "."
      : "It lists no models. Choose Other model id.");
  } catch (e) {
    if (seq !== formState.modelsSeq) return;
    modelsNote(e instanceof ApiError ? "Could not fetch the models: " + e.message : "Could not reach the runtime.");
  }
}

function chosenVoice() {
  const v = $("ef-voice").value;
  return v === "__other" ? $("ef-voice-other").value.trim() : v;
}

// A whole http(s) address with a host: only then may a key go to it.
function completeUrl(text) {
  try {
    const u = new URL(text);
    return (u.protocol === "https:" || u.protocol === "http:") && !!u.hostname;
  } catch (e) { return false; }
}

// The voice hint is not a live region (it changes while typing); its final
// word is announced once, and only when it is new.
function voicesNote(text) {
  setText("ef-voice-hint", text);
  if (text !== formState.voicesNote) { formState.voicesNote = text; announce(text); }
}

function scheduleVoices() {
  clearTimeout(formState.voicesTimer);
  formState.voicesTimer = setTimeout(loadFormVoices, 450);
}

// The engine's voices: of the saved profile when editing (and no new key
// is typed), else of the form as it is now (protocol 1.4 `voices` with
// `profile`, nothing saved), so a voice id is never needed up front.
async function loadFormVoices() {
  clearTimeout(formState.voicesTimer);
  const seq = ++formState.voicesSeq;
  const kind = $("ef-kind").value;
  const ref = $("ef-keyref").value;
  const key = $("ef-key").value.trim();
  const prov = providerName();
  let msg;
  let wait = "";
  if (editing && !(ref === "credman" && key)) {
    msg = {engine: editing, refresh: true};
  } else if (kind !== "openai-compatible" && ref === "credman" && !key) {
    wait = "Enter the API key to list " + possessive(prov) + " voices.";
  } else if (ref === "env" && !$("ef-keyenv").value.trim()) {
    wait = "Name the environment variable to list " + possessive(prov) + " voices.";
  } else if (kind === "azure" && !$("ef-url").value.trim() && !(($("ef-opt-region") || {}).value || "").trim()) {
    wait = "Enter the region to list the voices.";
  } else if (urlRequired() && !$("ef-url").value.trim()) {
    wait = "Enter the server's address to list its voices.";
  } else if ($("ef-url").value.trim() && !completeUrl($("ef-url").value.trim())) {
    wait = "Finish the address to list the voices.";
  } else {
    const p = collectProfile();
    delete p.id;
    delete p.voice;
    msg = {profile: p};
    if (ref === "credman" && key) msg.secret = key;
  }
  // The models come from the same profile and key (#235).
  loadFormModels(msg && (msg.engine ? {engine: msg.engine} : msg), wait);
  if (wait) {
    fillVoiceSelect([], chosenVoice());
    setText("ef-voice-hint", wait);
    return;
  }
  setText("ef-voice-hint", "Fetching " + possessive(prov) + " voices…");
  try {
    const r = await call("voices", msg);
    if (seq !== formState.voicesSeq) return;
    fillVoiceSelect(r.voices, chosenVoice());
    const page = voicePage();
    voicesNote(r.error
      ? "Could not fetch the voices: " + r.error.message
      : r.voices.length ? r.voices.length + (r.voices.length === 1 ? " voice" : " voices") + " from " + prov + "."
      : page ? prov + " has no voice list. Choose Other voice id; the voices are at " + page + "."
      : "It lists no voices. Choose Other voice id.");
  } catch (e) {
    if (seq !== formState.voicesSeq) return;
    voicesNote(e instanceof ApiError ? "Could not fetch the voices: " + e.message : "Could not reach the runtime.");
  }
}

// ---- errors next to their field, and the form's state ------------------------
function fieldName(input) {
  const lab = document.querySelector('#engine-form label[for="' + input.id + '"]');
  return (lab ? lab.textContent : input.getAttribute("aria-label") || input.id).replace("*", "").trim();
}
function setFieldError(input, msg) {
  const ctl = input.closest(".control");
  let n = ctl.querySelector(".field-error");
  if (!n) {
    n = el("p", "field-error");
    n.id = input.id + "-err";
    ctl.appendChild(n);
  }
  n.textContent = msg || "";
  n.hidden = !msg;
  const ids = (input.getAttribute("aria-describedby") || "").split(/\s+/).filter(x => x && x !== n.id);
  if (msg) {
    ids.unshift(n.id);
    input.setAttribute("aria-invalid", "true");
  } else {
    input.removeAttribute("aria-invalid");
  }
  if (ids.length) input.setAttribute("aria-describedby", ids.join(" "));
  else input.removeAttribute("aria-describedby");
}
function showErrors(errors, summary) {
  document.querySelectorAll("#engine-form [aria-invalid]").forEach(n => setFieldError(n, ""));
  document.querySelectorAll("#engine-form .field-error").forEach(n => { n.textContent = ""; n.hidden = true; });
  for (const [input, msg] of errors) setFieldError(input, msg);
  setText("ef-error", summary || "");
  if (errors.length) {
    const first = errors[0][0];
    const more = first.closest("details");
    if (more) more.open = true;
    first.focus();
  }
}
// Kept for callers of the older form: one message, on one field or none.
function setFormError(msg, field) {
  showErrors(field ? [[field, msg]] : [], msg);
}
function setFormStatus(text, cls) {
  const n = $("ef-status");
  n.className = "form-status" + (cls ? " " + cls : "");
  setText("ef-status", text || "");
}

function syncSaveState() {
  const saved = !!editing && !formState.dirty;
  $("ef-save").classList.toggle("is-saved", saved);
  setText("ef-save-text", formState.busy ? "Saving…" : saved ? "Saved" : editing ? "Save changes" : "Save engine");
  const badge = $("ef-badge");
  badge.className = "badge " + (saved ? "ok" : editing ? "dirty" : "quiet");
  setText("ef-badge", saved ? "Saved" : editing ? "Unsaved changes" : "Not saved yet");
  // Test always uses the saved engine: it waits for a save.
  const why = !editing ? "Save the engine first, then test it."
    : formState.dirty ? "Save your changes first: Test uses the saved engine." : "";
  const t = $("ef-test");
  if (why) t.setAttribute("aria-disabled", "true");
  else t.removeAttribute("aria-disabled");
  t.title = why;
  setText("ef-test-why", why);
}

function markDirty() {
  if (formState.dirty || $("engine-form").hidden) return;
  formState.dirty = true;
  if (editing) setFormStatus("Unsaved changes. Save to use them.", "dirty");
  syncSaveState();
}

function validate() {
  const errs = [];
  if (!$("ef-label").value.trim()) errs.push([$("ef-label"), "Give the engine a label, such as " + providerName() + "."]);
  if (!editing) {
    const id = $("ef-id").value.trim();
    if (!id) errs.push([$("ef-id"), "Give the engine an ID."]);
    else if (!ID_RE.test(id)) errs.push([$("ef-id"), "Use only a to z, 0 to 9, - and _, starting with a letter or digit."]);
    else if (RESERVED_IDS.includes(id) || id.startsWith("sonara")) errs.push([$("ef-id"), "This ID belongs to Sonara itself. Pick another one."]);
    else if (engineData && engineData.engines.some(e => e.id === id)) errs.push([$("ef-id"), "Another engine has this ID. Pick another one."]);
  }
  if (!$("ef-url-row").hidden) {
    const url = $("ef-url").value.trim();
    if (!url && urlRequired()) errs.push([$("ef-url"), "Enter the server's address, such as http://127.0.0.1:8000/v1."]);
    else if (url && !/^https?:\/\/[^\s/]+/i.test(url)) errs.push([$("ef-url"), "Start the address with https://, or http:// for a server on this PC."]);
  }
  const ref = $("ef-keyref").value;
  if (ref === "credman" && keyRequiredNow() && !$("ef-key").value.trim()) errs.push([$("ef-key"), "Paste the API key from " + possessive(providerName()) + " site."]);
  if (ref === "env" && !$("ef-keyenv").value.trim()) errs.push([$("ef-keyenv"), "Name the environment variable that holds the key."]);
  if (takesModel() && modelRequired() && !chosenModel()) {
    errs.push([hasModelList() && $("ef-model-select").value !== "__other" ? $("ef-model-select") : $("ef-model"),
      hasModelList() ? "Choose a model, or choose Other model id and enter one." : "Enter the model id."]);
  }
  if (voiceRequired() && !chosenVoice()) {
    errs.push([$("ef-voice").value === "__other" ? $("ef-voice-other") : $("ef-voice"), "Pick a voice, or choose Other voice id and enter one."]);
  }
  const raw = $("ef-options").value.trim();
  if (raw) {
    let o = null;
    try { o = JSON.parse(raw); } catch (e) {}
    if (!o || typeof o !== "object" || Array.isArray(o)) errs.push([$("ef-options"), "Other options must be a JSON object, such as {\"allow_http\": true}."]);
  }
  return errs;
}

// The field a runtime refusal is about, to show it there too.
function fieldForMessage(msg) {
  const m = msg.toLowerCase();
  const rules = [[/engine id|'id'|built-in engine|exists; send replace/, "ef-id"], [/voice/, "ef-voice"],
                 [/environment variable|key_ref/, "ef-keyenv"], [/\bkey\b|secret/, "ef-key"],
                 [/'url'|address|\burl\b/, "ef-url"], [/model/, "ef-model-select"], [/label/, "ef-label"],
                 [/region/, "ef-opt-region"], [/timeout_ms/, "ef-timeout"], [/prefetch/, "ef-prefetch"],
                 [/first_audio_ms/, "ef-first-audio"], [/chunk_chars/, "ef-chunk"],
                 [/option/, "ef-options"]];
  for (const [re, id] of rules) {
    let n = $(id);
    if (!re.test(m) || !n || n.hidden || n.closest("[hidden]")) continue;
    if (id === "ef-voice" && n.value === "__other") n = $("ef-voice-other");
    if (id === "ef-model-select" && (n.hidden || n.value === "__other")) n = $("ef-model");
    if (n.disabled) continue;
    return n;
  }
  return null;
}

function openForm(v) {
  cancelCapture();
  if (v && LOCAL_ONLY_KINDS.includes(v.kind)) return;
  editing = v ? v.id : null;
  formState.auto = {label: !v, id: !v};
  formState.dirty = false;
  formState.busy = false;
  const opts = Object.assign({}, (v && v.options) || {});
  const kinds = (engineData ? engineData.kinds : Object.keys(KINDS)).filter(k => !LOCAL_ONLY_KINDS.includes(k));
  const presets = engineData ? engineData.presets : Object.keys(PRESETS);
  fillSelect($("ef-kind"), kinds.map(k => [k, KIND_NAMES[k] || k]), v ? v.kind : "openai-compatible");
  $("ef-kind").value = v ? v.kind : "openai-compatible";
  fillSelect($("ef-preset"), presets.map(p => [p, (PRESETS[p] || {}).name || p]), opts.preset || (v ? "generic" : "openai"));
  $("ef-preset").value = opts.preset || (v ? "generic" : "openai");
  $("ef-id").value = v ? v.id : "";
  $("ef-id").disabled = !!v;
  $("ef-label").value = v ? v.label || v.id : providerName();
  syncAutoId();
  // Only what the profile sets itself: the defaults (a preset's address, an
  // Azure region's endpoint) stay defaults through an edit.
  const ex = v ? (v.explicit || v) : {};
  formState.sendMode = ex.send_mode || null;
  $("ef-url").value = ex.url || "";
  $("ef-model").value = "";
  $("ef-key").value = "";
  // "keychain" (macOS) is the same saved key as "credman", which the form sends.
  const ref = v ? (v.key_ref === "keychain" ? "credman" : v.key_ref || "credman") : keyDefault("openai-compatible", "openai");
  $("ef-keyref").value = ref.startsWith("env:") ? "env" : ref;
  $("ef-keyenv").value = ref.startsWith("env:") ? ref.slice(4) : "";
  $("ef-timeout").value = optionText(opts.timeout_ms);
  $("ef-prefetch").value = optionText(opts.prefetch);
  $("ef-first-audio").value = optionText(opts.first_audio_ms);
  $("ef-chunk").value = optionText(opts.chunk_chars);
  for (const k of ["preset", "timeout_ms", "prefetch", "first_audio_ms", "chunk_chars"].concat((KIND_FIELDS[v ? v.kind : ""] || []).map(f => f.key))) delete opts[k];
  $("ef-options").value = Object.keys(opts).length ? JSON.stringify(opts, null, 2) : "";
  buildKindFields($("ef-kind").value, (v && v.options) || {});
  lastPreset = $("ef-preset").value;
  syncFormRows(lastPreset);
  $("ef-voice").value = "";
  fillVoiceSelect([], ex.voice || "");
  $("ef-model-select").value = "";
  fillModelSelect([], ex.model || "");
  setText("ef-title", v ? "Edit " + (v.label || v.id) : "Add an engine");
  showErrors([], "");
  setFormStatus("");
  syncSaveState();
  showDrawer();
  (v ? $("ef-label") : $("ef-kind")).focus({preventScroll: true});
  loadFormVoices();
}

// The form is a modal slide-over: the page behind it is inert while it is
// open, Tab stays inside, Escape and the scrim close it, and focus goes
// back to what opened it.
let formOpener = null;
function showDrawer() {
  const form = $("engine-form"), scrim = $("ef-scrim");
  if (form.hidden) {
    const ae = document.activeElement;
    formOpener = ae && ae !== document.body && !form.contains(ae) ? ae : null;
    form.hidden = false;
    scrim.hidden = false;
    for (const n of [form, scrim]) { n.classList.remove("enter"); void n.offsetWidth; n.classList.add("enter"); }
    $("window").inert = true;
  }
  form.querySelector(".df").scrollTop = 0;
}
function closeForm() {
  editing = null;
  formState.dirty = false;
  clearTimeout(formState.voicesTimer);
  formState.voicesSeq++;
  $("ef-key").value = "";
  $("engine-form").hidden = true;
  $("ef-scrim").hidden = true;
  $("window").inert = false;
}
function closeFormAsked() {
  if (formState.dirty && !confirm("Close without saving your changes?")) return;
  closeForm();
  // Back to what opened the form; an opener on another page (the engine
  // dropdown) or one rebuilt since gives way to Add an engine.
  const back = formOpener && formOpener.isConnected && formOpener.offsetParent !== null ? formOpener : $("engine-new");
  formOpener = null;
  back.focus();
}
$("engine-form").addEventListener("keydown", e => {
  if (e.key !== "Tab") return;
  const f = [...$("engine-form").querySelectorAll("button, input, select, textarea, summary")]
    .filter(x => !x.disabled && x.offsetParent !== null);
  if (!f.length) return;
  const first = f[0], last = f[f.length - 1];
  if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
  else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
});
$("ef-scrim").addEventListener("click", closeFormAsked);
$("ef-x").addEventListener("click", closeFormAsked);

// The profile as the form has it now (checked by `validate`, or a draft for
// the voice list).
function collectProfile() {
  const kind = $("ef-kind").value;
  const k = KINDS[kind] || {};
  const p = {id: (editing || $("ef-id").value.trim()), kind};
  const label = $("ef-label").value.trim();
  if (label) p.label = label;
  // An address equal to the preset's own is left out, so it stays a default.
  const pr = kind === "openai-compatible" ? PRESETS[$("ef-preset").value] || {} : {};
  const url = $("ef-url").value.trim();
  if (k.url && url && url !== pr.url) p.url = url;
  // The model as chosen: never a default of Sonara's (#235).
  const model = chosenModel();
  if (k.model && model) p.model = model;
  const voice = chosenVoice();
  if (voice) p.voice = voice;
  // Only a choice is sent; the default stays the kind's (#235).
  if (formState.sendMode) p.send_mode = formState.sendMode;
  const ref = $("ef-keyref").value;
  p.key_ref = ref === "env" ? "env:" + $("ef-keyenv").value.trim() : ref;
  let options = {};
  const raw = $("ef-options").value.trim();
  if (raw) {
    try { options = JSON.parse(raw); } catch (e) { options = {}; }
    if (!options || typeof options !== "object" || Array.isArray(options)) options = {};
  }
  if (kind === "openai-compatible") options.preset = $("ef-preset").value;
  for (const f of KIND_FIELDS[kind] || []) {
    const n = $("ef-opt-" + f.key);
    const val = n.value.trim();
    if (!val) continue;
    if (f.type === "number") options[f.key] = Number(val);
    else if (f.bool) options[f.key] = val === "true";
    else if (f.type === "lines") options[f.key] = n.value.split(/\r?\n/).map(x => x.trim()).filter(Boolean);
    else options[f.key] = val;
  }
  for (const [id, key] of [["ef-timeout", "timeout_ms"], ["ef-prefetch", "prefetch"],
                           ["ef-first-audio", "first_audio_ms"], ["ef-chunk", "chunk_chars"]]) {
    if ($(id).closest("[hidden]")) continue;
    const val = $(id).value.trim();
    if (val) options[key] = Number(val);
  }
  p.options = options;
  return p;
}

$("engine-form").addEventListener("submit", async e => {
  e.preventDefault();
  if (formState.busy) return;
  const errs = validate();
  if (errs.length) {
    showErrors(errs, errs.length === 1
      ? "Not saved. Check " + fieldName(errs[0][0]) + "."
      : "Not saved. Check the " + errs.length + " marked fields: " + errs.map(x => fieldName(x[0])).join(", ") + ".");
    return;
  }
  showErrors([], "");
  const profile = collectProfile();
  const msg = {engine: profile};
  if (editing) msg.replace = true;
  const key = $("ef-key").value;
  if (key && profile.key_ref === "credman") msg.secret = key;
  const btn = $("ef-save");
  formState.busy = true;
  btn.setAttribute("aria-busy", "true");
  syncSaveState();
  try {
    const r = await call("engine_add", msg);
    // The key is stored by the runtime; it never comes back into the page.
    $("ef-key").value = "";
    const wasNew = !editing;
    editing = r.engine.id;
    formState.dirty = false;
    formState.auto = {label: false, id: false};
    $("ef-id").disabled = true;
    const name = r.engine.label || r.engine.id;
    setText("ef-title", "Edit " + name);
    delete profileVoices[editing];
    await loadEngines();
    if (state.engine === editing) loadVoicesFor(editing);
    syncKeyRow();
    const where = state.engine === editing ? " It reads from the next sentence." : "";
    setFormStatus((wasNew ? name + " is saved." : "Changes to " + name + " are saved.") + where, "ok");
    showState(name + " saved");
    loadFormVoices();
  } catch (err) {
    const text = err instanceof ApiError ? err.message : "Could not reach the runtime";
    const field = err instanceof ApiError ? fieldForMessage(text) : null;
    showErrors(field ? [[field, text]] : [], "Not saved: " + text);
  } finally {
    formState.busy = false;
    btn.removeAttribute("aria-busy");
    syncSaveState();
  }
});
$("engine-form").addEventListener("input", e => {
  const t = e.target;
  if (t.getAttribute("aria-invalid") === "true") {
    setFieldError(t, "");
    if (!document.querySelector("#engine-form [aria-invalid]")) setText("ef-error", "");
  }
  if (t.id === "ef-label") {
    formState.auto.label = false;
    syncAutoId();
  } else if (t.id === "ef-id") {
    formState.auto.id = t.value === "";
  }
  // A typed model id is not a reason to fetch again; the key and the
  // variable are (the model list of LocalAI's voices aside).
  if (VOICE_INPUTS.includes(t.id) && !(t.id === "ef-model" && hasModelList())) scheduleVoices();
  markDirty();
});
$("engine-form").addEventListener("change", e => {
  markDirty();
  if (e.target.id === "ef-url" || e.target.id === "ef-opt-region") scheduleVoices();
  if (e.target.id === "ef-url") syncSendMode();
});
$("ef-id").addEventListener("change", () => {
  const id = $("ef-id").value.trim();
  if (id === "") { formState.auto.id = true; syncAutoId(); return; }
  if (!ID_RE.test(id)) setFieldError($("ef-id"), "Use only a to z, 0 to 9, - and _, starting with a letter or digit.");
});
$("ef-kind").addEventListener("change", () => {
  const kind = $("ef-kind").value;
  buildKindFields(kind, {});
  if (!editing) $("ef-keyref").value = keyDefault(kind, $("ef-preset").value);
  // A server's address never carries over to another kind: the key and the
  // text would go to the wrong host.
  if (kind !== "openai-compatible" && PRESET_URLS.includes($("ef-url").value.trim())) $("ef-url").value = "";
  lastPreset = $("ef-preset").value;
  if (formState.auto.label) { $("ef-label").value = providerName(); syncAutoId(); }
  syncFormRows("");
  $("ef-voice").value = "";
  fillVoiceSelect([], "");
  $("ef-model-select").value = "";
  $("ef-model").value = "";
  fillModelSelect([], "");
  loadFormVoices();
});
$("ef-preset").addEventListener("change", () => {
  if (!editing) $("ef-keyref").value = keyDefault("openai-compatible", $("ef-preset").value);
  syncFormRows(lastPreset);
  lastPreset = $("ef-preset").value;
  if (formState.auto.label) { $("ef-label").value = providerName(); syncAutoId(); }
  fillVoiceSelect([], chosenVoice());
  fillModelSelect([], chosenModel());
  syncRequired();
  loadFormVoices();
});
$("ef-keyref").addEventListener("change", () => { syncKeyRow(); loadFormVoices(); });
$("ef-model-select").addEventListener("change", () => {
  const other = $("ef-model-select").value === "__other";
  $("ef-model").hidden = !other;
  if ($("ef-model-select").getAttribute("aria-invalid") === "true") setFieldError($("ef-model-select"), "");
  if (other) $("ef-model").focus();
  // LocalAI lists the voices of the model chosen.
  if ($("ef-preset").value === "localai" && $("ef-kind").value === "openai-compatible") scheduleVoices();
});
$("ef-voice").addEventListener("change", () => {
  const other = $("ef-voice").value === "__other";
  $("ef-voice-other").hidden = !other;
  if ($("ef-voice").getAttribute("aria-invalid") === "true") setFieldError($("ef-voice"), "");
  if (other) $("ef-voice-other").focus();
});
$("ef-test").addEventListener("click", async () => {
  const b = $("ef-test");
  if (b.getAttribute("aria-disabled") === "true") {
    setFormStatus($("ef-test-why").textContent, editing ? "dirty" : "");
    return;
  }
  if (b.getAttribute("aria-busy") === "true" || !editing) return;
  const id = editing;
  b.setAttribute("aria-busy", "true");
  b.textContent = "Testing…";
  setFormStatus("Testing the saved engine…", "busy");
  try {
    const r = await call("engine_test", {engine: id, play: true});
    testResults[id] = {ok: true, text: "Spoke in " + r.ms + " ms (" + (r.duration_ms / 1000).toFixed(1) + " s of speech, voice " + r.voice + ")."};
    if (editing === id) setFormStatus("Test passed: the saved engine spoke in " + r.ms + " ms, voice " + r.voice + ".", "ok");
  } catch (e) {
    const why = e.reason && TEST_REASONS[e.reason];
    const msg = e instanceof ApiError ? e.message : "Could not reach the runtime";
    testResults[id] = {ok: false, text: why ? why + ". " + msg : msg};
    if (editing === id) setFormStatus("Test failed. " + testResults[id].text, "bad");
  } finally {
    b.removeAttribute("aria-busy");
    b.textContent = "Test saved engine";
  }
  enginesSig = "";
  loadEngines();
});
$("ef-cancel").addEventListener("click", closeFormAsked);
$("engine-form").addEventListener("keydown", e => {
  if (e.key === "Escape") { e.preventDefault(); closeFormAsked(); }
});
$("engine-new").addEventListener("click", () => openForm(null));
// Leaving the page with unsaved engine changes asks first.
addEventListener("beforeunload", e => {
  if (formState.dirty && !$("engine-form").hidden) e.preventDefault();
});

// ---- the engine picker on the Speech page ---------------------------------
// One plain list: the built-in engines first, then the user's own, then "Add new engine...".
const PICKER_NAMES = {kokoro: "Kokoro", onecore: "Windows voices", macos: "macOS voices"};
const ADD_ENGINE = "__add";
function pickerName(id) { return (!isProfile(id) && PICKER_NAMES[id]) || engineName(id); }
function isProfile(id) { return !!(engineData && engineData.engines.some(e => e.id === id)); }

function renderEnginePicker(enginesOn) {
  const sel = $("engine-select");
  const cur = state.engine;
  const builtin = [];
  const add = id => { if (id && !isProfile(id) && !builtin.includes(id)) builtin.push(id); };
  for (const id of (engineData && engineData.builtin) || []) if (id === cur || voices.some(v => v.engine === id)) add(id);
  voices.forEach(v => add(v.engine));
  if (cur && !isProfile(cur)) add(cur);
  const own = (engineData ? engineData.engines : [])
    .filter(v => v.supported !== false && !v.error)
    .map(v => [v.id, v.label || v.id]);
  if (cur && isProfile(cur) && !own.some(o => o[0] === cur)) own.push([cur, engineName(cur) + " (cannot read now)"]);
  const items = builtin.map(id => [id, pickerName(id)]).concat(own);
  const sig = JSON.stringify([items, cur, enginesOn]);
  if (sel.dataset.sig === sig || document.activeElement === sel) return;
  sel.dataset.sig = sig;
  sel.textContent = "";
  for (const [value, text] of items) {
    const o = el("option", null, text);
    o.value = value;
    sel.appendChild(o);
  }
  if (enginesOn) {
    const o = el("option", null, "Add new engine…");
    o.value = ADD_ENGINE;
    sel.appendChild(o);
  }
  sel.value = cur || "";
}

// The voices of an added engine (the runtime asks the provider when its
// list is old), kept for the poll.
async function loadVoicesFor(id) {
  if (!isProfile(id)) return;
  profileVoices[id] = null;
  try {
    const r = await call("voices", {engine: id});
    profileVoices[id] = r.voices;
    voices = voices.filter(v => v.engine !== id).concat(r.voices);
  } catch (e) {}
}

let switching = null;      // {id, until}: a switch the runtime has not reported yet
let pickerPending = false; // the picker shows a choice browsed with the keys, not made yet
let pickerByKey = false;   // the picker's last change came from a browsing key

async function switchEngine(id) {
  const sel = $("engine-select");
  if (id === ADD_ENGINE) {
    sel.value = state.engine || "";
    sel.dataset.sig = "";
    showPage("engines");
    openForm(null);
    return;
  }
  if (!id || id === state.engine) return;
  const name = pickerName(id);
  switching = {id, until: Date.now() + 20000};
  const v = await change("engine", id, "Voice engine", "Now reading with " + name);
  sel.dataset.sig = "";
  if (v === undefined) { switching = null; render(); return; }
  try { state.runtime = await get("runtime"); } catch (e) {}
  await loadVoicesFor(id);
  $("voice-select").dataset.sig = "";
  render();
  loadEngines();
  // The engine may take a moment to report itself; look again soon.
  if (switching) setTimeout(refresh, 600);
}

// A choice is made by a click, in the open list, or with Enter. Browsing a
// closed list with the arrow keys (which fires change in Chromium) only
// shows the choice, so arrowing past an entry never switches the engine
// or leaves the page (WCAG 3.2.2).
const BROWSE_KEYS = new Set(["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Home", "End", "PageUp", "PageDown"]);
function pickerShowPending() {
  const sel = $("engine-select");
  pickerPending = sel.value !== (state.engine || "");
  if (!pickerPending) { render(); return; }
  setText("engine-status", sel.value === ADD_ENGINE ? "Press Enter to add a new engine."
    : "Press Enter to switch to " + pickerName(sel.value) + ".");
  $("engine-status").classList.remove("busy");
  $("engine-status").parentNode.classList.remove("busy", "bad");
}
function pickerCommit() {
  const sel = $("engine-select");
  pickerByKey = false;
  pickerPending = false;
  if (sel.value !== (state.engine || "")) switchEngine(sel.value);
  else render();
}
function pickerRevert() {
  const sel = $("engine-select");
  pickerByKey = false;
  pickerPending = false;
  sel.value = state.engine || "";
  render();
}
$("engine-select").addEventListener("keydown", e => {
  if (BROWSE_KEYS.has(e.key) && !e.altKey) { pickerByKey = true; return; }
  if (e.key === "Enter") {
    e.preventDefault();
    setTimeout(pickerCommit, 0);
  } else if (e.key === "Escape" && pickerPending) {
    e.preventDefault();
    e.stopPropagation();
    pickerRevert();
  } else if (e.key === " " || e.key === "F4" || e.altKey) {
    pickerByKey = false;   // the list opens; picking in it is a choice
  }
});
$("engine-select").addEventListener("pointerdown", () => { pickerByKey = false; });
$("engine-select").addEventListener("change", () => {
  if (pickerByKey) { pickerShowPending(); return; }
  pickerCommit();
});
// Leaving the picker makes a browsed engine the choice; a browsed "Add new
// engine" is dropped, since it would leave the page.
$("engine-select").addEventListener("blur", () => {
  if (!pickerPending) { pickerByKey = false; return; }
  if ($("engine-select").value === ADD_ENGINE) pickerRevert();
  else pickerCommit();
});

// ---- wiring ---------------------------------------------------------------
$("voice-select").addEventListener("change", e => change("voice", e.target.value || null, "Voice"));
$("announce-voice-select").addEventListener("change", e => {
  const [engine, voice] = e.target.value ? e.target.value.split("	") : [];
  change("announce_voice", engine ? {engine, voice} : null, "Announce voice");
});
$("voice-preview").addEventListener("click", async () => {
  const btn = $("voice-preview");
  if (btn.getAttribute("aria-busy") === "true") return;
  btn.setAttribute("aria-busy", "true");
  try {
    const v = $("voice-select").value;
    await call("preview", v ? {voice: v} : {});
    announce("Playing a sample.");
  } catch (e) {
    showState(e instanceof ApiError ? e.message : "Could not reach the runtime", true);
  } finally {
    setTimeout(() => btn.removeAttribute("aria-busy"), 600);
  }
});
// A pause in milliseconds as seconds: "0.5 s".
function seconds(ms) { return (Number(ms) / 1000).toFixed(1) + " s"; }
for (const [id, key, out, show] of [["rate", "rate", "rate-out", v => v + " wpm"], ["volume", "volume", "volume-out", v => v + " %"],
                                    ["duck", "duck_level", "duck-out", v => v + " %"], ["codespeed", "code_speed", "codespeed-out", v => v + " %"],
                                    ["codepause", "code_pause", "codepause-out", seconds]]) {
  const el = $(id), range = SCHEMA[key];
  el.min = range.min;
  el.max = range.max;
  setVal(id, range.default);
  setText(out, show(range.default));
  el.addEventListener("input", () => { updateFill(el); setText(out, show(el.value)); });
}
$("codespeed").addEventListener("change", e => change("code_speed", Number(e.target.value), "Code reading speed"));
$("codepause").addEventListener("change", e => change("code_pause", Number(e.target.value), "Line pause"));
wireSegments("codestep-seg", v => change("code_step", v, "Step through code"));
wireSegments("questionstep-seg", v => change("question_step", v, "Step through questions"));
wireSegments("paths-seg", v => change("paths", v, "File paths"));
$("rate").addEventListener("change", e => change("rate", Number(e.target.value), "Rate"));
$("volume").addEventListener("change", e => change("volume", Number(e.target.value), "Volume"));
$("duck").addEventListener("change", e => change("duck_level", Number(e.target.value), "Duck level"));
wireSegments("audio-seg", v => change("audio_mode", v, "Audio mode"));
wireSegments("mute-seg", v => change("mute_level", Number(v), "Mute"));
wireSegments("verbosity-seg", v => change("verbosity", v, "Verbosity"));
wireSegments("background-seg", v => change("background_policy", v, "Background sessions"));
$("resultonly-switch").addEventListener("click", () => {
  const next = state.read_mode === "final" ? lastNonFinalReadMode : "final";
  change("read_mode", next, "Result only");
});
wireSegments("readmode-seg", v => change("read_mode", v, "Reading"));
wireSegments("flushscope-seg", v => change("flush_scope", v, "Flush skips"));
wireSegments("summary-seg", v => change("summaries", v === "off" ? {enabled: false} : {enabled: true, style: v}, "Summary mode"));
$("model-select").addEventListener("change", e => {
  const [command, model] = e.target.value.split("|");
  change("summaries", {command, model}, "Model");
});
$("prompt-text").addEventListener("change", function () {
  const sm = state.summaries;
  if (!sm) return;
  const style = this.dataset.style || sm.style;
  const builtIn = (sm.default_prompts || {})[style];
  const text = this.value.trim() && this.value !== builtIn ? this.value : null;
  this.dataset.sig = "";
  change("summaries", {prompts: {[style]: text}}, "Instruction");
});
$("prompt-reset").addEventListener("click", () => {
  const sm = state.summaries;
  if (!sm) return;
  $("prompt-text").dataset.sig = "";
  change("summaries", {prompts: {[sm.style]: null}}, "Instruction");
});
function numberField(id, field, lo, hi, label) {
  $(id).addEventListener("change", e => {
    const n = Number(e.target.value);
    if (!Number.isInteger(n) || n < lo || n > hi) {
      showState(label + " is " + lo + " to " + hi, true);
      e.target.setAttribute("aria-invalid", "true");
      refresh();
      return;
    }
    e.target.removeAttribute("aria-invalid");
    change("summaries", {[field]: n}, label);
  });
}
numberField("timeout", "timeout", 15, 300, "Timeout");
numberField("settle", "settle_ms", 0, 5000, "Settle time");
$("mq-minus").addEventListener("click", () => { if (state.minqueue !== undefined) change("minqueue", Math.max(SCHEMA.minqueue.min, state.minqueue - 1), "Queue size"); });
$("mq-plus").addEventListener("click", () => { if (state.minqueue !== undefined) change("minqueue", Math.min(SCHEMA.minqueue.max, state.minqueue + 1), "Queue size"); });
setText("minqueue-out", String(SCHEMA.minqueue.default));
$("announce-switch").addEventListener("click", () => change("channel_announce", state.channel_announce === "on" ? "off" : "on", "Announcements"));
$("debuglog-switch").addEventListener("click", () => change("debug_log", state.debug_log !== true, "Troubleshooting log"));
$("remote-add").addEventListener("click", addRemote);
$("remote-host").addEventListener("keydown", e => { if (e.key === "Enter") addRemote(); });
$("pron-add").addEventListener("click", addPronunciation);
$("pron-say").addEventListener("keydown", e => { if (e.key === "Enter") addPronunciation(); });

if (wantedPage && showPage(wantedPage, false, true)) wantedPage = null;
refresh();
setInterval(refresh, 3000);
