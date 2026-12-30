//! The functions of the host under `dgram`, which are among those under `net`. Without their
//! socket they do nothing and return nothing.

use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, bits, done, flag, given, nothing, number_of};
use super::sockets::port;
use super::{copied, text};
use crate::host::State;
use crate::machine::datagrams::{
    Berth, Came, Datagrams, Group, Options, Setting, at, scoped, shown,
};
use crate::machine::tasks::Reply;
use crate::machine::{Failure, Machine};

fn invalid() -> Failure {
    std::io::Error::from(std::io::ErrorKind::InvalidInput).into()
}

/// An address that may name its network. `Ok(None)` if there is none, an error if it is no
/// address.
fn network(
    rt: &mut Runtime,
    args: &[Value],
    index: usize,
) -> JsResult<Result<Option<(IpAddr, u32)>, Failure>> {
    if matches!(args.get(index), None | Some(Value::Undefined)) {
        return Ok(Ok(None));
    }
    let address = scoped(&text(rt, args, index)?);
    Ok(address.map(Some).ok_or_else(invalid))
}

/// `address, port`, from `index` on.
fn place(
    rt: &mut Runtime,
    args: &[Value],
    index: usize,
) -> JsResult<Result<Option<SocketAddr>, Failure>> {
    let address = network(rt, args, index)?;
    let port = port(rt, args, index + 1)?;
    Ok(address.map(|address| address.map(|address| at(address, port))))
}

/// A size, if it is a number.
fn size(rt: &mut Runtime, args: &[Value], index: usize) -> JsResult<Option<usize>> {
    match args.get(index) {
        None | Some(Value::Undefined) => Ok(None),
        Some(_) => Ok(usize::try_from(bits(rt, args, index)?).ok()),
    }
}

/// `[bytes, address, port]`, or the number of an error.
fn told(rt: &mut Runtime, state: &State, came: Came) -> JsResult<Value> {
    match came {
        Came::Failed(error) => done(rt, state, Err(error.into()), nothing),
        Came::Datagram(bytes, from) => {
            let bytes = rt.new_uint8_array_of(bytes)?;
            let bytes = rt.root_table().root(bytes);
            Ok(place_shown(rt, &from, Some(bytes.value())))
        }
    }
}

fn place_shown(rt: &mut Runtime, address: &SocketAddr, first: Option<Value>) -> Value {
    let roots = rt.root_table();
    let first = first.map(|value| roots.root(value));
    let ip = rt.string_value(&shown(address));
    let ip = rt.root_table().root(ip);
    let mut list: Vec<_> = first.iter().map(bmux_js::host::Rooted::value).collect();
    list.extend([ip.value(), Value::from(u32::from(address.port()))]);
    Value::Object(rt.new_array(list))
}

fn define_open(define: &mut Define<'_>, state: &Rc<State>) {
    let own = Rc::downgrade(state);
    // `(tell, address, port, how, sizes of the buffers for what comes and leaves)`: `[number,
    // handle]`. `how` adds up: 1 IPv6, 2 only that, 4 and 8 share the address and the port. Without
    // an address the script only sends. `tell(undefined, came)` hears what comes.
    define.now("openDatagrams", move |rt, state, args| {
        let tell = rt.root_table().root(given(args, 0));
        let place = place(rt, args, 1)?;
        let how = bits(rt, args, 3)?;
        let options = Options {
            ipv6_only: how & 2 != 0,
            reuse_address: how & 4 != 0,
            reuse_port: how & 8 != 0,
            receive_buffer: size(rt, args, 4)?,
            send_buffer: size(rt, args, 5)?,
        };
        let is_v6 = how & 1 != 0;
        let (id, signal) = state.works.signal();
        let opened = place.and_then(|place| {
            let berth = match place {
                Some(address) if address.is_ipv6() != is_v6 => return Err(invalid()),
                Some(address) => Berth::At(address),
                None => Berth::Any { is_v6 },
            };
            state.machine.datagrams(berth, options, signal)
        });
        let own = own.clone();
        done(rt, state, opened, move |rt, state, opened| {
            let opened = Rc::new(opened);
            let same = Rc::clone(&opened);
            state.works.last(rt, id, tell, move |rt| {
                match (opened.next(), own.upgrade()) {
                    (Some(came), Some(state)) => told(rt, &state, came),
                    _ => Ok(Value::Undefined),
                }
            });
            let handle = state.held.add(rt, same);
            Ok(Value::Object(rt.new_array(vec![number_of(id), handle])))
        })
    });
    // `(number, handle)`
    define.now("closeDatagrams", |rt, state, args| {
        state.works.end_lasting(u64::from(bits(rt, args, 0)?));
        drop(state.held.take::<Datagrams>(rt, args.get(1)));
        Ok(Value::Undefined)
    });
}

