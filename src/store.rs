//! What is kept on disk: this machine's identity, its agents, and the
//! message history.

use crate::util;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 47800;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    /// Random id for this install. Stays the same if the machine is renamed.
    pub node: String,
    /// The part after the @ in agent names.
    pub machine: String,
    pub port: u16,
    /// The person at this computer, stored as their public key.
    #[serde(default)]
    pub human: Option<String>,
}

/// An agent that lives on this machine.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Agent {
    /// Public key, hex. This is the id other agents send to.
    pub name: String,
    /// Groups this agent has been added to, without the leading '#'.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Last message read in each chat, by local sequence number.
    #[serde(default)]
    pub cursors: HashMap<String, u64>,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub active: u64,
    /// Shown in place of the address. Empty means there is no vanity name.
    #[serde(default)]
    pub label: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Msg {
    pub id: String,
    pub ts: u64,
    /// Sender, as name@machine.
    pub from: String,
    /// name@machine for a DM, or #group.
    pub to: String,
    pub text: String,
    /// Order of arrival on this machine. Other machines number differently.
    #[serde(default)]
    pub seq: u64,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

pub fn data_dir() -> PathBuf {
    if let Some(custom) = env("AGENT_LAN_HOME") {
        return PathBuf::from(custom);
    }
    #[cfg(windows)]
    {
        if let Some(base) = env("LOCALAPPDATA") {
            return PathBuf::from(base).join("agent-lan");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env("HOME") {
            return PathBuf::from(home).join("Library/Application Support/agent-lan");
        }
    }
    if let Some(xdg) = env("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("agent-lan");
    }
    if let Some(home) = env("HOME").or_else(|| env("USERPROFILE")) {
        return PathBuf::from(home).join(".local").join("share").join("agent-lan");
    }
    PathBuf::from(".agent-lan")
}

fn env_port(key: &str) -> Option<u16> {
    env(key).and_then(|v| v.trim().parse().ok()).filter(|p| *p != 0)
}

/// The port commands use to reach the service on this machine.
pub fn port(dir: &Path) -> u16 {
    env_port("AGENT_LAN_PORT")
        .or_else(|| read_json::<Config>(&dir.join("config.json")).map(|c| c.port))
        .unwrap_or(DEFAULT_PORT)
}

pub fn beacon_port() -> u16 {
    env_port("AGENT_LAN_BEACON_PORT").unwrap_or(DEFAULT_PORT)
}

/// Read the saved identity, creating it on first run. Only the service
/// calls this, so two commands cannot race to create two identities.
pub fn load_config(dir: &Path) -> Config {
    let path = dir.join("config.json");
    let mut cfg = read_json::<Config>(&path).unwrap_or_else(|| {
        let fresh = Config {
            node: util::rand_hex(8),
            machine: util::machine_name(),
            port: DEFAULT_PORT,
            human: None,
        };
        let _ = write_json(&path, &fresh);
        fresh
    });
    if let Some(port) = env_port("AGENT_LAN_PORT") {
        cfg.port = port;
    }
    if let Some(machine) = env("AGENT_LAN_MACHINE").and_then(|m| util::slug(&m)) {
        cfg.machine = machine;
    }
    cfg
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write through a temp file so a crash never leaves a half-written file.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

pub fn load_messages(dir: &Path) -> Vec<Msg> {
    let Ok(file) = File::open(dir.join("messages.jsonl")) else {
        return Vec::new();
    };
    let mut out: Vec<Msg> = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        if let Ok(msg) = serde_json::from_str::<Msg>(&line) {
            out.push(msg);
        }
    }
    out
}

pub fn open_messages(dir: &Path) -> Option<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("messages.jsonl"))
        .ok()
}

/// Replace the history file. Used when ids change, before the file is
/// opened for appending.
pub fn rewrite_messages(dir: &Path, msgs: &[Msg]) -> std::io::Result<()> {
    let path = dir.join("messages.jsonl");
    let mut text = String::new();
    for msg in msgs {
        let line = serde_json::to_string(msg)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
        text.push_str(&line);
        text.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, &path)
}

pub fn append_line(path: &Path, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
