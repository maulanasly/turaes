//! Who listens on a port.
//!
//! Any program on a server can take a free port, also one that turaes is about
//! to give to an app. A health check cannot tell the two apart.

/// User id of the socket that gets connections to `127.0.0.1:port`. `None` if
/// there is none, or without `/proc/net`.
pub async fn listener_uid(port: u16) -> Option<u32> {
    let v4 = tokio::fs::read_to_string("/proc/net/tcp").await;
    let v6 = tokio::fs::read_to_string("/proc/net/tcp6").await;
    find(&v4.unwrap_or_default(), &v6.unwrap_or_default(), port)
}

fn find(v4: &str, v6: &str, port: u16) -> Option<u32> {
    // The kernel prints addresses as native-endian words.
    let word = |bytes: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(bytes));
    let loopback = word([127, 0, 0, 1]);
    let any = word([0; 4]);
    let mapped = |v4: &str| format!("{any}{any}{}{v4}", word([0, 0, 0xff, 0xff]));
    // The kernel prefers the more specific address, and IPv4 over IPv6.
    [
        (v4, loopback.clone()),
        (v6, mapped(&loopback)),
        (v4, any.clone()),
        (v6, mapped(&any)),
        (v6, any.repeat(4)),
    ]
    .iter()
    .find_map(|(table, address)| {
        let local = format!("{address}:{port:04X}");
        table.lines().skip(1).find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // 0A is LISTEN.
            (fields.get(1) == Some(&local.as_str()) && fields.get(3) == Some(&"0A"))
                .then(|| fields.get(7)?.parse().ok())
                .flatten()
        })
    })
}

#[cfg(all(test, target_endian = "little"))]
mod tests {
    use super::*;

    const HEAD: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";

    fn row(local: &str, state: &str, uid: u32) -> String {
        format!("   0: {local} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000  {uid}        0 1234 1 0 100 0 0 10 0\n")
    }

    #[test]
    fn finds_the_listener_that_answers_on_loopback() {
        // 9200 is 23F0.
        let v4 = format!(
            "{HEAD}{}{}{}",
            row("0100007F:23F0", "01", 7),
            row("0500000A:23F0", "0A", 8),
            row("0100007F:23F1", "0A", 9),
        );
        assert_eq!(find(&v4, "", 9200), None);
        assert_eq!(find(&v4, "", 9201), Some(9));

        let any6 = format!("{HEAD}{}", row(&format!("{:032}:23F0", 0), "0A", 11));
        assert_eq!(find(&v4, &any6, 9200), Some(11));
        let any4 = format!("{HEAD}{}", row("00000000:23F0", "0A", 12));
        assert_eq!(find(&any4, &any6, 9200), Some(12));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn finds_a_real_listener() {
        use std::os::unix::fs::MetadataExt;
        let me = std::fs::metadata("/proc/self").unwrap().uid();
        for address in ["127.0.0.1:0", "0.0.0.0:0"] {
            let socket = std::net::TcpListener::bind(address).unwrap();
            let port = socket.local_addr().unwrap().port();
            assert_eq!(listener_uid(port).await, Some(me), "{address}");
        }
    }
}
