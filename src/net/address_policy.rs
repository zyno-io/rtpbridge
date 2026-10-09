use std::net::IpAddr;
use std::sync::LazyLock;

use ipnet::IpNet;

/// Public unicast destinations, excluding private and special-use ranges.
pub(crate) fn is_public_address(ip: IpAddr) -> bool {
    static V4_DENY: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
        [
            "0.0.0.0/8",
            "10.0.0.0/8",
            "100.64.0.0/10",
            "127.0.0.0/8",
            "169.254.0.0/16",
            "172.16.0.0/12",
            "192.0.0.0/24",
            "192.0.2.0/24",
            "192.88.99.0/24",
            "192.168.0.0/16",
            "198.18.0.0/15",
            "198.51.100.0/24",
            "203.0.113.0/24",
            "224.0.0.0/4",
            "240.0.0.0/4",
        ]
        .iter()
        .map(|cidr| cidr.parse().expect("constant network"))
        .collect()
    });
    static V6_PUBLIC: LazyLock<IpNet> =
        LazyLock::new(|| "2000::/3".parse().expect("constant network"));
    static V6_DENY: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
        ["2001::/23", "2001:db8::/32", "2002::/16", "3fff::/20"]
            .iter()
            .map(|cidr| cidr.parse().expect("constant network"))
            .collect()
    });
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(_) => !V4_DENY.iter().any(|network| network.contains(&ip)),
        IpAddr::V6(_) => {
            V6_PUBLIC.contains(&ip) && !V6_DENY.iter().any(|network| network.contains(&ip))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_unicast_and_mapped_public_ipv4_are_allowed() {
        for address in [
            "8.8.8.8",
            "1.1.1.1",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_address(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn private_and_special_use_destinations_are_not_public() {
        for address in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "2002::1",
            "3fff::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public_address(address.parse().unwrap()), "{address}");
        }
    }
}
