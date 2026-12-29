//! `Date`, with the clock and local time zone offset supplied by the host.

use super::{arg, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::string::JsStr;
use crate::value::{JsResult, Value};

const MS_PER_DAY: f64 = 86_400_000.0;

#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let dp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.date_prototype = dp;
    let d = make_ctor(rt, "Date", 7, date_ctor, dp);
    rt.intrinsics.date = d;
    rt.define_method(d, "now", 0, now);
    rt.define_method(d, "parse", 1, parse);
    rt.define_method(d, "UTC", 7, utc);
    let methods: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("getDate", 0, |rt, t, _, _| local_field(rt, t, Field::Date)),
        ("getDay", 0, |rt, t, _, _| local_field(rt, t, Field::Day)),
        ("getFullYear", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Year)
        }),
        ("getHours", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Hours)
        }),
        ("getMilliseconds", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Ms)
        }),
        ("getMinutes", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Minutes)
        }),
        ("getMonth", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Month)
        }),
        ("getSeconds", 0, |rt, t, _, _| {
            local_field(rt, t, Field::Seconds)
        }),
        ("getTime", 0, get_time),
        ("getTimezoneOffset", 0, get_timezone_offset),
        ("getUTCDate", 0, |rt, t, _, _| utc_field(rt, t, Field::Date)),
        ("getUTCDay", 0, |rt, t, _, _| utc_field(rt, t, Field::Day)),
        ("getUTCFullYear", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Year)
        }),
        ("getUTCHours", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Hours)
        }),
        ("getUTCMilliseconds", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Ms)
        }),
        ("getUTCMinutes", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Minutes)
        }),
        ("getUTCMonth", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Month)
        }),
        ("getUTCSeconds", 0, |rt, t, _, _| {
            utc_field(rt, t, Field::Seconds)
        }),
        ("getYear", 0, get_year),
        ("setDate", 1, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Date, true)
        }),
        ("setFullYear", 3, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Year, true)
        }),
        ("setHours", 4, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Hours, true)
        }),
        ("setMilliseconds", 1, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Ms, true)
        }),
        ("setMinutes", 3, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Minutes, true)
        }),
        ("setMonth", 2, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Month, true)
        }),
        ("setSeconds", 2, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Seconds, true)
        }),
        ("setTime", 1, set_time),
        ("setUTCDate", 1, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Date, false)
        }),
        ("setUTCFullYear", 3, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Year, false)
        }),
        ("setUTCHours", 4, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Hours, false)
        }),
        ("setUTCMilliseconds", 1, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Ms, false)
        }),
        ("setUTCMinutes", 3, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Minutes, false)
        }),
        ("setUTCMonth", 2, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Month, false)
        }),
        ("setUTCSeconds", 2, |rt, t, a, _| {
            set_fields(rt, t, a, Field::Seconds, false)
        }),
        ("setYear", 1, set_year),
        ("toDateString", 0, to_date_string),
        ("toISOString", 0, to_iso_string),
        ("toJSON", 1, to_json),
        ("toLocaleDateString", 0, to_date_string),
        ("toLocaleString", 0, to_string),
        ("toLocaleTimeString", 0, to_time_string),
        ("toString", 0, to_string),
        ("toTimeString", 0, to_time_string),
        ("toUTCString", 0, to_utc_string),
        ("valueOf", 0, get_time),
    ];
    for (n, l, f) in methods {
        rt.define_method(dp, n, *l, *f);
    }
    let k = rt.atoms.key_str("toUTCString");
    let f = rt.get(dp, k).unwrap_or_default();
    let gk = rt.atoms.key_str("toGMTString");
    rt.define_value(dp, gk, f, crate::shape::WRITABLE | CONFIGURABLE);
    let tp = rt.native_fn("[Symbol.toPrimitive]", 1, to_primitive, false);
    rt.define_value(
        dp,
        symbols::TO_PRIMITIVE.into(),
        Value::Object(tp),
        CONFIGURABLE,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Year,
    Month,
    Date,
    Hours,
    Minutes,
    Seconds,
    Ms,
    Day,
}

