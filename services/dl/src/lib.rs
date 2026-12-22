//! Datalog, the language: parse a program, check it against what there is, put it in strata, magic sets.
//! Queries compile to parameterized PostgreSQL statements against the caller-visible catalog.
//!   decl works_at(person: person, org: org) public inverse staff.   a predicate's places, for people and GraphQL
//!   works_at("alice", "acme").                  a fact
//!   reach(X, Y) :- depends(X, Y).            a rule: one or more clauses, recursion, other rules
//!   reach(X, Z) :- reach(X, Y), depends(Y, Z).
//!   idle(P) :- person(P), not busy(P).       negation, stratified
//!   retract works_at("alice", "acme").  retract reach.
//!   :- reach(X, X).                          a constraint: a rule with no head, whose body may never hold
//!   ?- reach("a", Y), Y != "b".              a query
//! Terms: variables (X, _), strings, numbers, true, false; comparisons = != < <= > >=. A predicate may have facts and
//! rules both: its facts, kept in table fact, are the predicate 's'name (STORED), which its rules add to.
//!   R = (A + B) * 2, R < max(A, 3)          arithmetic: + - * / // mod min max abs floor ceil; read into builtins:
//!                                           _1 = A + B, R = _1 * 2 (a variable _n for each step)
//!   N = count{T : task(T, P)}               aggregates count sum min max product, over a body; stratified as not is
//!   (K, A) = min{K2, A2 : pick(A2, K2)}     min and max of tuples: the least in order, ties broken by what follows
//!   hash(T, H), rnd(Seed, Key…, U), concat(A…, R), word_of(T, I, W), same(A, B)   builtins: given first, given back last
//!   decl seed(s: number) input.             an input predicate has no stored facts
//!   works_at("alice", "acme")@"team".       the circle that shares a fact; works_at(P, O)@C reads it. Such a literal is
//!                                           the predicate works_at@ with the circle as one more place

pub mod sql;
pub use sql::{Sql, args_json, compile, lit_from_json};

use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

/// A number that can be a key: equal and hashed by its bits, ordered totally.
#[derive(Clone, Copy, Debug)]
pub struct Num(pub f64);
impl PartialEq for Num {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Num {}
impl std::hash::Hash for Num {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        (self.0 + 0.0).to_bits().hash(h)
    }
}
impl PartialOrd for Num {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Num {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.0 + 0.0).total_cmp(&(o.0 + 0.0))
    } // + 0.0: -0 is 0, as hashed
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Val {
    Bool(bool),
    Num(Num),
    Str(String),
}

impl Val {
    /// A value as Datalog sees it: lists and objects as their JSON text.
    pub fn from_json(j: &serde_json::Value) -> Val {
        match j {
            serde_json::Value::Bool(b) => Val::Bool(*b),
            serde_json::Value::Number(n) => Val::Num(Num(n.as_f64().unwrap_or(0.0))),
            serde_json::Value::String(s) => Val::Str(s.clone()),
            other => Val::Str(other.to_string()),
        }
    }
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Val::Bool(b) => serde_json::json!(b),
            // A whole number without .0, as people write it; up to where a double holds it exactly.
            Val::Num(n) if n.0.fract() == 0.0 && n.0.abs() < 9e15 => serde_json::json!(n.0 as i64),
            Val::Num(n) => serde_json::json!(n.0),
            Val::Str(s) => serde_json::json!(s),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Term {
    Var(String), // "_": any
    Val(Val),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lit {
    pub pred: String, // a name, a comparison (OPS), a builtin (ARITH, BUILTINS), or an aggregate: count{} …
    pub args: Vec<Term>,
    pub negated: bool,
    pub pos: Pos,
    pub arg_pos: Vec<Pos>,
    /// An aggregate's body; empty for any other literal.
    pub body: Vec<Lit>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clause {
    pub head: Lit,
    pub body: Vec<Lit>,
}

/// decl works_at(person: person, org: org) one public inverse staff.
#[derive(Clone, Debug, PartialEq)]
pub struct Decl {
    pub name: String,
    pub pos: Pos,
    pub places: Vec<Place>,
    pub place_pos: Vec<Pos>,
    pub one: bool,
    pub public: bool,
    pub inverse: Option<String>,
    pub readers: Option<String>,
    pub writers: Option<String>,
    /// Its facts come with each ask, none are kept: SQL reads it empty.
    pub input: bool,
    /// The circle that owns the predicate.
    pub circle: Option<String>,
}

/// A predicate's place: its name and its type (TYPES or a predicate of one place); None: not declared.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub name: String,
    pub ty: Option<String>,
}

/// The types of values; any other type is a kind of things: a predicate of one place.
pub const TYPES: [&str; 5] = ["string", "number", "boolean", "date", "any"];

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    Decl(Decl),
    Clause(Clause),
    RetractAll {
        name: String,
        pos: Pos,
    },
    RetractFact(Lit),
    /// +head :- body.  Writes the facts that the body gives now. The rule itself is not kept.
    Derive(Clause),
    Ask {
        body: Vec<Lit>,
        pos: Pos,
    },
    /// :- body.  The body may never hold.
    Constraint {
        body: Vec<Lit>,
        pos: Pos,
    },
    RetractConstraint {
        body: Vec<Lit>,
        pos: Pos,
    },
}

impl Stmt {
    pub fn pos(&self) -> Pos {
        match self {
            Stmt::Decl(d) => d.pos,
            Stmt::Clause(c) | Stmt::Derive(c) => c.head.pos,
            Stmt::RetractAll { pos, .. }
            | Stmt::Ask { pos, .. }
            | Stmt::Constraint { pos, .. }
            | Stmt::RetractConstraint { pos, .. } => *pos,
            Stmt::RetractFact(l) => l.pos,
        }
    }
}

pub const OPS: [&str; 6] = ["=", "!=", "<", "<=", ">", ">="];
/// Arithmetic, as builtins: R = A + B is +(A, B, R); the functions min max abs floor ceil the same, the result last.
pub const ARITH: [&str; 11] = [
    "+", "-", "*", "/", "//", "mod", "min", "max", "abs", "floor", "ceil",
];
const FUNCS: [&str; 5] = ["min", "max", "abs", "floor", "ceil"];
/// Builtins written as literals: what they are given first, what they give last.
pub const BUILTINS: [&str; 6] = ["hash", "rnd", "concat", "word_of", "same", "includes"];
/// Aggregates; a literal of one is named so with {}: count{}.
pub const AGGS: [&str; 5] = ["count", "sum", "min", "max", "product"];

/// Words of the language no predicate is named.
pub fn reserved(name: &str) -> bool {
    BUILTINS.contains(&name) || AGGS.contains(&name) || ARITH.contains(&name)
}

/// How many of a builtin's places it is given (the rest it gives); None: not a builtin.
pub fn inputs(l: &Lit) -> Option<usize> {
    Some(match l.pred.as_str() {
        "abs" | "floor" | "ceil" | "hash" | "word_of" => 1,
        "same" | "includes" => 2,
        "rnd" | "concat" => l.args.len().saturating_sub(1),
        p if ARITH.contains(&p) => 2,
        _ => return None,
    })
}

/// A literal's predicate, without the marks of its stored facts and its circle.
pub fn base(pred: &str) -> &str {
    let name = pred.strip_prefix(STORED).unwrap_or(pred);
    name.strip_suffix('@').unwrap_or(name)
}

/// The circle a literal names: C of works_at(P, O)@C.
pub fn circle_mut(l: &mut Lit) -> Option<&mut Term> {
    l.pred.ends_with('@').then(|| l.args.last_mut())?
}

/// The literal without its circle, and the circle.
pub fn take_circle(l: &mut Lit) -> Option<Term> {
    l.pred = l.pred.strip_suffix('@')?.into();
    l.arg_pos.pop();
    l.args.pop()
}

/// Only a stored fact has a circle. A rule of one clause that only renames another predicate passes it on:
/// ticket(T)@C reads kind(T, "ticket")@C.
fn unfold(l: &Lit, v: &Vocab) -> Result<Lit, String> {
    let mut l = l.clone();
    for _ in 0..8 {
        let Some(name) = l.pred.strip_suffix('@') else {
            return Ok(l);
        };
        let Some(p) = v.get(name).filter(|p| !p.clauses.is_empty()) else {
            return Ok(l);
        };
        let computed = || format!("{name} is a rule: what it computes has no circle");
        let [Clause { head, body }] = &p.clauses[..] else {
            return Err(computed());
        };
        let [of] = &body[..] else {
            return Err(computed());
        };
        let times = |x: &str, l: &Lit| vars_of(l).filter(|y| *y == x).count();
        let renames = !of.negated
            && !is_op(of)
            && !of.pred.ends_with('@')
            && head.args.len() + 1 == l.args.len()
            && head
                .args
                .iter()
                .all(|t| var(t).is_some_and(|x| times(x, head) == 1))
            && vars_of(of).all(|x| times(x, of) == 1);
        if !renames {
            return Err(computed());
        }
        let given = |t: &Term| match t {
            Term::Var(_) => head
                .args
                .iter()
                .position(|h| h == t)
                .map_or(Term::Var("_".into()), |i| l.args[i].clone()),
            value => value.clone(),
        };
        let args: Vec<Term> = of
            .args
            .iter()
            .map(given)
            .chain(l.args.last().cloned())
            .collect();
        l = Lit {
            pred: format!("{}@", of.pred),
            arg_pos: vec![l.pos; args.len()],
            args,
            ..l
        };
    }
    Err("too many renaming rules".into())
}

/// An aggregate's name: count for count{}.
pub fn agg(l: &Lit) -> Option<&str> {
    l.pred.strip_suffix("{}")
}

/// An aggregate's results and the values it takes: N = count{X, Y : …} is (N; X, Y), (K, A) = min{K2, A2 : …} (K, A; K2, A2).
pub fn agg_parts(l: &Lit) -> (&[Term], &[Term]) {
    l.args.split_at(if matches!(agg(l), Some("min" | "max")) {
        l.args.len() / 2
    } else {
        1.min(l.args.len())
    })
}

/// What is wrong with a builtin's or an aggregate's shape; None: nothing, or not one.
pub fn misuse(l: &Lit) -> Option<String> {
    let n = l.args.len();
    if is_cmp(l) && n != 2 {
        return Some("a comparison requires two values".into());
    }
    if let Some(f) = agg(l) {
        if !AGGS.contains(&f) {
            return Some("unknown aggregate".into());
        }
        let (r, v) = agg_parts(l);
        let ok = match f {
            "count" => r.len() == 1,
            "sum" | "product" => r.len() == 1 && v.len() == 1,
            _ => !v.is_empty() && r.len() == v.len(),
        };
        if l.body.is_empty() {
            return Some(format!("{f}{{…}} needs a body"));
        }
        if let Some(i) = l.body.iter().find(|i| agg(i).is_some()) {
            return Some(format!(
                "{} in {f}{{…}}: put the inner one in a rule of its own",
                i.pred
            ));
        }
        return (!ok).then(|| format!("{f}{{…}}: {}", match f {
            "count" => "N = count{body} or N = count{X, Y : body}",
            "sum" | "product" => "S = sum{V : body}",
            _ => "M = min{V : body}, or (K, A) = min{K2, A2 : body}: as many results as values",
        }));
    }
    let want = match l.pred.as_str() {
        "rnd" | "concat" => {
            return (n < 2).then(|| format!("{} takes 2 places or more, here {n}", l.pred));
        }
        "abs" | "floor" | "ceil" | "hash" | "same" | "includes" => 2,
        "word_of" => 3,
        p if ARITH.contains(&p) => 3,
        _ => return None,
    };
    (n != want).then(|| format!("{} takes {want} places, here {n}", l.pred))
}

fn var(t: &Term) -> Option<&str> {
    match t {
        Term::Var(v) if v != "_" => Some(v),
        _ => None,
    }
}

/// The variables a literal gives when it is asked, what it needs known: a positive predicate's, ='s, a builtin's
/// outputs, an aggregate's results.
pub fn binds(l: &Lit) -> Vec<&str> {
    if l.negated || (is_cmp(l) && l.pred != "=") {
        return vec![];
    }
    let ts = if let Some(k) = inputs(l) {
        &l.args[k.min(l.args.len())..]
    } else if agg(l).is_some() {
        agg_parts(l).0
    } else {
        &l.args[..]
    };
    ts.iter().filter_map(var).collect()
}

/// Every literal of a body, those in aggregates too, each with whether it is in one.
pub fn deep(body: &[Lit]) -> Vec<(&Lit, bool)> {
    body.iter()
        .flat_map(|l| std::iter::once((l, false)).chain(l.body.iter().map(|i| (i, true))))
        .collect()
}

/// An aggregate's variables: of its values and its body.
fn inner_vars(l: &Lit) -> HashSet<&str> {
    agg_parts(l)
        .1
        .iter()
        .filter_map(var)
        .chain(l.body.iter().flat_map(|i| vars_of(i).chain(inner_vars(i))))
        .collect()
}

/// An aggregate's variables that the rest of the body has too: they are known before it, and it is asked for each.
pub fn shared<'a>(l: &'a Lit, body: &[Lit]) -> Vec<&'a str> {
    let outside: HashSet<&str> = body
        .iter()
        .filter(|m| *m != l)
        .flat_map(|m| {
            if agg(m).is_some() {
                agg_parts(m).0.iter().filter_map(var).collect::<Vec<_>>()
            } else {
                vars_of(m).collect()
            }
        })
        .collect();
    let mut v: Vec<&str> = inner_vars(l)
        .into_iter()
        .filter(|x| outside.contains(x))
        .collect();
    v.sort();
    v
}

