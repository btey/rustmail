//! A small DNS client that asks for SRV records (RFC 2782), for finding mail
//! servers from a domain (RFC 6186).
//!
//! The project has no DNS library, and only this one record type is needed, so
//! the query and the answer are written here. The question goes to the
//! resolvers the system is set up with (`/etc/resolv.conf` on Unix); nothing is
//! sent anywhere else. The answer is untrusted input: it is bounded, name
//! compression is followed a limited number of times, and the id, the question
//! and the sender's address must match. There is no DNSSEC, so the caller
//! treats what it learns as a suggestion the person can see.

use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TYPE_SRV: u16 = 33;
const TYPE_TXT: u16 = 16;
const TYPE_MX: u16 = 15;
const CLASS_IN: u16 = 1;
/// Most answers a reply may carry that we look at.
const MAX_RECORDS: usize = 32;
/// Name pointers followed in one name before the name is refused.
const MAX_POINTER_JUMPS: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srv {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

/// The DNS question for the SRV records of `name`.
pub fn build_query(id: u16, name: &str) -> Option<Vec<u8>> {
    build_query_for(id, name, TYPE_SRV)
}

fn build_query_for(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(32 + name.len());
    out.extend_from_slice(&id.to_be_bytes());
    // Standard query, recursion desired.
    out.extend_from_slice(&[0x01, 0x00]);
    out.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    Some(out)
}

/// Reads a possibly compressed name starting at `pos`. Returns the name and the
/// position after it in the original run of bytes.
fn read_name(packet: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut after = None;
    let mut jumps = 0;
    loop {
        let length = *packet.get(pos)?;
        if length & 0xC0 == 0xC0 {
            let low = *packet.get(pos + 1)?;
            after.get_or_insert(pos + 2);
            jumps += 1;
            if jumps > MAX_POINTER_JUMPS {
                return None;
            }
            pos = (usize::from(length & 0x3F) << 8) | usize::from(low);
        } else if length & 0xC0 != 0 {
            return None;
        } else if length == 0 {
            return Some((name, after.unwrap_or(pos + 1)));
        } else {
            let label = packet.get(pos + 1..pos + 1 + usize::from(length))?;
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(std::str::from_utf8(label).ok()?);
            if name.len() > 253 {
                return None;
            }
            pos += 1 + usize::from(length);
        }
    }
}

/// The SRV records in a reply to the question built with `id` and `asked`.
/// `None` when the packet is not the answer to that question.
pub fn parse_answer(packet: &[u8], id: u16, asked: &str) -> Option<Vec<Srv>> {
    let records = parse_records(packet, id, asked, TYPE_SRV)?;
    Some(
        records
            .into_iter()
            .filter(|data| data.1.len() >= 7)
            .filter_map(|(packet_pos, data)| {
                let (target, _) = read_name(packet, packet_pos + 6)?;
                Some(Srv {
                    priority: u16::from_be_bytes([data[0], data[1]]),
                    weight: u16::from_be_bytes([data[2], data[3]]),
                    port: u16::from_be_bytes([data[4], data[5]]),
                    target: target.to_ascii_lowercase(),
                })
            })
            .collect(),
    )
}

/// The text strings of the TXT records in a reply (each record's strings are
/// joined, as RFC 6763 reads a record's `key=value` pairs from its strings).
pub fn parse_txt_answer(packet: &[u8], id: u16, asked: &str) -> Option<Vec<Vec<String>>> {
    let records = parse_records(packet, id, asked, TYPE_TXT)?;
    Some(
        records
            .into_iter()
            .map(|(_, data)| {
                let mut strings = Vec::new();
                let mut at = 0;
                while at < data.len() {
                    let length = usize::from(data[at]);
                    let Some(part) = data.get(at + 1..at + 1 + length) else {
                        break;
                    };
                    strings.push(String::from_utf8_lossy(part).into_owned());
                    at += 1 + length;
                }
                strings
            })
            .collect(),
    )
}

/// The mail exchanger names in a reply, lowest preference first.
pub fn parse_mx_answer(packet: &[u8], id: u16, asked: &str) -> Option<Vec<String>> {
    let records = parse_records(packet, id, asked, TYPE_MX)?;
    let mut found: Vec<(u16, String)> = records
        .into_iter()
        .filter(|(_, data)| data.len() >= 3)
        .filter_map(|(at, data)| {
            let (host, _) = read_name(packet, at + 2)?;
            Some((
                u16::from_be_bytes([data[0], data[1]]),
                host.to_ascii_lowercase(),
            ))
        })
        .collect();
    found.sort_by_key(|(preference, _)| *preference);
    Some(found.into_iter().map(|(_, host)| host).collect())
}

/// Checks a reply against its question and returns each answer of `want`
/// as the position of its data in the packet and the data.
fn parse_records<'a>(
    packet: &'a [u8],
    id: u16,
    asked: &str,
    want: u16,
) -> Option<Vec<(usize, &'a [u8])>> {
    if packet.len() < 12 || u16::from_be_bytes([packet[0], packet[1]]) != id {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // Must be a response. "No such name" is an empty answer; other errors
    // are not answers.
    if flags & 0x8000 == 0 {
        return None;
    }
    match flags & 0x000F {
        0 => {}
        3 => return Some(Vec::new()),
        _ => return None,
    }
    let questions = u16::from_be_bytes([packet[4], packet[5]]);
    let answers = usize::from(u16::from_be_bytes([packet[6], packet[7]]));
    if questions != 1 {
        return None;
    }
    let (qname, mut pos) = read_name(packet, 12)?;
    if !qname.eq_ignore_ascii_case(asked.trim_end_matches('.')) {
        return None;
    }
    let qtype = u16::from_be_bytes([*packet.get(pos)?, *packet.get(pos + 1)?]);
    if qtype != want {
        return None;
    }
    pos += 4;
    let mut found: Vec<(usize, &[u8])> = Vec::new();
    for _ in 0..answers.min(MAX_RECORDS) {
        let (_, next) = read_name(packet, pos)?;
        pos = next;
        let header = packet.get(pos..pos + 10)?;
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let length = usize::from(u16::from_be_bytes([header[8], header[9]]));
        pos += 10;
        let data = packet.get(pos..pos + length)?;
        if kind == want {
            found.push((pos, data));
        }
        pos += length;
    }
    Some(found)
}

/// Lowest priority first, then the heavier weight first (a stable order; the
/// random weighting of RFC 2782 is not needed to pick one server).
pub fn ordered(mut records: Vec<Srv>) -> Vec<Srv> {
    records.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.weight.cmp(&a.weight)));
    records
}

