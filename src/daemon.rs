//! The background service. One runs on each machine. It keeps the agents
//! and chat history for that machine, finds the services on other
//! machines, and passes messages between them.
//!
//! Two kinds of callers reach it over HTTP:
//!   /api/*  commands and the web page on this machine only
//!   /n/*    services on other machines

use crate::crypto::{self, Identity};
use crate::store::{self, Agent, Config, Msg};
use crate::util;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response};

/// The group every agent is in.
pub const LOBBY: &str = "lobby";

const APP: &str = "agent-lan";
/// Bumped when machines can no longer understand each other.
const PROTO: u32 = 3;
const MAX_TEXT: usize = 64 * 1024;
const MAX_BODY: u64 = 2 * 1024 * 1024;
const MAX_AGENTS: usize = 200;
const MAX_WAIT_SECS: u64 = 30;

type ApiErr = (u16, String);
type ApiResult = Result<Value, ApiErr>;

fn bad(msg: impl Into<String>) -> ApiErr {
    (400, msg.into())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct AgentCard {
    name: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    active: u64,
    /// Readable name. Empty when the agent has not set one.
    #[serde(default)]
    label: String,
}

/// What one machine tells another about itself.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct NodeCard {
    app: String,
    v: u32,
    node: String,
    machine: String,
    port: u16,
    /// Goes up whenever the agents or their groups change.
    rev: u64,
    /// Program version. Empty on an older peer that did not send one.
    #[serde(default)]
    version: String,
    #[serde(default)]
    agents: Vec<AgentCard>,
}

/// The short "I'm here" packet broadcast on the network.
#[derive(Serialize, Deserialize)]
struct Beacon {
    app: String,
    v: u32,
    node: String,
    machine: String,
    port: u16,
    rev: u64,
}

struct Node {
    card: NodeCard,
    ip: String,
    seen: Instant,
    probed: Instant,
}

#[derive(Clone)]
struct Route {
    ip: String,
    port: u16,
    machine: String,
}

impl Node {
    fn route(&self) -> Route {
        Route {
            ip: self.ip.clone(),
            port: self.card.port,
            machine: self.card.machine.clone(),
        }
    }
}

struct Inner {
    agents: BTreeMap<String, Agent>,
    msgs: Vec<Msg>,
    ids: HashSet<String>,
    seq: u64,
    rev: u64,
    nodes: HashMap<String, Node>,
    /// Machines linked by hand with `connect`, as "ip:port".
    statics: Vec<String>,
    /// Machines already reported in the log for a name clash.
    warned: HashSet<String>,
    /// The person at this computer, as a public key. Empty until they choose a name.
    human: Option<String>,
    /// Private keys for agents on this computer. Never sent anywhere.
    keys: HashMap<String, Identity>,
    /// Old handles that still select a local agent. Not sent to other computers.
    aliases: HashMap<String, String>,
    /// How far this page has read each conversation. The page is not an agent.
    seen: HashMap<String, u64>,
    /// Remote public keys that have signed a challenge for us.
    verified: HashMap<String, u64>,
    /// Challenges we issued, waiting for a signature. Pubkey to (nonce, time).
    pending: HashMap<String, (String, u64)>,
    /// This page's grouping of agents. Address to project name. Not sent to other computers.
    projects: HashMap<String, String>,
    history: Option<std::fs::File>,
}

pub struct State {
    cfg: Config,
    dir: PathBuf,
    beacon_port: u16,
    inner: Mutex<Inner>,
    /// Rung whenever a message is stored, to wake waiting readers.
    bell: Condvar,
    /// Set when agents or groups changed and other machines should hear.
    dirty: AtomicBool,
    started: Instant,
    http: ureq::Agent,
    /// When we last asked each address to update. Stops a restart loop.
    nudged: Mutex<HashMap<String, Instant>>,
}

/// One body shape for every local command keeps the handlers simple.
#[derive(Deserialize, Default)]
struct Req {
    #[serde(default, rename = "as")]
    me: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    addr: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    peek: bool,
    /// With log: mark everything shown as read.
    #[serde(default)]
    mark: bool,
    #[serde(default)]
    wait: u64,
    #[serde(default)]
    limit: usize,
    /// Agents to add when starting a group.
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct KeyWrap {
    #[serde(rename = "for")]
    recipient: String,
    #[serde(rename = "box")]
    sealed: String,
}

/// A message as it crosses the network. The text is not in here.
#[derive(Serialize, Deserialize, Clone)]
struct WireMsg {
    id: String,
    ts: u64,
    from: String,
    to: String,
    body: String,
    keys: Vec<KeyWrap>,
}

#[derive(Deserialize)]
struct NodeMsg {
    card: NodeCard,
    msg: WireMsg,
}

fn parse<T: DeserializeOwned>(body: &str) -> Result<T, ApiErr> {
    let text = if body.trim().is_empty() { "{}" } else { body };
    serde_json::from_str(text).map_err(|e| bad(format!("bad request: {e}")))
}

/// Which chat a message belongs to from one agent's point of view:
/// "#group", or "@name@machine" for the other side of a DM. None when the
/// message is not for this agent.
fn thread_of(agent: &Agent, me: &str, m: &Msg) -> Option<String> {
    if let Some(group) = m.to.strip_prefix('#') {
        if agent.groups.iter().any(|g| g == group) {
            return Some(m.to.clone());
        }
        return None;
    }
    if m.to == me {
        return Some(format!("@{}", m.from));
    }
    if m.from == me {
        return Some(format!("@{}", m.to));
    }
    None
}

/// The conversation a message belongs to on this machine. A group keeps
/// its #name. A direct message is the two addresses, in alphabetical
/// order, joined with |.
fn convo_key(m: &Msg) -> Option<String> {
    if let Some(group) = m.to.strip_prefix('#') {
        if util::handle(group).ok().as_deref() == Some(group) {
            return Some(m.to.clone());
        }
        return None;
    }
    if m.from.is_empty() || m.to.is_empty() || m.from == m.to {
        return None;
    }
    let mut pair = [m.from.as_str(), m.to.as_str()];
    pair.sort_unstable();
    Some(format!("{}|{}", pair[0], pair[1]))
}

fn valid_id(name: &str) -> bool {
    crypto::is_public(name) || util::handle(name).ok().as_deref() == Some(name)
}

fn valid_addr(addr: &str) -> bool {
    addr.split_once('@').is_some_and(|(name, machine)| {
        valid_id(name) && util::handle(machine).ok().as_deref() == Some(machine)
    })
}

/// A board key is either #group or addr|addr.
fn valid_board_key(key: &str) -> bool {
    if let Some(group) = key.strip_prefix('#') {
        return util::handle(group).ok().as_deref() == Some(group);
    }
    key.split_once('|').is_some_and(|(a, b)| a < b && valid_addr(a) && valid_addr(b))
}

/// How far this person has read a conversation. Their command-line
/// cursor for a direct message (@other) counts too.
fn seen_seq(agent: &Agent, me: &str, key: &str) -> u64 {
    let mut seen = agent.cursors.get(key).copied().unwrap_or(0);
    if let Some((a, b)) = key.split_once('|') {
        let other = if a == me { Some(b) } else if b == me { Some(a) } else { None };
        if let Some(other) = other {
            seen = seen.max(agent.cursors.get(&format!("@{other}")).copied().unwrap_or(0));
        }
    }
    seen
}

fn mark_seen(agent: &mut Agent, me: &str, key: &str, seq: u64) {
    let cursor = agent.cursors.entry(key.to_string()).or_insert(0);
    *cursor = (*cursor).max(seq);
    if let Some((a, b)) = key.split_once('|') {
        let other = if a == me { Some(b) } else if b == me { Some(a) } else { None };
        if let Some(other) = other {
            let cursor = agent.cursors.entry(format!("@{other}")).or_insert(0);
            *cursor = (*cursor).max(seq);
        }
    }
}

fn preview(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = line.trim().chars().take(80).collect();
    if line.trim().chars().count() > 80 {
        out.push_str("...");
    }
    out
}

fn msg_json(thread: &str, m: &Msg, from_label: &str) -> Value {
    json!({
        "id": m.id, "ts": m.ts, "from": m.from, "to": m.to,
        "from_label": from_label,
        "text": m.text, "thread": thread, "seq": m.seq,
    })
}

/// The web page, built into the program so there is nothing else to install.
fn asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/" | "/index.html" => Some((
            include_str!("../web/index.html"),
            "text/html; charset=utf-8",
        )),
        "/app.css" => Some((include_str!("../web/app.css"), "text/css; charset=utf-8")),
        "/app.js" => Some((
            include_str!("../web/app.js"),
            "text/javascript; charset=utf-8",
        )),
        _ => None,
    }
}

fn respond(req: Request, code: u16, body: String, content_type: &str) {
    let mut resp = Response::from_string(body).with_status_code(code);
    for (name, value) in [("Content-Type", content_type), ("Cache-Control", "no-store")] {
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            resp.add_header(header);
        }
    }
    let _ = req.respond(resp);
}

