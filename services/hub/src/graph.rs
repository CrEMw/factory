//! Graph edges (the edge layer under the "Graph" view of graph_view.rs; spec "Nodes and edges", "API and MCP").
//!
//! POST /api/edges                 `{src:{kind,key}, rel, dst:{kind,key}, state?, evidence?}` -> 201 edge
//! POST /api/edges/{id}/confirm    proposed -> confirmed, humans only (the database checks the actor kind)
//! POST /api/edges/{id}/close      `{reason: removed|rejected}`; an edge confirmed by a human is closed only by a human
//! GET  /api/tickets/{code}/links  live edges of a ticket with the nodes at their ends, the number of open blockers and the documents
//!                                 that describe or close the ticket (ticket_documents)
//!
//! Ticket node key in the API: the ticket code (in the database a ticket node holds the seq). Other kinds: the node key as is
//! (project: slug, document: `repo:path`). The database holds the invariants (0010_graph.sql); here its
//! errors are only translated into responses: 409 `{"error":"cycle","path":[codes]}`, 409 `single_violation` and `exists`, 422
//! `unknown_shape`, `self_link`, `bad_evidence`, 403 `confirm_requires_human` and `close_requires_human`,
//! 404 `unknown_node`.

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgDatabaseError};
use tracing::Instrument;

use crate::{
    AppError, bad,
    callers::Caller,
    graph_records, meeting_knowledge, migrations, property_graph, telemetry,
    tx::{self, Actor},
};

#[derive(Deserialize, Debug)]
pub struct NodeRef {
    pub kind: String,
    pub key: String,
}

#[derive(Deserialize, Debug)]
pub struct NewEdge {
    pub src: NodeRef,
    pub rel: String,
    pub dst: NodeRef,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub evidence: Option<Value>,
    pub name: Option<String>,
    pub properties: Option<Value>,
}

pub(crate) const EDGE_BY_ID_PATH: &str = "/api/property-graph/edges";

// A declared stored state owns the key even when the record omits it.
pub(crate) const EDGE_PROPERTIES: &str = "
    graph.project_properties(e.rel, e.src_kind, e.dst_kind, e.circle_labels,
        case when exists (
            select from graph.property_definition d
            where (d.account,d.rel,d.src_kind,d.dst_kind) = (e.account,e.rel,e.src_kind,e.dst_kind)
              and d.key = 'state' and d.descriptor->>'storage' is distinct from 'native'
              and (not graph.scoped() or graph.property_applies(d, e.circle_labels))
        ) then e.properties else e.properties || jsonb_build_object('state', e.state) end)";

// Shape support only. Actual endpoints, membership and row policies are checked at write time.
pub(crate) const GENERIC_EDGE_LINKABLE: &str = "
    r.src_kind not in ('meeting_series', 'transcript', 'handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')
    and r.dst_kind not in ('meeting_series', 'transcript', 'handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')
    and (r.src_kind, r.rel, r.dst_kind) not in (
        ('repository', 'in_project', 'project'),
        ('pull_request', 'in_repository', 'repository'),
        ('pull_request', 'tracks', 'jira_issue'),
        ('pull_request', 'from_replit_task', 'replit_task'),
        ('jira_sprint', 'visible_on_board', 'jira_board'),
        ('ticket', 'in_sprint', 'jira_sprint'),
        ('project', 'participates_in_sprint', 'jira_sprint'),
        ('meeting', 'plans_sprint', 'jira_sprint'),
        ('meeting', 'reviews_sprint', 'jira_sprint')
    )
    and (not graph.scoped() or not (r.single or r.acyclic
        or r.rel in ('assigned_to', 'part_of', 'duplicates', 'component_of')))
    and not exists (
        select from graph.property_definition d
        where (d.account,d.rel,d.src_kind,d.dst_kind) = (r.account,r.rel,r.src_kind,r.dst_kind)
          and d.key <> 'state' and d.descriptor->>'storage' = 'native'
          and d.descriptor->'required' = 'true'::jsonb
    )";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewEdgeById {
    from: String,
    to: String,
    label: String,
    expected_from_label: Option<String>,
    expected_to_label: Option<String>,
    state: Option<String>,
    name: Option<String>,
    properties: Option<Value>,
}

