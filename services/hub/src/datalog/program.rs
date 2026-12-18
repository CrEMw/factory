//! Shared Datalog semantics for MCP and GraphQL.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::http::StatusCode;
use dl::{Pred, Stmt, Term, Vocab};
use serde_json::{Value, json};
use tracing::Instrument;

use super::{Actor, MAX_LIMIT, Tx, db_error, schema};
use crate::telemetry;

#[derive(Debug)]
pub(super) struct Error(pub StatusCode, pub String);
type Result<T> = std::result::Result<T, Error>;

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

/// Short predicate names. The target circle's namespace wins, then an exact name. Without a target
/// the only editable namespace that has the name is used. Quoted business keys and variables are opaque.
struct Names<'a> {
    visible: &'a Vocab,
    local: HashSet<String>,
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
            scopes,
        })
    }

    fn prefix(&self, circle: &str) -> Option<&str> {
        let scope = self.scopes.iter().find(|(id, _)| id == circle)?;
        Some(&scope.1)
    }

    fn find(&self, name: &str, prefix: Option<&str>) -> Result<Option<String>> {
        let known = |n: &str| self.visible.get(n).is_some() || self.local.contains(n);
        let preferred = prefix.map(|p| format!("{p}{name}")).filter(|n| known(n));
        if preferred.is_some() || known(name) || name.starts_with("hub_") {
            return Ok(Some(preferred.unwrap_or_else(|| name.into())));
        }
        if prefix.is_some() {
            return Ok(None);
        }
        let mut found = self
            .scopes
            .iter()
            .map(|(_, p)| format!("{p}{name}"))
            .filter(|n| known(n));
        let first = found.next();
        if found.next().is_some() {
            return Err(Error::new(format!(
                "Several circles have {name}. Use its full name"
            )));
        }
        Ok(first)
    }

    /// A name the program introduces goes to the target circle's namespace.
    fn find_or_new(&self, name: &str, prefix: Option<&str>) -> Result<String> {
        let new = || match prefix {
            Some(p) if !name.starts_with(p) => format!("{p}{name}"),
            _ => name.into(),
        };
        Ok(self.find(name, prefix)?.unwrap_or_else(new))
    }

    fn qualify(&self, lits: &mut [dl::Lit], prefix: Option<&str>) -> Result<()> {
        for lit in lits {
            if !dl::is_op(lit)
                && let Some(name) = self.find(&lit.pred, prefix)?
            {
                lit.pred = name;
            }
            self.qualify(&mut lit.body, prefix)?;
        }
        Ok(())
    }
}

#[tracing::instrument(name = "datalog.ask", skip_all)]
pub(super) async fn ask(tx: &mut Tx, old: &Vocab, program: &str, limit: i64) -> Result<Value> {
    if program.len() > 32_000 || !(1..=MAX_LIMIT).contains(&limit) {
        return Err(Error::new("Invalid query length or row limit"));
    }
    let mut parsed = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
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
        .map(|(lit, _)| lit.pred.as_str())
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

    let sql = dl::sql::compile(&rules, body, &vocab, limit as usize).map_err(Error::new)?;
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
        r#"with circles as materialized (select * from datalog.my_circles())
         select p.id, p.name, p.places, p.one, p.inverse, p.managed, datalog.can_declare(p.writer_circle) as mine,
           array(select c.text from datalog.clause c where c.predicate = p.id order by position) as clauses
         from datalog.predicate p
         union all
         select -1, 'hub_policy_revision', '[{"name":"revision","type":"number"}]'::jsonb,
                false,null,false,true,array[format('hub_policy_revision(%s).',revision)]
         from graph.member_policy_revision() revision where revision is not null
         union all
         select -2, 'hub_edit_scope', '[{"name":"circle","type":"string"},{"name":"namespace","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_edit_scope(%s,%s).',s->'circle',s->'namespace')
                     from jsonb_array_elements(graph.ontology_edit_scopes()) s
                     where datalog.can_declare(s->>'circle'))
         union all
         select -3,'hub_member','[{"name":"principal","type":"string"},{"name":"circle","type":"string"}]'::jsonb,
                false,null,false,true,array(select format('hub_member(%s,%s).',
                    to_json(current_setting('hub.actor',true)),to_json(c))
                    from circles,unnest(member_of) c)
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
         order by name"#
    ).fetch_all(&mut **tx).instrument(telemetry::db_span("read Datalog catalog")).await?;
    let mut vocab = Vocab::default();
    // Stored names and built-ins have priority over ontology shorthand.
    let mut names: HashSet<_> = rows
        .iter()
        .filter(|r| r.id >= -5)
        .map(|r| r.name.replace('_', ""))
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