fn day(t: f64) -> f64 {
    (t / MS_PER_DAY).floor()
}

fn days_from_civil(y: f64, m: f64, d: f64) -> f64 {
    let y = if m <= 2.0 { y - 1.0 } else { y };
    let era = (y / 400.0).floor();
    let yoe = f64::mul_add(era, -400.0, y);
    let mp = (m + 9.0) % 12.0;
    let doy = (153.0f64.mul_add(mp, 2.0) / 5.0).floor() + d - 1.0;
    let doe = f64::mul_add(yoe, 365.0, (yoe / 4.0).floor()) - (yoe / 100.0).floor() + doy;
    f64::mul_add(era, 146_097.0, doe) - 719_468.0
}

fn civil_from_days(z: f64) -> (f64, f64, f64) {
    let z = z + 719_468.0;
    let era = (z / 146_097.0).floor();
    let doe = f64::mul_add(era, -146_097.0, z);
    let yoe = ((doe - (doe / 1460.0).floor() + (doe / 36524.0).floor()
        - (doe / 146_096.0).floor())
        / 365.0)
        .floor();
    let y = f64::mul_add(era, 400.0, yoe);
    let doy = doe - (365.0f64.mul_add(yoe, (yoe / 4.0).floor()) - (yoe / 100.0).floor());
    let mp = (5.0f64.mul_add(doy, 2.0) / 153.0).floor();
    let d = doy - (153.0f64.mul_add(mp, 2.0) / 5.0).floor() + 1.0;
    let m = if mp < 10.0 { mp + 3.0 } else { mp - 9.0 };
    (if m <= 2.0 { y + 1.0 } else { y }, m - 1.0, d)
}

fn field_of(t: f64, f: Field) -> f64 {
    let ms_in_day = t.rem_euclid(MS_PER_DAY) + 0.0;
    match f {
        Field::Year => civil_from_days(day(t)).0,
        Field::Month => civil_from_days(day(t)).1,
        Field::Date => civil_from_days(day(t)).2,
        Field::Hours => (ms_in_day / 3_600_000.0).floor(),
        Field::Minutes => (ms_in_day / 60_000.0).floor() % 60.0,
        Field::Seconds => (ms_in_day / 1000.0).floor() % 60.0,
        Field::Ms => ms_in_day % 1000.0,
        Field::Day => (day(t) + 4.0).rem_euclid(7.0),
    }
}

/// `MakeDay`.
fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !year.is_finite() || !month.is_finite() || !date.is_finite() {
        return f64::NAN;
    }
    let (y, m, dt) = (year.trunc(), month.trunc(), date.trunc());
    let ym = y + (m / 12.0).floor();
    if ym.abs() > 400_000.0 {
        return f64::NAN;
    }
    let mn = m.rem_euclid(12.0);
    days_from_civil(ym, mn + 1.0, 1.0) + dt - 1.0
}

/// `MakeTime`.
#[allow(clippy::suboptimal_flops)] // The specified rounding is that of separate operations.
fn make_time(h: f64, m: f64, s: f64, ms: f64) -> f64 {
    if !h.is_finite() || !m.is_finite() || !s.is_finite() || !ms.is_finite() {
        return f64::NAN;
    }
    // Separate multiplications and additions in this order, as specified (no fused
    // multiply-add: the rounding is observable).
    h.trunc() * 3_600_000.0 + m.trunc() * 60_000.0 + s.trunc() * 1000.0 + ms.trunc()
}

#[allow(clippy::suboptimal_flops)] // The specified rounding is that of separate operations.
const fn make_date(day: f64, time: f64) -> f64 {
    if !day.is_finite() || !time.is_finite() {
        return f64::NAN;
    }
    let tv = day * MS_PER_DAY + time;
    if tv.is_finite() { tv } else { f64::NAN }
}

