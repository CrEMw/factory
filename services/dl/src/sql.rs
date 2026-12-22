//! The SQL generator: a query against the rules (the dialect is crate dl), turned into one SQL statement.
//! Postgres computes: rules become CTEs, recursion WITH RECURSIVE, a known value is pushed in by magic sets.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::*;
/// A query as one SQL statement, run in the asker's transaction: RLS decides what each base predicate gives.
/// `binds` are jsonb, `$1`, `$2`, …; it gives a jsonb array of rows, each an array of `vars`, at most limit + 1.
#[derive(Debug)]
pub struct Sql {
    pub text: String,
    pub binds: Vec<serde_json::Value>,
    pub vars: Vec<String>,
}

struct Gen<'a> {
    v: &'a Vocab,
    places: &'a HashMap<String, usize>,
    binds: Vec<serde_json::Value>,
    views: BTreeSet<String>,
    error: Option<&'static str>,
}

/// The recursive group a clause is in: its CTE is s, a rule of it is at s.p = index. A group whose clause uses it
/// twice (nonlinear) keeps all its facts in jsonb, s.rel, and the last round's new ones, s.delta, each by rule:
/// {"index": [[index, v0, …], …]}; a clause reads delta at one of its uses ('d'r) and rel at the others (semi-naive).
struct Rec<'a> {
    index: &'a HashMap<String, usize>,
    nonlinear: bool,
}

/// Facts a recursion may make; past it the query stops with an error. Postgres keeps a recursion's facts in memory,
/// whatever work_mem says: without it one query can take the server's memory.
const MAX_FACTS: usize = 1_000_000;

type Canon = HashMap<String, String>;

