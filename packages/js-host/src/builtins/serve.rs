//! The functions of the host under `http`: its servers, and the answers its clients get.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use bmux_js::heap::StrUnits;
use bmux_js::host::Rooted;
use bmux_js::{JsResult, Runtime, Value};
use switchy_http_wire::{Headers, Limits, Version};

use super::files::{Define, bits, done, flag, given, number_of};
use super::sockets::{place, shown};
use super::{copied, text, tls};
use crate::held::Held;
use crate::host::State;
use crate::machine::exchange::{Event, Rules, Trouble};
use crate::machine::files::error_number;
use crate::machine::replies::{Follows, Replies, Reply};
use crate::machine::serve::{Ending, Freeing, Said, Secure, Server};
use crate::machine::tls::Side;

/// The most fields of a head. Node drops those beyond as many.
const MOST_FIELDS: usize = 2000;

/// `[bytes of a head, and milliseconds for a head, a request and between two; whether `Host` may be
/// missing]`, from `at` on.
fn rules(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Rules> {
    let mut time = |at| {
        let milliseconds = bits(rt, args, at)?;
        Ok(Duration::from_millis(milliseconds.into()))
    };
    let (head_time, request_time, idle_time) = (time(at + 1)?, time(at + 2)?, time(at + 3)?);
    Ok(Rules {
        limits: Limits {
            max_head_bytes: usize::try_from(bits(rt, args, at)?).unwrap_or(usize::MAX),
            max_headers: MOST_FIELDS,
            ..Limits::DEFAULT
        },
        head_time,
        request_time,
        idle_time,
        is_host_optional: flag(args, at + 4),
    })
}

/// `[side, whether the script chooses by name, milliseconds for a handshake]`, from `at` on, if
/// there is a side.
fn secure(rt: &mut Runtime, state: &State, args: &[Value], at: usize) -> JsResult<Option<Secure>> {
    let Some(side) = state.held.get::<std::sync::Arc<Side>>(rt, args.get(at)) else {
        return Ok(None);
    };
    Ok(Some(Secure {
        side: std::sync::Arc::clone(&side),
        asks: flag(args, at + 1),
        time: Duration::from_millis(bits(rt, args, at + 2)?.into()),
    }))
}

/// Bytes of a text whose characters are all bytes. Others become `?`, and never by chance the end
/// of a line.
fn narrow(rt: &mut Runtime, value: &Value) -> JsResult<Vec<u8>> {
    let string = rt.to_string(value)?;
    Ok(match rt.string_parts(string) {
        StrUnits::Latin1(bytes) => bytes.to_vec(),
        StrUnits::Utf16(units) => {
            let narrow = |unit: &u16| u8::try_from(*unit).unwrap_or(b'?');
            units.iter().map(narrow).collect()
        }
    })
}

/// A list of values that are made one after the other.
pub struct List<'a> {
    rt: &'a mut Runtime,
    all: Vec<Rooted>,
}

impl<'a> List<'a> {
    pub const fn new(rt: &'a mut Runtime) -> Self {
        Self {
            rt,
            all: Vec::new(),
        }
    }

    pub fn add(&mut self, value: Value) {
        self.all.push(self.rt.root_table().root(value));
    }

    pub fn add_bytes(&mut self, bytes: Vec<u8>) -> JsResult<()> {
        let bytes = self.rt.new_uint8_array_of(bytes)?;
        self.add(bytes);
        Ok(())
    }

    pub fn add_text(&mut self, text: &[u8]) {
        let text = self.rt.string_from_latin1(text);
        self.add(text);
    }

    fn add_headers(&mut self, headers: &Headers) {
        for (name, value) in headers.iter() {
            self.add_text(name.as_bytes());
            self.add_text(value);
        }
    }

    pub fn finish(self) -> Value {
        let list = self.all.iter().map(Rooted::value).collect();
        Value::Object(self.rt.new_array(list))
    }
}

