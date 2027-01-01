//! Shared Datalog semantics for MCP and GraphQL.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::http::StatusCode;
use dl::{Pred, Stmt, Term, Vocab};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::Instrument;

use super::{Actor, MAX_LIMIT, Tx, db_error, objects, schema};
use crate::telemetry;

#[derive(Debug)]
pub(super) struct Error(pub StatusCode, pub String);
pub(super) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

/// Short predicate names. A name the program places in a circle comes first, then the namespace of the
/// circle after @, then an exact name, then the only editable namespace that has it. Quoted business keys
/// and variables are opaque.
struct Names<'a> {
    visible: &'a Vocab,
    local: HashSet<String>,
    placed: HashMap<String, String>,
    /// Editable circles and their namespace prefixes.
    scopes: Vec<(String, String)>,
}

impl<'a> Names<'a> {
    fn new(visible: &'a Vocab) -> Result<Self> {
        let mut scopes = vec![];
        for clause in visible
            .get("hub_edit_scope")
            .map_or(&[][..], |p| &p.clauses)
        {
            if let [Value::String(circle), Value::String(ns)] = tuple(&clause.head)?.as_slice() {
                scopes.push((circle.clone(), format!("{ns}_")));
            }
        }
        Ok(Self {
            visible,
            local: HashSet::new(),
            placed: HashMap::new(),
            scopes,
        })
    }

    fn prefix(&self, circle: &str) -> Option<&str> {
        let scope = self.scopes.iter().find(|(id, _)| id == circle)?;
        Some(&scope.1)
    }

    fn known(&self, name: &str) -> bool {
        // Ontology shorthand gives way to a predicate of a circle.
        self.visible.get(name).is_some_and(|p| p.id >= -5) || self.local.contains(name)
    }

    fn find(&self, name: &str, prefix: Option<&str>) -> Result<String> {
        if let Some(full) = self.placed.get(name) {
            return Ok(full.clone());
        }
        let preferred = prefix.map(|p| format!("{p}{name}"));
        if let Some(full) = preferred.filter(|n| self.known(n)) {
            return Ok(full);
        }
        if self.known(name) || name.starts_with("hub_") {
            return Ok(name.into());
        }
        let mut found = self
            .scopes
            .iter()
            .map(|(_, p)| format!("{p}{name}"))
            .filter(|n| self.known(n));
        let first = found.next();
        if found.next().is_some() {
            return Err(Error::new(format!(
                "Several circles have {name}. Use its full name"
            )));
        }
        Ok(first.unwrap_or_else(|| name.into()))
    }

    /// Puts a predicate of the program into the namespace of its circle.
    fn place(&mut self, name: &str, circle: &str) -> String {
        let full = match self.prefix(circle) {
            Some(p) if !name.starts_with(p) && !name.starts_with("hub_") => {
                let own = format!("{p}{name}");
                if self.known(name) && !self.known(&own) {
                    name.into()
                } else {
                    own
                }
            }
            _ => name.to_owned(),
        };
        self.local.insert(full.clone());
        self.placed.insert(name.into(), full.clone());
        full
    }

    fn qualify(&self, lits: &mut [dl::Lit], prefix: Option<&str>) -> Result<()> {
        for lit in lits {
            if !dl::is_op(lit) {
                let circle = dl::take_circle(lit);
                let named = match &circle {
                    Some(Term::Val(dl::Val::Str(circle))) => self.prefix(circle),
                    _ => None,
                };
                lit.pred = self.find(&lit.pred, named.or(prefix))?;
                if let Some(circle) = circle {
                    lit.pred.push('@');
                    lit.args.push(circle);
                    lit.arg_pos.push(lit.pos);
                }
            }
            self.qualify(&mut lit.body, prefix)?;
        }
        Ok(())
    }
}

#[tracing::instrument(name = "datalog.ask", skip_all)]
pub(super) async fn ask(
    tx: &mut Tx,
    old: &Vocab,
    program: &str,
    limit: i64,
    after: Option<&[Value]>,
) -> Result<Value> {
    if program.len() > 32_000 || !(1..=MAX_LIMIT).contains(&limit) {
        return Err(Error::new("Invalid query length or row limit"));
    }
    let mut parsed = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
    resolve_circles(tx, &mut parsed).await?;
    let mut names = Names::new(old)?;
    names.local.extend(parsed.iter().filter_map(|s| match s {
        Stmt::Clause(c) => Some(c.head.pred.clone()),
        _ => None,
    }));
    for statement in &mut parsed {
        match statement {
            Stmt::Clause(c) => names.qualify(&mut c.body, None)?,
            Stmt::Ask { body, .. } => names.qualify(body, None)?,
            _ => {}
        }
    }
    let vocab = dl::declared(&parsed, old);
    dl::check(&parsed, old, &vocab).map_err(|e| Error::new(e.show(program)))?;
    let [prefix @ .., Stmt::Ask { body, .. }] = parsed.as_slice() else {
        return Err(Error::new("End a read with one ?- query"));
    };
    let mut rules = old.rules_map();
    let dependencies: HashSet<_> = old
        .0
        .iter()
        .flat_map(|pred| &pred.clauses)
        .flat_map(|clause| dl::deep(&clause.body))
        .map(|(lit, _)| dl::base(&lit.pred))
        .collect();
    for statement in prefix {
        let Stmt::Clause(clause) = statement else {
            return Err(Error::new(
                "Only temporary facts and rules may precede the query",
            ));
        };
        let name = &clause.head.pred;
        if old.get(name).is_some() || dependencies.contains(name.as_str()) {
            return Err(Error::new("Use a fresh name for each temporary predicate"));
        }
        // Local predicates consist entirely of these clauses. They have no stored fact branch.
        rules.entry(name.clone()).or_default().push(clause.clone());
    }

    let sql = dl::sql::compile(&rules, body, &vocab, limit as usize, after).map_err(Error::new)?;
    answer(tx, sql, limit as usize).await
}