fn quote(r: &str) -> String {
    // A user rule named "fact" must never shadow the base relation.
    let name = if r == "fact" { "'fact" } else { r };
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Gen<'_> {
    /// How many places a rule has; a copy (r'bf) has r's, a magic rule ('m'r'bf) r's known ones.
    fn place(&self, r: &str) -> usize {
        if let Some(c) = r.strip_prefix("'c'") {
            return 2 * self.place(&format!("'m'{c}"));
        }
        if let Some(m) = r.strip_prefix("'m'") {
            return m
                .split_once('\'')
                .map_or(0, |(_, a)| a.matches('b').count());
        }
        self.places
            .get(r)
            .copied()
            .unwrap_or_else(|| self.places[r.split('\'').next().unwrap_or(r)])
    }
    fn konst(&mut self, x: &Val) -> String {
        self.binds.push(x.to_json());
        format!("${}", self.binds.len())
    }
    /// What a literal reads: its FROM item, its conditions, its places.
    fn source(
        &mut self,
        l: &Lit,
        t: &str,
        rec: Option<&Rec>,
    ) -> (Option<String>, Vec<String>, Vec<String>) {
        if let Some(r) = rec {
            let delta = l.pred.strip_prefix("'d'");
            let name = delta.unwrap_or(&l.pred);
            if let Some(i) = r.index.get(name) {
                let n = self.place(name);
                if !r.nonlinear {
                    return (
                        None,
                        vec![format!("s.p = {i}")],
                        (0..n).map(|j| format!("s.v{j}")).collect(),
                    );
                }
                return (
                    Some(format!(
                        "datalog_facts(s.{}->'{i}') {t}",
                        if delta.is_some() { "delta" } else { "rel" }
                    )),
                    vec![],
                    (0..n).map(|j| format!("({t}->{})", j + 1)).collect(),
                );
            }
        }
        let circle = l.pred.ends_with('@');
        match l
            .pred
            .strip_prefix(STORED)
            .and_then(|_| self.v.get(base(&l.pred)))
        {
            Some(p) if p.view => {
                self.views.insert(p.name.clone());
                (
                    Some(format!("{} {t}", quote(&format!("'v'{}", p.name)))),
                    circle
                        .then(|| format!("{t}.private_owner is null"))
                        .into_iter()
                        .collect(),
                    (0..p.places.len())
                        .map(|j| format!("({t}.c{j})"))
                        .chain(circle.then(|| format!("to_jsonb({t}.writer_circle)")))
                        .collect(),
                )
            }
            // An input predicate's facts come with each ask elsewhere: here it has none.
            // A private fact belongs to its author, so it has no circle.
            Some(p) => (
                Some(format!("fact {t}")),
                [format!("{t}.predicate = {}", p.id)]
                    .into_iter()
                    .chain(p.input.then(|| "false".into()))
                    .chain(circle.then(|| format!("{t}.private_owner is null")))
                    .collect(),
                (0..p.places.len())
                    .map(|j| format!("({t}.args->{j})"))
                    .chain(circle.then(|| format!("to_jsonb({t}.writer_circle)")))
                    .collect(),
            ),
            None => (
                Some(format!("{} {t}", quote(&l.pred))),
                vec![],
                (0..self.place(&l.pred))
                    .map(|j| format!("{t}.c{j}"))
                    .collect(),
            ),
        }
    }
    fn term(&mut self, x: &Term, canon: &Canon) -> String {
        match x {
            Term::Var(x) => canon.get(x).cloned().unwrap_or_else(|| {
                self.error = Some("unbound variable in expression");
                String::new()
            }),
            Term::Val(c) => self.konst(c),
        }
    }
    /// A body as FROM items and conditions, and where each variable is.
    fn body(&mut self, body: &[Lit], rec: Option<&Rec>) -> (Vec<String>, Vec<String>, Canon) {
        self.body_in(body, rec, HashMap::new(), "")
    }
    /// The same, with variables known from outside (an aggregate's body); `at` keeps its aliases apart from those outside.
    fn body_in(
        &mut self,
        body: &[Lit],
        rec: Option<&Rec>,
        mut canon: Canon,
        at: &str,
    ) -> (Vec<String>, Vec<String>, Canon) {
        let (mut from, mut conds): (Vec<String>, Vec<String>) = (vec![], vec![]);
        let known: HashSet<String> = canon.keys().cloned().collect();
        for (i, l) in order(body, &known, &|p| !p.starts_with(STORED))
            .iter()
            .enumerate()
        {
            if is_cmp(l) {
                let free = |t: &Term| matches!(t, Term::Var(x) if !canon.contains_key(x));
                if l.pred == "=" && (free(&l.args[0]) || free(&l.args[1])) {
                    let (free, other) = if free(&l.args[0]) {
                        (&l.args[0], &l.args[1])
                    } else {
                        (&l.args[1], &l.args[0])
                    };
                    let e = self.term(other, &canon);
                    if let Term::Var(x) = free {
                        canon.insert(x.clone(), e);
                    }
                    continue;
                }
                let (a, b) = (self.term(&l.args[0], &canon), self.term(&l.args[1], &canon));
                conds.push(match l.pred.as_str() {
                    "=" => format!("{a} = {b}"),
                    "!=" => format!("{a} <> {b}"),
                    // Compare strings by code point, not the database's collation; two kinds are unordered.
                    op => format!("case when jsonb_typeof({a}) = 'string' and jsonb_typeof({b}) = 'string' then ({a} #>> '{{}}') collate \"C\" {op} ({b} #>> '{{}}') \
                        else jsonb_typeof({a}) = jsonb_typeof({b}) and {a} {op} {b} end"),
                });
                continue;
            }
            if let Some(k) = inputs(l) {
                let ins: Vec<String> = l.args[..k].iter().map(|t| self.term(t, &canon)).collect();
                let outs = &l.args[k..];
                if l.pred == "word_of" {
                    let w = format!("w{at}{i}");
                    let item = format!("datalog_words({}) {w}", ins[0]);
                    let cols = [format!("{w}.i"), format!("{w}.w")];
                    if l.negated {
                        let own: Vec<String> = outs
                            .iter()
                            .zip(&cols)
                            .filter(|(t, _)| !matches!(t, Term::Var(x) if x == "_"))
                            .map(|(t, c)| format!("{c} = {}", self.term(t, &canon)))
                            .collect();
                        conds.push(format!(
                            "not exists (select 1 from {item} where {})",
                            if own.is_empty() {
                                "true".into()
                            } else {
                                own.join(" and ")
                            }
                        ));
                    } else {
                        from.push(item);
                        for (t, c) in outs.iter().zip(cols) {
                            self.give(t, c, false, &mut canon, &mut conds);
                        }
                    }
                    continue;
                }
                let e = match l.pred.as_str() {
                    "same" | "includes" => {
                        conds.push(format!(
                            "datalog_{}({}, {}){}",
                            l.pred,
                            ins[0],
                            ins[1],
                            if l.negated { " is not true" } else { "" }
                        ));
                        continue;
                    }
                    "hash" | "rnd" | "concat" => format!("datalog_{}({})", l.pred, ins.join(", ")),
                    op => format!("datalog_calc('{op}', {})", ins.join(", ")), // op: one of ARITH, no quote in any
                };
                if l.negated {
                    conds.push(format!(
                        "({e} = {}) is not true",
                        self.term(&outs[0], &canon)
                    ));
                } else {
                    self.give(&outs[0], e, true, &mut canon, &mut conds);
                }
                continue;
            }
            if let Some(f) = agg(l) {
                let g = format!("g{at}{i}");
                let item = self.aggregate(f, l, &canon, &format!("{at}{i}_"));
                from.push(format!("lateral ({item}) {g}"));
                let results = agg_parts(l).0;
                for (j, t) in results.iter().enumerate() {
                    let e = if results.len() == 1 && f != "min" && f != "max" {
                        format!("{g}.r")
                    } else {
                        format!("({g}.r->{j})")
                    };
                    self.give(t, e, false, &mut canon, &mut conds);
                }
                continue;
            }
            let t = format!("{}{at}{i}", if l.negated { 'b' } else { 'a' });
            let (item, mut own, cols) = self.source(l, &t, rec);
            let stored = l.pred.starts_with(STORED);
            for (j, (a, e)) in l.args.iter().zip(&cols).enumerate() {
                match a {
                    Term::Var(x) if x == "_" => {}
                    Term::Var(x) if !l.negated && !canon.contains_key(x) => {
                        canon.insert(x.clone(), e.clone());
                    }
                    a => {
                        let s = self.term(a, &canon);
                        // Use the indexed hash as a prefilter, then compare the full value.
                        if stored && j < 2 && e.ends_with(&format!(".args->{j})")) {
                            own.push(format!("{t}.h{j} = {}", hash_of(&s)));
                        }
                        own.push(format!("{e} = {s}"));
                    }
                }
            }
            if l.negated {
                conds.push(format!(
                    "not exists (select 1 from {} where {})",
                    item.unwrap_or_default(),
                    if own.is_empty() {
                        "true".into()
                    } else {
                        own.join(" and ")
                    }
                ));
            } else {
                from.extend(item);
                conds.extend(own);
            }
        }
        (from, conds, canon)
    }
    /// What a builtin or an aggregate gives, `e`, at a place: a new variable is it, a known one or a value is compared.
    /// `null`: e may be null, which gives nothing.
    fn give(
        &mut self,
        t: &Term,
        e: String,
        null: bool,
        canon: &mut Canon,
        conds: &mut Vec<String>,
    ) {
        // Repeated X2 = X1 + X1 can double SQL size at each step.
        if e.len() > 16_384 {
            self.error = Some("expanded expression is too large");
            return;
        }
        match t {
            Term::Var(x) if x == "_" => {}
            Term::Var(x) if !canon.contains_key(x) => {
                if null {
                    conds.push(format!("{e} is not null"));
                }
                canon.insert(x.clone(), e);
            }
            t => {
                let s = self.term(t, canon);
                conds.push(format!("{e} = {s}"));
            }
        }
    }
    /// An aggregate as a subquery of one row, r (none: min and max of nothing), over its body's bindings each once.
    /// Sum in ascending order and compare tuples in Val order.
    fn aggregate(&mut self, f: &str, l: &Lit, canon: &Canon, at: &str) -> String {
        let (from, conds, inner) = self.body_in(&l.body, None, canon.clone(), at);
        let values: Vec<String> = agg_parts(l)
            .1
            .iter()
            .map(|t| self.term(t, &inner))
            .collect();
        let mut vars: Vec<&String> = inner.keys().filter(|x| !canon.contains_key(*x)).collect();
        vars.sort();
        let cols: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(j, e)| format!("{e} as k{j}"))
            .chain(if f == "count" && !values.is_empty() {
                vec![]
            } else {
                vars.iter()
                    .enumerate()
                    .map(|(j, x)| format!("{} as v{j}", inner[*x]))
                    .collect()
            })
            .chain(std::iter::once("1 as one".to_string()))
            .collect();
        let sel = format!(
            "select distinct {}{}{}",
            cols.join(", "),
            if from.is_empty() {
                String::new()
            } else {
                format!(" from {}", from.join(", "))
            },
            if conds.is_empty() {
                String::new()
            } else {
                format!(" where {}", conds.join(" and "))
            }
        );
        let n = "datalog_num(x.k0)";
        match f {
            "count" => format!("select to_jsonb(count(*)) as r from ({sel}) x"),
            "sum" => {
                format!("select to_jsonb(coalesce(sum({n} order by {n}), 0)) as r from ({sel}) x")
            }
            "product" => {
                format!("select to_jsonb(datalog_product({n} order by {n})) as r from ({sel}) x")
            }
            _ => {
                let dir = if f == "max" { " desc" } else { "" };
                let keys: Vec<String> = (0..values.len()).flat_map(|j| {
                    let k = format!("x.k{j}");
                    [format!("case jsonb_typeof({k}) when 'boolean' then 0 when 'number' then 1 else 2 end"), format!("case when jsonb_typeof({k}) = 'boolean' then ({k})::boolean end"),
                        format!("datalog_num({k})"), format!("case when jsonb_typeof({k}) = 'string' then {k} #>> '{{}}' end collate \"C\"")]
                }).map(|k| format!("{k}{dir}")).collect();
                format!(
                    "select jsonb_build_array({}) as r from ({sel}) x order by {} limit 1",
                    (0..values.len())
                        .map(|j| format!("x.k{j}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    keys.join(", ")
                )
            }
        }
    }
    /// A clause as a SELECT of its head's places; laid out for a recursive group when `layout` says where.
    fn clause(&mut self, c: &Clause, rec: Option<&Rec>, layout: Option<(usize, usize)>) -> String {
        let (from, conds, canon) = self.body(&c.body, rec);
        let vals: Vec<String> = c
            .head
            .args
            .iter()
            .map(|a| format!("({})::jsonb", self.term(a, &canon)))
            .collect();
        format!(
            "select {}{}{}",
            lay(vals, layout).join(", "),
            if from.is_empty() {
                String::new()
            } else {
                format!(" from {}", from.join(", "))
            },
            if conds.is_empty() {
                String::new()
            } else {
                format!(" where {}", conds.join(" and "))
            }
        )
    }
    /// A rule's clauses: its facts as one jsonb bind, however many (a SELECT each would cost the planner, and binds
    /// run out at 65535); the other clauses a SELECT each.
    fn clauses(
        &mut self,
        cs: &[Clause],
        rec: Option<&Rec>,
        layout: Option<(usize, usize)>,
    ) -> Vec<String> {
        let fact =
            |c: &Clause| c.body.is_empty() && c.head.args.iter().all(|t| matches!(t, Term::Val(_)));
        let facts: Vec<&Clause> = cs.iter().filter(|c| fact(c)).collect();
        let mut out = vec![];
        if facts.len() > 1 {
            self.binds.push(serde_json::Value::Array(
                facts
                    .iter()
                    .map(|c| {
                        serde_json::Value::Array(
                            c.head
                                .args
                                .iter()
                                .map(|t| match t {
                                    Term::Val(x) => x.to_json(),
                                    Term::Var(_) => serde_json::Value::Null,
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            ));
            let vals: Vec<String> = (0..facts[0].head.args.len())
                .map(|j| format!("(f->{j})"))
                .collect();
            out.push(format!(
                "select {} from jsonb_array_elements(${}) f",
                lay(vals, layout).join(", "),
                self.binds.len()
            ));
        }
        for c in cs.iter().filter(|c| facts.len() < 2 || !fact(c)) {
            let uses: Vec<usize> = (0..c.body.len())
                .filter(|&k| {
                    rec.is_some_and(|r| !c.body[k].negated && r.index.contains_key(&c.body[k].pred))
                })
                .collect();
            match rec {
                Some(r) if r.nonlinear && !uses.is_empty() => {
                    for &k in &uses {
                        let mut d = c.clone();
                        d.body[k].pred = format!("'d'{}", d.body[k].pred);
                        out.push(self.clause(&d, rec, layout));
                    }
                }
                _ => out.push(self.clause(c, if uses.is_empty() { None } else { rec }, layout)),
            }
        }
        out
    }
}

/// The hash of a place: a fact's own column where it has one, which the planner has statistics of and an index can be
/// joined by (computed, it guesses one row, and loops over thousands).
fn hash_of(s: &str) -> String {
    (0..2)
        .find_map(|k| {
            Some(format!(
                "{}.h{k}",
                s.strip_prefix('(')?.strip_suffix(&format!(".args->{k})"))?
            ))
        })
        .unwrap_or_else(|| format!("place_hash({s})"))
}

/// A row in its CTE's layout: as is, or in a recursive group's (p, v0, v1, …), as wide as its widest rule.
fn lay(vals: Vec<String>, layout: Option<(usize, usize)>) -> Vec<String> {
    match layout {
        None => vals,
        Some((p, width)) => std::iter::once(p.to_string())
            .chain((0..width).map(|j| vals.get(j).cloned().unwrap_or("null::jsonb".into())))
            .collect(),
    }
}

fn to_sql(
    prog: &HashMap<String, Vec<Clause>>,
    q: &[Lit],
    written: &[Lit],
    places: &HashMap<String, usize>,
    v: &Vocab,
    limit: usize,
    after: Option<&[serde_json::Value]>,
) -> Result<Sql, String> {
    // PostgreSQL would truncate distinct magic-set variants to the same identifier.
    if prog.keys().any(|name| name.len() > 63) {
        return Err("generated predicate name exceeds 63 bytes".into());
    }
    let goal: Vec<String> = deep(q).iter().map(|(l, _)| l.pred.clone()).collect();
    let mut g = Gen {
        v,
        places,
        binds: vec![],
        views: BTreeSet::new(),
        error: None,
    };
    let mut ctes = vec![];
    for (k, group) in strata(prog, &goal)?.iter().enumerate() {
        let index: HashMap<String, usize> = group
            .iter()
            .enumerate()
            .map(|(i, r)| (r.clone(), i))
            .collect();
        let recursive = group.len() > 1
            || prog[&group[0]]
                .iter()
                .any(|c| c.body.iter().any(|l| l.pred == group[0] && !is_op(l)));
        if !recursive {
            let r = &group[0];
            let empty = format!(
                "select {} where false",
                (0..g.place(r))
                    .map(|j| format!("null::jsonb as c{j}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let sel: Vec<String> = std::iter::once(empty)
                .chain(g.clauses(&prog[r], None, None))
                .collect();
            ctes.push(format!("{} as ({})", quote(r), sel.join(" union ")));
            continue;
        }
        let width = group.iter().map(|r| g.place(r)).max().unwrap_or(0);
        let (mut base, mut step) = (
            vec![format!(
                "select 0 as p{} where false",
                (0..width)
                    .map(|j| format!(", null::jsonb as v{j}"))
                    .collect::<String>()
            )],
            vec![],
        );
        let nonlinear = group.iter().any(|r| {
            prog[r].iter().any(|c| {
                c.body
                    .iter()
                    .filter(|l| !l.negated && index.contains_key(&l.pred))
                    .count()
                    > 1
            })
        });
        let rec = Rec {
            index: &index,
            nonlinear,
        };
        for r in group {
            let (b, s): (Vec<Clause>, Vec<Clause>) = prog[r].iter().cloned().partition(|c| {
                !c.body
                    .iter()
                    .any(|l| !l.negated && index.contains_key(&l.pred))
            });
            base.extend(g.clauses(&b, None, Some((index[r], width))));
            step.extend(g.clauses(&s, Some(&rec), Some((index[r], width))));
        }
        let scc = quote(&format!("'scc'{k}"));
        let too_big = format!("datalog_too_big({MAX_FACTS})");
        if nonlinear {
            // One row a round: all facts so far (rel, total of them) and the new ones (delta, fresh of them), each
            // deduplicated; SQL recursion reads its last round once, so two uses read it through these.
            // A round takes at most MAX_FACTS + 1 new ones: its jsonb is built in memory.
            let cols = std::iter::once("p".to_string())
                .chain((0..width).map(|j| format!("v{j}")))
                .collect::<Vec<_>>()
                .join(", ");
            let by_rule = |sels: &[String], old: &str| {
                format!(
                    "select coalesce(jsonb_object_agg(p, rs), '{{}}') as j, coalesce(sum(c), 0) as c from \
                (select r->>0 as p, jsonb_agg(r) as rs, count(*) as c from (select r from (select jsonb_build_array({cols}) as r from (select distinct * from ({}) x({cols})) x) x{old} \
                limit {}) x group by 1) g",
                    sels.join(" union all "),
                    MAX_FACTS + 1
                )
            };
            let merged = "(select coalesce(jsonb_object_agg(k, coalesce(s.rel->k, '[]') || coalesce(n.j->k, '[]')), '{}') \
                from (select jsonb_object_keys(s.rel) union select jsonb_object_keys(n.j)) ks(k))";
            ctes.push(format!("{scc} as (select j as rel, j as delta, c as total, c as fresh from ({}) b \
                union all select {merged}, n.j, s.total + n.c, n.c from {scc} s cross join lateral ({}) n \
                where s.fresh > 0 and (s.total <= {MAX_FACTS} or {too_big}))", by_rule(&base, ""),
                by_rule(&step, " where not exists (select 1 from jsonb_each(s.rel) e, datalog_facts(e.value) o where o = x.r)")));
            for (i, r) in group.iter().enumerate() {
                let cols = (0..g.place(r))
                    .map(|j| format!("(e->{}) as c{j}", j + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                ctes.push(format!("{} as (select {cols} from {scc} s, datalog_facts(s.rel->'{i}') e where s.fresh = 0)", quote(r)));
            }
            continue;
        }
        ctes.push(format!(
            "{scc} as ({} union select x.* from {scc} s cross join lateral ({}) x)",
            base.join(" union "),
            step.join(" union all ")
        ));
        // Read through a limit: Postgres makes a recursion's rows as they are read, so it stops there.
        let cap = quote(&format!("'cap'{k}"));
        ctes.push(format!(
            "{cap} as (select * from {scc} limit {})",
            MAX_FACTS + 1
        ));
        for (i, r) in group.iter().enumerate() {
            let cols = (0..g.place(r))
                .map(|j| format!("v{j} as c{j}"))
                .collect::<Vec<_>>()
                .join(", ");
            ctes.push(format!("{} as (select {cols} from {cap} where p = {i} and ((select count(*) from {cap}) <= {MAX_FACTS} or {too_big}))", quote(r)));
        }
    }
    let (from, conds, canon) = g.body(q, None);
    let mut vars: Vec<String> = vec![];
    // An aggregate's own variables are not the answer's, nor the steps of arithmetic (_1, …).
    let step = |x: &str| {
        x.strip_prefix('_')
            .is_some_and(|d| d.chars().all(|c| c.is_ascii_digit()))
    };
    for l in q {
        let xs: Vec<&str> = if agg(l).is_some() {
            binds(l)
        } else {
            vars_of(l).collect()
        };
        for x in xs {
            if !step(x) && !vars.iter().any(|v| v == x) {
                vars.push(x.into());
            }
        }
    }
    // Columns come in the order the query names them, not in the order its literals are joined.
    vars.sort_by_key(|x| {
        deep(written)
            .iter()
            .flat_map(|(l, _)| vars_of(l))
            .position(|v| v == x)
    });
    if let Some(message) = g.error {
        return Err(message.into());
    }
    let columns = vars
        .iter()
        .map(|x| canon.get(x).cloned().ok_or("unbound result variable"))
        .collect::<Result<Vec<_>, _>>()?;
    // Each view is read once, also by a recursion that would read it every round. Its name is an identifier.
    let views = g.views.iter().map(|name| {
        let cte = quote(&format!("'v'{name}"));
        format!("{cte} as materialized (table datalog.{})", quote(name))
    });
    let ctes: Vec<String> = views.chain(ctes).collect();
    let next = match after {
        Some(row) if row.len() != vars.len() => {
            return Err(format!("after takes a whole row: {} values", vars.len()));
        }
        Some(row) => {
            g.binds.push(row.into());
            format!(" where r > ${}", g.binds.len())
        }
        None => String::new(),
    };
    let text = format!(
        "{}select coalesce(jsonb_agg(r), '[]') from (select r from (select distinct jsonb_build_array({}) as r{}{}) a{next} order by r limit {}) q",
        if ctes.is_empty() {
            String::new()
        } else {
            format!("with recursive {} ", ctes.join(", "))
        },
        columns.join(", "),
        if from.is_empty() {
            String::new()
        } else {
            format!(" from {}", from.join(", "))
        },
        if conds.is_empty() {
            String::new()
        } else {
            format!(" where {}", conds.join(" and "))
        },
        limit.checked_add(1).ok_or("invalid limit")?
    );
    Ok(Sql {
        text,
        binds: g.binds,
        vars,
    })
}

/// A query against the rules, as SQL: with magic sets where it fits the recursion SQL has, as written otherwise.
/// Rows come in one order, and `after` is the last row of the page before.
pub fn compile(
    rules: &HashMap<String, Vec<Clause>>,
    body: &[Lit],
    v: &Vocab,
    limit: usize,
    after: Option<&[serde_json::Value]>,
) -> Result<Sql, String> {
    // Rules can outlive a dependency's grant. Check the reachable program against
    // today's vocabulary before expanding any rule, including aggregate inputs.
    let check = |body: &[Lit], head: Option<&Lit>| {
        check_body(v, body, head, &HashSet::new()).map_err(|_| "invalid or unavailable predicate")
    };
    check(body, None)?;
    fn circles(body: &[Lit], v: &Vocab) -> Result<Vec<Lit>, String> {
        body.iter()
            .map(|l| {
                let mut l = unfold(l, v)?;
                l.body = circles(&l.body, v)?;
                Ok(l)
            })
            .collect()
    }
    let written = body;
    let body = &circles(body, v)?;
    check(body, None)?;
    let goals: Vec<_> = deep(body).iter().map(|(l, _)| l.pred.clone()).collect();
    // A rule that cannot pass a circle on stays as written, and the check below refuses it if the query needs it.
    let rules: &HashMap<String, Vec<Clause>> = &rules
        .iter()
        .map(|(name, clauses)| {
            let clauses = clauses.iter().map(|c| Clause {
                head: c.head.clone(),
                body: circles(&c.body, v).unwrap_or_else(|_| c.body.clone()),
            });
            (name.clone(), clauses.collect())
        })
        .collect();
    let reachable = strata(rules, &goals)?;
    let mut selected = HashMap::new();
    for name in reachable.into_iter().flatten() {
        let clauses = &rules[&name];
        let pred = v.get(&name).ok_or("invalid or unavailable predicate")?;
        if clauses.is_empty()
            || pred.partial
            || reserved(&name)
            || !name.starts_with(|c: char| c.is_ascii_lowercase())
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err("invalid or unavailable rule".into());
        }
        for clause in clauses {
            if clause.head.pred != name || clause.head.args.len() != pred.places.len() {
                return Err("invalid rule head".into());
            }
            check(&clause.body, Some(&clause.head))?;
        }
        selected.insert(name, clauses.clone());
    }
    let rules = &selected;
    // A predicate with no rules is its facts.
    fn stored(body: &[Lit], rules: &HashMap<String, Vec<Clause>>) -> Vec<Lit> {
        body.iter()
            .cloned()
            .map(|mut l| {
                if !is_op(&l) && !rules.contains_key(&l.pred) && !l.pred.starts_with(STORED) {
                    l.pred = format!("{STORED}{}", l.pred);
                }
                l.body = stored(&l.body, rules);
                l
            })
            .collect()
    }
    let body = &stored(body, rules);
    let rules: &HashMap<String, Vec<Clause>> = &rules
        .iter()
        .map(|(n, cs)| {
            (
                n.clone(),
                cs.iter()
                    .map(|c| Clause {
                        head: c.head.clone(),
                        body: stored(&c.body, rules),
                    })
                    .collect(),
            )
        })
        .collect();
    let mut places: HashMap<String, usize> = rules
        .iter()
        .map(|(n, cs)| (n.clone(), cs[0].head.args.len()))
        .collect();
    // A rule with facts and other clauses: its facts become a table of their own, 'f'r, so that copies of r made
    // for magic sets take the table in one clause instead of each fact apart.
    let mut split = rules.clone();
    for (r, cs) in rules {
        let ground =
            |c: &Clause| c.body.is_empty() && c.head.args.iter().all(|t| matches!(t, Term::Val(_)));
        if cs.iter().filter(|c| ground(c)).count() < 2 || cs.iter().all(ground) {
            continue;
        }
        let f = format!("'f'{r}");
        let p = cs[0].head.pos;
        let vars: Vec<Term> = (0..cs[0].head.args.len())
            .map(|i| Term::Var(format!("F'{i}")))
            .collect();
        let lit = |pred: &str| Lit {
            pred: pred.into(),
            args: vars.clone(),
            negated: false,
            pos: p,
            arg_pos: vec![p; vars.len()],
            body: vec![],
        };
        let (facts, other): (Vec<Clause>, Vec<Clause>) = cs.iter().cloned().partition(ground);
        split.insert(
            f.clone(),
            facts
                .into_iter()
                .map(|c| Clause {
                    head: Lit {
                        pred: f.clone(),
                        ..c.head
                    },
                    body: vec![],
                })
                .collect(),
        );
        split.insert(
            r.clone(),
            std::iter::once(Clause {
                head: lit(r),
                body: vec![lit(&f)],
            })
            .chain(other)
            .collect(),
        );
        places.insert(f, places[r]);
    }
    let rules = &split;
    let (prog, q) = magic(rules, body);
    match to_sql(&prog, &q, written, &places, v, limit, after) {
        Ok(s) => Ok(s),
        // Magic sets can break stratification the program had: then as written.
        Err(_) => to_sql(rules, body, written, &places, v, limit, after),
    }
}

// ---------- rows ----------

/// A literal's places as stored (literal.args): {"var"} or {"value"}; an aggregate's body last, {"body": [{pred, negated,
/// args}, …]}.
pub fn args_json(l: &Lit) -> serde_json::Value {
    serde_json::Value::Array(l.args.iter().map(|t| match t {
        Term::Var(x) => serde_json::json!({ "var": x }),
        Term::Val(v) => serde_json::json!({ "value": v.to_json() }),
    }).chain((!l.body.is_empty()).then(|| serde_json::json!({ "body": l.body.iter()
        .map(|i| serde_json::json!({ "pred": i.pred, "negated": i.negated, "args": args_json(i) })).collect::<Vec<_>>() }))).collect())
}

/// A literal back from its row.
// The compiler rechecks the names of nested aggregate inputs against the current catalog.
pub fn lit_from_json(pred: &str, negated: bool, args: &serde_json::Value) -> Lit {
    let p = Pos { line: 1, col: 1 };
    let mut body = vec![];
    let args: Vec<Term> = args
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            if let Some(b) = a["body"].as_array() {
                body = b
                    .iter()
                    .map(|i| {
                        lit_from_json(
                            i["pred"].as_str().unwrap_or(""),
                            i["negated"] == true,
                            &i["args"],
                        )
                    })
                    .collect();
                return None;
            }
            Some(match a["var"].as_str() {
                Some(x) => Term::Var(x.into()),
                None => Term::Val(Val::from_json(&a["value"])),
            })
        })
        .collect();
    Lit {
        pred: pred.into(),
        arg_pos: vec![p; args.len()],
        args,
        negated,
        pos: p,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What there is: a program's declarations, facts' predicates and rules, as if kept.
    fn vocab(src: &str) -> Vocab {
        let stmts = parse(src).unwrap();
        let mut v = declared(&stmts, &Vocab::default());
        for (i, p) in v.0.iter_mut().enumerate() {
            p.id = i as i64 + 1;
        }
        for s in stmts {
            if let Stmt::Clause(c) = s
                && !c.body.is_empty()
            {
                v.0.iter_mut()
                    .find(|p| p.name == c.head.pred)
                    .unwrap()
                    .clauses
                    .push(c);
            }
        }
        v
    }
    const BASE: &str = "decl person(name: string). decl team(name: string). decl depends(a: any, b: any).
        decl member_of(person: person, team: team) inverse members. decl status(task: string, is: string). decl estimate(task: string, days: number).";
    fn sql(src: &str, q: &str) -> Sql {
        let v = vocab(BASE);
        let stmts = parse_check(src, &v).unwrap();
        let v = declared(&stmts, &v);
        let (mut rules, mut replaced) = (v.rules_map(), HashSet::new());
        for s in &stmts {
            if let Stmt::Clause(c) = s {
                apply(&mut rules, &mut replaced, c, &v);
            }
        }
        let Stmt::Ask { body, .. } = &parse(q).unwrap()[0] else {
            panic!()
        };
        compile(&rules, body, &v, 100, None).unwrap()
    }

    #[test]
    fn queries_bind_values_and_fail_closed_when_a_dependency_disappears() {
        let q = sql(
            "fact(P) :- person(P).",
            r#"?- fact("x'); drop table fact; --")."#,
        );
        assert!(!q.binds.is_empty());
        assert!(
            q.binds
                .iter()
                .all(|value| value == "x'); drop table fact; --")
        );
        assert!(!q.text.contains("drop table"));
        let all = sql("fact(P) :- person(P).", "?- fact(X).");
        assert!(!all.text.contains("\"fact\" as ("));

        let mut v = vocab("decl part(id: string). total(N) :- N = count{X : part(X)}.");
        let Stmt::Ask { body, .. } = &parse("?- total(N).").unwrap()[0] else {
            panic!()
        };
        assert!(compile(&v.rules_map(), body, &v, 10, None).is_ok());
        v.0.retain(|p| p.name != "part");
        assert!(compile(&v.rules_map(), body, &v, 10, None).is_err());

        let mut v = vocab("decl part(id: string). alias(X) :- part(X).");
        let Stmt::Ask { body, .. } = &parse("?- alias(X)@C.").unwrap()[0] else {
            panic!()
        };
        assert!(compile(&v.rules_map(), body, &v, 10, None).is_ok());
        v.0.retain(|p| p.name != "part");
        assert!(compile(&v.rules_map(), body, &v, 10, None).is_err());
    }

    #[test]
    fn columns_come_in_the_order_the_query_names_them() {
        let q = sql(
            "idle(P) :- person(P).",
            "?- A = B, person(B), person(C), A = \"a\".",
        );
        assert_eq!(q.vars, ["A", "B", "C"]);
        let v = vocab("decl link(a: string, b: string). back(X,Y) :- link(Y,X).");
        let Stmt::Ask { body, .. } = &parse("?- back(A,B)@C.").unwrap()[0] else {
            panic!()
        };
        let q = compile(&v.rules_map(), body, &v, 10, None).unwrap();
        assert_eq!(q.vars, ["A", "B", "C"]);
    }

    #[test]
    fn a_page_starts_after_a_whole_row_and_a_text_is_searched() {
        let v = vocab("decl link(a: string, b: string).");
        let Stmt::Ask { body, .. } = &parse(r#"?- link(A,B), includes(B,"x")."#).unwrap()[0] else {
            panic!()
        };
        let page = |after| compile(&v.rules_map(), body, &v, 10, after);
        let last = [json!("a"), json!("b")];
        let q = page(Some(&last)).unwrap();
        assert_eq!(q.binds.last(), Some(&json!(["a", "b"])));
        assert!(q.text.contains("datalog_includes(") && q.text.contains(" where r > $"));
        assert!(page(Some(&last[..1])).is_err());
        let check = |src: &str| parse_check(src, &v).is_ok();
        assert!(check(r#"+link(A,N) :- link(A,B), concat(B,"x",N)."#));
        assert!(!check(r#"+link(A,C) :- link(A,B)."#));
        assert!(!check(r#"+link("a","b")."#));
    }

    #[test]
    fn a_circle_is_read_from_a_stored_fact_and_through_a_renaming_rule() {
        let q = sql(
            "idle(P) :- person(P).",
            r#"?- person(P)@C, not team(P)@"ops"."#,
        );
        assert_eq!(q.vars, ["P", "C"]);
        assert!(q.text.contains("a0.private_owner is null"));
        assert!(q.text.contains("to_jsonb(b1.writer_circle) = $"));
        // The circle is not a place, so it must not use the hash column of one.
        assert!(!q.text.contains(".h1"));

        let v = vocab(
            r#"decl kind(x: string, k: string). ticket(T) :- kind(T, "ticket"). both(T) :- ticket(T), kind(T, _).
               linked(X, Y) :- ticket(X)@C, ticket(Y)@C."#,
        );
        let run = |q: &str| {
            let Stmt::Ask { body, .. } = &parse(q).unwrap()[0] else {
                panic!()
            };
            compile(&v.rules_map(), body, &v, 10, None)
        };
        let q = run("?- ticket(T)@C.").unwrap();
        assert_eq!(
            (q.vars, q.binds),
            (vec!["T".into(), "C".into()], vec![json!("ticket")])
        );
        assert!(
            run("?- linked(X, Y).")
                .unwrap()
                .text
                .contains("writer_circle")
        );
        assert!(run("?- both(T)@C.").is_err());
        for bad in [
            "?- both(T)@C.",
            "?- ticket(T, X)@C.",
            r#"tmp("a")@"ops". ?- tmp(X)."#,
            "tmp(X) :- ticket(X). ?- tmp(X)@C.",
            "?- ticket(T)@1.",
        ] {
            assert!(parse_check(bad, &v).is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_or_oversized_expressions_are_refused() {
        let v = vocab(BASE);
        assert!(parse_check(r#"?- not hash("x", _)."#, &v).is_err());
        assert!(parse_check("retract :- abs().", &v).is_err());
        assert!(parse(&format!("?- X = {}1{}.", "(".repeat(200), ")".repeat(200))).is_err());
        assert!(parse(&format!("?- X = 1{}.", "-1".repeat(500))).is_err());
        assert!(parse(&"datum(1).".repeat(4097)).is_err());
        assert!(parse(&format!("?- X = {}.", "9".repeat(340))).is_err());
        let mut ask = String::from("?- X0 = 1");
        for i in 0..30 {
            ask.push_str(&format!(", X{} = X{i} + X{i}", i + 1));
        }
        ask.push('.');
        let Stmt::Ask { body, .. } = &parse_check(&ask, &v).unwrap()[0] else {
            panic!()
        };
        assert!(compile(&v.rules_map(), body, &v, 100, None).is_err());
    }

    #[test]
    fn too_many_magic_variants_fall_back_to_the_original_program() {
        let v = vocab(
            "decl row_data(a: any, b: any, c: any, d: any, e: any, f: any, g: any, h: any, i: any).
            item(A,B,C,D,E,F,G,H,I) :- row_data(A,B,C,D,E,F,G,H,I).",
        );
        let rules = v.rules_map();
        let mut body = Vec::new();
        for mask in 1..=257 {
            let args = (0..9)
                .map(|i| if mask & (1 << i) == 0 { "_" } else { "1" })
                .collect::<Vec<_>>()
                .join(",");
            let Stmt::Ask { body: terms, .. } = &parse(&format!("?- item({args}).")).unwrap()[0]
            else {
                panic!()
            };
            body.extend(terms.clone());
        }
        let (optimized, query) = magic(&rules, &body);
        assert_eq!(optimized, rules);
        assert_eq!(query, body);
    }

    #[test]
    fn a_known_value_goes_into_the_recursion() {
        let src = "reach(X, Y) :- depends(X, Y).\nreach(X, Z) :- reach(X, Y), depends(Y, Z).";
        let q = sql(src, "?- reach(\"a\", Y).");
        assert!(
            q.text.contains(
                "\"'m'reach'bf\" as (select null::jsonb as c0 where false union select ($1)::jsonb)"
            ),
            "{}",
            q.text
        );
        assert!(q.text.contains("cross join lateral"));
        assert_eq!(
            (q.vars, &q.binds[0]),
            (vec!["Y".to_string()], &serde_json::json!("a"))
        );
        // A constant in the other literal does not make it first: that would ask from every row it matches.
        let tagged = sql(
            "r(X, Y) :- edge(X, \"b\", Y).\nr(X, Z) :- r(X, Y), edge(Y, \"b\", Z).\ndecl edge(a: any, rel: string, b: any).",
            "?- r(\"a\", Y).",
        );
        assert!(!tagged.text.contains("r'bb"), "{}", tagged.text);
        // A chain, asked from either end: the asked value walks it, the exit clause ends it.
        let rtc = sql(
            "r(X, Y) :- depends(X, Y).\nr(X, Y) :- depends(X, Z), r(Z, Y).",
            "?- r(\"a\", Y).",
        );
        assert!(
            rtc.text.contains("\"'c'r'bf\"") && rtc.text.contains("\"r'bf\" as ("),
            "{}",
            rtc.text
        );
        assert!(
            sql(src, "?- reach(X, \"a\").")
                .text
                .contains("\"'c'reach'fb\"")
        );
        // Recursion that uses its group twice: rounds over the facts in jsonb, one use the last round's (semi-naive).
        let nl = sql(
            "p(X, Y) :- depends(X, Y).\np(X, Z) :- p(X, Y), p(Y, Z).",
            "?- p(X, Y).",
        );
        assert!(
            nl.text.contains("datalog_facts(s.delta->'0') a")
                && nl.text.contains("datalog_facts(s.rel->'0') a"),
            "{}",
            nl.text
        );
        // Every recursion stops past MAX_FACTS: Postgres would hold it all in memory.
        assert!(
            nl.text
                .contains("s.total <= 1000000 or datalog_too_big(1000000)")
        );
        let lin = sql(
            "r(X, Y) :- depends(X, Y).\nr(X, Z) :- r(X, Y), depends(Y, Z).",
            "?- r(X, Y).",
        );
        assert!(
            lin.text.contains("limit 1000001")
                && lin.text.contains("<= 1000000 or datalog_too_big(1000000)"),
            "{}",
            lin.text
        );
        // A rule may be called c, m or s: its copies are not taken for the service names; facts given are one table.
        let cm = sql(
            "s(\"a\").\ns(\"b\").\ns(X) :- depends(X, _).\nm(X) :- person(X), s(X).",
            "?- m(X).",
        );
        assert!(
            cm.text.contains("\"s'b\" as (select null::jsonb as c0")
                && cm.text.contains("\"'f's\""),
            "{}",
            cm.text
        );
        // Asked with nothing known: the rule as it is.
        assert!(!sql(src, "?- reach(X, Y).").text.contains("m'"));
    }

    #[test]
    fn facts_negation_values() {
        // Only facts: read from the table, a known place by its hash.
        let q = sql("x(1).", "?- member_of(\"Ann\", T).");
        assert!(q.text.contains("from fact a0 where a0.predicate = 4 and a0.h0 = place_hash($1) and (a0.args->0) = $1"), "{}", q.text);
        assert!(!q.text.contains("with recursive"));
        let q = sql(
            "even(0, 0).\neven(X, Y) :- odd(X, Z), depends(Z, Y).\nodd(X, Y) :- even(X, Z), depends(Z, Y).",
            "?- even(0, Y).",
        );
        assert!(q.text.contains("union all"), "{}", q.text);
        let q = sql(
            "busy(P) :- member_of(P, _).\nidle(P) :- person(P), not busy(P).",
            "?- idle(P).",
        );
        assert!(
            q.text
                .contains("not exists (select 1 from \"busy\" b1 where b1.c0 = (a0.args->0))"),
            "{}",
            q.text
        );
        let q = sql(
            "big(T, E) :- estimate(T, E), E >= 3, status(T, S), S != \"done\".",
            "?- big(T, E).",
        );
        assert_eq!(
            q.binds,
            vec![serde_json::json!(3), serde_json::json!("done")]
        );
        assert!(sql("x(1).", "?- X = 3, Y = X.").text.ends_with(
            "(select distinct jsonb_build_array($1, $1) as r) a order by r limit 101) q"
        ));
        // Arithmetic, builtins and aggregates. Each aggregate is a lateral subquery.
        let q = sql(
            "load(P, N, D) :- person(P), N = count{T : member_of(P, T)}, D = N * 2 + 1, hash(P, H), H > 5.",
            "?- load(\"Ann\", N, D).",
        );
        assert!(
            q.text
                .contains("lateral (select to_jsonb(count(*)) as r from (select distinct")
                && q.text.contains("datalog_calc('*', ")
                && q.text.contains("datalog_hash("),
            "{}",
            q.text
        );
        // The answer's columns: not an aggregate's own variables, nor the steps of arithmetic.
        assert_eq!(
            sql(
                "x(1).",
                "?- person(P), N = count{T : member_of(P, T)}, M = N * 2 + 1."
            )
            .vars,
            ["P", "N", "M"]
        );
    }

    #[test]
    fn mistakes_say_where_and_what() {
        let v = vocab(BASE);
        let e = |src: &str| {
            parse_check(src, &v)
                .err()
                .map(|e| e.show(src))
                .unwrap_or_default()
        };
        assert_eq!(
            e("r(X, Y) :- depend(X, Y)."),
            "1:12: no predicate depend: did you mean depends? there are depends, estimate, member_of, person, r, status, team\n\
            r(X, Y) :- depend(X, Y).\n           ^"
        );
        assert!(
            e("r(X, Y) :- depends(X Y).")
                .starts_with("1:22: expected \",\" or \")\" in depends(…), found \"Y\"")
        );
        assert!(
            e("r(X, Y) :- depends(X, Z).")
                .starts_with("1:6: Y in the head of r is in no positive literal of its body")
        );
        assert!(
            e("r(X) :- person(X), not member_of(X, T).")
                .starts_with("1:37: T in not member_of(…) is in no other literal")
        );
        assert!(
            e("p(X) :- person(X), not q(X).\nq(X) :- person(X), not p(X).")
                .contains("negation cannot go through recursion")
        );
        assert!(e("r(X) :- depends(X).").starts_with("1:9: depends takes 2 places, here 1"));
        assert!(e("depends(1).").starts_with("1:1: depends has 2 places, here 1"));
        assert!(e("depends(X, 1).").starts_with("1:9: a fact has no variables"));
        assert!(e("r(X, Y) :- depends(x, Y).").starts_with("1:20: \"x\" is lower case"));
        assert!(
            e("r(X, Y) :- depends(X, Y)")
                .starts_with("1:25: expected \",\" or \".\" after depends(…), found the end")
        );
        assert!(
            e("r(X) :- person(X).\nq(X) :- r(X).\nretract r.")
                .starts_with("3:1: r is used by the rule q")
        );
        assert!(
            e("retract person.\nperson(\"Ann\").").starts_with("2:1: person is retracted above")
        );
        // Declarations.
        assert!(e("decl x(a: persn).").starts_with("1:8: no type persn"));
        assert!(
            e("decl x(a: string, a: string).").starts_with("1:19: two places of x are named a")
        );
        assert!(e("decl x(a, b).").starts_with("1:9: expected \":\" and a type after the place a"));
        assert!(
            e("decl person(a: string, b: string).").starts_with("1:6: person has 1 places, here 2")
        );
        assert!(
            e("decl x(a: person, b: team) inverse members.")
                .starts_with("1:6: inverse members: the name is taken")
        );
        assert_eq!(e("decl x(a: y) public.\ndecl y(name: string)."), ""); // in any order
        // All at once: a stray character, a broken statement, a typo, an unbound variable; reading goes on after each.
        let all = e(
            "a(X) :- person(X) $ team(X).\nb(X, Y) :- depends(X Y).\nc(X) :- persn(X).\nd(X, Y) :- person(X).\n?- c(X).",
        );
        let at: Vec<String> = all
            .split("\n\n")
            .map(|m| m.splitn(3, ':').take(2).collect::<Vec<_>>().join(":"))
            .collect();
        assert_eq!(at, vec!["1:19", "2:22", "3:9", "4:6"], "{all}");
    }

    #[test]
    fn concat_is_allowed_in_a_seed_but_never_in_a_recursive_step() {
        let v = vocab(BASE);
        let guarded = r#"path("a",0). path(Y,N) :- path(X,N), N < 10, concat(X,X,Y)."#;
        let err = parse_check(guarded, &v).unwrap_err();
        assert!(
            err.show(guarded)
                .contains("concat is not allowed in a recursive step")
        );
        parse_check(
            r#"path(X) :- person(P), concat(P,"!",X). path(Y) :- path(X), depends(X,Y)."#,
            &v,
        )
        .unwrap();
    }

    #[test]
    fn declared_rule_types_cover_constants_bindings_and_computed_results() {
        let alias = "decl person(id:string). active(P) :- person(P).";
        let link = "decl link(key:active,v:string). link(1,\"x\").";
        assert!(parse_check(&format!("{alias} {link}"), &Vocab::default()).is_err());
        assert!(parse_check(link, &vocab(alias)).is_err());
        let v = vocab(&format!("{BASE} decl score(who: person, points: number)."));
        for rule in [
            "score(P, P) :- person(P).",
            "score(P, false) :- person(P).",
            "score(P, S) :- S = P, person(P).",
            "score(P, S) :- person(P), concat(P, P, S).",
            "score(P, N) :- person(P), N = max{T : member_of(P,T)}.",
            "score(P, N) :- person(P), N = sum{T : member_of(P,T)}.",
            "score(P, N) :- estimate(P, N), person(N).",
            "score(N, N) :- N = count{X : person(X)}.",
        ] {
            let err = parse_check(rule, &v).expect_err(rule);
            assert!(err.show(rule).contains("incompatible"), "{rule}: {err:?}");
        }
    }

    #[test]
    fn compatible_aggregates_and_recursive_rules_keep_their_types() {
        let v = vocab(BASE);
        parse_check(
            "decl ancestor(a: person, b: person).
             ancestor(P,Q) :- member_of(P,T), member_of(Q,T).
             ancestor(P,Q) :- ancestor(P,R), ancestor(R,Q).
             decl stats(a: number, b: string, c: number, d: number).
             stats(K,P,N,S) :- (K,P) = max{Days,T : estimate(T,Days)},
                N = count{X : person(X)}, S = sum{X : estimate(_,X)}.
             decl result(x: number). result(N) :- depends(_,X), N = X + 1.
             decl item(key: number). decl owned(who: person, what: item).
             owned(P, N) :- person(P), item(N).",
            &v,
        )
        .unwrap();
    }

    #[test]
    fn places_get_names_and_types() {
        let v = vocab(&format!(
            "{BASE}
            mate(X, Y) :- member_of(X, T), member_of(Y, T), X != Y.
            idle(Who) :- person(Who), not mate(Who, _).
            load(T, Days) :- estimate(T, Days).
            likes(\"Ann\", 3).
            a(X) :- b(X).  b(X) :- a(X)."
        ));
        let t = v.types();
        assert_eq!(t["mate"], ["person", "person"]);
        assert_eq!(t["idle"], ["person"]); // people, not a kind of its own
        assert_eq!(t["load"], ["string", "number"]);
        assert_eq!(t["likes"], ["any", "any"]);
        assert_eq!(t["person"], ["string"]);
        assert_eq!(v.get("idle").unwrap().decl(), "idle(who)");
        assert_eq!(v.get("likes").unwrap().decl(), "likes(a, b)");
        assert_eq!(
            v.get("member_of").unwrap().decl(),
            "member_of(person: person, team: team) inverse members"
        );
        let id = |n: &str| v.get(n).unwrap().id;
        assert_eq!(
            v.needs("idle"),
            [id("idle"), id("person"), id("mate"), id("member_of")]
        );
    }

    #[test]
    fn printing_round_trips() {
        let src = "r(X, Y) :- depends(X, Y), not person(Y), status(Y, \"a \\\"b\\\" \\\\\"), X != Y, 5 = X.";
        let Stmt::Clause(c) = &parse(src).unwrap()[0] else {
            panic!()
        };
        assert_eq!(print_clause(c), src);
        let back: Vec<Lit> = c
            .body
            .iter()
            .map(|l| lit_from_json(&l.pred, l.negated, &args_json(l)))
            .collect();
        assert_eq!(
            back.iter().map(|l| &l.args).collect::<Vec<_>>(),
            c.body.iter().map(|l| &l.args).collect::<Vec<_>>()
        );
        // An aggregate keeps its body in its args; arithmetic is builtins, kept as any comparison is.
        let src = "r(G, K, A) :- g(G), (K, A) = min{K2, A2 : t(A2, K2), not u(A2), K3 = K2 * 2, K3 > 1}, hash(G, H), H > 3.";
        let Stmt::Clause(c) = &parse(src).unwrap()[0] else {
            panic!()
        };
        let back: Vec<Lit> = c
            .body
            .iter()
            .map(|l| lit_from_json(&l.pred, l.negated, &args_json(l)))
            .collect();
        assert_eq!(
            print_clause(&Clause {
                head: c.head.clone(),
                body: back
            }),
            src
        );
    }
}