/// A mistake and where: "2:5: message", the line, a caret under the place.
#[derive(Debug, PartialEq)]
pub struct DlError {
    pub pos: Pos,
    pub message: String,
}

impl DlError {
    pub fn show(&self, src: &str) -> String {
        let line = src
            .lines()
            .nth(self.pos.line.saturating_sub(1))
            .unwrap_or("");
        format!(
            "{}:{}: {}\n{}\n{}^",
            self.pos.line,
            self.pos.col,
            self.message,
            line,
            " ".repeat(self.pos.col.saturating_sub(1))
        )
    }
}

fn err<T, E: From<DlError>>(pos: Pos, message: impl Into<String>) -> Result<T, E> {
    Err(DlError {
        pos,
        message: message.into(),
    }
    .into())
}

/// All the mistakes of a program, in order: an agent fixes them in one go.
#[derive(Debug, PartialEq)]
pub struct Errs(pub Vec<DlError>);

impl From<DlError> for Errs {
    fn from(e: DlError) -> Self {
        Errs(vec![e])
    }
}

/// Past this many, the rest wait for the next run.
const MAX_ERRS: usize = 20;

impl Errs {
    pub fn show(&self, src: &str) -> String {
        let mut v: Vec<String> = self.0.iter().take(MAX_ERRS).map(|e| e.show(src)).collect();
        if self.0.len() > MAX_ERRS {
            v.push(format!("… and {} more", self.0.len() - MAX_ERRS));
        }
        v.join("\n\n")
    }
}

// ---------- reading ----------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Var(String),
    Str(String),
    Num(f64),
    Sym(&'static str),
    End,
}

fn show(t: &Tok) -> String {
    match t {
        Tok::Ident(s) | Tok::Var(s) => format!("\"{s}\""),
        Tok::Str(s) => format!("the string \"{s}\""),
        Tok::Num(n) => format!("the number {n}"),
        Tok::Sym(s) => format!("\"{s}\""),
        Tok::End => "the end".into(),
    }
}

