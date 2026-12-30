//! The functions of the host under `net`. As those under `fs`, they return the negative number of
//! the system's error when something fails.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, bits, done, flag, given, nothing, number_of, path, then};
use super::{copied, text};
use crate::held::Held;
use crate::host::State;
use crate::machine::Failure;
use crate::machine::serve::Server;
use crate::machine::sharing::Shared;
use crate::machine::sockets::{Found, Listener, Listening, Modes, Socket, Spot};
use crate::machine::streams::LONGEST_PATH;
use crate::machine::tasks::Reply;
use crate::modules::denied;

/// An address that scripts write as text; `None` if it is none.
pub fn address(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<IpAddr>> {
    Ok(text(rt, args, at)?.parse().ok())
}

pub fn port(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<u16> {
    bits(rt, args, at).map(|port| u16::try_from(port).unwrap_or(0))
}

/// The path of a socket, which has to be one for the system. (A name that starts with `\0` is
/// known to Linux alone.)
fn socket_path(
    rt: &mut Runtime,
    state: &State,
    args: &[Value],
    at: usize,
) -> JsResult<Result<PathBuf, Failure>> {
    let name = text(rt, args, at)?;
    let is_file =
        !(cfg!(any(target_os = "linux", target_os = "android")) && name.starts_with('\0'));
    if is_file && name.contains('\0') || name.len() > LONGEST_PATH {
        return Ok(Err(
            std::io::Error::from(std::io::ErrorKind::InvalidInput).into()
        ));
    }
    if is_file {
        path(rt, state, args, at).map(Ok)
    } else {
        Ok(Ok(name.into()))
    }
}

/// Where a server is to listen, and how: `address or path or undefined, port, backlog, how`, from
/// `at` on. `how` adds up: 1 only IPv6, 2 it is a path, which 4 all may read, 8 all may write, 16 it
/// is a socket that others have, too, in place of the address.
pub fn place(
    rt: &mut Runtime,
    state: &State,
    args: &[Value],
    at: usize,
) -> JsResult<Result<(Spot, Listening), Failure>> {
    let how = bits(rt, args, at + 3)?;
    if how & 16 != 0 {
        let shared = state.held.take::<Shared>(rt, args.get(at));
        let options = Listening {
            backlog: 0,
            ipv6_only: false,
        };
        let gone = || std::io::Error::from(std::io::ErrorKind::NotConnected).into();
        return Ok(shared
            .map(|shared| (Spot::Shared(shared), options))
            .ok_or_else(gone));
    }
    let options = Listening {
        backlog: i32::try_from(bits(rt, args, at + 2)?).unwrap_or(i32::MAX),
        ipv6_only: how & 1 != 0,
    };
    if how & 2 != 0 {
        let modes = Modes {
            readable: how & 4 != 0,
            writable: how & 8 != 0,
        };
        let path = socket_path(rt, state, args, at)?;
        return Ok(path.map(|path| (Spot::Path(path, modes), options)));
    }
    let host = match args.get(at) {
        None | Some(Value::Undefined) => None,
        Some(_) => address(rt, args, at)?,
    };
    Ok(Ok((Spot::Port(host, port(rt, args, at + 1)?), options)))
}

/// `[address, port, ...]`
pub fn shown(rt: &mut Runtime, all: &[SocketAddr], first: Vec<Value>) -> Value {
    let roots = rt.root_table();
    let mut list: Vec<_> = first.into_iter().map(|value| roots.root(value)).collect();
    for address in all {
        let ip = rt.string_value(&address.ip().to_string());
        list.push(roots.root(ip));
        list.push(roots.root(Value::from(u32::from(address.port()))));
    }
    let list = list.iter().map(bmux_js::host::Rooted::value).collect();
    Value::Object(rt.new_array(list))
}

/// What starts something with the socket that is the first argument. A closed one never answers
/// but with an error, as `reply` goes.
fn on_socket<T: Send + 'static, A: FnOnce(&Socket, Reply<T>)>(
    rt: &Runtime,
    state: &State,
    args: &[Value],
    act: A,
) -> impl FnOnce(Reply<T>) + use<T, A> {
    let socket = state.held.get::<Socket>(rt, args.first());
    move |reply| {
        if let Some(socket) = socket {
            act(&socket, reply);
        }
    }
}

/// `[socket, its address, its port, address, port]` of a connection.
fn accepted(rt: &mut Runtime, held: &Held, socket: Socket) -> Value {
    let all = socket.addresses();
    let socket = held.add(rt, Rc::new(socket));
    // It has none if it is over already, or has a path.
    shown(rt, all.as_ref().map_or(&[], |all| all), vec![socket])
}

/// What goes from one program to another over their channel.
fn define_sharing(define: &mut Define<'_>) {
    // `(...place)`: a socket for other programs, too.
    define.now("share", |rt, state, args| {
        let place = place(rt, state, args, 0)?;
        let shared = place.and_then(|(spot, options)| state.machine.share(spot, options));
        kept(rt, state, shared)
    });
    // `(connection or what `listen` or `serve` gave)`: the same socket for another program.
    define.now("copy", |rt, state, args| {
        let (held, one) = (&state.held, args.first());
        let socket = held.get::<Socket>(rt, one).map(|one| one.share());
        let socket = socket.or_else(|| Some(held.get::<Listener>(rt, one)?.share()));
        let socket = socket.or_else(|| Some(held.get::<Server>(rt, one)?.share()));
        let gone = || Err(std::io::ErrorKind::NotConnected.into());
        let shared = socket.unwrap_or_else(gone).map(Shared::unknown);
        kept(rt, state, shared.map_err(Failure::from))
    });
    // `(connection)`: reads no more. A `read` hears of that, or of what came just before.
    define.now("stopReading", |rt, state, args| {
        if let Some(socket) = state.held.get::<Socket>(rt, args.first()) {
            socket.stop_reading();
        }
        Ok(Value::Undefined)
    });
    // `(shared, number of a process)`: what tells that program of it on Windows; `undefined`
    // elsewhere.
    define.now("described", |rt, state, args| {
        #[cfg(windows)]
        if let Some(shared) = state.held.get::<Shared>(rt, args.first()) {
            let text = shared.describe(bits(rt, args, 1)?).map_err(Failure::from);
            return done(rt, state, text, |rt, _, text| Ok(rt.string_value(&text)));
        }
        let _ = (rt, state, args);
        Ok(Value::Undefined)
    });
    define.now("closeShared", |rt, state, args| {
        drop(state.held.take::<Shared>(rt, args.first()));
        Ok(Value::Undefined)
    });
    // `(...place)`: whether the script may listen there, for whose socket it is about to ask.
    define.now("mayShare", |rt, state, args| {
        let place = place(rt, state, args, 0)?;
        let may = place.and_then(|(spot, _)| state.machine.may_share(&spot));
        done(rt, state, may, nothing)
    });
    // `(shared, ...place)`: what `listen` takes, if the socket listens there.
    define.now("given", |rt, state, args| {
        let place = place(rt, state, args, 1)?;
        let shared = place.and_then(|(spot, _)| {
            let shared = arrived(rt, state, args)?;
            state.machine.take_server(&shared, Some(spot))
        });
        kept(rt, state, shared)
    });
    // `(shared)`: `[what `listen` takes, its path if it has one]`, wherever it listens.
    define.now("givenServer", |rt, state, args| {
        let shared = arrived(rt, state, args);
        let shared = shared.and_then(|shared| state.machine.take_server(&shared, None));
        done(rt, state, shared, |rt, state, shared| {
            let roots = rt.root_table();
            let path = match shared.spot() {
                Some(Spot::Path(path, _)) => rt.string_value(&path.to_string_lossy()),
                _ => Value::Undefined,
            };
            let path = roots.root(path);
            let shared = state.held.add(rt, Rc::new(shared));
            Ok(Value::Object(rt.new_array(vec![shared, path.value()])))
        })
    });
    // `(shared)`: a connection, and whether it is one at a path.
    define.now("givenSocket", |rt, state, args| {
        let shared = arrived(rt, state, args);
        let socket = shared.and_then(|shared| state.machine.take_connection(&shared));
        done(rt, state, socket, |rt, state, socket| {
            let is_path = socket.addresses().is_none();
            let socket = state.held.add(rt, Rc::new(socket));
            Ok(Value::Object(
                rt.new_array(vec![socket, Value::Bool(is_path)]),
            ))
        })
    });
}

/// The socket from another program that is the first argument, which is nobody else's then.
fn arrived(rt: &Runtime, state: &State, args: &[Value]) -> Result<Rc<Shared>, Failure> {
    let shared = state.held.take::<Shared>(rt, args.first());
    shared.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotConnected).into())
}

