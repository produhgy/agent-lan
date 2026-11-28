//! Small helpers: time, random ids, names, and local addresses.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn rand_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        let mut x = (now_ms() ^ (u64::from(std::process::id()) << 32)) | 1;
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validate an agent, group, or machine name. Names are case-insensitive
/// and stored lowercase.
pub fn handle(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_ascii_lowercase();
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok {
        Ok(name)
    } else {
        Err(format!(
            "must be 1-32 letters, digits, '-' or '_', starting with a letter or digit (got '{}')",
            raw.trim()
        ))
    }
}

/// A readable label shown instead of the address. The address itself does
/// not change, so existing conversations stay intact.
pub fn display_label(raw: &str) -> Result<String, String> {
    let label = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let ok = !label.is_empty()
        && label.chars().count() <= 40
        && label.chars().all(|c| !c.is_control())
        && label.chars().any(|c| c.is_alphanumeric());
    if ok {
        Ok(label)
    } else {
        Err("use 1-40 characters that say what this agent is doing".to_string())
    }
}

/// Turn free text such as a hostname into a valid name.
pub fn slug(raw: &str) -> Option<String> {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches(|c| c == '-' || c == '_').to_string();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// This machine's short name, used as the part after the @ in agent names.
pub fn machine_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
        })
        .unwrap_or_default();
    let short = raw.trim().split('.').next().unwrap_or("");
    slug(short).unwrap_or_else(|| "machine".to_string())
}

/// The address this machine uses to reach the rest of the network.
/// No packet is sent; connecting a UDP socket only picks a route.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(addr) if !addr.ip().is_loopback() && !addr.ip().is_unspecified() => {
            Some(*addr.ip())
        }
        _ => None,
    }
}

pub fn ago(ts: u64) -> String {
    let secs = now_ms().saturating_sub(ts) / 1000;
    match secs {
        0..=9 => "just now".to_string(),
        10..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// UTC timestamp such as 2026-11-25T16:04:05Z.
pub fn iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Days since 1970-01-01 to a calendar date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_lowercased_and_checked() {
        assert_eq!(handle(" Planner ").unwrap(), "planner");
        assert_eq!(handle("code-review_2").unwrap(), "code-review_2");
        assert!(handle("").is_err());
        assert!(handle("two words").is_err());
        assert!(handle("-lead").is_err());
        assert!(handle("name@machine").is_err());
        assert!(handle(&"x".repeat(33)).is_err());
    }

    #[test]
    fn display_labels_keep_spaces_and_reject_junk() {
        assert_eq!(display_label("  the parser  ").unwrap(), "the parser");
        assert_eq!(display_label("PR 12 review").unwrap(), "PR 12 review");
        assert!(display_label("").is_err());
        assert!(display_label("   ").is_err());
        assert!(display_label(&"x".repeat(41)).is_err());
        assert!(display_label("...").is_err());
    }

    #[test]
    fn slugs_come_from_hostnames() {
        assert_eq!(slug("DESKTOP-H1828TR").unwrap(), "desktop-h1828tr");
        assert_eq!(slug("Jo's MacBook Pro").unwrap(), "jo-s-macbook-pro");
        assert!(slug("...").is_none());
    }

    #[test]
    fn iso_matches_known_dates() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(iso(1_795_622_645_000), "2026-11-25T16:04:05Z");
    }

    #[test]
    fn hex_ids() {
        let id = rand_hex(8);
        assert!(is_hex(&id, 16, 16));
        assert_ne!(id, rand_hex(8));
        assert!(!is_hex("xyz", 1, 8));
    }
}