fn lex(src: &str) -> (Vec<(Tok, Pos)>, Vec<DlError>) {
    let cs: Vec<char> = src.chars().collect();
    let (mut i, mut line, mut col) = (0, 1, 1);
    let (mut out, mut errs) = (vec![], vec![]);
    let mut bad = |pos: Pos, m: String| errs.push(DlError { pos, message: m });
    let word = |i: usize| {
        let mut j = i;
        while j < cs.len() && (cs[j].is_ascii_alphanumeric() || cs[j] == '_') {
            j += 1;
        }
        j
    };
    while i < cs.len() {
        let pos = Pos { line, col };
        let c = cs[i];
        let (tok, n) = if c == '\n' {
            (i, line, col) = (i + 1, line + 1, 1);
            continue;
        } else if c.is_whitespace() {
            (None, 1)
        } else if c == '%' {
            let mut j = i;
            while j < cs.len() && cs[j] != '\n' {
                j += 1;
            }
            (None, j - i)
        } else if c.is_ascii_lowercase() {
            let j = word(i);
            (Some(Tok::Ident(cs[i..j].iter().collect())), j - i)
        } else if c.is_ascii_uppercase() || c == '_' {
            let j = word(i);
            (Some(Tok::Var(cs[i..j].iter().collect())), j - i)
        } else if c == '"' {
            let mut j = i + 1;
            let mut s = String::new();
            while j < cs.len() && cs[j] != '"' && cs[j] != '\n' {
                // \n a new line; any other after \ is itself.
                if cs[j] == '\\' && j + 1 < cs.len() {
                    j += 1;
                    s.push(if cs[j] == 'n' { '\n' } else { cs[j] });
                } else {
                    s.push(cs[j]);
                }
                j += 1;
            }
            if j >= cs.len() || cs[j] != '"' {
                bad(pos, "a string not closed on its line".into());
                (None, j - i)
            } else {
                (Some(Tok::Str(s)), j + 1 - i)
            }
        } else if c.is_ascii_digit()
            || (c == '-' && cs.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let mut j = i + 1;
            while j < cs.len() && cs[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < cs.len() && cs[j] == '.' && cs[j + 1].is_ascii_digit() {
                j += 1;
                while j < cs.len() && cs[j].is_ascii_digit() {
                    j += 1;
                }
            }
            let s: String = cs[i..j].iter().collect();
            match s.parse::<f64>() {
                Ok(n) if n.is_finite() => (Some(Tok::Num(n + 0.0)), j - i),
                _ => {
                    bad(pos, "number is out of range".into());
                    (None, j - i)
                }
            }
        } else {
            let two: String = cs[i..(i + 2).min(cs.len())].iter().collect();
            match [":-", "?-", "!=", "<=", ">=", "//"]
                .iter()
                .find(|s| **s == two)
            {
                Some(s) => (Some(Tok::Sym(s)), 2),
                None => match [
                    "(", ")", ",", ".", "=", "<", ">", ":", "{", "}", "+", "-", "*", "/", "@",
                ]
                .iter()
                .find(|s| s.starts_with(c))
                {
                    Some(s) => (Some(Tok::Sym(s)), 1),
                    None => {
                        bad(
                            pos,
                            format!(
                                "unexpected \"{c}\": names are lower case (works_at), variables upper case (X), strings in quotes"
                            ),
                        );
                        (None, 1)
                    }
                },
            }
        };
        if let Some(t) = tok {
            out.push((t, pos));
        }
        i += n;
        col += n;
    }
    out.push((Tok::End, Pos { line, col }));
    (out, errs)
}

struct Parser {
    toks: Vec<(Tok, Pos)>,
    i: usize,
    /// The variables written, and the last _n made: a step of arithmetic gets a name none of them has.
    vars: HashSet<String>,
    n: usize,
}

/// An expression as read: a term, or a function of expressions.
enum Ex {
    T(Term, Pos),
    F(String, Vec<Ex>, Pos),
}

/// What is left of a comparison: an expression, or (K, A, …) for min{…} and max{…}.
enum Side {
    One(Ex),
    Tuple(Vec<(Term, Pos)>),
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.i].0
    }
    fn pos(&self) -> Pos {
        self.toks[self.i].1
    }
    fn next(&mut self) -> (Tok, Pos) {
        let t = self.toks[self.i].clone();
        if self.i + 1 < self.toks.len() {
            self.i += 1;
        }
        t
    }
    fn sym(&mut self, s: &str, what: &str) -> Result<(), DlError> {
        let (t, p) = self.next();
        if matches!(&t, Tok::Sym(x) if *x == s) {
            return Ok(());
        }
        err(p, format!("expected \"{s}\" {what}, found {}", show(&t)))
    }
    fn is_term_start(&self) -> bool {
        matches!(self.peek(), Tok::Var(_) | Tok::Str(_) | Tok::Num(_))
            || matches!(self.peek(), Tok::Ident(s) if s == "true" || s == "false")
    }
    fn term(&mut self) -> Result<(Term, Pos), DlError> {
        let (t, p) = self.next();
        Ok((
            match t {
                Tok::Var(v) => Term::Var(v),
                Tok::Str(s) => Term::Val(Val::Str(s)),
                Tok::Num(n) => Term::Val(Val::Num(Num(n))),
                Tok::Ident(s) if s == "true" || s == "false" => Term::Val(Val::Bool(s == "true")),
                Tok::Ident(s) => {
                    return err(
                        p,
                        format!(
                            "\"{s}\" is lower case: a variable is upper case ({}), a string is in quotes (\"{s}\")",
                            s[..1].to_uppercase() + &s[1..]
                        ),
                    );
                }
                t => {
                    return err(
                        p,
                        format!(
                            "expected a variable (X), _, a string, a number, true or false, found {}",
                            show(&t)
                        ),
                    );
                }
            },
            p,
        ))
    }
    fn atom(&mut self, negated: bool) -> Result<Lit, DlError> {
        let (t, pos) = self.next();
        let Tok::Ident(mut pred) = t else {
            return err(
                pos,
                format!("expected a predicate (works_at), found {}", show(&t)),
            );
        };
        let (mut args, mut arg_pos) = (vec![], vec![]);
        if self.peek() == &Tok::Sym("(") {
            self.next();
            if self.peek() != &Tok::Sym(")") {
                loop {
                    let (a, p) = self.term()?;
                    args.push(a);
                    arg_pos.push(p);
                    let (t, p) = self.next();
                    match t {
                        Tok::Sym(",") => continue,
                        Tok::Sym(")") => break,
                        t => {
                            return err(
                                p,
                                format!("expected \",\" or \")\" in {pred}(…), found {}", show(&t)),
                            );
                        }
                    }
                }
            } else {
                self.next();
            }
            if self.peek() == &Tok::Sym("@") {
                self.next();
                let (circle, p) = self.term()?;
                if !matches!(circle, Term::Var(_) | Term::Val(Val::Str(_))) {
                    return err(p, "a circle is a string or a variable: @\"team\" or @C");
                }
                pred.push('@');
                args.push(circle);
                arg_pos.push(p);
            }
        }
        Ok(Lit {
            pred,
            args,
            negated,
            pos,
            arg_pos,
            body: vec![],
        })
    }
    fn starts(&self, words: &[&str], then: &'static str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if words.contains(&s.as_str()))
            && self.toks[self.i + 1].0 == Tok::Sym(then)
    }
    /// A literal, and the steps of its arithmetic before it.
    fn literal(&mut self) -> Result<Vec<Lit>, DlError> {
        if self.is_term_start() || self.starts(&FUNCS, "(") || self.peek() == &Tok::Sym("(") {
            let pos = self.pos();
            let lhs = self.side()?;
            let (t, p) = self.next();
            let Tok::Sym(op) = t else {
                return err(
                    p,
                    format!(
                        "expected a comparison (= != < <= > >=) after it, found {}",
                        show(&t)
                    ),
                );
            };
            if !OPS.contains(&op) {
                return err(
                    p,
                    format!("expected a comparison (= != < <= > >=), found \"{op}\""),
                );
            }
            if op == "=" && self.starts(&AGGS, "{") {
                return Ok(vec![self.aggregate(lhs, pos)?]);
            }
            let Side::One(lhs) = lhs else {
                return err(
                    pos,
                    "(K, A, …) = is for min{…} and max{…}: (K, A) = min{K2, A2 : body}",
                );
            };
            let rhs = self.expr()?;
            let mut out = vec![];
            match (op, lhs, rhs) {
                ("=", Ex::T(t, tp), e @ Ex::F(..)) | ("=", e @ Ex::F(..), Ex::T(t, tp)) => {
                    self.flat(e, Some((t, tp)), &mut out);
                }
                (op, a, b) => {
                    let (a, pa) = self.flat(a, None, &mut out);
                    let (b, pb) = self.flat(b, None, &mut out);
                    out.push(Lit {
                        pred: op.into(),
                        args: vec![a, b],
                        negated: false,
                        pos,
                        arg_pos: vec![pa, pb],
                        body: vec![],
                    });
                }
            }
            return Ok(out);
        }
        if matches!(self.peek(), Tok::Ident(s) if s == "not") {
            self.next();
            return Ok(vec![self.atom(true)?]);
        }
        Ok(vec![self.atom(false)?])
    }
    fn side(&mut self) -> Result<Side, DlError> {
        if self.peek() == &Tok::Sym("(") {
            let at = self.i;
            self.next();
            if let Ok(first) = self.term()
                && self.peek() == &Tok::Sym(",")
            {
                let mut ts = vec![first];
                while self.peek() == &Tok::Sym(",") {
                    self.next();
                    ts.push(self.term()?);
                }
                self.sym(")", "after (K, A, …)")?;
                return Ok(Side::Tuple(ts));
            }
            self.i = at;
        }
        Ok(Side::One(self.expr()?))
    }
    fn expr(&mut self) -> Result<Ex, DlError> {
        let mut a = self.product()?;
        loop {
            let pos = self.pos();
            match self.peek().clone() {
                Tok::Sym(f @ ("+" | "-")) => {
                    self.next();
                    a = Ex::F(f.into(), vec![a, self.product()?], pos);
                }
                // A-1 is read as A and -1: A + -1.
                Tok::Num(n) if n < 0.0 => {
                    let (b, p) = self.term()?;
                    a = Ex::F("+".into(), vec![a, Ex::T(b, p)], pos);
                }
                _ => return Ok(a),
            }
        }
    }
    fn product(&mut self) -> Result<Ex, DlError> {
        let mut a = self.factor()?;
        loop {
            let pos = self.pos();
            let f = match self.peek() {
                Tok::Sym(f @ ("*" | "/" | "//")) => *f,
                Tok::Ident(w) if w == "mod" => "mod",
                _ => return Ok(a),
            };
            self.next();
            a = Ex::F(f.into(), vec![a, self.factor()?], pos);
        }
    }
    fn factor(&mut self) -> Result<Ex, DlError> {
        let pos = self.pos();
        if self.peek() == &Tok::Sym("(") {
            self.next();
            let e = self.expr()?;
            self.sym(")", "after an expression in ( )")?;
            return Ok(e);
        }
        if self.starts(&FUNCS, "(") {
            let (Tok::Ident(f), _) = self.next() else {
                unreachable!()
            };
            self.next();
            let mut args = vec![self.expr()?];
            while self.peek() == &Tok::Sym(",") {
                self.next();
                args.push(self.expr()?);
            }
            self.sym(")", &format!("after {f}(…)"))?;
            return Ok(Ex::F(f, args, pos));
        }
        let (t, p) = self.term()?;
        Ok(Ex::T(t, p))
    }
    /// An expression as builtins, each step's result a new variable; the last's is `to`, if given.
    fn flat(&mut self, e: Ex, to: Option<(Term, Pos)>, out: &mut Vec<Lit>) -> (Term, Pos) {
        match e {
            Ex::T(t, p) => match to {
                None => (t, p),
                Some((r, rp)) => {
                    out.push(Lit {
                        pred: "=".into(),
                        args: vec![r.clone(), t],
                        negated: false,
                        pos: rp,
                        arg_pos: vec![rp, p],
                        body: vec![],
                    });
                    (r, rp)
                }
            },
            Ex::F(f, xs, pos) => {
                let (mut args, mut arg_pos): (Vec<Term>, Vec<Pos>) =
                    xs.into_iter().map(|x| self.flat(x, None, out)).unzip();
                let (r, rp) = to.unwrap_or_else(|| (Term::Var(self.fresh()), pos));
                args.push(r.clone());
                arg_pos.push(rp);
                out.push(Lit {
                    pred: f,
                    args,
                    negated: false,
                    pos,
                    arg_pos,
                    body: vec![],
                });
                (r, rp)
            }
        }
    }
    fn fresh(&mut self) -> String {
        loop {
            self.n += 1;
            let x = format!("_{}", self.n);
            if !self.vars.contains(&x) {
                return x;
            }
        }
    }
    /// N = count{…}, S = sum{V : …}, (K, A) = min{K2, A2 : …}: after the =.
    fn aggregate(&mut self, lhs: Side, pos: Pos) -> Result<Lit, DlError> {
        let (Tok::Ident(f), fp) = self.next() else {
            unreachable!()
        };
        self.next();
        let results = match lhs {
            Side::Tuple(ts) => ts,
            Side::One(Ex::T(t, p)) => vec![(t, p)],
            Side::One(_) => {
                return err(
                    pos,
                    format!("{f}{{…}} gives a variable or a value: N = {f}{{…}}"),
                );
            }
        };
        // X, Y : before the body; a body starts otherwise.
        let at = self.i;
        let mut values = vec![];
        let given = loop {
            let Ok(t) = self.term() else { break false };
            values.push(t);
            match self.next().0 {
                Tok::Sym(",") => continue,
                Tok::Sym(":") => break true,
                _ => break false,
            }
        };
        if !given {
            (self.i, values) = (at, vec![]);
        }
        let body = self.body_until("}")?;
        let (args, arg_pos) = results.into_iter().chain(values).unzip();
        let l = Lit {
            pred: format!("{f}{{}}"),
            args,
            negated: false,
            pos,
            arg_pos,
            body,
        };
        match misuse(&l) {
            Some(m) => err(fp, m),
            None => Ok(l),
        }
    }
    fn body(&mut self) -> Result<Vec<Lit>, DlError> {
        self.body_until(".")
    }
    fn body_until(&mut self, end: &str) -> Result<Vec<Lit>, DlError> {
        let mut body = vec![];
        loop {
            let ls = self.literal()?;
            let l = ls.last().expect("a literal");
            let last = if let Some(f) = agg(l) {
                format!("{f}{{…}}")
            } else if OPS.contains(&l.pred.as_str()) || ARITH.contains(&l.pred.as_str()) {
                format!("the comparison {}", if is_cmp(l) { &l.pred } else { "=" })
            } else {
                format!("{}(…)", l.pred)
            };
            body.extend(ls);
            let (t, p) = self.next();
            match t {
                Tok::Sym(",") => continue,
                Tok::Sym(s) if s == end => return Ok(body),
                t => {
                    return err(
                        p,
                        format!(
                            "expected \",\" or \"{end}\" after {last}, found {}",
                            show(&t)
                        ),
                    );
                }
            }
        }
    }
}

impl Parser {
    fn ident(&mut self, what: &str) -> Result<(String, Pos), DlError> {
        match self.next() {
            (Tok::Ident(s), p) => Ok((s, p)),
            (t, p) => err(p, format!("expected {what}, found {}", show(&t))),
        }
    }
    fn decl(&mut self) -> Result<Stmt, DlError> {
        let (name, pos) = self.ident("a predicate's name")?;
        let mut d = Decl {
            name,
            pos,
            places: vec![],
            place_pos: vec![],
            one: false,
            public: false,
            inverse: None,
            readers: None,
            writers: None,
            input: false,
            circle: None,
        };
        self.sym("(", &format!("after decl {}", d.name))?;
        loop {
            let (place, p) = self.ident("a place's name (person: person)")?;
            self.sym(":", &format!("and a type after the place {place} (string, number, boolean, date, any, or a predicate of one place)"))?;
            let (ty, _) = self.ident(
                "a type (string, number, boolean, date, any, or a predicate of one place)",
            )?;
            d.places.push(Place {
                name: place,
                ty: Some(ty),
            });
            d.place_pos.push(p);
            match self.next() {
                (Tok::Sym(","), _) => continue,
                (Tok::Sym(")"), _) => break,
                (t, p) => {
                    return err(
                        p,
                        format!(
                            "expected \",\" or \")\" in decl {}(…), found {}",
                            d.name,
                            show(&t)
                        ),
                    );
                }
            }
        }
        if self.peek() == &Tok::Sym("@") {
            self.next();
            match self.term()? {
                (Term::Val(Val::Str(circle)), _) => d.circle = Some(circle),
                (_, p) => return err(p, "a circle is a string: @\"team\""),
            }
        }
        loop {
            match self.next() {
                (Tok::Sym("."), _) => return Ok(Stmt::Decl(d)),
                (Tok::Ident(w), _) if w == "one" => d.one = true,
                (Tok::Ident(w), _) if w == "public" => d.public = true,
                (Tok::Ident(w), _) if w == "inverse" => {
                    d.inverse = Some(self.ident("the inverse's name")?.0)
                }
                (Tok::Ident(w), _) if w == "readers" => {
                    d.readers = Some(self.ident("the predicate that says who reads it")?.0)
                }
                (Tok::Ident(w), _) if w == "writers" => {
                    d.writers = Some(self.ident("the predicate that says who writes it")?.0)
                }
                (Tok::Ident(w), _) if w == "input" => d.input = true,
                (t, p) => {
                    return err(
                        p,
                        format!(
                            "expected one, public, input, inverse <name>, readers <name>, writers <name> or \".\" after decl {}(…), found {}",
                            d.name,
                            show(&t)
                        ),
                    );
                }
            }
        }
    }
    fn statement(&mut self) -> Result<Stmt, DlError> {
        let pos = self.pos();
        if self.peek() == &Tok::Sym("?-") {
            self.next();
            return Ok(Stmt::Ask {
                body: self.body()?,
                pos,
            });
        }
        if self.peek() == &Tok::Sym(":-") {
            self.next();
            return Ok(Stmt::Constraint {
                body: self.body()?,
                pos,
            });
        }
        if matches!(self.peek(), Tok::Ident(s) if s == "retract")
            && self.toks[self.i + 1].0 == Tok::Sym(":-")
        {
            self.next();
            self.next();
            return Ok(Stmt::RetractConstraint {
                body: self.body()?,
                pos,
            });
        }
        if matches!(self.peek(), Tok::Ident(s) if s == "decl")
            && matches!(self.toks[self.i + 1].0, Tok::Ident(_))
        {
            self.next();
            return self.decl();
        }
        if matches!(self.peek(), Tok::Ident(s) if s == "retract")
            && matches!(self.toks[self.i + 1].0, Tok::Ident(_))
        {
            self.next();
            let fact = self.toks[self.i + 1].0 == Tok::Sym("(");
            let l = self.atom(false)?;
            self.sym(".", &format!("after retract {}", l.pred))?;
            return Ok(if fact {
                Stmt::RetractFact(l)
            } else {
                Stmt::RetractAll { name: l.pred, pos }
            });
        }
        if self.peek() == &Tok::Sym("+") {
            self.next();
            let head = self.atom(false)?;
            self.sym(":-", &format!("after +{}(…)", head.pred))?;
            return Ok(Stmt::Derive(Clause {
                head,
                body: self.body()?,
            }));
        }
        if self.is_term_start() {
            let (t, _) = self.next();
            return err(
                pos,
                format!(
                    "a statement starts with a fact or a rule's head (reach(X, Y) :- …), :-, ?-, decl or retract, not {}",
                    show(&t)
                ),
            );
        }
        let head = self.atom(false)?;
        let (t, tp) = self.next();
        let body = match t {
            Tok::Sym(":-") => self.body()?,
            Tok::Sym(".") => vec![],
            t => {
                return err(
                    tp,
                    format!(
                        "expected \":-\" or \".\" after {}(…), found {}; a query starts with ?-",
                        head.pred,
                        show(&t)
                    ),
                );
            }
        };
        Ok(Stmt::Clause(Clause { head, body }))
    }
}

