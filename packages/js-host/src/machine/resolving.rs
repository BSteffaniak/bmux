//! Asking servers for names, for `dns`.
//!
//! Each question goes from a socket of its own, with a port and a number that nobody can guess, and
//! the socket hears only the server that it asked.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_async::net::{TcpStream, UdpSocket};
use switchy_async::net_runtime::time::timeout;

use super::names::{self, Record, Reply as Message, Why};
use super::sockets::Sockets;
use super::tasks::Reply;

/// As long as a datagram can be, since on Windows it is an error if one is longer than the room.
const LONGEST: usize = 65_535;
/// Where the ports for this begin that the system gives to nobody in particular.
const FIRST_PORT: u16 = 49_152;
/// How many of them are tried before the system picks one.
const PORTS: usize = 8;
/// How many datagrams that are no answer are read. Somebody who sends more than that is guessing.
const STRANGE: usize = 1000;

/// How long connecting may take where nothing else ends it.
const LONGEST_CONNECTING: Duration = Duration::from_secs(5);
/// The longest wait for one server.
const LONGEST_WAIT: Duration = Duration::from_hours(1);

/// How somebody is asked.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Those that are asked, one after the other, and then again.
    pub servers: Vec<SocketAddr>,
    /// How long the first answer may take. Each round takes twice as long as the one before.
    pub time: Duration,
    /// The most that it grows to, unless that is zero.
    pub longest: Duration,
    pub rounds: u32,
    /// The addresses of this computer that questions come from.
    pub from: (Ipv4Addr, Ipv6Addr),
}

/// What may ask.
pub struct Asking(pub(super) Sockets);

impl Asking {
    /// Tells `reply` what `kind` is known of `name`.
    pub fn ask(&self, plan: Plan, name: String, kind: u16, reply: Reply<Answer>) {
        self.0.worker().spawn(async move {
            reply.send(Ok(ask(plan, name, kind).await));
        });
    }
}

/// The answer to a question, or why there is none.
pub type Answer = Result<Vec<Record>, Why>;

fn random() -> io::Result<u16> {
    let mut bytes = [0; 2];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(u16::from_ne_bytes(bytes))
}