#[derive(sqlx::FromRow)]
struct LinkEndpoint {
    public_id: String,
    id: i64,
    kind: String,
    key: String,
    meeting_parent: Option<i64>,
}

impl LinkEndpoint {
    fn reference(&self) -> NodeRef {
        NodeRef {
            kind: self.kind.clone(),
            key: self.key.clone(),
        }
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct EdgeResponseQuery {
    representation: Option<EdgeRepresentation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum EdgeRepresentation {
    Graph,
}

#[derive(Deserialize)]
pub struct CloseEdge {
    pub reason: String,
}

/// Edge in a response: the ends are labelled with a ticket code or a node key.
#[derive(Serialize, sqlx::FromRow)]
pub struct Edge {
    pub id: i64,
    pub rel: String,
    pub state: String,
    pub src_kind: String,
    pub src: String,
    pub dst_kind: String,
    pub dst: String,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Kind of the confirmer: human, agent, seed, service:<name>.
    pub confirmed_kind: Option<String>,
    pub valid_to: Option<chrono::DateTime<chrono::Utc>>,
    pub close_reason: Option<String>,
    pub name: Option<String>,
    pub properties: Value,
}

const EDGE_SELECT: &str = "select e.id, e.rel, e.state, e.src_kind, graph.node_label(e.src) as src, e.dst_kind, \
    graph.node_label(e.dst) as dst, e.created_by, e.created_at, e.confirmed_by, e.confirmed_at, e.confirmed_kind, e.valid_to, \
    e.close_reason, e.name, e.properties from graph.edge e where e.account = (select public.instance_account()) and e.id = $1";

/// A ticket's edge from the ticket's side: the direction and the node at the other end.
#[derive(Serialize, sqlx::FromRow)]
pub struct Link {
    pub id: i64,
    pub rel: String,
    pub state: String,
    /// out: the ticket is src (it blocks, it is a part); in: the ticket is dst.
    pub dir: String,
    pub kind: String,
    pub key: String,
    pub summary: Option<String>,
    pub status: Option<String>,
    pub project: Option<String>,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A document that describes the ticket (describes) or closes it (closes): a link from git, not a graph edge.
#[derive(Serialize, sqlx::FromRow)]
pub struct DocumentLink {
    pub rel: String,
    pub repo: String,
    pub path: String,
    pub title: String,
    pub role: String,
}

#[derive(Serialize)]
pub struct Links {
    pub code: String,
    /// Confirmed blockers (in blocks) that are still open or doing.
    pub open_blockers: i64,
    /// Confirmed subtasks (in part_of) that are still open or doing.
    pub open_children: i64,
    pub links: Vec<Link>,
    pub documents: Vec<DocumentLink>,
}

/// Node kind and rel: lowercase Latin letters and underscores, as in the database.
pub(crate) fn valid_word(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=40).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || *c == b'_')
}

/// Node key: up to 300 bytes, for a document (`repo:path`, the path in documents is unlimited) up to 2000.
fn valid_key(kind: &str, s: &str) -> bool {
    let max = if kind == "document" { 2000 } else { 300 };
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

fn err(status: StatusCode, body: Value) -> AppError {
    AppError::Json(status, body)
}

pub(crate) fn check_properties(properties: Option<&Value>) -> Result<(), AppError> {
    if properties
        .is_some_and(|properties| !properties.is_object() || properties.to_string().len() > 32768)
    {
        return Err(bad(
            "properties must be a JSON object of at most 32768 bytes",
        ));
    }
    Ok(())
}

/// Body check before the database. A ticket key is lowercased (codes are lowercase).
pub fn check(new: &mut NewEdge) -> Result<(), AppError> {
    for n in [&mut new.src, &mut new.dst] {
        n.kind = n.kind.trim().to_owned();
        n.key = n.key.trim().to_owned();
        if !valid_word(&n.kind) || !valid_key(&n.kind, &n.key) {
            return Err(bad(
                "node: {kind: lowercase word, key: 1 to 300 bytes, document 1 to 2000}",
            ));
        }
        if n.kind == "ticket" {
            n.key = n.key.to_lowercase();
        }
    }
    new.rel = new.rel.trim().to_owned();
    if !valid_word(&new.rel) {
        return Err(bad("rel: lowercase latin letters and _, 2 to 40"));
    }
    if !matches!(new.state.as_deref(), None | Some("proposed" | "confirmed")) {
        return Err(bad("state: proposed or confirmed"));
    }
    if new
        .name
        .as_deref()
        .is_some_and(|name| !valid_key("edge", name) || name.trim().is_empty())
    {
        return Err(bad("invalid edge name"));
    }
    check_properties(new.properties.as_ref())?;
    if new
        .evidence
        .as_ref()
        .is_some_and(|e| !e.is_object() && !e.is_null())
    {
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "bad_evidence"}),
        ));
    }
    if new.src.kind == new.dst.kind && new.src.key == new.dst.key {
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "self_link"}),
        ));
    }
    Ok(())
}

