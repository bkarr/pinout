//! Integer expressions (spec §4.7): `+ - * / %`, unary minus, parentheses,
//! `${refs}`, `min(a, b)` and `max(a, b)`. Arithmetic is checked `i64`.

use std::fmt;

use super::template::{RefPath, parse_path};

/// A binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`, truncating toward zero
    Div,
    /// `%`, sign of the dividend
    Rem,
}

/// A two-argument function (NS-2c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Func {
    /// `min(a, b)`
    Min,
    /// `max(a, b)`
    Max,
}

/// A parsed expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// Integer literal (never negative as parsed).
    Int(i64),
    /// `${path}`
    Ref(RefPath),
    /// `-e`
    Neg(Box<Expr>),
    /// `a op b`
    Bin(Op, Box<Expr>, Box<Expr>),
    /// `f(a, b)`
    Call(Func, Box<Expr>, Box<Expr>),
}

/// An expression syntax error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ExprSyntaxError {
    /// Byte offset in the expression text.
    pub offset: usize,
    /// What is wrong.
    pub message: String,
}

/// An evaluation error (NS-2b).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArithError {
    /// The result does not fit in 64 bits.
    #[error("arithmetic overflow")]
    Overflow,
    /// `/` or `%` by zero.
    #[error("division by zero")]
    DivisionByZero,
}

/// Nesting limit, so hostile input cannot exhaust the stack.
const MAX_DEPTH: usize = 64;
/// Limit on operators in one expression. A chain like `1+1+1+…` nests to
/// the left once per operator, and evaluation recurses that deep.
const MAX_OPS: usize = 1024;

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    depth: usize,
    ops: usize,
}

impl Parser<'_> {
    fn err<T>(&self, message: &str) -> Result<T, ExprSyntaxError> {
        Err(ExprSyntaxError {
            offset: self.pos,
            message: message.to_owned(),
        })
    }

    fn peek(&mut self) -> Option<u8> {
        while self
            .text
            .as_bytes()
            .get(self.pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.pos = self.pos.saturating_add(1);
        }
        self.text.as_bytes().get(self.pos).copied()
    }

    fn bump(&mut self) {
        self.pos = self.pos.saturating_add(1);
    }

    fn expect(&mut self, c: u8, what: &str) -> Result<(), ExprSyntaxError> {
        if self.peek() == Some(c) {
            self.bump();
            Ok(())
        } else {
            self.err(what)
        }
    }

    fn count_op(&mut self) -> Result<(), ExprSyntaxError> {
        self.ops = self.ops.saturating_add(1);
        if self.ops > MAX_OPS {
            self.err("expression too long")
        } else {
            Ok(())
        }
    }

    fn sum(&mut self) -> Result<Expr, ExprSyntaxError> {
        let mut left = self.product()?;
        loop {
            let op = match self.peek() {
                Some(b'+') => Op::Add,
                Some(b'-') => Op::Sub,
                _ => return Ok(left),
            };
            self.count_op()?;
            self.bump();
            let right = self.product()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn product(&mut self) -> Result<Expr, ExprSyntaxError> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(b'*') => Op::Mul,
                Some(b'/') => Op::Div,
                Some(b'%') => Op::Rem,
                _ => return Ok(left),
            };
            self.count_op()?;
            self.bump();
            let right = self.unary()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<Expr, ExprSyntaxError> {
        if self.peek() == Some(b'-') {
            self.depth = self.depth.saturating_add(1);
            if self.depth > MAX_DEPTH {
                return self.err("expression nested too deeply");
            }
            self.bump();
            let inner = self.unary()?;
            self.depth = self.depth.saturating_sub(1);
            return Ok(Expr::Neg(Box::new(inner)));
        }
        self.atom()
    }

    fn nested(&mut self) -> Result<Expr, ExprSyntaxError> {
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_DEPTH {
            return self.err("expression nested too deeply");
        }
        let e = self.sum()?;
        self.depth = self.depth.saturating_sub(1);
        Ok(e)
    }

    fn atom(&mut self) -> Result<Expr, ExprSyntaxError> {
        let b = self.text.as_bytes();
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let start = self.pos;
                while b.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.bump();
                }
                let digits = self.text.get(start..self.pos).unwrap_or_default();
                digits
                    .parse::<i64>()
                    .map(Expr::Int)
                    .map_err(|_| ExprSyntaxError {
                        offset: start,
                        message: "integer literal too large".to_owned(),
                    })
            }
            Some(b'$') => {
                if b.get(self.pos.saturating_add(1)) != Some(&b'{') {
                    return self.err("expected `${name}`");
                }
                let (path, after) =
                    parse_path(self.text, self.pos.saturating_add(2)).map_err(|e| {
                        ExprSyntaxError {
                            offset: e.offset,
                            message: e.message,
                        }
                    })?;
                self.pos = after;
                if b.get(self.pos) != Some(&b'}') {
                    return self.err("expected `}`");
                }
                self.bump();
                Ok(Expr::Ref(path))
            }
            Some(b'(') => {
                self.bump();
                let e = self.nested()?;
                self.expect(b')', "expected `)`")?;
                Ok(e)
            }
            Some(c) if c.is_ascii_alphabetic() => {
                let start = self.pos;
                while b.get(self.pos).is_some_and(u8::is_ascii_alphabetic) {
                    self.bump();
                }
                let func = match self.text.get(start..self.pos) {
                    Some("min") => Func::Min,
                    Some("max") => Func::Max,
                    _ => {
                        self.pos = start;
                        return self.err("unknown function (expected `min` or `max`)");
                    }
                };
                self.expect(b'(', "expected `(`")?;
                let a = self.nested()?;
                self.expect(b',', "expected `,`")?;
                let b2 = self.nested()?;
                self.expect(b')', "expected `)`")?;
                Ok(Expr::Call(func, Box::new(a), Box::new(b2)))
            }
            Some(_) => self.err("unexpected character"),
            None => self.err("unexpected end of expression"),
        }
    }
}

