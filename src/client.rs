//! How commands talk to the background service on this machine, and how
//! they start it when it is not running.

use crate::store;
use serde_json::Value;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Client {
    pub port: u16,
    http: ureq::Agent,
}

impl Client {
    pub fn new() -> Self {
        let port = store::port(&store::data_dir());
        let http = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .build();
        Client { port, http }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// True when the agent-lan service answers on this machine.
    pub fn ping(&self) -> bool {
        // A listening service accepts at once. Without this quick check,
        // Windows takes about two seconds to report that nothing is there.
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
            return false;
        }
        let reply = self
            .http
            .get(&self.url("/api/ping"))
            .timeout(Duration::from_secs(2))
            .call();
        match reply {
            Ok(resp) => resp
                .into_string()
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|v| v["app"] == "agent-lan"),
            Err(_) => false,
        }
    }

    pub fn call(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
        let sent = self
            .http
            .post(&self.url(path))
            .timeout(timeout)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match sent {
            Ok(resp) => {
                let text = resp.into_string().map_err(|e| e.to_string())?;
                serde_json::from_str(&text)
                    .map_err(|e| format!("unexpected reply from the service: {e}"))
            }
            Err(ureq::Error::Status(_, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_string))
                    .unwrap_or(text);
                Err(message)
            }
            Err(err) => Err(format!(
                "could not reach the agent-lan service on port {} ({err})",
                self.port
            )),
        }
    }

    /// Start the service if it is not already answering.
    pub fn ensure_daemon(&self) -> Result<(), String> {
        if self.ping() {
            return Ok(());
        }
        spawn_daemon()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            if self.ping() {
                return Ok(());
            }
        }
        Err(format!(
            "the background service did not start on port {}. See {}",
            self.port,
            store::data_dir().join("daemon.log").display()
        ))
    }
}

fn spawn_daemon() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = store::data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;

    // The service runs from the data folder so it never pins the folder
    // the calling agent happens to be working in.
    start_detached(&exe, &dir)
}

/// Start the service with no handles inherited from this process.
///
/// The standard library always lets a child inherit open handles. An
/// agent's tool runner usually captures output through pipes, and a
/// service that inherited those pipes would keep them open, so the runner
/// would wait for the service to exit and never return. Calling
/// CreateProcessW with inheritance turned off avoids that.
#[cfg(windows)]
fn start_detached(exe: &Path, dir: &Path) -> Result<(), String> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    let app = wide(exe.as_os_str());
    // Windows paths cannot contain quotes, so plain quoting is enough.
    let mut line = OsString::from("\"");
    line.push(exe);
    line.push("\" daemon");
    let cwd = wide(dir.as_os_str());

    let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    // Leave the caller's job when allowed, so the service outlives the
    // command that started it. Not every job permits this, so fall back.
    for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
        let mut line = wide(&line);
        // SAFETY: both structs are plain data for which all-zero is valid.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a live, NUL-terminated buffer or a
        // properly sized struct that outlives the call.
        let ok = unsafe {
            CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0, // do not inherit handles
                flags,
                null(),
                cwd.as_ptr(),
                &startup,
                &mut info,
            )
        };
        if ok != 0 {
            // SAFETY: on success both handles are valid and ours to close.
            unsafe {
                CloseHandle(info.hThread);
                CloseHandle(info.hProcess);
            }
            return Ok(());
        }
    }
    Err(format!(
        "could not start the background service: {}",
        std::io::Error::last_os_error()
    ))
}

#[cfg(not(windows))]
fn start_detached(exe: &Path, dir: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    Command::new(exe)
        .arg("daemon")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not start the background service: {e}"))
}