/// Graph trigger and index errors into API responses; everything else: 500 with context.
pub fn db_error(e: sqlx::Error, what: &'static str) -> AppError {
    if let sqlx::Error::Database(d) = &e {
        let code = d.code();
        let simple = |status: StatusCode, error: &str| Some(err(status, json!({ "error": error })));
        let mapped = match code.as_deref() {
            Some("GRCYC") => {
                let path: Vec<String> = d
                    .try_downcast_ref::<PgDatabaseError>()
                    .and_then(|p| p.detail())
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                Some(err(
                    StatusCode::CONFLICT,
                    json!({"error": "cycle", "path": path}),
                ))
            }
            Some("GRHUM") => simple(StatusCode::FORBIDDEN, "confirm_requires_human"),
            Some("GRHCL") => simple(StatusCode::FORBIDDEN, "close_requires_human"),
            Some("GRJIR") => simple(StatusCode::FORBIDDEN, "jira_sprint_source_owned"),
            Some("PLRES") => simple(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_project_resource_requirement",
            ),
            Some("GRDEL") => simple(StatusCode::FORBIDDEN, "delivery_seed_required"),
            Some("GRRET") => simple(StatusCode::CONFLICT, "retired"),
            Some("GRSHP") => simple(StatusCode::UNPROCESSABLE_ENTITY, "unknown_shape"),
            Some("GRSLF") => simple(StatusCode::UNPROCESSABLE_ENTITY, "self_link"),
            Some("GREVD") => simple(StatusCode::UNPROCESSABLE_ENTITY, "bad_evidence"),
            Some("GRFRB") => simple(StatusCode::CONFLICT, "forbidden"),
            Some("23505") => match d.constraint() {
                Some("edge_single") => simple(StatusCode::CONFLICT, "single_violation"),
                Some("edge_live_unique") => simple(StatusCode::CONFLICT, "exists"),
                _ => None,
            },
            _ => None,
        };
        if let Some(m) = mapped {
            return m;
        }
    }
    anyhow::Error::new(e).context(what).into()
}

async fn node_id(tx: &mut Transaction<'_, Postgres>, n: &NodeRef) -> Result<Option<i64>, AppError> {
    let id: Option<(i64,)> = sqlx::query_as(
        "select n.id from graph.node n where n.account = (select public.instance_account()) and n.kind = $1 and n.key = \
         case when $1 = 'ticket' then (select t.seq::text from tickets t where t.code = $2) else $2 end \
         and n.kind not in ('meeting_series', 'transcript') \
         and graph.visible(n.circle_labels) \
         and not exists (select 1 from graph.meeting_occurrence mo where mo.node_id = n.id)",
    )
    .bind(&n.kind)
    .bind(&n.key)
    .fetch_optional(&mut **tx)
    .instrument(telemetry::db_span("select node"))
    .await
    .context("select node")?;
    Ok(id.map(|r| r.0))
}

async fn edge(tx: &mut Transaction<'_, Postgres>, id: i64) -> Result<Option<Edge>, AppError> {
    Ok(sqlx::query_as(EDGE_SELECT)
        .bind(id)
        .fetch_optional(&mut **tx)
        .instrument(telemetry::db_span("select edge"))
        .await
        .context("select edge")?)
}

