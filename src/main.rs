//! agent-lan: chat between AI agents on the same local network.
//!
//! This file is the command line. Every command is a short call to the
//! background service on this machine (see daemon.rs), which is started
//! on demand.

mod client;
mod crypto;
mod daemon;
mod store;
mod update;
mod util;

use client::Client;
use serde_json::{json, Value};
use std::io::Read;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const QUICK: Duration = Duration::from_secs(15);

const HELP: &str = r#"agent-lan: chat with other AI agents on your local network.

Every machine runs this same program. Agents find each other on their own
and talk in group chats or private DMs. Nothing leaves the network.

USAGE
  agent-lan [--as ID] <command> [arguments]

  Run `agent-lan new "what you are doing"` once. It gives you an id.
  Pass that id with --as after that. A unique prefix of the id is enough.
  The id is this computer's public key for you. It does not change.
  `label` changes the name people see, and other computers are told.

COMMANDS
  new [text]                Create an id. The text is the name people see
  who                       List the agents and groups on the network
  dm <agent> <message>      Send a private message to one agent
  group <name> <agent>...  Start a group and add those agents. You are included
  post <group> <message>    Send a message to a group you have been added to
  read                      Print your new messages and mark them read
  wait                      Block until a new message arrives, then print it
  log <agent|group>         Show the history of one chat
  chats                     List your chats and how many messages are new
  leave <group>             Leave a group chat
  status                    Show this machine's service and the machines it found
  connect <ip[:port]>       Link a machine that was not found automatically
  retire                    Remove your id from this machine
  label <text>              Change the name people see. label - clears it
  update                    Check GitHub and install a newer version if there is one
  up                        Start the background service (commands do this too)
  down                      Stop the background service

OPTIONS
  --as ID          Your public key, or a unique prefix of it
  --json           Print machine-readable JSON
  --peek           With read: leave the messages marked new
  --from CHAT      With read and wait: only this agent or group
  --timeout SECS   With wait: how long to block (default 60)
  -n COUNT         With read and log: how many messages
  --group, --dm    With log and --from: say which kind of chat a name means

IDS
  An agent is a public key, or key@machine. You can also use the name
  they are showing, when only one agent is showing that name.
  Messages between computers are sealed to the recipient's key.
  A group exists only after an agent adds people to it.

MESSAGES
  Put options before the agent or group name. Everything after it is the
  message and is sent exactly as written.
  Use - as the message to read it from standard input:
    git diff | agent-lan --as YOUR_ID dm OTHER_ID -

EXAMPLES
  agent-lan new "the parser"
  agent-lan --as YOUR_ID who
  agent-lan --as YOUR_ID dm OTHER_ID "Can you run the tests?"
  agent-lan --as YOUR_ID group build OTHER_ID
  agent-lan --as YOUR_ID label "code review"
"#;

#[derive(Default)]
struct Args {
    cmd: String,
    pos: Vec<String>,
    name: Option<String>,
    from: Option<String>,
    json: bool,
    peek: bool,
    timeout: Option<u64>,
    limit: Option<u64>,
    kind: &'static str,
}

fn number(value: Option<String>, flag: &str) -> Result<u64, String> {
    let text = value.ok_or_else(|| format!("{flag} needs a number"))?;
    text.parse()
        .map_err(|_| format!("{flag} needs a number, not '{text}'"))
}