/// What was said, as `[connection, kind, ...]`.
fn hear(
    rt: &mut Runtime,
    objects: &Held,
    server: &Server,
    (id, said): (u64, Said),
) -> JsResult<Value> {
    if let Said::Open(all, facts) = &said {
        let facts = match facts {
            None => Value::Undefined,
            Some(facts) => tls::shown(rt, facts)?,
        };
        let facts = rt.root_table().root(facts);
        let first = vec![number_of(id), Value::from(0_u32), facts.value()];
        return Ok(shown(rt, all.as_ref().map_or(&[], |all| all), first));
    }
    let mut list = List::new(rt);
    list.add(number_of(id));
    let kind: u32 = match &said {
        Said::Open(..) => 0,
        Said::Came(Event::Request(_)) => 1,
        Said::Came(Event::Body(_)) => 2,
        Said::Came(Event::End(_)) => 3,
        Said::Came(Event::Trouble(_)) => 4,
        Said::Came(Event::Left) => 5,
        Said::Sent => 6,
        Said::Closed(_) => 7,
        Said::Freed(..) => 8,
        Said::Hello(_) => 9,
        Said::Failed(_) => 10,
        Said::Shut => 11,
        Said::Room => 12,
    };
    list.add(kind.into());
    match said {
        Said::Open(..) | Said::Came(Event::Left) | Said::Sent | Said::Shut | Said::Room => {}
        Said::Came(Event::Request(head)) => {
            // `method, target, whether HTTP/1.1, whether a body follows, whether it may stay`,
            // and the fields.
            list.add_text(head.request.method.as_bytes());
            list.add_text(head.request.target.as_bytes());
            list.add(Value::Bool(head.request.version == Version::Http11));
            list.add(Value::Bool(head.has_body));
            list.add(Value::Bool(head.stays));
            list.add_headers(&head.request.headers);
        }
        Said::Came(Event::Body(piece)) => {
            let piece = list.rt.new_uint8_array_of(piece)?;
            list.add(piece);
        }
        Said::Freed(stream, session, rest) => {
            let socket = stream.map_or(Value::Undefined, |stream| {
                objects.add(list.rt, Rc::new(server.socket(stream)))
            });
            list.add(socket);
            let rest = list.rt.new_uint8_array_of(rest)?;
            list.add(rest);
            if let Some(session) = session {
                let session = objects.add(list.rt, Rc::new(RefCell::new(*session)));
                list.add(session);
            }
        }
        Said::Hello(name) => list.add_text(name.as_bytes()),
        // `[code, words]`, or the system's error.
        Said::Failed(error) => match tls::of(&error) {
            Some((code, words)) => {
                list.add_text(code.as_bytes());
                list.add_text(words.as_bytes());
            }
            None if error.kind() == std::io::ErrorKind::TimedOut => list.add_text(b"Late"),
            None if error.kind() == std::io::ErrorKind::UnexpectedEof => list.add_text(b"Gone"),
            None => list.add(Value::Number(error_number(&error).into())),
        },
        Said::Came(Event::End(trailers)) => list.add_headers(&trailers),
        Said::Came(Event::Trouble(trouble)) => {
            // `[name, status]`
            let name = match trouble {
                Trouble::Wire(error) => format!("{error:?}"),
                Trouble::Late => "Late".to_string(),
                Trouble::Gone => "Gone".to_string(),
            };
            list.add_text(name.as_bytes());
            list.add(u32::from(trouble.status()).into());
        }
        // The system's error, if there was one.
        Said::Closed(error) => {
            if let Some(error) = error {
                list.add(Value::Number(error_number(&error).into()));
            }
        }
    }
    Ok(list.finish())
}

/// The connection that the first two arguments name, if it is open, and its server.
fn line(
    rt: &mut Runtime,
    state: &State,
    args: &[Value],
) -> JsResult<Option<(Rc<Server>, std::sync::Arc<crate::machine::serve::Line>)>> {
    let id = bits(rt, args, 1)?.into();
    let server = state.held.get::<Server>(rt, args.first());
    Ok(server.and_then(|server| server.line(id).map(|line| (server, line))))
}

/// What the script sends at once, as bytes.
fn message(rt: &mut Runtime, args: &[Value], is_chunked: bool, ends: bool) -> JsResult<Vec<u8>> {
    let mut bytes = match args.get(2) {
        None | Some(Value::Undefined) => Vec::new(),
        Some(head) => narrow(rt, head)?,
    };
    let body = match args.get(3) {
        None | Some(Value::Undefined) => Vec::new(),
        Some(Value::String(_)) => text(rt, args, 3)?.into_bytes(),
        body => copied(rt, body)?,
    };
    if is_chunked {
        switchy_http_wire::encode_chunk(&body, &mut bytes);
        if ends {
            bytes.extend_from_slice(b"0\r\n");
            if let Some(trailers) = args
                .get(5)
                .filter(|value| !matches!(value, Value::Undefined))
            {
                bytes.extend(narrow(rt, trailers)?);
            }
            bytes.extend_from_slice(b"\r\n");
        }
    } else if bytes.is_empty() {
        bytes = body;
    } else {
        bytes.extend(body);
    }
    Ok(bytes)
}