async fn answer(tx: &mut Tx, sql: dl::Sql, limit: usize) -> Result<Value> {
    let (columns, mut rows) = super::run(tx, sql).await?;
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    Ok(json!({"columns":columns,"rows":rows,"truncated":truncated}))
}

#[derive(sqlx::FromRow)]
struct Definition {
    id: i64,
    name: String,
    places: Value,
    one: bool,
    inverse: Option<String>,
    mine: bool,
    managed: bool,
    clauses: Vec<String>,
}

pub(super) async fn catalog(tx: &mut Tx) -> anyhow::Result<Vocab> {
    let rows = sqlx::query_as::<_, Definition>(
        r#"with circles as materialized (select * from datalog.my_circles()),
         members as materialized (select * from datalog.circle_members())
         select p.id, p.name, p.places, p.one, p.inverse, p.managed, datalog.can_declare(p.writer_circle) as mine,
           array(select c.text from datalog.clause c where c.predicate = p.id order by position) as clauses
         from datalog.predicate p
         union all
         select -1,'hub_grant','[{"name":"principal","type":"string"},{"name":"circle","type":"string"},{"name":"right","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_grant(%s,%s,%s).',
                    to_json(principal),to_json(circle),to_json(g)) from members,unnest(rights) g)
         union all
         select -2, 'hub_edit_scope', '[{"name":"circle","type":"string"},{"name":"namespace","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_edit_scope(%s,%s).',s->'circle',s->'namespace')
                     from jsonb_array_elements(graph.ontology_edit_scopes()) s
                     where datalog.can_declare(s->>'circle'))
         union all
         select -3,'hub_member','[{"name":"principal","type":"string"},{"name":"circle","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_member(%s,%s).',to_json(u),to_json(c))
                    from (select current_setting('hub.actor',true) as u,c from circles,unnest(member_of) c
                          union select principal,circle from members order by 2,1) m)
         union all
         select -4,'hub_parent','[{"name":"child","type":"string"},{"name":"parent","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_parent(%s,%s).',pair->0,pair->1)
                    from circles,jsonb_array_elements(parents) pair)
         union all
         select -5,'hub_belongs','[{"name":"principal","type":"string"},{"name":"circle","type":"string"}]'::jsonb,
                false,null,false,true,array['hub_belongs(U,C) :- hub_member(U,C).',
                    'hub_belongs(U,P) :- hub_belongs(U,C), hub_parent(C,P).']
         union all
         select -5-row_number() over(order by k.kind), k.kind, '[{"name":"id","type":"string"}]'::jsonb,
                false,null,false,true,array[format('%s(X) :- hub_kind(X,%s).',k.kind,to_json(k.kind))]
         from graph.node_kind k
         where k.account=public.instance_account() and graph.visible(k.circle_labels)
           and exists(select from datalog.predicate where name='hub_kind' and managed)
         union all
         select -1000000-row_number() over(order by r.rel), r.rel,
                '[{"name":"src","type":"hub_node"},{"name":"dst","type":"hub_node"}]'::jsonb,
                false,null,false,true,array[format('%s(X,Y) :- hub_edge(X,%s,Y).',r.rel,to_json(r.rel))]
         from (select distinct rel from graph.rel_shape
               where account=public.instance_account() and graph.visible(circle_labels)) r
         where exists(select from datalog.predicate where name='hub_edge' and managed)
         order by name, id desc"#
    ).fetch_all(&mut **tx).instrument(telemetry::db_span("read Datalog catalog")).await?;
    let mut vocab = Vocab::default();
    // Stored names and built-ins have priority over ontology shorthand.
    let mut names: HashSet<_> = rows
        .iter()
        .filter(|r| r.id >= -5)
        .flat_map(|r| std::iter::once(&r.name).chain(&r.inverse))
        .map(|name| name.replace('_', ""))
        .chain(schema::reserved_names())
        .collect();
    for row in rows {
        if row.id < -5 {
            let key = row.name.replace('_', "");
            if row.name.starts_with("hub_")
                || dl::reserved(&row.name)
                || dl::TYPES.contains(&key.as_str())
                || matches!(key.as_str(), "not" | "retract" | "decl" | "true" | "false")
                || !names.insert(key)
            {
                continue;
            }
        }
        let places = row
            .places
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("invalid Datalog places"))?
            .iter()
            .map(|p| dl::Place {
                name: p["name"].as_str().unwrap_or_default().into(),
                ty: p["type"].as_str().map(String::from),
            })
            .collect();
        let mut clauses = vec![];
        for text in row.clauses {
            let Ok(parsed) = dl::parse(&text) else {
                anyhow::bail!("invalid stored rule")
            };
            let [Stmt::Clause(c)] = parsed.as_slice() else {
                anyhow::bail!("invalid stored clause")
            };
            anyhow::ensure!(
                c.head.pred == row.name && (row.id < 0 || !c.body.is_empty()),
                "invalid stored rule head"
            );
            clauses.push(c.clone());
        }
        // Write authority is checked against the selected fact audience by RLS at write time.
        vocab.0.push(Pred {
            // Negative IDs have no persisted facts.
            input: row.id < 0,
            // A managed predicate has rules or a view over the source tables.
            view: row.id > 0 && row.managed && clauses.is_empty(),
            id: row.id,
            name: row.name,
            places,
            one: row.one,
            inverse: row.inverse,
            mine: row.mine && !row.managed,
            writes: !row.managed,
            clauses,
            ..Default::default()
        });
    }
    Ok(vocab)
}

fn tuple(lit: &dl::Lit) -> Result<Vec<Value>> {
    lit.args
        .iter()
        .map(|term| match term {
            Term::Val(value) => Ok(value.to_json()),
            _ => Err(Error::new("A stored fact requires literal values")),
        })
        .collect()
}