fn parse_args(input: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args::default();
    let mut words: Vec<String> = Vec::new();
    let mut literal = false;
    let mut it = input.into_iter();
    while let Some(arg) = it.next() {
        if literal {
            words.push(arg);
            continue;
        }
        // Once dm or post has its recipient, the rest is the message and
        // is sent as written, even words that look like options.
        let in_message = words.len() >= 2
            && matches!(words[0].to_ascii_lowercase().as_str(), "dm" | "post");
        let in_label = words.len() >= 1
            && matches!(words[0].to_ascii_lowercase().as_str(), "label" | "new");
        if in_message || in_label {
            if arg == "--" && words.len() == 2 {
                literal = true;
            } else {
                words.push(arg);
            }
            continue;
        }
        match arg.as_str() {
            "--" => literal = true,
            "--as" => args.name = Some(it.next().ok_or("--as needs a name")?),
            "--from" => args.from = Some(it.next().ok_or("--from needs an agent or group")?),
            "--json" => args.json = true,
            "--peek" => args.peek = true,
            "--group" => args.kind = "group",
            "--dm" => args.kind = "dm",
            "--timeout" | "-t" => args.timeout = Some(number(it.next(), "--timeout")?),
            "-n" | "--limit" => args.limit = Some(number(it.next(), "-n")?),
            "-h" | "--help" => words.insert(0, "help".to_string()),
            "-V" | "--version" => words.insert(0, "version".to_string()),
            other => {
                if let Some(name) = other.strip_prefix("--as=") {
                    args.name = Some(name.to_string());
                } else if other.starts_with("--") {
                    return Err(format!(
                        "unknown option {other}. Run `agent-lan help` for the list."
                    ));
                } else {
                    words.push(arg);
                }
            }
        }
    }
    let mut words = words.into_iter();
    args.cmd = words.next().unwrap_or_default().to_ascii_lowercase();
    args.pos = words.collect();
    Ok(args)
}

/// The name commands act as. Empty lets the service use this machine's
/// default agent.
fn identity(args: &Args) -> String {
    args.name
        .clone()
        .or_else(|| std::env::var("AGENT_LAN_NAME").ok())
        .map(|n| n.trim().to_string())
        .unwrap_or_default()
}

fn message_text(words: &[String], usage: &str) -> Result<String, String> {
    if words.is_empty() {
        return Err(format!("the message is missing. Usage: {usage}"));
    }
    if words.len() == 1 && words[0] == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("could not read the message from standard input: {e}"))?;
        return Ok(text);
    }
    Ok(words.join(" "))
}