/// `TimeClip`.
pub fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return f64::NAN;
    }
    t.trunc() + 0.0
}

fn local(rt: &Runtime, t: f64) -> f64 {
    t + rt.utc_offset_ms(t)
}

fn utc_of(rt: &Runtime, t: f64) -> f64 {
    t - rt.local_offset_ms(t)
}

fn this_time(rt: &mut Runtime, this: &Value) -> JsResult<f64> {
    if let Value::Object(g) = this
        && let ObjectKind::Date(t) = rt.heap.obj(*g).kind
    {
        return Ok(t);
    }
    rt.type_error("this is not a Date object.")
}

fn set_this_time(rt: &mut Runtime, this: &Value, t: f64) {
    if let Value::Object(g) = this
        && let ObjectKind::Date(v) = &mut rt.heap.obj_mut(*g).kind
    {
        *v = t;
    }
}

fn date_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        let t = (rt.clock)();
        return Ok(Value::string_in(format_full(rt, t), &mut rt.heap));
    };
    let tv = match args.len() {
        0 => time_clip((rt.clock)()),
        1 => {
            let v = &args[0];
            let tv = if let Value::Object(g) = v
                && let ObjectKind::Date(t) = rt.heap.obj(*g).kind
            {
                t
            } else {
                let p = rt.to_primitive(v, None)?;
                if let Value::String(s) = &p {
                    date_text(rt, *s)
                } else {
                    rt.to_number(&p)?
                }
            };
            time_clip(tv)
        }
        _ => {
            let fields = date_args(rt, args)?;
            time_clip(utc_of(rt, fields))
        }
    };
    let dp = rt.intrinsics.date_prototype;
    let proto = rt.proto_from_ctor(Some(nt), dp)?;
    Ok(Value::Object(
        rt.new_object_with(Some(proto), ObjectKind::Date(tv)),
    ))
}

fn date_args(rt: &mut Runtime, args: &[Value]) -> JsResult<f64> {
    let mut nums = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    for (i, a) in args.iter().take(7).enumerate() {
        nums[i] = rt.to_number(a)?;
    }
    let mut y = nums[0];
    if y.is_finite() {
        let yi = y.trunc();
        if (0.0..=99.0).contains(&yi) {
            y = 1900.0 + yi;
        }
    }
    Ok(make_date(
        make_day(y, nums[1], nums[2]),
        make_time(nums[3], nums[4], nums[5], nums[6]),
    ))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn now(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Number((rt.clock)().floor()))
}

fn utc(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = date_args(rt, args)?;
    Ok(Value::Number(time_clip(t)))
}

fn parse(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    Ok(Value::Number(date_text(rt, s)))
}

/// The time value of a date's text (`NaN` past any length a date has).
fn date_text(rt: &Runtime, s: JsStr) -> f64 {
    if s.len(&rt.heap) > 4096 {
        return f64::NAN;
    }
    parse_date(&s.to_rust_string(&rt.heap), rt)
}

fn parse_date(s: &str, rt: &Runtime) -> f64 {
    let s = s.trim();
    if let Some(t) = parse_iso(s, rt) {
        return time_clip(t);
    }
    parse_legacy(s).map_or(f64::NAN, time_clip)
}

