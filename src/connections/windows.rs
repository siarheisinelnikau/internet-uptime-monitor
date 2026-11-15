//! Read-only IP Helper snapshots. No driver, service, packet capture, ETW
//! session, debug privilege, or elevation. Tests below decode synthetic tables.
use super::*;
use anyhow::{bail, ensure};
use std::{
    collections::HashMap,
    mem::{offset_of, size_of},
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV6},
    ptr,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME},
    NetworkManagement::IpHelper::*,
    Networking::WinSock::{AF_INET, AF_INET6},
    System::{
        SystemInformation::GetSystemTimeAsFileTime,
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    },
};

const MAX_TABLE_BYTES: usize = 16 * 1024 * 1024;

// Only called with SDK row types made entirely of integers/byte arrays. Their
// table offset comes from the matching SDK table, never an assumed C alignment.
unsafe fn decode<T: Copy>(bytes: &[u8], offset: usize) -> Result<(Vec<T>, bool)> {
    ensure!(
        bytes.len() >= 4 && offset <= bytes.len(),
        "Truncated IP Helper table header."
    );
    let count = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize;
    let required = count
        .checked_mul(size_of::<T>())
        .and_then(|v| v.checked_add(offset));
    ensure!(
        required.is_some_and(|v| v <= bytes.len()),
        "Truncated IP Helper table rows."
    );
    let rows = (0..count.min(MAX_ENDPOINTS))
        .map(|i| {
            // SAFETY: required was checked above; SDK rows accept every bit pattern.
            unsafe {
                ptr::read_unaligned(bytes.as_ptr().add(offset + i * size_of::<T>()).cast::<T>())
            }
        })
        .collect();
    Ok((rows, count > MAX_ENDPOINTS))
}

unsafe fn table<T: Copy>(tcp: bool, family: u32, offset: usize) -> Result<(Vec<T>, bool)> {
    let mut needed = 0u32;
    let call = |buffer, size| unsafe {
        if tcp {
            GetExtendedTcpTable(buffer, size, 0, family, TCP_TABLE_OWNER_PID_ALL, 0)
        } else {
            GetExtendedUdpTable(buffer, size, 0, family, UDP_TABLE_OWNER_PID, 0)
        }
    };
    let first = call(ptr::null_mut(), &mut needed);
    ensure!(
        first == ERROR_INSUFFICIENT_BUFFER || first == 0,
        "IP Helper table unavailable (Windows {first})."
    );
    for _ in 0..3 {
        ensure!(
            (4..=MAX_TABLE_BYTES).contains(&(needed as usize)),
            "IP Helper table exceeds the memory limit."
        );
        // u64 alignment is sufficient for every SDK table used here.
        let mut storage = vec![0u64; (needed as usize).div_ceil(8)];
        let allocated = storage.len() * 8;
        let mut returned = allocated as u32;
        let code = call(storage.as_mut_ptr().cast(), &mut returned);
        if code == ERROR_INSUFFICIENT_BUFFER {
            needed = returned;
            continue;
        }
        ensure!(code == 0, "IP Helper table unavailable (Windows {code}).");
        ensure!(
            returned as usize <= allocated,
            "Invalid IP Helper table length."
        );
        // SAFETY: initialized allocation with the checked returned byte length.
        let bytes =
            unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), returned as usize) };
        return unsafe { decode::<T>(bytes, offset) };
    }
    bail!("IP Helper table changed too quickly; retrying later.")
}

fn port(raw: u32) -> u16 {
    u16::from_be(raw as u16)
}
fn ipv4(raw: u32, p: u32) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::from(raw.to_ne_bytes()), port(p)))
}
fn ipv6(raw: [u8; 16], scope: u32, p: u32) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::from(raw),
        port(p),
        0,
        u32::from_be(scope),
    ))
}
fn ticks(time: FILETIME) -> u64 {
    (time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64
}

fn process(pid: u32, scan_started: u64) -> Process {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return Process::unavailable(pid);
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let known = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        let created = ticks(created);
        let mut result = Process::unavailable(pid);
        // Reject PID reuse after collection began: this handle could otherwise
        // label an old table entry with an unrelated newly created executable.
        if known && valid_lifetime(created, scan_started) {
            result.created_ticks = Some(created);
            let mut buffer = vec![0u16; 32_768];
            let mut length = buffer.len() as u32;
            if QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) != 0 {
                let path = String::from_utf16_lossy(&buffer[..length as usize]);
                result.name = path.rsplit(['\\', '/']).next().map(str::to_owned);
                result.path = Some(path);
            }
        }
        CloseHandle(handle);
        result
    }
}
fn valid_lifetime(created: u64, started: u64) -> bool {
    created > 0 && created <= started
}

