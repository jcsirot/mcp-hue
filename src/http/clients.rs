//! Which client addresses may connect, as a list of CIDR ranges.

use std::net::IpAddr;

/// One address range: an address and how many leading bits must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    network: IpAddr,
    prefix: u8,
}

impl Range {
    fn parse(entry: &str) -> Option<Self> {
        let (address, prefix) = match entry.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (entry, None),
        };
        let network: IpAddr = address.parse().ok()?;
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.parse().ok().filter(|prefix| *prefix <= max)?,
            None => max,
        };
        Some(Self { network, prefix })
    }

    fn contains(&self, address: IpAddr) -> bool {
        match (self.network, address) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedClients(Vec<Range>);

impl AllowedClients {
    /// Parses addresses and CIDR ranges; an invalid entry is returned as the error.
    pub fn parse(entries: &[String]) -> Result<Self, String> {
        entries
            .iter()
            .map(|entry| Range::parse(entry).ok_or_else(|| entry.clone()))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub fn allows(&self, address: IpAddr) -> bool {
        // An IPv4 client may show up as ::ffff:a.b.c.d (dual-stack socket), and a
        // range may be written either way: try both forms of the address.
        let address = address.to_canonical();
        let mapped = match address {
            IpAddr::V4(v4) => Some(IpAddr::V6(v4.to_ipv6_mapped())),
            IpAddr::V6(_) => None,
        };
        self.0.iter().any(|range| {
            range.contains(address) || mapped.is_some_and(|mapped| range.contains(mapped))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clients(entries: &[&str]) -> AllowedClients {
        AllowedClients::parse(&entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    #[test]
    fn matches_ipv4_ranges_and_single_addresses() {
        let clients = clients(&["100.64.0.0/21", "192.168.1.14"]);
        for allowed in ["100.64.0.1", "100.64.7.255", "192.168.1.14"] {
            assert!(clients.allows(ip(allowed)), "{allowed}");
        }
        for refused in ["100.64.8.0", "100.63.255.255", "192.168.1.15", "::1"] {
            assert!(!clients.allows(ip(refused)), "{refused}");
        }
    }

    #[test]
    fn matches_ipv6_and_mapped_ipv4() {
        let clients = clients(&["2001:db8::/32", "10.0.0.0/8"]);
        assert!(clients.allows(ip("2001:db8:1::5")));
        assert!(!clients.allows(ip("2001:db9::1")));
        assert!(clients.allows(ip("::ffff:10.1.2.3")));
    }

    #[test]
    fn matches_ranges_written_as_mapped_ipv4() {
        let clients = clients(&["::ffff:192.0.2.0/120", "::ffff:198.51.100.7"]);
        for allowed in ["192.0.2.42", "::ffff:192.0.2.42", "198.51.100.7"] {
            assert!(clients.allows(ip(allowed)), "{allowed}");
        }
        for refused in ["192.0.3.1", "198.51.100.8", "2001:db8::1"] {
            assert!(!clients.allows(ip(refused)), "{refused}");
        }
    }

    #[test]
    fn zero_prefix_matches_everything_of_that_family() {
        let clients = clients(&["0.0.0.0/0"]);
        assert!(clients.allows(ip("203.0.113.9")));
        assert!(!clients.allows(ip("2001:db8::1")));
    }

    #[test]
    fn rejects_malformed_entries() {
        for bad in ["lan", "192.168.1.0/33", "::/129", "10.0.0.0/x", "10.0.0/8"] {
            let err = AllowedClients::parse(&[bad.to_owned()]).unwrap_err();
            assert_eq!(err, bad);
        }
    }
}
