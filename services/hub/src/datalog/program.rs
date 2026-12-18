//! Shared Datalog semantics for MCP and GraphQL.
use std::collections::{BTreeMap, HashSet};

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

// Qualify parsed predicates only. Quoted business keys and variables are opaque.
fn qualify(lits: &mut [dl::Lit], prefix: &str, visible: &Vocab, writing: bool) {
    for lit in lits {
        if !dl::is_op(lit) && !lit.pred.starts_with("hub_") && !lit.pred.starts_with(prefix) {
            let name = format!("{prefix}{}", lit.pred);
            let local = if writing {
                !visible.get(&lit.pred).is_some_and(|p| p.input)
            } else {
                visible.get(&lit.pred).is_none() && visible.get(&name).is_some()
            };
            if local {
                lit.pred = name;
            }
        }
        qualify(&mut lit.body, prefix, visible, writing);
    }
}

// Short names resolve in the caller's only editable namespace.
fn sole_prefix(visible: &Vocab) -> Result<Option<String>> {
    let Some(scopes) = visible.get("hub_edit_scope") else {
        return Ok(None);
    };
    let [scope] = scopes.clauses.as_slice() else {
        return Ok(None);
    };
    Ok(tuple(&scope.head)?[1].as_str().map(|ns| format!("{ns}_")))
}