/// Name servers from the text of a `resolv.conf`.
pub fn resolvers_from(text: &str) -> Vec<SocketAddr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "nameserver").then_some(())?;
            let address = words.next()?;
            let address = address.split('%').next()?;
            address
                .parse::<std::net::IpAddr>()
                .ok()
                .map(|ip| SocketAddr::new(ip, 53))
        })
        .take(3)
        .collect()
}

fn system_resolvers() -> Vec<SocketAddr> {
    std::fs::read_to_string("/etc/resolv.conf")
        .map(|text| resolvers_from(&text))
        .unwrap_or_default()
}

async fn ask_udp(resolver: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let bind: SocketAddr = if resolver.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let socket = tokio::net::UdpSocket::bind(bind).await.ok()?;
    socket.connect(resolver).await.ok()?;
    socket.send(query).await.ok()?;
    let mut buffer = vec![0u8; 4096];
    let size = tokio::time::timeout(TIMEOUT, socket.recv(&mut buffer))
        .await
        .ok()?
        .ok()?;
    buffer.truncate(size);
    Some(buffer)
}

async fn ask_tcp(resolver: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let work = async {
        let mut stream = tokio::net::TcpStream::connect(resolver).await.ok()?;
        stream
            .write_all(&(query.len() as u16).to_be_bytes())
            .await
            .ok()?;
        stream.write_all(query).await.ok()?;
        let mut length = [0u8; 2];
        stream.read_exact(&mut length).await.ok()?;
        let length = usize::from(u16::from_be_bytes(length));
        let mut buffer = vec![0u8; length];
        stream.read_exact(&mut buffer).await.ok()?;
        Some(buffer)
    };
    tokio::time::timeout(TIMEOUT, work).await.ok()?
}

/// Sends the question to the resolvers in turn and hands the first usable
/// reply packet to `read`.
async fn lookup<T>(
    name: &str,
    qtype: u16,
    resolvers: &[SocketAddr],
    read: impl Fn(&[u8], u16, &str) -> Option<T>,
) -> Option<T> {
    let system;
    let resolvers = if resolvers.is_empty() {
        system = system_resolvers();
        &system[..]
    } else {
        resolvers
    };
    let id: u16 = rand::random();
    let query = build_query_for(id, name, qtype)?;
    for resolver in resolvers {
        let mut reply = ask_udp(*resolver, &query).await;
        // A reply cut short asks for the same question over TCP.
        if reply
            .as_ref()
            .is_some_and(|packet| packet.len() > 3 && packet[2] & 0x02 != 0)
        {
            reply = ask_tcp(*resolver, &query).await;
        }
        if let Some(found) = reply.and_then(|packet| read(&packet, id, name)) {
            return Some(found);
        }
    }
    None
}

