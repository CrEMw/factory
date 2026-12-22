//! Compact ticket operations over the same classified objects as Datalog.
use super::*;
use dl::quote_string;
use std::collections::HashMap;

// A positive project constraint can restrict all the fields of the same ticket.
// Mixed variables, rules, aggregates and other predicates keep the general path.
pub(super) fn project_filter<'a>(body: &'a [Lit], vocab: &Vocab) -> Option<&'a str> {
    let filter = body
        .iter()
        .find(|l| l.pred == "hub_project" && !l.negated)?;
    let [key @ Term::Var(_), Term::Val(Val::Str(project))] = &filter.args[..] else {
        return None;
    };
    body.iter()
        .all(|l| {
            l.args.first() == Some(key)
                && l.body.is_empty()
                && matches!(
                    l.pred.as_str(),
                    "hub_project" | "hub_title" | "hub_status" | "hub_priority" | "hub_body"
                )
                && vocab.get(&l.pred).is_some_and(|p| p.view)
        })
        .then_some(project)
}

pub(super) fn compile_project(
    rules: &HashMap<String, Vec<dl::Clause>>,
    body: &[Lit],
    vocab: &Vocab,
    limit: usize,
    project: &str,
) -> Result<dl::Sql, String> {
    let mut sql = dl::sql::compile_with_views(rules, body, vocab, limit, &|name, _| {
        let (field, condition) = match name {
            "hub_project" => ("project", ""),
            "hub_title" => ("summary", ""),
            "hub_status" => ("status", ""),
            "hub_priority" => ("priority", " where priority is not null"),
            "hub_body" => ("body", " where body <> ''"),
            _ => return None,
        };
        Some(format!(
            "select c0,to_jsonb({field}) c1,writer_circle,private_owner from scoped_tickets{condition}"
        ))
    })?;
    sql.binds.push(json!(project));
    let fields = if body.iter().any(|l| l.pred == "hub_body") {
        ",body"
    } else {
        ""
    };
    sql.text = format!(
        "with scoped_tickets as materialized (
        select c0,project,summary,status,priority,writer_circle,private_owner{fields}
        from datalog.ticket_object where project=(${}::jsonb #>> '{{}}'))
        select * from ({}) answers",
        sql.binds.len(),
        sql.text
    );
    Ok(sql)
}

// Same visibility checks as datalog.hub_edge, seeking only incident endpoints.
pub(super) fn edges(condition: &str) -> String {
    format!(
        "select a.ref c0,to_jsonb(e.rel) c1,b.ref c2,e.writer_circle,
        coalesce(a.private_owner,b.private_owner) private_owner
        from graph.edge e
        cross join lateral (select ref,private_owner from datalog.object where id=e.src offset 0) a
        cross join lateral (select ref,private_owner from datalog.object where id=e.dst offset 0) b
        where ({condition}) and e.account=public.instance_account() and e.state='confirmed'
        and e.valid_to is null and cardinality(e.circle_labels)>0 and e.writer_circle is not null
        and (a.private_owner is null or b.private_owner is null or a.private_owner=b.private_owner)
        and datalog.visible(e.circle_labels || e.writer_circle,null)"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Search {
    project: String,
    title: Option<String>,
    status: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
}

async fn require_views(tx: &mut Tx, names: &[&str]) -> Result<(), AppError> {
    let vocab = program::catalog(tx).await?;
    if !names
        .iter()
        .all(|name| vocab.get(name).is_some_and(|p| p.view))
    {
        return Err(Error::new("Ticket predicates unavailable").into());
    }
    Ok(())
}

#[tracing::instrument(name = "ticket.search", skip_all)]
pub(crate) async fn search_tickets(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<Search>,
) -> Result<Json<Value>, AppError> {
    let limit = input.limit.unwrap_or(20);
    if !(1..=100).contains(&limit)
        || !crate::valid_project(&input.project)
        || input
            .status
            .as_deref()
            .is_some_and(|s| !crate::valid_status(s))
        || input
            .title
            .as_ref()
            .is_some_and(|s| s.len() > 512 || s.trim().is_empty())
    {
        return Err(Error::new("Invalid ticket filter").into());
    }
    let after = input
        .after
        .as_deref()
        .map(|s| objects::object(s).ok_or_else(|| Error::new("Invalid cursor")))
        .transpose()?;
    let mut tx = begin(&db, &caller, &actor, false).await?;
    require_views(&mut tx, &["hub_title", "hub_project", "hub_status"]).await?;
    let mut rows:Vec<Value>=sqlx::query_scalar(
        "select jsonb_build_object('ticket',o.ref,'title',t.summary,'status',t.status)
        from public.tickets t join graph.ticket g on g.ticket_seq=t.seq
        cross join lateral (select ref from datalog.object where id=g.node_id and kind='ticket' offset 0) o
        where t.project=$1 and ($2::text is null or strpos(lower(t.summary),lower($2))>0)
        and ($3::text is null or t.status=$3) and ($4::bigint is null or g.node_id<$4)
        order by g.node_id desc limit $5")
        .bind(input.project).bind(input.title).bind(input.status).bind(after).bind(limit+1)
        .fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let mut result = json!({});
    if rows.len() > limit as usize {
        rows.pop();
        result["next"] = rows[limit as usize - 1]["ticket"].clone();
    }
    result["items"] = Value::Array(rows);
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Get {
    ticket: String,
    #[serde(default)]
    include_body: bool,
}

async fn card(tx: &mut Tx, ticket: &str, body: bool) -> Result<Value, AppError> {
    let id = objects::object(ticket).ok_or_else(|| Error::new("Invalid ticket ID"))?;
    require_views(
        tx,
        &[
            "hub_title",
            "hub_project",
            "hub_status",
            "hub_priority",
            "hub_body",
            "hub_effort",
            "hub_delay",
            "hub_edge",
        ],
    )
    .await?;
    let mut result:Value=sqlx::query_scalar(
        "select jsonb_strip_nulls(jsonb_build_object('ticket',o.ref,'circle',o.writer_circle,
        'title',t.summary,'project',t.project,'status',t.status,'priority',t.priority,
        'body',case when $2 then t.body end,'effort',p.effort_sp,
        'business',w.business_value,'criticality',w.time_criticality,'opportunity',w.risk_opportunity,
        'wsjf',((w.business_value+w.time_criticality+w.risk_opportunity)*100/nullif(p.effort_sp,0))::int))
        from datalog.object o join graph.ticket g on g.node_id=o.id
        join public.tickets t on t.seq=g.ticket_seq
        left join plan.ticket_estimate p on (p.account,p.ticket_seq)=(g.account,g.ticket_seq) and p.valid_to is null
        left join plan.ticket_wsjf w on (w.account,w.ticket_seq)=(g.account,g.ticket_seq) and w.valid_to is null
        where o.id=$1 and o.kind='ticket'")
        .bind(id).bind(body).fetch_optional(&mut **tx).await?
        .ok_or_else(||Error(StatusCode::NOT_FOUND,"Ticket not found".into()))?;
    let links = edges("e.src=$1 or e.dst=$1");
    let mut rows: Vec<Value> = sqlx::query_scalar(&format!(
        "select distinct jsonb_build_array(c0,c1,c2) from ({links}) links order by 1 limit 101"
    ))
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    if rows.len() > 100 {
        rows.pop();
        result["links_truncated"] = json!(true);
    }
    result["links"] = Value::Array(rows);
    Ok(result)
}

#[tracing::instrument(name = "ticket.get", skip_all)]
pub(crate) async fn get_ticket(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<Get>,
) -> Result<Json<Value>, AppError> {
    let mut tx = begin(&db, &caller, &actor, false).await?;
    let result = card(&mut tx, &input.ticket, input.include_body).await?;
    tx.commit().await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Create {
    circle: String,
    project: String,
    title: String,
    priority: String,
    body: String,
    effort: u8,
    business: u8,
    criticality: u8,
    opportunity: u8,
}

#[tracing::instrument(name = "ticket.create", skip_all)]
pub(crate) async fn create_ticket(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<Create>,
) -> Result<Json<Value>, AppError> {
    let Create {
        circle,
        project,
        title,
        priority,
        body,
        effort,
        business,
        criticality,
        opportunity,
    } = input;
    if circle.len() > 256
        || title.len() > 512
        || body.len() > 32000
        || [&circle, &project, &title, &priority, &body]
            .iter()
            .any(|s| s.trim().is_empty() || s.contains('\0'))
    {
        return Err(Error::new("Invalid ticket fields").into());
    }
    let program = format!(
        "ticket(T)@{}. hub_title(T,{}). hub_project(T,{}). hub_priority(T,{}). hub_body(T,{}).
        hub_effort(T,{effort}). hub_delay(T,{business},{criticality},{opportunity}).",
        quote_string(&circle),
        quote_string(&title),
        quote_string(&project),
        quote_string(&priority),
        quote_string(&body)
    );
    let mut tx = begin(&db, &caller, &actor, true).await?;
    let (_, new) = program::apply_program(&mut tx, &actor, &program).await?;
    let ticket = new
        .get("T")
        .ok_or_else(|| Error::new("Missing ticket ID"))?;
    let result = card(&mut tx, ticket, false).await?;
    if result["circle"] != circle || !result["wsjf"].is_number() {
        return Err(Error::new("Expected the exact circle ID and a scored ticket").into());
    }
    tx.commit().await?;
    Ok(Json(result))
}
