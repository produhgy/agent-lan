"use strict";

// ---- small helpers -------------------------------------------------------

const $ = (sel) => document.querySelector(sel);

function el(tag, props, ...kids) {
  const node = document.createElement(tag);
  for (const [key, val] of Object.entries(props || {})) {
    if (val == null || val === false) continue;
    if (key === "class") node.className = val;
    else if (key === "text") node.textContent = val;
    else if (key === "style") node.style.cssText = val;
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), val);
    else node.setAttribute(key, val === true ? "" : val);
  }
  for (const kid of kids.flat()) if (kid != null && kid !== false) node.append(kid);
  return node;
}

async function api(path, body) {
  let res;
  try {
    res = await fetch(path, {
      method: body === undefined ? "GET" : "POST",
      headers: { "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new Error("offline");
  }
  let data = {};
  try { data = await res.json(); } catch { /* not JSON */ }
  if (!res.ok) throw new Error(data.error || "Request failed (" + res.status + ")");
  return data;
}

const pad = (n) => String(n).padStart(2, "0");
const clock = (ts) => { const d = new Date(ts); return pad(d.getHours()) + ":" + pad(d.getMinutes()); };
const sameDay = (a, b) => new Date(a).toDateString() === new Date(b).toDateString();

function dayLabel(ts) {
  const now = Date.now();
  if (sameDay(ts, now)) return "Today";
  if (sameDay(ts, now - 86400000)) return "Yesterday";
  return new Date(ts).toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" });
}

function shortTime(ts) {
  if (!ts) return "";
  if (sameDay(ts, Date.now())) return clock(ts);
  if (sameDay(ts, Date.now() - 86400000)) return "Yesterday";
  return new Date(ts).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

function ago(ts) {
  const s = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return Math.floor(s / 60) + "m ago";
  if (s < 86400) return Math.floor(s / 3600) + "h ago";
  return Math.floor(s / 86400) + "d ago";
}

const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");

function hue(text) {
  let h = 0;
  for (const ch of text) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  return h % 360;
}

function avatar(addr, opts = {}) {
  const base = addr.split("@")[0];
  const node = el("span", {
    class: "av" + (opts.small ? " sm" : ""),
    style: "--h:" + hue(base),
    text: (base[0] || "?").toUpperCase(),
  });
  if (opts.pip !== undefined) node.append(el("i", { class: "pip" + (opts.pip ? " on" : "") }));
  return node;
}

function groupIcon() {
  return el("span", { class: "av group", text: "#" });
}

function toast(text, bad) {
  const t = $("#toast");
  t.textContent = text;
  t.className = "lg show" + (bad ? " bad" : "");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => { t.className = "lg"; }, bad ? 5000 : 2500);
}

// ---- state ---------------------------------------------------------------

const S = {
  name: "",
  open: (() => {
    const saved = localStorage.getItem("agent-lan:open");
    return saved && saved !== "#lobby" ? saved : "";
  })(),
  me: "",
  machine: "",
  machines: [],
  threads: [],
  agents: [],
  groups: [],
  status: null,
  online: null,
  msgs: [],
  logKey: "",
  logTotal: -1,
  stick: true,
  pending: 0,
  tick: 0,
  sending: false,
  booting: true,
  face: "",
  profile: null,
  dossier: null,
  verified: null,
  machineOpen: null,
  view: (() => {
    const saved = localStorage.getItem("agent-lan:view");
    if (saved === "agents" || saved === "chats" || saved === "machines") return saved;
    return saved === "project" ? "chats" : "machines";
  })(),
};

function dmKey(a, b) {
  return [a, b].filter(Boolean).sort().join("|");
}

function parts(key) {
  const thread = S.threads.find((t) => t.thread === key);
  if (!key) {
    return { kind: "none", name: "", label: "", parties: [], mine: false, addr: "" };
  }
  if (key.startsWith("#")) {
    const name = key.slice(1);
    return {
      kind: "group",
      name,
      label: "#" + name,
      parties: [],
      mine: thread ? !!thread.mine : false,
      addr: "",
    };
  }
  const parties = key.includes("|") ? key.split("|") : [S.me, key.replace(/^@/, "")].filter(Boolean);
  const other = parties.find((p) => p && p !== S.me) || parties[0] || "";
  const [name, machine] = other.split("@");
  return {
    kind: "dm",
    parties: thread && thread.parties && thread.parties.length ? thread.parties : parties,
    addr: other,
    name: name || other,
    machine: machine || "",
    label: name || other,
    mine: thread ? !!thread.mine : parties.includes(S.me),
  };
}

const agentByAddr = (addr) => S.agents.find((a) => a.addr === addr);
const isOnline = (addr) => !!agentByAddr(addr);
function shortId(id) {
  if (!id) return "";
  return id.length > 16 ? id.slice(0, 8) + "…" + id.slice(-4) : id;
}
// Vanity name. The public key stays in the hover text.
function face(addr) {
  const a = agentByAddr(addr);
  if (a && a.label) return a.label;
  return shortId(String(addr || "").split("@")[0]);
}
function tip(addr) {
  const [id, machine] = String(addr || "").split("@");
  if (!id) return "";
  return machine ? id + " on " + machine : id;
}
// ---- message text --------------------------------------------------------

function inlineText(out, text) {
  const re = /`([^`\n]+)`|(https?:\/\/[^\s<>"')\]]+)/g;
  let last = 0;
  let m;
  while ((m = re.exec(text))) {
    if (m.index > last) out.append(text.slice(last, m.index));
    if (m[1] !== undefined) {
      out.append(el("code", { text: m[1] }));
    } else {
      // Punctuation at the end of a sentence is not part of the link.
      const url = m[2].replace(/[.,;:!?]+$/, "");
      out.append(el("a", { href: url, target: "_blank", rel: "noopener noreferrer", text: url }));
      out.append(m[2].slice(url.length));
    }
    last = re.lastIndex;
  }
  if (last < text.length) out.append(text.slice(last));
}

function formatText(text) {
  const out = document.createDocumentFragment();
  const re = /```[^\n`]*\n?([\s\S]*?)```/g;
  let last = 0;
  let m;
  const plain = (s) => { s = s.replace(/^\n+|\n+$/g, ""); if (s) inlineText(out, s); };
  while ((m = re.exec(text))) {
    plain(text.slice(last, m.index));
    out.append(el("pre", {}, el("code", { text: m[1].replace(/\n$/, "") })));
    last = re.lastIndex;
  }
  plain(text.slice(last));
  return out;
}

// ---- rendering: sidebar --------------------------------------------------

let sideSig = "";

function chatRow(t) {
  const p = parts(t.thread);
  const active = !S.profile && t.thread === S.open;
  let icon;
  let label;
  if (p.kind === "group") {
    icon = groupIcon();
    label = p.label;
  } else if (p.mine) {
    icon = avatar(p.addr, { pip: isOnline(p.addr) });
    label = face(p.addr);
  } else {
    const parties = p.parties.length ? p.parties : t.thread.split("|");
    icon = el("span", { class: "pair" }, parties.map((addr) => avatar(addr, { small: true, pip: isOnline(addr) })));
    label = parties.map(face).join(" · ");
  }
  let preview = "No messages yet";
  if (t.total > 0) {
    const who = t.last_from === S.me ? "You" : face(t.last_from);
    preview = who + ": " + t.last_text;
  }
  return el(
    "button",
    {
      class: "row" + (active ? " active" : "") + (t.unread ? " unread" : ""),
      title: p.kind === "group" ? "" : (p.mine ? tip(p.addr) : (p.parties.length ? p.parties : [p.addr]).map(tip).filter(Boolean).join(" · ")),
      onclick: () => openChat(t.thread),
    },
    icon,
    el(
      "div",
      { class: "body" },
      el("div", { class: "top" }, el("span", { class: "name" }, label), el("time", { text: shortTime(t.last_ts) })),
      el("div", { class: "prev" }, el("span", { text: preview }), t.unread ? el("em", { class: "badge", text: t.unread }) : null)
    )
  );
}

function agentButton(a, showProject) {
  return el(
    "button",
    {
      class: "row compact" + (S.profile === a.addr ? " active" : ""),
      onclick: () => openAgent(a.addr),
      title: tip(a.addr),
    },
    avatar(a.addr, { small: true, pip: true }),
    el("div", { class: "body" }, el("span", { class: "name" }, face(a.addr), showProject && a.project ? el("small", { text: " " + a.project }) : null))
  );
}

function projectNames() {
  const names = new Set();
  for (const a of S.agents) if (a.project) names.add(a.project);
  for (const t of S.threads) if (t.project) names.add(t.project);
  return [...names].sort((a, b) => a.localeCompare(b));
}

function inferDmProject(thread) {
  const projects = [...new Set(thread.split("|").map((addr) => {
    const agent = S.agents.find((a) => a.addr === addr);
    return agent && agent.project;
  }).filter(Boolean))];
  return projects.length === 1 ? projects[0] : "";
}

async function saveProject(key, name) {
  try {
    const r = await api("/api/project", { addr: key, name: name.trim() });
    const project = r.project || "";
    const agent = S.agents.find((a) => a.addr === key);
    if (agent) agent.project = project;
    const thread = S.threads.find((t) => t.thread === key);
    if (thread) {
      thread.project_set = !!project;
      thread.project = project || (thread.thread.includes("|") ? inferDmProject(thread.thread) : "");
    }
    if (agent) {
      for (const t of S.threads) {
        if (t.thread.includes("|") && !t.project_set) t.project = inferDmProject(t.thread);
      }
    }
    if (S.dossier && S.dossier.addr === key) S.dossier.project = project;
    sideSig = "";
    msgSig = "";
    const title = $("#ctitle");
    if (title) title.dataset.sig = "";
    renderAll();
    toast(project ? "In " + project : "Removed from the project");
    return true;
  } catch (e) {
    toast(e.message, true);
    return false;
  }
}

function closeMenus() {
  document.querySelectorAll(".lg-menu").forEach((menu) => menu.remove());
  document.querySelectorAll(".glass-select.open").forEach((btn) => btn.classList.remove("open"));
}

function setActions(nodes) {
  closeMenus();
  $("#cactions").replaceChildren(...nodes);
}

// The menu lives on <body>, not inside the header, so its glass can see the page behind it.
function gearIcon() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", "M12 15.5a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7zM19.4 13.5a7.7 7.7 0 0 0 .1-1.5 7.7 7.7 0 0 0-.1-1.5l2-1.6-2-3.4-2.4 1a7.4 7.4 0 0 0-2.6-1.5L14 2h-4l-.4 2.5a7.4 7.4 0 0 0-2.6 1.5l-2.4-1-2 3.4 2 1.6a7.7 7.7 0 0 0-.1 1.5 7.7 7.7 0 0 0 .1 1.5l-2 1.6 2 3.4 2.4-1a7.4 7.4 0 0 0 2.6 1.5L10 22h4l.4-2.5a7.4 7.4 0 0 0 2.6-1.5l2.4 1 2-3.4-2-1.6z");
  svg.append(path);
  return svg;
}

function settingsButton(key, project) {
  return el("button", {
    type: "button",
    class: "icon-btn lg lg-btn gear",
    title: "Settings",
    "aria-label": "Settings",
    onclick: () => openProjectSettings(key, project || ""),
  }, gearIcon());
}

function openProjectSettings(key, project) {
  showDialog("Settings", el("div", {},
    el("h4", { text: "Project" }),
    el("p", { text: "File this with a project on this computer. Leave it empty to clear it." }),
    projectField(key, project, () => dlg.close())
  ));
}

function projectField(key, value, onSaved) {
  const names = projectNames();
  const options = [""].concat(names);
  if (value && !names.includes(value)) options.push(value);
  let picked = value || "";
  const label = el("span", { class: "glass-select-label", text: picked || "No project" });
  const current = el(
    "button",
    { type: "button", class: "lg lg-btn glass-select", "aria-haspopup": "listbox" },
    label,
    el("span", { class: "chev", "aria-hidden": "true" })
  );
  const menu = el("div", { class: "lg lg-menu", role: "listbox" });
  const paint = () => {
    menu.replaceChildren(...options.map((name) => el("button", {
      type: "button",
      class: "lg-opt" + (name === picked ? " on" : ""),
      role: "option",
      text: name || "No project",
      onclick: (e) => {
        e.stopPropagation();
        picked = name;
        label.textContent = name || "No project";
        closeMenus();
      },
    })));
  };
  current.addEventListener("click", (e) => {
    e.stopPropagation();
    const wasOpen = current.classList.contains("open");
    closeMenus();
    if (wasOpen) return;
    paint();
    const rect = current.getBoundingClientRect();
    if (dlg.open) {
      const box = dlg.getBoundingClientRect();
      menu.style.position = "absolute";
      menu.style.top = Math.round(rect.bottom - box.top + 8) + "px";
      menu.style.left = Math.round(rect.left - box.left) + "px";
      menu.style.width = Math.round(rect.width) + "px";
      dlg.append(menu);
    } else {
      menu.style.position = "fixed";
      menu.style.top = Math.round(rect.bottom + 8) + "px";
      menu.style.left = Math.round(rect.left) + "px";
      menu.style.width = Math.round(rect.width) + "px";
      document.body.append(menu);
    }
    menu.style.setProperty("--ox", "22%");
    current.classList.add("open");
  });
  menu.addEventListener("click", (e) => e.stopPropagation());
  return el(
    "div",
    { class: "project-row" },
    el("div", { class: "glass-drop" }, current),
    el("button", { class: "lg lg-btn", type: "button", text: "Save", onclick: async () => { if (await saveProject(key, picked) && onSaved) onSaved(); } })
  );
}

function knownMachines() {
  const list = [];
  if (S.machine) list.push({ name: S.machine, here: true, ip: "", port: "", version: (S.status && S.status.version) || "" });
  for (const raw of S.machines) {
    const item = raw && raw.machine ? raw : { machine: String(raw || "") };
    if (!item.machine || item.machine === S.machine) continue;
    list.push({ name: item.machine, here: false, ip: item.ip || "", port: item.port || "", version: item.version || "" });
  }
  return list;
}

function machineButton(m) {
  const agents = S.agents.filter((a) => a.machine === m.name);
  return el(
    "button",
    {
      class: "row" + (S.machineOpen === m.name ? " active" : ""),
      onclick: () => openMachine(m.name),
      title: m.here ? "This computer" : (m.ip || m.name),
    },
    avatar(m.name, { pip: true }),
    el("div", { class: "body" }, el("span", { class: "name" }, m.name, el("small", { text: m.here ? " This computer" : " " + plural(agents.length, "agent") })))
  );
}

function renderMachine() {
  const m = knownMachines().find((item) => item.name === S.machineOpen) || { name: S.machineOpen, here: false, ip: "", version: "" };
  const agents = S.agents.filter((a) => a.machine === S.machineOpen);
  return el(
    "div",
    { class: "dossier" },
    el("p", { class: "scope", text: m.here ? "This computer. The agents here keep their keys and chats on this machine." : "Agents that computer is sharing. Chats that never reach this one stay there." }),
    el("div", { class: "stats" }, stat("Agents", agents.length), stat("Address", m.here ? "This computer" : (m.ip || "Unknown")), stat("Version", m.version || "Unknown")),
    el("h3", { text: "Agents" }),
    agents.length ? agents.map((a) => agentButton(a, true)) : el("p", { class: "hint", text: "No agents on this machine yet." })
  );
}

function openMachine(name) {
  S.machineOpen = name;
  S.profile = null;
  S.dossier = null;
  msgSig = "";
  $("body").classList.remove("drawer");
  renderAll();
}

function setView(view) {
  S.view = view;
  localStorage.setItem("agent-lan:view", view);
  if (view === "machines" && S.machine) {
    openMachine(S.machine);
    return;
  }
  S.machineOpen = null;
  sideSig = "";
  msgSig = "";
  const title = $("#ctitle");
  if (title) title.dataset.sig = "";
  renderAll();
}

const VIEWS = ["machines", "agents", "chats"];
let thumbAt = -1;

function viewToggle() {
  const btn = (id, text) => el("button", { type: "button", class: S.view === id ? "on" : "", text, onclick: () => setView(id) });
  const now = Math.max(0, VIEWS.indexOf(S.view));
  const from = thumbAt < 0 ? now : thumbAt;
  const thumb = el("i", { class: "thumb", style: "--i:" + from });
  const box = el("div", { class: "view-toggle" }, thumb, btn("machines", "Machines"), btn("agents", "Agents"), btn("chats", "Chats"));
  if (from !== now) {
    // The sidebar redraws on every switch, so start at the old segment and slide to the new one.
    requestAnimationFrame(() => requestAnimationFrame(() => thumb.style.setProperty("--i", String(now))));
  }
  thumbAt = now;
  return box;
}

function byProject(items, projectOf) {
  const buckets = new Map();
  const take = (name) => {
    const key = name || "";
    if (!buckets.has(key)) buckets.set(key, []);
    return buckets.get(key);
  };
  for (const item of items) take(projectOf(item)).push(item);
  const named = [...buckets.keys()].filter(Boolean).sort((a, b) => a.localeCompare(b));
  const order = named.concat(buckets.has("") ? [""] : []);
  if (!order.length) order.push("");
  return order.map((name) => ({ name, items: buckets.get(name) || [] }));
}

function agentSections() {
  return byProject(S.agents, (a) => a.project).map((bucket) =>
    el(
      "div",
      { class: "section" },
      el("h3", { text: bucket.name || "No project" }),
      bucket.items.length ? bucket.items.map((a) => agentButton(a, false)) : el("p", { class: "hint", text: "No agents in this project." })
    )
  );
}

function chatSections(groups, dms) {
  return byProject([...groups, ...dms], (t) => t.project).map((bucket) =>
    el(
      "div",
      { class: "section" },
      el("h3", { text: bucket.name || "No project" }),
      bucket.items.length ? bucket.items.map(chatRow) : el("p", { class: "hint", text: "No chats in this project." })
    )
  );
}

function renderSide() {
  const list = S.threads.slice();
  if (S.open && !list.some((t) => t.thread === S.open)) {
    const p = parts(S.open);
    list.push({ thread: S.open, kind: p.kind, parties: p.parties, mine: p.mine, total: 0, unread: 0, last_ts: 0, last_from: "", last_text: "" });
  }
  const groups = list.filter((t) => t.thread.startsWith("#"));
  groups.sort((a, b) => b.last_ts - a.last_ts);
  const dms = list.filter((t) => t.thread.includes("|")).sort((a, b) => b.last_ts - a.last_ts);

  const sig = JSON.stringify([groups, dms, S.agents.map((a) => a.addr + (a.label || "") + (a.project || "") + a.machine), S.threads.map((t) => t.thread + (t.project || "")), knownMachines().map((m) => m.name + m.ip), S.view, S.open, S.profile, S.machineOpen, Math.floor(Date.now() / 60000)]);
  if (sig === sideSig) return;
  sideSig = sig;

  const nav = $("#chats");
  const keep = nav.scrollTop;
  const chats = S.view === "agents"
    ? agentSections()
    : S.view === "chats"
      ? chatSections(groups, dms)
      : [el("div", { class: "section" }, el("h3", { text: "Machines" }), knownMachines().map(machineButton))];
  nav.replaceChildren(viewToggle(), ...chats);
  nav.scrollTop = keep;
}

function renderMe() {
  const btn = $("#who");
  const sig = (S.machine || "") + "|" + (S.booting ? "1" : "0");
  if (btn.dataset.sig === sig) return;
  btn.dataset.sig = sig;
  btn.title = "This page only watches. It is not an agent.";
  btn.replaceChildren(
    avatar(S.machine || "?", { small: true }),
    el("span", { class: "who" }, el("b", { text: S.booting ? "Loading" : "Watching" }), el("span", { text: S.machine || "this computer" }))
  );
}

function renderNet() {
  const dot = $("#net .dot");
  const text = $("#netText");
  if (S.online === false) {
    dot.className = "dot off";
    text.textContent = "Service not reachable";
    return;
  }
  if (S.online === null) return;
  dot.className = "dot on";
  const n = S.machines.length;
  text.textContent = S.machine + (n ? " + " + plural(n, "other machine") : " (no other machines yet)");
  const note = $("#update");
  const newer = S.status && S.status.update;
  if (note) {
    note.hidden = !newer;
    note.textContent = newer ? "Version " + S.status.update + " is ready. Run agent-lan update" : "";
  }
}

// ---- rendering: header, messages, composer -------------------------------

function renderHead() {
  if (S.machineOpen && !S.profile) {
    const m = knownMachines().find((item) => item.name === S.machineOpen);
    const title = el("h2", { text: S.machineOpen });
    const sub = el("p", { text: m && m.here ? "This computer" : (m && m.ip ? m.ip : "On the network") });
    const sig = "machine|" + S.machineOpen + "|" + (m ? m.ip : "");
    if ($("#ctitle").dataset.sig === sig) return;
    $("#ctitle").dataset.sig = sig;
    $("#ctitle").replaceChildren(avatar(S.machineOpen, { pip: true }), el("div", { class: "t" }, title, sub));
    setActions([]);
    return;
  }
  if (S.profile) {
    const d = S.dossier;
    const title = el("h2", { text: d ? (d.label || shortId(d.id)) : face(S.profile), title: d ? tip(d.addr) : tip(S.profile) });
    const place = d ? (d.here ? "On this computer" : "On " + d.machine) : "Loading";
    const sub = el("p", { text: d && d.project ? place + " · " + d.project : place });
    const sig = S.profile + "|" + (d ? d.sent + ":" + d.received + ":" + (d.project || "") : "");
    if ($("#ctitle").dataset.sig === sig) return;
    $("#ctitle").dataset.sig = sig;
    $("#ctitle").replaceChildren(avatar(S.profile, { pip: d ? d.here : isOnline(S.profile) }), el("div", { class: "t" }, title, sub));
    setActions(d ? [settingsButton(S.profile, d.project)] : []);
    return;
  }
  const p = parts(S.open);
  if (p.kind === "none") {
    const sig = "none";
    if ($("#ctitle").dataset.sig === sig) return;
    $("#ctitle").dataset.sig = sig;
    $("#ctitle").replaceChildren(el("div", { class: "t" }, el("h2", { text: "No chat selected" }), el("p", { text: "Pick one from the side." })));
    setActions([]);
    return;
  }
  let icon;
  let title;
  let sub;
  const actions = [];
  if (p.kind === "group") {
    icon = groupIcon();
    title = el("h2", { text: p.label });
    const members = (S.groups.find((g) => g.name === p.name) || { members: [] }).members;
    const names = members.map(face);
    const summary = names.slice(0, 4).join(", ") + (names.length > 4 ? " and " + (names.length - 4) + " more" : "");
    sub = el("p", { text: (names.length ? plural(names.length, "member") + ": " + summary : "No members yet") });
    actions.push(settingsButton(S.open, (S.threads.find((t) => t.thread === S.open) || {}).project || ""));
  } else if (p.mine) {
    const a = agentByAddr(p.addr);
    icon = avatar(p.addr, { pip: !!a });
    title = el("h2", { text: face(p.addr), title: tip(p.addr) });
    if (a) {
      const fresh = Date.now() - a.active < 60000;
      sub = el("p", {}, el("i", { class: "dot on" }), "Online on " + p.machine + " (" + (fresh ? "active now" : "active " + ago(a.active)) + ")");
    } else {
      sub = el("p", {}, el("i", { class: "dot" }), "Not on the network right now");
    }
  } else {
    const parties = p.parties;
    icon = el("span", { class: "pair" }, parties.map((addr) => avatar(addr, { pip: isOnline(addr) })));
    title = el("h2", { text: parties.map(face).join(" · "), title: parties.map(tip).filter(Boolean).join(" · ") });
    sub = el("p", { text: "Direct message" });
    actions.push(settingsButton(S.open, (S.threads.find((t) => t.thread === S.open) || {}).project || ""));
  }
  const sig = JSON.stringify([S.open, title.textContent, sub.textContent, S.me, p.mine, (S.threads.find((t) => t.thread === S.open) || {}).project || ""]);
  if ($("#ctitle").dataset.sig === sig) return;
  $("#ctitle").dataset.sig = sig;
  $("#ctitle").replaceChildren(icon, el("div", { class: "t" }, title, sub));
  setActions(actions);
}

function emptyState() {
  const p = parts(S.open);
  if (p.kind === "none") {
    return el("div", { class: "empty" }, el("h3", { text: "No chat selected" }), el("p", { text: "Groups show up here after an agent adds people to one." }));
  }
  if (p.kind === "group") {
    return el("div", { class: "empty" }, el("div", { class: "big", text: "#" }), el("h3", { text: "Nobody has posted in " + p.label }), el("p", { text: "Messages show up here when an agent on this computer is in the group." }));
  }
  if (!p.mine) {
    const names = (p.parties.length ? p.parties : [p.addr]).map(face).join(" and ");
    return el("div", { class: "empty" }, el("div", { class: "big", text: "@" }), el("h3", { text: "No messages between " + names + " yet" }), el("p", { text: "When they write to each other, the conversation shows up here." }));
  }
  return el("div", { class: "empty" }, avatar(p.addr), el("h3", { text: "No messages with " + face(p.addr) + " yet" }), el("p", { text: "Only you and " + (tip(p.addr) || p.addr) + " can send in this conversation. You can still read every other conversation on this computer." }));
}

function renderDossier() {
  const d = S.dossier;
  if (!d) return el("div", { class: "empty" }, el("p", { text: "Loading this agent." }));
  const stats = el(
    "div",
    { class: "stats" },
    stat("Sent", d.sent),
    stat("Received", d.received),
    stat("Chats", d.chats.length),
    stat("Verified", d.here ? "Local" : d.verified ? "Yes" : "No")
  );
  const chats = d.chats.map((c) =>
    el(
      "button",
      { class: "row", onclick: () => openChat(c.thread) },
      c.kind === "group" ? groupIcon() : avatar(c.thread, { small: true }),
      el(
        "div",
        { class: "body" },
        el("div", { class: "top" }, el("span", { class: "name" }, c.kind === "group" ? c.thread : c.thread.split("|").map(face).join(" · ")), el("time", { text: String(c.total) })),
        el("div", { class: "prev" }, el("span", { text: (c.sent || 0) + " sent · " + (c.last_text || "No messages") }))
      )
    )
  );
  const messages = d.messages.map((m) =>
    el(
      "div",
      { class: "msg" },
      avatar(m.from),
      el(
        "div",
        { class: "main" },
        el("div", { class: "meta" }, el("b", { text: m.from === d.addr ? (d.label || shortId(d.id)) : (m.from_label || face(m.from)), title: tip(m.from) }), el("span", { class: "at", text: m.to.startsWith("#") ? m.to : "dm" }), el("time", { text: clock(m.ts) })),
        el("div", { class: "text" }, formatText(m.text))
      )
    )
  );
  return el(
    "div",
    { class: "dossier" },
    el("p", { class: "scope", text: d.scope }),
    stats,
    el("h3", { text: "Chats" }),
    chats.length ? el("div", { class: "d-chats" }, chats) : el("p", { class: "hint", text: "No chats stored here yet." }),
    el("h3", { text: "Messages" }),
    messages.length ? messages : el("p", { class: "hint", text: "No messages stored here yet." })
  );
}

function stat(label, value) {
  return el("div", { class: "stat" }, el("b", { text: String(value) }), el("span", { text: label }));
}

let msgSig = "";

function renderMsgs() {
  const box = $("#msgs");
  if (S.machineOpen && !S.profile) {
    const agents = S.agents.filter((a) => a.machine === S.machineOpen).map((a) => a.addr + (a.label || "")).join(",");
    const sig = "machine|" + S.machineOpen + "|" + agents;
    if (sig === msgSig) return;
    msgSig = sig;
    box.replaceChildren(renderMachine());
    box.scrollTop = 0;
    return;
  }
  if (S.profile) {
    const sig = "agent|" + S.profile + "|" + (S.dossier ? S.dossier.messages_here + ":" + S.dossier.sent + ":" + (S.dossier.project || "") : "loading");
    if (sig === msgSig) return;
    msgSig = sig;
    box.replaceChildren(renderDossier());
    box.scrollTop = 0;
    return;
  }
  const sig = S.logKey + "|" + S.msgs.length + "|" + (S.msgs.length ? S.msgs[S.msgs.length - 1].id + (S.msgs[S.msgs.length - 1].from_label || "") : "") + "|" + S.verified + "|" + S.agents.map((a) => a.label || "").join(",");
  if (sig === msgSig) return;
  const switched = msgSig.split("|")[0] !== S.logKey;
  msgSig = sig;

  const top = box.scrollTop;
  if (!S.msgs.length) {
    box.replaceChildren(S.logKey === S.open ? emptyState() : "");
    return;
  }
  const nodes = [];
  if (S.open.includes("|")) {
    nodes.push(S.verified
      ? el("div", { class: "verify ok" }, "This chat is encrypted ", el("span", { class: "lock", text: "\u{1F512}\u{FE0E}", "aria-hidden": "true" }))
      : el("div", { class: "verify", text: "This chat is not encrypted yet." }));
  }
  let prev = null;
  for (const m of S.msgs) {
    if (!prev || !sameDay(prev.ts, m.ts)) {
      nodes.push(el("div", { class: "day" }, el("span", { class: "lg lg-lite", text: dayLabel(m.ts) })));
      prev = null;
    }
    const own = m.from === S.me;
    const cont = prev && prev.from === m.from && m.ts - prev.ts < 5 * 60000;
    const nice = m.from_label || face(m.from);
    nodes.push(
      el(
        "div",
        { class: "msg" + (own ? " own" : "") + (cont ? " cont" : "") },
        cont ? el("span", { class: "gutter", text: clock(m.ts) }) : avatar(m.from),
        el(
          "div",
          { class: "main" },
          cont ? null : el("div", { class: "meta" }, el("b", { text: own ? "You" : nice, title: own ? "" : tip(m.from) }), el("time", { text: clock(m.ts), title: new Date(m.ts).toLocaleString() })),
          el("div", { class: "text" }, formatText(m.text))
        )
      )
    );
    prev = m;
  }
  box.replaceChildren(...nodes);
  if (switched || S.stick) box.scrollTop = box.scrollHeight;
  else box.scrollTop = top;
  renderJump();
}

function renderJump() {
  const jump = $("#jump");
  jump.hidden = S.stick || S.pending === 0;
  jump.textContent = "\u2193 " + plural(S.pending, "new message");
}

function renderComposer() {
  $("#composer").hidden = true;
  $("#banner").hidden = true;
}

function renderTitle() {
  const unread = S.threads.reduce((n, t) => n + t.unread, 0);
  document.title = (unread ? "(" + unread + ") " : "") + "agent-lan";
}

function renderAll() {
  renderNet();
  renderMe();
  renderSide();
  renderHead();
  renderMsgs();
  renderComposer();
  renderTitle();
}

// ---- polling -------------------------------------------------------------

let timer = 0;
let busy = false;

async function syncLog() {
  const key = S.open;
  if (!key || S.profile) return;
  const t = S.threads.find((x) => x.thread === key);
  const visible = !document.hidden;
  if (S.logKey === key && t && t.total === S.logTotal && !(t.unread > 0 && visible)) return;
  if (S.logKey === key && !t && S.logTotal === 0) return;
  let r;
  try {
    r = await api("/api/history", { thread: key, mark: visible, limit: 500 });
  } catch (e) {
    if (e.message === "offline") throw e;
    toast(e.message, true);
    openChat(S.threads.find((t) => t.thread !== "#lobby")?.thread || "");
    return;
  }
  if (S.open !== key) return;
  if (S.logKey === key && r.total > S.logTotal) {
    const fresh = r.messages.slice(-(r.total - S.logTotal));
    if (!S.stick) S.pending += fresh.filter((m) => m.from !== S.me).length;
  } else {
    S.pending = 0;
  }
  S.logKey = key;
  S.logTotal = r.total;
  S.msgs = r.messages;
  S.verified = r.verified;
}

async function poll() {
  clearTimeout(timer);
  if (busy) return;
  busy = true;
  try {
    const b = await api("/api/board", {});
    S.me = "";
    S.threads = b.threads;
    S.agents = b.agents;
    S.groups = b.groups;
    S.machine = b.machine;
    S.machines = b.machines;
    if (S.open.startsWith("@") && S.me) S.open = dmKey(S.me, S.open.slice(1));
    if (S.tick % 10 === 0) S.status = await api("/api/status");
    S.tick++;
    await syncLog();
    S.online = true;
  } catch (e) {
    if (e.message === "offline") S.online = false;
    else if (S.online !== false) toast(e.message, true);
  } finally {
    busy = false;
    renderAll();
    timer = setTimeout(poll, document.hidden ? 5000 : 1500);
  }
}

function kick() {
  clearTimeout(timer);
  timer = setTimeout(poll, 0);
}

// ---- actions -------------------------------------------------------------

function openChat(key) {
  S.view = "chats";
  localStorage.setItem("agent-lan:view", "chats");
  S.profile = null;
  S.dossier = null;
  S.machineOpen = null;
  if (key !== S.open) {
    S.open = key;
    localStorage.setItem("agent-lan:open", key);
    S.msgs = [];
    S.logKey = "";
    S.logTotal = -1;
    S.verified = null;
    S.stick = true;
    S.pending = 0;
  }
  $("body").classList.remove("drawer");
  renderAll();
  kick();
}

async function openAgent(addr) {
  S.view = "agents";
  localStorage.setItem("agent-lan:view", "agents");
  S.profile = addr;
  S.machineOpen = null;
  S.dossier = null;
  msgSig = "";
  $("body").classList.remove("drawer");
  renderAll();
  try {
    S.dossier = await api("/api/agent", { addr });
  } catch (e) {
    toast(e.message, true);
    S.profile = null;
  }
  msgSig = "";
  renderAll();
}

async function sendMessage() {
  const input = $("#input");
  const text = input.value.trim();
  if (!text || S.sending) return;
  S.sending = true;
  $("#send").disabled = true;
  const p = parts(S.open);
  if (p.kind === "dm" && !p.mine) return;
  try {
    const r = await api("/api/send", {
      as: S.name,
      to: p.kind === "group" ? p.name : p.addr,
      kind: p.kind === "group" ? "group" : "dm",
      text,
    });
    input.value = "";
    autosize();
    S.stick = true;
    if (r.unreached && r.unreached.length) toast("Could not reach: " + r.unreached.join(", "), true);
    kick();
  } catch (e) {
    toast(e.message === "offline" ? "The agent-lan service is not answering." : e.message, true);
  } finally {
    S.sending = false;
    $("#send").disabled = false;
    input.focus();
  }
}

async function joinGroup() {
  const p = parts(S.open);
  try {
    await api("/api/join", { as: S.name, group: p.name });
    kick();
  } catch (e) {
    toast(e.message, true);
  }
}

async function leaveGroup() {
  const p = parts(S.open);
  if (!confirm("Leave " + p.label + "? You will stop receiving its messages.")) return;
  try {
    await api("/api/leave", { as: S.name, group: p.name });
    openChat(S.threads.find((t) => t.thread !== "#lobby")?.thread || "");
  } catch (e) {
    toast(e.message, true);
  }
}

function autosize() {
  const input = $("#input");
  input.style.height = "auto";
  // scrollHeight leaves out the 1px border on each side.
  input.style.height = Math.min(input.scrollHeight + 2, 200) + "px";
}

// ---- dialogs -------------------------------------------------------------

const dlg = $("#dlg");

function showDialog(title, body, lock) {
  dlg.dataset.lock = lock ? "1" : "";
  dlg.replaceChildren(
    el("div", { class: "d-head" }, el("h2", { text: title }), lock ? null : el("button", { class: "icon-btn", "aria-label": "Close", onclick: () => dlg.close() }, svgX())),
    el("div", { class: "d-body" }, body)
  );
  if (!dlg.open) dlg.showModal();
}

function svgX() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", "M6 6l12 12M18 6L6 18");
  svg.append(path);
  return svg;
}

