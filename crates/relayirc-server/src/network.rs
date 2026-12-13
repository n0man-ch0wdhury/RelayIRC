//! Address ranges, as used in server bans.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{Context, Result, ensure};

/// Wider ranges are more likely a mistake than intended.
const MIN_PREFIX_V4: u8 = 8;
const MIN_PREFIX_V6: u8 = 16;

/// An address, or a range of them in CIDR form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Network {
    /// With all bits after the prefix cleared.
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn new(address: IpAddr, prefix: u8) -> Self {
        Self {
            address: mask(address, prefix),
            prefix,
        }
    }

    /// The address itself for IPv4, and its /64 for IPv6, where single
    /// addresses are free to change.
    pub fn of(address: IpAddr) -> Self {
        let address = address.to_canonical();
        Self::new(address, if address.is_ipv4() { 32 } else { 64 })
    }

    /// Parses `192.0.2.1`, `192.0.2.0/24` or `2001:db8::/32`. A leading `*@`,
    /// which other servers expect, is ignored.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.strip_prefix("*@").unwrap_or(text);
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().context("not an address")?;
        let (min, max) = match address {
            IpAddr::V4(_) => (MIN_PREFIX_V4, 32),
            IpAddr::V6(_) => (MIN_PREFIX_V6, 128),
        };
        let prefix = match prefix {
            Some(prefix) => prefix.parse().context("not a range")?,
            None => max,
        };
        ensure!(prefix <= max, "not a range");
        ensure!(prefix >= min, "the range must be /{min} or smaller");
        Ok(Self::new(address, prefix))
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        let address = address.to_canonical();
        address.is_ipv4() == self.address.is_ipv4() && mask(address, self.prefix) == self.address
    }
}

fn mask(address: IpAddr, prefix: u8) -> IpAddr {
    // Shifting by the full width, for /0, counts as an overflow.
    match address {
        IpAddr::V4(ip) => {
            let bits = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            Ipv4Addr::from_bits(ip.to_bits() & bits).into()
        }
        IpAddr::V6(ip) => {
            let bits = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            Ipv6Addr::from_bits(ip.to_bits() & bits).into()
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = self.address.to_string();
        // Starting with `:`, it would read as a trailing parameter.
        if address.starts_with(':') {
            f.write_str("0")?;
        }
        f.write_str(&address)?;
        if self.prefix < if self.address.is_ipv4() { 32 } else { 128 } {
            write!(f, "/{}", self.prefix)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_and_display() {
        for (text, expected) in [
            ("192.0.2.7", "192.0.2.7"),
            ("*@192.0.2.7/24", "192.0.2.0/24"),
            ("2001:db8::1", "2001:db8::1"),
            ("2001:db8:1:2:3::/64", "2001:db8:1:2::/64"),
            ("::1", "0::1"),
            ("0::1", "0::1"),
        ] {
            assert_eq!(Network::parse(text).unwrap().to_string(), expected);
        }
        for bad in [
            "",
            "bob",
            "1.2.3",
            "1.2.3.4/33",
            "1.2.3.4/",
            "0.0.0.0/0",
            "::/0",
            "*",
        ] {
            assert!(Network::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn membership() {
        let contains = |network: &str, address: &str| {
            let network = Network::parse(network).unwrap();
            network.contains(address.parse().unwrap())
        };
        assert!(contains("192.0.2.0/24", "192.0.2.255"));
        assert!(contains("192.0.2.0/24", "::ffff:192.0.2.1"));
        assert!(!contains("192.0.2.0/24", "192.0.3.0"));
        assert!(!contains("192.0.2.0/24", "2001:db8::1"));
        assert!(contains("2001:db8::/32", "2001:db8:ffff::1"));
        let own = Network::of("2001:db8:1:2:3:4:5:6".parse().unwrap());
        assert_eq!(own.to_string(), "2001:db8:1:2::/64");
    }
}