#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn parse_iso(s: &str, rt: &Runtime) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    let num = |i: &mut usize, n: usize| -> Option<f64> {
        let part = s.get(*i..*i + n)?;
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *i += n;
        part.parse::<f64>().ok()
    };
    let year = match b.first()? {
        b'+' | b'-' => {
            let neg = b[0] == b'-';
            i = 1;
            let y = num(&mut i, 6)?;
            if neg && y == 0.0 {
                return None;
            }
            if neg { -y } else { y }
        }
        _ => num(&mut i, 4)?,
    };
    let mut month = 1.0;
    let mut dayv = 1.0;
    if b.get(i) == Some(&b'-') {
        i += 1;
        month = num(&mut i, 2)?;
        if b.get(i) == Some(&b'-') {
            i += 1;
            dayv = num(&mut i, 2)?;
        }
    }
    if !(1.0..=12.0).contains(&month) || !(1.0..=31.0).contains(&dayv) {
        return None;
    }
    let (mut h, mut mi, mut sec, mut ms) = (0.0, 0.0, 0.0, 0.0);
    let mut has_time = false;
    let mut offset: Option<f64> = None;
    if b.get(i) == Some(&b'T') {
        has_time = true;
        i += 1;
        h = num(&mut i, 2)?;
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        mi = num(&mut i, 2)?;
        if b.get(i) == Some(&b':') {
            i += 1;
            sec = num(&mut i, 2)?;
            if b.get(i) == Some(&b'.') {
                i += 1;
                let start = i;
                while b.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                if i == start {
                    return None;
                }
                let frac = &s[start..i.min(start + 3)];
                ms = frac.parse::<f64>().ok()?
                    * 10f64.powi(3 - i32::try_from(frac.len()).unwrap_or(3));
            }
        }
        if h > 24.0 || mi > 59.0 || sec > 59.0 || (h == 24.0 && (mi > 0.0 || sec > 0.0 || ms > 0.0))
        {
            return None;
        }
        match b.get(i) {
            Some(b'Z') => {
                offset = Some(0.0);
                i += 1;
            }
            Some(&c @ (b'+' | b'-')) => {
                i += 1;
                let oh = num(&mut i, 2)?;
                if b.get(i) != Some(&b':') {
                    return None;
                }
                i += 1;
                let om = num(&mut i, 2)?;
                let o = f64::mul_add(oh, 60.0, om) * 60_000.0;
                offset = Some(if c == b'+' { o } else { -o });
            }
            _ => {}
        }
    }
    if i != b.len() {
        return None;
    }
    let t = make_date(make_day(year, month - 1.0, dayv), make_time(h, mi, sec, ms));
    Some(match offset {
        Some(o) => t - o,
        None if has_time => utc_of(rt, t),
        None => t,
    })
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

fn parse_legacy(s: &str) -> Option<f64> {
    let s = s.split(" (").next()?;
    let parts: Vec<&str> = s.split([' ', ',']).filter(|p| !p.is_empty()).collect();
    let mut month = None;
    let mut nums = Vec::new();
    let mut time = (0.0, 0.0, 0.0);
    let mut offset = 0.0;
    for p in &parts {
        if let Some(m) = MONTHS.iter().position(|m| p.starts_with(m)) {
            #[allow(clippy::cast_precision_loss)]
            {
                month = Some(m as f64);
            }
        } else if p.contains(':') {
            let t: Vec<f64> = p.split(':').filter_map(|x| x.parse().ok()).collect();
            time = (
                *t.first()?,
                *t.get(1).unwrap_or(&0.0),
                *t.get(2).unwrap_or(&0.0),
            );
        } else if let Some(o) = p.strip_prefix("GMT") {
            if let Some(sign) = o.chars().next() {
                let v: f64 = o[1..].parse().ok()?;
                let o_ms = (v / 100.0).floor().mul_add(60.0, v % 100.0) * 60_000.0;
                offset = if sign == '-' { -o_ms } else { o_ms };
            }
        } else if let Ok(n) = p.parse::<f64>() {
            nums.push(n);
        }
    }
    let month = month?;
    let (d, y) = match nums.as_slice() {
        [d, y] => (*d, *y),
        _ => return None,
    };
    let (d, y) = if d > 31.0 { (y, d) } else { (d, y) };
    Some(
        make_date(
            make_day(y, month, d),
            make_time(time.0, time.1, time.2, 0.0),
        ) - offset,
    )
}