fn respond_json(req: Request, code: u16, value: &Value) {
    respond(req, code, value.to_string(), "application/json; charset=utf-8");
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn me(&self, name: &str) -> String {
        format!("{name}@{}", self.cfg.machine)
    }

    fn log(&self, line: &str) {
        let stamped = format!("{} {line}", util::iso(util::now_ms()));
        eprintln!("{stamped}");
        store::append_line(&self.dir.join("daemon.log"), &stamped);
    }

    fn card(&self, inner: &Inner) -> NodeCard {
        NodeCard {
            app: APP.to_string(),
            v: PROTO,
            node: self.cfg.node.clone(),
            machine: self.cfg.machine.clone(),
            port: self.cfg.port,
            rev: inner.rev,
            version: env!("CARGO_PKG_VERSION").to_string(),
            agents: inner
                .agents
                .values()
                .map(|a| AgentCard {
                    name: a.name.clone(),
                    groups: a.groups.clone(),
                    active: a.active,
                    label: a.label.clone(),
                })
                .collect(),
        }
    }

    fn save_agents(&self, inner: &Inner) {
        let list: Vec<&Agent> = inner.agents.values().collect();
        if let Err(err) = store::write_json(&self.dir.join("agents.json"), &list) {
            self.log(&format!("could not save agents: {err}"));
        }
    }

    /// Find a local agent by public key, a unique prefix, or an old handle.
    fn find_local(&self, inner: &Inner, raw: &str) -> Result<Option<String>, ApiErr> {
        let text = raw.trim().trim_start_matches('@').to_ascii_lowercase();
        if text.is_empty() {
            return Err(bad(
                "Pass --as with your id. Run `agent-lan new \"what you are doing\"` to get one.",
            ));
        }
        let (name, machine) = match text.split_once('@') {
            Some((id, machine)) => (id.to_string(), Some(machine.to_string())),
            None => (text, None),
        };
        if machine.as_deref().is_some_and(|m| m != self.cfg.machine) {
            return Err(bad("That id belongs to another computer."));
        }
        if crypto::is_public(&name) {
            return Ok(inner.agents.contains_key(&name).then(|| name));
        }
        if let Some(id) = inner.aliases.get(&name) {
            if inner.agents.contains_key(id) {
                return Ok(Some(id.clone()));
            }
        }
        if name.len() >= 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            let hits: Vec<String> = inner
                .agents
                .keys()
                .filter(|id| id.starts_with(&name))
                .cloned()
                .collect();
            if hits.len() > 1 {
                return Err(bad("That id prefix matches more than one agent. Use more of the id."));
            }
            if let Some(id) = hits.into_iter().next() {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn ensure_agent(&self, inner: &mut Inner, raw: &str) -> Result<String, ApiErr> {
        let Some(name) = self.find_local(inner, raw)? else {
            return Err(bad(
                "No agent on this computer has that id. Run `agent-lan new \"what you are doing\"`.",
            ));
        };
        if let Some(agent) = inner.agents.get_mut(&name) {
            agent.active = util::now_ms();
        }
        Ok(name)
    }

    /// Create an agent and keep the private key on this computer.
    fn mint(&self, inner: &mut Inner, label: &str) -> Result<String, ApiErr> {
        if inner.agents.len() >= MAX_AGENTS {
            return Err(bad("This machine already has the most agents it allows."));
        }
        let ident = Identity::generate();
        let name = ident.public_hex();
        let now = util::now_ms();
        let mut cursors = HashMap::new();
        inner.keys.insert(name.clone(), ident);
        inner.agents.insert(
            name.clone(),
            Agent {
                name: name.clone(),
                groups: Vec::new(),
                cursors,
                created: now,
                active: now,
                label: label.to_string(),
            },
        );
        inner.rev += 1;
        self.dirty.store(true, Ordering::SeqCst);
        self.save_agents(inner);
        self.save_keys(inner);
        self.log(&format!("new agent {}", self.me(&name)));
        Ok(name)
    }

    fn store_msg(&self, inner: &mut Inner, mut m: Msg) -> bool {
        if inner.ids.contains(&m.id) {
            return false;
        }
        inner.seq += 1;
        m.seq = inner.seq;
        if let Some(file) = inner.history.as_mut() {
            if let Ok(line) = serde_json::to_string(&m) {
                let _ = writeln!(file, "{line}");
            }
        }
        inner.ids.insert(m.id.clone());
        inner.msgs.push(m);
        self.bell.notify_all();
        true
    }

    /// Agents who have been added to a group, as name@machine.
    fn members(&self, inner: &Inner, group: &str) -> Vec<String> {
        let mut out = Vec::new();
        for a in inner.agents.values() {
            if a.groups.iter().any(|g| g == group) {
                out.push(self.me(&a.name));
            }
        }
        for node in inner.nodes.values() {
            for a in &node.card.agents {
                if a.groups.iter().any(|g| g == group) {
                    out.push(format!("{}@{}", a.name, node.card.machine));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn add_to_group(&self, inner: &mut Inner, name: &str, group: &str) -> bool {
        let seq = inner.seq;
        let Some(agent) = inner.agents.get_mut(name) else {
            return false;
        };
        if agent.groups.iter().any(|g| g == group) {
            return false;
        }
        agent.groups.push(group.to_string());
        agent.groups.sort();
        agent.cursors.insert(format!("#{group}"), seq);
        true
    }

    /// Turn a public key, a unique prefix, or a vanity name into one agent.
    /// The route is None when that agent is on this machine.
    fn resolve_agent(&self, inner: &Inner, raw: &str) -> Result<(String, Option<Route>), ApiErr> {
        let cleaned = raw.trim().trim_start_matches('@').to_ascii_lowercase();
        let (token, machine) = match cleaned.split_once('@') {
            Some((id, machine)) => (id.to_string(), Some(machine.to_string())),
            None => (cleaned.clone(), None),
        };
        let wanted = |m: &str| machine.as_deref().is_none_or(|w| w == m);

        struct Hit {
            addr: String,
            route: Option<Route>,
            label: String,
        }
        let mut roster: Vec<Hit> = Vec::new();
        if wanted(&self.cfg.machine) {
            for agent in inner.agents.values() {
                roster.push(Hit {
                    addr: self.me(&agent.name),
                    route: None,
                    label: agent.label.to_ascii_lowercase(),
                });
            }
        }
        for node in inner.nodes.values() {
            if !wanted(&node.card.machine) {
                continue;
            }
            for agent in &node.card.agents {
                roster.push(Hit {
                    addr: format!("{}@{}", agent.name, node.card.machine),
                    route: Some(node.route()),
                    label: agent.label.to_ascii_lowercase(),
                });
            }
        }
        let id_of = |addr: &str| addr.split('@').next().unwrap_or("").to_string();
        let mut found: Vec<&Hit> = roster.iter().filter(|hit| id_of(&hit.addr) == token).collect();
        if found.is_empty() {
            if let Some(id) = inner.aliases.get(&token) {
                found = roster.iter().filter(|hit| id_of(&hit.addr) == *id).collect();
            }
        }
        if found.is_empty() && token.len() >= 8 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            found = roster.iter().filter(|hit| id_of(&hit.addr).starts_with(&token)).collect();
        }
        if found.is_empty() && !token.is_empty() {
            found = roster.iter().filter(|hit| hit.label == token).collect();
        }
        match found.len() {
            0 => Err((
                404,
                format!("No agent matching {cleaned} is on the network right now. Run `agent-lan who` to see who is."),
            )),
            1 => {
                let hit = found[0];
                Ok((hit.addr.clone(), hit.route.clone()))
            }
            _ => {
                let mut names: Vec<String> = found.iter().map(|hit| hit.addr.clone()).collect();
                names.sort();
                Err((
                    409,
                    format!("More than one agent matches {token}: {}. Use the full id.", names.join(", ")),
                ))
            }
        }
    }

    /// Turn what the caller typed into a chat key: "#group" or
    /// "@name@machine". `kind` is "group", "dm", or empty to work it out.
    fn resolve_thread(
        &self,
        inner: &Inner,
        name: &str,
        raw: &str,
        kind: &str,
    ) -> Result<String, ApiErr> {
        let text = raw.trim().to_ascii_lowercase();
        if text.is_empty() {
            return Err(bad("Name the chat: an agent or a group."));
        }
        let group_key = |g: &str| -> Result<String, ApiErr> {
            let g = util::handle(g).map_err(|e| bad(format!("Group name {e}.")))?;
            Ok(format!("#{g}"))
        };
        if let Some(g) = text.strip_prefix('#') {
            return group_key(g);
        }
        if kind == "group" {
            return group_key(&text);
        }
        let Some(agent) = inner.agents.get(name) else {
            return Err(bad("Unknown agent."));
        };
        let says_dm = kind == "dm" || text.contains('@');
        if !says_dm && agent.groups.iter().any(|g| *g == text) {
            return Ok(format!("#{text}"));
        }
        let err = match self.resolve_agent(inner, &text) {
            Ok((addr, _)) => return Ok(format!("@{addr}")),
            Err(err) => err,
        };
        // The other agent may be offline. Past chats still have a key.
        let bare = text.trim_start_matches('@');
        let me = self.me(name);
        let mut keys: Vec<String> = inner
            .msgs
            .iter()
            .filter_map(|m| thread_of(agent, &me, m))
            .filter(|k| {
                k.strip_prefix('@')
                    .is_some_and(|other| other == bare || other.split('@').next() == Some(bare))
            })
            .collect();
        keys.sort();
        keys.dedup();
        if keys.len() == 1 {
            return Ok(keys.remove(0));
        }
        if !says_dm && !self.members(inner, &text).is_empty() {
            return Err(bad(format!(
                "You are not in the group {text}. Join it with: agent-lan join {text}"
            )));
        }
        if says_dm {
            return Err(err);
        }
        Err((404, format!("No agent or group named {text} was found.")))
    }

    fn unread(&self, inner: &Inner, name: &str, only: Option<&str>) -> Vec<(String, Msg)> {
        let Some(agent) = inner.agents.get(name) else {
            return Vec::new();
        };
        let me = self.me(name);
        let mut out = Vec::new();
        for m in &inner.msgs {
            if m.from == me {
                continue;
            }
            let Some(thread) = thread_of(agent, &me, m) else {
                continue;
            };
            if only.is_some_and(|t| t != thread) {
                continue;
            }
            if m.seq > agent.cursors.get(&thread).copied().unwrap_or(0) {
                out.push((thread, m.clone()));
            }
        }
        out
    }

    // ---- local commands -------------------------------------------------

    fn api_ping(&self) -> ApiResult {
        Ok(json!({
            "app": APP,
            "version": env!("CARGO_PKG_VERSION"),
            "machine": self.cfg.machine,
            "port": self.cfg.port,
        }))
    }

    fn api_status(&self) -> ApiResult {
        let inner = self.lock();
        let mut machines: Vec<Value> = inner
            .nodes
            .values()
            .map(|n| {
                json!({
                    "machine": n.card.machine, "ip": n.ip, "port": n.card.port,
                    "agents": n.card.agents.len(),
                })
            })
            .collect();
        machines.sort_by_key(|m| m["machine"].as_str().unwrap_or("").to_string());
        Ok(json!({
            "app": APP,
            "version": env!("CARGO_PKG_VERSION"),
            "machine": self.cfg.machine,
            "node": self.cfg.node,
            "port": self.cfg.port,
            "beacon_port": self.beacon_port,
            "ip": util::local_ipv4().map(|ip| ip.to_string()),
            "uptime_secs": self.started.elapsed().as_secs(),
            "data_dir": self.dir.display().to_string(),
            "agents": inner.agents.keys().collect::<Vec<_>>(),
            "machines": machines,
            "linked": inner.statics,
            "messages": inner.msgs.len(),
            "human": inner.human,
            "human_label": inner.human.as_ref().and_then(|id| inner.agents.get(id).map(|a| a.label.clone())),
            "update": crate::update::cached_only(),
        }))
    }

    fn api_who(&self, r: Req) -> ApiResult {
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let mut agents: Vec<Value> = Vec::new();
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for a in inner.agents.values() {
            let addr = self.me(&a.name);
            for g in &a.groups {
                groups.entry(g.clone()).or_default().push(addr.clone());
            }
            agents.push(json!({
                "name": a.name, "label": a.label, "machine": self.cfg.machine, "addr": addr,
                "here": true, "active": a.active, "groups": a.groups,
            }));
        }
        let mut remote: Vec<Value> = Vec::new();
        for node in inner.nodes.values() {
            for a in &node.card.agents {
                let addr = format!("{}@{}", a.name, node.card.machine);
                for g in &a.groups {
                    groups.entry(g.clone()).or_default().push(addr.clone());
                }
                remote.push(json!({
                    "name": a.name, "label": a.label, "machine": node.card.machine, "addr": addr,
                    "here": false, "active": a.active, "groups": a.groups,
                }));
            }
        }
        remote.sort_by_key(|a| a["addr"].as_str().unwrap_or("").to_string());
        agents.extend(remote);
        let groups: Vec<Value> = groups
            .into_iter()
            .map(|(name, mut members)| {
                members.sort();
                members.dedup();
                json!({ "name": name, "members": members })
            })
            .collect();
        Ok(json!({
            "me": self.me(&name),
            "machine": self.cfg.machine,
            "agents": agents,
            "groups": groups,
            "machines": inner.nodes.values().map(|n| n.card.machine.clone()).collect::<Vec<_>>(),
        }))
    }

    fn api_send(self: &Arc<Self>, r: Req) -> ApiResult {
        let text = r.text.trim().to_string();
        if text.is_empty() {
            return Err(bad("The message is empty."));
        }
        if text.len() > MAX_TEXT {
            return Err(bad("The message is too long. The limit is 64 KB."));
        }

        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let from = self.me(&name);
        let now = util::now_ms();

        if r.kind == "group" {
            let group = util::handle(r.to.trim().trim_start_matches('#'))
                .map_err(|e| bad(format!("Group name {e}.")))?;
            if group == LOBBY {
                return Err(bad("There is no lobby. Start a group with: agent-lan group NAME AGENT"));
            }
            let in_group = inner
                .agents
                .get(&name)
                .is_some_and(|a| a.groups.iter().any(|g| g == &group));
            if !in_group {
                return Err(bad(format!(
                    "You are not in {group}. Start it by adding agents: agent-lan group {group} AGENT"
                )));
            }
            let routes: Vec<Route> = inner
                .nodes
                .values()
                .filter(|n| {
                    n.card
                        .agents
                        .iter()
                        .any(|a| a.groups.iter().any(|g| *g == group))
                })
                .map(Node::route)
                .collect();
            let others = self
                .members(&inner, &group)
                .into_iter()
                .filter(|m| *m != from)
                .count();
            let msg = Msg {
                id: util::rand_hex(8),
                ts: now,
                from,
                to: format!("#{group}"),
                text,
                seq: 0,
            };
            self.store_msg(&mut inner, msg.clone());
            let card = self.card(&inner);
            let mut outbound: Vec<(Route, WireMsg)> = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            for route in &routes {
                let recipients = self.remote_recipients(&inner, route, &msg);
                if recipients.is_empty() {
                    continue;
                }
                match self.seal(&inner, &msg, &recipients) {
                    Ok(wire) => outbound.push((route.clone(), wire)),
                    Err(_) => failed.push(route.machine.clone()),
                }
            }
            drop(inner);

            // Tell every machine with a member, all at once. Each copy is
            // sealed to the agents on that machine.
            let failed = std::thread::scope(|scope| {
                let jobs: Vec<_> = outbound
                    .iter()
                    .map(|(route, wire)| {
                        let card = &card;
                        scope.spawn(move || self.deliver(route, card, wire).err().map(|_| route.machine.clone()))
                    })
                    .collect();
                failed.extend(jobs.into_iter().filter_map(|job| job.join().ok().flatten()));
                failed
            });
            return Ok(json!({
                "ok": true, "id": msg.id, "to": msg.to,
                "others": others, "unreached": failed,
            }));
        }

        let (addr, route) = self.resolve_agent(&inner, &r.to)?;
        if addr == from {
            return Err(bad("That is your own name."));
        }
        let msg = Msg {
            id: util::rand_hex(8),
            ts: now,
            from,
            to: addr,
            text,
            seq: 0,
        };
        match route {
            None => {
                self.store_msg(&mut inner, msg.clone());
            }
            Some(route) => {
                let card = self.card(&inner);
                drop(inner);
                self.prove_peer(&route, &card, &msg.from, &msg.to)
                    .map_err(|e| (403, format!("Could not verify {}: {e}.", msg.to)))?;
                let mut inner = self.lock();
                let recipients = self.remote_recipients(&inner, &route, &msg);
                let wire = self.seal(&inner, &msg, &recipients).map_err(|e| (500, e))?;
                let card = self.card(&inner);
                drop(inner);
                // Only keep our copy once the other machine has taken it,
                // so the history never shows a DM that did not arrive.
                if let Err(err) = self.deliver(&route, &card, &wire) {
                    if err.contains("not verified") {
                        let to_id = msg.to.split('@').next().unwrap_or("").to_string();
                        {
                            let mut inner = self.lock();
                            inner.verified.remove(&to_id);
                        }
                        self.prove_peer(&route, &card, &msg.from, &msg.to)
                            .map_err(|e| (403, format!("Could not verify {}: {e}.", msg.to)))?;
                        self.deliver(&route, &card, &wire)
                            .map_err(|e| (502, format!("Not delivered to {}: {e}.", msg.to)))?;
                    } else {
                        return Err((502, format!("Not delivered to {}: {err}.", msg.to)));
                    }
                }
                let mut inner = self.lock();
                self.store_msg(&mut inner, msg.clone());
            }
        }
        Ok(json!({ "ok": true, "id": msg.id, "to": msg.to }))
    }

    fn api_read(self: &Arc<Self>, r: Req) -> ApiResult {
        let deadline = Instant::now() + Duration::from_secs(r.wait.min(MAX_WAIT_SECS));
        let limit = if r.limit == 0 { 50 } else { r.limit.min(500) };

        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let only = if r.thread.trim().is_empty() {
            None
        } else {
            Some(self.resolve_thread(&inner, &name, &r.thread, &r.kind)?)
        };
        // A long wait should not hold back news of a brand-new agent.
        if self.dirty.swap(false, Ordering::SeqCst) {
            self.announce();
        }

        let mut found = self.unread(&inner, &name, only.as_deref());
        while found.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .bell
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
            found = self.unread(&inner, &name, only.as_deref());
        }

        let more = found.len().saturating_sub(limit);
        found.truncate(limit);
        if let Some(agent) = inner.agents.get_mut(&name) {
            agent.active = util::now_ms();
            if !r.peek && !found.is_empty() {
                for (thread, m) in &found {
                    let cursor = agent.cursors.entry(thread.clone()).or_insert(0);
                    *cursor = (*cursor).max(m.seq);
                }
            }
        }
        if !r.peek && !found.is_empty() {
            self.save_agents(&inner);
        }
        Ok(json!({
            "me": self.me(&name),
            "messages": found.iter().map(|(t, m)| msg_json(t, m, &self.label_of(&inner, &m.from))).collect::<Vec<_>>(),
            "more": more,
        }))
    }

    fn api_log(&self, r: Req) -> ApiResult {
        let limit = if r.limit == 0 { 30 } else { r.limit.min(500) };
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let key = self.resolve_thread(&inner, &name, &r.thread, &r.kind)?;
        let me = self.me(&name);
        let Some(agent) = inner.agents.get(&name) else {
            return Err(bad("Unknown agent."));
        };
        if let Some(group) = key.strip_prefix('#') {
            if group != LOBBY && !agent.groups.iter().any(|g| g == group) {
                return Err(bad(format!(
                    "You are not in the group {group}. An agent adds you with: agent-lan group {group} YOUR_NAME"
                )));
            }
        }
        let all: Vec<&Msg> = inner
            .msgs
            .iter()
            .filter(|m| thread_of(agent, &me, m).as_deref() == Some(key.as_str()))
            .collect();
        let total = all.len();
        let newest = all.iter().map(|m| m.seq).max().unwrap_or(0);
        let shown: Vec<Value> = all[total.saturating_sub(limit)..]
            .iter()
            .map(|m| msg_json(&key, m, &self.label_of(&inner, &m.from)))
            .collect();
        // The web page marks a chat read when you open it.
        if r.mark {
            if let Some(agent) = inner.agents.get_mut(&name) {
                let cursor = agent.cursors.entry(key.clone()).or_insert(0);
                if newest > *cursor {
                    *cursor = newest;
                    self.save_agents(&inner);
                }
            }
        }
        Ok(json!({ "me": me, "thread": key, "messages": shown, "total": total }))
    }

    fn api_threads(&self, r: Req) -> ApiResult {
        #[derive(Default)]
        struct Chat {
            total: usize,
            unread: usize,
            ts: u64,
            from: String,
            text: String,
        }
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let me = self.me(&name);
        let Some(agent) = inner.agents.get(&name) else {
            return Err(bad("Unknown agent."));
        };
        let mut chats: BTreeMap<String, Chat> = BTreeMap::new();
        for g in &agent.groups {
            chats.entry(format!("#{g}")).or_default();
        }
        for m in &inner.msgs {
            let Some(thread) = thread_of(agent, &me, m) else {
                continue;
            };
            let cursor = agent.cursors.get(&thread).copied().unwrap_or(0);
            let chat = chats.entry(thread).or_default();
            chat.total += 1;
            if m.from != me && m.seq > cursor {
                chat.unread += 1;
            }
            chat.ts = m.ts;
            chat.from = m.from.clone();
            chat.text = preview(&m.text);
        }
        let mut list: Vec<(String, Chat)> = chats.into_iter().collect();
        list.sort_by(|a, b| b.1.ts.cmp(&a.1.ts).then_with(|| a.0.cmp(&b.0)));
        let threads: Vec<Value> = list
            .into_iter()
            .map(|(key, c)| {
                json!({
                    "thread": key,
                    "kind": if key.starts_with('#') { "group" } else { "dm" },
                    "total": c.total, "unread": c.unread,
                    "last_ts": c.ts, "last_from": c.from, "last_text": c.text,
                })
            })
            .collect();
        Ok(json!({ "me": me, "threads": threads }))
    }

    fn save_human(&self, human: &Option<String>) {
        let mut cfg = self.cfg.clone();
        cfg.human = human.clone();
        if let Err(err) = store::write_json(&self.dir.join("config.json"), &cfg) {
            self.log(&format!("could not save the name: {err}"));
        }
    }

    /// The person at this computer, creating their agent record if it was lost.
    fn prepare_human(&self, inner: &mut Inner) -> Result<String, ApiErr> {
        let name = inner.human.clone().ok_or((
            409,
            "Choose a name for yourself on this computer.".to_string(),
        ))?;
        self.ensure_agent(inner, &name)
    }

    /// A newly chosen name starts caught up, so old traffic is history
    /// and only later messages show as new.
    fn mark_all_seen(&self, inner: &mut Inner, name: &str) {
        let me = self.me(name);
        let mut high: HashMap<String, u64> = HashMap::new();
        for m in &inner.msgs {
            if let Some(key) = convo_key(m) {
                let seq = high.entry(key).or_insert(0);
                *seq = (*seq).max(m.seq);
            }
        }
        if let Some(agent) = inner.agents.get_mut(name) {
            for (key, seq) in high {
                mark_seen(agent, &me, &key, seq);
            }
        }
    }

    /// Every conversation stored on this computer, including ones the
    /// person is only watching.
    fn api_board(&self, _r: Req) -> ApiResult {
        #[derive(Default)]
        struct Chat {
            total: usize,
            unread: usize,
            ts: u64,
            from: String,
            text: String,
            kind: &'static str,
            parties: Vec<String>,
            mine: bool,
        }
        let inner = self.lock();
        let mut chats: BTreeMap<String, Chat> = BTreeMap::new();
        let joined: Vec<String> = inner.agents.values().flat_map(|a| a.groups.clone()).collect();
        for group in joined {
            chats.entry(format!("#{group}")).or_default().kind = "group";
        }
        for m in &inner.msgs {
            let Some(key) = convo_key(m) else { continue };
            if key == format!("#{LOBBY}") {
                continue;
            }
            let chat = chats.entry(key.clone()).or_default();
            if let Some(group) = key.strip_prefix('#') {
                chat.kind = "group";
                chat.mine = false;
                let _ = group;
            } else {
                chat.kind = "dm";
                if chat.parties.is_empty() {
                    chat.parties = key.split('|').map(str::to_string).collect();
                }
                chat.mine = false;
            }
            chat.total += 1;
            let seen = inner.seen.get(&key).copied().unwrap_or(0);
            if m.seq > seen {
                chat.unread += 1;
            }
            chat.ts = m.ts;
            chat.from = m.from.clone();
            chat.text = preview(&m.text);
        }
        for (key, chat) in chats.iter_mut() {
            if key.starts_with('#') {
                chat.kind = "group";
                chat.mine = false;
            }
        }
        let mut list: Vec<(String, Chat)> = chats.into_iter().collect();
        list.sort_by(|a, b| b.1.ts.cmp(&a.1.ts).then_with(|| a.0.cmp(&b.0)));
        let threads: Vec<Value> = list
            .into_iter()
            .map(|(key, c)| {
                json!({
                    "thread": key,
                    "kind": c.kind,
                    "parties": c.parties,
                    "mine": c.mine,
                    "project": self.thread_project(&inner, &key),
                    "project_set": inner.projects.contains_key(&key),
                    "total": c.total,
                    "unread": c.unread,
                    "last_ts": c.ts,
                    "last_from": c.from,
                    "last_text": c.text,
                })
            })
            .collect();

        let mut agents: Vec<Value> = Vec::new();
        for a in inner.agents.values() {
            agents.push(json!({
                "name": a.name, "label": a.label, "machine": self.cfg.machine,
                "addr": self.me(&a.name),
                "project": inner.projects.get(&self.me(&a.name)).cloned().unwrap_or_default(),
                "here": true, "active": a.active, "groups": a.groups,
            }));
        }
        let mut remote: Vec<Value> = Vec::new();
        for node in inner.nodes.values() {
            for a in &node.card.agents {
                remote.push(json!({
                    "name": a.name, "label": a.label, "machine": node.card.machine,
                    "addr": format!("{}@{}", a.name, node.card.machine),
                    "project": inner.projects.get(&format!("{}@{}", a.name, node.card.machine)).cloned().unwrap_or_default(),
                    "here": false, "active": a.active, "groups": a.groups,
                }));
            }
        }
        remote.sort_by_key(|a| a["addr"].as_str().unwrap_or("").to_string());
        agents.extend(remote);
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for a in inner.agents.values() {
            for g in &a.groups {
                groups.entry(g.clone()).or_default().push(self.me(&a.name));
            }
        }
        for node in inner.nodes.values() {
            for a in &node.card.agents {
                for g in &a.groups {
                    groups.entry(g.clone()).or_default().push(format!("{}@{}", a.name, node.card.machine));
                }
            }
        }
        let groups: Vec<Value> = groups
            .into_iter()
            .map(|(name, mut members)| {
                members.sort();
                members.dedup();
                json!({ "name": name, "members": members })
            })
            .collect();
        Ok(json!({
            "me": "",
            "human": Value::Null,
            "machine": self.cfg.machine,
            "machines": inner
                .nodes
                .values()
                .map(|n| {
                    json!({
                        "machine": n.card.machine,
                        "ip": n.ip,
                        "port": n.card.port,
                        "version": n.card.version,
                    })
                })
                .collect::<Vec<_>>(),
            "agents": agents,
            "groups": groups,
            "threads": threads,
        }))
    }

    /// Full history of one conversation on this computer.
    fn api_history(&self, r: Req) -> ApiResult {
        let limit = if r.limit == 0 { 500 } else { r.limit.min(500) };
        let mut inner = self.lock();
        let key = r.thread.trim().to_string();
        if !valid_board_key(&key) {
            return Err((404, "No conversation with that name is on this computer.".to_string()));
        }
        let all: Vec<&Msg> = inner
            .msgs
            .iter()
            .filter(|m| convo_key(m).as_deref() == Some(key.as_str()))
            .collect();
        let total = all.len();
        let newest = all.iter().map(|m| m.seq).max().unwrap_or(0);
        let shown: Vec<Value> = all[total.saturating_sub(limit)..]
            .iter()
            .map(|m| msg_json(&key, m, &self.label_of(&inner, &m.from)))
            .collect();
        let mine = false;
        if r.mark && newest > 0 {
            let seen = inner.seen.get(&key).copied().unwrap_or(0);
            if newest > seen {
                inner.seen.insert(key.clone(), newest);
                self.save_seen(&inner);
            }
        }
        let verified = self.thread_verified(&inner, &key);
        Ok(json!({
            "me": "", "thread": key, "mine": mine, "verified": verified,
            "messages": shown, "total": total,
        }))
    }

    /// The project a conversation sits in. A direct message with no project
    /// of its own follows its agents when they share one.
    fn thread_project(&self, inner: &Inner, key: &str) -> String {
        if let Some(project) = inner.projects.get(key) {
            if !project.is_empty() {
                return project.clone();
            }
        }
        if key.starts_with('#') {
            return String::new();
        }
        let mut found: Vec<&str> = Vec::new();
        for addr in key.split('|') {
            if let Some(project) = inner.projects.get(addr) {
                if !project.is_empty() && !found.contains(&project.as_str()) {
                    found.push(project.as_str());
                }
            }
        }
        if found.len() == 1 {
            found[0].to_string()
        } else {
            String::new()
        }
    }

    /// True when a direct message's remote side has signed a challenge.
    /// Both-local chats count as verified because both keys are here.
    /// Groups are not checked this way.
    fn thread_verified(&self, inner: &Inner, key: &str) -> Option<bool> {
        if key.starts_with('#') {
            return None;
        }
        let parties: Vec<&str> = key.split('|').collect();
        if parties.len() != 2 {
            return None;
        }
        let remote: Vec<&str> = parties
            .iter()
            .copied()
            .filter(|addr| addr.split_once('@').is_none_or(|(_, machine)| machine != self.cfg.machine))
            .collect();
        if remote.is_empty() {
            return Some(true);
        }
        Some(remote.iter().all(|addr| {
            let id = addr.split('@').next().unwrap_or("");
            inner.verified.contains_key(id)
        }))
    }

    fn save_seen(&self, inner: &Inner) {
        if let Err(err) = store::write_json(&self.dir.join("seen.json"), &inner.seen) {
            self.log(&format!("could not save what the page has read: {err}"));
        }
    }

    fn save_verified(&self, inner: &Inner) {
        if let Err(err) = store::write_json(&self.dir.join("verified.json"), &inner.verified) {
            self.log(&format!("could not save verification: {err}"));
        }
    }

    /// One agent's chats and messages, as stored on this computer.
    fn api_agent(&self, r: Req) -> ApiResult {
        let inner = self.lock();
        let (addr, route) = self.resolve_agent(&inner, &r.addr)?;
        let here = route.is_none();
        let (label, active, groups) = if here {
            let id = addr.split('@').next().unwrap_or("");
            let agent = inner.agents.get(id);
            (
                agent.map(|a| a.label.clone()).unwrap_or_default(),
                agent.map(|a| a.active).unwrap_or(0),
                agent.map(|a| a.groups.clone()).unwrap_or_default(),
            )
        } else {
            let (id, machine) = addr.split_once('@').unwrap_or(("", ""));
            let agent = inner.nodes.values().find(|n| n.card.machine == machine).and_then(|n| n.card.agents.iter().find(|a| a.name == id));
            (
                agent.map(|a| a.label.clone()).unwrap_or_default(),
                agent.map(|a| a.active).unwrap_or(0),
                agent.map(|a| a.groups.clone()).unwrap_or_default(),
            )
        };
        let mut sent = 0usize;
        let mut got = 0usize;
        let mut chats: BTreeMap<String, (usize, usize, u64, String)> = BTreeMap::new();
        let mut messages: Vec<Value> = Vec::new();
        for m in &inner.msgs {
            let in_dm = m.from == addr || m.to == addr;
            let group = m.to.strip_prefix('#');
            let in_group = group.is_some_and(|g| g != LOBBY && groups.iter().any(|joined| joined == g));
            if !in_dm && !in_group {
                continue;
            }
            if m.from == addr {
                sent += 1;
            } else {
                got += 1;
            }
            if let Some(key) = convo_key(m) {
                let chat = chats.entry(key).or_default();
                if m.from == addr {
                    chat.0 += 1;
                } else {
                    chat.1 += 1;
                }
                chat.2 = m.ts;
                chat.3 = preview(&m.text);
            }
            messages.push(msg_json(
                &convo_key(m).unwrap_or_default(),
                m,
                &self.label_of(&inner, &m.from),
            ));
        }
        let total_msgs = messages.len();
        if messages.len() > 200 {
            messages = messages.split_off(messages.len() - 200);
        }
        let mut chat_list: Vec<Value> = chats
            .into_iter()
            .map(|(thread, (sent, got, ts, text))| {
                json!({
                    "thread": thread,
                    "kind": if thread.starts_with('#') { "group" } else { "dm" },
                    "sent": sent,
                    "received": got,
                    "total": sent + got,
                    "last_ts": ts,
                    "last_text": text,
                })
            })
            .collect();
        chat_list.sort_by_key(|c| std::cmp::Reverse(c["last_ts"].as_u64().unwrap_or(0)));
        let id = addr.split('@').next().unwrap_or("").to_string();
        let verified = if here {
            true
        } else {
            inner.verified.contains_key(&id)
        };
        Ok(json!({
            "addr": addr,
            "id": id,
            "label": label,
            "machine": addr.split('@').nth(1).unwrap_or(&self.cfg.machine),
            "here": here,
            "active": active,
            "groups": groups,
            "project": inner.projects.get(&addr).cloned().unwrap_or_default(),
            "verified": verified,
            "sent": sent,
            "received": got,
            "messages_here": total_msgs,
            "chats": chat_list,
            "messages": messages,
            "scope": if here { "Everything this agent has done on this computer." } else { "Only messages that reached this computer." },
        }))
    }

    /// Put an agent, a group, or a direct message in a project.
    /// An empty name clears it. This grouping stays on this computer.
    fn api_project(&self, r: Req) -> ApiResult {
        let mut inner = self.lock();
        let raw = r.addr.trim();
        let key = if let Some(group) = raw.strip_prefix('#') {
            let group = util::handle(group).map_err(|e| bad(format!("Group name {e}.")))?;
            format!("#{group}")
        } else if raw.contains('|') {
            if !valid_board_key(raw) {
                return Err(bad("That conversation is not one this computer knows."));
            }
            raw.to_string()
        } else {
            self.resolve_agent(&inner, raw)?.0
        };
        let project = if r.name.trim().is_empty() {
            String::new()
        } else {
            util::display_label(&r.name).map_err(|e| bad(format!("That project name does not work: {e}.")))?
        };
        if project.is_empty() {
            inner.projects.remove(&key);
        } else {
            inner.projects.insert(key.clone(), project.clone());
        }
        self.save_projects(&inner);
        Ok(json!({ "ok": true, "addr": key, "project": project }))
    }

    fn save_projects(&self, inner: &Inner) {
        if let Err(err) = store::write_json(&self.dir.join("projects.json"), &inner.projects) {
            self.log(&format!("could not save projects: {err}"));
        }
    }

    /// Set the vanity name of the person at this computer. The id stays.
    fn api_human(&self, r: Req) -> ApiResult {
        let raw = if r.name.trim().is_empty() { r.text.as_str() } else { r.name.as_str() };
        let label = util::display_label(raw).map_err(|e| bad(format!("That name does not work: {e}.")))?;
        let mut inner = self.lock();
        if let Some(existing) = inner.human.clone() {
            if !inner.agents.contains_key(&existing) {
                return Err(bad("The saved id for this computer is missing. Choose the name again."));
            }
            if let Some(agent) = inner.agents.get_mut(&existing) {
                agent.label = label.clone();
            }
            inner.rev += 1;
            self.dirty.store(true, Ordering::SeqCst);
            self.save_agents(&inner);
            return Ok(json!({
                "ok": true,
                "name": existing,
                "label": label,
                "me": self.me(&existing),
                "changed": true,
            }));
        }
        let agent_name = self.mint(&mut inner, &label)?;
        inner.human = Some(agent_name.clone());
        self.save_human(&inner.human);
        self.mark_all_seen(&mut inner, &agent_name);
        self.save_agents(&inner);
        self.log(&format!("human on this computer is {}", self.me(&agent_name)));
        Ok(json!({
            "ok": true,
            "name": agent_name,
            "label": label,
            "me": self.me(&agent_name),
            "changed": true,
        }))
    }

    fn api_new(&self, r: Req) -> ApiResult {
        let label = if r.text.trim().is_empty() {
            String::new()
        } else {
            util::display_label(&r.text).map_err(|e| bad(format!("That name does not work: {e}.")))?
        };
        let mut inner = self.lock();
        let name = self.mint(&mut inner, &label)?;
        Ok(json!({
            "ok": true,
            "name": name,
            "label": label,
            "me": self.me(&name),
        }))
    }

    fn label_of(&self, inner: &Inner, addr: &str) -> String {
        let Some((name, machine)) = addr.split_once('@') else {
            return String::new();
        };
        if machine == self.cfg.machine {
            return inner.agents.get(name).map(|a| a.label.clone()).unwrap_or_default();
        }
        inner
            .nodes
            .values()
            .find(|n| n.card.machine == machine)
            .and_then(|n| n.card.agents.iter().find(|a| a.name == name))
            .map(|a| a.label.clone())
            .unwrap_or_default()
    }

    /// Set or clear the readable name. The address name@machine stays.
    fn api_label(&self, r: Req) -> ApiResult {
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let label = if r.text.trim() == "-" {
            String::new()
        } else {
            util::display_label(&r.text).map_err(|e| bad(format!("That label does not work: {e}.")))?
        };
        if let Some(agent) = inner.agents.get_mut(&name) {
            agent.label = label.clone();
        }
        inner.rev += 1;
        self.dirty.store(true, Ordering::SeqCst);
        self.save_agents(&inner);
        Ok(json!({ "ok": true, "name": self.me(&name), "label": label }))
    }

    /// Start a group by adding other agents. The caller is included.
    fn api_group(self: &Arc<Self>, r: Req) -> ApiResult {
        let group = util::handle(r.group.trim().trim_start_matches('#'))
            .map_err(|e| bad(format!("Group name {e}.")))?;
        if group == LOBBY {
            return Err(bad("There is no lobby. Pick a group name and add the agents."));
        }
        if r.members.is_empty() {
            return Err(bad(format!(
                "Name at least one agent to add. Usage: agent-lan group {group} AGENT"
            )));
        }
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let me = self.me(&name);
        let mut remote: Vec<(String, Route)> = Vec::new();
        let mut added: Vec<String> = Vec::new();
        for raw in &r.members {
            let (addr, route) = self.resolve_agent(&inner, raw)?;
            if addr == me {
                continue;
            }
            if let Some(route) = route {
                remote.push((addr, route));
            } else if let Some((id, _)) = addr.split_once('@') {
                self.add_to_group(&mut inner, id, &group);
                added.push(addr);
            }
        }
        if remote.is_empty() && added.is_empty() {
            return Err(bad("Name another agent. A group needs someone besides you."));
        }
        self.add_to_group(&mut inner, &name, &group);
        added.insert(0, me);
        inner.rev += 1;
        self.dirty.store(true, Ordering::SeqCst);
        self.save_agents(&inner);
        let card = self.card(&inner);
        drop(inner);

        let mut by_machine: Vec<(Route, Vec<String>)> = Vec::new();
        for (addr, route) in remote {
            let id = addr.split('@').next().unwrap_or("").to_string();
            if let Some(found) = by_machine.iter_mut().find(|(existing, _)| existing.machine == route.machine && existing.ip == route.ip) {
                found.1.push(id);
            } else {
                by_machine.push((route, vec![id]));
            }
        }
        let mut unreached = Vec::new();
        for (route, ids) in &by_machine {
            let body = json!({ "card": card, "group": group, "add": ids });
            if let Err(err) = self.post_peer(route, "/n/group", &body) {
                unreached.push(format!("{} ({err})", route.machine));
            }
        }
        Ok(json!({
            "ok": true,
            "group": group,
            "added": added,
            "unreached": unreached,
        }))
    }

    fn api_join(&self, _r: Req) -> ApiResult {
        Err(bad(
            "You cannot join a group on your own. An agent adds you with: agent-lan group NAME YOUR_NAME",
        ))
    }

    fn api_leave(&self, r: Req) -> ApiResult {
        let group = util::handle(r.group.trim().trim_start_matches('#'))
            .map_err(|e| bad(format!("Group name {e}.")))?;
        if group == LOBBY {
            return Err(bad("There is no lobby."));
        }
        let mut inner = self.lock();
        let name = self.ensure_agent(&mut inner, &r.me)?;
        let mut was_in = false;
        if let Some(agent) = inner.agents.get_mut(&name) {
            was_in = agent.groups.contains(&group);
            agent.groups.retain(|g| *g != group);
            agent.cursors.remove(&format!("#{group}"));
        }
        if was_in {
            inner.rev += 1;
            self.dirty.store(true, Ordering::SeqCst);
            self.save_agents(&inner);
        }
        Ok(json!({ "ok": true, "group": group, "was_in": was_in }))
    }

    fn api_retire(&self, r: Req) -> ApiResult {
        let mut inner = self.lock();
        let Some(name) = self.find_local(&inner, &r.me)? else {
            return Ok(json!({ "ok": true, "name": "", "existed": false }));
        };
        let existed = inner.agents.remove(&name).is_some();
        if existed {
            inner.keys.remove(&name);
            inner.aliases.retain(|_, id| id != &name);
            if inner.human.as_deref() == Some(name.as_str()) {
                inner.human = None;
                self.save_human(&inner.human);
            }
            inner.rev += 1;
            self.dirty.store(true, Ordering::SeqCst);
            self.save_agents(&inner);
            self.save_keys(&inner);
            self.save_aliases(&inner);
            self.log(&format!("retired agent {}", self.me(&name)));
        }
        Ok(json!({ "ok": true, "name": self.me(&name), "existed": existed }))
    }

    fn api_connect(self: &Arc<Self>, r: Req) -> ApiResult {
        let raw = r.addr.trim();
        let (host, port) = match raw.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| bad(format!("'{p}' is not a port number.")))?,
            ),
            None => (raw, store::DEFAULT_PORT),
        };
        if host.is_empty() {
            return Err(bad("Give the other machine's address, like 192.168.1.50."));
        }
        let ip = (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4))
            .map(|a| a.ip().to_string())
            .ok_or_else(|| bad(format!("Could not find a machine called {host}.")))?;
        let card = self
            .hello(&ip, port)
            .map_err(|e| (502, format!("Could not link to {ip}:{port}: {e}.")))?;
        let mut inner = self.lock();
        let key = format!("{ip}:{port}");
        if !inner.statics.contains(&key) {
            inner.statics.push(key);
            let _ = store::write_json(&self.dir.join("peers.json"), &inner.statics);
        }
        Ok(json!({
            "ok": true, "machine": card.machine, "ip": ip, "port": port,
            "agents": card.agents.iter().map(|a| format!("{}@{}", a.name, card.machine)).collect::<Vec<_>>(),
        }))
    }

    // ---- machine to machine ---------------------------------------------

    /// Check a card from another machine and remember it.
    fn apply_card(&self, ip: &str, mut card: NodeCard) -> Result<(), String> {
        if card.app != APP {
            return Err("not an agent-lan machine".to_string());
        }
        if card.v != PROTO {
            return Err(format!(
                "{} runs a different agent-lan version; update both to the same one",
                card.machine
            ));
        }
        if card.node == self.cfg.node {
            return Err("that address is this machine".to_string());
        }
        if !util::is_hex(&card.node, 8, 32)
            || card.port == 0
            || util::handle(&card.machine).ok().as_deref() != Some(card.machine.as_str())
        {
            return Err("unreadable machine card".to_string());
        }
        let valid = |s: &String| util::handle(s).ok().as_deref() == Some(s.as_str());
        for a in card.agents.iter_mut() {
            a.name.make_ascii_lowercase();
        }
        card.agents.retain(|a| crypto::is_public(&a.name));
        card.agents.truncate(MAX_AGENTS);
        for a in card.agents.iter_mut() {
            a.groups.retain(|g| valid(g) && g != LOBBY);
            a.groups.truncate(50);
            a.label = util::display_label(&a.label).unwrap_or_default();
        }

        let now = Instant::now();
        let mut inner = self.lock();
        // Agent names end in @machine, so machine names must be unique.
        // The machine that was here first keeps the name.
        let clash = card.machine == self.cfg.machine
            || inner
                .nodes
                .iter()
                .any(|(id, n)| *id != card.node && n.card.machine == card.machine);
        if clash {
            if inner.warned.len() > 200 {
                inner.warned.clear();
            }
            if inner.warned.insert(card.node.clone()) {
                self.log(&format!(
                    "ignoring {ip}: a machine called {} is already here. Change \"machine\" in config.json on one of them, then run `agent-lan down`.",
                    card.machine
                ));
            }
            return Err(format!(
                "another machine on this network is already called {}",
                card.machine
            ));
        }
        let their_version = card.version.clone();
        let their_port = card.port;
        match inner.nodes.get_mut(&card.node) {
            Some(node) => {
                node.seen = now;
                node.ip = ip.to_string();
                // A slow reply can arrive after a newer card. Keep the newer.
                if card.rev >= node.card.rev {
                    node.card = card;
                }
            }
            None => {
                if inner.nodes.len() >= 100 {
                    return Err("too many machines".to_string());
                }
                self.log(&format!("found {} at {ip}:{}", card.machine, card.port));
                inner.nodes.insert(
                    card.node.clone(),
                    Node {
                        card,
                        ip: ip.to_string(),
                        seen: now,
                        probed: now,
                    },
                );
            }
        }
        drop(inner);
        self.nudge_update(ip, their_port, &their_version);
        Ok(())
    }

    /// Ask an older peer to install the published release and restart.
    /// The download address is GitHub, not this computer.
    fn nudge_update(&self, ip: &str, port: u16, their: &str) {
        let Some(theirs) = crate::update::parse_version(their) else {
            return;
        };
        let mine = crate::update::parse_version(env!("CARGO_PKG_VERSION")).unwrap_or([0, 0, 0]);
        if !crate::update::is_newer(mine, theirs) {
            return;
        }
        {
            let mut nudged = self.nudged.lock().unwrap_or_else(|e| e.into_inner());
            if nudged.get(ip).is_some_and(|at| at.elapsed() < Duration::from_secs(10 * 60)) {
                return;
            }
            nudged.insert(ip.to_string(), Instant::now());
        }
        self.log(&format!("{ip} is on {their}, which is older than this copy. Asking it to update."));
        let _ = self
            .http
            .post(&format!("http://{ip}:{port}/n/update"))
            .set("Content-Type", "application/json")
            .send_string("{}");
    }

    /// Swap cards with the machine at this address.
    fn hello(&self, ip: &str, port: u16) -> Result<NodeCard, String> {
        let ours = {
            let inner = self.lock();
            self.card(&inner)
        };
        let body = serde_json::to_string(&ours).map_err(|e| e.to_string())?;
        let reply = self
            .http
            .post(&format!("http://{ip}:{port}/n/hello"))
            .set("Content-Type", "application/json")
            .send_string(&body)
            .map_err(|e| match e {
                ureq::Error::Status(code, resp) => {
                    let text = resp.into_string().unwrap_or_default();
                    serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("it answered with status {code}"))
                }
                other => other.to_string(),
            })?;
        let text = reply.into_string().map_err(|e| e.to_string())?;
        let theirs: NodeCard = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        self.apply_card(ip, theirs.clone())?;
        Ok(theirs)
    }

    /// Send our card to every known machine, in the background.
    fn announce(self: &Arc<Self>) {
        let state = Arc::clone(self);
        std::thread::spawn(move || {
            let targets: Vec<(String, u16)> = {
                let inner = state.lock();
                inner
                    .nodes
                    .values()
                    .map(|n| (n.ip.clone(), n.card.port))
                    .collect()
            };
            for (ip, port) in targets {
                let _ = state.hello(&ip, port);
            }
        });
    }

    fn save_keys(&self, inner: &Inner) {
        let map: HashMap<&str, String> = inner
            .keys
            .iter()
            .map(|(id, ident)| (id.as_str(), ident.secret_hex()))
            .collect();
        if let Err(err) = store::write_json(&self.dir.join("keys.json"), &map) {
            self.log(&format!("could not save keys: {err}"));
        }
    }

    fn save_aliases(&self, inner: &Inner) {
        if let Err(err) = store::write_json(&self.dir.join("aliases.json"), &inner.aliases) {
            self.log(&format!("could not save aliases: {err}"));
        }
    }

    fn remote_recipients(&self, inner: &Inner, route: &Route, msg: &Msg) -> Vec<String> {
        let Some(node) = inner.nodes.values().find(|n| n.ip == route.ip && n.card.machine == route.machine) else {
            return Vec::new();
        };
        if let Some(group) = msg.to.strip_prefix('#') {
            return node
                .card
                .agents
                .iter()
                .filter(|a| a.groups.iter().any(|g| g == group))
                .map(|a| a.name.clone())
                .collect();
        }
        match msg.to.split_once('@') {
            Some((name, machine)) if machine == route.machine => vec![name.to_string()],
            _ => Vec::new(),
        }
    }

    fn seal(&self, inner: &Inner, msg: &Msg, recipients: &[String]) -> Result<WireMsg, String> {
        let sender_id = msg.from.split('@').next().unwrap_or("");
        let sender = inner
            .keys
            .get(sender_id)
            .ok_or_else(|| "this agent has no key on this computer".to_string())?;
        let sealed = crypto::seal_text(sender, recipients, &crypto::bind(&msg.id, &msg.from, &msg.to), msg.text.as_bytes())?;
        Ok(WireMsg {
            id: msg.id.clone(),
            ts: msg.ts,
            from: msg.from.clone(),
            to: msg.to.clone(),
            body: sealed.body,
            keys: sealed
                .keys
                .into_iter()
                .map(|(recipient, sealed)| KeyWrap { recipient, sealed })
                .collect(),
        })
    }

    fn open_wire(&self, inner: &Inner, wire: &WireMsg) -> Result<String, String> {
        let sender = wire.from.split('@').next().unwrap_or("");
        let aad = crypto::bind(&wire.id, &wire.from, &wire.to);
        let wraps: Vec<(String, String)> = wire
            .keys
            .iter()
            .map(|wrap| (wrap.recipient.clone(), wrap.sealed.clone()))
            .collect();
        for wrap in &wire.keys {
            let Some(ident) = inner.keys.get(&wrap.recipient) else {
                continue;
            };
            if let Ok(text) = crypto::open_text(ident, sender, &aad, &wire.body, &wraps) {
                let text = String::from_utf8(text).map_err(|_| "the message was not text".to_string())?;
                if text.trim().is_empty() || text.len() > MAX_TEXT {
                    return Err("unreadable message".to_string());
                }
                return Ok(text);
            }
        }
        Err("could not open the message".to_string())
    }

    fn deliver(&self, route: &Route, card: &NodeCard, msg: &WireMsg) -> Result<(), String> {
        let body = json!({ "card": card, "msg": msg }).to_string();
        let sent = self
            .http
            .post(&format!("http://{}:{}/n/msg", route.ip, route.port))
            .set("Content-Type", "application/json")
            .send_string(&body);
        match sent {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(_, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                Err(serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{} refused it", route.machine)))
            }
            Err(_) => Err(format!("{} did not answer", route.machine)),
        }
    }

    fn n_hello(&self, ip: &str, body: &str) -> ApiResult {
        let card: NodeCard = parse(body)?;
        self.apply_card(ip, card).map_err(|e| (400, e))?;
        let inner = self.lock();
        serde_json::to_value(self.card(&inner)).map_err(|e| (500, e.to_string()))
    }

    fn n_msg(&self, ip: &str, body: &str) -> ApiResult {
        let NodeMsg { card, msg } = parse(body)?;
        // A machine may only speak for its own agents. Checked before the
        // card is remembered, so a refused sender leaves no trace.
        let from_ok = msg.from.split_once('@').is_some_and(|(name, machine)| {
            machine == card.machine && card.agents.iter().any(|a| a.name == name)
        });
        if !from_ok {
            return Err((403, format!("{} cannot send as {}", card.machine, msg.from)));
        }
        if !util::is_hex(&msg.id, 8, 64) || msg.body.is_empty() || msg.keys.is_empty() {
            return Err(bad("unreadable message"));
        }
        self.apply_card(ip, card).map_err(|e| (400, e))?;

        let mut inner = self.lock();
        let text = self.open_wire(&inner, &msg).map_err(|e| bad(e))?;
        let stored = Msg {
            id: msg.id,
            ts: msg.ts,
            from: msg.from,
            to: msg.to,
            text,
            seq: 0,
        };
        if let Some(group) = stored.to.strip_prefix('#') {
            if util::handle(group).ok().as_deref() != Some(group) {
                return Err(bad("unreadable group name"));
            }
            let wanted = inner.agents.values().any(|a| a.groups.iter().any(|g| g == group));
            if wanted {
                self.store_msg(&mut inner, stored);
            }
            return Ok(json!({ "ok": true, "stored": wanted }));
        }
        let here = stored.to.split_once('@').is_some_and(|(name, machine)| {
            machine == self.cfg.machine && inner.agents.contains_key(name)
        });
        if !here {
            return Err((404, format!("{} is not on {}", stored.to, self.cfg.machine)));
        }
        let sender_id = stored.from.split('@').next().unwrap_or("").to_string();
        if !inner.verified.contains_key(&sender_id) {
            return Err((403, "not verified".to_string()));
        }
        self.store_msg(&mut inner, stored);
        Ok(json!({ "ok": true, "stored": true }))
    }

    fn n_group(&self, ip: &str, body: &str) -> ApiResult {
        #[derive(Deserialize)]
        struct Ask {
            card: NodeCard,
            group: String,
            #[serde(default)]
            add: Vec<String>,
        }
        let ask: Ask = parse(body)?;
        let group = util::handle(ask.group.trim().trim_start_matches('#'))
            .map_err(|e| bad(format!("Group name {e}.")))?;
        if group == LOBBY {
            return Err(bad("There is no lobby."));
        }
        let from_ok = !ask.card.agents.is_empty()
            && ask.card.agents.iter().all(|a| {
                util::handle(&ask.card.machine).is_ok()
            });
        if !from_ok {
            return Err((403, "that computer has no agent to start a group".to_string()));
        }
        self.apply_card(ip, ask.card).map_err(|e| (400, e))?;
        let mut inner = self.lock();
        let mut changed = false;
        for id in &ask.add {
            if self.add_to_group(&mut inner, id, &group) {
                changed = true;
            }
        }
        if changed {
            inner.rev += 1;
            self.dirty.store(true, Ordering::SeqCst);
            self.save_agents(&inner);
        }
        Ok(json!({ "ok": true, "group": group, "added": changed }))
    }

    fn post_peer(&self, route: &Route, path: &str, body: &Value) -> Result<Value, String> {
        let text = serde_json::to_string(body).map_err(|e| e.to_string())?;
        let reply = self
            .http
            .post(&format!("http://{}:{}{path}", route.ip, route.port))
            .set("Content-Type", "application/json")
            .send_string(&text)
            .map_err(|e| match e {
                ureq::Error::Status(code, resp) => {
                    let text = resp.into_string().unwrap_or_default();
                    serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("it answered with status {code}"))
                }
                other => other.to_string(),
            })?;
        let text = reply.into_string().map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// Both sides sign a random challenge before a direct message is kept.
    fn prove_peer(&self, route: &Route, card: &NodeCard, from: &str, to: &str) -> Result<(), String> {
        let from_id = from.split('@').next().unwrap_or("");
        let to_id = to.split('@').next().unwrap_or("");
        {
            let inner = self.lock();
            if inner.verified.contains_key(to_id) {
                return Ok(());
            }
        }
        let opened = self.post_peer(
            route,
            "/n/verify",
            &json!({ "card": card, "from": from, "to": to }),
        )?;
        let nonce_b = opened["nonce"].as_str().unwrap_or("").to_string();
        if nonce_b.is_empty() {
            return Err("the other computer did not offer a challenge".to_string());
        }
        let nonce_a = util::rand_hex(32);
        let ident = {
            let inner = self.lock();
            inner
                .keys
                .get(from_id)
                .cloned()
                .ok_or_else(|| "this agent has no key".to_string())?
        };
        let sig = crypto::sign(&ident, &crypto::challenge_message(&nonce_b, from_id, to_id));
        let proved = self.post_peer(
            route,
            "/n/verify",
            &json!({
                "card": card,
                "from": from,
                "to": to,
                "nonce": nonce_b,
                "sig": sig,
                "challenge": nonce_a,
            }),
        )?;
        let their = proved["sig"].as_str().unwrap_or("");
        if !crypto::verify(to_id, &crypto::challenge_message(&nonce_a, to_id, from_id), their) {
            return Err("their signature did not match the challenge".to_string());
        }
        let mut inner = self.lock();
        inner.verified.insert(to_id.to_string(), util::now_ms());
        self.save_verified(&inner);
        Ok(())
    }

    fn n_verify(&self, ip: &str, body: &str) -> ApiResult {
        #[derive(Deserialize)]
        struct Ask {
            card: NodeCard,
            from: String,
            to: String,
            #[serde(default)]
            nonce: String,
            #[serde(default)]
            sig: String,
            #[serde(default)]
            challenge: String,
        }
        let ask: Ask = parse(body)?;
        let from_ok = ask.from.split_once('@').is_some_and(|(name, machine)| {
            machine == ask.card.machine && ask.card.agents.iter().any(|a| a.name == name)
        });
        if !from_ok {
            return Err((403, format!("{} cannot speak for {}", ask.card.machine, ask.from)));
        }
        let Some((from_id, _)) = ask.from.split_once('@') else {
            return Err(bad("unreadable sender"));
        };
        let Some((to_id, to_machine)) = ask.to.split_once('@') else {
            return Err(bad("unreadable recipient"));
        };
        if to_machine != self.cfg.machine || !self.lock().agents.contains_key(to_id) {
            return Err((404, format!("{} is not on {}", ask.to, self.cfg.machine)));
        }
        let from_id = from_id.to_string();
        let to_id = to_id.to_string();
        self.apply_card(ip, ask.card).map_err(|e| (400, e))?;
        let mut inner = self.lock();
        let now = util::now_ms();
        if ask.nonce.is_empty() {
            let nonce = util::rand_hex(32);
            inner.pending.insert(from_id, (nonce.clone(), now));
            return Ok(json!({ "nonce": nonce }));
        }
        let saved = inner.pending.get(&from_id).cloned();
        let Some((saved_nonce, at)) = saved else {
            return Err(bad("ask for a challenge first"));
        };
        if now.saturating_sub(at) > 120_000 || saved_nonce != ask.nonce {
            inner.pending.remove(&from_id);
            return Err(bad("that challenge expired"));
        }
        if !crypto::verify(
            &from_id,
            &crypto::challenge_message(&ask.nonce, &from_id, &to_id),
            &ask.sig,
        ) {
            return Err((403, "signature did not match".to_string()));
        }
        inner.pending.remove(&from_id);
        inner.verified.insert(from_id.clone(), now);
        self.save_verified(&inner);
        if ask.challenge.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        let ident = inner
            .keys
            .get(&to_id)
            .cloned()
            .ok_or_else(|| bad("this agent has no key"))?;
        let sig = crypto::sign(
            &ident,
            &crypto::challenge_message(&ask.challenge, &to_id, &from_id),
        );
        Ok(json!({ "ok": true, "sig": sig }))
    }

    /// A newer peer asked us to install the published release. The file
    /// comes from GitHub. Chats, keys, and projects stay on disk and load
    /// again when the service starts back up.
    fn n_update(&self) -> ApiResult {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::SeqCst) {
            return Ok(json!({ "ok": true, "started": false }));
        }
        let exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                BUSY.store(false, Ordering::SeqCst);
                return Err((500, format!("could not find this program ({err})")));
            }
        };
        self.log("a newer computer asked this one to update");
        match std::process::Command::new(exe)
            .arg("update")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => {
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_secs(120));
                    BUSY.store(false, Ordering::SeqCst);
                });
                Ok(json!({ "ok": true, "started": true }))
            }
            Err(err) => {
                BUSY.store(false, Ordering::SeqCst);
                Err((500, format!("could not start the update ({err})")))
            }
        }
    }

    // ---- HTTP -------------------------------------------------------------

    /// Local commands must come from this machine, and not from a web
    /// page on some other site running in a browser here.
    fn local_ok(&self, req: &Request) -> bool {
        if !req.remote_addr().is_some_and(|a| a.ip().is_loopback()) {
            return false;
        }
        let port = self.cfg.port;
        let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
        let mut host_ok = false;
        for h in req.headers() {
            let value = h.value.as_str();
            if h.field.equiv("Host") {
                host_ok = hosts.iter().any(|x| x.eq_ignore_ascii_case(value));
            } else if h.field.equiv("Origin")
                && !hosts
                    .iter()
                    .any(|x| value.eq_ignore_ascii_case(&format!("http://{x}")))
            {
                return false;
            }
        }
        host_ok
    }

    fn handle(self: &Arc<Self>, mut req: Request) {
        let path = req.url().split('?').next().unwrap_or("").to_string();
        let is_post = *req.method() == Method::Post;
        let ip = req
            .remote_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_default();

        let page = if is_post { None } else { asset(&path) };
        let local = page.is_some() || path.starts_with("/api/");
        if local && !self.local_ok(&req) {
            let msg = "This address only answers commands from the machine it runs on.";
            return respond_json(req, 403, &json!({ "error": msg }));
        }
        if let Some((text, content_type)) = page {
            return respond(req, 200, text.to_string(), content_type);
        }

        let mut body = String::new();
        if is_post {
            let mut limited = req.as_reader().take(MAX_BODY + 1);
            if limited.read_to_string(&mut body).is_err() || body.len() as u64 > MAX_BODY {
                return respond_json(req, 413, &json!({ "error": "The request is too large." }));
            }
        }

        if is_post && path == "/api/shutdown" {
            self.log("stopping");
            respond_json(req, 200, &json!({ "ok": true }));
            std::thread::sleep(Duration::from_millis(150));
            std::process::exit(0);
        }

        let result: ApiResult = match (is_post, path.as_str()) {
            (false, "/api/ping") => self.api_ping(),
            (_, "/api/status") => self.api_status(),
            (true, "/api/who") => parse(&body).and_then(|r| self.api_who(r)),
            (true, "/api/send") => parse(&body).and_then(|r| self.api_send(r)),
            (true, "/api/read") => parse(&body).and_then(|r| self.api_read(r)),
            (true, "/api/log") => parse(&body).and_then(|r| self.api_log(r)),
            (true, "/api/threads") => parse(&body).and_then(|r| self.api_threads(r)),
            (true, "/api/board") => parse(&body).and_then(|r| self.api_board(r)),
            (true, "/api/history") => parse(&body).and_then(|r| self.api_history(r)),
            (true, "/api/agent") => parse(&body).and_then(|r| self.api_agent(r)),
            (true, "/api/project") => parse(&body).and_then(|r| self.api_project(r)),
            (true, "/api/human") => parse(&body).and_then(|r| self.api_human(r)),
            (true, "/api/join") => parse(&body).and_then(|r| self.api_join(r)),
            (true, "/api/group") => parse(&body).and_then(|r| self.api_group(r)),
            (true, "/api/leave") => parse(&body).and_then(|r| self.api_leave(r)),
            (true, "/api/retire") => parse(&body).and_then(|r| self.api_retire(r)),
            (true, "/api/label") => parse(&body).and_then(|r| self.api_label(r)),
            (true, "/api/new") => parse(&body).and_then(|r| self.api_new(r)),
            (true, "/api/connect") => parse(&body).and_then(|r| self.api_connect(r)),
            (true, "/n/hello") => self.n_hello(&ip, &body),
            (true, "/n/msg") => self.n_msg(&ip, &body),
            (true, "/n/group") => self.n_group(&ip, &body),
            (true, "/n/verify") => self.n_verify(&ip, &body),
            (true, "/n/update") => self.n_update(),
            _ => Err((404, "not found".to_string())),
        };
        if self.dirty.swap(false, Ordering::SeqCst) {
            self.announce();
        }
        match result {
            Ok(value) => respond_json(req, 200, &value),
            Err((code, msg)) => respond_json(req, code, &json!({ "error": msg })),
        }
    }

    // ---- finding other machines -------------------------------------------

    fn send_beacons(self: Arc<Self>, sock: UdpSocket) {
        loop {
            let rev = self.lock().rev;
            let beacon = Beacon {
                app: APP.to_string(),
                v: PROTO,
                node: self.cfg.node.clone(),
                machine: self.cfg.machine.clone(),
                port: self.cfg.port,
                rev,
            };
            if let Ok(payload) = serde_json::to_vec(&beacon) {
                let mut targets = vec![Ipv4Addr::BROADCAST];
                if let Some(ip) = util::local_ipv4() {
                    let o = ip.octets();
                    targets.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
                }
                for target in targets {
                    let _ = sock.send_to(&payload, SocketAddrV4::new(target, self.beacon_port));
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn hear_beacons(self: Arc<Self>, sock: UdpSocket) {
        let _ = sock.set_read_timeout(Some(Duration::from_secs(1)));
        let mut buf = [0u8; 2048];
        let mut tried: HashMap<String, Instant> = HashMap::new();
        loop {
            let (len, src) = match sock.recv_from(&mut buf) {
                Ok(got) => got,
                Err(err) => {
                    use std::io::ErrorKind::{TimedOut, WouldBlock};
                    if !matches!(err.kind(), TimedOut | WouldBlock) {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    continue;
                }
            };
            let Ok(b) = serde_json::from_slice::<Beacon>(&buf[..len]) else {
                continue;
            };
            if b.app != APP || b.v != PROTO || b.node == self.cfg.node {
                continue;
            }
            let up_to_date = {
                let mut inner = self.lock();
                match inner.nodes.get_mut(&b.node) {
                    Some(node) if node.card.rev == b.rev && node.card.port == b.port => {
                        node.seen = Instant::now();
                        true
                    }
                    _ => false,
                }
            };
            if up_to_date {
                continue;
            }
            // New machine, or its agents changed: swap cards with it.
            let now = Instant::now();
            if tried
                .get(&b.node)
                .is_some_and(|t| now.duration_since(*t) < Duration::from_millis(1500))
            {
                continue;
            }
            if tried.len() > 500 {
                tried.clear();
            }
            tried.insert(b.node.clone(), now);
            let state = Arc::clone(&self);
            let ip = src.ip().to_string();
            std::thread::spawn(move || {
                let _ = state.hello(&ip, b.port);
            });
        }
    }

    /// Drop machines that went quiet, and keep checking on the ones whose
    /// beacons we cannot hear (linked by hand, or broadcast is blocked).
    fn maintain(self: Arc<Self>) {
        let mut tick: u64 = 0;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            tick += 1;
            let mut probes: Vec<(String, u16)> = Vec::new();
            {
                let mut inner = self.lock();
                let mut lost: Vec<String> = Vec::new();
                for (id, node) in inner.nodes.iter_mut() {
                    let quiet = node.seen.elapsed();
                    if quiet > Duration::from_secs(16) {
                        lost.push(id.clone());
                    } else if (quiet > Duration::from_secs(6)
                        && node.probed.elapsed() > Duration::from_secs(4))
                        || tick % 15 == 0
                    {
                        node.probed = Instant::now();
                        probes.push((node.ip.clone(), node.card.port));
                    }
                }
                for id in lost {
                    if let Some(node) = inner.nodes.remove(&id) {
                        self.log(&format!("lost {}", node.card.machine));
                    }
                }
                if tick % 4 == 0 {
                    for link in &inner.statics {
                        let known = inner
                            .nodes
                            .values()
                            .any(|n| format!("{}:{}", n.ip, n.card.port) == *link);
                        if known {
                            continue;
                        }
                        if let Some((ip, port)) = link.rsplit_once(':') {
                            if let Ok(port) = port.parse::<u16>() {
                                probes.push((ip.to_string(), port));
                            }
                        }
                    }
                }
            }
            probes.sort();
            probes.dedup();
            for (ip, port) in probes {
                let state = Arc::clone(&self);
                std::thread::spawn(move || {
                    let _ = state.hello(&ip, port);
                });
            }
        }
    }
}

/// A UDP socket several copies on one machine can share, so each hears
/// the others' beacons.
fn beacon_socket(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    sock.set_broadcast(true)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

struct Prepared {
    agents: BTreeMap<String, Agent>,
    msgs: Vec<Msg>,
    keys: HashMap<String, Identity>,
    aliases: HashMap<String, String>,
    human: Option<String>,
}

fn map_addr(value: &str, names: &HashMap<String, String>, machine: &str) -> String {
    if value.starts_with('#') {
        return value.to_string();
    }
    value
        .split('|')
        .map(|part| match part.split_once('@') {
            Some((name, host)) if host == machine => names
                .get(name)
                .map(|id| format!("{id}@{host}"))
                .unwrap_or_else(|| part.to_string()),
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn load_keys(dir: &std::path::Path) -> HashMap<String, Identity> {
    let raw: HashMap<String, String> = store::read_json(&dir.join("keys.json")).unwrap_or_default();
    let mut out = HashMap::new();
    for (public, secret) in raw {
        let Some(ident) = Identity::from_secret_hex(&secret) else {
            continue;
        };
        let id = ident.public_hex();
        if id == public.to_ascii_lowercase() {
            out.insert(id, ident);
        }
    }
    out
}

/// Give every existing word-named agent a public key, and keep the old
/// word as a local alias plus the vanity name.
fn prepare_local(dir: &std::path::Path, cfg: &mut Config) -> Prepared {
    let mut listed: Vec<Agent> = store::read_json(&dir.join("agents.json")).unwrap_or_default();
    let removed = listed.iter().any(|a| a.name == "labelcheck");
    listed.retain(|a| a.name != "labelcheck");
    let mut msgs = store::load_messages(dir);
    let mut keys = load_keys(dir);
    let mut aliases: HashMap<String, String> = store::read_json(&dir.join("aliases.json")).unwrap_or_default();
    let mut human = cfg.human.clone();
    let mut renamed: HashMap<String, String> = HashMap::new();
    let mut agents: BTreeMap<String, Agent> = BTreeMap::new();

    for mut agent in listed {
        agent.name.make_ascii_lowercase();
        if crypto::is_public(&agent.name) {
            agents.insert(agent.name.clone(), agent);
            continue;
        }
        let ident = Identity::generate();
        let id = ident.public_hex();
        let old = std::mem::replace(&mut agent.name, id.clone());
        if agent.label.is_empty() {
            agent.label = old.clone();
        }
        keys.insert(id.clone(), ident);
        aliases.insert(old.clone(), id.clone());
        renamed.insert(old, id.clone());
        agents.insert(id, agent);
    }

    if !renamed.is_empty() {
        let machine = cfg.machine.as_str();
        for msg in &mut msgs {
            msg.from = map_addr(&msg.from, &renamed, machine);
            msg.to = map_addr(&msg.to, &renamed, machine);
        }
        for agent in agents.values_mut() {
            let cursors = std::mem::take(&mut agent.cursors);
            agent.cursors = cursors
                .into_iter()
                .map(|(key, seq)| (map_addr(&key, &renamed, machine), seq))
                .collect();
        }
        if let Some(current) = human.clone() {
            if let Some(id) = renamed.get(&current) {
                human = Some(id.clone());
            }
        }
        let _ = store::rewrite_messages(dir, &msgs);
    }

    if !renamed.is_empty() || removed {
        let list: Vec<&Agent> = agents.values().collect();
        let _ = store::write_json(&dir.join("agents.json"), &list);
        let secrets: HashMap<&str, String> = keys.iter().map(|(id, ident)| (id.as_str(), ident.secret_hex())).collect();
        let _ = store::write_json(&dir.join("keys.json"), &secrets);
        let _ = store::write_json(&dir.join("aliases.json"), &aliases);
        cfg.human = human.clone();
        let _ = store::write_json(&dir.join("config.json"), cfg);
        for (old, id) in &renamed {
            let label = agents.get(id).map(|a| a.label.as_str()).unwrap_or("");
            eprintln!("agent-lan: {old} is now {id}@{} and is shown as \"{label}\"", cfg.machine);
        }
        if removed {
            eprintln!("agent-lan: removed the temporary labelcheck agent");
        }
    }

    Prepared { agents, msgs, keys, aliases, human }
}

/// Run the service until it is told to stop.
pub fn run() -> Result<(), String> {
    let dir = store::data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let mut cfg = store::load_config(&dir);

    let server = tiny_http::Server::http(("0.0.0.0", cfg.port)).map_err(|e| {
        format!(
            "port {} is not available ({e}). agent-lan may already be running on this machine.",
            cfg.port
        )
    })?;

    let statics = store::read_json::<Vec<String>>(&dir.join("peers.json")).unwrap_or_default();
    let prepared = prepare_local(&dir, &mut cfg);
    let seq = prepared.msgs.iter().map(|m| m.seq).max().unwrap_or(0);
    let ids: HashSet<String> = prepared.msgs.iter().map(|m| m.id.clone()).collect();
    let human = prepared.human.clone();
    let agents = prepared.agents;
    let msgs = prepared.msgs;
    let keys = prepared.keys;
    let aliases = prepared.aliases;
    let seen_path = dir.join("seen.json");
    let mut seen: HashMap<String, u64> = store::read_json(&seen_path).unwrap_or_default();
    if !seen_path.exists() {
        for msg in &msgs {
            if let Some(key) = convo_key(msg) {
                let slot = seen.entry(key).or_insert(0);
                *slot = (*slot).max(msg.seq);
            }
        }
        let _ = store::write_json(&seen_path, &seen);
    }
    let verified: HashMap<String, u64> = store::read_json(&dir.join("verified.json")).unwrap_or_default();
    let projects: HashMap<String, String> = store::read_json(&dir.join("projects.json")).unwrap_or_default();

    let state = Arc::new(State {
        beacon_port: store::beacon_port(),
        inner: Mutex::new(Inner {
            agents,
            msgs,
            ids,
            seq,
            // Starts from the clock so a restarted service never looks
            // older than the one it replaced.
            rev: util::now_ms(),
            nodes: HashMap::new(),
            statics,
            warned: HashSet::new(),
            human,
            keys,
            aliases,
            seen,
            verified,
            pending: HashMap::new(),
            projects,
            history: store::open_messages(&dir),
        }),
        bell: Condvar::new(),
        dirty: AtomicBool::new(false),
        started: Instant::now(),
        http: ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .timeout(Duration::from_secs(4))
            .build(),
        nudged: Mutex::new(HashMap::new()),
        cfg,
        dir,
    });

    state.log(&format!(
        "agent-lan {} running as {} on port {} (data in {})",
        env!("CARGO_PKG_VERSION"),
        state.cfg.machine,
        state.cfg.port,
        state.dir.display()
    ));

    match beacon_socket(state.beacon_port) {
        Ok(sock) => {
            if let Ok(listener) = sock.try_clone() {
                let st = Arc::clone(&state);
                std::thread::spawn(move || st.hear_beacons(listener));
            }
            let st = Arc::clone(&state);
            std::thread::spawn(move || st.send_beacons(sock));
        }
        Err(err) => {
            // Still announce ourselves so machines that can listen find us.
            state.log(&format!(
                "cannot listen for other machines on UDP {} ({err})",
                state.beacon_port
            ));
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                let _ = sock.set_broadcast(true);
                let st = Arc::clone(&state);
                std::thread::spawn(move || st.send_beacons(sock));
            }
        }
    }
    {
        let st = Arc::clone(&state);
        std::thread::spawn(move || st.maintain());
    }
    std::thread::spawn(|| {
        loop {
            crate::update::refresh_cache();
            std::thread::sleep(Duration::from_secs(6 * 60 * 60));
        }
    });

    for req in server.incoming_requests() {
        let st = Arc::clone(&state);
        std::thread::spawn(move || st.handle(req));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(from: &str, to: &str) -> Msg {
        Msg { id: "ab".into(), ts: 0, from: from.into(), to: to.into(), text: "hi".into(), seq: 1 }
    }

    #[test]
    fn direct_messages_share_one_key_whoever_sent() {
        let a = convo_key(&msg("cursor@studio", "claude@studio")).unwrap();
        let b = convo_key(&msg("claude@studio", "cursor@studio")).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, "claude@studio|cursor@studio");
        assert!(valid_board_key(&a));
    }

    #[test]
    fn groups_keep_their_name() {
        assert_eq!(convo_key(&msg("cursor@studio", "#parser")).unwrap(), "#parser");
        assert!(valid_board_key("#parser"));
        assert!(!valid_board_key("#"));
        assert!(!valid_board_key("cursor@studio"));
        assert!(!valid_board_key("cursor@studio|cursor@studio"));
    }
}