/// The SRV records of `name`, best first, asked of `resolvers` in turn (the
/// system's when empty). Any failure is "none found".
pub async fn lookup_srv(name: &str, resolvers: &[SocketAddr]) -> Vec<Srv> {
    lookup(name, TYPE_SRV, resolvers, parse_answer)
        .await
        .map(ordered)
        .unwrap_or_default()
}

/// The mail exchangers of `domain`, best first; none on any failure.
pub async fn lookup_mx(domain: &str, resolvers: &[SocketAddr]) -> Vec<String> {
    lookup(domain, TYPE_MX, resolvers, parse_mx_answer)
        .await
        .unwrap_or_default()
}

/// The `path=` of the TXT record of `name` (RFC 6764), when it has one.
pub async fn lookup_txt_path(name: &str, resolvers: &[SocketAddr]) -> Option<String> {
    let records = lookup(name, TYPE_TXT, resolvers, parse_txt_answer).await?;
    records
        .iter()
        .flatten()
        .find_map(|text| text.strip_prefix("path=").map(str::to_owned))
}

/// For tests in other modules: an MX reply to `query` with these hosts.
#[cfg(test)]
pub(crate) fn mx_answer_for_tests(query: &[u8], records: &[(u16, &str)]) -> Vec<u8> {
    let mut out = query.to_vec();
    out[2] = 0x81;
    out[3] = 0x80;
    out[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
    for (preference, host) in records {
        out.extend_from_slice(&[0xC0, 12]);
        out.extend_from_slice(&TYPE_MX.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&300u32.to_be_bytes());
        let mut data = preference.to_be_bytes().to_vec();
        for label in host.split('.') {
            data.push(label.len() as u8);
            data.extend_from_slice(label.as_bytes());
        }
        data.push(0);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(&data);
    }
    out
}

/// For tests in other modules: the name a query asks for.
#[cfg(test)]
pub(crate) fn read_name_for_tests(packet: &[u8], pos: usize) -> (String, usize) {
    read_name(packet, pos).unwrap()
}

/// For tests in other modules: a reply to `query` with the given port and target.
#[cfg(test)]
pub(crate) fn answer_for_tests(query: &[u8], records: &[(u16, &str)]) -> Vec<u8> {
    let mut out = query.to_vec();
    out[2] = 0x81;
    out[3] = 0x80;
    out[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
    for (port, target) in records {
        out.extend_from_slice(&[0xC0, 12]);
        out.extend_from_slice(&TYPE_SRV.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&300u32.to_be_bytes());
        let mut data = vec![0, 1, 0, 1];
        data.extend_from_slice(&port.to_be_bytes());
        for label in target.split('.') {
            data.push(label.len() as u8);
            data.extend_from_slice(label.as_bytes());
        }
        data.push(0);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(&data);
    }
    out
}

/// For tests in other modules: a TXT reply to `query` holding these strings.
#[cfg(test)]
pub(crate) fn txt_answer_for_tests(query: &[u8], strings: &[&str]) -> Vec<u8> {
    let mut out = query.to_vec();
    out[2] = 0x81;
    out[3] = 0x80;
    out[6..8].copy_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0xC0, 12]);
    out.extend_from_slice(&TYPE_TXT.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    out.extend_from_slice(&300u32.to_be_bytes());
    let mut data = Vec::new();
    for text in strings {
        data.push(text.len() as u8);
        data.extend_from_slice(text.as_bytes());
    }
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(&data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply as a server writes it, with the target name compressed.
    fn reply(id: u16, asked: &str, records: &[(u16, u16, u16, &str)]) -> Vec<u8> {
        let mut out = build_query(id, asked).unwrap();
        out[2] = 0x81;
        out[3] = 0x80;
        out[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
        for (priority, weight, port, target) in records {
            // The owner is a pointer to the question name at offset 12.
            out.extend_from_slice(&[0xC0, 12]);
            out.extend_from_slice(&TYPE_SRV.to_be_bytes());
            out.extend_from_slice(&CLASS_IN.to_be_bytes());
            out.extend_from_slice(&300u32.to_be_bytes());
            let mut data = Vec::new();
            data.extend_from_slice(&priority.to_be_bytes());
            data.extend_from_slice(&weight.to_be_bytes());
            data.extend_from_slice(&port.to_be_bytes());
            for label in target.split('.') {
                data.push(label.len() as u8);
                data.extend_from_slice(label.as_bytes());
            }
            data.push(0);
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(&data);
        }
        out
    }

    #[test]
    fn an_answer_gives_its_records_best_first() {
        let name = "_imaps._tcp.example.org";
        let packet = reply(
            7,
            name,
            &[
                (20, 5, 993, "Backup.Example.org"),
                (10, 1, 993, "mail.example.org"),
            ],
        );
        let found = ordered(parse_answer(&packet, 7, name).unwrap());
        assert_eq!(found[0].target, "mail.example.org");
        assert_eq!(found[0].port, 993);
        assert_eq!(found[1].target, "backup.example.org");
    }

    #[test]
    fn a_wrong_id_question_or_a_name_loop_is_refused() {
        let name = "_imaps._tcp.example.org";
        let packet = reply(7, name, &[(1, 1, 993, "mail.example.org")]);
        assert!(parse_answer(&packet, 8, name).is_none());
        assert!(parse_answer(&packet, 7, "_imap._tcp.example.org").is_none());
        assert!(parse_answer(&packet[..20], 7, name).is_none());
        // A pointer that points at itself.
        let mut looped = reply(7, name, &[(1, 1, 993, "mail.example.org")]);
        let at = looped.iter().position(|b| *b == 0xC0).unwrap();
        looped[at + 1] = at as u8;
        assert!(parse_answer(&looped, 7, name).is_none());
        assert!(read_name(&[0xC0, 0], 0).is_none());
    }

    #[test]
    fn a_missing_name_is_an_empty_answer_and_other_errors_are_not_answers() {
        let name = "_imaps._tcp.example.org";
        let mut packet = reply(7, name, &[]);
        packet[3] = 0x83;
        assert_eq!(parse_answer(&packet, 7, name), Some(Vec::new()));
        packet[3] = 0x82;
        assert!(parse_answer(&packet, 7, name).is_none());
    }

    #[test]
    fn resolvers_are_read_from_a_resolv_conf() {
        let found = resolvers_from(
            "# x\nnameserver 192.0.2.1\nsearch a.b\nnameserver fe80::1%en0\nnameserver nonsense\n",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].to_string(), "192.0.2.1:53");
    }

    #[test]
    fn a_bad_name_makes_no_question() {
        assert!(build_query(1, "a..b").is_none());
        assert!(build_query(1, &format!("{}.org", "a".repeat(64))).is_none());
    }

    #[tokio::test]
    async fn a_lookup_asks_a_resolver_over_udp_and_reads_its_answer() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let name = "_submissions._tcp.example.org";
        tokio::spawn(async move {
            let mut buffer = [0u8; 512];
            let (size, from) = server.recv_from(&mut buffer).await.unwrap();
            let id = u16::from_be_bytes([buffer[0], buffer[1]]);
            assert!(size > 12);
            let packet = reply(
                id,
                "_submissions._tcp.example.org",
                &[(0, 0, 465, "smtp.example.org")],
            );
            server.send_to(&packet, from).await.unwrap();
        });
        let found = lookup_srv(name, &[address]).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].port, 465);
        assert_eq!(found[0].target, "smtp.example.org");
    }

    /// Needs a network and a resolver, so it runs only on request:
    /// `cargo test -p rustmail-core --lib -- --ignored real_resolver`.
    #[tokio::test]
    #[ignore]
    async fn real_resolver_answers_for_a_provider_that_publishes_srv() {
        let found = lookup_srv("_imaps._tcp.gmail.com", &[]).await;
        assert!(!found.is_empty(), "no SRV answer from the system resolver");
        eprintln!("{found:?}");
        // Compared with `dig +short TXT _caldavs._tcp.posteo.de` ("path=/").
        let path = lookup_txt_path("_caldavs._tcp.posteo.de", &[]).await;
        assert_eq!(path.as_deref(), Some("/"));
        // `dig +short SRV _jmap._tcp.fastmail.com` ("0 1 443 api.fastmail.com.").
        assert_eq!(
            crate::jmap::client::srv_base("fastmail.com", &[])
                .await
                .as_deref(),
            Some("https://api.fastmail.com")
        );
        // And `dig +short MX fastmail.com`.
        let mx = lookup_mx("fastmail.com", &[]).await;
        assert_eq!(
            mx.first().map(String::as_str),
            Some("in1-smtp.messagingengine.com")
        );
    }
}