impl Expr {
    /// Parses an expression.
    pub fn parse(text: &str) -> Result<Self, ExprSyntaxError> {
        let mut p = Parser {
            text,
            pos: 0,
            depth: 0,
            ops: 0,
        };
        let e = p.sum()?;
        if p.peek().is_some() {
            return p.err("unexpected text after expression");
        }
        Ok(e)
    }

    /// Every reference in the expression.
    pub fn refs<'a>(&'a self, out: &mut Vec<&'a RefPath>) {
        match self {
            Self::Int(_) => {}
            Self::Ref(p) => out.push(p),
            Self::Neg(e) => e.refs(out),
            Self::Bin(_, a, b) | Self::Call(_, a, b) => {
                a.refs(out);
                b.refs(out);
            }
        }
    }

    /// Evaluates with checked arithmetic. `lookup` resolves references.
    pub fn eval<E: From<ArithError>>(
        &self,
        lookup: &mut dyn FnMut(&RefPath) -> Result<i64, E>,
    ) -> Result<i64, E> {
        Ok(match self {
            Self::Int(i) => *i,
            Self::Ref(p) => lookup(p)?,
            Self::Neg(e) => e.eval(lookup)?.checked_neg().ok_or(ArithError::Overflow)?,
            Self::Bin(op, a, b) => {
                let x = a.eval(lookup)?;
                let y = b.eval(lookup)?;
                match op {
                    Op::Add => x.checked_add(y).ok_or(ArithError::Overflow)?,
                    Op::Sub => x.checked_sub(y).ok_or(ArithError::Overflow)?,
                    Op::Mul => x.checked_mul(y).ok_or(ArithError::Overflow)?,
                    Op::Div | Op::Rem if y == 0 => Err(ArithError::DivisionByZero)?,
                    Op::Div => x.checked_div(y).ok_or(ArithError::Overflow)?,
                    Op::Rem => x.checked_rem(y).ok_or(ArithError::Overflow)?,
                }
            }
            Self::Call(f, a, b) => {
                let x = a.eval(lookup)?;
                let y = b.eval(lookup)?;
                match f {
                    Func::Min => x.min(y),
                    Func::Max => x.max(y),
                }
            }
        })
    }
}

impl Expr {
    /// Binding strength: sums 1, products 2, unary minus 3, atoms 4.
    const fn prec(&self) -> u8 {
        match self {
            Self::Bin(Op::Add | Op::Sub, ..) => 1,
            Self::Bin(..) => 2,
            Self::Neg(_) => 3,
            Self::Int(_) | Self::Ref(_) | Self::Call(..) => 4,
        }
    }

    fn print(&self, min: u8, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prec = self.prec();
        if prec < min {
            f.write_str("(")?;
        }
        match self {
            Self::Int(i) => write!(f, "{i}")?,
            Self::Ref(p) => write!(f, "${{{p}}}")?,
            Self::Neg(e) => {
                f.write_str("-")?;
                e.print(3, f)?;
            }
            Self::Bin(op, a, b) => {
                let c = match op {
                    Op::Add => '+',
                    Op::Sub => '-',
                    Op::Mul => '*',
                    Op::Div => '/',
                    Op::Rem => '%',
                };
                // Operators associate to the left: only a right operand
                // of the same strength needs parentheses.
                a.print(prec, f)?;
                write!(f, " {c} ")?;
                b.print(prec.saturating_add(1), f)?;
            }
            Self::Call(func, a, b) => {
                let n = match func {
                    Func::Min => "min",
                    Func::Max => "max",
                };
                write!(f, "{n}(")?;
                a.print(0, f)?;
                f.write_str(", ")?;
                b.print(0, f)?;
                f.write_str(")")?;
            }
        }
        if prec < min {
            f.write_str(")")?;
        }
        Ok(())
    }
}

/// Prints with the fewest parentheses, so `parse(print(e)) == e` for every
/// expression the parser can produce, without nesting deeper than the
/// source did.
impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.print(0, f)
    }
}