/// Reads a program. A mistake skips to the
/// statement's end and reading goes on: all of them come back, at most one a statement.
pub fn parse(src: &str) -> Result<Vec<Stmt>, Errs> {
    let (out, errs) = read(src);
    if !errs.is_empty() {
        return Err(Errs(errs));
    }
    Ok(out)
}

/// Reads and checks: the statements read well are checked too, so one run says all it can.
pub fn parse_check(src: &str, v: &Vocab) -> Result<Vec<Stmt>, Errs> {
    let (out, mut errs) = read(src);
    if !out.is_empty()
        && let Err(Errs(e)) = check(&out, v, &declared(&out, v))
    {
        errs.extend(e);
    }
    errs.sort_by_key(|e| (e.pos.line, e.pos.col));
    errs.dedup();
    if !errs.is_empty() {
        return Err(Errs(errs));
    }
    Ok(out)
}

/// Whether a program reads (parse_check's mistakes are then all of the checking, none of the syntax).
pub fn reads(src: &str) -> bool {
    read(src).1.is_empty()
}

fn read(src: &str) -> (Vec<Stmt>, Vec<DlError>) {
    // Bound stack use before recursive parsing and flattening arithmetic. A batch can
    // contain many independent facts without making any one expression deeper.
    if src.len() > 1_048_576 {
        return (
            vec![],
            vec![DlError {
                pos: Pos { line: 1, col: 1 },
                message: "program exceeds 1 MiB".into(),
            }],
        );
    }
    let (toks, mut errs) = lex(src);
    let (mut depth, mut tokens, mut arithmetic, mut statements) = (0_usize, 0, 0, 0);
    for (tok, pos) in &toks {
        tokens += 1;
        match tok {
            Tok::Sym(".") => {
                depth = 0;
                tokens = 0;
                arithmetic = 0;
                statements += 1;
            }
            Tok::Sym("(" | "{") => depth += 1,
            Tok::Sym(")" | "}") => depth = depth.saturating_sub(1),
            // Arithmetic is flattened from a left-associated tree. Even a
            // sequence without parentheses can create a deep recursive walk.
            Tok::Sym("+" | "-" | "*" | "/" | "//") => arithmetic += 1,
            Tok::Ident(name) if name == "mod" => arithmetic += 1,
            Tok::Num(n) if *n < 0.0 => arithmetic += 1,
            Tok::Ident(name) | Tok::Var(name) if name.len() > 63 => {
                return (
                    vec![],
                    vec![DlError {
                        pos: *pos,
                        message: "identifier exceeds 63 bytes".into(),
                    }],
                );
            }
            _ => {}
        }
        if statements > 4096 || depth > 32 || tokens > 512 || arithmetic > 64 {
            return (
                vec![],
                vec![DlError {
                    pos: *pos,
                    message: if statements > 4096 {
                        "program exceeds 4096 statements"
                    } else {
                        "statement is too complex"
                    }
                    .into(),
                }],
            );
        }
    }
    let lexed: HashSet<usize> = errs.iter().map(|e| e.pos.line).collect();
    let vars = toks
        .iter()
        .filter_map(|(t, _)| match t {
            Tok::Var(x) => Some(x.clone()),
            _ => None,
        })
        .collect();
    let mut p = Parser {
        toks,
        i: 0,
        vars,
        n: 0,
    };
    let mut out = vec![];
    while p.peek() != &Tok::End {
        let start = p.i;
        match p.statement() {
            Ok(s) => out.push(s),
            Err(e) => {
                // A line with a stray character already says so; what follows from it is noise.
                if !lexed.contains(&e.pos.line) {
                    errs.push(e);
                }
                if p.i == start {
                    p.next();
                }
                if p.toks[p.i - 1].0 != Tok::Sym(".") {
                    while !matches!(p.peek(), Tok::End | Tok::Sym(".")) {
                        p.next();
                    }
                    p.next();
                }
            }
        }
    }
    if out.is_empty() && errs.is_empty() {
        errs.push(DlError { pos: p.pos(), message: "nothing to do: a fact (works_at(\"alice\", \"acme\").), a rule (reach(X, Y) :- depends(X, Y).), decl, retract or a query (?- reach(X, Y).)".into() });
    }
    errs.sort_by_key(|e| (e.pos.line, e.pos.col));
    (out, errs)
}

// ---------- what there is ----------

/// What a name in SQL is when its facts are read from table fact: 's'works_at. No predicate is written so.
pub const STORED: &str = "'s'";

/// A predicate as the asker sees it: how it was declared, and its rules' clauses. id 0: not kept (yet).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pred {
    pub id: i64,
    pub name: String,
    pub places: Vec<Place>,
    pub one: bool,
    pub public: bool,
    pub inverse: Option<String>,
    /// Predicates of one place, of users' ids: who else reads it, and who of those writes its facts.
    pub readers: Option<String>,
    pub writers: Option<String>,
    pub mine: bool,
    /// The asker may write its facts: it is theirs, or they are in its writers.
    pub writes: bool,
    /// A clause of it uses what the asker cannot see, and is left out: it holds less than its author wrote.
    pub partial: bool,
    /// Its facts come with each ask (decl … input): none are kept, SQL reads it empty.
    pub input: bool,
    /// Its facts are the rows of a view with its name: columns c0, c1, … and the circle and owner of a fact.
    pub view: bool,
    pub clauses: Vec<Clause>,
}

impl Pred {
    /// As a declaration says it; a place not declared without a type.
    pub fn decl(&self) -> String {
        let places = self
            .places
            .iter()
            .map(|p| match &p.ty {
                Some(t) => format!("{}: {t}", p.name),
                None => p.name.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let named = |word: &str, n: &Option<String>| {
            n.as_ref().map_or(String::new(), |n| format!(" {word} {n}"))
        };
        format!(
            "{}({places}){}{}{}{}{}{}",
            self.name,
            if self.one { " one" } else { "" },
            if self.public { " public" } else { "" },
            if self.input { " input" } else { "" },
            named("inverse", &self.inverse),
            named("readers", &self.readers),
            named("writers", &self.writers)
        )
    }
    /// What its rules start with: p(F0, F1) :- 's'p(F0, F1). gives its facts.
    fn facts(&self) -> Clause {
        let p = Pos { line: 1, col: 1 };
        let args: Vec<Term> = (0..self.places.len())
            .map(|i| Term::Var(format!("F'{i}")))
            .collect();
        let lit = |pred: String| Lit {
            pred,
            arg_pos: vec![p; args.len()],
            args: args.clone(),
            negated: false,
            pos: p,
            body: vec![],
        };
        Clause {
            head: lit(self.name.clone()),
            body: vec![lit(format!("{STORED}{}", self.name))],
        }
    }
}

/// What a program may name, as the asker sees it; and the asker's own constraints, each a body that may never hold.
#[derive(Clone, Debug, Default)]
pub struct Vocab(pub Vec<Pred>, pub Vec<Vec<Lit>>);

impl Vocab {
    pub fn get(&self, name: &str) -> Option<&Pred> {
        self.0.iter().find(|p| p.name == name)
    }
    /// The predicates with rules, each first with its facts; one not there has facts only (compile).
    pub fn rules_map(&self) -> HashMap<String, Vec<Clause>> {
        self.0
            .iter()
            .filter(|p| !p.clauses.is_empty())
            .map(|p| {
                (
                    p.name.clone(),
                    std::iter::once(p.facts())
                        .chain(p.clauses.iter().cloned())
                        .collect(),
                )
            })
            .collect()
    }
    /// A kind of things: a predicate of one place, of values. Its place's type; None: not one.
    pub fn thing(&self, name: &str) -> Option<&str> {
        let [place] = &self.get(name)?.places[..] else {
            return None;
        };
        match place.ty.as_deref() {
            Some(t)
                if !TYPES.contains(&t)
                    && t != name
                    && self.get(t).is_some_and(|p| p.places.len() == 1) =>
            {
                None
            }
            Some(t) if TYPES.contains(&t) => Some(t),
            _ => Some("any"),
        }
    }
    /// The type of each predicate's places: as declared; else, in a predicate with rules, what its clauses put there
    /// (colleague(X, Y) :- works_at(X, O), …: a person); else any.
    pub fn types(&self) -> HashMap<String, Vec<String>> {
        let known = |t: &str| TYPES.contains(&t) || self.thing(t).is_some();
        let mut out: HashMap<String, Vec<Option<String>>> = self
            .0
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    p.places
                        .iter()
                        .map(|x| {
                            x.ty.clone()
                                .map(|t| if known(&t) { t } else { "any".into() })
                        })
                        .collect(),
                )
            })
            .collect();
        loop {
            let mut found = vec![];
            for p in &self.0 {
                for c in &p.clauses {
                    for (i, t) in c
                        .head
                        .args
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| out[&p.name].get(*i).is_some_and(Option::is_none))
                    {
                        // What is put there is one of the kind its literal's place is of; person(X) itself says person.
                        let ty = c
                            .body
                            .iter()
                            .filter(|l| !l.negated && !is_op(l))
                            .find_map(|l| {
                                let j = l
                                    .args
                                    .iter()
                                    .position(|a| a == t && matches!(a, Term::Var(_)))?;
                                // A circle comes after the declared places and has no type.
                                let name = base(&l.pred);
                                let ty = out.get(name)?.get(j)?;
                                if self.thing(name).is_some() && name != p.name {
                                    return Some(name.into());
                                }
                                ty.clone()
                            });
                        if let Some(ty) = ty {
                            found.push((p.name.clone(), i, ty));
                        }
                    }
                }
            }
            if found.is_empty() {
                break;
            }
            for (n, i, t) in found {
                out.get_mut(&n).unwrap()[i] = Some(t);
            }
        }
        // A kind whose things are another's (side(P) :- project(P).) is that one: a project. In a circle: any.
        let root = |t: Option<String>| -> String {
            let mut t = t.unwrap_or("any".into());
            for _ in 0..=self.0.len() {
                if TYPES.contains(&t.as_str()) {
                    return t;
                }
                match out.get(&t).and_then(|p| p.first().cloned().flatten()) {
                    Some(u) if u != t && !TYPES.contains(&u.as_str()) => t = u,
                    _ => return t,
                }
            }
            "any".into()
        };
        self.0
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    out[&p.name]
                        .iter()
                        .map(|t| {
                            let t = root(t.clone());
                            if t == p.name { "any".into() } else { t }
                        })
                        .collect(),
                )
            })
            .collect()
    }
    /// The predicates whose facts say what `name` holds: itself and all its rules use, however far.
    pub fn needs(&self, name: &str) -> Vec<i64> {
        let mut names = vec![name];
        let mut i = 0;
        while i < names.len() {
            for (l, _) in self
                .get(names[i])
                .into_iter()
                .flat_map(|p| &p.clauses)
                .flat_map(|c| deep(&c.body))
            {
                if !is_op(l) && !names.contains(&base(&l.pred)) {
                    names.push(base(&l.pred));
                }
            }
            i += 1;
        }
        names
            .iter()
            .filter_map(|n| self.get(n))
            .map(|p| p.id)
            .collect()
    }
    /// The language and what there is: for an agent before its first program.
    pub fn guide(&self, user: &str) -> String {
        let mut s = format!("{GUIDE}\nYou are the user \"{user}\".");
        s.push_str(if self.0.is_empty() {
            "\nNo predicates yet."
        } else {
            "\nVisible predicates and their rules:"
        });
        for p in &self.0 {
            s.push_str(&format!(
                "\n{}{}",
                p.decl(),
                if p.mine {
                    " % yours"
                } else if p.writes {
                    " % you may write its facts"
                } else {
                    ""
                }
            ));
            for c in &p.clauses {
                s.push_str(&format!("\n  {}", print_clause(c)));
            }
        }
        if !self.1.is_empty() {
            s.push_str("\nYour constraints:");
        }
        for c in &self.1 {
            s.push_str(&format!("\n{}", print_constraint(c)));
        }
        s
    }
}

