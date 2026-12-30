//! The functions of the host under `WebSocket`, whose rules are in `web-sockets.js`.

use std::rc::Rc;

use bmux_js::{Runtime, Value};

use super::files::Define;
use super::network::{network, pairs, told};
use super::tls::warn_of_extra;
use super::{copied, text};
use crate::host::State;
use crate::machine::Failure;
use crate::machine::web_sockets::{Heard, Line, Message, Opening, message};
use crate::modules::denied;

/// The most bytes of a message, if the script's memory has no smaller bound.
const MOST: usize = 128 << 20;

/// The object with the functions.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // The kinds are constants.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        // `(whether proxies are used)`: a handle for a connection, which ends with it.
        define.now("line", |rt, state, args| {
            let with_proxies = matches!(args.first(), Some(Value::Bool(true)));
            match state.machine.network(with_proxies) {
                Ok(_) => {}
                Err(Failure::Denied(why)) => return Err(denied(rt, &why)),
                Err(Failure::System(error)) => {
                    let error = rt.new_error("Error", &error.to_string());
                    return Err(bmux_js::value::Throw::Value(error));
                }
            }
            warn_of_extra(rt, state)?;
            Ok(state.held.add(rt, Rc::new(Line::default())))
        });
        define.now("close", |rt, state, args| {
            drop(state.held.take::<Line>(rt, args.first()));
            Ok(Value::Undefined)
        });
        // `(handle, url, protocols, headers)`, with a line for each protocol, and for each name
        // and each value: the protocol.
        define.elsewhere(
            "open",
            |rt, state, args| {
                let protocols = text(rt, args, 2)?;
                let opening = Opening {
                    url: text(rt, args, 1)?,
                    protocols: protocols
                        .split_terminator('\n')
                        .map(str::to_string)
                        .collect(),
                    headers: pairs(&text(rt, args, 3)?),
                    limit: state.heap_bytes.unwrap_or(MOST).min(MOST),
                };
                let line = state.held.get::<Line>(rt, args.first());
                Ok(network(rt, state)?.map(|network| {
                    move |reply| {
                        if let Some(line) = line {
                            network.connect_line(&line, opening, reply);
                        }
                    }
                }))
            },
            |rt, _, protocol| match protocol {
                Ok(protocol) => Ok(rt.string_value(&protocol)),
                Err(trouble) => Ok(told(rt, &trouble)),
            },
        );
        // `(handle)`: text or bytes, `[number of the kind of frame, bytes]` for a ping, a pong
        // and a close, which has `[8, code, reason]`, `[code, what is wrong]` with a code of
        // four digits if the server broke the rules, or `null` at the end.
        define.elsewhere(
            "hear",
            |rt, state, args| {
                let line = state.held.get::<Line>(rt, args.first());
                Ok(network(rt, state)?.map(|network| {
                    move |reply| {
                        if let Some(line) = line {
                            network.hear_line(&line, reply);
                        }
                    }
                }))
            },
            |rt, _, heard| match heard {
                Ok(heard) => shown(rt, heard),
                Err(trouble) => Ok(told(rt, &trouble)),
            },
        );
        // `(handle, number of the kind of frame, bytes)`: `undefined` once it is sent.
        define.elsewhere(
            "tell",
            |rt, state, args| {
                let kind = match args.get(1) {
                    Some(Value::Number(kind)) => *kind as u32,
                    _ => 0,
                };
                let bytes = copied(rt, args.get(2))?;
                let line = state.held.get::<Line>(rt, args.first());
                Ok(network(rt, state)?.map(|network| {
                    move |reply| {
                        if let (Some(line), Some(message)) = (line, message(kind, bytes)) {
                            network.tell_line(&line, message, reply);
                        }
                    }
                }))
            },
            |rt, _, sent| match sent {
                Ok(()) => Ok(Value::Undefined),
                Err(trouble) => Ok(told(rt, &trouble)),
            },
        );
    })
}

fn shown(rt: &mut Runtime, heard: Heard) -> bmux_js::JsResult<Value> {
    let all = match heard {
        Heard::Message(Message::Text(text)) => return Ok(rt.string_value(&text)),
        Heard::Message(Message::Binary(bytes)) => return rt.new_uint8_array_of(bytes),
        Heard::Message(Message::Ping(bytes)) => vec![9.into(), rt.new_uint8_array_of(bytes)?],
        Heard::Message(Message::Pong(_)) => vec![10.into()],
        Heard::Message(Message::Close(None)) => vec![8.into()],
        Heard::Message(Message::Close(Some(frame))) => {
            vec![
                8.into(),
                i32::from(frame.code).into(),
                rt.string_value(&frame.reason),
            ]
        }
        Heard::Violation(code, why) => vec![i32::from(code).into(), rt.string_value(&why)],
        Heard::End => return Ok(Value::Null),
    };
    Ok(Value::Object(rt.new_array(all)))
}
