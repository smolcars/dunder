use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A single IP address or CIDR range from `limits.trustedProxies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedProxyNet {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl TrustedProxyNet {
    /// Parses an IP address or `IP/prefix` CIDR string.
    ///
    /// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are normalized to IPv4 so
    /// dual-stack listeners match IPv4 proxy rules consistently.
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some((ip_str, prefix_str)) = raw.split_once('/') {
            let ip: IpAddr = ip_str.parse().ok()?;
            let prefix: u8 = prefix_str.parse().ok()?;
            match ip {
                IpAddr::V4(v4) => {
                    if prefix > 32 {
                        return None;
                    }
                    let mask = v4_mask(prefix);
                    Some(Self::V4 {
                        network: u32::from(v4) & mask,
                        prefix,
                    })
                }
                IpAddr::V6(v6) => {
                    if prefix > 128 {
                        return None;
                    }
                    if let Some(v4) = v6.to_ipv4_mapped()
                        && prefix >= 96
                    {
                        let v4_prefix = prefix - 96;
                        let mask = v4_mask(v4_prefix);
                        return Some(Self::V4 {
                            network: u32::from(v4) & mask,
                            prefix: v4_prefix,
                        });
                    }
                    let mask = v6_mask(prefix);
                    Some(Self::V6 {
                        network: u128::from(v6) & mask,
                        prefix,
                    })
                }
            }
        } else {
            let ip: IpAddr = raw.parse().ok()?;
            match normalize_ip(ip) {
                IpAddr::V4(v4) => Some(Self::V4 {
                    network: u32::from(v4),
                    prefix: 32,
                }),
                IpAddr::V6(v6) => Some(Self::V6 {
                    network: u128::from(v6),
                    prefix: 128,
                }),
            }
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, normalize_ip(ip)) {
            (Self::V4 { network, prefix }, IpAddr::V4(v4)) => {
                (u32::from(v4) & v4_mask(prefix)) == network
            }
            (Self::V6 { network, prefix }, IpAddr::V6(v6)) => {
                (u128::from(v6) & v6_mask(prefix)) == network
            }
            _ => false,
        }
    }
}

/// Configured set of trusted reverse proxies.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies {
    nets: Vec<TrustedProxyNet>,
}

impl TrustedProxies {
    pub fn from_config(entries: &[String]) -> Result<Self, String> {
        let mut nets = Vec::with_capacity(entries.len());
        for entry in entries {
            let net = TrustedProxyNet::parse(entry)
                .ok_or_else(|| format!("invalid trusted proxy entry {entry:?}"))?;
            nets.push(net);
        }
        Ok(Self { nets })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let normalized = normalize_ip(ip);
        self.nets.iter().any(|net| net.contains(normalized))
    }
}

/// Rate-limit bucket key for a client IP address.
///
/// IPv4 addresses (including IPv4-mapped IPv6 addresses `::ffff:a.b.c.d`) are
/// keyed by exact IPv4 address. All other IPv6 addresses are keyed by their
/// `/64` prefix so a single IPv6 client cannot bypass limits by rotating host IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKey {
    V4(Ipv4Addr),
    V6Prefix64(u64),
}

impl ClientKey {
    pub fn from_ip(ip: IpAddr) -> Self {
        match normalize_ip(ip) {
            IpAddr::V4(v4) => Self::V4(v4),
            IpAddr::V6(v6) => Self::V6Prefix64(ipv6_prefix64(v6)),
        }
    }
}

/// Resolves the client IP for rate limiting.
///
/// - If `peer_ip` is not in `trusted_proxies`, `X-Forwarded-For` is ignored and
///   `peer_ip` is returned directly.
/// - If `peer_ip` is in `trusted_proxies`, inspects `X-Forwarded-For` header
///   values from right to left and returns the right-most entry that is not
///   itself a trusted proxy.
/// - If any encountered header value or entry is malformed (or every entry is a
///   trusted proxy), falls back to `peer_ip`.
pub fn resolve_client_ip<'a, I>(
    peer_ip: IpAddr,
    xff_headers: I,
    trusted_proxies: &TrustedProxies,
) -> IpAddr
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: DoubleEndedIterator,
{
    let peer_ip = normalize_ip(peer_ip);
    if !trusted_proxies.contains(peer_ip) {
        return peer_ip;
    }

    let mut saw_any_header = false;
    for raw_header in xff_headers.into_iter().rev() {
        saw_any_header = true;
        let Ok(header_str) = std::str::from_utf8(raw_header) else {
            return peer_ip;
        };
        for part in header_str.rsplit(',') {
            let trimmed = part.trim_ascii();
            let Ok(parsed) = trimmed.parse::<IpAddr>() else {
                return peer_ip;
            };
            let normalized = normalize_ip(parsed);
            if !trusted_proxies.contains(normalized) {
                return normalized;
            }
        }
    }

    if !saw_any_header {
        return peer_ip;
    }

    peer_ip
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

fn ipv6_prefix64(v6: Ipv6Addr) -> u64 {
    let segs = v6.segments();
    (u64::from(segs[0]) << 48)
        | (u64::from(segs[1]) << 32)
        | (u64::from(segs[2]) << 16)
        | u64::from(segs[3])
}

const fn v4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        !0u32 << (32 - prefix)
    }
}

const fn v6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        !0u128 << (128 - prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn untrusted_peer_ignores_forged_xff() {
        let proxies = TrustedProxies::from_config(&["127.0.0.1".to_string()]).unwrap();
        let resolved = resolve_client_ip(
            ip("198.51.100.20"),
            [b"203.0.113.99".as_slice()],
            &proxies,
        );
        assert_eq!(resolved, ip("198.51.100.20"));
    }

    #[test]
    fn trusted_peer_picks_rightmost_untrusted_xff_and_falls_back_on_malformed() {
        let proxies =
            TrustedProxies::from_config(&["127.0.0.1".to_string(), "10.0.0.0/8".to_string()])
                .unwrap();

        // Client forged "1.2.3.4"; real client is 203.0.113.5; proxy chain adds 10.1.2.3.
        let resolved = resolve_client_ip(
            ip("127.0.0.1"),
            [b"1.2.3.4, 203.0.113.5, 10.1.2.3".as_slice()],
            &proxies,
        );
        assert_eq!(resolved, ip("203.0.113.5"));

        // Multiple X-Forwarded-For headers are evaluated right to left.
        let resolved_multi = resolve_client_ip(
            ip("127.0.0.1"),
            [
                b"1.2.3.4, 203.0.113.5".as_slice(),
                b"10.1.2.3".as_slice(),
            ],
            &proxies,
        );
        assert_eq!(resolved_multi, ip("203.0.113.5"));

        // Malformed entry from a trusted proxy falls back to the proxy's own address.
        let malformed = resolve_client_ip(
            ip("127.0.0.1"),
            [b"203.0.113.5, not-an-ip".as_slice()],
            &proxies,
        );
        assert_eq!(malformed, ip("127.0.0.1"));

        // Non-UTF-8 header falls back to the proxy's own address.
        let non_utf8 = resolve_client_ip(
            ip("127.0.0.1"),
            [&[0xff, 0xfe][..]],
            &proxies,
        );
        assert_eq!(non_utf8, ip("127.0.0.1"));

        // All entries are trusted proxies -> falls back to peer.
        let all_trusted = resolve_client_ip(
            ip("127.0.0.1"),
            [b"10.0.0.1, 10.0.0.2".as_slice()],
            &proxies,
        );
        assert_eq!(all_trusted, ip("127.0.0.1"));

        // IPv4-mapped IPv6 peer matches IPv4 trusted proxy.
        let dual_stack = resolve_client_ip(
            ip("::ffff:127.0.0.1"),
            [b"203.0.113.7".as_slice()],
            &proxies,
        );
        assert_eq!(dual_stack, ip("203.0.113.7"));
    }

    #[test]
    fn ipv6_grouped_by_slash_64_and_ipv4_mapped_counts_as_ipv4() {
        let a = ClientKey::from_ip(ip("2001:db8:abcd:0012::1"));
        let b = ClientKey::from_ip(ip("2001:db8:abcd:0012:ffff:ffff:ffff:ffff"));
        let c = ClientKey::from_ip(ip("2001:db8:abcd:0013::1"));
        assert_eq!(a, b);
        assert_ne!(a, c);

        let v4 = ClientKey::from_ip(ip("203.0.113.42"));
        let v4_mapped = ClientKey::from_ip(ip("::ffff:203.0.113.42"));
        assert_eq!(v4, v4_mapped);
    }
}
