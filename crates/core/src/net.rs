use std::net::{IpAddr, Ipv4Addr};

/// Literal-only checks; hostname resolution and connect-time policy belong to the Worker.
pub fn forbidden_literal(host: &str) -> bool {
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    if [
        "localhost",
        "local",
        "home.arpa",
        "internal",
        "metadata.google",
        "metadata",
        "instance-data",
    ]
    .iter()
    .any(|suffix| name == *suffix || name.ends_with(&format!(".{suffix}")))
    {
        return true;
    }
    let bare = name
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&name);
    let literal = if bare.contains(':') {
        bare.split('%').next().unwrap_or(bare)
    } else {
        bare
    };
    match literal.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => forbidden_ipv4(ip),
        Ok(IpAddr::V6(ip)) => {
            if ip.is_unspecified() || ip.is_loopback() {
                return true;
            }
            if let Some(ip) = ip.to_ipv4_mapped() {
                return forbidden_ipv4(ip);
            }
            let bytes = ip.octets();
            // Match the tunnel Worker's compatible, translated and NAT64 IPv4 forms.
            if bytes[..12] == [0; 12]
                || bytes[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0]
                || bytes[..12] == [0, 100, 255, 155, 0, 0, 0, 0, 0, 0, 0, 0]
            {
                return forbidden_ipv4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
            }
            bytes[0] & 0xfe == 0xfc
                || (bytes[0] == 0xfe && bytes[1] & 0xc0 == 0x80)
                || bytes[0] == 0xff
        }
        Err(_) => {
            // A resolver may interpret inet_aton aliases as addresses, not DNS names.
            let mut labels = name.split('.');
            labels.clone().count() <= 4
                && labels.all(|label| {
                    !label.is_empty()
                        && (label.bytes().all(|byte| byte.is_ascii_digit())
                            || label.strip_prefix("0x").is_some_and(|hex| {
                                !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                            }))
                })
        }
    }
}

fn forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    matches!(a, 0 | 10 | 127)
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b))
        || a >= 224
        || ip.octets() == [168, 63, 129, 16]
        || ip.octets() == [192, 0, 0, 192]
}

#[cfg(test)]
mod tests {
    use super::forbidden_literal;

    #[test]
    fn private_and_local_literals_are_forbidden() {
        for host in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "127.255.255.255",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "100.64.0.0",
            "100.127.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd00::1",
            "fe80::1",
            "febf::1",
            "ff02::1",
            "[::1]",
            "FE80::1%eth0",
            "localhost",
            "api.localhost",
            "LOCALHOST.",
            "Api.LocalHost.",
            "local",
            "printer.local",
            "HOME.ARPA.",
            "router.home.arpa",
            "metadata.google.internal",
            "Metadata.Google.Internal.",
            "relay.internal",
            "metadata.google",
            "metadata",
            "instance-data",
            "168.63.129.16",
            "192.0.0.192",
        ] {
            assert!(forbidden_literal(host), "{host}");
        }
    }

    #[test]
    fn embedded_private_ipv4_forms_are_forbidden() {
        for host in [
            "::ffff:127.0.0.1",
            "[::ffff:10.1.2.3]",
            "::ffff:a9fe:a9fe",
            "::ffff:100.64.0.1",
            "::ffff:0:192.168.1.1",
            "64:ff9b::127.0.0.1",
            "::10.1.2.3",
            "::ffff:0.0.0.0",
            "::ffff:168.63.129.16",
            "64:ff9b::192.0.0.192",
        ] {
            assert!(forbidden_literal(host), "{host}");
        }
    }

    #[test]
    fn numeric_aliases_are_forbidden() {
        for host in [
            "127.1",
            "0177.0.0.1",
            "0x7f.0.0.1",
            "2130706433",
            "0X7F000001.",
            "127.0.0.1.",
            "10.0.1",
            "4294967295",
            "999.999.999.999",
        ] {
            assert!(forbidden_literal(host), "{host}");
        }
    }

    #[test]
    fn public_names_and_documentation_ranges_are_not_forbidden() {
        for host in [
            "example.com",
            "EXAMPLE.COM.",
            "unresolved.invalid",
            "localhost.example",
            "internal.example",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.10",
            "2001:db8::1",
            "[2001:db8::1]",
            "::ffff:203.0.113.10",
            "::ffff:0:8.8.8.8",
            "64:ff9b::8.8.8.8",
            "::8.8.8.8",
        ] {
            assert!(!forbidden_literal(host), "{host}");
        }
    }
}
