//! Explicit, cache-only PTR lookup: never sends DNS traffic. Returned names are
//! hints from the current OS cache, not proof of the site an app requested.
use anyhow::Result;
use std::net::IpAddr;

#[derive(Clone, Debug)]
pub struct NameHint {
    pub name: String,
    pub ttl_seconds: u32,
}

pub fn cached_name(address: IpAddr) -> Result<Option<NameHint>> {
    #[cfg(windows)]
    {
        windows_lookup(&reverse_name(address))
    }
    #[cfg(not(windows))]
    {
        let _ = address;
        anyhow::bail!("Cached name lookup is available on Windows only.")
    }
}
#[cfg(any(windows, test))]
fn reverse_name(address: IpAddr) -> String {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, c, d] = ip.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa")
        }
        IpAddr::V6(ip) => {
            let mut name = String::with_capacity(73);
            for byte in ip.octets().iter().rev() {
                use std::fmt::Write;
                let _ = write!(name, "{:x}.{:x}.", byte & 15, byte >> 4);
            }
            name.push_str("ip6.arpa");
            name
        }
    }
}
#[cfg(windows)]
fn windows_lookup(query: &str) -> Result<Option<NameHint>> {
    use windows_sys::Win32::NetworkManagement::Dns::*;
    let name: Vec<u16> = query.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut records = std::ptr::null_mut();
        let status = DnsQuery_W(
            name.as_ptr(),
            DNS_TYPE_PTR,
            DNS_QUERY_CACHE_ONLY | DNS_QUERY_NO_HOSTS_FILE,
            std::ptr::null_mut(),
            &mut records,
            std::ptr::null_mut(),
        );
        let mut current = records.cast::<DNS_RECORDW>();
        let mut result = None;
        for _ in 0..32 {
            if current.is_null() {
                break;
            }
            let record = &*current;
            if record.wType == DNS_TYPE_PTR {
                let host = record.Data.PTR.pNameHost;
                if !host.is_null() {
                    let length = (0..=253).find(|&i| *host.add(i) == 0);
                    if let Some(length) = length {
                        let name =
                            String::from_utf16_lossy(std::slice::from_raw_parts(host, length));
                        if !name.is_empty() && !name.chars().any(char::is_control) {
                            result = Some(NameHint {
                                name,
                                ttl_seconds: record.dwTtl.min(300),
                            });
                            break;
                        }
                    }
                }
            }
            current = record.pNext;
        }
        if !records.is_null() {
            DnsFree(records.cast(), DnsFreeRecordList);
        }
        // A cache miss is expected. Other errors retain the OS status.
        if status != 0 && status != 9501 && status != 9003 {
            anyhow::bail!("Cached PTR lookup failed (Windows {status}).");
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_queries_preserve_numeric_addresses() {
        assert_eq!(
            reverse_name("192.0.2.1".parse().unwrap()),
            "1.2.0.192.in-addr.arpa"
        );
        assert_eq!(
            reverse_name("::1".parse().unwrap()),
            format!("1.{}ip6.arpa", "0.".repeat(31))
        );
    }
}