/// Core syntax only. The host decides which declarations and writes are available.
pub const GUIDE: &str = r#"Datalog statements end in a dot. Variables start with an uppercase
letter. Use _ to ignore a value and % to start a comment. Literals are strings in double
quotes, numbers, true and false.

decl depends(task: string, dependency: string).
depends("a", "b").
reach(X, Y) :- depends(X, Y).
reach(X, Z) :- reach(X, Y), depends(Y, Z).
?- reach("a", Y).

Clauses of a rule are alternatives. Commas join conditions. Negation and aggregates
require stratification. The host controls access to predicates and facts."#;

/// The closest names, for "did you mean".
fn near(name: &str, names: &[String]) -> Vec<String> {
    let d = |a: &str, b: &str| {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut r: Vec<usize> = (0..=b.len()).collect();
        for i in 1..=a.len() {
            let mut prev = r[0];
            r[0] = i;
            for j in 1..=b.len() {
                let t = r[j];
                r[j] = (r[j] + 1)
                    .min(r[j - 1] + 1)
                    .min(prev + usize::from(a[i - 1] != b[j - 1]));
                prev = t;
            }
        }
        r[b.len()]
    };
    // The nearest by edits, if any is near; else those that begin alike.
    let close: Vec<(usize, &String)> = names
        .iter()
        .map(|n| (d(name, n), n))
        .filter(|(k, n)| *k <= (n.chars().count() / 4).max(1))
        .collect();
    if let Some(best) = close.iter().map(|(k, _)| *k).min() {
        return close
            .into_iter()
            .filter(|(k, _)| *k == best)
            .map(|(_, n)| n.clone())
            .collect();
    }
    names
        .iter()
        .filter(|n| name.len() > 2 && (n.starts_with(name) || name.starts_with(n.as_str())))
        .cloned()
        .collect()
}

pub fn vars_of(l: &Lit) -> impl Iterator<Item = &str> {
    l.args.iter().filter_map(|a| match a {
        Term::Var(v) if v != "_" => Some(v.as_str()),
        _ => None,
    })
}

/// The variables a body binds: those in its positive literals, = with one side bound, a builtin's outputs once its
/// inputs are, an aggregate's results; `outer`: known before it.
fn bound_vars(body: &[Lit], outer: &HashSet<String>) -> HashSet<String> {
    let mut b: HashSet<String> = outer
        .iter()
        .cloned()
        .chain(
            body.iter()
                .filter(|l| !l.negated && !is_op(l))
                .flat_map(|l| vars_of(l).map(String::from)),
        )
        .collect();
    loop {
        let before = b.len();
        for l in body.iter().filter(|l| !l.negated) {
            let known = |t: &Term| match t {
                Term::Var(v) => b.contains(v),
                Term::Val(_) => true,
            };
            let ready = if l.pred == "=" {
                l.args.iter().any(known)
            } else if let Some(k) = inputs(l) {
                l.args[..k.min(l.args.len())].iter().all(known)
            } else {
                agg(l).is_some()
            };
            if ready {
                let new: Vec<String> = binds(l).into_iter().map(String::from).collect();
                b.extend(new);
            }
        }
        if b.len() == before {
            return b;
        }
    }
}

type ScalarTypes = HashMap<String, &'static str>;

fn scalar_of(term: &Term, vars: &ScalarTypes) -> Option<&'static str> {
    match term {
        Term::Var(x) => vars.get(x).copied(),
        Term::Val(Val::Num(_)) => Some("number"),
        Term::Val(Val::Bool(_)) => Some("boolean"),
        Term::Val(Val::Str(_)) => Some("string"),
    }
}

/// Check known scalar representations, including entity IDs. A dynamic place
/// (`any`) cannot prove a mismatch. Dates are encoded as strings.
fn rule_types(
    v: &Vocab,
    body: &[Lit],
    head: Option<&Lit>,
    mut vars: ScalarTypes,
) -> Result<ScalarTypes, Errs> {
    let known = vars.keys().cloned().collect();
    for l in order(body, &known, &|_| false).iter().chain(head) {
        if l.negated {
            continue;
        }
        let expected = match l.pred.as_str() {
            "=" => vec![l.args.iter().find_map(|t| scalar_of(t, &vars)); 2],
            "word_of" => vec![Some("string"), Some("number"), Some("string")],
            "hash" => vec![Some("string"), Some("number")],
            "same" | "includes" => vec![Some("string"); 2],
            "rnd" | "concat" => {
                let mut types = vec![None; l.args.len().saturating_sub(1)];
                types.push(Some(if l.pred == "rnd" { "number" } else { "string" }));
                types
            }
            p if ARITH.contains(&p) => vec![Some("number"); l.args.len()],
            _ if is_cmp(l) => continue,
            _ if agg(l).is_some() => {
                // Inner locals belong only to this aggregate. Tuple min/max
                // return each input's own type, count/sum/product a number.
                let local = rule_types(v, &l.body, None, vars.clone())?;
                let inputs = agg_parts(l).1.iter().map(|t| scalar_of(t, &local));
                match agg(l) {
                    Some("min" | "max") => inputs.collect(),
                    op if matches!(op, Some("sum" | "product"))
                        && inputs.flatten().any(|ty| ty != "number") =>
                    {
                        return err(
                            l.pos,
                            format!("incompatible input to {}: expected number", l.pred),
                        );
                    }
                    _ => vec![Some("number")],
                }
            }
            _ => {
                let Some(pred) = v.get(base(&l.pred)) else {
                    continue;
                };
                pred.places
                    .iter()
                    .map(|p| {
                        let ty = p.ty.as_deref()?;
                        match v.thing(ty).unwrap_or(ty) {
                            "number" => Some("number"),
                            "boolean" => Some("boolean"),
                            "string" | "date" => Some("string"),
                            _ => None,
                        }
                    })
                    .chain(l.pred.ends_with('@').then_some(Some("string")))
                    .collect()
            }
        };
        for ((term, pos), required) in l.args.iter().zip(&l.arg_pos).zip(expected) {
            let Some(required) = required else { continue };
            if let Some(actual) = scalar_of(term, &vars) {
                if actual != required {
                    return err(
                        *pos,
                        format!(
                            "incompatible types in {}: expected {required}, got {actual}",
                            l.pred
                        ),
                    );
                }
            } else if let Term::Var(x) = term
                && x != "_"
            {
                vars.insert(x.clone(), required);
            }
        }
    }
    Ok(vars)
}

/// Checks a body: every name exists with its places, every variable is bound where it must be. `outer`: the variables
/// known before it (an aggregate's, from the rest of its body).
fn check_body(
    v: &Vocab,
    body: &[Lit],
    head: Option<&Lit>,
    outer: &HashSet<String>,
) -> Result<(), Errs> {
    let mut errs = vec![];
    for l in body {
        if let Some(m) = misuse(l) {
            errs.push(DlError {
                pos: l.pos,
                message: m,
            });
            continue;
        }
        if is_op(l) {
            continue;
        }
        let name = base(&l.pred);
        let Some(arity) = v.get(name).filter(|p| !p.partial).map(|p| p.places.len()) else {
            let mut all: Vec<String> = v.0.iter().map(|p| p.name.clone()).collect();
            all.sort();
            let n = near(name, &all);
            let mean = if n.is_empty() {
                String::new()
            } else {
                format!("did you mean {}? ", n.join(" or "))
            };
            errs.push(DlError {
                pos: l.pos,
                message: format!(
                    "no predicate {name}: {mean}there are {}",
                    if all.is_empty() {
                        "none".into()
                    } else {
                        all.join(", ")
                    }
                ),
            });
            continue;
        };
        let given = l.args.len() - usize::from(l.pred.ends_with('@'));
        if given != arity {
            errs.push(DlError {
                pos: l.pos,
                message: format!(
                    "{name} takes {arity} place{}, here {given}",
                    if arity == 1 { "" } else { "s" },
                ),
            });
        } else if let Err(message) = unfold(l, v) {
            errs.push(DlError {
                pos: l.pos,
                message,
            });
        }
    }
    let bound = bound_vars(body, outer);
    let mut bad = |pos: Pos, m: String| errs.push(DlError { pos, message: m });
    let mut inner = vec![];
    for l in body {
        if let Some(f) = agg(l) {
            let sh = shared(l, body);
            let head_only = head
                .into_iter()
                .flat_map(vars_of)
                .find(|x| inner_vars(l).contains(x) && !sh.contains(x));
            if let Some(x) = head_only {
                bad(
                    l.pos,
                    format!(
                        "{x} is in the head and in {f}{{…}} only: a variable outside it needs a positive literal outside it"
                    ),
                );
            }
            for x in sh.iter().filter(|x| !bound.contains(**x)) {
                bad(
                    l.pos,
                    format!(
                        "{x} is in {f}{{…}} and outside it: it needs a positive literal outside that gives it"
                    ),
                );
            }
            let known: HashSet<String> = sh.iter().map(|x| x.to_string()).collect();
            let within = bound_vars(&l.body, &known);
            for (t, p) in l.args.iter().zip(&l.arg_pos).skip(agg_parts(l).0.len()) {
                if let Term::Var(x) = t
                    && (x == "_" || !within.contains(x))
                {
                    bad(
                        *p,
                        format!("{x} in {f}{{…}} is in no positive literal of its body"),
                    );
                }
            }
            inner.push((&l.body, known));
            continue;
        }
        let cmp = is_cmp(l);
        let given = inputs(l).unwrap_or(0);
        for (j, (t, p)) in l.args.iter().zip(&l.arg_pos).enumerate() {
            if let Term::Var(x) = t {
                if x == "_" && (cmp || j < given || l.negated && given > 0 && l.pred != "word_of") {
                    bad(
                        *p,
                        if cmp {
                            "_ is any value: it cannot be compared".into()
                        } else {
                            format!("_ is any value: {} needs one", l.pred)
                        },
                    );
                    continue;
                }
                let must = l.negated || cmp || j < given;
                if must && x != "_" && !bound.contains(x) {
                    let why = if l.negated {
                        format!("not {}(…)", l.pred)
                    } else if cmp {
                        format!("the comparison {}", l.pred)
                    } else {
                        format!("{}(…)", l.pred)
                    };
                    bad(
                        *p,
                        format!(
                            "{x} in {why} is in no other literal: a variable needs a positive literal that gives it"
                        ),
                    );
                }
            }
        }
    }
    if let Some(h) = head {
        for (t, p) in h.args.iter().zip(&h.arg_pos) {
            if let Term::Var(x) = t {
                if x == "_" {
                    bad(
                        *p,
                        format!("_ in the head of {}: name the variable", h.pred),
                    );
                } else if !bound.contains(x) {
                    bad(
                        *p,
                        format!(
                            "{x} in the head of {} is in no positive literal of its body",
                            h.pred
                        ),
                    );
                }
            }
        }
    }
    for (b, known) in inner {
        if let Err(Errs(e)) = check_body(v, b, None, &known) {
            errs.extend(e);
        }
    }
    if errs.is_empty() {
        if head.is_some() && !body.is_empty() {
            rule_types(v, body, head, HashMap::new())?;
        }
        Ok(())
    } else {
        Err(Errs(errs))
    }
}