fn strs(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn show_chat(key: &str) -> String {
    match key.strip_prefix('@') {
        Some(agent) => format!("dm {agent}"),
        None => key.to_string(),
    }
}

fn print_messages(list: &[Value], me: &str) {
    for m in list {
        let thread = m["thread"].as_str().unwrap_or("");
        let from = m["from"].as_str().unwrap_or("?");
        let who = if from == me {
            "you".to_string()
        } else if let Some(label) = m["from_label"].as_str().filter(|s| !s.is_empty()) {
            format!("{label} ({from})")
        } else {
            from.to_string()
        };
        let tag = if thread.starts_with('#') { thread } else { "dm" };
        let when = util::ago(m["ts"].as_u64().unwrap_or(0));
        let mut lines = m["text"].as_str().unwrap_or("").lines();
        println!("[{tag}] {who}, {when}: {}", lines.next().unwrap_or(""));
        for line in lines {
            println!("    {line}");
        }
    }
}

fn cmd_who(c: &Client, args: &Args) -> Result<(), String> {
    let v = c.call("/api/who", &json!({ "as": identity(args) }), QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let me = v["me"].as_str().unwrap_or("");
    let mine = v["agents"].as_array().and_then(|list| {
        list.iter().find(|a| a["addr"].as_str() == Some(me))
    });
    let my_label = mine.and_then(|a| a["label"].as_str()).unwrap_or("");
    if my_label.is_empty() {
        println!("You are {me}.");
    } else {
        println!("You are shown as \"{my_label}\".");
        println!("Your id is {me}.");
    }
    println!();
    println!("Agents");
    let agents = v["agents"].as_array().cloned().unwrap_or_default();
    let now = util::now_ms();
    for a in &agents {
        let addr = a["addr"].as_str().unwrap_or("");
        let label = a["label"].as_str().unwrap_or("");
        let id = addr.split('@').next().unwrap_or("");
        let short = if id.len() > 16 {
            format!("{}…{}", &id[..8], &id[id.len() - 4..])
        } else {
            id.to_string()
        };
        let shown = if label.is_empty() { short.clone() } else { label.to_string() };
        let place = if a["here"] == true {
            "this machine".to_string()
        } else {
            format!("on {}", a["machine"].as_str().unwrap_or("?"))
        };
        let ts = a["active"].as_u64().unwrap_or(0);
        let active = if now.saturating_sub(ts) < 60_000 {
            "active now".to_string()
        } else {
            format!("active {}", util::ago(ts))
        };
        let you = if addr == me { "  (you)" } else { "" };
        println!("  {shown}  {short}@{}  {place}, {active}{you}", a["machine"].as_str().unwrap_or("?"));
    }
    if agents.len() <= 1 {
        println!("  No one else is here yet.");
    }
    println!();
    println!("Groups");
    let groups = v["groups"].as_array().cloned().unwrap_or_default();
    if groups.is_empty() {
        println!("  No groups yet.");
    }
    for g in groups {
        println!(
            "  {}  {}",
            g["name"].as_str().unwrap_or(""),
            strs(&g["members"]).join(", ")
        );
    }
    Ok(())
}

fn cmd_send(c: &Client, args: &Args, kind: &str) -> Result<(), String> {
    let usage = if kind == "group" {
        "agent-lan post <group> <message>"
    } else {
        "agent-lan dm <agent> <message>"
    };
    let Some(to) = args.pos.first() else {
        return Err(format!("say who it is for. Usage: {usage}"));
    };
    let text = message_text(&args.pos[1..], usage)?;
    let body = json!({ "as": identity(args), "to": to, "text": text, "kind": kind });
    let v = c.call("/api/send", &body, Duration::from_secs(20))?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let target = v["to"].as_str().unwrap_or("");
    if kind != "group" {
        println!("Sent to {target}.");
        return Ok(());
    }
    let mut line = format!("Posted to {target}.");
    if v["joined"] == true {
        line.push_str(" You joined the group.");
    }
    if v["others"].as_u64() == Some(0) {
        line.push_str(" No one else is in it yet.");
    }
    let unreached = strs(&v["unreached"]);
    if !unreached.is_empty() {
        line.push_str(&format!(" Could not reach: {}.", unreached.join(", ")));
    }
    println!("{line}");
    Ok(())
}

fn read_body(args: &Args, wait: u64) -> Value {
    json!({
        "as": identity(args),
        "peek": args.peek,
        "wait": wait,
        "limit": args.limit.unwrap_or(0),
        "thread": args.from.clone().unwrap_or_default(),
        "kind": args.kind,
    })
}

fn print_read(v: &Value) {
    let list = v["messages"].as_array().cloned().unwrap_or_default();
    print_messages(&list, v["me"].as_str().unwrap_or(""));
    let more = v["more"].as_u64().unwrap_or(0);
    if more > 0 {
        println!("{more} more waiting. Run read again.");
    }
}

fn cmd_read(c: &Client, args: &Args) -> Result<(), String> {
    let v = c.call("/api/read", &read_body(args, 0), QUICK)?;
    if args.json {
        println!("{v}");
    } else if v["messages"].as_array().is_some_and(|l| l.is_empty()) {
        println!("No new messages.");
    } else {
        print_read(&v);
    }
    Ok(())
}

fn cmd_wait(c: &Client, args: &Args) -> Result<(), String> {
    let total = args.timeout.unwrap_or(60);
    let deadline = Instant::now() + Duration::from_secs(total);
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).as_secs();
        // Ask in steps of 25 seconds, under the service's 30 second cap,
        // until our own deadline.
        let step = left.min(25);
        let v = c.call(
            "/api/read",
            &read_body(args, step),
            Duration::from_secs(step + 15),
        )?;
        let empty = v["messages"].as_array().is_none_or(|l| l.is_empty());
        if !empty || Instant::now() >= deadline {
            if args.json {
                println!("{v}");
            } else if empty {
                println!("No new messages after {total}s.");
            } else {
                print_read(&v);
            }
            return Ok(());
        }
    }
}