fn local_field(rt: &mut Runtime, this: &Value, f: Field) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(field_of(local(rt, t), f)))
}

fn utc_field(rt: &mut Runtime, this: &Value, f: Field) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(field_of(t, f)))
}

fn get_time(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Number(this_time(rt, this)?))
}

fn get_timezone_offset(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(-rt.utc_offset_ms(t) / 60_000.0 + 0.0))
}

fn get_year(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(field_of(local(rt, t), Field::Year) - 1900.0))
}

fn set_time(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    this_time(rt, this)?;
    let t = rt.to_number(&arg(args, 0))?;
    let v = time_clip(t);
    set_this_time(rt, this, v);
    Ok(Value::Number(v))
}

fn set_year(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    let y = rt.to_number(&arg(args, 0))?;
    let t = if t.is_nan() { 0.0 } else { local(rt, t) };
    if y.is_nan() {
        set_this_time(rt, this, f64::NAN);
        return Ok(Value::Number(f64::NAN));
    }
    let yi = y.trunc();
    let yyyy = if (0.0..=99.0).contains(&yi) {
        1900.0 + yi
    } else {
        y
    };
    let d = make_day(yyyy, field_of(t, Field::Month), field_of(t, Field::Date));
    let v = time_clip(utc_of(rt, make_date(d, t.rem_euclid(MS_PER_DAY))));
    set_this_time(rt, this, v);
    Ok(Value::Number(v))
}

fn set_fields(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    first: Field,
    is_local: bool,
) -> JsResult<Value> {
    let t0 = this_time(rt, this)?;
    let count = match first {
        Field::Hours => 4,
        Field::Year | Field::Minutes => 3,
        Field::Month | Field::Seconds => 2,
        _ => 1,
    };
    let mut nums = Vec::new();
    for i in 0..count.min(args.len().max(1)) {
        nums.push(rt.to_number(&arg(args, i))?);
    }
    let mut t = if is_local && !t0.is_nan() {
        local(rt, t0)
    } else {
        t0
    };
    if t.is_nan() {
        if first != Field::Year {
            return Ok(Value::Number(f64::NAN));
        }
        t = 0.0;
    }
    let get = |f: Field| field_of(t, f);
    let pick = |i: usize, f: Field| nums.get(i).copied().unwrap_or_else(|| get(f));
    let mut v = [
        get(Field::Year),
        get(Field::Month),
        get(Field::Date),
        get(Field::Hours),
        get(Field::Minutes),
        get(Field::Seconds),
        get(Field::Ms),
    ];
    let order = [
        Field::Year,
        Field::Month,
        Field::Date,
        Field::Hours,
        Field::Minutes,
        Field::Seconds,
        Field::Ms,
    ];
    let start = order.iter().position(|f| *f == first).unwrap_or(0);
    for k in 0..count {
        if start + k < 7 {
            v[start + k] = pick(k, order[start + k]);
        }
    }
    let nt = make_date(
        make_day(v[0], v[1], v[2]),
        make_time(v[3], v[4], v[5], v[6]),
    );
    let r = time_clip(if is_local { utc_of(rt, nt) } else { nt });
    set_this_time(rt, this, r);
    Ok(Value::Number(r))
}

fn year_string(y: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let y = y as i64;
    if y < 0 {
        format!("-{:04}", -y)
    } else {
        format!("{y:04}")
    }
}

fn date_part(t: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (dow, mon) = (
        field_of(t, Field::Day) as usize,
        field_of(t, Field::Month) as usize,
    );
    format!(
        "{} {} {:02} {}",
        DAYS[dow],
        MONTHS[mon],
        field_of(t, Field::Date),
        year_string(field_of(t, Field::Year))
    )
}

