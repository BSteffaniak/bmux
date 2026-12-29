//! How the event loop calls the ports of `MessageChannel`.

use std::rc::Rc;

use bmux_js::{Gc, Runtime, Value};

use super::text;
use crate::host::State;

/// Defines the functions on `natives`.
pub fn define(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `(tell)`: a number for the others.
    let own = Rc::clone(state);
    rt.define_function(natives, "openPort", 1, move |rt, _, args| {
        let tell = args.first().cloned().unwrap_or_default();
        let tell = rt.root_table().root(tell);
        let id = own.works.number();
        own.works.last(rt, id, tell, |_| Ok(Value::Undefined));
        Ok(super::files::number_of(id))
    });
    // `(number)`: one more call of `tell`.
    let own = Rc::clone(state);
    rt.define_function(natives, "tellPort", 1, move |rt, _, args| {
        own.works.tell(number(rt, args)?);
        Ok(Value::Undefined)
    });
    // `(number, whether the program goes on for it)`
    let own = Rc::clone(state);
    rt.define_function(natives, "keepPort", 2, move |rt, _, args| {
        let keeps = matches!(args.get(1), Some(Value::Bool(true)));
        own.works.keep_lasting(number(rt, args)?, keeps);
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "closePort", 1, move |rt, _, args| {
        own.works.end_lasting(number(rt, args)?);
        Ok(Value::Undefined)
    });
}

fn number(rt: &mut Runtime, args: &[Value]) -> bmux_js::JsResult<u64> {
    match args.first() {
        Some(Value::Number(number)) => {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It was a `u64`.
            let number = *number as u64;
            Ok(number)
        }
        _ => Ok(text(rt, args, 0)?.parse().unwrap_or(u64::MAX)),
    }
}
