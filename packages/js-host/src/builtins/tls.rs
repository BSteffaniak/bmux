//! The functions of the host under `tls`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::{JsResult, Runtime, Value};
use bmux_wipe::Wipe as _;
use rustls::{AlertDescription, Error, InvalidMessage, PeerIncompatible};

use super::files::{Define, bits, flag};
use super::serve::List;
use super::{copied, text};
use crate::host::State;
use crate::machine::tls::{Asking, Context, Facts, Proof, Session, Side, Step};
use crate::machine::trust;

/// The bytes that the argument `at` has, if there is one.
fn given(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<Vec<u8>>> {
    match args.get(at) {
        None | Some(Value::Undefined) => Ok(None),
        bytes => copied(rt, bytes).map(Some),
    }
}

/// The protocols of ALPN: each after a byte that tells its length.
fn protocols(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Vec<Vec<u8>>> {
    let bytes = given(rt, args, at)?.unwrap_or_default();
    let mut rest = bytes.as_slice();
    let mut all = Vec::new();
    while let Some((length, after)) = rest.split_first() {
        let Some((one, after)) = after.split_at_checked(usize::from(*length)) else {
            break;
        };
        all.push(one.to_vec());
        rest = after;
    }
    Ok(all)
}

/// `AnExample` as `AN_EXAMPLE`.
fn screaming(name: &str) -> String {
    let mut out = String::new();
    let mut before = false;
    for letter in name.chars() {
        if letter.is_ascii_uppercase() && before {
            out.push('_');
        }
        before = letter.is_ascii_lowercase();
        out.push(letter.to_ascii_uppercase());
    }
    out
}

/// What went wrong: a code, in Node's words where it is clear which they are, and an explanation.
fn told(error: &Error) -> (String, String) {
    if let Some(trouble) = trust::trouble(error) {
        return match trouble.kind {
            "certificate" => (trouble.text, String::new()),
            "plain" => ("ERR_SSL_HTTP_REQUEST".to_string(), trouble.text),
            _ => ("CERT_REJECTED".to_string(), trouble.text),
        };
    }
    let code = match error {
        Error::AlertReceived(alert) => {
            let name = screaming(&format!("{alert:?}"));
            // (Those that are as old as SSL have another name.)
            let kind = match alert {
                AlertDescription::CertificateRequired => "TLSV13_ALERT",
                AlertDescription::HandshakeFailure
                | AlertDescription::UnexpectedMessage
                | AlertDescription::BadRecordMac
                | AlertDescription::BadCertificate
                | AlertDescription::UnsupportedCertificate
                | AlertDescription::CertificateRevoked
                | AlertDescription::CertificateExpired
                | AlertDescription::CertificateUnknown
                | AlertDescription::IllegalParameter => "SSL/TLS_ALERT",
                _ => "TLSV1_ALERT",
            };
            format!("ERR_SSL_{kind}_{name}")
        }
        Error::InvalidMessage(
            InvalidMessage::InvalidContentType | InvalidMessage::UnknownProtocolVersion,
        ) => "ERR_SSL_WRONG_VERSION_NUMBER".to_string(),
        Error::InvalidMessage(InvalidMessage::MessageTooLarge) => {
            "ERR_SSL_PACKET_LENGTH_TOO_LONG".to_string()
        }
        Error::NoCertificatesPresented => "ERR_SSL_PEER_DID_NOT_RETURN_A_CERTIFICATE".to_string(),
        Error::NoApplicationProtocol => "ERR_SSL_NO_APPLICATION_PROTOCOL".to_string(),
        Error::PeerIncompatible(
            PeerIncompatible::Tls12NotOffered
            | PeerIncompatible::Tls12NotOfferedOrEnabled
            | PeerIncompatible::Tls13RequiredForQuic
            | PeerIncompatible::ServerDoesNotSupportTls12Or13
            | PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig
            | PeerIncompatible::SupportedVersionsExtensionRequired,
        ) => "ERR_SSL_UNSUPPORTED_PROTOCOL".to_string(),
        _ => "ERR_SSL_PROTOCOL_ERROR".to_string(),
    };
    (code, error.to_string())
}

/// The same for what a connection failed with, if TLS is why.
pub fn of(error: &std::io::Error) -> Option<(String, String)> {
    Some(told(error.get_ref()?.downcast_ref()?))
}

/// `[version, cipher, protocol or false, name or false, problem or undefined, ...certificates]`
pub fn shown(rt: &mut Runtime, facts: &Facts) -> JsResult<Value> {
    let mut list = List::new(rt);
    list.add_text(facts.version.as_bytes());
    list.add_text(facts.cipher.as_bytes());
    for text in [
        facts.protocol.as_deref(),
        facts.name.as_deref().map(str::as_bytes),
    ] {
        match text {
            None => list.add(Value::Bool(false)),
            Some(text) => list.add_text(text),
        }
    }
    match facts.problem {
        None => list.add(Value::Undefined),
        Some(problem) => list.add_text(problem.as_bytes()),
    }
    certificates(list, &facts.chain)
}

fn certificates(mut list: List<'_>, chain: &[Vec<u8>]) -> JsResult<Value> {
    for one in chain {
        list.add_bytes(one.clone())?;
    }
    Ok(list.finish())
}

/// `[to send or undefined, what was said or undefined, whether it ended, code, explanation]`
fn stepped(rt: &mut Runtime, step: Step) -> JsResult<Value> {
    let mut list = List::new(rt);
    for bytes in [step.sealed, step.opened] {
        if bytes.is_empty() {
            list.add(Value::Undefined);
        } else {
            list.add_bytes(bytes)?;
        }
    }
    list.add(Value::Bool(step.has_ended));
    if let Some(error) = step.error {
        let (code, words) = told(&error);
        list.add_text(code.as_bytes());
        list.add_text(words.as_bytes());
    }
    Ok(list.finish())
}

fn session(rt: &Runtime, state: &State, args: &[Value]) -> Option<Rc<RefCell<Session>>> {
    state.held.get(rt, args.first())
}

/// The error of a function that gives an object otherwise.
fn failed(rt: &mut Runtime, error: &Error) -> Value {
    rt.string_value(&told(error).1)
}

fn context(rt: &Runtime, state: &State, value: Option<&Value>) -> Option<Arc<Context>> {
    let context = state.held.get::<Arc<Context>>(rt, value)?;
    Some(Arc::clone(&context))
}

/// Warns once if the certificates that the user names besides the system's are no use, as Node.
pub fn warn_of_extra(rt: &mut Runtime, state: &State) -> JsResult<()> {
    if state.is_extra_told.replace(true) {
        return Ok(());
    }
    let Some(problem) = trust::extra_problem() else {
        return Ok(());
    };
    let process = rt.get_global("process")?;
    if matches!(process, Value::Object(_)) {
        let key = rt.key("emitWarning");
        let warn = rt.get_v(&process, key)?;
        let problem = rt.string_value(problem);
        rt.call(&warn, &process, &[problem])?;
    }
    Ok(())
}

fn define_configurations(define: &mut Define<'_>) {
    // `(trusted certificates or undefined, whether TLS 1.2, whether TLS 1.3, ...certificates and
    // their keys by turns)`: a handle, or the name of what is wrong.
    define.now("tlsContext", |rt, state, args| {
        let trusted = given(rt, args, 0)?;
        if trusted.is_none() {
            warn_of_extra(rt, state)?;
        }
        let mut own = Vec::new();
        for at in (3..args.len()).step_by(2) {
            let cert = given(rt, args, at)?.unwrap_or_default();
            own.push((cert, given(rt, args, at + 1)?.unwrap_or_default()));
        }
        let versions = [flag(args, 1), flag(args, 2)];
        let context = Context::new(&own, trusted.as_deref(), versions);
        for (_, key) in &mut own {
            key.wipe();
        }
        Ok(match context {
            Ok(context) => state.held.add(rt, Rc::new(Arc::new(context))),
            Err(unusable) => rt.string_value(&format!("{unusable:?}")),
        })
    });
    // `(context, 0 clients prove nothing, 1 the script is told, 2 they have to, protocols, the usual
    // context of the server, ...names and their contexts by turns)`: how a server speaks, or an
    // explanation.
    define.now("tlsSide", |rt, state, args| {
        let proof = match bits(rt, args, 1)? {
            0 => Proof::None,
            1 => Proof::Told,
            _ => Proof::Needed,
        };
        let protocols = protocols(rt, args, 2)?;
        let (Some(own), Some(server)) = (
            context(rt, state, args.first()),
            context(rt, state, args.get(3)),
        ) else {
            return Ok(Value::Undefined);
        };
        let make = |own: &Arc<Context>| Side::new(own, &server, protocols.clone(), proof);
        let mut others = Vec::new();
        for at in (4..args.len()).step_by(2) {
            if let Some(context) = context(rt, state, args.get(at + 1)) {
                match make(&context) {
                    Ok(side) => {
                        others.push((text(rt, args, at)?.to_ascii_lowercase(), Arc::new(side)));
                    }
                    Err(error) => return Ok(failed(rt, &error)),
                }
            }
        }
        Ok(match make(&own) {
            Ok(side) => state.held.add(rt, Rc::new(Arc::new(side.with(others)))),
            Err(error) => failed(rt, &error),
        })
    });
}

pub fn define(define: &mut Define<'_>) {
    define_configurations(define);
    // `(context, host, whether to tell its name, whether to look for it in the certificate, whether
    // that has to be good, protocols)`: the client's side of a connection, or an explanation.
    define.now("tlsClient", |rt, state, args| {
        let asking = Asking {
            host: text(rt, args, 1)?,
            tells_name: flag(args, 2),
            checks_name: flag(args, 3),
            is_needed: flag(args, 4),
            protocols: protocols(rt, args, 5)?,
        };
        let Some(context) = context(rt, state, args.first()) else {
            return Ok(Value::Undefined);
        };
        Ok(match Session::client(&context, asking) {
            Ok(session) => state.held.add(rt, Rc::new(RefCell::new(session))),
            Err(error) => failed(rt, &error),
        })
    });
    // `()`: the server's.
    define.now("tlsServer", |rt, state, _| {
        let session = Rc::new(RefCell::new(Session::server()));
        Ok(state.held.add(rt, session))
    });
    // `(session, bytes that came or undefined, bytes to say or undefined, whether they are the last)`
    define.now("tlsStep", |rt, state, args| {
        let came = given(rt, args, 1)?.unwrap_or_default();
        let plain = given(rt, args, 2)?.unwrap_or_default();
        let step = session(rt, state, args).map_or_else(Step::default, |session| {
            session.borrow_mut().step(&came, &plain, flag(args, 3))
        });
        stepped(rt, step)
    });
    // `(session, side)`: goes on with a client that waits.
    define.now("tlsGo", |rt, state, args| {
        let side = state.held.get::<Arc<Side>>(rt, args.get(1));
        let step = match (session(rt, state, args), side) {
            (Some(session), Some(side)) => session.borrow_mut().go(&side),
            _ => Step::default(),
        };
        stepped(rt, step)
    });
    // `(session)`: whether the handshake is done; or the name a client asks for that waits, null if
    // it asks for none.
    define.now("tlsState", |rt, state, args| {
        let Some(session) = session(rt, state, args) else {
            return Ok(Value::Bool(false));
        };
        let session = session.borrow();
        Ok(match session.waits() {
            None => Value::Bool(session.is_on()),
            Some(name) if name.is_empty() => Value::Null,
            Some(name) => rt.string_value(&name),
        })
    });
    // `(session)`: what `shown` lists.
    define.now("tlsFacts", |rt, state, args| {
        let facts = session(rt, state, args).and_then(|session| session.borrow().facts());
        facts.map_or(Ok(Value::Undefined), |facts| shown(rt, &facts))
    });
    // `(session)`: the certificates of a server that were refused.
    define.now("tlsChain", |rt, state, args| {
        let chain = session(rt, state, args).map(|session| session.borrow().chain());
        certificates(List::new(rt), &chain.unwrap_or_default())
    });
}