pub(super) fn snapshot() -> Result<Snapshot> {
    let started = Instant::now();
    let mut filetime = FILETIME::default();
    unsafe {
        GetSystemTimeAsFileTime(&mut filetime);
    }
    let scan_started = ticks(filetime);
    let mut snapshot = Snapshot {
        observed_at: crate::model::now(),
        duration_ms: 0,
        endpoints: Vec::new(),
        complete: true,
        warnings: Vec::new(),
    };
    let mut sources = 0;
    let mut add = |label: &str, result: Result<(Vec<Endpoint>, bool)>| match result {
        Ok((rows, limited)) => {
            sources += 1;
            let remaining = MAX_ENDPOINTS - snapshot.endpoints.len();
            if limited || rows.len() > remaining {
                snapshot.complete = false;
                snapshot
                    .warnings
                    .push(format!("{label}: endpoint limit reached."));
            }
            snapshot.endpoints.extend(rows.into_iter().take(remaining));
        }
        Err(error) => {
            snapshot.complete = false;
            snapshot.warnings.push(format!("{label}: {error}"));
        }
    };
    unsafe {
        add(
            "TCP/IPv4",
            table::<MIB_TCPROW_OWNER_PID>(
                true,
                AF_INET as u32,
                offset_of!(MIB_TCPTABLE_OWNER_PID, table),
            )
            .map(|(rows, limited)| {
                (
                    rows.into_iter()
                        .map(|r| Endpoint {
                            process: Process::unavailable(r.dwOwningPid),
                            protocol: Protocol::Tcp,
                            local: ipv4(r.dwLocalAddr, r.dwLocalPort),
                            remote: (r.dwState != 2 && r.dwRemotePort != 0)
                                .then(|| ipv4(r.dwRemoteAddr, r.dwRemotePort)),
                            state: tcp_state(r.dwState).into(),
                        })
                        .collect(),
                    limited,
                )
            }),
        );
        add(
            "TCP/IPv6",
            table::<MIB_TCP6ROW_OWNER_PID>(
                true,
                AF_INET6 as u32,
                offset_of!(MIB_TCP6TABLE_OWNER_PID, table),
            )
            .map(|(rows, limited)| {
                (
                    rows.into_iter()
                        .map(|r| Endpoint {
                            process: Process::unavailable(r.dwOwningPid),
                            protocol: Protocol::Tcp,
                            local: ipv6(r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort),
                            remote: (r.dwState != 2 && r.dwRemotePort != 0)
                                .then(|| ipv6(r.ucRemoteAddr, r.dwRemoteScopeId, r.dwRemotePort)),
                            state: tcp_state(r.dwState).into(),
                        })
                        .collect(),
                    limited,
                )
            }),
        );
        add(
            "UDP/IPv4",
            table::<MIB_UDPROW_OWNER_PID>(
                false,
                AF_INET as u32,
                offset_of!(MIB_UDPTABLE_OWNER_PID, table),
            )
            .map(|(rows, limited)| {
                (
                    rows.into_iter()
                        .map(|r| Endpoint {
                            process: Process::unavailable(r.dwOwningPid),
                            protocol: Protocol::Udp,
                            local: ipv4(r.dwLocalAddr, r.dwLocalPort),
                            remote: None,
                            state: "Bound".into(),
                        })
                        .collect(),
                    limited,
                )
            }),
        );
        add(
            "UDP/IPv6",
            table::<MIB_UDP6ROW_OWNER_PID>(
                false,
                AF_INET6 as u32,
                offset_of!(MIB_UDP6TABLE_OWNER_PID, table),
            )
            .map(|(rows, limited)| {
                (
                    rows.into_iter()
                        .map(|r| Endpoint {
                            process: Process::unavailable(r.dwOwningPid),
                            protocol: Protocol::Udp,
                            local: ipv6(r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort),
                            remote: None,
                            state: "Bound".into(),
                        })
                        .collect(),
                    limited,
                )
            }),
        );
    }
    ensure!(sources > 0, "{}", snapshot.warnings.join("\n"));
    let mut processes = HashMap::new();
    for endpoint in &mut snapshot.endpoints {
        let pid = endpoint.process.pid;
        if !processes.contains_key(&pid) && processes.len() < MAX_PROCESS_LOOKUPS {
            processes.insert(pid, process(pid, scan_started));
        }
        if let Some(identity) = processes.get(&pid) {
            endpoint.process = identity.clone();
        }
    }
    if snapshot
        .endpoints
        .iter()
        .any(|e| e.process.created_ticks.is_none())
    {
        snapshot.warnings.push(
            "Some process identities are unavailable; those observations are kept separate.".into(),
        );
    }
    snapshot.duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_synthetic_tables_and_rejects_truncation() {
        let row = MIB_TCPROW_OWNER_PID {
            dwLocalAddr: u32::from_ne_bytes([127, 0, 0, 1]),
            dwLocalPort: 8080u16.to_be() as u32,
            dwRemoteAddr: u32::from_ne_bytes([192, 0, 2, 1]),
            dwRemotePort: 443u16.to_be() as u32,
            dwState: 5,
            dwOwningPid: 42,
        };
        let mut bytes = 1u32.to_ne_bytes().to_vec();
        let data = unsafe {
            std::slice::from_raw_parts(
                (&row as *const MIB_TCPROW_OWNER_PID).cast::<u8>(),
                size_of::<MIB_TCPROW_OWNER_PID>(),
            )
        };
        bytes.extend_from_slice(data);
        let (rows, limited) = unsafe { decode::<MIB_TCPROW_OWNER_PID>(&bytes, 4) }.unwrap();
        assert!(!limited);
        assert_eq!(
            ipv4(rows[0].dwLocalAddr, rows[0].dwLocalPort).to_string(),
            "127.0.0.1:8080"
        );
        assert_eq!(
            ipv4(rows[0].dwRemoteAddr, rows[0].dwRemotePort).to_string(),
            "192.0.2.1:443"
        );
        bytes.pop();
        assert!(unsafe { decode::<MIB_TCPROW_OWNER_PID>(&bytes, 4) }.is_err());
        assert!(unsafe { decode::<MIB_TCPROW_OWNER_PID>(&[], 4) }.is_err());
        assert_eq!(
            ipv6(
                Ipv6Addr::LOCALHOST.octets(),
                7u32.to_be(),
                80u16.to_be() as u32
            )
            .to_string(),
            "[::1%7]:80"
        );
    }
    #[test]
    fn pid_created_after_scan_cannot_claim_an_older_endpoint() {
        assert!(!valid_lifetime(101, 100));
        assert!(!valid_lifetime(0, 100));
        assert!(valid_lifetime(99, 100));
    }
}