/// A reply, as `[kind, ...]`.
fn reply(rt: &mut Runtime, reply: Reply) -> JsResult<Value> {
    let mut list = List::new(rt);
    match reply {
        // `status, reason, whether HTTP/1.1, what follows (0 another head, 1 a body, 2 a body and
        // maybe other answers, 3 no HTTP)`, and the fields.
        Reply::Head(head, follows) => {
            list.add(0_u32.into());
            list.add(u32::from(head.status).into());
            list.add_text(head.reason.as_bytes());
            list.add(Value::Bool(head.version == Version::Http11));
            let follows: u32 = match follows {
                Follows::Head => 0,
                Follows::Body { stays } => 1 + u32::from(stays),
                Follows::Other => 3,
            };
            list.add(follows.into());
            list.add_headers(&head.headers);
        }
        Reply::Body(piece) => {
            list.add(1_u32.into());
            let piece = list.rt.new_uint8_array_of(piece)?;
            list.add(piece);
        }
        Reply::End(trailers) => {
            list.add(2_u32.into());
            list.add_headers(&trailers);
        }
    }
    Ok(list.finish())
}

/// Defines what clients read answers with.
fn define_replies(define: &mut Define<'_>) {
    // `(bytes of a head)`: a handle.
    define.now("replies", |rt, state, args| {
        let limits = Limits {
            max_head_bytes: usize::try_from(bits(rt, args, 0)?).unwrap_or(usize::MAX),
            max_headers: MOST_FIELDS,
            ..Limits::DEFAULT
        };
        let replies = Rc::new(RefCell::new(Replies::new(limits)));
        Ok(state.held.add(rt, replies))
    });
    // `(handle, method)`: a request was sent.
    define.now("expect", |rt, state, args| {
        let method = text(rt, args, 1)?;
        if let Some(replies) = state.held.get::<RefCell<Replies>>(rt, args.first()) {
            replies.borrow_mut().expect(method);
        }
        Ok(Value::Undefined)
    });
    // `(handle, bytes, or undefined at the end)`
    define.now("take", |rt, state, args| {
        let bytes = match args.get(1) {
            None | Some(Value::Undefined) => None,
            bytes => Some(copied(rt, bytes)?),
        };
        if let Some(replies) = state.held.get::<RefCell<Replies>>(rt, args.first()) {
            let mut replies = replies.borrow_mut();
            match bytes {
                None => replies.end(),
                Some(bytes) => replies.take(&bytes),
            }
        }
        Ok(Value::Undefined)
    });
    // `(handle)`: what came next, the name of what is wrong with it, or undefined.
    define.now("nextReply", |rt, state, args| {
        let Some(replies) = state.held.get::<RefCell<Replies>>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let next = replies.borrow_mut().read();
        match next {
            Ok(None) => Ok(Value::Undefined),
            Ok(Some(next)) => reply(rt, next),
            Err(error) => Ok(rt.string_from_latin1(format!("{error:?}").as_bytes())),
        }
    });
    // `(handle)`: the bytes after what ended HTTP.
    define.now("restOfReplies", |rt, state, args| {
        let replies = state.held.get::<RefCell<Replies>>(rt, args.first());
        let rest = replies.map_or_else(Vec::new, |replies| replies.borrow_mut().rest());
        rt.new_uint8_array_of(rest)
    });
}

/// Defines what serves streams that the script has already.
fn define_streams(define: &mut Define<'_>) {
    // `(tell, ...rules)`: `[number, handle]`, as `serve` has them, of what takes such streams.
    define.now("serveStreams", |rt, state, args| {
        let tell = rt.root_table().root(given(args, 0));
        let rules = rules(rt, args, 1)?;
        let (id, signal) = state.works.signal();
        let server = state.machine.serve_streams(rules, signal);
        done(rt, state, server, |rt, state, server| {
            Ok(opened(rt, state, id, tell, server))
        })
    });
    // `(handle, ...rules)`: the number of a connection that the script feeds. What is sent there
    // comes back from `send`.
    define.now("takeStream", |rt, state, args| {
        let rules = rules(rt, args, 1)?;
        Ok(state
            .held
            .get::<Server>(rt, args.first())
            .map_or(Value::Undefined, |server| {
                server.set_rules(rules);
                number_of(server.take())
            }))
    });
    // `(handle, connection, bytes, or undefined at the end)`: whether more may come before it is
    // told that there is room.
    define.now("feed", |rt, state, args| {
        let Some((server, line)) = line(rt, state, args)? else {
            return Ok(Value::Bool(true));
        };
        let Some(feed) = line.feed() else {
            return Ok(Value::Bool(true));
        };
        let goes_on = match args.get(2) {
            None | Some(Value::Undefined) => {
                feed.end();
                true
            }
            bytes => {
                let bytes = copied(rt, bytes)?;
                rt.want_room(state.machine.unsent() + bytes.len())?;
                feed.add(bytes, server.held())
            }
        };
        Ok(Value::Bool(goes_on))
    });
}