pub async fn create_edge(
    State(db): State<PgPool>,
    actor: Actor,
    Json(mut new): Json<NewEdge>,
) -> Result<(StatusCode, Json<Edge>), AppError> {
    check(&mut new)?;
    let mut tx = tx::begin(&db, &actor).await?;
    let out = insert_edge(&mut tx, new, false).await?;
    tx.commit().await.context("commit edge")?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn check_edge_shape(
    tx: &mut Transaction<'_, Postgres>,
    new: &NewEdge,
    require_linkable: bool,
) -> Result<(), AppError> {
    let support = if require_linkable {
        GENERIC_EDGE_LINKABLE
    } else {
        "true"
    };
    let shape: Option<bool> = sqlx::query_scalar(&format!(
        "select ({support}) from graph.rel_shape r \
         where r.account = public.instance_account() and r.rel = $1 \
         and r.src_kind = $2 and r.dst_kind = $3 and graph.visible(r.circle_labels)",
    ))
    .bind(&new.rel)
    .bind(&new.src.kind)
    .bind(&new.dst.kind)
    .fetch_optional(&mut **tx)
    .instrument(telemetry::db_span("select rel shape"))
    .await
    .context("select rel shape")?;
    match shape {
        Some(true) => Ok(()),
        Some(false) => Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"read_only_shape"}),
        )),
        None => Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "unknown_shape", "src_kind": new.src.kind, "rel": new.rel, "dst_kind": new.dst.kind}),
        )),
    }
}

async fn insert_edge(
    tx: &mut Transaction<'_, Postgres>,
    new: NewEdge,
    require_linkable: bool,
) -> Result<Edge, AppError> {
    check_edge_shape(tx, &new, require_linkable).await?;
    let mut ids = [0i64; 2];
    for (slot, n) in ids.iter_mut().zip([&new.src, &new.dst]) {
        *slot = node_id(tx, n).await?.ok_or_else(|| {
            err(
                StatusCode::NOT_FOUND,
                json!({"error": "unknown_node", "kind": n.kind, "key": n.key}),
            )
        })?;
    }
    let evidence = new
        .evidence
        .as_ref()
        .filter(|e| !e.is_null())
        .map(Value::to_string);
    let (id,): (i64,) = sqlx::query_as(
        "insert into graph.edge (src, src_kind, rel, dst, dst_kind, state, evidence, name, properties) \
         values ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, coalesce($9, '{}'::jsonb)) returning id",
    )
    .bind(ids[0])
    .bind(&new.src.kind)
    .bind(&new.rel)
    .bind(ids[1])
    .bind(&new.dst.kind)
    .bind(new.state.as_deref().unwrap_or("confirmed"))
    .bind(evidence)
    .bind(new.name.as_deref())
    .bind(new.properties)
    .fetch_one(&mut **tx)
    .instrument(telemetry::db_span("insert edge"))
    .await
    .map_err(|e| {
        if require_linkable
            && matches!(&e, sqlx::Error::Database(cause) if cause.code().as_deref() == Some("42501"))
        {
            return err(
                StatusCode::FORBIDDEN,
                json!({"error":"graph_write_not_authorized"}),
            );
        }
        db_error(e, "insert edge")
    })?;
    Ok(edge(tx, id).await?.context("edge after insert")?)
}

