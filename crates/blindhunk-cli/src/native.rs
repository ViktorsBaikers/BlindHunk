use std::collections::BTreeSet;

use blindhunk_core::report::ErrorClass;
use serde_json::Value;

const MAX_STEPS: u32 = 10_000;
const MAX_DEPTH: usize = 64;
const MAX_TESTS: usize = 256;
// Bounds Rust recursion: 64 nested `if`/call levels inside each of 64 nested calls would overflow the stack.
const MAX_NEST: usize = 512;

#[derive(Debug)]
pub enum Error {
    Syntax(String),
    Budget,
    Type(String),
}

impl Error {
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Syntax(_) => ErrorClass::Collection,
            Self::Budget => ErrorClass::Timeout,
            Self::Type(_) => ErrorClass::NonAssertionFailure,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Syntax(m) | Self::Type(m) => m.clone(),
            Self::Budget => "step or call-depth budget exhausted".into(),
        }
    }
}

fn syntax<T>(line: u32, msg: impl std::fmt::Display) -> Result<T, Error> {
    Err(Error::Syntax(format!("line {line}: {msg}")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Val {
    Null,
    Bool(bool),
    Int(i64),
}

impl Val {
    fn truthy(self) -> bool {
        !matches!(self, Self::Null | Self::Bool(false) | Self::Int(0))
    }

    fn show(self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
        }
    }

    fn json(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(b),
            Self::Int(i) => Value::from(i),
        }
    }

    fn from_json(v: &Value) -> Result<Self, Error> {
        match v {
            Value::Null => Ok(Self::Null),
            Value::Bool(b) => Ok(Self::Bool(*b)),
            Value::Number(n) => n
                .as_i64()
                .map(Self::Int)
                .ok_or_else(|| Error::Type(format!("unsupported number {n}"))),
            other => Err(Error::Type(format!("unsupported value {other}"))),
        }
    }

    fn int(self, what: &str) -> Result<i64, Error> {
        match self {
            Self::Int(i) => Ok(i),
            other => Err(Error::Type(format!(
                "{what} needs an integer, got {}",
                other.show()
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Int(i64),
    Id(String),
    Op(&'static str),
}

const OPS: [&str; 13] = [
    "==", "!=", "<=", ">=", "=", "<", ">", "(", ")", ",", "+", "-", ":",
];

fn lex(src: &str, line: u32) -> Result<Vec<Tok>, Error> {
    let (mut toks, mut rest) = (Vec::new(), src.trim_start());
    while let Some(c) = rest.chars().next() {
        if c.is_ascii_digit() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            match rest[..end].parse() {
                Ok(n) => toks.push(Tok::Int(n)),
                Err(_) => return syntax(line, "integer out of range"),
            }
            rest = &rest[end..];
        } else if c.is_ascii_alphabetic() || c == '_' {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            toks.push(Tok::Id(rest[..end].to_owned()));
            rest = &rest[end..];
        } else if let Some(op) = OPS.iter().find(|op| rest.starts_with(**op)) {
            toks.push(Tok::Op(op));
            rest = &rest[op.len()..];
        } else {
            return syntax(line, format_args!("unexpected character {c:?}"));
        }
        rest = rest.trim_start();
    }
    Ok(toks)
}

#[derive(Debug)]
enum Expr {
    Lit(Val),
    Var(String),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    Or(Vec<Expr>),
    And(Vec<Expr>),
    Cmp(Box<Expr>, Vec<(&'static str, Expr)>),
    Arith(Box<Expr>, Vec<(&'static str, Expr)>),
    Call(String, Vec<Expr>),
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
    line: u32,
}

impl Parser {
    fn new(src: &str, line: u32) -> Result<Self, Error> {
        Ok(Self {
            toks: lex(src, line)?,
            pos: 0,
            depth: 0,
            line,
        })
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat_op(&mut self, op: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Op(o)) if *o == op);
        self.pos += usize::from(hit);
        hit
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Id(i)) if i == kw);
        self.pos += usize::from(hit);
        hit
    }

    fn expect_op(&mut self, op: &str) -> Result<(), Error> {
        if self.eat_op(op) {
            Ok(())
        } else {
            syntax(self.line, format_args!("expected `{op}`"))
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<(), Error> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            syntax(self.line, format_args!("expected `{kw}`"))
        }
    }

    fn ident(&mut self) -> Result<String, Error> {
        match self.toks.get(self.pos) {
            Some(Tok::Id(i)) => {
                self.pos += 1;
                Ok(i.clone())
            }
            _ => syntax(self.line, "expected identifier"),
        }
    }

    fn end(&self) -> Result<(), Error> {
        if self.pos == self.toks.len() {
            Ok(())
        } else {
            syntax(self.line, "unexpected trailing tokens")
        }
    }

    fn enter(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            syntax(self.line, "nesting deeper than 64")
        } else {
            Ok(())
        }
    }

    fn expr(&mut self) -> Result<Expr, Error> {
        if !self.eat_kw("if") {
            return self.or();
        }
        self.enter()?;
        let cond = self.expr()?;
        self.expect_kw("then")?;
        let then = self.expr()?;
        self.expect_kw("else")?;
        let other = self.expr()?;
        self.depth -= 1;
        Ok(Expr::If(Box::new(cond), Box::new(then), Box::new(other)))
    }

    fn or(&mut self) -> Result<Expr, Error> {
        let mut terms = vec![self.and()?];
        while self.eat_kw("or") {
            terms.push(self.and()?);
        }
        Ok(if terms.len() == 1 {
            terms.swap_remove(0)
        } else {
            Expr::Or(terms)
        })
    }

    fn and(&mut self) -> Result<Expr, Error> {
        let mut terms = vec![self.cmp()?];
        while self.eat_kw("and") {
            terms.push(self.cmp()?);
        }
        Ok(if terms.len() == 1 {
            terms.swap_remove(0)
        } else {
            Expr::And(terms)
        })
    }

    fn cmp(&mut self) -> Result<Expr, Error> {
        let first = self.add()?;
        let mut rest = Vec::new();
        while let Some(op) = ["==", "!=", "<=", ">=", "<", ">"]
            .into_iter()
            .find(|op| self.eat_op(op))
        {
            rest.push((op, self.add()?));
        }
        Ok(if rest.is_empty() {
            first
        } else {
            Expr::Cmp(Box::new(first), rest)
        })
    }

    fn add(&mut self) -> Result<Expr, Error> {
        let first = self.primary()?;
        let mut rest = Vec::new();
        while let Some(op) = ["+", "-"].into_iter().find(|op| self.eat_op(op)) {
            rest.push((op, self.primary()?));
        }
        Ok(if rest.is_empty() {
            first
        } else {
            Expr::Arith(Box::new(first), rest)
        })
    }

    fn primary(&mut self) -> Result<Expr, Error> {
        let Some(tok) = self.peek().cloned() else {
            return syntax(self.line, "unexpected end of expression");
        };
        self.pos += 1;
        match tok {
            Tok::Int(n) => Ok(Expr::Lit(Val::Int(n))),
            Tok::Id(id) => match id.as_str() {
                "null" => Ok(Expr::Lit(Val::Null)),
                "true" => Ok(Expr::Lit(Val::Bool(true))),
                "false" => Ok(Expr::Lit(Val::Bool(false))),
                "if" | "then" | "else" | "or" | "and" | "let" | "fn" | "test" => {
                    syntax(self.line, format_args!("unexpected keyword `{id}`"))
                }
                _ if self.eat_op("(") => {
                    self.enter()?;
                    let mut args = Vec::new();
                    if !self.eat_op(")") {
                        loop {
                            args.push(self.expr()?);
                            if self.eat_op(")") {
                                break;
                            }
                            self.expect_op(",")?;
                        }
                    }
                    self.depth -= 1;
                    Ok(Expr::Call(id, args))
                }
                _ => Ok(Expr::Var(id)),
            },
            Tok::Op("(") => {
                self.enter()?;
                let inner = self.expr()?;
                self.expect_op(")")?;
                self.depth -= 1;
                Ok(inner)
            }
            Tok::Op(op) => syntax(self.line, format_args!("unexpected `{op}`")),
        }
    }
}

enum Stmt {
    Let(String, Expr),
    Ret(Expr),
}

struct Program {
    name: String,
    param: String,
    body: Vec<(u32, Stmt)>,
}

fn logical_lines(src: &str) -> impl Iterator<Item = (u32, &str)> {
    (1..)
        .zip(src.lines())
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
}

fn parse_program(src: &str, function: &str) -> Result<Program, Error> {
    let mut lines = logical_lines(src);
    let Some((n, header)) = lines.next() else {
        return syntax(1, "empty production source");
    };
    let mut p = Parser::new(header, n)?;
    p.expect_kw("fn")?;
    let name = p.ident()?;
    p.expect_op("(")?;
    let param = p.ident()?;
    p.expect_op(")")?;
    p.end()?;
    if n != 1 || name != function {
        return syntax(n, format_args!("line 1 must declare `fn {function}(..)`"));
    }
    let mut body = Vec::new();
    for (n, text) in lines {
        if matches!(body.last(), Some((_, Stmt::Ret(_)))) {
            return syntax(n, "statement after the returned expression");
        }
        let mut p = Parser::new(text, n)?;
        let stmt = if p.eat_kw("let") {
            let id = p.ident()?;
            p.expect_op("=")?;
            Stmt::Let(id, p.expr()?)
        } else {
            Stmt::Ret(p.expr()?)
        };
        p.end()?;
        body.push((n, stmt));
    }
    if !matches!(body.last(), Some((_, Stmt::Ret(_)))) {
        return syntax(1, "function must end with a returned expression");
    }
    Ok(Program { name, param, body })
}

type Env = Vec<(String, Val)>;

struct Machine<'a> {
    prog: &'a Program,
    steps: u32,
    depth: usize,
    nest: usize,
    executed: &'a mut BTreeSet<u32>,
}

fn compare(op: &str, l: Val, r: Val) -> Result<bool, Error> {
    Ok(match op {
        "==" => l == r,
        "!=" => l != r,
        _ => {
            let (l, r) = (l.int("comparison")?, r.int("comparison")?);
            match op {
                "<" => l < r,
                "<=" => l <= r,
                ">" => l > r,
                _ => l >= r,
            }
        }
    })
}

fn builtin(name: &str, first: Val, rest: &[Val]) -> Result<Val, Error> {
    let mut acc = first.int(name)?;
    for v in rest {
        let v = v.int(name)?;
        acc = if name == "min" {
            acc.min(v)
        } else {
            acc.max(v)
        };
    }
    Ok(Val::Int(acc))
}

impl<'a> Machine<'a> {
    fn new(prog: &'a Program, executed: &'a mut BTreeSet<u32>) -> Self {
        Self {
            prog,
            steps: 0,
            depth: 0,
            nest: 0,
            executed,
        }
    }

    fn step(&mut self) -> Result<(), Error> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            Err(Error::Budget)
        } else {
            Ok(())
        }
    }

    fn call(&mut self, arg: Val) -> Result<Val, Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::Budget);
        }
        let prog = self.prog;
        let mut env: Env = vec![(prog.param.clone(), arg)];
        let mut result = Val::Null;
        for (line, stmt) in &prog.body {
            self.executed.insert(*line);
            match stmt {
                Stmt::Let(name, e) => {
                    let v = self.eval(e, &env)?;
                    env.push((name.clone(), v));
                }
                Stmt::Ret(e) => result = self.eval(e, &env)?,
            }
        }
        self.depth -= 1;
        Ok(result)
    }

    fn cmp(
        &mut self,
        first: &Expr,
        rest: &[(&'static str, Expr)],
        env: &Env,
    ) -> Result<(bool, Option<String>), Error> {
        self.step()?;
        let mut left = self.eval(first, env)?;
        for (op, e) in rest {
            let right = self.eval(e, env)?;
            if !compare(op, left, right)? {
                return Ok((
                    false,
                    Some(format!("{} {op} {}", left.show(), right.show())),
                ));
            }
            left = right;
        }
        Ok((true, None))
    }

    fn eval(&mut self, e: &Expr, env: &Env) -> Result<Val, Error> {
        self.step()?;
        self.nest += 1;
        let result = if self.nest > MAX_NEST {
            Err(Error::Budget)
        } else {
            self.node(e, env)
        };
        self.nest -= 1;
        result
    }

    fn node(&mut self, e: &Expr, env: &Env) -> Result<Val, Error> {
        match e {
            Expr::Lit(v) => Ok(*v),
            Expr::Var(name) => match env.iter().rev().find(|(n, _)| n == name) {
                Some((_, v)) => Ok(*v),
                None => Err(Error::Type(format!("unknown name `{name}`"))),
            },
            Expr::If(c, t, f) => {
                let branch = if self.eval(c, env)?.truthy() { t } else { f };
                self.eval(branch, env)
            }
            Expr::Or(terms) => self.logic(terms, env, true),
            Expr::And(terms) => self.logic(terms, env, false),
            Expr::Cmp(first, rest) => Ok(Val::Bool(self.cmp(first, rest, env)?.0)),
            Expr::Arith(first, rest) => self.arith(first, rest, env),
            Expr::Call(name, args) => self.invoke(name, args, env),
        }
    }

    /// `or` stops at the first truthy term, `and` at the first falsy one; either yields the last value evaluated.
    fn logic(&mut self, terms: &[Expr], env: &Env, stop_when: bool) -> Result<Val, Error> {
        let mut v = Val::Null;
        for t in terms {
            v = self.eval(t, env)?;
            if v.truthy() == stop_when {
                break;
            }
        }
        Ok(v)
    }

    fn arith(
        &mut self,
        first: &Expr,
        rest: &[(&'static str, Expr)],
        env: &Env,
    ) -> Result<Val, Error> {
        let mut acc = self.eval(first, env)?.int("arithmetic")?;
        for (op, e) in rest {
            let operand = self.eval(e, env)?.int("arithmetic")?;
            let next = if *op == "+" {
                acc.checked_add(operand)
            } else {
                acc.checked_sub(operand)
            };
            acc = next.ok_or_else(|| Error::Type("integer overflow".into()))?;
        }
        Ok(Val::Int(acc))
    }

    fn invoke(&mut self, name: &str, args: &[Expr], env: &Env) -> Result<Val, Error> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.eval(a, env)?);
        }
        match (name, vals.as_slice()) {
            (n, [arg]) if n == self.prog.name => self.call(*arg),
            ("min" | "max", [first, rest @ ..]) if !rest.is_empty() => builtin(name, *first, rest),
            _ => Err(Error::Type(format!(
                "cannot call `{name}` with {} argument(s)",
                vals.len()
            ))),
        }
    }
}

pub struct TestFailure {
    pub name: String,
    pub assertion: String,
    pub line: u32,
    pub message: String,
}

pub struct SuiteOutcome {
    pub collected: u32,
    pub passed: u32,
    pub failures: Vec<TestFailure>,
    pub error: Option<Error>,
}

struct Test {
    name: String,
    line: u32,
    text: String,
    expr: Expr,
}

fn parse_suite(src: &str) -> Result<Vec<Test>, Error> {
    if logical_lines(src).nth(MAX_TESTS).is_some() {
        return syntax(1, format_args!("more than {MAX_TESTS} tests"));
    }
    logical_lines(src)
        .map(|(n, text)| {
            let mut p = Parser::new(text, n)?;
            p.expect_kw("test")?;
            let name = p.ident()?;
            p.expect_op(":")?;
            let expr = p.expr()?;
            p.end()?;
            let text = text
                .split_once(':')
                .map_or("", |(_, rest)| rest)
                .trim()
                .to_owned();
            Ok(Test {
                name,
                line: n,
                text,
                expr,
            })
        })
        .collect()
}

/// A false top-level comparison reports both sides; any other false assertion has no sides.
fn check(prog: &Program, expr: &Expr) -> Result<Option<String>, Error> {
    let mut executed = BTreeSet::new();
    let mut m = Machine::new(prog, &mut executed);
    let env = Env::new();
    let (ok, message) = match expr {
        Expr::Cmp(first, rest) => m.cmp(first, rest, &env)?,
        other => match m.eval(other, &env)? {
            Val::Bool(b) => (b, Some("assertion is false".to_owned())),
            v => {
                return Err(Error::Type(format!(
                    "assertion must be boolean, got {}",
                    v.show()
                )));
            }
        },
    };
    Ok(if ok { None } else { message })
}

pub fn run_suite(function: &str, production: &str, suite: &str) -> Result<SuiteOutcome, Error> {
    let prog = parse_program(production, function)?;
    let tests = parse_suite(suite)?;
    let mut out = SuiteOutcome {
        collected: tests.len() as u32,
        passed: 0,
        failures: Vec::new(),
        error: None,
    };
    for t in tests {
        match check(&prog, &t.expr) {
            Ok(None) => out.passed += 1,
            Ok(Some(message)) => out.failures.push(TestFailure {
                name: t.name,
                assertion: t.text,
                line: t.line,
                message,
            }),
            Err(e) => {
                out.error.get_or_insert(e);
            }
        }
    }
    Ok(out)
}

pub struct ProbeOutcome {
    pub outputs: Vec<Option<Value>>,
    pub executed: u32,
    pub body_lines: u32,
    pub error: Option<Error>,
}

pub fn probe(
    function: &str,
    production: &str,
    inputs: &[Vec<Value>],
) -> Result<ProbeOutcome, Error> {
    let prog = parse_program(production, function)?;
    let (mut executed, mut error) = (BTreeSet::new(), None);
    let mut outputs = Vec::new();
    for args in inputs {
        let result = match args.as_slice() {
            [arg] => Val::from_json(arg).and_then(|v| Machine::new(&prog, &mut executed).call(v)),
            _ => Err(Error::Type(format!(
                "expected 1 argument, got {}",
                args.len()
            ))),
        };
        outputs.push(match result {
            Ok(v) => Some(v.json()),
            Err(e) => {
                error.get_or_insert(e);
                None
            }
        });
    }
    Ok(ProbeOutcome {
        outputs,
        executed: executed.len() as u32,
        body_lines: prog.body.len() as u32,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn class(production: &str, suite: &str) -> Option<ErrorClass> {
        match run_suite("retries", production, suite) {
            Ok(o) => {
                assert_eq!(o.passed, 0, "a pathological program must not pass");
                o.error.map(|e| e.class())
            }
            Err(e) => Some(e.class()),
        }
    }

    fn production(body: &str) -> String {
        format!("fn retries(value)\n{body}\n")
    }

    fn chain(term: &str, op: &str) -> String {
        vec![term; 300_000].join(op)
    }

    fn one(body: &str, arg: Value) -> Option<Value> {
        probe("retries", &production(body), &[vec![arg]])
            .unwrap()
            .outputs
            .remove(0)
    }

    const TEST: &str = "test a: retries(1) == 1\n";

    #[test]
    fn long_chains_exhaust_budget_without_overflowing_the_stack() {
        for (term, op) in [
            ("1", " + "),
            ("1", " - "),
            ("null", " or "),
            ("0", " or "),
            ("1", " and "),
        ] {
            let got = class(&production(&chain(term, op)), TEST);
            assert_eq!(got, Some(ErrorClass::Timeout), "{term}{op}");
        }
    }

    #[test]
    fn deep_recursion_with_long_chains_does_not_abort() {
        let long = chain("1", " + ");
        for body in [
            format!("retries(value) + {long}"),
            format!("{long} + retries(value)"),
        ] {
            assert_eq!(class(&production(&body), TEST), Some(ErrorClass::Timeout));
        }
        let nested = format!(
            "{}retries(value){}",
            "if 1 then ".repeat(60),
            " else 0".repeat(60)
        );
        assert_eq!(class(&production(&nested), TEST), Some(ErrorClass::Timeout));
        let wide = format!("{}retries(value){}", "min(1, ".repeat(60), ")".repeat(60));
        assert_eq!(class(&production(&wide), TEST), Some(ErrorClass::Timeout));
    }

    #[test]
    fn arithmetic_and_logic_evaluate() {
        assert_eq!(one("value - 2 + 5", json!(3)), Some(json!(6)));
        assert_eq!(one("value and 7", json!(0)), Some(json!(0)));
        assert_eq!(one("value and 7 and 8", json!(1)), Some(json!(8)));
        assert_eq!(one("value or 0 or 4", Value::Null), Some(json!(4)));
        assert_eq!(one("max(value, 2) + min(1, 9)", json!(5)), Some(json!(6)));
    }

    #[test]
    fn errors_map_to_documented_classes() {
        let cases = [
            ("value +", ErrorClass::Collection),
            ("retries(value)", ErrorClass::Timeout),
            ("null + 1", ErrorClass::NonAssertionFailure),
            ("min(null, 5)", ErrorClass::NonAssertionFailure),
            ("9223372036854775807 + 1", ErrorClass::NonAssertionFailure),
        ];
        for (body, want) in cases {
            assert_eq!(class(&production(body), TEST), Some(want), "{body}");
        }
        assert_eq!(
            class("fn other(value)\nvalue\n", TEST),
            Some(ErrorClass::Collection)
        );
        assert_eq!(
            class(&production("value"), "test a: retries(1) < null\n"),
            Some(ErrorClass::NonAssertionFailure)
        );
        let ok = run_suite("retries", &production("value"), TEST).unwrap();
        assert_eq!((ok.passed, ok.error.is_none()), (1, true));
    }
}