async fn declare(
    tx: &mut Tx,
    circles: &BTreeMap<String, String>,
    old: &Vocab,
    vocab: &mut Vocab,
) -> Result<()> {
    for p in &mut vocab.0 {
        if let Some(prior) = old.get(&p.name) {
            if prior.places != p.places || prior.one != p.one || prior.inverse != p.inverse {
                return Err(Error::new(
                    "Existing predicate definitions cannot be replaced",
                ));
            }
            continue;
        }
        let places = Value::Array(
            p.places
                .iter()
                .map(|place| json!({"name": place.name, "type": place.ty}))
                .collect(),
        );
        p.id = sqlx::query_scalar(
            "insert into datalog.predicate(name,places,one,inverse,circle_labels,writer_circle)
             values($1,$2,$3,$4,array[$5],$5) returning id",
        )
        .bind(&p.name)
        .bind(places)
        .bind(p.one)
        .bind(&p.inverse)
        .bind(circles.get(&p.name))
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    Ok(())
}

async fn rules(
    tx: &mut Tx,
    vocab: &Vocab,
    clauses: BTreeMap<String, Vec<String>>,
    circles: &BTreeMap<String, String>,
) -> Result<()> {
    for (name, texts) in clauses {
        let pred = vocab
            .get(&name)
            .ok_or_else(|| Error::new("Unknown predicate"))?;
        if !pred.clauses.is_empty() {
            if !pred.clauses.iter().map(dl::print_clause).eq(texts) {
                return Err(Error::new("A different rule already exists"));
            }
            continue;
        }
        for (index, text) in texts.into_iter().enumerate() {
            let written = sqlx::query(
                "insert into datalog.clause(predicate,position,text)
                 select id,$2,$3 from datalog.predicate where id=$1 and writer_circle=$4",
            )
            .bind(pred.id)
            .bind(index as i32)
            .bind(text)
            .bind(circles.get(&name))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
            if written.rows_affected() != 1 {
                return Err(Error::new("Predicate belongs to another circle"));
            }
        }
    }
    Ok(())
}

// One fact per audience, whoever wrote it. A retraction or functional replacement touches only
// that audience: the named circle, or the private facts of the caller.
async fn write_facts(
    tx: &mut Tx,
    changes: Vec<Value>,
    circle: &str,
    owner: Option<&str>,
) -> Result<()> {
    let input = Value::Array(changes);
    // The circle is locked, so of two programs that withdraw one fact the second finds nothing.
    let missing: Option<(String, Value)> = sqlx::query_as(
        "select p.name,c.args from jsonb_to_recordset($1) as c(predicate bigint, args jsonb, retract boolean)
         join datalog.predicate p on p.id=c.predicate
         where c.retract and not exists(select from datalog.fact f
             where f.predicate=c.predicate and f.args=c.args
               and f.private_owner is not distinct from $3 and ($3 is not null or f.circle_labels=array[$2])) limit 1",
    )
    .bind(&input)
    .bind(circle)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    if let Some((name, args)) = missing {
        let whose = owner.map_or(format!("in the circle {circle}"), |_| {
            "among your private facts".into()
        });
        return Err(Error(
            StatusCode::CONFLICT,
            format!("Nothing to withdraw {whose}: {name}{args}"),
        ));
    }
    sqlx::query(
        "delete from datalog.fact f using jsonb_to_recordset($1)
             as c(predicate bigint, args jsonb, retract boolean, one boolean)
         where f.predicate=c.predicate
           and f.private_owner is not distinct from $3 and ($3 is not null or f.circle_labels=array[$2])
           and case when c.retract then f.args=c.args
                    else c.one and f.args - -1 = c.args - -1 and f.args <> c.args end",
    )
    .bind(&input)
    .bind(circle)
    .bind(owner)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "insert into datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
         select predicate,args,array[$2],$2,$3,'program' from jsonb_to_recordset($1)
             as c(predicate bigint, args jsonb, retract boolean)
         where not retract and not exists(select from datalog.fact f
             where f.predicate=c.predicate and f.args=c.args and f.private_owner is not distinct from $3
               and ($3 is not null or f.circle_labels=array[$2]))
         on conflict (predicate,circle_labels,private_owner,source_key,fact_key) do nothing")
        .bind(&input).bind(circle).bind(owner)
        .execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

fn predicate(statement: &mut Stmt) -> Option<&mut String> {
    match statement {
        Stmt::Decl(d) => Some(&mut d.name),
        Stmt::Clause(dl::Clause { head: lit, .. })
        | Stmt::Derive(dl::Clause { head: lit, .. })
        | Stmt::RetractFact(lit) => Some(&mut lit.pred),
        _ => None,
    }
}

/// Takes the circle off a written statement: where a fact is shared, or who owns a declaration or a rule.
fn target(statement: &mut Stmt) -> Result<Option<String>> {
    let lit = match statement {
        Stmt::Decl(d) => return Ok(d.circle.take()),
        Stmt::Clause(dl::Clause { head: lit, .. })
        | Stmt::Derive(dl::Clause { head: lit, .. })
        | Stmt::RetractFact(lit) => lit,
        _ => return Ok(None),
    };
    match dl::take_circle(lit) {
        None => Ok(None),
        Some(Term::Val(dl::Val::Str(circle))) => Ok(Some(circle)),
        Some(_) => Err(Error::new("Write into a named circle: @\"circle\"")),
    }
}

/// Puts the ID of a circle in place of the name of its team, everywhere in a program.
async fn resolve_circles(tx: &mut Tx, statements: &mut [Stmt]) -> Result<()> {
    fn named<'a>(lits: &'a mut [dl::Lit], out: &mut Vec<&'a mut String>) {
        for lit in lits {
            let dl::Lit {
                pred, args, body, ..
            } = lit;
            if pred.ends_with('@')
                && let Some(Term::Val(dl::Val::Str(circle))) = args.last_mut()
            {
                out.push(circle);
            }
            named(body, out);
        }
    }
    let mut circles = vec![];
    for statement in statements {
        match statement {
            Stmt::Decl(d) => circles.extend(&mut d.circle),
            Stmt::Clause(c) | Stmt::Derive(c) => {
                named(std::slice::from_mut(&mut c.head), &mut circles);
                named(&mut c.body, &mut circles);
            }
            Stmt::RetractFact(lit) => named(std::slice::from_mut(lit), &mut circles),
            Stmt::Ask { body, .. } => named(body, &mut circles),
            _ => {}
        }
    }
    let mut ids = HashMap::<String, String>::new();
    for circle in circles {
        if !ids.contains_key(circle) {
            if ids.len() == 32 {
                return Err(Error::new("A program names at most 32 circles"));
            }
            ids.insert(circle.clone(), circle_id(tx, circle).await?);
        }
        circle.clone_from(&ids[circle.as_str()]);
    }
    Ok(())
}

/// A circle by its ID or by the unique name of its team.
async fn circle_id(tx: &mut Tx, name: &str) -> Result<String> {
    let found: Vec<String> = sqlx::query_scalar(
        "with mine as materialized (select unnest(graph.visible_circles()) as id)
         select id from mine where id=$1
         union select id from mine where id in (select graph.short_id(n.id) from graph.node n
                 where n.name=$1 and n.kind='virtual_team' and n.retired_at is null)",
    )
    .bind(name)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    match found.as_slice() {
        [id] => Ok(id.clone()),
        [] => Err(Error(StatusCode::FORBIDDEN, "Circle unavailable".into())),
        _ => Err(Error::new(
            "Several circles have this name. Use the circle ID",
        )),
    }
}

#[tracing::instrument(name = "datalog.apply", skip_all)]
pub(super) async fn apply_program(
    tx: &mut Tx,
    actor: &Actor,
    program: &str,
    operation_id: Option<&str>,
) -> Result<Value> {
    if program.len() > MAX_PROGRAM {
        return Err(Error::new("Invalid program size"));
    }
    let mut statements = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
    let question = statements.pop_if(|s| matches!(s, Stmt::Ask { .. }));
    if statements.iter().any(|s| matches!(s, Stmt::Ask { .. })) {
        return Err(Error::new("End a write with at most one ?- query"));
    }
    let count = statements.len();
    if !(1..=4096).contains(&count) {
        return Err(Error::new("Expected 1 to 4096 Datalog statements"));
    }
    let digest = format!("{:x}", Sha256::digest(program));
    let done = match operation_id {
        Some(id) => receipt(tx, actor, id, &digest).await?,
        None => None,
    };
    // Circles come first, so the rest of the program can use them.
    let (policy, statements): (Vec<_>, Vec<_>) = statements.into_iter().partition(is_policy);
    if done.is_none() {
        change_circles(tx, actor, policy).await?;
    }
    let (steps, mut statements): (Vec<_>, Vec<_>) = statements
        .into_iter()
        .partition(|s| handoff_step(s).is_some());
    for (action, fact) in steps.iter().filter_map(handoff_step) {
        if done.is_some() {
            break;
        }
        advance_handoff(tx, actor, action, &tuple(fact)?).await?;
    }
    statements.extend(question);
    resolve_circles(tx, &mut statements).await?;
    let question = statements.pop_if(|s| matches!(s, Stmt::Ask { .. }));
    let targets: Vec<_> = statements.iter_mut().map(target).collect::<Result<_>>()?;
    let replayed = done.is_some();
    let (private, new) = if let Some(result) = done {
        result
    } else if statements.is_empty() {
        (0, objects::New::new())
    } else {
        write_program(tx, actor, program, statements, &targets).await?
    };
    let mut result = json!({"statements":count,"private":private});
    if let Some(id) = operation_id {
        if !replayed {
            sqlx::query("insert into datalog.receipt(actor,actor_kind,operation_id,digest,result) values($1,$2,$3,$4,$5)")
                .bind(&actor.id)
                .bind(&actor.kind)
                .bind(id)
                .bind(&digest)
                .bind(sqlx::types::Json((private, &new)))
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
        }
        result["replayed"] = replayed.into();
    }
    if let Some(Stmt::Ask { mut body, pos }) = question {
        let vocab = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid catalog"))?;
        let names = Names::new(&vocab)?;
        // The query uses the short names of the program's only circle.
        let circles: BTreeSet<_> = targets.iter().flatten().collect();
        let only = circles.first().filter(|_| circles.len() == 1);
        let prefix = only.and_then(|circle| names.prefix(circle));
        names.qualify(&mut body, prefix)?;
        // In the query the variable of a new object is that object.
        let asked: BTreeSet<_> = dl::deep(&body)
            .into_iter()
            .flat_map(|(lit, _)| &lit.args)
            .filter_map(|arg| match arg {
                Term::Var(name) => Some((name.clone(), new.get(name)?.clone())),
                _ => None,
            })
            .collect();
        body.extend(asked.into_iter().map(|(name, id)| dl::Lit {
            pred: "=".into(),
            args: vec![Term::Var(name), Term::Val(dl::Val::Str(id))],
            negated: false,
            pos,
            arg_pos: vec![pos; 2],
            body: vec![],
        }));
        let ask = [Stmt::Ask { body, pos }];
        dl::check(&ask, &vocab, &vocab).map_err(|e| Error::new(e.show(program)))?;
        let [Stmt::Ask { body, .. }] = &ask else {
            unreachable!()
        };
        let limit = super::DEFAULT_LIMIT as usize;
        let sql =
            dl::sql::compile(&vocab.rules_map(), body, &vocab, limit, None).map_err(Error::new)?;
        let Value::Object(rows) = answer(tx, sql, limit).await? else {
            unreachable!()
        };
        result.as_object_mut().expect("write result").extend(rows);
    }
    Ok(result)
}

/// Bytes of a program, and of the facts that it computes.
const MAX_PROGRAM: usize = 256 * 1024;

/// What an earlier call of this actor with the same operation ID wrote: the count of private facts and the new
/// objects. The final query of a retry runs again, under the access that the actor has now.
async fn receipt(
    tx: &mut Tx,
    actor: &Actor,
    id: &str,
    digest: &str,
) -> Result<Option<(usize, objects::New)>> {
    if !(1..=128).contains(&id.len())
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
    {
        return Err(Error::new(
            "operation_id: 1 to 128 letters, digits, dots, underscores, colons or dashes",
        ));
    }
    // A parallel retry waits here and then reads the receipt.
    serialize(tx, &format!("{}/{}/{id}", actor.kind, actor.id)).await?;
    let saved: Option<(String, sqlx::types::Json<(usize, objects::New)>)> = sqlx::query_as(
        "select digest,result from datalog.receipt where (actor,actor_kind,operation_id)=($1,$2,$3)",
    )
    .bind(&actor.id)
    .bind(&actor.kind)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    match saved {
        Some((saved, _)) if saved != digest => Err(Error(
            StatusCode::CONFLICT,
            "This operation_id belongs to another program".into(),
        )),
        saved => Ok(saved.map(|(_, result)| result.0)),
    }
}

/// Replaces each `+head :- body.` with the facts that its body gives. The body reads the state before the program.
async fn derive(
    tx: &mut Tx,
    old: &Vocab,
    program: &str,
    statements: Vec<(Stmt, Option<String>)>,
) -> Result<Vec<(Stmt, Option<String>)>> {
    let rules: Vec<_> = statements
        .iter()
        .filter(|(s, _)| matches!(s, Stmt::Derive(_)))
        .cloned()
        .collect();
    if rules.is_empty() {
        return Ok(statements);
    }
    for (rule, _) in &rules {
        dl::check(std::slice::from_ref(rule), old, old).map_err(|e| Error::new(e.show(program)))?;
    }
    // Lock what the facts are about and read again, so a value computed from the old one never loses an update.
    let subjects = |facts: &[(Stmt, Option<String>)]| -> BTreeSet<String> {
        facts
            .iter()
            .filter_map(|(s, _)| match s {
                Stmt::Clause(dl::Clause { head: lit, .. }) | Stmt::RetractFact(lit) => {
                    match lit.args.first() {
                        Some(Term::Val(dl::Val::Str(id))) => Some(id.clone()),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    };
    let before = subjects(&derived(tx, old, &rules).await?);
    objects::lock(tx, &(&before | &subjects(&statements))).await?;
    let facts = derived(tx, old, &rules).await?;
    if subjects(&facts) != before {
        return Err(Error(
            StatusCode::CONFLICT,
            "Another program changed the same objects. Send the program again".into(),
        ));
    }
    Ok(statements
        .into_iter()
        .filter(|(s, _)| !matches!(s, Stmt::Derive(_)))
        .chain(facts)
        .collect())
}

async fn derived(
    tx: &mut Tx,
    old: &Vocab,
    rules: &[(Stmt, Option<String>)],
) -> Result<Vec<(Stmt, Option<String>)>> {
    let (mut facts, mut bytes, mut limit) = (vec![], 0, MAX_LIMIT as usize);
    for (rule, circle) in rules {
        let Stmt::Derive(dl::Clause { head, body }) = rule else {
            continue;
        };
        // The limits are for the whole program, as they are for the facts that it spells out.
        let (vars, rows) = super::evaluate(tx, old, body, limit).await?;
        if rows.is_empty() {
            return Err(Error(
                StatusCode::CONFLICT,
                format!("+{}: the condition matches nothing", head.pred),
            ));
        }
        if rows.len() > limit {
            return Err(Error::new(format!(
                "+{}: more than {MAX_LIMIT} matches in one program",
                head.pred
            )));
        }
        limit -= rows.len();
        // Several matches can give one fact.
        let mut seen = HashSet::new();
        for row in rows {
            let mut fact = head.clone();
            for arg in &mut fact.args {
                if let Term::Var(name) = arg {
                    let column = vars.iter().position(|v| v == name);
                    let column = column.ok_or_else(|| Error::new("Unbound variable"))?;
                    *arg = Term::Val(dl::Val::from_json(&row[column]));
                }
            }
            let text = dl::print_lit(&fact);
            let size = text.len();
            if seen.insert(text) {
                bytes += size;
                if bytes > MAX_PROGRAM {
                    return Err(Error::new("The computed facts exceed 256 KiB"));
                }
                let fact = dl::Clause {
                    head: fact,
                    body: vec![],
                };
                facts.push((Stmt::Clause(fact), circle.clone()));
            }
        }
    }
    Ok(facts)
}

/// The facts that move a handoff on. Withdrawing it from the queue claims it, so only one worker sends it.
fn handoff_step(statement: &Stmt) -> Option<(&'static str, &dl::Lit)> {
    match statement {
        Stmt::RetractFact(lit) if lit.pred == "hub_queued" => Some(("claim", lit)),
        Stmt::Clause(dl::Clause { head, body }) if body.is_empty() => match head.pred.as_str() {
            "hub_accepted" => Some(("accepted", head)),
            "hub_delivered" => Some(("delivered", head)),
            "hub_acknowledged" => Some(("acknowledged", head)),
            _ => None,
        },
        _ => None,
    }
}

async fn advance_handoff(tx: &mut Tx, actor: &Actor, action: &str, args: &[Value]) -> Result<()> {
    let (id, destination, proof) = match args {
        [Value::String(id), Value::String(to)] if action == "claim" => (id, to, ""),
        [Value::String(id), Value::String(to), Value::String(proof)] if action != "claim" => {
            (id, to, proof.as_str())
        }
        _ => {
            return Err(Error::new(
                "Use retract hub_queued(\"handoff\", \"destination\"), then hub_accepted, hub_delivered and \
                 hub_acknowledged(\"handoff\", \"destination\", \"proof\")",
            ));
        }
    };
    crate::handoffs::dispatch(tx, actor, id, destination, action, proof)
        .await
        .map_err(objects::failed)
}

const RIGHTS: [&str; 5] = ["write", "agent_read", "agent_write", "schema", "owner"];

fn is_policy(statement: &Stmt) -> bool {
    let (Stmt::Clause(dl::Clause { head, .. }) | Stmt::RetractFact(head)) = statement else {
        return false;
    };
    matches!(
        dl::base(&head.pred),
        "hub_parent" | "hub_member" | "hub_grant"
    )
}

/// Changes of one member: the membership itself and single rights. `true` asserts, `false` withdraws.
#[derive(Default)]
struct Member {
    member: Option<bool>,
    rights: BTreeMap<String, bool>,
}

/// Writes the circle relations as they are read. A new parent link creates the circle for its author.
async fn change_circles(tx: &mut Tx, actor: &Actor, mut statements: Vec<Stmt>) -> Result<()> {
    statements.sort_by_key(|s| !matches!(s, Stmt::Clause(c) if c.head.pred == "hub_parent"));
    let login = || {
        crate::logins::login_user(actor)
            .ok_or_else(|| Error(StatusCode::FORBIDDEN, "Sign in to change a circle".into()))
    };
    let mut members = BTreeMap::<(String, String), Member>::new();
    for statement in statements {
        let (lit, assert) = match statement {
            Stmt::Clause(c) if c.body.is_empty() => (c.head, true),
            Stmt::RetractFact(lit) => (lit, false),
            _ => return Err(Error::new("Circle relations take facts, not rules")),
        };
        // An argument that is not a string fails the match below.
        let args: Vec<String> = tuple(&lit)?
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect::<Option<_>>()
            .unwrap_or_default();
        match (lit.pred.as_str(), args.as_slice()) {
            ("hub_parent", [child, parent]) if assert => {
                let parent = circle_id(tx, parent).await?;
                let (revision, known): (Option<i32>, bool) = sqlx::query_as(
                    "select graph.member_policy_revision(),
                         exists(select from datalog.my_circles(), jsonb_array_elements(parents) pair
                             where (pair->>0,pair->>1)=($1,$2))",
                )
                .bind(child)
                .bind(&parent)
                .fetch_one(&mut **tx)
                .await
                .map_err(db_error)?;
                if !known {
                    let policy = json!({
                        "circles":[{"id":child,"home":false}],
                        "parents":[{"child":child,"parent":parent}],
                        "memberships":[{"circle":child,"userId":login()?,"canWrite":true,"agentRead":true,
                            "agentWrite":true,"canSchema":true,"isOwner":true}]
                    });
                    apply_policy(tx, child, revision, policy).await?;
                }
            }
            ("hub_member" | "hub_grant", [principal, circle, right @ ..])
                if right.len() == usize::from(lit.pred == "hub_grant")
                    && right.iter().all(|r| RIGHTS.contains(&r.as_str())) =>
            {
                let circle = circle_id(tx, circle).await?;
                let member = members.entry((circle, principal.clone())).or_default();
                let repeated = match right {
                    [right] => member.rights.insert(right.clone(), assert),
                    _ => member.member.replace(assert),
                };
                if repeated.is_some() {
                    return Err(Error::new("Only one change per fact key in a program"));
                }
            }
            _ => {
                return Err(Error::new(
                    "Use hub_parent(\"new\", \"home\"), hub_member(\"user:ID\", \"circle\") or \
                     hub_grant(\"user:ID\", \"circle\", right) with write, agent_read, agent_write, schema or owner",
                ));
            }
        }
    }
    // Additions come first and the caller last, so one program can hand a circle over.
    let mut members: Vec<_> = members.into_iter().collect();
    members.sort_by_key(|((_, principal), m)| {
        let withdraws = m.member == Some(false) || m.rights.values().any(|assert| !assert);
        (*principal == actor.id, withdraws)
    });
    for ((circle, principal), change) in members {
        let Some(user) = principal.strip_prefix("user:") else {
            return Err(Error::new("Name a member as \"user:ID\""));
        };
        let (revision, stored): (Option<i32>, Option<Vec<String>>) = sqlx::query_as(
            "select graph.member_policy_revision(),
                 (select rights from datalog.circle_members() where circle=$1 and principal=$2)",
        )
        .bind(&circle)
        .bind(&principal)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        let before: Option<BTreeSet<String>> = stored.map(|r| r.into_iter().collect());
        let mut rights = before.clone().unwrap_or_default();
        for (right, assert) in &change.rights {
            if *assert {
                rights.insert(right.clone());
            } else {
                rights.remove(right);
            }
        }
        let grants = change.rights.values().any(|assert| *assert);
        let after = match change.member {
            Some(false) if grants => {
                return Err(Error::new("A withdrawn member cannot get a right"));
            }
            Some(false) => None,
            None if before.is_none() && !grants => None,
            _ => Some(rights),
        };
        let held = before.as_ref();
        let missing = change.member == Some(false) && held.is_none()
            || change
                .rights
                .iter()
                .any(|(right, assert)| !assert && held.is_none_or(|h| !h.contains(right)));
        // A caller who does not own the circle sees no other members, so the database must refuse them.
        if missing && held.is_none() {
            let policy = json!({"revokeMemberships":[{"circle":circle,"userId":user}]});
            apply_policy(tx, &circle, revision, policy).await?;
        }
        if missing {
            return Err(Error(
                StatusCode::CONFLICT,
                format!("Nothing to withdraw: {principal} does not have this in {circle}"),
            ));
        }
        if after == before && before.is_some() {
            continue;
        }
        let policy = match after {
            None => json!({"revokeMemberships":[{"circle":circle,"userId":user}]}),
            Some(rights) => {
                let has = |right| rights.contains(right);
                if (has("owner") && !has("write")) || (has("agent_write") && !has("agent_read")) {
                    return Err(Error::new(
                        "The right owner needs write, and agent_write needs agent_read",
                    ));
                }
                json!({"memberships":[{"circle":circle,"userId":user,"canWrite":has("write"),
                    "agentRead":has("agent_read"),"agentWrite":has("agent_write"),
                    "canSchema":has("schema"),"isOwner":has("owner")}]})
            }
        };
        apply_policy(tx, &circle, revision, policy).await?;
    }
    Ok(())
}

/// The database checks ownership and journals the change. A concurrent policy change is a conflict.
async fn apply_policy(
    tx: &mut Tx,
    circle: &str,
    revision: Option<i32>,
    policy: Value,
) -> Result<()> {
    sqlx::query("select graph.apply_circle_policy($1,'program:'||gen_random_uuid(),$2,$3)")
        .bind(revision)
        .bind(policy)
        .bind(circle)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

async fn write_program(
    tx: &mut Tx,
    actor: &Actor,
    program: &str,
    mut statements: Vec<Stmt>,
    targets: &[Option<String>],
) -> Result<(usize, objects::New)> {
    let old = catalog(tx)
        .await
        .map_err(|_| Error::new("Invalid catalog"))?;
    let mut names = Names::new(&old)?;
    // The circle of every predicate the program may introduce, by its full name.
    let mut homes = HashMap::<String, String>::new();
    for (s, circle) in statements.iter_mut().zip(targets) {
        let owns = matches!(s, Stmt::Decl(_)) || matches!(s, Stmt::Clause(c) if !c.body.is_empty());
        let (true, Some(circle), Some(name)) = (owns, circle, predicate(s)) else {
            continue;
        };
        if names.placed.get(name).is_some_and(|n| homes[n] != *circle) {
            return Err(Error::new(format!("Give {name} one circle per program")));
        }
        homes.insert(names.place(name, circle), circle.clone());
    }
    for (s, circle) in statements.iter_mut().zip(targets) {
        let mut prefix = circle.as_deref().and_then(|c| names.prefix(c));
        if let Some(name) = predicate(s) {
            *name = names.find(name, prefix)?;
            // The second clause of a rule need not repeat the circle.
            prefix = prefix.or_else(|| names.prefix(homes.get(name)?));
        }
        match s {
            Stmt::Decl(d) => {
                for ty in d.places.iter_mut().filter_map(|p| p.ty.as_mut()) {
                    if !dl::TYPES.contains(&ty.as_str()) {
                        *ty = names.find(ty, prefix)?;
                    }
                }
            }
            Stmt::Clause(c) | Stmt::Derive(c) => names.qualify(&mut c.body, prefix)?,
            _ => {}
        }
    }
    // In one order, so that two programs do not wait for each other.
    let shared: BTreeSet<&String> = targets.iter().flatten().collect();
    for circle in shared {
        lock(tx, circle).await?;
    }
    if statements
        .iter()
        .zip(targets)
        .any(|(s, circle)| circle.is_none() && !objects::is_fact(s, &old))
    {
        serialize(tx, &actor.id).await?;
    }
    let statements = statements
        .into_iter()
        .zip(targets.iter().cloned())
        .collect();
    let (found, rest): (Vec<_>, Vec<_>) = derive(tx, &old, program, statements)
        .await?
        .into_iter()
        .partition(|(s, _)| objects::is_fact(s, &old));
    let new = objects::write(tx, actor, found).await?;
    let (mut statements, targets): (Vec<_>, Vec<_>) = rest.into_iter().unzip();
    for s in &mut statements {
        match s {
            Stmt::Clause(dl::Clause { head: lit, body }) if body.is_empty() => {
                objects::bind(lit, &new);
            }
            Stmt::RetractFact(lit) => objects::bind(lit, &new),
            _ => {}
        }
    }
    let mut vocab = dl::declared(&statements, &old);
    dl::check(&statements, &old, &vocab).map_err(|e| Error::new(e.show(program)))?;
    // Who depends on what: a visible rule or type must never mention a name hidden from one of its readers.
    // The same goes for the ID of a circle that a rule names.
    let mut dependencies = vec![];
    let mut clauses = BTreeMap::<String, Vec<String>>::new();
    let mut facts = vec![];
    for (statement, circle) in statements.iter().zip(&targets) {
        match statement {
            Stmt::Decl(d)
                if !(d.input || d.public || d.readers.is_some() || d.writers.is_some()) =>
            {
                dependencies.extend(
                    d.places
                        .iter()
                        .filter_map(|p| p.ty.as_deref())
                        .filter(|t| !dl::TYPES.contains(t))
                        .map(|t| (d.name.as_str(), t.to_owned())),
                );
            }
            Stmt::Clause(c) if c.body.is_empty() => facts.push((&c.head, circle.as_deref(), false)),
            Stmt::Clause(c) => {
                dependencies.extend(
                    dl::deep(&c.body)
                        .into_iter()
                        .map(|(l, _)| l)
                        .filter(|l| !dl::is_op(l))
                        .flat_map(|l| {
                            let circle = match l.args.last() {
                                Some(Term::Val(dl::Val::Str(c))) if l.pred.ends_with('@') => {
                                    Some(format!("@{c}"))
                                }
                                _ => None,
                            };
                            [Some(dl::base(&l.pred).to_owned()), circle]
                        })
                        .flatten()
                        .map(|needs| (c.head.pred.as_str(), needs)),
                );
                clauses
                    .entry(c.head.pred.clone())
                    .or_default()
                    .push(dl::print_clause(c));
            }
            Stmt::RetractFact(lit) => facts.push((lit, circle.as_deref(), true)),
            _ => return Err(Error::new("Use declarations, rules and facts")),
        }
    }
    // Predicates and rules that the catalog does not have yet, with the circle each was given.
    let mut introduced = BTreeMap::<String, String>::new();
    let added = vocab.0.iter().map(|p| p.name.as_str());
    for name in added.chain(clauses.keys().map(String::as_str)) {
        if old
            .get(name)
            .is_some_and(|p| !p.clauses.is_empty() || !clauses.contains_key(name))
        {
            continue;
        }
        let circle = homes.get(name).ok_or_else(|| {
            Error::new(format!(
                "The new predicate {name} needs a circle: decl {name}(place: string)@\"circle\"."
            ))
        })?;
        introduced.insert(name.into(), circle.clone());
    }
    if let Some(name) = introduced.keys().find(|n| schema::takes_search(n)) {
        return Err(Error::new(format!(
            "The name {name} is reserved for search"
        )));
    }
    // Declared first, so the check below also sees what this program introduces.
    declare(tx, &introduced, &old, &mut vocab).await?;
    let dependencies = dependencies
        .iter()
        .filter_map(|(name, needs)| Some(json!([introduced.get(*name)?, needs])))
        .collect();
    let unsafe_dependency: bool = sqlx::query_scalar(
        "select exists(select from jsonb_array_elements($1) d join (
             select 1 as source, name, circle_labels from datalog.predicate
             union all select 2, kind, circle_labels from graph.node_kind where account=public.instance_account()
             union all select 3, rel, circle_labels from graph.rel_shape where account=public.instance_account()
             union all select 4, '@'||c, array[c] from unnest(graph.visible_circles()) c
         ) p on p.name=d->>1 group by d, source
         having not bool_or(graph.label_covers(array[d->>0],p.circle_labels)))",
    )
    .bind(Value::Array(dependencies))
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if unsafe_dependency {
        return Err(Error::new("Hidden dependency in declaration"));
    }
    let new_schema = !introduced.is_empty();
    // A private fact is stored under the circle of its predicate, which decides who may use the name.
    let stored: HashMap<i64, String> =
        sqlx::query_as("select id,writer_circle from datalog.predicate")
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .collect();
    let (mut keys, mut tuples) = (HashSet::new(), HashSet::new());
    let mut changes = BTreeMap::<(String, bool), Vec<Value>>::new();
    let mut private = 0;
    for (lit, circle, retract) in facts {
        let pred = vocab
            .get(&lit.pred)
            .ok_or_else(|| Error::new("Unknown predicate"))?;
        if !pred.clauses.is_empty() || clauses.contains_key(&pred.name) {
            return Err(Error::new("Derived predicates cannot be asserted"));
        }
        let args = tuple(lit)?;
        let mut key = args.clone();
        // A program can withdraw one value of a `one` predicate and assert the next.
        if pred.one && !retract {
            key.pop();
        }
        let twice = !tuples.insert((pred.id, circle, args.clone()));
        if !keys.insert((pred.id, circle, retract, key)) || twice {
            return Err(Error::new("Only one change per fact key in a program"));
        }
        private += usize::from(circle.is_none());
        let home = circle
            .or_else(|| stored.get(&pred.id).map(String::as_str))
            .ok_or_else(|| Error::new("Unknown predicate"))?;
        changes
            .entry((home.into(), circle.is_none()))
            .or_default()
            .push(json!({"predicate":pred.id,"args":args,"one":pred.one,"retract":retract}));
    }
    if clauses
        .keys()
        .any(|name| old.get(name).is_some_and(|p| p.clauses.is_empty()))
    {
        return Err(Error::new(
            "An existing base predicate cannot become a rule",
        ));
    }
    rules(tx, &vocab, clauses, &introduced).await?;
    for ((circle, personal), changes) in changes {
        let owner = personal.then_some(actor.id.as_str());
        write_facts(tx, changes, &circle, owner).await?;
    }
    if new_schema {
        let catalog = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid stored declarations"))?;
        schema::build(catalog).map_err(|_| Error::new("Invalid generated GraphQL schema"))?;
    }
    Ok((private, new))
}

/// Checks the write grant and serializes writers of one circle.
pub(super) async fn lock(tx: &mut Tx, circle: &str) -> Result<()> {
    let authorized: bool = sqlx::query_scalar("select graph.writable(array[$1],$1)")
        .bind(circle)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
    if !authorized {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Circle write access required".into(),
        ));
    }
    serialize(tx, circle).await
}

/// One writer at a time for a circle, or for the private facts of a person.
async fn serialize(tx: &mut Tx, audience: &str) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext('datalog.write'),hashtext($1))")
        .bind(audience)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

/// The declarations of the seed that people write facts for.
const OWN: [&str; 2] = ["hub_note", "hub_view"];

// Owner-only seed. The source schema and all rules use the ordinary Datalog compiler.
#[tracing::instrument(name = "datalog.declare_graph", skip_all)]
pub(crate) async fn declare_graph(tx: &mut Tx) -> anyhow::Result<()> {
    let circle: String = sqlx::query_scalar("select id from graph.circle where home")
        .fetch_one(&mut **tx)
        .await?;
    let source = include_str!("graph.dl");
    let statements =
        dl::parse_check(source, &Vocab::default()).map_err(|e| anyhow::anyhow!(e.show(source)))?;
    let old = catalog(tx).await?;
    let mut vocab = dl::declared(&statements, &old);
    let mut clauses = BTreeMap::<String, Vec<String>>::new();
    let mut names = vec![];
    for stmt in &statements {
        match stmt {
            Stmt::Decl(d) => {
                anyhow::ensure!(
                    OWN.contains(&d.name.as_str()) || !old.get(&d.name).is_some_and(|p| p.writes),
                    "graph predicate already in use: {}",
                    d.name
                );
                names.push(d.name.as_str());
            }
            Stmt::Clause(c) if !c.body.is_empty() => clauses
                .entry(c.head.pred.clone())
                .or_default()
                .push(dl::print_clause(c)),
            _ => anyhow::bail!("only graph declarations and rules are supported"),
        }
    }
    let homes: BTreeMap<String, String> = names
        .iter()
        .map(|name| (name.to_string(), circle.clone()))
        .collect();
    declare(tx, &homes, &old, &mut vocab)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    rules(tx, &vocab, clauses, &homes)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    sqlx::query("update datalog.predicate set managed=true where name=any($1) and not managed")
        .bind(
            names
                .iter()
                .filter(|n| !OWN.contains(n))
                .collect::<Vec<_>>(),
        )
        .execute(&mut **tx)
        .await?;
    let valid: bool = sqlx::query_scalar(
        "select not exists(select from datalog.predicate where managed and writer_circle<>$1)
         and not exists(select from datalog.predicate p where managed and to_regclass('datalog.'||name) is null
             and not exists(select from datalog.clause where predicate=p.id))")
       .bind(&circle).fetch_one(&mut **tx).await?;
    anyhow::ensure!(valid, "graph catalog does not match the installation");
    schema::build(catalog(tx).await?)
        .map_err(|_| anyhow::anyhow!("invalid generated graph schema"))?;
    Ok(())
}
