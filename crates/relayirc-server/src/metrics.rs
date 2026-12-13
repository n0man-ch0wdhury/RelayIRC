//! Numbers about the running server, in the text format Prometheus reads.
//!
//! They never contain names, addresses or anything else about a person.

use std::fmt::{Display, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;

/// A number that tasks may change at any time. Nothing else depends on it, so
/// no ordering is needed.
#[derive(Debug, Default)]
pub struct Number(AtomicU64);

impl Number {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn set(&self, n: usize) {
        self.0.store(n as u64, Ordering::Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Changes that did not reach the database, for the whole process.
pub static LOST_WRITES: Number = Number::new();

/// How a client is connected.
#[derive(Debug, Clone, Copy)]
pub enum Transport {
    Tcp,
    Tls,
    Ws,
    Wss,
}

const TRANSPORTS: [&str; 4] = ["tcp", "tls", "ws", "wss"];

/// How reasons for a disconnection begin, and their labels. Some go on with
/// text by users, who must not be able to create labels.
const REASONS: [(&str, &str); 16] = [
    ("Quit", "quit"),
    ("Connection closed", "closed"),
    ("Ping timeout", "ping_timeout"),
    ("Read error", "read_error"),
    ("Write error", "write_error"),
    ("Line too long", "line_too_long"),
    ("Max SendQ exceeded", "sendq_exceeded"),
    ("Registration timeout", "registration_timeout"),
    ("Bad password", "bad_password"),
    ("Too many failed logins", "failed_logins"),
    ("Replaced by the account owner", "replaced"),
    ("Too many devices", "too_many_devices"),
    ("Password changed", "password_changed"),
    ("Killed", "killed"),
    ("Banned", "banned"),
    ("", "other"),
];

#[derive(Debug)]
pub struct Metrics {
    started: i64,
    pub max_clients: Number,
    pub registered: Number,
    pub registering: Number,
    pub channels: Number,
    pub queued_events: Number,
    pub history_messages: Number,
    connections: [Number; TRANSPORTS.len()],
    pub refused: Number,
    pub failed_handshakes: Number,
    pub web_requests: Number,
    disconnections: [Number; REASONS.len()],
    pub commands: Number,
    pub messages: Number,
    pub deliveries: Number,
    pub throttled: Number,
    pub logins: Number,
    pub failed_logins: Number,
    pub accounts_created: Number,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            started: Utc::now().timestamp(),
            max_clients: Number::new(),
            registered: Number::new(),
            registering: Number::new(),
            channels: Number::new(),
            queued_events: Number::new(),
            history_messages: Number::new(),
            connections: [const { Number::new() }; TRANSPORTS.len()],
            refused: Number::new(),
            failed_handshakes: Number::new(),
            web_requests: Number::new(),
            disconnections: [const { Number::new() }; REASONS.len()],
            commands: Number::new(),
            messages: Number::new(),
            deliveries: Number::new(),
            throttled: Number::new(),
            logins: Number::new(),
            failed_logins: Number::new(),
            accounts_created: Number::new(),
        }
    }
}

impl Metrics {
    pub fn connected(&self, transport: Transport) {
        self.connections[transport as usize].add(1);
    }

    pub fn disconnected(&self, reason: &str) {
        let known = REASONS
            .iter()
            .position(|(start, _)| reason.starts_with(start));
        if let Some(index) = known {
            self.disconnections[index].add(1);
        }
    }

    pub fn render(&self) -> String {
        let mut page = Page(String::with_capacity(8 * 1024));
        page.family("build_info", "gauge", "Always 1. The version is the label");
        page.sample(
            "build_info",
            &[("version", env!("CARGO_PKG_VERSION"))],
            1_u64,
        );
        for (name, help, value) in [
            (
                "max_clients",
                "Connections allowed at once",
                &self.max_clients,
            ),
            ("channels", "Channels that exist", &self.channels),
            (
                "queued_events",
                "Events waiting for the hub, which handles one at a time. Full at 1024",
                &self.queued_events,
            ),
            (
                "history_messages",
                "Messages kept for later",
                &self.history_messages,
            ),
        ] {
            page.family(name, "gauge", help);
            page.sample(name, &[], value.get());
        }
        page.family("clients", "gauge", "Clients connected now");
        for (state, value) in [
            ("registered", &self.registered),
            ("registering", &self.registering),
        ] {
            page.sample("clients", &[("state", state)], value.get());
        }

        let name = "connections_total";
        page.family(name, "counter", "Connections, after any handshake");
        for (transport, value) in TRANSPORTS.iter().zip(&self.connections) {
            page.sample(name, &[("transport", transport)], value.get());
        }
        let name = "disconnections_total";
        page.family(name, "counter", "Clients that have left, by reason");
        for ((_, reason), value) in REASONS.iter().zip(&self.disconnections) {
            page.sample(name, &[("reason", reason)], value.get());
        }
        let name = "logins_total";
        page.family(name, "counter", "Attempts to log in to an account");
        for (result, value) in [("success", &self.logins), ("failure", &self.failed_logins)] {
            page.sample(name, &[("result", result)], value.get());
        }
        for (name, help, value) in [
            (
                "refused_connections_total",
                "Connections turned away because the server was full",
                &self.refused,
            ),
            (
                "failed_handshakes_total",
                "Connections that failed the TLS or WebSocket handshake",
                &self.failed_handshakes,
            ),
            (
                "web_requests_total",
                "Requests for the web client's files",
                &self.web_requests,
            ),
            (
                "commands_total",
                "Commands received, including messages",
                &self.commands,
            ),
            (
                "messages_total",
                "Messages accepted, counted once for each target",
                &self.messages,
            ),
            (
                "deliveries_total",
                "Messages and replies queued for a client",
                &self.deliveries,
            ),
            (
                "throttled_total",
                "Lines delayed because the client exceeded its rate",
                &self.throttled,
            ),
            (
                "accounts_created_total",
                "Accounts created",
                &self.accounts_created,
            ),
            (
                "lost_writes_total",
                "Changes that could not be saved to the database",
                &LOST_WRITES,
            ),
        ] {
            page.family(name, "counter", help);
            page.sample(name, &[], value.get());
        }
        page.process(self.started);
        page.0
    }
}

struct Page(String);

impl Page {
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        // Writing to a String cannot fail.
        let _ = writeln!(self.0, "# HELP relayirc_{name} {help}");
        let _ = writeln!(self.0, "# TYPE relayirc_{name} {kind}");
    }

    /// Labels are fixed names, which need no escaping.
    fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
        let labels = if labels.is_empty() {
            String::new()
        } else {
            format!("{{{}}}", labels.join(","))
        };
        let _ = writeln!(self.0, "relayirc_{name}{labels} {value}");
    }

    /// Under the names that all programs use. The last two only on Linux.
    fn process(&mut self, started: i64) {
        let mut gauge = |name: &str, help: &str, value: u64| {
            let _ = writeln!(self.0, "# HELP process_{name} {help}");
            let _ = writeln!(
                self.0,
                "# TYPE process_{name} gauge\nprocess_{name} {value}"
            );
        };
        gauge(
            "start_time_seconds",
            "Start of the process, in Unix time",
            started.unsigned_abs(),
        );
        if let Some(bytes) = resident_memory() {
            gauge("resident_memory_bytes", "Memory in use", bytes);
        }
        if let Ok(files) = std::fs::read_dir("/proc/self/fd") {
            gauge(
                "open_fds",
                "Open files and connections",
                files.count() as u64,
            );
        }
    }
}

fn resident_memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format() {
        let metrics = Metrics::default();
        metrics.connected(Transport::Wss);
        for reason in ["Quit: Banned\"}", "Banned: x", "Quit", "Something new"] {
            metrics.disconnected(reason);
        }
        let page = metrics.render();
        for line in [
            "# TYPE relayirc_clients gauge",
            "relayirc_connections_total{transport=\"wss\"} 1",
            "relayirc_connections_total{transport=\"tcp\"} 0",
            "relayirc_disconnections_total{reason=\"quit\"} 2",
            "relayirc_disconnections_total{reason=\"banned\"} 1",
            "relayirc_disconnections_total{reason=\"other\"} 1",
        ] {
            assert!(page.lines().any(|l| l == line), "{line}\n{page}");
        }
        assert!(page.ends_with('\n') && !page.contains("\n\n"));
    }
}