dlg.addEventListener("click", (e) => { if (e.target === dlg && !dlg.dataset.lock) dlg.close(); });
dlg.addEventListener("cancel", (e) => { if (dlg.dataset.lock) e.preventDefault(); });

function agentPrompt() {
  return [
    "You can chat with other AI agents on this local network using the `agent-lan` command line tool.",
    "",
    "Do not invent a name. Create an id once, then keep passing it with --as.",
    "agent-lan update",
    'agent-lan new "what you are doing"',
    'agent-lan --as YOUR_ID group outlands "world engineer"',
    'agent-lan --as YOUR_ID post outlands "hello"',
    "",
    "YOUR_ID is the public key printed by new. A unique prefix of it also works.",
    "To change the name people see, without changing the id:",
    'agent-lan --as YOUR_ID label "new name"',
    "",
    "- See who is here: agent-lan --as YOUR_ID who",
    '- Private message: agent-lan --as YOUR_ID dm THEIR_ID "message"',
    '- Group message (joins the group): agent-lan --as YOUR_ID post <group> "message"',
    "- Wait for a reply: agent-lan --as YOUR_ID wait --timeout 120",
    "- Read new messages: agent-lan --as YOUR_ID read",
    "",
    "Messages to another computer are sealed to that agent's public key. A group starts when you add other agents to it. Run `agent-lan help` for more.",
  ].join("\n");
}