/// A socket that hears only `server`.
fn socket(server: SocketAddr, from: IpAddr) -> io::Result<UdpSocket> {
    let socket = Socket::new(
        Domain::for_address(server),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    let mut is_bound = false;
    for _ in 0..PORTS {
        let port = FIRST_PORT | random()?;
        if socket.bind(&SocketAddr::new(from, port).into()).is_ok() {
            is_bound = true;
            break;
        }
    }
    if !is_bound {
        socket.bind(&SocketAddr::new(from, 0).into())?;
    }
    socket.connect(&server.into())?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// Asks over a connection, as the answer is too long for a datagram.
async fn ask_long(server: SocketAddr, from: IpAddr, asked: &[u8]) -> io::Result<Answer> {
    let mut stream = if from.is_unspecified() {
        TcpStream::connect(server).await?
    } else {
        // (There is no other way to say where from. This waits, on a thread for that.)
        let connecting = switchy_async::net_runtime::task::spawn_blocking(move || {
            let kind = Domain::for_address(server);
            let socket = Socket::new(kind, Type::STREAM, Some(Protocol::TCP))?;
            socket.bind(&SocketAddr::new(from, 0).into())?;
            socket.connect_timeout(&server.into(), LONGEST_CONNECTING)?;
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>(socket.into())
        });
        TcpStream::from_std(connecting.await.map_err(io::Error::other)??)?
    };
    let length = u16::try_from(asked.len()).map_err(io::Error::other)?;
    stream
        .write_all(&[&length.to_be_bytes(), asked].concat())
        .await?;
    let mut length = [0; 2];
    stream.read_exact(&mut length).await?;
    let mut message = vec![0; u16::from_be_bytes(length).into()];
    stream.read_exact(&mut message).await?;
    Ok(match names::read(&message, asked) {
        Message::Answer(answer) => answer,
        Message::Another | Message::Cut => Err(Why::BadAnswer),
    })
}

async fn ask_one(server: SocketAddr, from: IpAddr, name: &str, kind: u16) -> io::Result<Answer> {
    let Some(asked) = names::question(random()?, name, kind) else {
        return Ok(Err(Why::BadName));
    };
    let socket = socket(server, from)?;
    socket.send(&asked).await?;
    let mut room = vec![0; LONGEST];
    for _ in 0..STRANGE {
        let length = socket.recv(&mut room).await?;
        match names::read(room.get(..length).unwrap_or_default(), &asked) {
            Message::Another => {}
            Message::Answer(answer) => return Ok(answer),
            Message::Cut => return ask_long(server, from, &asked).await,
        }
    }
    Ok(Err(Why::BadAnswer))
}

/// Asks what `kind` is known of `name`.
async fn ask(plan: Plan, name: String, kind: u16) -> Answer {
    if names::question(0, &name, kind).is_none() {
        return Err(Why::BadName);
    }
    let mut last = Why::NoServer;
    let longest = if plan.longest.is_zero() {
        LONGEST_WAIT
    } else {
        plan.longest.min(LONGEST_WAIT)
    };
    let mut time = plan.time.min(longest);
    for _ in 0..plan.rounds {
        for &server in &plan.servers {
            let from = match server {
                SocketAddr::V4(_) => plan.from.0.into(),
                SocketAddr::V6(_) => plan.from.1.into(),
            };
            last = match timeout(time, ask_one(server, from, &name, kind)).await {
                Err(_) => Why::TimeOut,
                Ok(Err(_)) => Why::NoConnection,
                // Another may do better.
                Ok(Ok(Err(Why::BadAnswer))) => Why::BadAnswer,
                Ok(Ok(answer)) => return answer,
            };
        }
        time = time.saturating_mul(2).min(longest);
    }
    Err(last)
}

/// The most of a file that says how names are looked up.
const LONGEST_FILE: u64 = 16 * 1024 * 1024;

/// A file of the system, which it goes by when it looks up names.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)] // Not one that scripts name.
fn system_file(path: &std::path::Path) -> String {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    let read =
        std::fs::File::open(path).and_then(|file| file.take(LONGEST_FILE).read_to_end(&mut bytes));
    // (Without it nothing is said there.)
    read.map_or_else(
        |_| String::new(),
        |_| String::from_utf8_lossy(&bytes).into(),
    )
}

/// What the system says of the servers that it asks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Their addresses as they are written there, maybe with a port.
    pub servers: Vec<String>,
    /// How many seconds each has at first.
    pub time: Option<u32>,
}

pub fn settings() -> Settings {
    #[cfg(windows)]
    return Settings {
        servers: super::os::name_servers(),
        time: None,
    };
    #[cfg(not(windows))]
    settings_in(&system_file("/etc/resolv.conf".as_ref()))
}

/// Reads `resolv.conf` as Node does: of the options, only that for the time counts.
#[cfg(any(not(windows), test))]
fn settings_in(text: &str) -> Settings {
    let mut all = Settings::default();
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("nameserver") => {
                let servers = words.flat_map(|word| word.split(','));
                let servers = servers.filter(|one| !one.is_empty());
                all.servers.extend(servers.map(ToString::to_string));
            }
            Some("options") => {
                let time = words.filter_map(|word| word.strip_prefix("timeout:"));
                let mut time = time.filter_map(|time| time.parse().ok());
                all.time = time.rfind(|time| *time > 0).or(all.time);
            }
            _ => {}
        }
    }
    all
}

/// The names that the system's own list has for an address, as Node gives them. `None` if it is
/// not in there.
pub fn listed(address: IpAddr) -> Option<Vec<String>> {
    #[cfg(not(windows))]
    let path = std::path::PathBuf::from("/etc/hosts");
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods)] // Where the system is.
    let path = std::env::var_os("SystemRoot")
        .map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from)
        .join("System32\\drivers\\etc\\hosts");
    listed_in(&system_file(&path), address)
}

/// An address in that list, where a number can begin with zeros (and is decimal all the same).
fn address_of(text: &str) -> Option<IpAddr> {
    text.parse().ok().or_else(|| {
        let numbers: Option<Vec<u8>> = text.split('.').map(|part| part.parse().ok()).collect();
        <[u8; 4]>::try_from(numbers?).ok().map(IpAddr::from)
    })
}

