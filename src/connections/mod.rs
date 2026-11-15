//! Opt-in endpoint snapshots. An observation is evidence at one time, never a
//! packet trace, byte counter, exact connection lifetime, or cause of an outage.
pub(crate) mod history;
mod names;
#[cfg(windows)]
mod windows;

use anyhow::{Result, ensure};
pub use history::{ConnectionHistory, ConnectionQuery, ConnectionRow, ScanEvidence};
pub use names::{NameHint, cached_name};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, time::Duration};

pub const MAX_ENDPOINTS: usize = 4096;
pub const MAX_PROCESS_LOOKUPS: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Preferences {
    pub enabled: bool,
    pub interval_seconds: u32,
    pub retention_days: u32,
    pub max_observations: u32,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: 10,
            retention_days: 7,
            max_observations: 20_000,
        }
    }
}
impl Preferences {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (5..=300).contains(&self.interval_seconds),
            "Connection sampling must be 5–300 seconds."
        );
        ensure!(
            (1..=30).contains(&self.retention_days),
            "Connection retention must be 1–30 days."
        );
        ensure!(
            (5_000..=100_000).contains(&self.max_observations),
            "Keep 5,000–100,000 connection observations."
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}
impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// Windows FILETIME ticks, kept as an integer, not a rounded timestamp.
    /// None means identity could not be verified; never join those scans by PID.
    pub created_ticks: Option<u64>,
    pub name: Option<String>,
    pub path: Option<String>,
}
impl Process {
    pub fn unavailable(pid: u32) -> Self {
        Self {
            pid,
            created_ticks: None,
            name: None,
            path: None,
        }
    }
    pub fn created_at(&self) -> Option<f64> {
        self.created_ticks
            .map(|v| v as f64 / 10_000_000.0 - 11_644_473_600.0)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Endpoint {
    pub process: Process,
    pub protocol: Protocol,
    pub local: SocketAddr,
    pub remote: Option<SocketAddr>,
    /// The observed OS state; UDP is "Bound", not "Connected".
    pub state: String,
}
pub fn tcp_state(value: u32) -> &'static str {
    match value {
        1 => "Closed",
        2 => "Listening",
        3 => "SYN sent",
        4 => "SYN received",
        5 => "Established",
        6 => "FIN wait 1",
        7 => "FIN wait 2",
        8 => "Close wait",
        9 => "Closing",
        10 => "Last ACK",
        11 => "Time wait",
        12 => "Delete TCB",
        _ => "Unknown",
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub observed_at: f64,
    pub duration_ms: u64,
    pub endpoints: Vec<Endpoint>,
    pub complete: bool,
    pub warnings: Vec<String>,
}

pub trait Adapter: Send {
    fn snapshot(&mut self) -> Result<Snapshot>;
}
pub struct SystemAdapter;
impl Adapter for SystemAdapter {
    fn snapshot(&mut self) -> Result<Snapshot> {
        #[cfg(windows)]
        {
            windows::snapshot()
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("Connection snapshots are available on Windows only.")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Disabled,
    Paused,
    Waiting,
    Recording,
    Partial,
    Unavailable,
    Error,
}
impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Recording is off",
            Self::Paused => "Recording paused",
            Self::Waiting => "Waiting for a snapshot",
            Self::Recording => "Recording connections",
            Self::Partial => "Some endpoints are unavailable",
            Self::Unavailable => "Connection snapshots unavailable",
            Self::Error => "Connection history could not be saved",
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionStatus {
    pub phase: Phase,
    pub last_scan: Option<f64>,
    pub endpoints: usize,
    pub duration_ms: u64,
    pub warnings: Vec<String>,
}
impl Default for CollectionStatus {
    fn default() -> Self {
        Self {
            phase: Phase::Disabled,
            last_scan: None,
            endpoints: 0,
            duration_ms: 0,
            warnings: Vec::new(),
        }
    }
}

/// The policy gate is shared with fixture tests: disabled/paused/demo never call
/// the OS adapter. Collection errors are data, not a reason to stop health probes.
pub fn collect(
    adapter: &mut dyn Adapter,
    preferences: &Preferences,
    paused: bool,
    demo: bool,
) -> Option<Result<Snapshot>> {
    (preferences.enabled && !paused && !demo).then(|| adapter.snapshot())
}
pub fn retry_delay(preferences: &Preferences, failed: bool) -> Duration {
    Duration::from_secs(if failed {
        preferences.interval_seconds.max(60)
    } else {
        preferences.interval_seconds
    } as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Forbidden;
    impl Adapter for Forbidden {
        fn snapshot(&mut self) -> Result<Snapshot> {
            panic!("disabled adapter called")
        }
    }
    #[test]
    fn disabled_paused_and_demo_do_no_os_work() {
        let mut adapter = Forbidden;
        let mut prefs = Preferences::default();
        assert!(collect(&mut adapter, &prefs, false, false).is_none());
        prefs.enabled = true;
        assert!(collect(&mut adapter, &prefs, true, false).is_none());
        assert!(collect(&mut adapter, &prefs, false, true).is_none());
    }
}
