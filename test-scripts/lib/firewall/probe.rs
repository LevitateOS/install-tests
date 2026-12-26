//! fwprobe: listeners and clients for the firewall scenarios, one static
//! program, since the systems share no netcat or Python.
//!
//! `fwprobe serve tcp:8096 udp:8096 tcp:127.0.0.1:8098` listens and answers
//! every connection and datagram. A port alone listens on `::`, which takes
//! IPv4 too.
//!
//! `fwprobe get tcp ADDRESS PORT` (or `udp`) prints one word: `open` when
//! something answered, `refused` when the other side said no (a TCP reset or an
//! ICMP error), `silent` when nothing came back, or the error. It always exits 0.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

const ANSWER: &[u8] = b"fwprobe\n";
const WAIT: Duration = Duration::from_secs(3);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["serve", specs @ ..] => serve(specs),
        ["get", proto, address, port] => {
            let ip: IpAddr = address.parse().expect("an address");
            let to = SocketAddr::new(ip, port.parse().expect("a port"));
            let got = if *proto == "tcp" { tcp(to) } else { udp(to) };
            println!("{}", word(got));
        }
        _ => panic!("fwprobe serve PROTO:[ADDRESS:]PORT... | fwprobe get PROTO ADDRESS PORT"),
    }
}

fn serve(specs: &[&str]) {
    let mut threads = Vec::new();
    for spec in specs {
        let (proto, rest) = spec.split_once(':').expect("PROTO:PORT");
        let at: SocketAddr = match rest.parse::<u16>() {
            Ok(port) => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port),
            Err(_) => rest.parse().expect("ADDRESS:PORT"),
        };
        match proto {
            "tcp" => {
                let listener =
                    TcpListener::bind(at).unwrap_or_else(|error| panic!("{spec}: {error}"));
                threads.push(std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut stream = stream;
                        let _ = stream.write_all(ANSWER);
                    }
                }));
            }
            "udp" => {
                let socket = UdpSocket::bind(at).unwrap_or_else(|error| panic!("{spec}: {error}"));
                threads.push(std::thread::spawn(move || {
                    let mut buffer = [0; 64];
                    loop {
                        if let Ok((_, from)) = socket.recv_from(&mut buffer) {
                            let _ = socket.send_to(ANSWER, from);
                        }
                    }
                }));
            }
            other => panic!("no protocol {other}"),
        }
    }
    for thread in threads {
        let _ = thread.join();
    }
}

fn tcp(to: SocketAddr) -> std::io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&to, WAIT)?;
    stream.set_read_timeout(Some(WAIT))?;
    let mut first = [0; 1];
    stream.read_exact(&mut first)
}

fn udp(to: SocketAddr) -> std::io::Result<()> {
    let socket = UdpSocket::bind(if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
    socket.connect(to)?;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut last = std::io::Error::from(ErrorKind::TimedOut);
    for _ in 0..3 {
        socket.send(b"?")?;
        match socket.recv(&mut [0; 64]) {
            Ok(_) => return Ok(()),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                last = error
            }
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

fn word(got: std::io::Result<()>) -> String {
    match got {
        Ok(()) => "open".to_owned(),
        Err(error) => match error.kind() {
            ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::PermissionDenied => "refused".to_owned(),
            ErrorKind::TimedOut | ErrorKind::WouldBlock => "silent".to_owned(),
            _ => format!("error: {error}"),
        },
    }
}