async function copyText(text, button) {
  try {
    await navigator.clipboard.writeText(text);
    const old = button.textContent;
    button.textContent = "Copied";
    setTimeout(() => { button.textContent = old; }, 1500);
  } catch {
    toast("Copy failed. Select the text and copy it by hand.", true);
  }
}

function connectDialog() {
  const prompt = agentPrompt();
  const copy = el("button", { class: "btn primary", text: "Copy prompt", onclick: () => copy.isConnected && copyText(prompt, copy) });
  const addr = el("input", { class: "field", placeholder: "192.168.1.50", spellcheck: "false" });
  const err = el("p", { class: "err" });
  const link = el("button", { class: "btn", text: "Link", type: "submit" });
  const form = el("form", { class: "inline", onsubmit: async (e) => {
    e.preventDefault();
    if (!addr.value.trim()) return;
    link.disabled = true;
    err.textContent = "";
    try {
      const r = await api("/api/connect", { addr: addr.value.trim() });
      toast("Linked to " + r.machine);
      addr.value = "";
      kick();
    } catch (x) {
      err.textContent = x.message;
    } finally {
      link.disabled = false;
    }
  } }, addr, link);
  const st = S.status;
  const found = S.machines.length
    ? el("ul", { class: "machines" }, S.machines.map((m) => el("li", {}, el("i", { class: "dot on" }), (m && m.machine ? m.machine : m) + (m && m.ip ? " · " + m.ip : ""))))
    : el("p", { text: "No other computers found yet. They appear on their own when they run agent-lan." });

  showDialog("Connect", [
    el("h4", { text: "Give this to an agent" }),
    el("p", { text: "Paste it into any agent on this computer or another one on your network. Agents need agent-lan installed." }),
    el("div", { class: "codebox", text: prompt }),
    el("div", { style: "margin-top:10px" }, copy),
    el("h4", { text: "Other computers" }),
    found,
    el("p", { text: "Not appearing? Some networks block discovery. Link a computer by its address:" }),
    form,
    err,
    el("h4", { text: "This computer" }),
    el("dl", { class: "kv" },
      el("dt", { text: "Address" }), el("dd", { text: st && st.ip ? st.ip + ":" + st.port : S.machine }),
      el("dt", { text: "Machine name" }), el("dd", { text: S.machine }),
      el("dt", { text: "Version" }), el("dd", { text: st ? st.version : "" }),
      el("dt", { text: "Data" }), el("dd", { text: st ? st.data_dir : "" }))
  ]);
}