fn time_part(rt: &Runtime, t: f64) -> String {
    #[allow(clippy::cast_possible_truncation)] // Offsets are whole minutes within a day.
    let off = (rt.local_offset_ms(t) / 60_000.0) as i32;
    let sign = if off >= 0 { '+' } else { '-' };
    format!(
        "{:02}:{:02}:{:02} GMT{sign}{:02}{:02}",
        field_of(t, Field::Hours),
        field_of(t, Field::Minutes),
        field_of(t, Field::Seconds),
        off.abs() / 60,
        off.abs() % 60
    )
}

fn format_full(rt: &Runtime, tv: f64) -> String {
    if tv.is_nan() {
        return "Invalid Date".into();
    }
    let t = local(rt, tv);
    format!("{} {}", date_part(t), time_part(rt, t))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let tv = this_time(rt, this)?;
    Ok(Value::string_in(format_full(rt, tv), &mut rt.heap))
}

fn to_date_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let tv = this_time(rt, this)?;
    if tv.is_nan() {
        return Ok(Value::string_in("Invalid Date", &mut rt.heap));
    }
    Ok(Value::string_in(date_part(local(rt, tv)), &mut rt.heap))
}

fn to_time_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let tv = this_time(rt, this)?;
    if tv.is_nan() {
        return Ok(Value::string_in("Invalid Date", &mut rt.heap));
    }
    Ok(Value::string_in(time_part(rt, local(rt, tv)), &mut rt.heap))
}

fn to_utc_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::string_in("Invalid Date", &mut rt.heap));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (dow, mon) = (
        field_of(t, Field::Day) as usize,
        field_of(t, Field::Month) as usize,
    );
    Ok(Value::string_in(
        format!(
            "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
            DAYS[dow],
            field_of(t, Field::Date),
            MONTHS[mon],
            year_string(field_of(t, Field::Year)),
            field_of(t, Field::Hours),
            field_of(t, Field::Minutes),
            field_of(t, Field::Seconds)
        ),
        &mut rt.heap,
    ))
}

fn to_iso_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = this_time(rt, this)?;
    if !t.is_finite() {
        return rt.range_error("Invalid time value");
    }
    let y = field_of(t, Field::Year);
    #[allow(clippy::cast_possible_truncation)]
    let ys = if (0.0..=9999.0).contains(&y) {
        format!("{:04}", y as i64)
    } else if y < 0.0 {
        format!("-{:06}", -(y as i64))
    } else {
        format!("+{:06}", y as i64)
    };
    Ok(Value::string_in(
        format!(
            "{ys}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            field_of(t, Field::Month) + 1.0,
            field_of(t, Field::Date),
            field_of(t, Field::Hours),
            field_of(t, Field::Minutes),
            field_of(t, Field::Seconds),
            field_of(t, Field::Ms)
        ),
        &mut rt.heap,
    ))
}

fn to_json(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    let tv = rt.to_primitive(&Value::Object(o), Some("number"))?;
    if let Value::Number(n) = tv
        && !n.is_finite()
    {
        return Ok(Value::Null);
    }
    let k = rt.atoms.key_str("toISOString");
    rt.invoke(&Value::Object(o), k, &[])
}

fn to_primitive(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(o) = this else {
        return rt.type_error("Date.prototype[@@toPrimitive] called on non-object");
    };
    let hint = arg(args, 0);
    let order = match &hint {
        Value::String(s) if s.eq_str("string", &rt.heap) || s.eq_str("default", &rt.heap) => {
            [names::TO_STRING, names::VALUE_OF]
        }
        Value::String(s) if s.eq_str("number", &rt.heap) => [names::VALUE_OF, names::TO_STRING],
        _ => return rt.type_error("Invalid hint"),
    };
    for m in order {
        let f = rt.get(*o, m.into())?;
        if rt.is_callable(&f) {
            let r = rt.call(&f, this, &[])?;
            if !r.is_object() {
                return Ok(r);
            }
        }
    }
    rt.type_error("cannot convert object to primitive value")
}