#[tracing::instrument(name = "datalog.ask", skip_all)]
pub(super) async fn ask(tx: &mut Tx, old: &Vocab, program: &str, limit: i64) -> Result<Value> {
    if program.len() > 32_000 || !(1..=MAX_LIMIT).contains(&limit) {
        return Err(Error::new("Invalid query length or row limit"));
    }
    let mut parsed = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
    if let [Stmt::Ask { body, .. }] = parsed.as_mut_slice()
        && let Some(prefix) = sole_prefix(old)?
    {
        qualify(body, &prefix, old, false);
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

fn tuple(lit: &dl::Lit) -> Result<Value> {
    lit.args
        .iter()
        .map(|term| match term {
            Term::Val(value) => Ok(value.to_json()),
            _ => Err(Error::new("A stored fact requires literal values")),
        })
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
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

async fn write_facts(
    tx: &mut Tx,
    changes: Vec<Value>,
    circle: &str,
    owner: Option<&str>,
    source: &str,
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    // A retraction or functional replacement never touches another owner, source or audience.
    let input = Value::Array(changes);
    sqlx::query(
        "delete from datalog.fact f using jsonb_to_recordset($1)
             as c(predicate bigint, args jsonb, retract boolean, one boolean)
         where f.predicate=c.predicate and f.circle_labels=array[$2]
           and f.private_owner is not distinct from $3 and f.source_key=$4
           and case when c.retract then f.args=c.args
                    else c.one and f.args - -1 = c.args - -1 and f.args <> c.args end",
    )
    .bind(&input)
    .bind(circle)
    .bind(owner)
    .bind(source)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "insert into datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
         select predicate,args,array[$2],$2,$3,$4 from jsonb_to_recordset($1)
             as c(predicate bigint, args jsonb, retract boolean) where not retract
         on conflict (predicate,circle_labels,private_owner,source_key,fact_key) do nothing")
        .bind(&input).bind(circle).bind(owner).bind(source)
        .execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

#[tracing::instrument(name = "datalog.apply", skip_all)]
pub(super) async fn apply_program(
    tx: &mut Tx,
    actor: &Actor,
    program: &str,
    circle: Option<&str>,
    private: bool,
    source_key: Option<&str>,
) -> Result<Value> {
    if program.len() > 256 * 1024 {
        return Err(Error::new("Invalid program size"));
    }
    let mut statements = dl::parse(program).map_err(|e| Error::new(e.show(program)))?;
    let question = statements.pop_if(|s| matches!(s, Stmt::Ask { .. }));
    if statements.iter().any(|s| matches!(s, Stmt::Ask { .. })) {
        return Err(Error::new("End a write with at most one ?- query"));
    }
    // The generated source key covers the write alone, so adding a query replays the same facts.
    let source = question
        .as_ref()
        .map_or(program, |q| before(program, q.pos()))
        .trim_end();
    let mut prefix = None;
    let mut result = write_program(
        tx,
        actor,
        source,
        statements,
        circle,
        private,
        source_key,
        &mut prefix,
    )
    .await?;
    if let Some(Stmt::Ask { mut body, pos }) = question {
        let vocab = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid catalog"))?;
        if let Some(prefix) = prefix.map_or_else(|| sole_prefix(&vocab), |p| Ok(Some(p)))? {
            qualify(&mut body, &prefix, &vocab, false);
        }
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

fn before(program: &str, pos: dl::Pos) -> &str {
    let start: usize = program
        .split_inclusive('\n')
        .take(pos.line - 1)
        .map(str::len)
        .sum();
    let end = program[start..]
        .char_indices()
        .nth(pos.col - 1)
        .map_or(program.len(), |(i, _)| start + i);
    &program[..end]
}

#[allow(clippy::too_many_arguments)]
async fn write_program(
    tx: &mut Tx,
    actor: &Actor,
    program: &str,
    mut statements: Vec<Stmt>,
    circle: Option<&str>,
    private: bool,
    source_key: Option<&str>,
    local_prefix: &mut Option<String>,
) -> Result<Value> {
    if statements.is_empty() || statements.len() > 4096 {
        return Err(Error::new("Expected 1 to 4096 Datalog statements"));
    }
    let scopes;
    let generated;
    let (circle, source_key) = if let Some(key) = source_key {
        if key.trim().is_empty() || key.starts_with("legacy:") || key.len() > 512 {
            return Err(Error::new("Invalid source key"));
        }
        (
            circle.ok_or_else(|| Error::new("Specify circle with sourceKey"))?,
            key,
        )
    } else {
        use sha2::{Digest, Sha256};
        if private {
            return Err(Error::new("Private writes require circle and sourceKey"));
        }
        scopes = sqlx::query_as::<_,(String,String)>(
            "select s->>'circle',s->>'namespace' from jsonb_array_elements(graph.ontology_edit_scopes()) s
             where ($1::text is null or s->>'circle'=$1) and datalog.can_declare(s->>'circle')"
        ).bind(circle).fetch_all(&mut **tx).await.map_err(db_error)?;
        let [(target, ns)] = scopes.as_slice() else {
            return Err(Error::new(
                "Specify one authorized circle with schema access",
            ));
        };
        *local_prefix = Some(format!("{ns}_"));
        for stmt in &mut statements {
            let Stmt::Clause(c) = stmt else {
                return Err(Error::new("Short form accepts facts and rules only"));
            };
            if c.head.pred.starts_with("hub_") {
                return Err(Error::new("Reserved Hub predicate"));
            }
        }
        generated = format!("program:{:x}", Sha256::digest(program.as_bytes()));
        (target.as_str(), generated.as_str())
    };
    if let [Stmt::Clause(c)] = statements.as_slice()
        && c.body.is_empty()
        && matches!(
            c.head.pred.as_str(),
            "hub_circle_create" | "hub_circle_member" | "hub_circle_revoke"
        )
    {
        if private {
            return Err(Error::new("Circle policy cannot be private"));
        }
        let Value::Array(args) = tuple(&c.head)? else {
            return Err(Error::new("Invalid circle policy tuple"));
        };
        let (revision, policy) = circle_policy(actor, circle, &c.head.pred, &args)?;
        return sqlx::query_scalar(
            "select graph.apply_circle_policy($1,$2,$3,$4) ||
            jsonb_build_object('sourceKey',$2::text,'statements',1)",
        )
        .bind(revision)
        .bind(source_key)
        .bind(policy)
        .bind(circle)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error);
    }
    let owner = private.then_some(actor.id.as_str());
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
    if let [Stmt::Clause(c)] = statements.as_slice()
        && c.body.is_empty()
        && c.head.pred == "hub_handoff_step"
    {
        if !private {
            return Err(Error::new("Dispatch requires a private assertion"));
        }
        let args = tuple(&c.head)?;
        crate::handoffs::dispatch(tx, actor, circle, source_key, args.as_array().unwrap())
            .await
            .map_err(|e| match e {
                crate::AppError::Client(status, msg) => Error(status, msg.into()),
                _ => Error(StatusCode::INTERNAL_SERVER_ERROR, "Dispatch failed".into()),
            })?;
        return Ok(json!({"sourceKey":source_key,"statements":1}));
    }
    let old = catalog(tx)
        .await
        .map_err(|_| Error::new("Invalid catalog"))?;

    if let Some(prefix) = local_prefix {
        for stmt in &mut statements {
            if let Stmt::Clause(c) = stmt {
                qualify(std::slice::from_mut(&mut c.head), prefix, &old, true);
                qualify(&mut c.body, prefix, &old, true);
            }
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
                if !(private
                    || d.input
                    || d.public
                    || d.readers.is_some()
                    || d.writers.is_some()) =>
            {
                dependencies.extend(
                    d.places
                        .iter()
                        .filter_map(|p| p.ty.as_deref())
                        .filter(|t| !dl::TYPES.contains(t)),
                );
            }
            Stmt::Clause(c) if c.body.is_empty() => facts.push((&c.head, false)),
            Stmt::Clause(c) if !private => {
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
            _ => {
                return Err(Error::new(
                    "Use scoped declarations, rules and facts. Private programs only accept facts.",
                ));
            }
        }
    }
    let new_schema = vocab.0.len() > old.0.len() || !clauses.is_empty();
    if private && new_schema {
        return Err(Error::new("Declare predicates before adding private facts"));
    }
    if new_schema {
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
    }
    declare(tx, circle, &old, &mut vocab).await?;
    let mut keys = HashSet::new();
    let mut changes = vec![];
    for (lit, retract) in facts {
        let pred = vocab
            .get(&lit.pred)
            .ok_or_else(|| Error::new("Unknown predicate"))?;
        if !pred.clauses.is_empty() || clauses.contains_key(&pred.name) {
            return Err(Error::new("Derived predicates cannot be asserted"));
        }
        let args = tuple(lit)?;
        let mut key = args.clone();
        if pred.one {
            key.as_array_mut().expect("tuple").pop();
        }
        if !keys.insert((pred.id, key)) {
            return Err(Error::new("Only one change per fact key in a program"));
        }
        changes.push(json!({"predicate":pred.id,"args":args,"one":pred.one,"retract":retract}));
    }
    if clauses
        .keys()
        .any(|name| old.get(name).is_some_and(|p| p.clauses.is_empty()))
    {
        return Err(Error::new(
            "An existing base predicate cannot become a rule",
        ));
    }
    rules(tx, &vocab, clauses, circle).await?;
    write_facts(tx, changes, circle, owner, source_key).await?;
    if new_schema {
        let catalog = catalog(tx)
            .await
            .map_err(|_| Error::new("Invalid stored declarations"))?;
        schema::build(catalog).map_err(|_| Error::new("Invalid generated GraphQL schema"))?;
    }
    Ok(json!({"sourceKey":source_key,"statements":statements.len()}))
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_final_query_is_cut_at_its_position() {
        for (write, ask) in [
            ("a(1).", " ?- a(X)."),
            ("a(\"é\").\n  b(2).", "\n  ?- b(X)."),
        ] {
            let program = format!("{write}{ask}");
            let pos = dl::parse(&program).unwrap().last().unwrap().pos();
            assert_eq!(super::before(&program, pos).trim_end(), write);
        }
    }
}