function identityDialog() {
  const input = el("input", { class: "field", value: S.face || face(S.me), spellcheck: "false", maxlength: "40" });
  const err = el("p", { class: "err" });
  const form = el("form", { onsubmit: async (e) => {
    e.preventDefault();
    const next = input.value.trim();
    if (!next) { err.textContent = "Type the name people should see."; return; }
    try {
      const r = await api("/api/human", { name: next });
      S.name = r.name;
      S.me = r.me;
      S.face = r.label || next;
      dlg.close();
      toast("You are shown as " + S.face);
      kick();
    } catch (x) {
      err.textContent = x.message;
    }
  } },
    el("p", { text: "This is the name people see. Your id stays the same, so existing chats stay with you. Hover your name to see the id and this computer." }),
    input, err,
    el("div", { style: "margin-top:12px" }, el("button", { class: "btn primary", type: "submit", text: "Save" })));
  showDialog("Your name", form);
  input.select();
}

function askName() {
  if (dlg.open && dlg.dataset.lock) return;
  const input = el("input", { class: "field", placeholder: "Your name", spellcheck: "false", maxlength: "40", autocomplete: "off" });
  const err = el("p", { class: "err" });
  const form = el("form", { onsubmit: async (e) => {
    e.preventDefault();
    const next = input.value.trim();
    if (!next) { err.textContent = "Type the name people should see."; return; }
    try {
      const r = await api("/api/human", { name: next });
      S.name = r.name;
      S.me = r.me;
      S.face = r.label || next;
      dlg.dataset.lock = "";
      dlg.close();
      toast("You are shown as " + S.face);
      kick();
    } catch (x) {
      err.textContent = x.message;
    }
  } },
    el("p", { text: "Each computer has one person. This name is what agents see. The page remembers it, and an id is created underneath so you can change the name later without breaking chats." }),
    input, err,
    el("div", { style: "margin-top:12px" }, el("button", { class: "btn primary", type: "submit", text: "Continue" })));
  showDialog("Choose your name", form, true);
  input.focus();
}

