//! Finds out whether the internet answers: echo requests to the configured servers, and a look for
//! a login page when none comes back.
//!
//! Each request goes to a server picked at random. As long as nothing answers, another one goes to
//! another server every [`PATIENCE`] until the check's timeout, so neither a lost packet nor one
//! unreachable server counts as being offline. After the first request goes unanswered, the check
//! also asks the servers for a web page. Networks with a login page answer any such request
//! themselves, while the servers don't serve plain HTTP, or only send the reader to their own HTTPS
//! page.
//!
//! The requests use the kernel's unprivileged ICMP sockets, which `net.ipv4.ping_group_range` has to
//! allow, as systemd's defaults do.
use crate::model::preferences::NetworkCheck;
use async_io::{Async, Timer};
use futures_lite::{AsyncReadExt as _, AsyncWriteExt as _, future};
use rustix::net::{AddressFamily, Protocol, SocketFlags, SocketType, ipproto, socket_with};
use std::{
    io,
    net::{IpAddr, SocketAddr, TcpStream, UdpSocket},
    sync::Once,
    time::Duration,
};

/// How long the first server gets to answer before the check asks another one as well.
const PATIENCE: Duration = Duration::from_secs(1);
/// Bytes of a web server's answer that are read, enough for any redirect's headers.
const ANSWER_LIMIT: u64 = 4096;

/// What a check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Online,
    /// A login page answered in place of a server.
    Portal,
    Offline,
    /// The kernel doesn't let this user send echo requests.
    NotPermitted,
}

/// Runs one check, for as long as its timeout at most. Dropping it cancels the check.
pub(super) async fn run(check: NetworkCheck) -> Outcome {
    let patience = PATIENCE.min(check.timeout / 2);
    let portal = async {
        Timer::after(patience).await;
        find_portal(&check.servers, patience).await
    };
    let timeout = async {
        Timer::after(check.timeout).await;
        Outcome::Offline
    };
    future::or(ping(&check.servers, patience), future::or(portal, timeout)).await
}

/// One of `servers` at random, but not `last` if there is another.
fn pick(servers: &[IpAddr], last: Option<IpAddr>) -> Option<IpAddr> {
    let others: Vec<IpAddr> = servers
        .iter()
        .copied()
        .filter(|&server| Some(server) != last)
        .collect();
    fastrand::choice(others).or(last)
}

/// Sends echo requests until one is answered.
async fn ping(servers: &[IpAddr], patience: Duration) -> Outcome {
    let mut sockets = Vec::with_capacity(2);
    for v4 in [true, false] {
        if !servers.iter().any(|server| server.is_ipv4() == v4) {
            continue;
        }
        match echo_socket(v4) {
            Ok(socket) => sockets.push((v4, socket)),
            Err(error) => {
                static WARNED: Once = Once::new();
                WARNED.call_once(|| {
                    eprintln!("floaters-shell: can't check for internet access: {error}");
                });
            }
        }
    }
    if sockets.is_empty() {
        return Outcome::NotPermitted;
    }
    let mut server = None;
    for sequence in 0_u16.. {
        server = pick(servers, server);
        if let Some(server) = server
            && let Some((_, socket)) = sockets.iter().find(|&&(v4, _)| v4 == server.is_ipv4())
        {
            // Without a route the request fails right away, but a later one may get through.
            let _ = socket
                .send_to(&echo_request(server.is_ipv4(), sequence), (server, 0))
                .await;
        }
        let answered = async {
            match sockets.as_slice() {
                [(_, only)] => answer(only, servers).await,
                [(_, first), (_, second), ..] => {
                    future::or(answer(first, servers), answer(second, servers)).await;
                }
                [] => future::pending().await,
            }
            true
        };
        let waited = async {
            Timer::after(patience).await;
            false
        };
        if future::or(answered, waited).await {
            return Outcome::Online;
        }
    }
    Outcome::Offline
}

/// An ICMP socket for echo requests over IPv4 or IPv6.
fn echo_socket(v4: bool) -> io::Result<Async<UdpSocket>> {
    let (family, protocol): (_, Protocol) = if v4 {
        (AddressFamily::INET, ipproto::ICMP)
    } else {
        (AddressFamily::INET6, ipproto::ICMPV6)
    };
    let socket = socket_with(
        family,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        Some(protocol),
    )?;
    // Only reads and writes datagrams with their addresses, which ICMP sockets do too.
    Async::new_nonblocking(UdpSocket::from(socket))
}

/// An echo request; the kernel fills in the identifier and the checksum.
fn echo_request(v4: bool, sequence: u16) -> [u8; 16] {
    let [high, low] = sequence.to_be_bytes();
    let kind = if v4 { 8 } else { 128 };
    let mut request = [0; 16];
    request[0] = kind;
    request[6] = high;
    request[7] = low;
    request
}