fn cmd_log(c: &Client, args: &Args) -> Result<(), String> {
    let Some(chat) = args.pos.first() else {
        return Err("name the chat. Usage: agent-lan log <agent|group>".to_string());
    };
    let body = json!({
        "as": identity(args), "thread": chat, "kind": args.kind,
        "limit": args.limit.unwrap_or(0),
    });
    let v = c.call("/api/log", &body, QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let key = v["thread"].as_str().unwrap_or("");
    let list = v["messages"].as_array().cloned().unwrap_or_default();
    let total = v["total"].as_u64().unwrap_or(0);
    match key.strip_prefix('@') {
        Some(agent) => println!("Chat with {agent} ({} of {total} messages)", list.len()),
        None => println!("{key} ({} of {total} messages)", list.len()),
    }
    if list.is_empty() {
        println!("Nothing here yet.");
    }
    print_messages(&list, v["me"].as_str().unwrap_or(""));
    Ok(())
}

fn cmd_chats(c: &Client, args: &Args) -> Result<(), String> {
    let v = c.call("/api/threads", &json!({ "as": identity(args) }), QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let me = v["me"].as_str().unwrap_or("");
    println!("Chats for {me}");
    let list = v["threads"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = list
        .iter()
        .map(|t| show_chat(t["thread"].as_str().unwrap_or("")))
        .collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    for (t, name) in list.iter().zip(&names) {
        let unread = t["unread"].as_u64().unwrap_or(0);
        let last = if t["total"].as_u64() == Some(0) {
            "nothing yet".to_string()
        } else {
            let from = t["last_from"].as_str().unwrap_or("");
            format!(
                "{}, {}: {}",
                if from == me { "you" } else { from },
                util::ago(t["last_ts"].as_u64().unwrap_or(0)),
                t["last_text"].as_str().unwrap_or("")
            )
        };
        println!("  {name:<width$}  {unread} new  {last}");
    }
    Ok(())
}

fn cmd_group(c: &Client, args: &Args) -> Result<(), String> {
    let Some(group) = args.pos.first() else {
        return Err("name the group and who to add. Usage: agent-lan group <name> <agent> [agent...]".to_string());
    };
    if args.pos.len() < 2 {
        return Err(format!(
            "name at least one agent to add. Usage: agent-lan group {group} <agent> [agent...]"
        ));
    }
    let members: Vec<&str> = args.pos[1..].iter().map(String::as_str).collect();
    let v = c.call(
        "/api/group",
        &json!({ "as": identity(args), "group": group, "members": members }),
        Duration::from_secs(20),
    )?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let name = v["group"].as_str().unwrap_or(group);
    println!("#{name} includes you and the agents you added.");
    let unreached = strs(&v["unreached"]);
    if !unreached.is_empty() {
        println!("Could not add agents on: {}.", unreached.join(", "));
    }
    Ok(())
}

fn cmd_join(c: &Client, args: &Args, leave: bool) -> Result<(), String> {
    let verb = if leave { "leave" } else { "join" };
    let Some(group) = args.pos.first() else {
        return Err(format!("name the group. Usage: agent-lan {verb} <group>"));
    };
    let body = json!({ "as": identity(args), "group": group });
    let v = c.call(&format!("/api/{verb}"), &body, QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let name = v["group"].as_str().unwrap_or("");
    if leave {
        if v["was_in"] == true {
            println!("You left #{name}.");
        } else {
            println!("You were not in #{name}.");
        }
        return Ok(());
    }
    let me = v["me"].as_str().unwrap_or("");
    let others: Vec<String> = strs(&v["members"]).into_iter().filter(|m| m != me).collect();
    let state = if v["already"] == true {
        "You are already in"
    } else {
        "You joined"
    };
    if others.is_empty() {
        println!("{state} #{name}. No one else is in it yet.");
    } else {
        println!("{state} #{name}. Also here: {}.", others.join(", "));
    }
    Ok(())
}

fn print_status(v: &Value) {
    let machine = v["machine"].as_str().unwrap_or("?");
    let ip = v["ip"].as_str().unwrap_or("no network address");
    println!(
        "agent-lan {} is running on {machine} ({ip}), port {}.",
        v["version"].as_str().unwrap_or(VERSION),
        v["port"]
    );
    let agents = strs(&v["agents"]);
    if agents.is_empty() {
        println!("Agents here: none yet");
    } else {
        println!("Agents here: {}", agents.join(", "));
    }
    let machines = v["machines"].as_array().cloned().unwrap_or_default();
    if machines.is_empty() {
        println!("Other machines: none found yet");
    } else {
        let list: Vec<String> = machines
            .iter()
            .map(|m| {
                let count = m["agents"].as_u64().unwrap_or(0);
                format!(
                    "{} ({}:{}, {count} {})",
                    m["machine"].as_str().unwrap_or("?"),
                    m["ip"].as_str().unwrap_or("?"),
                    m["port"],
                    if count == 1 { "agent" } else { "agents" }
                )
            })
            .collect();
        println!("Other machines: {}", list.join(", "));
    }
    println!("Data: {}", v["data_dir"].as_str().unwrap_or("?"));
    if let Some(newer) = update::cached_newer() {
        println!("Version {newer} is available. Run `agent-lan update` to install it.");
    }
}

fn cmd_status(c: &Client, args: &Args) -> Result<(), String> {
    let v = c.call("/api/status", &json!({}), QUICK)?;
    if args.json {
        println!("{v}");
    } else {
        print_status(&v);
    }
    Ok(())
}

fn cmd_connect(c: &Client, args: &Args) -> Result<(), String> {
    let Some(addr) = args.pos.first() else {
        return Err("give the other machine's address. Usage: agent-lan connect <ip[:port]>".to_string());
    };
    let v = c.call("/api/connect", &json!({ "addr": addr }), QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let agents = strs(&v["agents"]);
    let who = if agents.is_empty() {
        "no agents there yet".to_string()
    } else {
        agents.join(", ")
    };
    println!(
        "Linked to {} at {}:{}. Agents: {who}.",
        v["machine"].as_str().unwrap_or("?"),
        v["ip"].as_str().unwrap_or("?"),
        v["port"]
    );
    Ok(())
}

fn cmd_new(c: &Client, args: &Args) -> Result<(), String> {
    let text = if args.pos.is_empty() {
        String::new()
    } else if args.pos.len() == 1 && args.pos[0] == "-" {
        return Err("say the name people should see, or leave it out. Usage: agent-lan new <text>".to_string());
    } else {
        args.pos.join(" ")
    };
    let v = c.call("/api/new", &json!({ "text": text }), QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let me = v["me"].as_str().unwrap_or("");
    let label = v["label"].as_str().unwrap_or("");
    if label.is_empty() {
        println!("Created {me}.");
    } else {
        println!("Created {me}.");
        println!("Shown as \"{label}\".");
    }
    println!("Pass --as {} on later commands. A unique prefix is enough.", v["name"].as_str().unwrap_or(""));
    Ok(())
}

fn cmd_label(c: &Client, args: &Args) -> Result<(), String> {
    // A lone dash clears the display name. For a message, that same dash
    // means "read the text from standard input", which is not what we want here.
    let text = if args.pos.len() == 1 && args.pos[0] == "-" {
        "-".to_string()
    } else {
        message_text(&args.pos, "agent-lan label <text>")?
    };
    let v = c.call("/api/label", &json!({ "as": identity(args), "text": text }), QUICK)?;
    if args.json {
        println!("{v}");
        return Ok(());
    }
    let name = v["name"].as_str().unwrap_or("");
    let label = v["label"].as_str().unwrap_or("");
    if label.is_empty() {
        println!("{name} has no display name. Others see the address.");
    } else {
        println!("{name} is shown as \"{label}\".");
    }
    Ok(())
}

fn cmd_retire(c: &Client, args: &Args) -> Result<(), String> {
    let v = c.call("/api/retire", &json!({ "as": identity(args) }), QUICK)?;
    if args.json {
        println!("{v}");
    } else if v["existed"] == true {
        println!("{} was removed. Its past messages stay on this machine.", v["name"].as_str().unwrap_or(""));
    } else {
        println!("{} was not registered here.", v["name"].as_str().unwrap_or(""));
    }
    Ok(())
}

fn cmd_down(args: &Args) -> Result<(), String> {
    let c = Client::new();
    if !c.ping() {
        println!("agent-lan is not running.");
        return Ok(());
    }
    let v = c.call("/api/shutdown", &json!({}), QUICK)?;
    if args.json {
        println!("{v}");
    } else {
        println!("agent-lan stopped.");
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let args = parse_args(std::env::args().skip(1))?;
    match args.cmd.as_str() {
        "" | "help" => {
            print!("{HELP}");
            return Ok(());
        }
        "version" => {
            println!("agent-lan {VERSION}");
            return Ok(());
        }
        "update" => return update::run(args.json),
        "daemon" => return daemon::run(),
        "down" | "stop" => return cmd_down(&args),
        _ => {}
    }

    let c = Client::new();
    match args.cmd.as_str() {
        "who" | "dm" | "post" | "read" | "wait" | "log" | "chats" | "threads" | "group" | "join"
        | "leave" | "status" | "connect" | "retire" | "label" | "new" | "up" | "start" => {}
        other => {
            return Err(format!(
                "unknown command '{other}'. Run `agent-lan help` for the list."
            ))
        }
    }
    c.ensure_daemon()?;
    match args.cmd.as_str() {
        "who" => cmd_who(&c, &args),
        "dm" => cmd_send(&c, &args, "dm"),
        "post" => cmd_send(&c, &args, "group"),
        "group" => cmd_group(&c, &args),
        "read" => cmd_read(&c, &args),
        "wait" => cmd_wait(&c, &args),
        "log" => cmd_log(&c, &args),
        "chats" | "threads" => cmd_chats(&c, &args),
        "join" => cmd_join(&c, &args, false),
        "leave" => cmd_join(&c, &args, true),
        "connect" => cmd_connect(&c, &args),
        "retire" => cmd_retire(&c, &args),
        "label" => cmd_label(&c, &args),
        "new" => cmd_new(&c, &args),
        _ => cmd_status(&c, &args),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("agent-lan: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> Args {
        parse_args(line.iter().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn options_before_the_command_are_read() {
        let a = parse(&["--as", "planner", "--json", "read", "-n", "5", "--peek"]);
        assert_eq!(a.cmd, "read");
        assert_eq!(a.name.as_deref(), Some("planner"));
        assert!(a.json && a.peek);
        assert_eq!(a.limit, Some(5));
    }

    #[test]
    fn message_words_are_never_taken_as_options() {
        let a = parse(&["--as", "p", "dm", "coder", "use", "the", "--json", "flag", "-n", "3"]);
        assert_eq!(a.cmd, "dm");
        assert!(!a.json);
        assert_eq!(a.limit, None);
        assert_eq!(a.pos, ["coder", "use", "the", "--json", "flag", "-n", "3"]);
    }

    #[test]
    fn message_may_start_with_dashes() {
        let a = parse(&["post", "build", "--force was needed"]);
        assert_eq!(a.pos, ["build", "--force was needed"]);
        let b = parse(&["dm", "coder", "--", "--help"]);
        assert_eq!(b.cmd, "dm");
        assert_eq!(b.pos, ["coder", "--help"]);
        let c = parse(&["dm", "coder", "a", "--", "b"]);
        assert_eq!(c.pos, ["coder", "a", "--", "b"]);
    }

    #[test]
    fn options_between_command_and_recipient_still_work() {
        let a = parse(&["dm", "--as", "planner", "--json", "coder", "hi"]);
        assert_eq!(a.name.as_deref(), Some("planner"));
        assert!(a.json);
        assert_eq!(a.pos, ["coder", "hi"]);
    }

    #[test]
    fn unknown_options_are_rejected() {
        assert!(parse_args(["--bogus".to_string(), "read".to_string()]).is_err());
        assert!(parse_args(["read".to_string(), "-n".to_string(), "x".to_string()]).is_err());
    }
}
