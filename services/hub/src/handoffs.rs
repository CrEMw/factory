//! Owns the graph handoff, its delivery outbox, and the transition journal.

use anyhow::Context;
use aws_lc_rs::digest::{SHA256, digest};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction, types::Json};

use crate::{
    AppError, bad,
    graph_records::NodeRecord,
    tx::{self, Actor},
};

pub(crate) const KIND: &str = "handoff";
type Tx<'a> = Transaction<'a, Postgres>;
type Properties = Map<String, Value>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    request_key: String,
    ticket_code: String,
    source_session: String,
    destination_session: String,
    message_ref: String,
    message_author: Option<String>,
    message_at: DateTime<Utc>,
    message_text: Option<String>,
    message_sha256: Option<String>,
    decision: Option<String>,
    decision_ref: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Transition {
    Claim,
    Accepted,
    Delivered,
    Acknowledged,
    AttachEvidence,
    Completed,
    Released,
    RetryProvenUnsent,
}

impl Transition {
    fn step(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Claim => ("claim", "queued", "dispatching"),
            Self::Accepted => ("accepted", "dispatching", "accepted"),
            Self::Delivered => ("delivered", "accepted", "delivered"),
            Self::Acknowledged => ("acknowledged", "delivered", "acknowledged"),
            Self::AttachEvidence => ("attach_evidence", "", ""),
            Self::Completed => ("completed", "acknowledged", "completed"),
            Self::Released => ("released", "completed", "released"),
            Self::RetryProvenUnsent => ("retry_proven_unsent", "dispatching", "queued"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    transition: Transition,
    event_key: String,
    receipt: Option<String>,
    reason: Option<String>,
    observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    source_ref: String,
    kind: String,
    revision: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Anchor {
    id: i64,
    project: String,
    circle_labels: Option<Vec<String>>,
    writer_circle: Option<String>,
}

fn bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn has_reason(actor: &Actor, reason: Option<&str>) -> bool {
    reason
        .or_else(|| actor.meta.as_ref()?.pointer("/claim/why")?.as_str())
        .is_some_and(|text| bounded(text, 1024))
}

fn conflict(message: &'static str) -> AppError {
    AppError::Client(StatusCode::CONFLICT, message)
}

fn db_error(error: sqlx::Error) -> AppError {
    match error.as_database_error().and_then(|e| e.code()).as_deref() {
        Some("42501") => AppError::Client(StatusCode::FORBIDDEN, "handoff write not authorized"),
        Some("23505") => conflict("handoff identity or receipt was already used"),
        _ => error.into(),
    }
}

async fn begin(db: &PgPool, actor: &Actor) -> Result<Tx<'static>, AppError> {
    let mut tx = tx::begin_graph(db, actor).await?;
    sqlx::query("select set_config('hub.handoff_write', 'on', true)")
        .execute(&mut *tx)
        .await
        .context("enable handoff writes in transaction")?;
    Ok(tx)
}

async fn node(
    tx: &mut Tx<'_>,
    owner: &str,
    anchor: &Anchor,
    kind: &str,
    key: &str,
    name: &str,
    properties: Value,
) -> Result<i64, AppError> {
    let inserted = sqlx::query_scalar(
        "insert into graph.node(kind,key,name,work_owner,work_ticket,properties,circle_labels,writer_circle) \
         values($1,encode(sha256(convert_to(jsonb_build_array($2::text,$3::bigint,$4::text)::text,'UTF8')),'hex'),$5,$2,$3,$6,$7,$8) \
         on conflict(account,kind,key) do nothing returning id")
        .bind(kind).bind(owner).bind(anchor.id).bind(key).bind(name).bind(Json(&properties))
        .bind(&anchor.circle_labels).bind(&anchor.writer_circle)
        .fetch_optional(&mut **tx).await.map_err(db_error)?;
    if let Some(id) = inserted {
        return Ok(id);
    }
    sqlx::query_scalar(
        "select id from graph.node where account=public.instance_account() and kind=$1 and work_owner=$2 \
         and key=encode(sha256(convert_to(jsonb_build_array($2::text,$3::bigint,$4::text)::text,'UTF8')),'hex') \
         and name=$5 and properties=$6 and retired_at is null")
        .bind(kind).bind(owner).bind(anchor.id).bind(key).bind(name).bind(Json(&properties))
        .fetch_optional(&mut **tx).await.map_err(db_error)?
        .ok_or(conflict("source reference already has different data"))
}

async fn link(tx: &mut Tx<'_>, src: i64, dst: i64, rel: &str) -> Result<(), AppError> {
    sqlx::query(
        "insert into graph.edge (src,src_kind,rel,dst,dst_kind,writer_circle) \
        select s.id,s.kind,$3,d.id,d.kind,coalesce(s.writer_circle,d.writer_circle) \
        from graph.node s join graph.node d on d.account=s.account \
        where s.account=public.instance_account() and s.id=$1 and d.id=$2 on conflict do nothing",
    )
    .bind(src)
    .bind(dst)
    .bind(rel)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

async fn read(tx: &mut Tx<'_>, id: i64) -> Result<NodeRecord, AppError> {
    sqlx::query_as("select case when graph.scoped() then scope_id::text else id::text end as id, \
        name, kind as label, graph.project_properties(kind,null,null,circle_labels,properties) as properties \
        from graph.node where id=$1")
        .bind(id).fetch_one(&mut **tx).await.map_err(db_error)
}

pub(crate) async fn queue(
    db: &PgPool,
    actor: &Actor,
    name: &str,
    properties: Properties,
) -> Result<(bool, NodeRecord), AppError> {
    let value = Value::Object(properties);
    let req: Request =
        serde_json::from_value(value.clone()).map_err(|_| bad("invalid handoff request"))?;
    let message_digest = req.message_text.as_ref().map(|message| {
        digest(&SHA256, message.as_bytes())
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });
    if !bounded(&req.request_key, 128)
        || !has_reason(actor, req.reason.as_deref())
        || !bounded(&req.ticket_code, 20)
        || !bounded(&req.source_session, 512)
        || !bounded(&req.destination_session, 512)
        || req.source_session == req.destination_session
        || !bounded(&req.message_ref, 512)
        || req
            .message_author
            .as_deref()
            .is_some_and(|author| !bounded(author, 512))
        || req
            .message_text
            .as_deref()
            .is_some_and(|text| text.trim().is_empty() || text.len() > 24_000)
        || req.message_sha256.as_deref().is_some_and(|hash| {
            hash.len() != 64
                || !hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                || message_digest
                    .as_deref()
                    .is_some_and(|computed| computed != hash)
        })
        || (req.message_text.is_none() && req.message_sha256.is_none())
        || !match (&req.decision, &req.decision_ref) {
            (None, None) => true,
            (Some(decision), Some(reference)) => bounded(decision, 512) && bounded(reference, 512),
            _ => false,
        }
    {
        return Err(bad("invalid handoff source or identity"));
    }
    let mut tx = begin(db, actor).await?;
    let anchor: Anchor = sqlx::query_as(
        "select n.id,t.project,n.circle_labels,n.writer_circle from public.tickets t \
         join graph.ticket g on g.ticket_seq=t.seq join graph.node n on (n.account,n.id)=(g.account,g.node_id) \
         where n.account=public.instance_account() and t.code=$1 and n.retired_at is null \
           and graph.writable(n.circle_labels,n.writer_circle)")
        .bind(&req.ticket_code).fetch_optional(&mut *tx).await.map_err(db_error)?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "writable ticket not found"))?;
    // Serialize by the caller's retry key. Row/edge uniqueness remains a database constraint.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text,1022))")
        .bind(&actor.id).bind(&req.request_key).execute(&mut *tx).await.map_err(db_error)?;
    let prior: Option<(i64, Value)> = sqlx::query_as(
        "select n.id,e.input from graph.node n join graph.handoff_event e on e.node_id=n.id \
        where n.account=public.instance_account() and n.kind='handoff' and n.work_owner=$1 \
          and n.properties->>'request_key'=$2 and e.kind='queued'",
    )
    .bind(&actor.id)
    .bind(&req.request_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?;
    if let Some((id, old)) = prior {
        if old != json!({"name":name, "request":value}) {
            return Err(conflict("handoff request key was already used"));
        }
        let record = read(&mut tx, id).await?;
        tx.commit().await.map_err(db_error)?;
        return Ok((false, record));
    }
    let h = node(&mut tx, &actor.id, &anchor, KIND, &req.request_key, name, json!({
        "request_key": req.request_key, "ticket_code": req.ticket_code, "delivery_state":"queued"
    })).await?;
    let src = node(
        &mut tx,
        &actor.id,
        &anchor,
        "work_session",
        &req.source_session,
        "Source session",
        json!({"source_ref": req.source_session}),
    )
    .await?;
    let dst = node(
        &mut tx,
        &actor.id,
        &anchor,
        "work_session",
        &req.destination_session,
        "Source session",
        json!({"source_ref": req.destination_session}),
    )
    .await?;
    let msg = node(
        &mut tx,
        &actor.id,
        &anchor,
        "work_message",
        &req.message_ref,
        "Requesting message",
        json!({"source_ref":req.message_ref, "message_text":req.message_text,
            "message_sha256":message_digest.or(req.message_sha256), "message_at":req.message_at,
            "source_author":req.message_author, "submitted_by":actor.id}),
    )
    .await?;
    for (from, to, rel) in [
        (h, anchor.id, "handoff_ticket"),
        (h, msg, "handoff_request"),
        (h, src, "handoff_source"),
        (h, dst, "handoff_destination"),
        (msg, src, "work_message_session"),
    ] {
        link(&mut tx, from, to, rel).await?;
    }
    if let (Some(decision), Some(reference)) = (req.decision, req.decision_ref) {
        let d = node(
            &mut tx,
            &actor.id,
            &anchor,
            "work_decision",
            &reference,
            &decision,
            json!({"source_ref":reference}),
        )
        .await?;
        let project: i64 = sqlx::query_scalar("select id from graph.node where account=public.instance_account() and kind='project' and key=$1")
            .bind(&anchor.project).fetch_one(&mut *tx).await.map_err(db_error)?;
        for (from, to, rel) in [
            (h, d, "handoff_decision"),
            (d, msg, "work_decision_source"),
            (d, project, "work_decision_project"),
            (anchor.id, d, "ticket_implements"),
        ] {
            link(&mut tx, from, to, rel).await?;
        }
    }
    sqlx::query("insert into graph.handoff_outbox(node_id) values($1)")
        .bind(h)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query("insert into graph.handoff_event(node_id,event_key,kind,input) values($1,'queued','queued',$2)")
        .bind(h).bind(Json(json!({"name":name,"request":value}))).execute(&mut *tx).await.map_err(db_error)?;
    let record = read(&mut tx, h).await?;
    tx.commit().await.map_err(db_error)?;
    Ok((true, record))
}

pub(crate) async fn advance(
    db: &PgPool,
    actor: &Actor,
    id: &str,
    properties: Properties,
) -> Result<NodeRecord, AppError> {
    let mut tx = begin(db, actor).await?;
    let result = advance_in(&mut tx, actor, id, Value::Object(properties), None).await?;
    tx.commit().await.map_err(db_error)?;
    Ok(result)
}

#[tracing::instrument(name = "handoff.dispatch", skip_all)]
pub(crate) async fn dispatch(
    tx: &mut Tx<'_>,
    actor: &Actor,
    args: &[Value],
) -> Result<(), AppError> {
    let [
        Value::String(id),
        Value::String(destination),
        Value::String(action),
        Value::String(detail),
    ] = args
    else {
        return Err(bad("expected handoff, destination, transition and proof"));
    };
    // Every claim is a new attempt, also after a proven unsent retry. The other steps replay by content.
    let key: String = if action == "claim" {
        sqlx::query_scalar("select 'claim:'||gen_random_uuid()")
            .fetch_one(&mut **tx)
            .await?
    } else {
        use sha2::Digest;
        format!("{action}:{:x}", sha2::Sha256::digest(detail))
    };
    let mut input = json!({"transition":action,"event_key":key});
    match action.as_str() {
        "claim" if detail.is_empty() => (),
        "accepted" => input["receipt"] = json!(detail),
        "delivered" | "acknowledged" => {
            input["evidence"] = json!([{"kind":if action=="delivered" {"delivery"}else{"acknowledgement"},"source_ref":detail}])
        }
        _ => return Err(bad("invalid dispatch step")),
    }
    sqlx::query("select set_config('hub.handoff_write','on',true)")
        .execute(&mut **tx)
        .await?;
    let found: Vec<(String, String)> = sqlx::query_as(
        "select n.scope_id::text, r.writer_circle from datalog.dispatch_rows r join graph.node n
         on r.source_key='legacy:graph:dispatch:'||n.scope_id
         where r.args->>0=$1 and r.private_owner=$2
           and r.args->>2=$3 and graph.writable(n.circle_labels,n.writer_circle)
           and graph.fact_visible(r.circle_labels)
           and (select count(*) from datalog.dispatch_rows x where x.source_key=r.source_key)=1",
    )
    .bind(id)
    .bind(&actor.id)
    .bind(destination)
    .fetch_all(&mut **tx)
    .await?;
    let [(uuid, circle)] = found.as_slice() else {
        return Err(conflict("handoff destination unavailable"));
    };
    sqlx::query("select pg_advisory_xact_lock(hashtext('datalog.write'),hashtext($1))")
        .bind(circle)
        .execute(&mut **tx)
        .await?;
    let native:bool=sqlx::query_scalar("select to_regprocedure('datalog.advance_dispatch(bigint,text,text,text,jsonb)') is not null").fetch_one(&mut **tx).await?;
    advance_in(
        tx,
        actor,
        uuid,
        input,
        native.then_some((destination, circle)),
    )
    .await?;
    Ok(())
}

async fn advance_in(
    tx: &mut Tx<'_>,
    actor: &Actor,
    id: &str,
    value: Value,
    native: Option<(&str, &str)>,
) -> Result<NodeRecord, AppError> {
    let change: Change =
        serde_json::from_value(value.clone()).map_err(|_| bad("invalid handoff transition"))?;

    if !bounded(&change.event_key, 128)
        || !has_reason(actor, change.reason.as_deref())
        || change.event_key == "queued"
        || change.evidence.len() > 12
        || change
            .receipt
            .as_deref()
            .is_some_and(|receipt| !bounded(receipt, 512))
        || (change.transition == Transition::Accepted) != change.receipt.is_some()
        || change.evidence.iter().any(|e| {
            !bounded(&e.source_ref, 1024)
                || !matches!(
                    e.kind.as_str(),
                    "pull_request"
                        | "verification"
                        | "deployment"
                        | "result"
                        | "delivery"
                        | "acknowledgement"
                )
                || e.revision.as_deref().is_some_and(|r| !bounded(r, 128))
                || (matches!(e.kind.as_str(), "verification" | "deployment")
                    && e.revision.is_none())
        })
        || (matches!(
            change.transition,
            Transition::AttachEvidence | Transition::Completed | Transition::Released
        ) && change.evidence.is_empty())
        || (matches!(
            change.transition,
            Transition::Delivered | Transition::RetryProvenUnsent
        ) && !change.evidence.iter().any(|e| e.kind == "delivery"))
        || (change.transition == Transition::Acknowledged
            && !change.evidence.iter().any(|e| e.kind == "acknowledgement"))
        || (change.transition == Transition::Released
            && !change.evidence.iter().any(|e| e.kind == "deployment"))
        || (change.transition == Transition::RetryProvenUnsent && !actor.is_human())
    {
        return Err(bad("invalid or unauthorized transition evidence"));
    }
    let (kind, from, to) = change.transition.step();
    let (h, work_ticket, labels, writer, current): (i64,i64,Option<Vec<String>>,Option<String>,String) = sqlx::query_as(&format!(
        "select n.id,n.work_ticket,n.circle_labels,n.writer_circle,o.state from graph.node n join graph.handoff_outbox o on o.node_id=n.id \
         where n.account=public.instance_account() and n.work_owner=$1 and n.retired_at is null \
           and (case when graph.scoped() then n.scope_id::text else n.id::text end)=$2 \
           and graph.writable(n.circle_labels,n.writer_circle) {}",if native.is_none() {"for update of o"} else {""}))
        .bind(&actor.id).bind(id).fetch_optional(&mut **tx).await.map_err(db_error)?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "writable handoff not found"))?;
    let prior: Option<Value> = sqlx::query_scalar(
        "select input from graph.handoff_event where node_id=$1 and event_key=$2",
    )
    .bind(h)
    .bind(&change.event_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    if let Some(prior) = prior {
        if prior != value || change.transition == Transition::Claim {
            return Err(conflict("handoff event was already recorded"));
        }
        return read(tx, h).await;
    }
    let to = if change.transition == Transition::AttachEvidence {
        current.as_str()
    } else if current == from
        || (change.transition == Transition::Delivered && current == "dispatching")
    {
        to
    } else {
        return Err(conflict("handoff is not in the required delivery state"));
    };
    if let Some((destination, circle)) = native {
        sqlx::query("select datalog.advance_dispatch($1,$2,$3,$4,$5)")
            .bind(h)
            .bind(destination)
            .bind(circle)
            .bind(kind)
            .bind(Json(value))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        return read(tx, h).await;
    }
    let anchor = Anchor {
        id: work_ticket,
        project: String::new(),
        circle_labels: labels,
        writer_circle: writer,
    };
    for evidence in change.evidence {
        let key = json!([
            evidence.kind,
            evidence.source_ref,
            evidence.revision,
            change.observed_at
        ])
        .to_string();
        let item = node(tx,&actor.id,&anchor,"work_evidence",&key,&evidence.kind,json!({
                "source_ref":evidence.source_ref,"evidence_kind":evidence.kind,"revision":evidence.revision,
                "observed_at":change.observed_at
        })).await?;
        link(tx, h, item, "handoff_evidence").await?;
    }
    sqlx::query(
        "update graph.handoff_outbox set state=$2, receipt=coalesce($3,receipt) where node_id=$1",
    )
    .bind(h)
    .bind(to)
    .bind(&change.receipt)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "insert into graph.handoff_event(node_id,event_key,kind,input) values($1,$2,$3,$4)",
    )
    .bind(h)
    .bind(&change.event_key)
    .bind(kind)
    .bind(Json(value))
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query("update graph.node set properties=properties || jsonb_build_object('delivery_state',$2::text) \
        || case when $3::text is null then '{}'::jsonb else jsonb_build_object('receipt',$3::text) end where id=$1")
        .bind(h).bind(to).bind(&change.receipt).execute(&mut **tx).await.map_err(db_error)?;
    read(tx, h).await
}