/// Waits until one of `servers` answers on `socket`, which only gets answers to its own requests.
async fn answer(socket: &Async<UdpSocket>, servers: &[IpAddr]) {
    let mut reply = [0; 64];
    loop {
        match socket.recv_from(&mut reply).await {
            Ok((length, from)) => {
                let kind = if from.is_ipv4() { 0 } else { 129 };
                if length >= 8 && reply[0] == kind && servers.contains(&from.ip()) {
                    return;
                }
            }
            // Such as a report that a server is unreachable. Never spin on one that stays.
            Err(_) => {
                Timer::after(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Asks servers for a web page until something other than a server answers.
async fn find_portal(servers: &[IpAddr], patience: Duration) -> Outcome {
    let mut server = None;
    loop {
        server = pick(servers, server);
        if let Some(server) = server {
            let answer = async { web_answer(server).await.unwrap_or_default() };
            let too_late = async {
                Timer::after(patience * 2).await;
                Vec::new()
            };
            if is_login_page(&future::or(answer, too_late).await, server) {
                return Outcome::Portal;
            }
        }
        Timer::after(patience).await;
    }
}

/// The start of what answers a plain HTTP request to `server`.
async fn web_answer(server: IpAddr) -> io::Result<Vec<u8>> {
    let mut stream = Async::<TcpStream>::connect(SocketAddr::new(server, 80)).await?;
    let host = match server {
        IpAddr::V4(address) => address.to_string(),
        IpAddr::V6(address) => format!("[{address}]"),
    };
    let request =
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    let mut limited = stream.take(ANSWER_LIMIT);
    let mut chunk = [0; 1024];
    loop {
        let read = limited.read(&mut chunk).await?;
        answer.extend_from_slice(chunk.get(..read).unwrap_or_default());
        if read == 0 || answer.windows(4).any(|end| end == b"\r\n\r\n") {
            return Ok(answer);
        }
    }
}

/// Whether `answer` comes from a network's login page rather than from `server`: a page of its own,
/// a redirect to anywhere but the server's front page, or a demand to log in (status 511).
fn is_login_page(answer: &[u8], server: IpAddr) -> bool {
    let answer = String::from_utf8_lossy(answer);
    let mut lines = answer.lines();
    let mut status = lines.next().unwrap_or_default().split(' ');
    if !status
        .next()
        .is_some_and(|version| version.starts_with("HTTP/"))
    {
        return false;
    }
    match status.next().and_then(|code| code.parse::<u16>().ok()) {
        Some(200..=299 | 511) => true,
        Some(300..=399) => lines
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            .is_some_and(|(_, target)| !is_front_page(target.trim(), server)),
        _ => false,
    }
}

/// Whether `url` is the front page of `server`.
fn is_front_page(url: &str, server: IpAddr) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let address = host
        .parse::<IpAddr>()
        .or_else(|_| host.trim_matches(['[', ']']).parse())
        .or_else(|_| host.parse::<SocketAddr>().map(|address| address.ip()));
    path.is_empty() && address == Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1));

    #[test]
    fn servers_are_picked_at_random_and_never_twice_in_a_row() {
        let servers: Vec<IpAddr> = ["1.1.1.1", "8.8.8.8", "2620:fe::fe"]
            .map(|server| server.parse().expect("an address"))
            .to_vec();
        let mut seen = Vec::new();
        let mut last = None;
        for _ in 0..200 {
            let next = pick(&servers, last);
            assert!(next.is_some() && next != last);
            seen.extend(next.filter(|server| !seen.contains(server)));
            last = next;
        }
        assert_eq!(seen.len(), servers.len());
        assert_eq!(pick(&[SERVER], Some(SERVER)), Some(SERVER));
        assert_eq!(pick(&[], None), None);
    }

    #[test]
    fn only_answers_that_are_not_the_servers_own_are_login_pages() {
        let portal = |answer: &str| is_login_page(answer.as_bytes(), SERVER);
        assert!(portal(
            "HTTP/1.1 302 Found\r\nLocation: http://login.example/?u=1\r\n\r\n"
        ));
        assert!(portal(
            "HTTP/1.0 307 Go\r\nServer: x\r\nlocation:/login\r\n\r\n"
        ));
        assert!(portal(
            "HTTP/1.1 302 Found\r\nLocation: https://1.1.1.1/login.html\r\n\r\n"
        ));
        assert!(portal("HTTP/1.1 200 OK\r\n\r\n<html>"));
        assert!(portal(
            "HTTP/1.1 511 Network Authentication Required\r\n\r\n"
        ));
        // What 1.1.1.1 itself says.
        assert!(!portal(
            "HTTP/1.1 301 Moved\r\nLocation: https://1.1.1.1/\r\n\r\n"
        ));
        assert!(!portal(
            "HTTP/1.1 301 Moved\r\n\r\nLocation: http://body.example/"
        ));
        assert!(!portal("HTTP/1.1 403 Forbidden\r\n\r\n"));
        assert!(!portal("SSH-2.0-OpenSSH\r\n"));
        assert!(!portal(""));
        let v6: IpAddr = "2606:4700:4700::1111".parse().expect("an address");
        let front = b"HTTP/1.1 301 Moved\r\nLocation: https://[2606:4700:4700::1111]/\r\n\r\n";
        assert!(!is_login_page(front, v6));
    }

    #[test]
    fn requests_are_echo_requests_of_their_family() {
        assert_eq!(echo_request(true, 0x0102)[..8], [8, 0, 0, 0, 0, 0, 1, 2]);
        assert_eq!(echo_request(false, 0)[0], 128);
    }
}