/// What a program does to the rules (Vocab::rules_map): in order, a clause with a body replaces the kept rule of its
/// name the first time. A fact is a clause only when it is not kept (`v`: with the program's own, declared()).
pub fn apply(
    rules: &mut HashMap<String, Vec<Clause>>,
    replaced: &mut HashSet<String>,
    c: &Clause,
    v: &Vocab,
) {
    let name = &c.head.pred;
    let first = !c.body.is_empty() && replaced.insert(name.clone());
    if first || !rules.contains_key(name) {
        let given = rules
            .remove(name)
            .into_iter()
            .flatten()
            .filter(|c| c.body.is_empty());
        rules.insert(
            name.clone(),
            v.get(name)
                .map(Pred::facts)
                .into_iter()
                .chain(given)
                .collect(),
        );
    }
    rules.get_mut(name).unwrap().push(c.clone());
}

/// The vocabulary with what the program declares, and what its facts and rules use undeclared: their places are named
/// as the first clause's variables (kid(Who) :- …: who), or a, b, c.
pub fn declared(stmts: &[Stmt], v: &Vocab) -> Vocab {
    let mut v = v.clone();
    for s in stmts {
        let Stmt::Decl(d) = s else { continue };
        let i =
            v.0.iter()
                .position(|p| p.name == d.name)
                .unwrap_or_else(|| {
                    v.0.push(Pred {
                        name: d.name.clone(),
                        mine: true,
                        writes: true,
                        ..Default::default()
                    });
                    v.0.len() - 1
                });
        let p = &mut v.0[i];
        (p.places, p.one, p.public, p.inverse, p.input) = (
            d.places.clone(),
            d.one,
            d.public,
            d.inverse.clone(),
            d.input,
        );
        (p.readers, p.writers) = (d.readers.clone(), d.writers.clone());
    }
    for s in stmts {
        let Stmt::Clause(Clause { head, .. }) = s else {
            continue;
        };
        if v.get(&head.pred).is_some() {
            continue;
        }
        let names: Vec<String> = head
            .args
            .iter()
            .map(|t| match t {
                Term::Var(x) => x.trim_matches('_').to_lowercase(),
                Term::Val(_) => String::new(),
            })
            .collect();
        let good = names
            .iter()
            .enumerate()
            .all(|(i, n)| place_name(n) && !names[..i].contains(n));
        let places = names
            .into_iter()
            .enumerate()
            .map(|(i, n)| Place {
                name: if good { n } else { letter(i) },
                ty: None,
            })
            .collect();
        v.0.push(Pred {
            name: head.pred.clone(),
            places,
            mine: true,
            writes: true,
            ..Default::default()
        });
    }
    v
}

fn letter(i: usize) -> String {
    if i < 26 {
        char::from(b'a' + i as u8).to_string()
    } else {
        format!("a{i}")
    }
}

/// A place is an argument in GraphQL, beside limit; underscores go there, so a_b and ab would be one.
fn place_name(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_lowercase()) && !n.contains('_') && n != "limit"
}

/// Checks a declaration against the vocabulary it is in.
fn check_decl(d: &Decl, old: &Vocab, v: &Vocab) -> Result<(), Errs> {
    let mut errs = vec![];
    let mut bad = |pos: Pos, m: String| errs.push(DlError { pos, message: m });
    if reserved(&d.name) {
        bad(
            d.pos,
            format!("{} is a word of the language: name yours otherwise", d.name),
        );
    }
    if let Some(p) = old.get(&d.name) {
        if !p.mine {
            bad(
                d.pos,
                format!("{} is someone else's: name yours otherwise", d.name),
            );
        }
        if p.places.len() != d.places.len() {
            bad(
                d.pos,
                format!(
                    "{} has {} places, here {}: retract it first, in a program of its own",
                    d.name,
                    p.places.len(),
                    d.places.len()
                ),
            );
        }
    }
    for (i, (p, pos)) in d.places.iter().zip(&d.place_pos).enumerate() {
        let same = |n: &str| {
            n.replace('_', "")
                .eq_ignore_ascii_case(&p.name.replace('_', ""))
        };
        if p.name == "limit" {
            bad(
                *pos,
                "a place is not named limit: that is an argument in GraphQL".into(),
            );
        }
        if d.places[..i].iter().any(|q| same(&q.name)) {
            bad(
                *pos,
                format!("two places of {} are named {}", d.name, p.name),
            );
        }
        let ty = p.ty.as_deref().unwrap_or("any");
        // A rule's inferred unary type can resolve to another kind. Only an explicit
        // scalar key is stable enough for both SQL storage and GraphQL references.
        if !TYPES.contains(&ty)
            && (v.thing(ty).is_none()
                || ty == d.name
                || v.get(ty).is_some_and(|kind| kind.places[0].ty.is_none()))
        {
            bad(
                *pos,
                format!(
                    "no type {ty}: {}, or a predicate of one place, of values (decl {ty}(name: string).)",
                    TYPES.join(", ")
                ),
            );
        }
    }
    if let Some(i) = &d.inverse {
        if d.places.len() != 2 {
            bad(d.pos, "inverse is for two places".into());
        }
        if i == "id"
            || v.get(i).is_some()
            || v.0
                .iter()
                .any(|p| p.name != d.name && p.inverse.as_ref() == Some(i))
        {
            bad(d.pos, format!("inverse {i}: the name is taken"));
        }
    }
    for (word, g) in [("readers", &d.readers), ("writers", &d.writers)] {
        let Some(g) = g else { continue };
        match v.get(g) {
            None => bad(d.pos, format!("{word} {g}: no predicate {g}")),
            Some(p) if p.places.len() != 1 => bad(
                d.pos,
                format!(
                    "{word} {g}: it has {} places, not one, of users' ids",
                    p.places.len()
                ),
            ),
            Some(p) if !p.mine && !p.public => {
                bad(d.pos, format!("{word} {g}: it is neither yours nor public"))
            }
            _ => {}
        }
    }
    if d.public && d.readers.is_some() {
        bad(d.pos, "public is for all to read: no readers".into());
    }
    if d.one && d.places.len() < 2 {
        bad(
            d.pos,
            "one is for two places or more: the last has one value for the others".into(),
        );
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(Errs(errs))
    }
}

/// Checks a whole program against what there is (`old`; `v`: with what it declares), statement by statement, as it
/// will run. The values' types are the database's to check (misfit).
pub fn check(stmts: &[Stmt], old: &Vocab, v: &Vocab) -> Result<(), Errs> {
    let mut rules = v.rules_map();
    let mut replaced = HashSet::new();
    let mut retracted: Vec<(String, Pos)> = vec![];
    let mut constraints = v.1.clone();
    let mut errs = vec![];
    for s in stmts {
        if errs.len() >= MAX_ERRS {
            return Err(Errs(errs));
        }
        let gone = |name: &str, pos: Pos| -> Result<(), Errs> {
            if retracted.iter().any(|(n, _)| n == name) {
                return err(
                    pos,
                    format!("{name} is retracted above: use it anew in a program of its own"),
                );
            }
            Ok(())
        };
        let head = |h: &Lit, fact: bool| -> Result<&Pred, Errs> {
            gone(&h.pred, h.pos)?;
            if h.pred.ends_with('@') {
                return err(
                    h.pos,
                    "a circle is for a stored fact, not for a temporary one",
                );
            }
            if reserved(&h.pred) {
                return err(
                    h.pos,
                    format!("{} is a word of the language: name yours otherwise", h.pred),
                );
            }
            let Some(p) = v.get(&h.pred) else {
                return err(h.pos, format!("no predicate {}", h.pred));
            };
            if !p.mine && !(fact && p.writes) {
                return err(
                    h.pos,
                    format!("{} is someone else's: name yours otherwise", h.pred),
                );
            }
            if fact && p.input {
                return err(
                    h.pos,
                    format!(
                        "{} is input: its facts come with each ask, none are kept",
                        h.pred
                    ),
                );
            }
            if h.args.is_empty() {
                return err(
                    h.pos,
                    format!("{} says nothing: a predicate has a place or more", h.pred),
                );
            }
            if h.args.len() != p.places.len() {
                return err(
                    h.pos,
                    format!(
                        "{} has {} place{}, here {}",
                        h.pred,
                        p.places.len(),
                        if p.places.len() == 1 { "" } else { "s" },
                        h.args.len()
                    ),
                );
            }
            Ok(p)
        };
        let ground = |l: &Lit| -> Result<(), Errs> {
            match l.args.iter().zip(&l.arg_pos).find_map(|(t, p)| match t {
                Term::Var(x) => Some((x, p)),
                _ => None,
            }) {
                Some((x, p)) => err(
                    *p,
                    format!(
                        "a fact has no variables: {} needs a value for {x}, or a body that gives it",
                        l.pred
                    ),
                ),
                None => Ok(()),
            }
        };
        let mut one = || -> Result<Option<(String, Pos)>, Errs> {
            match s {
                Stmt::Decl(d) => {
                    gone(&d.name, d.pos)?;
                    check_decl(d, old, v)?;
                }
                Stmt::Clause(c) => {
                    head(&c.head, c.body.is_empty())?;
                    if c.body.is_empty() {
                        ground(&c.head)?;
                    } else {
                        for (l, _) in deep(&c.body) {
                            gone(base(&l.pred), l.pos)?;
                        }
                        check_body(v, &c.body, Some(&c.head), &HashSet::new())?;
                    }
                    apply(&mut rules, &mut replaced, c, v);
                }
                Stmt::RetractAll { name, pos } => {
                    gone(name, *pos)?;
                    let Some(p) = v.get(name) else {
                        return err(*pos, format!("no predicate {name}"));
                    };
                    if !p.mine {
                        return err(*pos, format!("{name} is someone else's"));
                    }
                    rules.remove(name);
                    return Ok(Some((name.clone(), *pos)));
                }
                // Whether there is one the database says: one over a predicate since made private is not in v.
                Stmt::RetractConstraint { body, .. } => {
                    check_body(v, body, None, &HashSet::new())?;
                    constraints.retain(|c| print_constraint(c) != print_constraint(body));
                }
                // The facts it gives are checked when they are written.
                Stmt::Derive(c) => check_body(v, &c.body, Some(&c.head), &HashSet::new())?,
                Stmt::RetractFact(l) => {
                    head(l, true)?;
                    ground(l)?;
                }
                Stmt::Ask { body, pos } | Stmt::Constraint { body, pos } => {
                    for (l, _) in deep(body) {
                        gone(base(&l.pred), l.pos)?;
                    }
                    check_body(v, body, None, &HashSet::new())?;
                    if matches!(s, Stmt::Constraint { .. }) {
                        constraints.push(body.clone());
                    }
                    strata(
                        &rules,
                        &deep(body)
                            .iter()
                            .map(|(l, _)| l.pred.clone())
                            .collect::<Vec<_>>(),
                    )
                    .map_err(|m| DlError {
                        pos: *pos,
                        message: m,
                    })?;
                }
            }
            Ok(None)
        };
        match one() {
            Ok(r) => retracted.extend(r),
            Err(Errs(e)) => errs.extend(e),
        }
    }
    if !errs.is_empty() {
        return Err(Errs(errs));
    }
    // unfold() knows the kept rules. One of this program computes its rows too.
    for s in stmts {
        let (Stmt::Clause(Clause { body, .. })
        | Stmt::Ask { body, .. }
        | Stmt::Constraint { body, .. }) = s
        else {
            continue;
        };
        if let Some((l, _)) = deep(body).into_iter().find(|(l, _)| {
            l.pred.strip_suffix('@').is_some_and(|name| {
                stmts.iter().any(
                    |s| matches!(s, Stmt::Clause(c) if !c.body.is_empty() && c.head.pred == name),
                )
            })
        }) {
            return err(
                l.pos,
                format!(
                    "{} is a rule: what it computes has no circle",
                    base(&l.pred)
                ),
            );
        }
    }
    // A retracted predicate may not stay in use; rules that use each other go in one program.
    for (name, pos) in &retracted {
        if let Some((user, _)) = rules.iter().find(|(_, cs)| {
            cs.iter()
                .any(|c| deep(&c.body).iter().any(|(l, _)| base(&l.pred) == name))
        }) {
            errs.push(DlError { pos: *pos, message: format!("{name} is used by the rule {user}: retract or change {user} too, in this program") });
        }
        if let Some(p) = v.0.iter().find(|p| {
            [&p.readers, &p.writers].contains(&&Some(name.clone()))
                && !retracted.iter().any(|(n, _)| n == &p.name)
        }) {
            errs.push(DlError { pos: *pos, message: format!("{name} says who reads or writes {0}: retract or declare {0} otherwise too, in this program", p.name) });
        }
        if let Some(c) = constraints
            .iter()
            .find(|c| deep(c).iter().any(|(l, _)| base(&l.pred) == name))
        {
            errs.push(DlError {
                pos: *pos,
                message: format!(
                    "{name} is used by the constraint {0}: retract {0} too, in this program",
                    print_constraint(c)
                ),
            });
        }
    }
    if !errs.is_empty() {
        return Err(Errs(errs));
    }
    strata(&rules, &rules.keys().cloned().collect::<Vec<_>>()).map_err(|m| DlError {
        pos: stmts
            .last()
            .map(Stmt::pos)
            .unwrap_or(Pos { line: 1, col: 1 }),
        message: m,
    })?;
    Ok(())
}

