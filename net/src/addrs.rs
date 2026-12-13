//! This PC's IPv4 addresses, for the host to read out to the other player.

/// One IPv4 address on an adapter that is up (loopback excluded).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalAddr {
    pub ip: String,
    /// Friendly name, e.g. "Ethernet 4", "Tailscale".
    pub adapter: String,
    /// Friendly name or description contains "Tailscale".
    pub tailscale_adapter: bool,
    /// In 100.64.0.0/10 (Tailscale's range, also carrier NAT).
    pub cgnat: bool,
    /// 169.254.x.x: no DHCP lease, unusable.
    pub link_local: bool,
    /// Non-empty when Windows would send replies for this subnet from ANOTHER local address
    /// (two adapters on one network). ENet ignores replies from an unexpected address, so the
    /// joiner must be given `reply_from` instead.
    pub reply_from: String,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify(ip: u32, adapter: String, tailscale_adapter: bool) -> LocalAddr {
    LocalAddr {
        ip: std::net::Ipv4Addr::from(ip).to_string(),
        adapter,
        tailscale_adapter,
        cgnat: (ip & 0xFFC0_0000) == 0x6440_0000, // 100.64.0.0/10
        link_local: (ip & 0xFFFF_0000) == 0xA9FE_0000, // 169.254.0.0/16
        reply_from: String::new(),
    }
}

#[cfg(not(windows))]
pub fn local_ipv4() -> Vec<LocalAddr> {
    Vec::new()
}

#[cfg(windows)]
pub fn local_ipv4() -> Vec<LocalAddr> {
    win::local_ipv4()
}

#[cfg(windows)]
mod win {
    use super::{LocalAddr, classify};
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, GetBestRoute2, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        MIB_IPFORWARD_ROW2,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKADDR_INET};
    use windows::core::PWSTR;

    fn utf8(w: PWSTR) -> String {
        if w.is_null() {
            return String::new();
        }
        // SAFETY: a non-null, NUL-terminated string owned by the adapter list.
        unsafe { w.to_string() }.unwrap_or_default()
    }

    /// Which local address Windows would use as the source when talking to another machine on
    /// the subnet of `addr` (host order), or 0 if that cannot be determined.
    fn best_source_for_subnet(addr: u32, prefix: u8) -> u32 {
        if prefix == 0 || prefix >= 31 {
            return 0; // /31, /32 (e.g. Tailscale): no neighbours
        }
        let mask = !0u32 << (32 - prefix);
        let mut probe = (addr & mask).wrapping_add(1);
        if probe == addr {
            probe = probe.wrapping_add(1);
        }
        let mut dst = SOCKADDR_INET::default();
        dst.Ipv4.sin_family = AF_INET;
        dst.Ipv4.sin_addr.S_un.S_addr = probe.to_be();
        let mut route = MIB_IPFORWARD_ROW2::default();
        let mut src = SOCKADDR_INET::default();
        // SAFETY: every pointer refers to a live local of the right type.
        let rc = unsafe { GetBestRoute2(None, 0, None, &dst, 0, &mut route, &mut src) };
        // SAFETY: si_family is valid for every variant of the union.
        if rc != NO_ERROR || unsafe { src.si_family } != AF_INET {
            return 0;
        }
        // SAFETY: si_family says this is the IPv4 variant.
        u32::from_be(unsafe { src.Ipv4.sin_addr.S_un.S_addr })
    }

    pub fn local_ipv4() -> Vec<LocalAddr> {
        let mut out = Vec::new();
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new(); // u64: the adapter structs need 8-byte alignment
        let mut rc = ERROR_BUFFER_OVERFLOW.0;
        for _ in 0..3 {
            if rc != ERROR_BUFFER_OVERFLOW.0 {
                break;
            }
            buf = vec![0; (size as usize).div_ceil(8)];
            // SAFETY: `buf` holds `size` writable bytes.
            rc = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_INET.0),
                    GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                    None,
                    Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                    &mut size,
                )
            };
        }
        if rc != NO_ERROR.0 {
            return out;
        }
        let mut a = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !a.is_null() {
            // SAFETY: a linked list built by GetAdaptersAddresses inside `buf`.
            let ad = unsafe { &*a };
            a = ad.Next;
            if ad.OperStatus != IfOperStatusUp || ad.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let name = utf8(ad.FriendlyName);
            // The description ("Tailscale Tunnel") survives the user renaming the connection.
            let ts = name.contains("Tailscale") || utf8(ad.Description).contains("Tailscale");
            let mut u = ad.FirstUnicastAddress;
            while !u.is_null() {
                // SAFETY: same list.
                let ua = unsafe { &*u };
                u = ua.Next;
                let sa = ua.Address.lpSockaddr;
                // SAFETY: lpSockaddr points at a sockaddr of the family it declares.
                if sa.is_null() || unsafe { (*sa).sa_family } != AF_INET {
                    continue;
                }
                // SAFETY: an AF_INET sockaddr is a SOCKADDR_IN.
                let h = u32::from_be(unsafe { (*sa.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr });
                let mut la = classify(h, name.clone(), ts);
                if !la.link_local {
                    let best = best_source_for_subnet(h, ua.OnLinkPrefixLength);
                    if best != 0 && best != h {
                        la.reply_from = std::net::Ipv4Addr::from(best).to_string();
                    }
                }
                out.push(la);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn ranges() {
        let ts = classify(
            u32::from_be_bytes([100, 101, 2, 3]),
            "Tailscale".into(),
            true,
        );
        assert!(ts.cgnat && !ts.link_local);
        assert_eq!(ts.ip, "100.101.2.3");
        assert!(!classify(u32::from_be_bytes([100, 128, 0, 1]), String::new(), false).cgnat);
        assert!(classify(u32::from_be_bytes([169, 254, 9, 9]), String::new(), false).link_local);
    }
}
