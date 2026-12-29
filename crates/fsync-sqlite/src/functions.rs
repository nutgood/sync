//! One set of scalar functions for native and browser schemas. The two
//! SQLite builds enable different optional functions. A schema or view that
//! uses one of them must open on every device, so supply the missing half.
use crate::Result;
use rusqlite::{
    Connection,
    functions::{Context, FunctionFlags},
    types::ValueRef,
};

/// Optional functions guaranteed on every target, with their argument counts.
#[cfg(test)]
pub(crate) const PORTABLE: &[(&str, i32)] = &[
    ("acos", 1),
    ("acosh", 1),
    ("asin", 1),
    ("asinh", 1),
    ("atan", 1),
    ("atan2", 2),
    ("atanh", 1),
    ("ceil", 1),
    ("ceiling", 1),
    ("cos", 1),
    ("cosh", 1),
    ("degrees", 1),
    ("exp", 1),
    ("floor", 1),
    ("ln", 1),
    ("log", 1),
    ("log", 2),
    ("log10", 1),
    ("log2", 1),
    ("mod", 2),
    ("pi", 0),
    ("pow", 2),
    ("power", 2),
    ("radians", 1),
    ("sin", 1),
    ("sinh", 1),
    ("soundex", 1),
    ("sqrt", 1),
    ("tan", 1),
    ("tanh", 1),
    ("trunc", 1),
];

// Deterministic and innocuous, like the built-in versions. Otherwise a
// CHECK, an index or a generated column could not call them.
fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS
}

enum Number {
    Integer(i64),
    Real(f64),
}
impl Number {
    fn real(self) -> f64 {
        match self {
            Self::Integer(n) => n as f64,
            Self::Real(x) => x,
        }
    }
}

/// The conversion of sqlite3_value_numeric_type. Text counts only when
/// all of it is a number. A BLOB never does.
fn number(ctx: &Context<'_>, index: usize) -> Option<Number> {
    let text = match ctx.get_raw(index) {
        ValueRef::Integer(n) => return Some(Number::Integer(n)),
        ValueRef::Real(x) => return Some(Number::Real(x)),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?,
        _ => return None,
    };
    let text = text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if let Ok(n) = text.parse() {
        return Some(Number::Integer(n));
    }
    // Rust also accepts names such as "inf", which SQLite does not.
    text.bytes()
        .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        .then(|| text.parse().ok().map(Number::Real))?
}

type Unary = fn(f64) -> f64;

fn log(x: f64, by: Unary) -> Option<f64> {
    (x > 0.0).then(|| by(x))
}

/// Both builds have their own idea of a logarithm to any base. SQLite 3.55
/// began to accept a base below one and rejects text such as "8x". Replace
/// it on every target, so that no replica stores a row another one refuses.
fn register_log(db: &Connection) -> Result<()> {
    db.create_scalar_function("log", 2, flags(), |ctx| {
        Ok(number(ctx, 0).zip(number(ctx, 1)).and_then(|(base, x)| {
            let base = log(base.real(), f64::ln).filter(|b| *b > 0.0)?;
            Some(log(x.real(), f64::ln)? / base)
        }))
    })?;
    Ok(())
}

/// The bundled browser build has the math functions and lacks soundex.
#[cfg(target_arch = "wasm32")]
pub(crate) fn register(db: &Connection) -> Result<()> {
    register_log(db)?;
    soundex::register(db)
}

/// The bundled native build has soundex and lacks the math functions.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn register(db: &Connection) -> Result<()> {
    register_log(db)?;
    math::register(db)
}

#[cfg(not(target_arch = "wasm32"))]
mod math {
    use super::*;
    use rusqlite::types::Value;
    use std::f64::consts::PI;

    type Binary = fn(f64, f64) -> f64;