// ---------- groups ----------

/// The rules a goal needs, in the order to compute them: each a group of rules that need each other.
/// Reject recursion through negation or aggregates. A recursive step cannot
/// concatenate strings, and arithmetic in a recursive step requires a numeric guard.
pub fn strata(
    rules: &HashMap<String, Vec<Clause>>,
    goal: &[String],
) -> Result<Vec<Vec<String>>, String> {
    let deps = |r: &str| -> Vec<(String, bool)> {
        rules
            .get(r)
            .into_iter()
            .flatten()
            .flat_map(|c| deep(&c.body))
            .filter(|(l, _)| rules.contains_key(&l.pred))
            .map(|(l, inside)| (l.pred.clone(), l.negated || inside))
            .collect()
    };
    // Bound the DFS call stack before descending into user-defined rules.
    struct T<'a> {
        index: HashMap<String, usize>,
        low: HashMap<String, usize>,
        stack: Vec<String>,
        on: HashSet<String>,
        out: Vec<Vec<String>>,
        n: usize,
        deps: &'a dyn Fn(&str) -> Vec<(String, bool)>,
    }
    fn visit(t: &mut T, r: &str, depth: usize) -> Result<(), String> {
        if depth > 128 {
            return Err("rule dependency depth exceeds 128".into());
        }
        t.index.insert(r.into(), t.n);
        t.low.insert(r.into(), t.n);
        t.n += 1;
        t.stack.push(r.into());
        t.on.insert(r.into());
        for (d, _) in (t.deps)(r) {
            if !t.index.contains_key(&d) {
                visit(t, &d, depth + 1)?;
                let l = t.low[&d].min(t.low[r]);
                t.low.insert(r.into(), l);
            } else if t.on.contains(&d) {
                let l = t.index[&d].min(t.low[r]);
                t.low.insert(r.into(), l);
            }
        }
        if t.low[r] == t.index[r] {
            let mut c = vec![];
            loop {
                let x = t.stack.pop().unwrap();
                t.on.remove(&x);
                c.push(x.clone());
                if x == r {
                    break;
                }
            }
            c.sort();
            t.out.push(c);
        }
        Ok(())
    }
    let mut t = T {
        index: HashMap::new(),
        low: HashMap::new(),
        stack: vec![],
        on: HashSet::new(),
        out: vec![],
        n: 0,
        deps: &deps,
    };
    for g in goal.iter().filter(|g| rules.contains_key(*g)) {
        if !t.index.contains_key(g) {
            visit(&mut t, g, 1)?;
        }
    }
    for c in &t.out {
        for r in c {
            if let Some((d, _)) = deps(r).into_iter().find(|(d, neg)| *neg && c.contains(d)) {
                return Err(format!(
                    "{r} needs not {d} or an aggregate of it, and {d} needs {r}: negation cannot go through recursion, nor can an aggregate"
                ));
            }
            // A clause of the recursion that makes a value: a comparison with a number must bound it, as N < 40.
            // shortcut: the direction is not checked (M = N - 1, M < 40 still runs away); the query timeout bounds execution.
            // Add a monotonicity check if this becomes a common error.
            let bounded = |b: &[Lit]| {
                b.iter().any(|l| {
                    ["<", "<=", ">", ">="].contains(&l.pred.as_str())
                        && l.args.iter().any(|t| matches!(t, Term::Val(Val::Num(_))))
                        && l.args.iter().any(|t| matches!(t, Term::Var(x) if x != "_"))
                })
            };
            for cl in &rules[r] {
                if !cl.body.iter().any(|l| c.contains(&l.pred)) {
                    continue;
                }
                // A numeric guard does not limit the size of a string in each row.
                if deep(&cl.body).iter().any(|(l, _)| l.pred == "concat") {
                    return Err(format!("{r}: concat is not allowed in a recursive step"));
                }
                if cl.body.iter().any(|l| ARITH.contains(&l.pred.as_str())) && !bounded(&cl.body) {
                    return Err(format!(
                        "{r} makes new values in a recursion, with no bound: compare one with a number, as N < 40 ({})",
                        print_clause(cl)
                    ));
                }
            }
        }
    }
    Ok(t.out) // Tarjan gives each group after the groups it needs
}

/// Not a predicate: a comparison, a builtin or an aggregate.
pub fn is_op(l: &Lit) -> bool {
    is_cmp(l) || inputs(l).is_some() || agg(l).is_some()
}

pub fn is_cmp(l: &Lit) -> bool {
    OPS.contains(&l.pred.as_str())
}

// ---------- into SQL ----------

/// A body in the order SQL takes it: positive literals as written; each =, comparison, not, builtin and aggregate as
/// soon as it can: a builtin once its inputs are known, an aggregate once the variables it shares are.
pub fn order(body: &[Lit], known: &HashSet<String>, rule: &dyn Fn(&str) -> bool) -> Vec<Lit> {
    let mut bound: HashSet<String> = known.clone();
    let mut wait: Vec<&Lit> = body.iter().filter(|l| l.negated || is_op(l)).collect();
    let mut out = vec![];
    let flush = |out: &mut Vec<Lit>, wait: &mut Vec<&Lit>, bound: &mut HashSet<String>| loop {
        let known = |t: &Term| match t {
            Term::Var(x) => x == "_" || bound.contains(x),
            Term::Val(_) => true,
        };
        let ready = |l: &Lit| match (agg(l), inputs(l)) {
            (Some(_), _) => shared(l, body).iter().all(|x| bound.contains(*x)),
            (_, Some(k)) if !l.negated => l.args[..k.min(l.args.len())].iter().all(known),
            _ if l.pred == "=" => l.args.iter().any(known),
            _ => l.args.iter().all(known),
        };
        let Some(i) = wait.iter().position(|l| ready(l)) else {
            return;
        };
        let l = wait.remove(i);
        bound.extend(binds(l).into_iter().map(String::from));
        out.push(l.clone());
    };
    flush(&mut out, &mut wait, &mut bound);
    // Next a positive literal that shares a known variable, so that nothing is multiplied by a constant's matches.
    // Of those the one with the most places known, a base one before a rule: a rule then gets asked with
    // all that can be known (magic sets), as Soufflé's SIPS does; ties as written.
    let mut todo: Vec<&Lit> = body.iter().filter(|l| !l.negated && !is_op(l)).collect();
    while !todo.is_empty() {
        let known = |l: &Lit| {
            l.args
                .iter()
                .filter(|t| match t {
                    Term::Var(x) => bound.contains(x),
                    Term::Val(_) => true,
                })
                .count()
        };
        let joined = |l: &Lit| vars_of(l).any(|x| bound.contains(x));
        let i = (0..todo.len())
            .max_by_key(|&i| {
                let k = known(todo[i]);
                (
                    joined(todo[i]),
                    k,
                    usize::from(k > 0 && !rule(&todo[i].pred)),
                    usize::MAX - i,
                )
            })
            .unwrap();
        let l = todo.remove(i);
        out.push(l.clone());
        bound.extend(vars_of(l).map(String::from));
        flush(&mut out, &mut wait, &mut bound);
    }
    out.extend(wait.into_iter().cloned());
    out
}

fn adorned(r: &str, a: &[bool]) -> String {
    format!(
        "{r}'{}",
        a.iter()
            .map(|b| if *b { 'b' } else { 'f' })
            .collect::<String>()
    )
}

fn pick<T: Clone>(xs: &[T], a: &[bool]) -> Vec<T> {
    xs.iter()
        .zip(a)
        .filter(|(_, b)| **b)
        .map(|(x, _)| x.clone())
        .collect()
}

/// Magic sets: a rule asked with a known place (reach("a", Y)) is computed only from there. Each rule literal with
/// places known gets a copy of the rule, r'bf, guarded by 'm'r'bf: what it is asked with, itself rules.
struct Magic<'a> {
    rules: &'a HashMap<String, Vec<Clause>>,
    out: HashMap<String, Vec<Clause>>,
    todo: Vec<(String, Vec<bool>)>,
    seen: HashSet<String>,
}