/// Has `tell(undefined, said)` hear of all that `hear` lists: `[number, handle, address, port]`,
/// without the last two if it has none.
fn opened(rt: &mut Runtime, state: &State, id: u64, tell: Rooted, server: Server) -> Value {
    let address = server.address();
    let server = Rc::new(server);
    let (heard, objects) = (Rc::clone(&server), Rc::clone(&state.held));
    state.works.last(rt, id, tell, move |rt| {
        heard.next().map_or(Ok(Value::Undefined), |said| {
            hear(rt, &objects, &heard, said)
        })
    });
    let handle = state.held.add(rt, server);
    shown(rt, address.as_slice(), vec![number_of(id), handle])
}

pub fn define(define: &mut Define<'_>) {
    define_replies(define);
    define_streams(define);
    tls::define(define);
    // `(tell, ...place, ...rules, ...secure)`: see `opened`.
    define.now("serve", |rt, state, args| {
        let tell = rt.root_table().root(given(args, 0));
        let place = place(rt, state, args, 1)?;
        let rules = rules(rt, args, 5)?;
        let secure = secure(rt, state, args, 10)?;
        let (id, signal) = state.works.signal();
        let machine = &state.machine;
        let server =
            place.and_then(|(spot, options)| machine.serve(&spot, options, rules, secure, signal));
        done(rt, state, server, |rt, state, server| {
            Ok(opened(rt, state, id, tell, server))
        })
    });
    // `(handle, ...rules)`: for connections that come from now on.
    define.now("setRules", |rt, state, args| {
        let rules = rules(rt, args, 1)?;
        if let Some(server) = state.held.get::<Server>(rt, args.first()) {
            server.set_rules(rules);
        }
        Ok(Value::Undefined)
    });
    // `(handle, ...secure)`: the same.
    define.now("setSecure", |rt, state, args| {
        let secure = secure(rt, state, args, 1)?;
        if let (Some(server), Some(secure)) = (state.held.get::<Server>(rt, args.first()), secure) {
            server.set_secure(secure);
        }
        Ok(Value::Undefined)
    });
    // `(handle, connection, side or undefined)`: answers a client that asked for a name.
    define.now("chooseSide", |rt, state, args| {
        let side = state.held.get::<std::sync::Arc<Side>>(rt, args.get(2));
        if let Some((_, line)) = line(rt, state, args)? {
            line.choose(side.map(|side| std::sync::Arc::clone(&side)));
        }
        Ok(Value::Undefined)
    });
    // `(handle)`: no more connections. Those that are open stay.
    define.now("closeDoor", |rt, state, args| {
        if let Some(server) = state.held.get::<Server>(rt, args.first()) {
            server.close();
        }
        Ok(Value::Undefined)
    });
    // `(handle, connection, head or undefined, body or undefined, how, trailers or undefined)`, where
    // `how` adds up: 1 the body is a chunk, 2 the answer is complete, 4 another may follow, 8 it is
    // to be told when all is sent. Returns the bytes if the connection is a stream of the script's
    // own, which then writes them.
    define.now("send", |rt, state, args| {
        let how = bits(rt, args, 4)?;
        let bytes = message(rt, args, how & 1 != 0, how & 2 != 0)?;
        let Some((server, line)) = line(rt, state, args)? else {
            return Ok(Value::Undefined);
        };
        rt.want_room(state.machine.unsent() + bytes.len())?;
        let own = if line.feed().is_some() {
            rt.new_uint8_array_of(bytes)?
        } else {
            line.write(bytes, server.held(), how & 8 != 0);
            Value::Undefined
        };
        if how & 2 != 0 {
            line.answered(how & 4 != 0);
        }
        Ok(own)
    });
    // `(handle, connection)`: asks for the next piece of the body.
    define.now("wantBody", |rt, state, args| {
        if let Some((_, line)) = line(rt, state, args)? {
            line.read();
        }
        Ok(Value::Undefined)
    });
    // `(handle, connection, whether with all that came)`: asks for the connection itself, after what
    // was sent.
    define.now("free", |rt, state, args| {
        let what = if flag(args, 2) {
            Freeing::All
        } else {
            Freeing::Rest
        };
        if let Some((_, line)) = line(rt, state, args)? {
            line.free(what);
        }
        Ok(Value::Undefined)
    });
    // `(handle, connection, 0 if it is idle, 1 when all is sent, 2 at once)`
    define.now("hangUp", |rt, state, args| {
        let ending = match bits(rt, args, 2)? {
            0 => Ending::Idle,
            1 => Ending::Sent,
            _ => Ending::Now,
        };
        if let Some((_, line)) = line(rt, state, args)? {
            line.end(ending);
        }
        Ok(Value::Undefined)
    });
}