    // SQLite stores a NaN result as NULL, exactly like the C versions.
    pub(super) fn register(db: &Connection) -> Result<()> {
        db.create_scalar_function("pi", 0, flags(), |_| Ok(PI))?;
        let rounding: [(&str, Unary); 4] = [
            ("ceil", f64::ceil),
            ("ceiling", f64::ceil),
            ("floor", f64::floor),
            ("trunc", f64::trunc),
        ];
        for (name, f) in rounding {
            db.create_scalar_function(name, 1, flags(), move |ctx| {
                Ok(number(ctx, 0).map(|n| match n {
                    Number::Integer(n) => Value::Integer(n),
                    Number::Real(x) => Value::Real(f(x)),
                }))
            })?;
        }
        let unary: [(&str, Unary); 16] = [
            ("acos", f64::acos),
            ("acosh", f64::acosh),
            ("asin", f64::asin),
            ("asinh", f64::asinh),
            ("atan", f64::atan),
            ("atanh", f64::atanh),
            ("cos", f64::cos),
            ("cosh", f64::cosh),
            ("degrees", |x| x * (180.0 / PI)),
            ("exp", f64::exp),
            ("radians", |x| x * (PI / 180.0)),
            ("sin", f64::sin),
            ("sinh", f64::sinh),
            ("sqrt", f64::sqrt),
            ("tan", f64::tan),
            ("tanh", f64::tanh),
        ];
        for (name, f) in unary {
            db.create_scalar_function(name, 1, flags(), move |ctx| {
                Ok(number(ctx, 0).map(|n| f(n.real())))
            })?;
        }
        let logs: [(&str, Unary); 4] = [
            ("ln", f64::ln),
            ("log", f64::log10),
            ("log10", f64::log10),
            ("log2", f64::log2),
        ];
        for (name, f) in logs {
            db.create_scalar_function(name, 1, flags(), move |ctx| {
                Ok(number(ctx, 0).and_then(|n| log(n.real(), f)))
            })?;
        }
        let binary: [(&str, Binary); 4] = [
            ("atan2", |y, x| y.atan2(x)),
            ("mod", |x, y| x % y),
            ("pow", |x, y| x.powf(y)),
            ("power", |x, y| x.powf(y)),
        ];
        for (name, f) in binary {
            db.create_scalar_function(name, 2, flags(), move |ctx| {
                Ok(number(ctx, 0)
                    .zip(number(ctx, 1))
                    .map(|(a, b)| f(a.real(), b.real())))
            })?;
        }
        Ok(())
    }
}

// Also compiled for native tests, to compare it with the C original.
#[cfg(any(target_arch = "wasm32", test))]
mod soundex {
    use super::*;

    #[cfg(target_arch = "wasm32")]
    pub(super) fn register(db: &Connection) -> Result<()> {
        db.create_scalar_function("soundex", 1, flags(), |ctx| {
            Ok(encode(letters(ctx.get_raw(0))))
        })?;
        Ok(())
    }

    /// The part of a value's text form that matters. The only letters in a
    /// number are those of an exponent or of infinity. SQLite writes up to
    /// 17 digits before it uses an exponent.
    pub(super) fn letters(value: ValueRef<'_>) -> &[u8] {
        match value {
            ValueRef::Text(s) | ValueRef::Blob(s) => s,
            ValueRef::Real(x) if x.is_infinite() => b"Inf",
            ValueRef::Real(x) if x != 0.0 && !(1e-4..1e17).contains(&x.abs()) => b"e",
            _ => b"",
        }
    }

