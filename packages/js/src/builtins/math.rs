//! The `Math` object.

use super::arg;
use crate::atoms::symbols;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::value::{JsResult, Value};

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let m = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("Math");
    rt.define_value(g, k, Value::Object(m), WRITABLE | CONFIGURABLE);
    for (name, v) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        let k = rt.atoms.key_str(name);
        rt.define_value(m, k, Value::Number(v), 0);
    }
    let string_value = Value::string_in("Math", &mut rt.heap);
    rt.define_value(m, symbols::TO_STRING_TAG.into(), string_value, CONFIGURABLE);
    macro_rules! unary {
        ($($js:expr => $f:expr),* $(,)?) => {
            $(
                rt.define_method(m, $js, 1, |rt, _, args, _| {
                    let x = rt.to_number(&arg(args, 0))?;
                    let f: fn(f64) -> f64 = $f;
                    Ok(Value::Number(f(x)))
                });
            )*
        };
    }
    unary! {
        "abs" => f64::abs,
        "acos" => crate::math::acos,
        "acosh" => crate::math::acosh,
        "asin" => crate::math::asin,
        "asinh" => |x| if x == 0.0 { x } else { crate::math::asinh(x) },
        "atan" => crate::math::atan,
        "atanh" => crate::math::atanh,
        "cbrt" => crate::math::cbrt,
        "ceil" => f64::ceil,
        "cos" => crate::math::cos,
        "cosh" => crate::math::cosh,
        "exp" => crate::math::exp,
        "expm1" => crate::math::exp_m1,
        "floor" => f64::floor,
        "fround" => fround,
        "log" => crate::math::ln,
        "log1p" => crate::math::ln_1p,
        "log10" => crate::math::log10,
        "log2" => crate::math::log2,
        "round" => round,
        "sign" => |x| if x.is_nan() || x == 0.0 { x } else { x.signum() },
        "sin" => crate::math::sin,
        "sinh" => crate::math::sinh,
        "sqrt" => crate::math::sqrt,
        "tan" => crate::math::tan,
        "tanh" => crate::math::tanh,
        "trunc" => f64::trunc,
    }
    rt.define_method(m, "atan2", 2, |rt, _, args, _| {
        let y = rt.to_number(&arg(args, 0))?;
        let x = rt.to_number(&arg(args, 1))?;
        Ok(Value::Number(crate::math::atan2(y, x)))
    });
    rt.define_method(m, "clz32", 1, |rt, _, args, _| {
        let n = rt.to_uint32(&arg(args, 0))?;
        Ok(Value::from(n.leading_zeros()))
    });
    rt.define_method(m, "imul", 2, |rt, _, args, _| {
        let a = rt.to_uint32(&arg(args, 0))?;
        let b = rt.to_uint32(&arg(args, 1))?;
        Ok(Value::from(a.wrapping_mul(b).cast_signed()))
    });
    rt.define_method(m, "hypot", 2, hypot);
    rt.define_method(m, "max", 2, max);
    rt.define_method(m, "min", 2, min);
    rt.define_method(m, "pow", 2, |rt, _, args, _| {
        let x = rt.to_number(&arg(args, 0))?;
        let y = rt.to_number(&arg(args, 1))?;
        Ok(Value::Number(crate::runtime::js_pow(x, y)))
    });
    rt.define_method(m, "random", 0, random);
}

#[allow(clippy::cast_possible_truncation)] // `Math.fround` rounds to binary32 by definition.
fn fround(x: f64) -> f64 {
    f64::from(x as f32)
}

fn round(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    if x > 0.0 && x < 0.5 {
        return 0.0;
    }
    if (-0.5..0.0).contains(&x) {
        return -0.0;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

fn hypot(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let mut nums = Vec::with_capacity(args.len());
    for a in args {
        nums.push(rt.to_number(a)?);
    }
    if nums.iter().any(|n| n.is_infinite()) {
        return Ok(Value::Number(f64::INFINITY));
    }
    if nums.iter().any(|n| n.is_nan()) {
        return Ok(Value::Number(f64::NAN));
    }
    let max = nums.iter().fold(0.0f64, |m, n| m.max(n.abs()));
    if max == 0.0 {
        return Ok(Value::Number(0.0));
    }
    // Scaled sum with Kahan compensation.
    let mut sum = 0.0;
    let mut comp = 0.0;
    for n in nums {
        let r = n / max;
        let y = f64::mul_add(r, r, -comp);
        let t = sum + y;
        comp = (t - sum) - y;
        sum = t;
    }
    Ok(Value::Number(crate::math::sqrt(sum) * max))
}

fn max(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    // Each argument is converted in order, as the spec's list is built; comparing as they come
    // is the same result (comparisons run no script) without the list.
    let mut r = f64::NEG_INFINITY;
    for a in args {
        let n = rt.to_number(a)?;
        if n.is_nan() {
            r = f64::NAN;
        } else if !r.is_nan() && (n > r || (n == 0.0 && r == 0.0 && n.is_sign_positive())) {
            r = n;
        }
    }
    Ok(Value::Number(r))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn min(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    // As in `max`: converted in order, compared as they come.
    let mut r = f64::INFINITY;
    for a in args {
        let n = rt.to_number(a)?;
        if n.is_nan() {
            r = f64::NAN;
        } else if !r.is_nan() && (n < r || (n == 0.0 && r == 0.0 && n.is_sign_negative())) {
            r = n;
        }
    }
    Ok(Value::Number(r))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn random(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    // xorshift64*, from the seed the host set (see `Runtime::set_random_seed`).
    let mut x = rt.random_state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    rt.random_state = x;
    let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
    #[allow(clippy::cast_precision_loss)]
    Ok(Value::Number((r >> 11) as f64 / (1u64 << 53) as f64))
}