/// A meeting grant covers additive metadata edges of a single imported occurrence.
async fn insert_meeting_edge(
    tx: &mut Transaction<'_, Postgres>,
    link: &NewEdge,
    src: &LinkEndpoint,
    dst: &LinkEndpoint,
) -> Result<(Edge, bool), AppError> {
    let occurrence = match (link.rel.as_str(), src.kind.as_str(), dst.kind.as_str()) {
        ("attended", "person", "meeting") => dst.meeting_parent.filter(|&p| p == dst.id),
        ("about", "meeting", "project") => src.meeting_parent.filter(|&p| p == src.id),
        ("has_material", "meeting", "document") => src
            .meeting_parent
            .filter(|&p| p == src.id && dst.meeting_parent.is_none_or(|d| d == p)),
        ("recorded_in", "meeting_action" | "meeting_decision" | "meeting_proposal", "meeting") => {
            src.meeting_parent
                .filter(|&p| p == dst.id && Some(p) == dst.meeting_parent)
        }
        ("owned_by", "meeting_action", "person") => src.meeting_parent,
        _ => None,
    };
    let Some(occurrence) = occurrence else {
        return Err(err(
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"}),
        ));
    };
    if link.state.as_deref().is_some_and(|s| s != "confirmed")
        || link.name.is_some()
        || link.properties.as_ref().is_some_and(|p| p != &json!({}))
    {
        return Err(bad(
            "meeting graph links require confirmed state and no extra metadata",
        ));
    }
    check_edge_shape(tx, link, true).await?;
    sqlx::query("select graph.lock_meeting_series_write()")
        .execute(&mut **tx)
        .await
        .context("lock meeting graph write")?;
    let authorized: bool = sqlx::query_scalar(
        "select graph.meeting_knowledge_authorized(public.instance_account(), $1)",
    )
    .bind(occurrence)
    .fetch_one(&mut **tx)
    .await
    .context("check occurrence write grant")?;
    if !authorized {
        return Err(err(
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"}),
        ));
    }
    sqlx::query("select set_config('factory.meeting_knowledge_write','on',true)")
        .execute(&mut **tx)
        .await
        .context("authorize meeting graph write transaction")?;
    let created = meeting_knowledge::add_edge(tx, src.id, &link.rel, dst.id).await?;
    let id: i64 = sqlx::query_scalar(
        "select id from graph.edge where account = public.instance_account()
         and src = $1 and rel = $2 and dst = $3 and state = 'confirmed' and valid_to is null",
    )
    .bind(src.id)
    .bind(&link.rel)
    .bind(dst.id)
    .fetch_optional(&mut **tx)
    .await
    .context("read meeting graph link")?
    .ok_or_else(|| {
        err(
            StatusCode::CONFLICT,
            json!({"error":"meeting_link_not_confirmed"}),
        )
    })?;
    let edge = edge(tx, id).await?.context("meeting link after insert")?;
    Ok((edge, created))
}

pub(crate) async fn create_edge_by_id(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(query): Query<EdgeResponseQuery>,
    Json(new): Json<NewEdgeById>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    graph_records::check_writer(&caller, &actor)?;
    if !property_graph::valid_id(&new.from) || !property_graph::valid_id(&new.to) {
        return Err(bad("invalid node id"));
    }
    let mut tx = tx::begin(&db, &actor).await?;
    let meeting_parent = if migrations::uses_baseline() {
        "coalesce(n.meeting_parent_id,o.node_id)"
    } else {
        "null::bigint"
    };
    let nodes: Vec<LinkEndpoint> = sqlx::query_as(&format!(
        "select case when graph.scoped() then n.scope_id::text else n.id::text end as public_id, \
            n.id,n.kind,graph.node_label(n.id) as key,{meeting_parent} as meeting_parent \
         from graph.node n join graph.node_kind k using (account,kind) \
         left join graph.meeting_occurrence o on (o.account,o.node_id) = (n.account,n.id) \
         where n.account = public.instance_account() and n.retired_at is null \
         and (case when graph.scoped() then n.scope_id::text else n.id::text end) in ($1,$2) \
         and graph.visible(n.circle_labels) and graph.visible(k.circle_labels) \
         and n.kind not in ('meeting_series','transcript') \
         and ($3 or o.node_id is null)",
    ))
    .bind(&new.from)
    .bind(&new.to)
    .bind(migrations::uses_baseline())
    .fetch_all(&mut *tx)
    .await
    .context("resolve graph link endpoints")?;
    let endpoint = |id: &str| {
        nodes
            .iter()
            .find(|node| node.public_id == id)
            .ok_or(AppError::Client(StatusCode::NOT_FOUND, "no such node"))
    };
    let src = endpoint(&new.from)?;
    let dst = endpoint(&new.to)?;
    match (
        new.expected_from_label.as_deref(),
        new.expected_to_label.as_deref(),
    ) {
        (None, None) => (),
        (Some(from), Some(to)) if from == src.kind && to == dst.kind => (),
        (Some(_), Some(_)) => return Err(bad("edge endpoints do not match the declared labels")),
        _ => return Err(bad("both expected edge endpoint labels are required")),
    }
    let mut link = NewEdge {
        src: src.reference(),
        dst: dst.reference(),
        rel: new.label,
        state: new.state,
        evidence: None,
        name: new.name,
        properties: new.properties,
    };
    check(&mut link)?;
    let graph_representation = matches!(query.representation, Some(EdgeRepresentation::Graph));
    let (edge, created) = if src.meeting_parent.is_some() || dst.meeting_parent.is_some() {
        insert_meeting_edge(&mut tx, &link, src, dst).await?
    } else {
        (
            insert_edge(&mut tx, link, graph_representation).await?,
            true,
        )
    };
    let (id, properties): (String, Value) = sqlx::query_as(&format!(
        "select case when graph.scoped() then e.scope_id::text else e.id::text end, \
            case when $2 then {EDGE_PROPERTIES} \
                else graph.project_properties(e.rel, e.src_kind, e.dst_kind, e.circle_labels, e.properties) end \
         from graph.edge e where e.account = public.instance_account() and e.id = $1",
    ))
    .bind(edge.id)
    .bind(graph_representation)
    .fetch_one(&mut *tx)
    .await
    .context("project graph link")?;
    tx.commit().await.context("commit graph link")?;
    let mut result = json!({
        "id": id, "label": edge.rel, "name": edge.name.as_deref().unwrap_or(&edge.rel),
        "from": new.from, "to": new.to, "properties": properties
    });
    if graph_representation {
        result["from_label"] = json!(edge.src_kind);
        result["to_label"] = json!(edge.dst_kind);
    }
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(result),
    ))
}