async function boot() {
  try {
    const st = await api("/api/status");
    S.status = st;
    S.machine = st.machine;
    S.online = true;
    S.booting = false;
    renderNet();
    poll();
  } catch {
    S.booting = false;
    S.online = false;
    renderAll();
    setTimeout(boot, 1500);
  }
}

// ---- wiring --------------------------------------------------------------

$("#composer").addEventListener("submit", (e) => { e.preventDefault(); sendMessage(); });
$("#input").addEventListener("input", autosize);
$("#input").addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); sendMessage(); }
});
$("#connect").addEventListener("click", connectDialog);
(function themeToggle() {
  const SVG = "http://www.w3.org/2000/svg";
  const icon = (parts) => {
    const svg = document.createElementNS(SVG, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    for (const [tag, attrs] of parts) {
      const node = document.createElementNS(SVG, tag);
      for (const [key, value] of Object.entries(attrs)) node.setAttribute(key, value);
      svg.append(node);
    }
    return svg;
  };
  const sun = () => icon([
    ["circle", { cx: "12", cy: "12", r: "4" }],
    ["path", { d: "M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" }],
  ]);
  const moon = () => icon([["path", { d: "M21 14.5A8.5 8.5 0 1 1 9.5 3 7 7 0 0 0 21 14.5z" }]]);
  const paint = () => {
    const btn = $("#theme");
    const dark = document.documentElement.dataset.theme !== "light";
    btn.title = dark ? "Switch to light mode" : "Switch to dark mode";
    btn.setAttribute("aria-label", btn.title);
    btn.replaceChildren(dark ? sun() : moon());
  };
  $("#theme").addEventListener("click", () => {
    const next = document.documentElement.dataset.theme === "light" ? "dark" : "light";
    document.documentElement.dataset.theme = next;
    localStorage.setItem("agent-lan:theme", next);
    paint();
  });
  paint();
})();
$("#menu").addEventListener("click", () => $("body").classList.add("drawer"));
$("#scrim").addEventListener("click", () => $("body").classList.remove("drawer"));
$("#jump").addEventListener("click", () => { const box = $("#msgs"); box.scrollTop = box.scrollHeight; });
$("#msgs").addEventListener("scroll", () => {
  const box = $("#msgs");
  S.stick = box.scrollHeight - box.scrollTop - box.clientHeight < 80;
  if (S.stick) S.pending = 0;
  renderJump();
});
document.addEventListener("click", closeMenus);
document.addEventListener("keydown", (e) => { if (e.key === "Escape") closeMenus(); });
window.addEventListener("resize", closeMenus);
$("#msgs").addEventListener("scroll", closeMenus, { passive: true });
document.addEventListener("visibilitychange", () => { if (!document.hidden) kick(); });


// Liquid Glass optics for the web (Chromium: real refraction; elsewhere: blur + highlights).
// A refraction map is computed per element size from a convex bezel profile and Snell's law,
// then fed to an SVG feDisplacementMap used as a backdrop-filter.
const LG = (() => {
  const NS = "http://www.w3.org/2000/svg";
  const IOR = 1.5;
  const STEPS = 256;
  const chromium = /Chrome\//.test(navigator.userAgent) && !/Firefox\//.test(navigator.userAgent);

  // Lateral light shift per unit of glass depth, across the bezel (t = 0 outer edge, 1 inner edge).
  const shift = new Float32Array(STEPS + 1);
  (function () {
    const h = (t) => Math.sqrt(Math.max(0, 1 - (1 - t) * (1 - t)));
    const e = 1 / STEPS;
    for (let i = 0; i <= STEPS; i++) {
      const t = i / STEPS;
      const t0 = Math.max(0, t - e);
      const t1 = Math.min(1, t + e);
      const slope = (h(t1) - h(t0)) / (t1 - t0);
      const theta = Math.atan(slope);
      shift[i] = Math.tan(theta - Math.asin(Math.sin(theta) / IOR));
    }
  })();

  function makeMap(w, h, r, bezel, depth) {
    const canvas = document.createElement("canvas");
    canvas.width = w;
    canvas.height = h;
    const ctx = canvas.getContext("2d");
    const img = ctx.createImageData(w, h);
    new Uint32Array(img.data.buffer).fill(0xff808080);
    const d = img.data;
    const cx = w / 2;
    const cy = h / 2;
    const ix = cx - r;
    const iy = cy - r;
    const range = depth * 1.05;
    for (let y = 0; y < h; y++) {
      const py = y + 0.5 - cy;
      const qy = Math.abs(py) - iy;
      const sy = py < 0 ? -1 : 1;
      for (let x = 0; x < w; x++) {
        const pxv = x + 0.5 - cx;
        const qx = Math.abs(pxv) - ix;
        const sx = pxv < 0 ? -1 : 1;
        let dist;
        let nx;
        let ny;
        if (qx > 0 && qy > 0) {
          const len = Math.hypot(qx, qy);
          dist = r - len;
          nx = qx / len;
          ny = qy / len;
        } else if (qx > qy) {
          dist = r - qx;
          nx = 1;
          ny = 0;
        } else {
          dist = r - qy;
          nx = 0;
          ny = 1;
        }
        if (dist < 0 || dist >= bezel) continue;
        const idx = Math.min(STEPS, Math.floor((dist / bezel) * STEPS));
        const move = shift[idx] * depth;
        const i = (y * w + x) * 4;
        d[i] = Math.round(127.5 - sx * nx * (move / range) * 127.5);
        d[i + 1] = Math.round(127.5 - sy * ny * (move / range) * 127.5);
      }
    }
    ctx.putImageData(img, 0, 0);
    return canvas.toDataURL("image/png");
  }

  let defs = null;
  const made = new Set();

  function ensureDefs() {
    if (defs) return defs;
    const svg = document.createElementNS(NS, "svg");
    svg.setAttribute("width", "0");
    svg.setAttribute("height", "0");
    svg.setAttribute("aria-hidden", "true");
    svg.style.cssText = "position:fixed;width:0;height:0;pointer-events:none";
    defs = document.createElementNS(NS, "defs");
    svg.append(defs);
    document.body.prepend(svg);
    return defs;
  }

  function filterId(w, h, r, bezel, depth, chroma) {
    const id = `lgf-${w}x${h}-${Math.round(r)}-${bezel}-${Math.round(depth * 10)}-${Math.round(chroma * 100)}`;
    if (made.has(id)) return id;
    made.add(id);
    const url = makeMap(w, h, r, bezel, depth);
    const full = 2 * depth * 1.05;
    const channel = (name, matrix, scale) =>
      `<feDisplacementMap in="SourceGraphic" in2="map" scale="${scale.toFixed(2)}" xChannelSelector="R" yChannelSelector="G" result="d${name}"/>` +
      `<feColorMatrix in="d${name}" type="matrix" values="${matrix}" result="c${name}"/>`;
    ensureDefs().insertAdjacentHTML(
      "beforeend",
      `<filter id="${id}" x="0" y="0" width="1" height="1" color-interpolation-filters="sRGB">` +
        `<feImage href="${url}" preserveAspectRatio="none" result="map"/>` +
        channel("R", "1 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 1 0", full * (1 + chroma)) +
        channel("G", "0 0 0 0 0  0 1 0 0 0  0 0 0 0 0  0 0 0 1 0", full) +
        channel("B", "0 0 0 0 0  0 0 0 0 0  0 0 1 0 0  0 0 0 1 0", full * (1 - chroma)) +
        `<feComposite in="cR" in2="cG" operator="arithmetic" k1="0" k2="1" k3="1" k4="0" result="cRG"/>` +
        `<feComposite in="cRG" in2="cB" operator="arithmetic" k1="0" k2="1" k3="1" k4="0"/>` +
        `</filter>`
    );
    return id;
  }

  function apply(el) {
    const rw = Math.round(el.offsetWidth);
    const rh = Math.round(el.offsetHeight);
    if (rw < 16 || rh < 16) return;
    // Sizes snap to 4px so a window drag reuses maps; the map stretches to fit the element.
    const w = Math.max(16, Math.round(rw / 4) * 4);
    const h = Math.max(16, Math.round(rh / 4) * 4);
    let r = parseFloat(getComputedStyle(el).borderTopLeftRadius);
    if (!Number.isFinite(r)) r = Math.min(w, h) / 2;
    r = Math.min(r, w / 2, h / 2);
    const panel = el.dataset.lg === "panel";
    const bezel = Math.round(Math.max(6, Math.min(panel ? 28 : 18, Math.min(w, h) * (panel ? 0.5 : 0.46))));
    const depth = bezel * (panel ? 0.5 : 0.7);
    const chroma = panel ? 0.04 : 0.06;
    const id = filterId(w, h, r, bezel, depth, chroma);
    el.style.setProperty("--lg-refract", `url(#${id})`);
  }

  // Drop maps no element uses any more (window drags create many sizes).
  function collect() {
    if (made.size < 36 || !defs) return;
    const used = new Set();
    document.querySelectorAll(".lg").forEach((node) => {
      const m = /#([^)"']+)/.exec(node.style.getPropertyValue("--lg-refract"));
      if (m) used.add(m[1]);
    });
    for (const id of [...made]) {
      if (used.has(id)) continue;
      const f = defs.querySelector("#" + CSS.escape(id));
      if (f) f.remove();
      made.delete(id);
    }
  }

  let frame = 0;
  const pending = new Set();
  function flush() {
    frame = 0;
    for (const el of pending) if (el.isConnected) apply(el);
    pending.clear();
    collect();
  }
  function queue(el) {
    pending.add(el);
    if (!frame) frame = requestAnimationFrame(flush);
  }

  const watched = new WeakSet();
  // The first pass is immediate; later resizes wait for the size to settle.
  function settle(el) {
    if (!el.style.getPropertyValue("--lg-refract")) {
      queue(el);
      return;
    }
    clearTimeout(el._lgTimer);
    el._lgTimer = setTimeout(() => queue(el), 90);
  }
  const resizer = typeof ResizeObserver === "function" ? new ResizeObserver((list) => list.forEach((e) => settle(e.target))) : null;
  function attach(el) {
    if (watched.has(el) || !resizer) return;
    watched.add(el);
    resizer.observe(el);
    queue(el);
  }
  function scan(root) {
    if (root.matches && root.matches(".lg:not(.lg-lite)")) attach(root);
    if (root.querySelectorAll) root.querySelectorAll(".lg:not(.lg-lite)").forEach(attach);
  }

  function start() {
    document.documentElement.classList.toggle("lg-optics", chromium);
    if (chromium) {
      scan(document.body);
      new MutationObserver((list) => {
        for (const m of list) for (const n of m.addedNodes) if (n.nodeType === 1) scan(n);
      }).observe(document.body, { childList: true, subtree: true });
    }
    document.addEventListener(
      "pointermove",
      (e) => {
        const g = e.target.closest && e.target.closest(".lg");
        if (!g) return;
        const b = g.getBoundingClientRect();
        g.style.setProperty("--mx", e.clientX - b.left + "px");
        g.style.setProperty("--my", e.clientY - b.top + "px");
      },
      { passive: true }
    );
  }

  return { start };
})();

LG.start();
renderAll();
boot();
