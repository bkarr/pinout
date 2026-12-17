//! Expression text: parsing never panics, printing round-trips, and
//! evaluation agrees with a reference evaluator on `i128`.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pinout_core::vars::expr::{ArithError, Expr, Func, Op};

const VARS: [i64; 4] = [0, -1, i64::MAX, i64::MIN];

fn var(name: &str) -> i64 {
    let i = name
        .bytes()
        .fold(0usize, |a, b| a.wrapping_add(usize::from(b)));
    VARS[i % VARS.len()]
}

fn reference(e: &Expr) -> Result<i64, ArithError> {
    let fit = |v: i128| i64::try_from(v).map_err(|_| ArithError::Overflow);
    Ok(match e {
        Expr::Int(i) => *i,
        Expr::Ref(p) => var(&p.root),
        Expr::Neg(e) => fit(-i128::from(reference(e)?))?,
        Expr::Bin(op, a, b) => {
            let (x, y) = (i128::from(reference(a)?), i128::from(reference(b)?));
            match op {
                Op::Add => fit(x + y)?,
                Op::Sub => fit(x - y)?,
                Op::Mul => fit(x * y)?,
                Op::Div | Op::Rem if y == 0 => return Err(ArithError::DivisionByZero),
                Op::Div => fit(x / y)?,
                Op::Rem => {
                    // i64::MIN % -1 overflows, like the division.
                    fit(x / y)?;
                    fit(x % y)?
                }
            }
        }
        Expr::Call(f, a, b) => {
            let (x, y) = (reference(a)?, reference(b)?);
            match f {
                Func::Min => x.min(y),
                Func::Max => x.max(y),
            }
        }
    })
}

fuzz_target!(|text: &str| {
    let Ok(e) = Expr::parse(text) else { return };
    let again = Expr::parse(&e.to_string()).expect("printed expression parses");
    assert_eq!(again, e);
    let got = e.eval::<ArithError>(&mut |p| Ok(var(&p.root)));
    assert_eq!(got, reference(&e), "{e}");
});