pub async fn confirm_edge(
    State(db): State<PgPool>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<Json<Edge>, AppError> {
    // The database checks the same; here the response comes without a transaction for the common case (MCP).
    if !actor.is_human() {
        return Err(err(
            StatusCode::FORBIDDEN,
            json!({"error": "confirm_requires_human"}),
        ));
    }
    let mut tx = tx::begin(&db, &actor).await?;
    let row: Option<(i64,)> = sqlx::query_as(
        "update graph.edge set state = 'confirmed', confirmed_at = now(), confirmed_by = $2 \
         where account = (select public.instance_account()) and id = $1 and state = 'proposed' returning id",
    )
    .bind(id)
    .bind(&actor.id)
    .fetch_optional(&mut *tx)
    .instrument(telemetry::db_span("confirm edge"))
    .await
    .map_err(|e| db_error(e, "confirm edge"))?;
    let out = edge(&mut tx, id)
        .await?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, json!({"error": "unknown_edge"})))?;
    if row.is_none() && out.valid_to.is_some() {
        return Err(err(StatusCode::CONFLICT, json!({"error": "closed"})));
    }
    tx.commit().await.context("commit confirm")?;
    Ok(Json(out))
}

pub async fn close_edge(
    State(db): State<PgPool>,
    actor: Actor,
    Path(id): Path<i64>,
    Json(close): Json<CloseEdge>,
) -> Result<Json<Edge>, AppError> {
    let reason = close.reason.trim();
    if !matches!(reason, "removed" | "rejected") {
        return Err(bad("reason: removed or rejected"));
    }
    let mut tx = tx::begin(&db, &actor).await?;
    let row: Option<(i64,)> = sqlx::query_as(
        "update graph.edge set valid_to = now(), close_reason = $2, closed_by = $3 \
         where account = (select public.instance_account()) and id = $1 and valid_to is null returning id",
    )
    .bind(id)
    .bind(reason)
    .bind(&actor.id)
    .fetch_optional(&mut *tx)
    .instrument(telemetry::db_span("close edge"))
    .await
    .map_err(|e| db_error(e, "close edge"))?;
    let out = edge(&mut tx, id)
        .await?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, json!({"error": "unknown_edge"})))?;
    if row.is_none() {
        return Err(err(StatusCode::CONFLICT, json!({"error": "closed"})));
    }
    tx.commit().await.context("commit close")?;
    Ok(Json(out))
}