fn kept(rt: &mut Runtime, state: &State, shared: Result<Shared, Failure>) -> JsResult<Value> {
    done(rt, state, shared, |rt, state, shared| {
        Ok(state.held.add(rt, Rc::new(shared)))
    })
}

fn define_servers(define: &mut Define<'_>) {
    // `(tell, ...place)`: `[number, what `shut` takes, address, port]`, without the last two if it has a
    // path.
    // `tell(undefined, [socket, its address, its port, address, port])` hears of each connection.
    define.now("listen", |rt, state, args| {
        let tell = rt.root_table().root(given(args, 0));
        let place = place(rt, state, args, 1)?;
        let (id, signal) = state.works.signal();
        let listener =
            place.and_then(|(spot, options)| state.machine.listen(&spot, options, signal));
        done(rt, state, listener, |rt, state, listener| {
            let address = listener.address();
            let held = Rc::clone(&state.held);
            let listener = Rc::new(listener);
            let own = Rc::clone(&listener);
            state.works.last(rt, id, tell, move |rt| {
                let next = own.next();
                Ok(next.map_or(Value::Undefined, |socket| accepted(rt, &held, socket)))
            });
            let listener = state.held.add(rt, listener);
            let first = vec![number_of(id), listener];
            Ok(shown(rt, address.as_slice(), first))
        })
    });
    // `(what \`listen\` gave)`: takes no more connections, and returns those that were not told yet if
    // others have the socket, too.
    define.now("shut", |rt, state, args| {
        let listener = state.held.take::<Listener>(rt, args.first());
        let late = listener.map_or_else(Vec::new, |listener| listener.shut());
        let roots = rt.root_table();
        let late: Vec<_> = late
            .into_iter()
            .map(|socket| roots.root(accepted(rt, &state.held, socket)))
            .collect();
        let late = late.iter().map(bmux_js::host::Rooted::value).collect();
        Ok(Value::Object(rt.new_array(late)))
    });
    // `(number, whether the program goes on for it)`
    define.now("keepListening", |rt, state, args| {
        let id = u64::from(bits(rt, args, 0)?);
        state.works.keep_lasting(id, flag(args, 1));
        Ok(Value::Undefined)
    });
    define.now("unlisten", |rt, state, args| {
        state.works.end_lasting(u64::from(bits(rt, args, 0)?));
        Ok(Value::Undefined)
    });
}