fn define_sending(define: &mut Define<'_>) {
    // `(handle, bytes, address, port)`, or without the last two.
    define.elsewhere(
        "sendDatagram",
        |rt, state, args| {
            let bytes = copied(rt, args.get(1))?;
            rt.want_room(state.machine.unsent() + bytes.len())?;
            let to = place(rt, args, 2)?;
            let socket = state.held.get::<Datagrams>(rt, args.first());
            let sending = socket
                .map(|socket| state.machine.sending(socket))
                .transpose();
            Ok(sending.and_then(|sending| {
                let to = to?;
                Ok(move |reply: Reply<()>| {
                    if let Some(sending) = sending {
                        sending.send(bytes, to, reply);
                    }
                })
            }))
        },
        nothing,
    );
    // `(handle, address, port)`
    define.now("connectDatagrams", |rt, state, args| {
        let to = place(rt, args, 1)?;
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let result = to.and_then(|to| match (socket, to) {
            (Some(socket), Some(to)) => state.machine.connect_datagrams(&socket, to),
            _ => Err(invalid()),
        });
        done(rt, state, result, nothing)
    });
    define.now("disconnectDatagrams", |rt, state, args| {
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let result = socket.map_or(Ok(()), |socket| socket.disconnect());
        done(rt, state, result.map_err(Into::into), nothing)
    });
    // `(handle)`: `[bytes, datagrams]` that wait to be sent.
    define.now("datagramsLeaving", |rt, state, args| {
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let (bytes, count) = socket.map_or((0, 0), |socket| socket.leaving());
        let number = |count| number_of(u64::try_from(count).unwrap_or(0));
        Ok(Value::Object(
            rt.new_array(vec![number(bytes), number(count)]),
        ))
    });
}

fn define_settings(define: &mut Define<'_>) {
    // `(handle, whether of the one it is connected to)`: `[address, port]`
    define.now("datagramsAddress", |rt, state, args| {
        let Some(socket) = state.held.get::<Datagrams>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let address = socket.address(flag(args, 1)).map_err(Failure::from);
        done(rt, state, address, |rt, _, address| {
            Ok(place_shown(rt, &address, None))
        })
    });
    // `(handle, what, number)`
    define.now("setDatagrams", |rt, state, args| {
        let what = match bits(rt, args, 1)? {
            0 => Setting::Hops,
            1 => Setting::GroupHops,
            2 => Setting::Loopback,
            _ => Setting::Broadcast,
        };
        let value = bits(rt, args, 2)?;
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let result = socket.map_or(Ok(()), |socket| {
            state.machine.set_datagrams(&socket, what, value)
        });
        done(rt, state, result, nothing)
    });
    // `(handle, address)`
    define.now("setGroupNetwork", |rt, state, args| {
        let network = network(rt, args, 1)?;
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let result = network.and_then(|network| match (socket, network) {
            (Some(socket), Some(network)) => Ok(socket.set_group_network(network)?),
            _ => Err(invalid()),
        });
        done(rt, state, result, nothing)
    });
    // `(handle, whether it joins or leaves, group, network, source)`
    define.now("joinGroup", |rt, state, args| {
        let joins = flag(args, 1);
        let all = [
            network(rt, args, 2)?,
            network(rt, args, 3)?,
            network(rt, args, 4)?,
        ];
        let socket = state.held.get::<Datagrams>(rt, args.first());
        let [address, network, source] = all;
        let join = || {
            let network = network?;
            let group = Group {
                address: address?.ok_or_else(invalid)?.0,
                scope: network.map_or(0, |(_, scope)| scope),
                network: network.map(|(address, _)| address),
                source: source?.map(|(address, _)| address),
            };
            let socket = socket.ok_or_else(invalid)?;
            if joins {
                state.machine.join_group(&socket, &group)
            } else {
                Ok(Machine::leave_group(&socket, &group)?)
            }
        };
        let result = join();
        done(rt, state, result, nothing)
    });
    // `(handle, whether of what comes, size)`: the size it has then.
    define.now("datagramsBuffer", |rt, state, args| {
        let size = size(rt, args, 2)?;
        let Some(socket) = state.held.get::<Datagrams>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let size = socket.buffer(flag(args, 1), size).map_err(Failure::from);
        done(rt, state, size, |_, _, size| {
            Ok(number_of(u64::try_from(size).unwrap_or(0)))
        })
    });
}

pub fn define(define: &mut Define<'_>, state: &Rc<State>) {
    define_open(define, state);
    define_sending(define);
    define_settings(define);
}
