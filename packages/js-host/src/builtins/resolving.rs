//! The functions of the host under `dns`, which are among those under `net`.

use std::net::SocketAddr;
use std::time::Duration;

use bmux_js::host::Rooted;
use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, bits, done, then};
use super::text;
use crate::host::State;
use crate::machine::Failure;
use crate::machine::datagrams::{at, scoped};
use crate::machine::names::{Data, Part, Record};
use crate::machine::resolving::{Answer, Plan};
use crate::machine::tasks::{Reply, Task};

/// The most rounds. More only wait longer than anybody does.
const ROUNDS: u32 = 100;

/// `address port`, one a line.
fn servers(text: &str) -> Vec<SocketAddr> {
    let one = |line: &str| {
        let (address, port) = line.split_once(' ')?;
        Some(at(scoped(address)?, port.parse().ok()?))
    };
    text.lines().filter_map(one).collect()
}

/// An array of texts, after `first` if there is one.
fn list(rt: &mut Runtime, first: Option<Value>, texts: &[String]) -> Value {
    let texts: Vec<_> = texts
        .iter()
        .map(|text| {
            let text = rt.string_value(text);
            rt.root_table().root(text)
        })
        .collect();
    let all = first.into_iter().chain(texts.iter().map(Rooted::value));
    Value::Object(rt.new_array(all.collect()))
}

/// `[kind, ttl, ...what it says]`
fn shown(rt: &mut Runtime, record: Record) -> JsResult<Value> {
    use crate::machine::names::kind;
    let mut fields: Vec<Rooted> = Vec::new();
    let add = |rt: &mut Runtime, value: Value, fields: &mut Vec<Rooted>| {
        fields.push(rt.root_table().root(value));
    };
    let latin = |rt: &mut Runtime, bytes: &[u8]| {
        rt.string_value(
            &bytes
                .iter()
                .map(|byte| char::from(*byte))
                .collect::<String>(),
        )
    };
    let kind = match record.data {
        Data::Address(address) => {
            let shown = rt.string_value(&address.to_string());
            add(rt, shown, &mut fields);
            if address.is_ipv4() {
                kind::A
            } else {
                kind::AAAA
            }
        }
        Data::Name(kind, name) => {
            let name = rt.string_value(&name);
            add(rt, name, &mut fields);
            kind
        }
        Data::Several(kind, parts) => {
            for part in parts {
                let value = match part {
                    Part::Number(number) => Value::from(number),
                    Part::Text(text) => rt.string_value(&text),
                };
                add(rt, value, &mut fields);
            }
            kind
        }
        Data::Text(texts) => {
            for text in texts {
                let text = latin(rt, &text);
                add(rt, text, &mut fields);
            }
            kind::TXT
        }
        Data::Authority { flags, tag, value } => {
            add(rt, Value::from(u32::from(flags)), &mut fields);
            for text in [tag, value] {
                let text = latin(rt, &text);
                add(rt, text, &mut fields);
            }
            kind::CAA
        }
        Data::Certificate {
            usage,
            selector,
            matching,
            data,
        } => {
            for number in [usage, selector, matching] {
                add(rt, Value::from(u32::from(number)), &mut fields);
            }
            let data = rt.new_uint8_array_of(data)?;
            add(rt, data, &mut fields);
            kind::TLSA
        }
    };
    let head = [u32::from(kind), record.ttl].map(Value::from);
    let all = head
        .into_iter()
        .chain(fields.iter().map(Rooted::value))
        .collect();
    Ok(Value::Object(rt.new_array(all)))
}

pub fn define(define: &mut Define<'_>) {
    // `[seconds or 0, ...addresses]`: how long those have that the system asks, and who they are.
    define.now("nameServers", |rt, state, _| {
        let settings = state.machine.name_servers();
        done(rt, state, settings.map_err(Failure::from), |rt, _, all| {
            let time = Value::from(all.time.unwrap_or(0));
            Ok(list(rt, Some(time), &all.servers))
        })
    });
    // `(address)`: the names that the system's own list has for it, or `null`.
    define.later("listedNames", |rt, state, args| {
        let names = text(rt, args, 0)?.parse().map_or_else(
            |_| Ok(Task::ready(Ok(None))),
            |address| state.machine.listed_names(address),
        );
        then(names, |rt, _, names: Option<Vec<String>>| {
            Ok(names.map_or(Value::Null, |names| list(rt, None, &names)))
        })
    });
    // `(name, kind, servers, milliseconds, the most of them, rounds, own address, own address of
    // IPv6)`: the records, or the name of an error.
    define.elsewhere(
        "askNames",
        |rt, state, args| {
            let name = text(rt, args, 0)?;
            let kind = u16::try_from(bits(rt, args, 1)?).unwrap_or(0);
            let servers = servers(&text(rt, args, 2)?);
            let time = |value: u32| Duration::from_millis(value.into());
            let plan = Plan {
                servers,
                time: time(bits(rt, args, 3)?.max(1)),
                longest: time(bits(rt, args, 4)?),
                rounds: bits(rt, args, 5)?.min(ROUNDS),
                from: (
                    text(rt, args, 6)?
                        .parse()
                        .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
                    text(rt, args, 7)?
                        .parse()
                        .unwrap_or(std::net::Ipv6Addr::UNSPECIFIED),
                ),
            };
            let asking = state.machine.asking();
            Ok(
                asking
                    .map(|asking| move |reply: Reply<Answer>| asking.ask(plan, name, kind, reply)),
            )
        },
        |rt, _: &State, answer: Answer| {
            let records = match answer {
                Ok(records) => records,
                Err(why) => return Ok(rt.string_value(why.name())),
            };
            let mut all = Vec::new();
            for record in records {
                let record = shown(rt, record)?;
                all.push(rt.root_table().root(record));
            }
            let all = all.iter().map(Rooted::value).collect();
            Ok(Value::Object(rt.new_array(all)))
        },
    );
}