fn circle_policy(actor: &Actor, circle: &str, pred: &str, args: &[Value]) -> Result<(i32, Value)> {
    let invalid = || Error::new("Invalid circle policy fact");
    let revision = args
        .first()
        .and_then(Value::as_u64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(invalid)?;
    let policy = match (pred, args) {
        ("hub_circle_create", [_, Value::String(parent)]) => json!({
            "circles":[{"id":circle,"home":false}],
            "parents":[{"child":circle,"parent":parent}],
            "memberships":[{"circle":circle,"userId":crate::logins::login_user(actor).ok_or_else(invalid)?,
                "canWrite":true,"agentRead":true,"agentWrite":true,"canSchema":true,"isOwner":true}]
        }),
        ("hub_circle_member", [_, user, write, read_agent, write_agent, schema, owner]) => json!({
            "memberships":[{"circle":circle,"userId":user,"canWrite":write,"agentRead":read_agent,
                "agentWrite":write_agent,"canSchema":schema,"isOwner":owner}]
        }),
        ("hub_circle_revoke", [_, user]) => {
            json!({"revokeMemberships":[{"circle":circle,"userId":user}]})
        }
        _ => return Err(invalid()),
    };
    Ok((revision, policy))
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

async fn declare(tx: &mut Tx, circle: &str, old: &Vocab, vocab: &mut Vocab) -> Result<()> {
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
        .bind(circle)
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
    circle: &str,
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
            .bind(circle)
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
    sqlx::query(
        "delete from datalog.fact f using jsonb_to_recordset($1)
             as c(predicate bigint, args jsonb, retract boolean, one boolean)
         where f.predicate=c.predicate and not starts_with(f.source_key,'legacy:')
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

/// `in_circle(object, "circle")` picks the audience of the facts about an object,
/// `in_circle(_, "circle")` that of the whole program. It never moves an object or grants access.
#[derive(Default)]
struct Routes {
    all: Option<String>,
    objects: Vec<(Value, String)>,
}

impl Routes {
    fn take(statements: &mut Vec<Stmt>) -> Result<Self> {
        let mut routes = Self::default();
        let mut invalid = false;
        statements.retain(|s| {
            let Stmt::Clause(c) = s else { return true };
            if c.head.pred != "in_circle" {
                return true;
            }
            let object = match c.head.args.as_slice() {
                [object, Term::Val(dl::Val::Str(circle))] if c.body.is_empty() => {
                    Some((object, circle.clone()))
                }
                _ => None,
            };
            match object {
                Some((Term::Var(v), circle)) if v == "_" && routes.all.is_none() => {
                    routes.all = Some(circle);
                }
                Some((Term::Val(v), circle))
                    if !routes.objects.iter().any(|(o, _)| *o == v.to_json()) =>
                {
                    routes.objects.push((v.to_json(), circle));
                }
                _ => invalid = true,
            }
            false
        });
        if invalid {
            return Err(Error::new(
                "Name one circle per object: in_circle(object, \"circle\") or in_circle(_, \"circle\")",
            ));
        }
        Ok(routes)
    }

    fn of(&self, fact: &dl::Lit) -> Option<&str> {
        let object = match fact.args.first() {
            Some(Term::Val(v)) => Some(v.to_json()),
            _ => None,
        };
        self.objects
            .iter()
            .find(|(o, _)| Some(o) == object.as_ref())
            .map(|(_, circle)| circle)
            .or(self.all.as_ref())
            .map(String::as_str)
    }

    /// Declarations and rules have no object, so they need the program's only circle.
    fn schema(&self) -> Option<&str> {
        let mut circles = self.objects.iter().map(|(_, c)| c);
        let only = circles.next().filter(|first| circles.all(|c| c == *first));
        self.all.as_ref().or(only).map(String::as_str)
    }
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
pub(super) async fn apply_program(tx: &mut Tx, actor: &Actor, program: &str) -> Result<Value> {
    if program.len() > 256 * 1024 {
        return Err(Error::new("Invalid program size"));
    }
    let mut statements = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
    let question = statements.pop_if(|s| matches!(s, Stmt::Ask { .. }));
    if statements.iter().any(|s| matches!(s, Stmt::Ask { .. })) {
        return Err(Error::new("End a write with at most one ?- query"));
    }
    let mut routes = Routes::take(&mut statements)?;
    let creates =
        matches!(statements.as_slice(), [Stmt::Clause(c)] if c.head.pred == "hub_circle_create");
    if !creates {
        for circle in routes
            .all
            .iter_mut()
            .chain(routes.objects.iter_mut().map(|(_, c)| c))
        {
            *circle = circle_id(tx, circle).await?;
        }
    }
    if statements.is_empty() || statements.len() > 4096 {
        return Err(Error::new("Expected 1 to 4096 Datalog statements"));
    }
    let mut result = match statements.as_slice() {
        [Stmt::Clause(c)] if c.body.is_empty() && c.head.pred == "hub_handoff_step" => {
            if routes.schema().is_some() {
                return Err(Error::new("A handoff step keeps the circle of its handoff"));
            }
            handoff_step(tx, actor, &tuple(&c.head)?).await?
        }
        [Stmt::Clause(c)]
            if c.body.is_empty()
                && matches!(
                    c.head.pred.as_str(),
                    "hub_circle_create" | "hub_circle_member" | "hub_circle_revoke"
                ) =>
        {
            let circle = routes.all.as_deref().ok_or_else(|| {
                Error::new("Name the circle of a policy change with in_circle(_, \"circle\")")
            })?;
            change_policy(tx, actor, circle, &c.head).await?
        }
        _ => write_program(tx, actor, program, statements, &routes).await?,
    };
    if let Some(Stmt::Ask { mut body, pos }) = question {
        let vocab = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid catalog"))?;
        let names = Names::new(&vocab)?;
        let prefix = routes.schema().and_then(|circle| names.prefix(circle));
        names.qualify(&mut body, prefix)?;
        let ask = [Stmt::Ask { body, pos }];
        dl::check(&ask, &vocab, &vocab).map_err(|e| Error::new(e.show(program)))?;
        let [Stmt::Ask { body, .. }] = &ask else {
            unreachable!()
        };
        let limit = super::DEFAULT_LIMIT as usize;
        let sql = dl::sql::compile(&vocab.rules_map(), body, &vocab, limit).map_err(Error::new)?;
        let Value::Object(rows) = answer(tx, sql, limit).await? else {
            unreachable!()
        };
        result.as_object_mut().expect("write result").extend(rows);
    }
    Ok(result)
}

async fn handoff_step(tx: &mut Tx, actor: &Actor, args: &[Value]) -> Result<Value> {
    crate::handoffs::dispatch(tx, actor, args)
        .await
        .map_err(|e| match e {
            crate::AppError::Client(status, msg) => Error(status, msg.into()),
            _ => Error(StatusCode::INTERNAL_SERVER_ERROR, "Dispatch failed".into()),
        })?;
    Ok(json!({"statements":1}))
}

async fn change_policy(
    tx: &mut Tx,
    actor: &Actor,
    circle: &str,
    change: &dl::Lit,
) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let args = tuple(change)?;
    let (revision, policy) = circle_policy(actor, circle, &change.pred, &args)?;
    // The expected revision is part of the change, so a repeated change is a replay.
    let key = Sha256::digest(json!([circle, change.pred, args]).to_string());
    sqlx::query_scalar(
        "select graph.apply_circle_policy($1,$2,$3,$4) || jsonb_build_object('statements',1)",
    )
    .bind(revision)
    .bind(format!("program:{key:x}"))
    .bind(policy)
    .bind(circle)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)
}

async fn write_program(
    tx: &mut Tx,
    actor: &Actor,
    program: &str,
    mut statements: Vec<Stmt>,
    routes: &Routes,
) -> Result<Value> {
    let old = catalog(tx)
        .await
        .map_err(|_| Error::new("Invalid catalog"))?;
    let schema = routes.schema();
    let mut names = Names::new(&old)?;
    let target = |s: &Stmt| match s {
        Stmt::Clause(c) if c.body.is_empty() => routes.of(&c.head),
        Stmt::RetractFact(lit) => routes.of(lit),
        _ => schema,
    };
    // Private facts may use names that the rest of the program introduces, so they come last.
    for private in [false, true] {
        for s in &mut statements {
            let circle = target(s);
            if circle.is_none() != private {
                continue;
            }
            let prefix = circle.and_then(|c| names.prefix(c)).map(str::to_owned);
            let prefix = prefix.as_deref();
            match s {
                Stmt::Decl(d) => {
                    d.name = names.find_or_new(&d.name, prefix)?;
                    names.local.insert(d.name.clone());
                    for ty in d.places.iter_mut().filter_map(|p| p.ty.as_mut()) {
                        if !dl::TYPES.contains(&ty.as_str()) {
                            *ty = names.find_or_new(ty, prefix)?;
                        }
                    }
                }
                Stmt::Clause(c) => {
                    c.head.pred = names.find_or_new(&c.head.pred, prefix)?;
                    names.local.insert(c.head.pred.clone());
                }
                Stmt::RetractFact(lit) => lit.pred = names.find_or_new(&lit.pred, prefix)?,
                _ => {}
            }
        }
    }
    for s in &mut statements {
        if let Stmt::Clause(c) = s {
            names.qualify(&mut c.body, schema.and_then(|circle| names.prefix(circle)))?;
        }
    }
    let mut vocab = dl::declared(&statements, &old);
    dl::check(&statements, &old, &vocab).map_err(|e| Error::new(e.show(program)))?;
    let mut dependencies = HashSet::new();
    let mut clauses = BTreeMap::<String, Vec<String>>::new();
    let mut facts = vec![];
    for statement in &statements {
        match statement {
            Stmt::Decl(d)
                if !(d.input || d.public || d.readers.is_some() || d.writers.is_some()) =>
            {
                dependencies.extend(
                    d.places
                        .iter()
                        .filter_map(|p| p.ty.as_deref())
                        .filter(|t| !dl::TYPES.contains(t)),
                );
            }
            Stmt::Clause(c) if c.body.is_empty() => facts.push((&c.head, false)),
            Stmt::Clause(c) => {
                dependencies.extend(
                    dl::deep(&c.body)
                        .into_iter()
                        .map(|(l, _)| l)
                        .filter(|l| !dl::is_op(l))
                        .map(|l| l.pred.as_str()),
                );
                clauses
                    .entry(c.head.pred.clone())
                    .or_default()
                    .push(dl::print_clause(c));
            }
            Stmt::RetractFact(lit) => facts.push((lit, true)),
            _ => return Err(Error::new("Use declarations, rules and facts")),
        }
    }
    if let Some((object, _)) = routes.objects.iter().find(|(object, _)| {
        !facts
            .iter()
            .any(|(f, _)| matches!(f.args.first(), Some(Term::Val(v)) if v.to_json() == *object))
    }) {
        return Err(Error::new(format!(
            "in_circle picks the circle of new facts and does not move an object: no fact about {object}"
        )));
    }
    let shared: BTreeSet<&str> = facts
        .iter()
        .filter_map(|(f, _)| routes.of(f))
        .chain(schema)
        .collect();
    for circle in shared {
        lock(tx, circle).await?;
    }
    if vocab.0.len() > old.0.len() || !clauses.is_empty() {
        let circle = schema.ok_or_else(|| {
            Error::new("New predicates and rules need one circle: add in_circle(_, \"circle\")")
        })?;
        // A visible rule or type must never mention a name hidden from one of its readers.
        let dependencies: Vec<&str> = dependencies.into_iter().collect();
        let unsafe_dependency: bool = sqlx::query_scalar(
            "select exists(select from datalog.predicate where name=any($1)
             and not graph.label_covers(array[$2],circle_labels)
             union all select from graph.node_kind where account=public.instance_account() and kind=any($1)
             and not graph.label_covers(array[$2],circle_labels))",
        )
        .bind(dependencies)
        .bind(circle)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if unsafe_dependency {
            return Err(Error::new("Hidden dependency in declaration"));
        }
        declare(tx, circle, &old, &mut vocab).await?;
    }
    // A private fact is stored under the circle of its predicate, which decides who may use the name.
    let homes: HashMap<i64, String> =
        sqlx::query_as("select id,writer_circle from datalog.predicate")
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .collect();
    let mut keys = HashSet::new();
    let mut changes = BTreeMap::<(String, bool), Vec<Value>>::new();
    let mut private = 0;
    for (lit, retract) in facts {
        let pred = vocab
            .get(&lit.pred)
            .ok_or_else(|| Error::new("Unknown predicate"))?;
        if !pred.clauses.is_empty() || clauses.contains_key(&pred.name) {
            return Err(Error::new("Derived predicates cannot be asserted"));
        }
        let circle = routes.of(lit);
        let args = tuple(lit)?;
        let mut key = args.clone();
        if pred.one {
            key.pop();
        }
        if !keys.insert((pred.id, circle, key)) {
            return Err(Error::new("Only one change per fact key in a program"));
        }
        private += usize::from(circle.is_none());
        let home = circle
            .or_else(|| homes.get(&pred.id).map(String::as_str))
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
    let new_schema = vocab.0.len() > old.0.len() || !clauses.is_empty();
    if let Some(circle) = schema {
        rules(tx, &vocab, clauses, circle).await?;
    }
    for ((circle, personal), changes) in changes {
        if personal {
            lock(tx, &circle).await?;
        }
        let owner = personal.then_some(actor.id.as_str());
        write_facts(tx, changes, &circle, owner).await?;
    }
    if new_schema {
        let catalog = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid stored declarations"))?;
        schema::build(catalog).map_err(|_| Error::new("Invalid generated GraphQL schema"))?;
    }
    Ok(json!({"statements":statements.len(),"private":private}))
}

/// Checks the write grant and serializes writers of one circle.
async fn lock(tx: &mut Tx, circle: &str) -> Result<()> {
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
    sqlx::query("select pg_advisory_xact_lock(hashtext('datalog.write'),hashtext($1))")
        .bind(circle)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

// Owner-only seed. The source schema and all rules use the ordinary Datalog compiler.
#[tracing::instrument(name = "datalog.refresh_graph", skip_all)]
pub(crate) async fn refresh_graph(tx: &mut Tx) -> anyhow::Result<u64> {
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
                    !old.get(&d.name).is_some_and(|p| p.writes),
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
    declare(tx, &circle, &old, &mut vocab)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    rules(tx, &vocab, clauses, &circle)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    sqlx::query("update datalog.predicate set managed=true where name=any($1) and not managed")
        .bind(&names)
        .execute(&mut **tx)
        .await?;
    let valid: bool = sqlx::query_scalar(
        "select not exists(select from datalog.predicate where managed and writer_circle<>$1)
         and not exists(select name from datalog.graph_input except select name from datalog.predicate where managed)")
       .bind(&circle).fetch_one(&mut **tx).await?;
    anyhow::ensure!(valid, "graph catalog does not match the installation");
    schema::build(catalog(tx).await?)
        .map_err(|_| anyhow::anyhow!("invalid generated graph schema"))?;

    let changes: i64 = sqlx::query_scalar("select datalog.reconcile_graph()")
        .fetch_one(&mut **tx)
        .await?;
    Ok(changes.try_into()?)
}