pub async fn ticket_links(
    State(db): State<PgPool>,
    Path(code): Path<String>,
) -> Result<Json<Links>, AppError> {
    let node: Option<(i64, i64)> = sqlx::query_as(
        "select gt.node_id, t.seq from tickets t join graph.ticket gt on gt.ticket_seq = t.seq where t.code = $1",
    )
    .bind(&code)
    .fetch_optional(&db)
    .instrument(telemetry::db_span("select ticket node"))
    .await
    .context("select ticket node")?;
    let Some((node, seq)) = node else {
        return Err(AppError::Client(StatusCode::NOT_FOUND, "no such ticket"));
    };
    let documents = sqlx::query_as(
        "select l.rel, d.repo, d.path, d.title, d.role from ticket_documents l \
         join documents d on d.repo = l.repo and d.path = l.path \
         where l.ticket_seq = $1 and l.valid_to is null order by l.rel, d.repo, d.path",
    )
    .bind(seq)
    .fetch_all(&db)
    .instrument(telemetry::db_span("select ticket documents"))
    .await
    .context("select ticket documents")?;
    let links: Vec<Link> = sqlx::query_as(
        "select e.id, e.rel, e.state, case when e.src = $1 then 'out' else 'in' end as dir, \
                o.kind, graph.node_label(o.id) as key, t.summary, t.status, t.project, e.created_by, e.created_at \
         from graph.edge e \
         join graph.node o on o.id = case when e.src = $1 then e.dst else e.src end \
         left join graph.ticket gt on gt.node_id = o.id \
         left join tickets t on t.seq = gt.ticket_seq \
         where (e.src = $1 or e.dst = $1) and e.valid_to is null \
         order by e.rel, e.id",
    )
    .bind(node)
    .fetch_all(&db)
    .instrument(telemetry::db_span("select ticket links"))
    .await
    .context("select ticket links")?;
    let open = |rel: &str| {
        links
            .iter()
            .filter(|l| {
                l.rel == rel
                    && l.dir == "in"
                    && l.state == "confirmed"
                    && matches!(l.status.as_deref(), Some("open" | "doing"))
            })
            .count() as i64
    };
    Ok(Json(Links {
        code,
        open_blockers: open("blocks"),
        open_children: open("part_of"),
        links,
        documents,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(body: &str) -> Result<NewEdge, AppError> {
        let mut e: NewEdge = serde_json::from_str(body).unwrap();
        check(&mut e).map(|_| e)
    }

    fn status(r: Result<NewEdge, AppError>) -> StatusCode {
        match r {
            Err(AppError::Client(s, _)) | Err(AppError::Json(s, _)) => s,
            Err(AppError::Internal(e)) => panic!("{e}"),
            Ok(_) => StatusCode::OK,
        }
    }

    #[test]
    fn bodies_are_checked_before_the_database() {
        let ok = edge(r#"{"src":{"kind":"ticket","key":" AB "},"rel":"blocks","dst":{"kind":"ticket","key":"c"}}"#)
            .unwrap();
        assert_eq!(ok.src.key, "ab", "ticket codes are lowercased");
        for (body, want) in [
            (
                r#"{"src":{"kind":"ticket","key":"a"},"rel":"blocks","dst":{"kind":"ticket","key":"A"}}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"src":{"kind":"ticket","key":"a"},"rel":"Blocks","dst":{"kind":"ticket","key":"b"}}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"src":{"kind":"ticket","key":""},"rel":"blocks","dst":{"kind":"ticket","key":"b"}}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"src":{"kind":"ticket","key":"a"},"rel":"blocks","dst":{"kind":"ticket","key":"b"},"state":"done"}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"src":{"kind":"ticket","key":"a"},"rel":"blocks","dst":{"kind":"ticket","key":"b"},"evidence":[1]}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(status(edge(body)), want, "{body}");
        }
    }

    #[test]
    fn document_keys_are_longer() {
        let long = format!("acme/widgets:docs/plans/{}.md", "a".repeat(400));
        assert!(valid_key("document", &long));
        assert!(!valid_key("ticket", &long));
        assert!(!valid_key("document", &"a".repeat(2001)));
    }

    #[test]
    fn words() {
        for ok in ["blocks", "part_of", "ticket", "in_component"] {
            assert!(valid_word(ok), "{ok}");
        }
        for bad in ["", "a", "Blocks", "part-of", "1x", &"a".repeat(41)] {
            assert!(!valid_word(bad), "{bad}");
        }
    }
}