    /// Follows soundexFunc in SQLite, including its reset at each vowel.
    pub(super) fn encode(text: &[u8]) -> String {
        let code = |b: u8| match (b & 0x7f).to_ascii_uppercase() {
            b'B' | b'F' | b'P' | b'V' => b'1',
            b'C' | b'G' | b'J' | b'K' | b'Q' | b'S' | b'X' | b'Z' => b'2',
            b'D' | b'T' => b'3',
            b'L' => b'4',
            b'M' | b'N' => b'5',
            b'R' => b'6',
            _ => 0,
        };
        // A C string ends at the first NUL.
        let text = text.split(|&b| b == 0).next().unwrap_or_default();
        let Some(start) = text.iter().position(u8::is_ascii_alphabetic) else {
            return "?000".into();
        };
        let mut result = String::from(char::from(text[start].to_ascii_uppercase()));
        let mut last = code(text[start]);
        for &b in &text[start..] {
            if result.len() == 4 {
                break;
            }
            let next = code(b);
            if next != 0 && next != last {
                result.push(char::from(next));
            }
            last = next;
        }
        while result.len() < 4 {
            result.push('0');
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Schema, Value, sql::Engine};

    fn eval(db: &Engine, sql: &str) -> Value {
        db.one(&format!("SELECT {sql}"), [], true).unwrap().rows[0][0].clone()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn schemas_can_use_the_same_functions_on_every_target() {
        for (name, args) in PORTABLE {
            let args = vec!["x"; *args as usize].join(",");
            // Each context requires a deterministic, trusted function.
            Schema::new(format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, x,
                   y GENERATED ALWAYS AS ({name}({args})) STORED,
                   CHECK({name}({args}) IS NOT 'never'));
                 CREATE INDEX i ON t({name}({args}), x);
                 CREATE VIEW v AS SELECT {name}({args}) FROM t;"
            ))
            .inspect()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn optional_functions_return_the_same_values_on_every_target() {
        let db = Engine::new("").unwrap();
        for (sql, expected) in [
            ("sqrt(9)", Value::Real(3.0)),
            ("sqrt(-1)", Value::Null),
            ("sqrt(' 6.25 ')", Value::Real(2.5)),
            ("sqrt('4x')", Value::Null),
            ("sqrt('inf')", Value::Null),
            ("sqrt(x'34')", Value::Null),
            ("sqrt(NULL)", Value::Null),
            ("floor(-1.5)", Value::Real(-2.0)),
            ("floor(7)", Value::Integer(7)),
            ("floor('7')", Value::Integer(7)),
            ("ceil(1.2)", Value::Real(2.0)),
            ("ceiling(-1.2)", Value::Real(-1.0)),
            ("trunc(-1.8)", Value::Real(-1.0)),
            ("mod(7,-4)", Value::Real(3.0)),
            ("mod(7,0)", Value::Null),
            ("pow(2,10)", Value::Real(1024.0)),
            ("power(2,NULL)", Value::Null),
            ("log(1000)", Value::Real(3.0)),
            ("log10(0)", Value::Null),
            ("log2(8)", Value::Real(3.0)),
            ("log(2,8)", Value::Real(3.0)),
            ("log(1,8)", Value::Null),
            ("log(0.5,8)", Value::Null),
            ("log(2,-8)", Value::Null),
            ("log(2,'8')", Value::Real(3.0)),
            ("log(2,'8x')", Value::Null),
            ("log(2,x'38')", Value::Null),
            ("ln(1)", Value::Real(0.0)),
            ("exp(0)", Value::Real(1.0)),
            ("degrees(pi())", Value::Real(180.0)),
            ("radians(180)=pi()", Value::Integer(1)),
            ("atan2(0,1)", Value::Real(0.0)),
            ("acos(2)", Value::Null),
            ("cos(0)", Value::Real(1.0)),
            ("soundex('Tymczak')", Value::Text("T522".into())),
            ("soundex('  robert')", Value::Text("R163".into())),
            ("soundex(12)", Value::Text("?000".into())),
            ("soundex(NULL)", Value::Text("?000".into())),
            ("soundex(1e20)", Value::Text("E000".into())),
            ("soundex(-1e-5)", Value::Text("E000".into())),
            ("soundex(1e16)", Value::Text("?000".into())),
            ("soundex(-9e999)", Value::Text("I510".into())),
            ("soundex(x'6162')", Value::Text("A100".into())),
        ] {
            assert_eq!(eval(&db, sql), expected, "{sql}");
        }
        for x in REALS {
            for x in [*x, -x] {
                let result = db.one("SELECT soundex(?1)=soundex(CAST(?1 AS TEXT))", [x], true);
                assert_eq!(result.unwrap().rows, [[Value::Integer(1)]], "{x:e}");
            }
        }
    }

    // Both sides of each boundary between plain digits and an exponent.
    const REALS: &[f64] = &[
        0.0,
        f64::from_bits(1),
        9.999_999_999_999_999e-5,
        1e-4,
        1.5,
        1e15,
        1e16,
        99_999_999_999_999_984.0,
        1e17,
        9_223_372_036_854_775_808.0,
        1e300,
        f64::MAX,
        f64::INFINITY,
    ];

    /// Listed in docs/impl/portability.md. Once a dependency update removes
    /// one of these differences, also remove it there.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn documented_differences_between_the_two_sqlite_versions() {
        let db = Engine::new("").unwrap();
        let browser = cfg!(target_arch = "wasm32");
        let text = |s: &str| Value::Text(s.into());
        for (sql, native, web) in [
            ("substr(x'',1)", Value::Blob(vec![]), Value::Null),
            (
                "CAST('Inf' AS REAL)",
                Value::Real(f64::INFINITY),
                Value::Real(0.0),
            ),
            (
                "round(0.49999999999999994)",
                Value::Real(0.0),
                Value::Real(1.0),
            ),
            ("printf('%.2g',26500.0)", text("2.7e+04"), text("2.6e+04")),
            (
                "date('2023-02-31','start of day')",
                text("2023-03-03"),
                text("2023-02-31"),
            ),
            (
                "date('2024-01-31','+1 month','weekday 0','floor')",
                text("2024-03-03"),
                text("2024-03-01"),
            ),
            (
                "datetime('2024-01-01','+24:00')",
                text("2024-01-02 00:00:00"),
                text("2024-01-01 00:00:00"),
            ),
            ("strftime('%Y','-0100-01-01')", text("-0100"), text("-100")),
        ] {
            let expected = if browser { web } else { native };
            assert_eq!(eval(&db, sql), expected, "{sql}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn browser_soundex_matches_the_native_original() {
        let db = Engine::new("").unwrap();
        for word in [
            "",
            "a",
            "Ashcraft",
            "Tymczak",
            "Pfister",
            "Honeyman",
            "bbbb",
            "b b",
            "1b2c3d",
            "sch\u{f6}n",
            "\u{e9}t\u{e9}",
            "Lloyd",
            "ZZ-top",
            "abcdefghij",
            "O'Hara",
        ] {
            assert_eq!(
                db.one("SELECT soundex(?)", [word], true).unwrap().rows[0][0],
                Value::Text(soundex::encode(word.as_bytes())),
                "{word}"
            );
        }
        for x in REALS {
            for x in [*x, -x] {
                assert_eq!(
                    db.one("SELECT soundex(?)", [x], true).unwrap().rows[0][0],
                    Value::Text(soundex::encode(soundex::letters(ValueRef::Real(x)))),
                    "{x:e}"
                );
            }
        }
    }
}