impl Magic<'_> {
    fn rule(&self, l: &Lit) -> bool {
        self.rules.contains_key(&l.pred)
    }
    fn want(&mut self, r: &str, a: Vec<bool>) {
        let plain = !a.iter().any(|b| *b);
        let name = if plain { r.to_string() } else { adorned(r, &a) };
        if !self.seen.insert(name.clone()) {
            return;
        }
        self.out.entry(name).or_default();
        // Queue unbound dependencies too. Even a plain query can name a very long rule chain.
        self.todo.push((r.into(), if plain { vec![] } else { a }));
    }
    fn body(&mut self, body: &[Lit], mut bound: HashSet<String>, guard: Option<Lit>) -> Vec<Lit> {
        let mut out: Vec<Lit> = guard.into_iter().collect();
        let rules = self.rules;
        for mut l in order(body, &bound, &|p| rules.contains_key(p)) {
            // An aggregate's body is asked whole, as under not.
            for (i, _) in deep(&l.body) {
                if self.rule(i) {
                    self.want(&i.pred, vec![]);
                }
            }
            if self.rule(&l) {
                let a: Vec<bool> = l
                    .args
                    .iter()
                    .map(|t| match t {
                        Term::Val(_) => true,
                        Term::Var(x) => bound.contains(x),
                    })
                    .collect();
                // Facts only, or made whole already (asked with nothing known): a copy per question would only repeat it.
                let whole = self.rules[&l.pred].iter().all(|c| c.body.is_empty())
                    || self.seen.contains(&l.pred);
                if l.negated || whole || !a.iter().any(|b| *b) {
                    self.want(&l.pred, vec![]);
                } else {
                    let name = adorned(&l.pred, &a);
                    let m = Lit {
                        pred: format!("'m'{name}"),
                        args: pick(&l.args, &a),
                        negated: false,
                        pos: l.pos,
                        arg_pos: pick(&l.arg_pos, &a),
                        body: vec![],
                    };
                    // 'm'r'bf(X) :- 'm'r'bf(X). adds nothing: left recursion asks itself what it was asked.
                    let same =
                        matches!(out.as_slice(), [g] if g.pred == m.pred && g.args == m.args);
                    let e = self.out.entry(m.pred.clone()).or_default();
                    if !same {
                        e.push(Clause {
                            head: m,
                            body: out.clone(),
                        });
                    }
                    self.want(&l.pred, a);
                    l.pred = name;
                }
            }
            bound.extend(binds(&l).into_iter().map(String::from));
            out.push(l);
        }
        out
    }
}

impl Magic<'_> {
    /// A chain: r recurses only into itself, and its free places pass through unchanged (rtc(X, Y) :- arc(X, Z),
    /// rtc(Z, Y). asked with X known, or tc(X, Y) :- tc(X, Z), arc(Z, Y). with Y known). Magic alone would compute r
    /// for every node on the way; instead the asked node S walks the chain, 'c'r'a(S, B), and the exit clauses end it:
    /// r'a(S, F) :- 'c'r'a(S, B), exit(B, F). Each asked node costs one walk (Naughton, Ramakrishnan, Sagiv, Ullman 1989).
    fn chain(&mut self, r: &str, a: &[bool]) -> bool {
        let cs = &self.rules[r];
        let group = strata(self.rules, &[r.to_string()])
            .ok()
            .and_then(|g| g.into_iter().find(|g| g.iter().any(|x| x == r)));
        if group.as_deref() != Some(&[r.to_string()][..]) {
            return false;
        }
        let free = |args: &[Term]| -> Vec<Term> {
            args.iter()
                .zip(a)
                .filter(|(_, b)| !**b)
                .map(|(t, _)| t.clone())
                .collect()
        };
        let (mut rec, mut exit) = (vec![], vec![]);
        for c in cs {
            let at: Vec<usize> = (0..c.body.len())
                .filter(|&i| c.body[i].pred == r && !c.body[i].negated)
                .collect();
            let Some(&i) = at.first() else {
                exit.push(c.clone());
                continue;
            };
            let (h, l) = (&c.head, &c.body[i]);
            let hf = free(&h.args);
            // Free places: distinct variables, the same in the recursive literal, nowhere else in the clause.
            let vars: Vec<&String> = hf
                .iter()
                .filter_map(|t| match t {
                    Term::Var(x) if x != "_" => Some(x),
                    _ => None,
                })
                .collect();
            if vars.len() != hf.len()
                || vars.iter().collect::<HashSet<_>>().len() != vars.len()
                || free(&l.args) != hf
            {
                return false;
            }
            let rest: Vec<Lit> = c
                .body
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, l)| l.clone())
                .collect();
            let elsewhere = rest
                .iter()
                .chain(std::iter::once(h))
                .flat_map(|l| {
                    let skip = std::ptr::eq(l, h);
                    l.args
                        .iter()
                        .enumerate()
                        .filter(move |(k, _)| !skip || a[*k])
                        .map(|(_, t)| t)
                })
                .any(|t| matches!(t, Term::Var(x) if vars.contains(&x)));
            if elsewhere {
                return false;
            }
            // What the recursive literal is asked with must come from the head's known places or the rest.
            let known: HashSet<String> = pick(&h.args, a)
                .iter()
                .chain(
                    rest.iter()
                        .filter(|l| !l.negated && !is_op(l))
                        .flat_map(|l| l.args.iter()),
                )
                .filter_map(|t| match t {
                    Term::Var(x) => Some(x.clone()),
                    _ => None,
                })
                .collect();
            if pick(&l.args, a)
                .iter()
                .any(|t| matches!(t, Term::Var(x) if !known.contains(x)))
            {
                return false;
            }
            rec.push((h.clone(), l.clone(), rest));
        }
        if rec.is_empty() {
            return false;
        }
        let name = adorned(r, a);
        let chain = format!("'c'{name}");
        let k = a.iter().filter(|b| **b).count();
        let p = cs[0].head.pos;
        let seed: Vec<Term> = (0..k).map(|j| Term::Var(format!("S'{j}"))).collect();
        let lit = |pred: &str, args: Vec<Term>| Lit {
            pred: pred.into(),
            arg_pos: vec![p; args.len()],
            args,
            negated: false,
            pos: p,
            body: vec![],
        };
        let vars = |ts: &[Term]| -> HashSet<String> {
            ts.iter()
                .filter_map(|t| match t {
                    Term::Var(x) => Some(x.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut out = vec![Clause {
            head: lit(&chain, [seed.clone(), seed.clone()].concat()),
            body: vec![lit(&format!("'m'{name}"), seed.clone())],
        }];
        for (h, l, rest) in rec {
            let from = pick(&h.args, a);
            let mut bound = vars(&from);
            bound.extend(vars(&seed));
            let body = self.body(
                &rest,
                bound,
                Some(lit(&chain, [seed.clone(), from].concat())),
            );
            out.push(Clause {
                head: lit(&chain, [seed.clone(), pick(&l.args, a)].concat()),
                body,
            });
        }
        let mut ends = vec![];
        for e in exit {
            let from = pick(&e.head.args, a);
            let mut bound = vars(&from);
            bound.extend(vars(&seed));
            let body = self.body(
                &e.body,
                bound,
                Some(lit(&chain, [seed.clone(), from].concat())),
            );
            let mut s = seed.iter();
            let args: Vec<Term> = e
                .head
                .args
                .iter()
                .zip(a)
                .map(|(t, b)| {
                    if *b {
                        s.next().unwrap().clone()
                    } else {
                        t.clone()
                    }
                })
                .collect();
            ends.push(Clause {
                head: Lit {
                    pred: name.clone(),
                    arg_pos: vec![p; args.len()],
                    args,
                    ..e.head.clone()
                },
                body,
            });
        }
        self.out.insert(chain, out);
        self.out.get_mut(&name).unwrap().extend(ends);
        true
    }
}

pub fn magic(
    rules: &HashMap<String, Vec<Clause>>,
    body: &[Lit],
) -> (HashMap<String, Vec<Clause>>, Vec<Lit>) {
    let mut m = Magic {
        rules,
        out: HashMap::new(),
        todo: vec![],
        seen: HashSet::new(),
    };
    let q = m.body(body, HashSet::new(), None);
    // Adorning predicates can grow exponentially with arity. Abandon the
    // optimization before expanding a large program; the unmodified query
    // still receives the same validation, transaction and SQL limits.
    let mut budget = 16_384usize;
    while let Some((r, a)) = m.todo.pop() {
        let cost: usize = rules[&r].iter().map(|c| 1 + c.body.len()).sum();
        if m.seen.len() > 256 || cost > budget {
            return (rules.clone(), body.to_vec());
        }
        budget -= cost;
        if a.is_empty() {
            for c in &rules[&r] {
                let body = m.body(&c.body, HashSet::new(), None);
                m.out.entry(r.clone()).or_default().push(Clause {
                    head: c.head.clone(),
                    body,
                });
            }
            continue;
        }
        let name = adorned(&r, &a);
        if m.chain(&r, &a) {
            continue;
        }
        for c in rules[&r].clone() {
            let bound = pick(&c.head.args, &a)
                .into_iter()
                .filter_map(|t| match t {
                    Term::Var(x) => Some(x),
                    _ => None,
                })
                .collect();
            let guard = Lit {
                pred: format!("'m'{name}"),
                args: pick(&c.head.args, &a),
                negated: false,
                pos: c.head.pos,
                arg_pos: pick(&c.head.arg_pos, &a),
                body: vec![],
            };
            let body = m.body(&c.body, bound, Some(guard));
            m.out.get_mut(&name).unwrap().push(Clause {
                head: Lit {
                    pred: name.clone(),
                    ..c.head
                },
                body,
            });
        }
    }
    (m.out, q)
}

// ---------- printing ----------

pub fn print_lit(l: &Lit) -> String {
    let t = |t: &Term| match t {
        Term::Var(x) => x.clone(),
        Term::Val(Val::Bool(b)) => b.to_string(),
        Term::Val(Val::Num(n)) => n.0.to_string(),
        Term::Val(Val::Str(s)) => format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        ),
    };
    let ts = |ts: &[Term]| ts.iter().map(t).collect::<Vec<_>>().join(", ");
    if is_cmp(l) && l.args.len() == 2 {
        return format!("{} {} {}", t(&l.args[0]), l.pred, t(&l.args[1]));
    }
    if let Some(f) = agg(l) {
        let (r, x) = agg_parts(l);
        let r = if r.len() == 1 {
            ts(r)
        } else {
            format!("({})", ts(r))
        };
        let x = if x.is_empty() {
            String::new()
        } else {
            format!("{} : ", ts(x))
        };
        return format!(
            "{r} = {f}{{{x}{}}}",
            l.body.iter().map(print_lit).collect::<Vec<_>>().join(", ")
        );
    }
    if ARITH.contains(&l.pred.as_str()) && misuse(l).is_none() && !l.negated {
        let (x, r) = l.args.split_at(l.args.len() - 1);
        return match x {
            [a, b] if !FUNCS.contains(&l.pred.as_str()) => {
                format!("{} = {} {} {}", t(&r[0]), t(a), l.pred, t(b))
            }
            _ => format!("{} = {}({})", t(&r[0]), l.pred, ts(x)),
        };
    }
    let places = l.args.len() - usize::from(l.pred.ends_with('@'));
    let circle = l.args[places..].iter().map(|c| format!("@{}", t(c)));
    format!(
        "{}{}({}){}",
        if l.negated { "not " } else { "" },
        l.pred.trim_end_matches('@'),
        ts(&l.args[..places]),
        circle.collect::<String>()
    )
}

pub fn print_constraint(body: &[Lit]) -> String {
    format!(
        ":- {}.",
        body.iter().map(print_lit).collect::<Vec<_>>().join(", ")
    )
}

pub fn print_clause(c: &Clause) -> String {
    if c.body.is_empty() {
        return format!("{}.", print_lit(&c.head));
    }
    format!(
        "{} :- {}.",
        print_lit(&c.head),
        c.body.iter().map(print_lit).collect::<Vec<_>>().join(", ")
    )
}
