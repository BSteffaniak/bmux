//! The functions of the host under `fetch`. `web-fetch.js` follows redirects and makes the
//! response.

use std::rc::Rc;

use bmux_js::{JsResult, Runtime, Value};
use switchy_http_wire::Response;

use super::files::Define;
use super::tls::warn_of_extra;
use super::{copied, text};
use crate::host::State;
use crate::machine::Failure;
use crate::machine::network::{Ask, Exchange, Head, Network, Trouble};
use crate::modules::denied;

/// What `causeOf` takes: `[kind, text, number]`.
pub(super) fn told(rt: &mut Runtime, trouble: &Trouble) -> Value {
    let mut all = vec![
        rt.string_value(trouble.kind),
        rt.string_value(&trouble.text),
    ];
    if let Some(number) = trouble.number {
        all.push(number.into());
    }
    Value::Object(rt.new_array(all))
}

/// The network, if there is room for what works for it.
pub(super) fn network(rt: &mut Runtime, state: &State) -> JsResult<Result<Rc<Network>, Failure>> {
    let network = state.machine.network(false);
    if let Ok(network) = &network {
        rt.want_room(network.held())?;
    }
    Ok(network)
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        // `(whether proxies are used)`: a handle for one request. When it is gone or closed, so
        // is the connection.
        define.now("request", |rt, state, args| {
            let with_proxies = matches!(args.first(), Some(Value::Bool(true)));
            let exchange = match state.machine.network(with_proxies) {
                Ok(network) => network.exchange(),
                Err(Failure::Denied(why)) => return Err(denied(rt, &why)),
                Err(Failure::System(error)) => {
                    let error = rt.new_error("Error", &error.to_string());
                    return Err(bmux_js::value::Throw::Value(error));
                }
            };
            warn_of_extra(rt, state)?;
            Ok(state.held.add(rt, Rc::new(exchange)))
        });
        define.now("close", |rt, state, args| {
            drop(state.held.take::<Exchange>(rt, args.first()));
            Ok(Value::Undefined)
        });
        define.now("reason", |rt, _, args| {
            let status = text(rt, args, 0)?.parse().unwrap_or(0);
            let is_status = (100..1000).contains(&status);
            let reason = is_status.then(|| Response::new(status).reason);
            let reason = reason.unwrap_or_default();
            Ok(rt.string_value(&reason))
        });
        // `(handle, method, url, headers, body)`, with a line for each name and each value:
        // `[status, name, value, ...]`.
        define.elsewhere(
            "open",
            |rt, state, args| {
                let ask = Ask {
                    method: text(rt, args, 1)?,
                    url: text(rt, args, 2)?,
                    headers: pairs(&text(rt, args, 3)?),
                    body: match args.get(4) {
                        None | Some(Value::Undefined) => Vec::new(),
                        body => copied(rt, body)?,
                    },
                };
                let exchange = state.held.get::<Exchange>(rt, args.first());
                Ok(network(rt, state)?.map(|network| {
                    move |reply| {
                        if let Some(exchange) = exchange {
                            network.open(&exchange, ask, reply);
                        }
                    }
                }))
            },
            |rt, _, head: Result<Head, Trouble>| {
                let head = match head {
                    Ok(head) => head,
                    Err(trouble) => return Ok(told(rt, &trouble)),
                };
                let mut all = vec![Value::from(u32::from(head.status))];
                for (name, value) in head.headers {
                    all.push(rt.string_value(&name));
                    all.push(rt.string_value(&value));
                }
                Ok(Value::Object(rt.new_array(all)))
            },
        );
        // `(handle)`: the next piece of the body, `null` at the end.
        define.elsewhere(
            "read",
            |rt, state, args| {
                let exchange = state.held.get::<Exchange>(rt, args.first());
                Ok(network(rt, state)?.map(|network| {
                    move |reply| {
                        if let Some(exchange) = exchange {
                            network.read(&exchange, reply);
                        }
                    }
                }))
            },
            |rt, _, piece: Result<Vec<u8>, Trouble>| match piece {
                Ok(piece) if piece.is_empty() => Ok(Value::Null),
                Ok(piece) => rt.new_uint8_array_of(piece),
                Err(trouble) => Ok(told(rt, &trouble)),
            },
        );
    })
}

/// The names and values that `lines` has in turn.
pub(super) fn pairs(lines: &str) -> Vec<(String, String)> {
    let mut lines = lines.split('\n');
    let mut all = Vec::new();
    while let (Some(name), Some(value)) = (lines.next(), lines.next()) {
        all.push((name.to_string(), value.to_string()));
    }
    all
}