/// Lines that share an address or a name are one entry. Its first name is the one that all others
/// stand for, and Node leaves it out: for `127.0.0.1 localhost` there is an entry without names.
fn listed_in(text: &str, address: IpAddr) -> Option<Vec<String>> {
    let is_name = |name: &&str| {
        let is_of_name = |byte: u8| byte.is_ascii_alphanumeric() || b"-._/*".contains(&byte);
        name.bytes().all(is_of_name)
    };
    let mut entries: Vec<Vec<&str>> = Vec::new();
    let mut addresses: BTreeMap<IpAddr, usize> = BTreeMap::new();
    // The entry that had a name first.
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    let mut all: BTreeSet<(usize, String)> = BTreeSet::new();
    for line in text.lines() {
        let line = line.split_once('#').map_or(line, |(line, _)| line);
        let mut words = line.split_ascii_whitespace();
        let Some(own) = words.next().and_then(address_of) else {
            continue;
        };
        let given: Vec<_> = words.filter(is_name).collect();
        if given.is_empty() {
            continue;
        }
        let known = addresses.get(&own).copied().or_else(|| {
            let mut entries = given.iter();
            entries.find_map(|name| names.get(&name.to_ascii_lowercase()).copied())
        });
        let at = known.unwrap_or(entries.len());
        if known.is_none() {
            entries.push(Vec::new());
        }
        addresses.entry(own).or_insert(at);
        for name in given {
            let key = name.to_ascii_lowercase();
            names.entry(key.clone()).or_insert(at);
            let is_new = all.insert((at, key));
            if (is_new || known.is_none())
                && let Some(entry) = entries.get_mut(at)
            {
                entry.push(name);
            }
        }
    }
    let entry = entries.get(*addresses.get(&address)?)?;
    Some(entry.iter().skip(1).map(ToString::to_string).collect())
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The servers of tests.
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::super::names::{Data, Why, kind};
    use super::super::sockets::Sockets;
    use super::super::worker::Worker;
    use super::{Answer, Plan, ask};

    /// Asks servers of this computer.
    fn answer(servers: Vec<SocketAddr>, milliseconds: u64, rounds: u32) -> Answer {
        let sockets = Sockets::new(Rc::new(Worker::new().unwrap()));
        let plan = Plan {
            servers,
            time: Duration::from_millis(milliseconds),
            longest: Duration::ZERO,
            rounds,
            from: (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED),
        };
        let (done, is_done) = mpsc::channel();
        sockets.worker().spawn(async move {
            done.send(ask(plan, "a.example".to_string(), kind::A).await)
                .unwrap();
        });
        is_done.recv_timeout(Duration::from_secs(60)).unwrap()
    }

    fn server() -> (UdpSocket, SocketAddr) {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        (server, address)
    }

    /// An answer to `asked` that has an address which ends with `last`.
    fn with_address(asked: &[u8], last: u8) -> Vec<u8> {
        let mut all = asked.to_vec();
        all[2..4].copy_from_slice(&[0x81, 0x80]);
        all[7] = 1;
        all.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 0, 0, last]);
        all
    }

    fn last_of(answer: Answer) -> u8 {
        match answer.unwrap()[0].data {
            Data::Address(std::net::IpAddr::V4(address)) => address.octets()[3],
            ref other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_who_was_asked_is_heard() {
        let (server, address) = server();
        let thread = thread::spawn(move || {
            let mut room = [0; 600];
            let (length, from) = server.recv_from(&mut room).unwrap();
            let asked = &room[..length];
            // Somebody who even knows the number, and one who has the address but not the number.
            let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
            stranger.send_to(&with_address(asked, 1), from).unwrap();
            for wrong in 1..200 {
                let mut guess = with_address(asked, 2);
                guess[1] ^= wrong;
                server.send_to(&guess, from).unwrap();
            }
            server.send_to(&with_address(asked, 3), from).unwrap();
        });
        assert_eq!(last_of(answer(vec![address], 60_000, 1)), 3);
        thread.join().unwrap();
    }

    #[test]
    fn numbers_and_ports_are_random() {
        let (server, address) = server();
        let thread = thread::spawn(move || {
            let mut all = Vec::new();
            for _ in 0..20 {
                let mut room = [0; 600];
                let (length, from) = server.recv_from(&mut room).unwrap();
                server
                    .send_to(&with_address(&room[..length], 1), from)
                    .unwrap();
                all.push(([room[0], room[1]], from.port()));
            }
            all
        });
        for _ in 0..20 {
            answer(vec![address], 60_000, 1).unwrap();
        }
        let all = thread.join().unwrap();
        let count = |mut all: Vec<u64>| {
            all.sort_unstable();
            all.dedup();
            all.len()
        };
        assert!(
            count(
                all.iter()
                    .map(|one| u16::from_be_bytes(one.0).into())
                    .collect()
            ) > 15
        );
        assert!(count(all.iter().map(|one| one.1.into()).collect()) > 15);
        // They do not go up one by one either.
        assert!(!all.is_sorted_by_key(|one| one.1));
        assert!(!all.is_sorted_by_key(|one| u16::from_be_bytes(one.0)));
    }

    #[test]
    fn who_says_nothing_is_asked_again_and_then_another() {
        let (_silent, first) = server();
        let (server, second) = server();
        let thread = thread::spawn(move || {
            let mut room = [0; 600];
            let (length, from) = server.recv_from(&mut room).unwrap();
            server
                .send_to(&with_address(&room[..length], 9), from)
                .unwrap();
        });
        assert_eq!(answer(vec![first], 5, 3), Err(Why::TimeOut));
        assert_eq!(last_of(answer(vec![first, second], 1000, 60)), 9);
        thread.join().unwrap();
        assert_eq!(answer(Vec::new(), 5, 3), Err(Why::NoServer));
    }

    /// What says `TC` is asked over a connection, whose lengths may be lies, too.
    #[test]
    fn long_answers_come_over_a_connection() {
        for (lie, expected) in [
            (0_i32, Ok(7)),
            (-3, Err(Why::BadAnswer)),
            (5, Err(Why::NoConnection)),
        ] {
            let (server, listener, address) = loop {
                let (server, address) = server();
                if let Ok(listener) = TcpListener::bind(address) {
                    break (server, listener, address);
                }
            };
            let thread = thread::spawn(move || {
                let mut room = [0; 600];
                let (length, from) = server.recv_from(&mut room).unwrap();
                let mut cut = with_address(&room[..length], 1);
                cut[2] |= 2;
                server.send_to(&cut, from).unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = [0; 2];
                stream.read_exact(&mut head).unwrap();
                let mut asked = vec![0; u16::from_be_bytes(head).into()];
                stream.read_exact(&mut asked).unwrap();
                let whole = with_address(&asked, 7);
                let said = u16::try_from(i32::try_from(whole.len()).unwrap() + lie).unwrap();
                stream.write_all(&said.to_be_bytes()).unwrap();
                stream.write_all(&whole).unwrap();
            });
            assert_eq!(
                answer(vec![address], 60_000, 1).map(|all| last_of(Ok(all))),
                expected
            );
            thread.join().unwrap();
        }
    }

    /// What Node 24 says with these files.
    #[test]
    fn the_settings_of_the_system_are_read_as_by_node() {
        let text = "# a\n; b\nnameserver 1.2.3.4 extra\n nameserver\t::1 \nnameserver\n\
                    nameserver 4.4.4.4, 5.5.5.5\nNAMESERVER 1.1.1.1\nnameservers 1.1.1.1\n\
                    search x\noptions ndots:3 timeout:7 attempts:2\noptions timeout:x\n";
        let settings = super::settings_in(text);
        assert_eq!(
            settings.servers,
            ["1.2.3.4", "extra", "::1", "4.4.4.4", "5.5.5.5"]
        );
        assert_eq!(settings.time, Some(7));
        assert_eq!(super::settings_in("\0\u{fffd}"), super::Settings::default());
    }

    #[test]
    fn the_names_of_the_system_are_read_as_by_node() {
        let text = "\
# comment
127.0.0.1 localhost
127.0.0.2\tTwo.Example  alias2 other2 # trailing alias
10.0.0.1 first.example
10.0.0.1 second.example
10.0.0.2 a.example
::1 localhost ip6-localhost
2001:db8::5 six.example
10.0.0.3
010.0.0.4 decimal.example
nonsense x
10.0.0.5 bad_name!.example ok5.example
10.0.0.6 same.example same.example
10.0.0.7 second.example
fe80::1%lo link.example
127.0.0.9 b\u{fc}cher.example
";
        for (address, names) in [
            ("127.0.0.1", Some(&["ip6-localhost"][..])),
            ("127.0.0.2", Some(&["alias2", "other2"])),
            ("10.0.0.1", Some(&["second.example"])),
            ("10.0.0.2", Some(&[])),
            ("::1", Some(&["ip6-localhost"])),
            ("0:0:0:0:0:0:0:1", Some(&["ip6-localhost"])),
            ("2001:db8::5", Some(&[])),
            ("10.0.0.3", None),
            ("10.0.0.4", Some(&[])),
            ("10.0.0.5", Some(&[])),
            ("10.0.0.6", Some(&["same.example"])),
            ("10.0.0.7", Some(&["second.example"])),
            ("fe80::1", None),
            ("127.0.0.9", None),
            ("::ffff:10.0.0.2", None),
            ("9.9.9.9", None),
        ] {
            let found = super::listed_in(text, address.parse().unwrap());
            assert_eq!(
                found.as_deref(),
                names
                    .map(|all| all.iter().map(ToString::to_string).collect::<Vec<_>>())
                    .as_deref(),
                "{address}"
            );
        }
        // A long list of names for one address, as people have them against advertisements.
        let long: Vec<_> = (0..100_000)
            .map(|i| format!("0.0.0.0 n{i}.example"))
            .collect();
        let long = long.join("\n");
        assert_eq!(
            super::listed_in(&long, [0; 4].into()).unwrap().len(),
            99_999
        );
    }
}