fn define_connecting(define: &mut Define<'_>) {
    // `(host)`: its addresses, or why there are none.
    define.later("lookUp", |rt, state, args| {
        let host = text(rt, args, 0)?;
        then(
            state.machine.look_up(host),
            |rt, _, found: Found| match found {
                Ok(all) => {
                    let roots = rt.root_table();
                    let all: Vec<_> = all
                        .iter()
                        .map(|ip| roots.root(rt.string_value(&ip.to_string())))
                        .collect();
                    let all = all.iter().map(bmux_js::host::Rooted::value).collect();
                    Ok(Value::Object(rt.new_array(all)))
                }
                Err(why) => Ok(rt.string_value(&why)),
            },
        )
    });
    // `(handle, address, port)`
    define.elsewhere(
        "connect",
        |rt, state, args| {
            let ip = address(rt, args, 1)?;
            let port = port(rt, args, 2)?;
            Ok(Ok(on_socket(rt, state, args, move |socket, reply| {
                if let Some(ip) = ip {
                    socket.connect(SocketAddr::new(ip, port), reply);
                }
            })))
        },
        nothing,
    );
    // `(handle, path)`
    define.elsewhere(
        "connectPath",
        |rt, state, args| {
            let path = socket_path(rt, state, args, 1)?;
            let way = path.and_then(|path| state.machine.way(&path));
            Ok(way.map(|way| {
                on_socket(rt, state, args, move |socket, reply| {
                    socket.connect_to(way, reply);
                })
            }))
        },
        nothing,
    );
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_servers(define);
        define_sharing(define);
        super::serve::define(define);
        super::datagrams::define(define, state);
        super::resolving::define(define);
        // A handle for one connection, which closes when it is gone.
        define.now("socket", |rt, state, _| match state.machine.connecting() {
            Ok(sockets) => Ok(state.held.add(rt, Rc::new(sockets.socket()))),
            Err(Failure::Denied(why)) => Err(denied(rt, &why)),
            Err(failure) => done(rt, state, Err::<(), _>(failure), nothing),
        });
        // `(handle, whether the other side is told that it broke off)`
        define.now("close", |rt, state, args| {
            if let Some(socket) = state.held.take::<Socket>(rt, args.first())
                && flag(args, 1)
            {
                // What cannot be told is closed all the same.
                let _ = socket.reset_at_end();
            }
            Ok(Value::Undefined)
        });
        define.now("noDelay", |rt, state, args| {
            let socket = state.held.get::<Socket>(rt, args.first());
            let set = socket.map_or(Ok(()), |socket| socket.set_no_delay(flag(args, 1)));
            done(rt, state, set.map_err(Into::into), nothing)
        });
        // `(handle, whether, after how many seconds)`
        define.now("keepAlive", |rt, state, args| {
            let after = Duration::from_secs(bits(rt, args, 2)?.into());
            let socket = state.held.get::<Socket>(rt, args.first());
            let set = socket.map_or(Ok(()), |socket| socket.set_keep_alive(flag(args, 1), after));
            done(rt, state, set.map_err(Into::into), nothing)
        });
        // `[its address, its port, address, port]`, or nothing.
        define.now("addresses", |rt, state, args| {
            let socket = state.held.get::<Socket>(rt, args.first());
            let all = socket.and_then(|socket| socket.addresses());
            Ok(all.map_or(Value::Undefined, |all| shown(rt, &all, Vec::new())))
        });
        // `(number of what `later` began, whether the program goes on for it)`
        define.now("keep", |rt, state, args| {
            let id = u64::from(bits(rt, args, 0)?);
            state.works.keep(id, flag(args, 1));
            Ok(Value::Undefined)
        });
        define_connecting(define);
        // `(handle)`: what came next, `null` at the end.
        define.elsewhere(
            "read",
            |rt, state, args| Ok(Ok(on_socket(rt, state, args, Socket::read))),
            |rt, _, piece: Vec<u8>| {
                if piece.is_empty() {
                    return Ok(Value::Null);
                }
                rt.new_uint8_array_of(piece)
            },
        );
        // `(handle, bytes)`
        define.elsewhere(
            "write",
            |rt, state, args| {
                let bytes = copied(rt, args.get(1))?;
                rt.want_room(state.machine.unsent() + bytes.len())?;
                Ok(Ok(on_socket(rt, state, args, move |socket, reply| {
                    socket.write(bytes, reply);
                })))
            },
            nothing,
        );
        // `(handle)`: nothing more is sent.
        define.elsewhere(
            "end",
            |rt, state, args| Ok(Ok(on_socket(rt, state, args, Socket::end))),
            nothing,
        );
    })
}
