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
pub(crate) const EDGE_PATH: &str = "/api/property-graph/edges/{id}";
pub(crate) const EDGE_PATH_PREFIX: &str = "/api/property-graph/edges/";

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
const GENERIC_EDGE_LINKABLE: &str = "
    r.src_kind not in ('meeting_series', 'transcript', 'handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')
    and r.dst_kind not in ('meeting_series', 'transcript', 'handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')
    and (r.src_kind, r.rel, r.dst_kind) not in (
        ('pull_request', 'in_repository', 'repository'),
        ('pull_request', 'tracks', 'jira_issue'),
        ('pull_request', 'from_replit_task', 'replit_task'),
        ('jira_sprint', 'visible_on_board', 'jira_board'),
        ('ticket', 'in_sprint', 'jira_sprint'),
        ('project', 'participates_in_sprint', 'jira_sprint'),
        ('meeting', 'plans_sprint', 'jira_sprint'),
        ('meeting', 'reviews_sprint', 'jira_sprint')
    )
    and not exists (
        select from graph.property_definition d
        where (d.account,d.rel,d.src_kind,d.dst_kind) = (r.account,r.rel,r.src_kind,r.dst_kind)
          and d.key <> 'state' and d.descriptor->>'storage' = 'native'
          and d.descriptor->'required' = 'true'::jsonb
    )";

pub(crate) fn edge_linkable_catalog() -> String {
    let evidence_shape = meeting_knowledge::ticket_evidence_shape();
    format!(
        "case when {evidence_shape} then not graph.scoped() and not exists (
            select from graph.property_definition d
            where (d.account,d.rel,d.src_kind,d.dst_kind) = (r.account,r.rel,r.src_kind,r.dst_kind)
              and d.key not in ('capture_id','segment_index') and d.descriptor->>'storage' = 'native'
              and d.descriptor->'required' = 'true'::jsonb
        ) else ({GENERIC_EDGE_LINKABLE}) end"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewEdgeById {
    pub(crate) from: String,
    pub(crate) to: String,
    label: String,
    expected_from_label: Option<String>,
    expected_to_label: Option<String>,
    state: Option<String>,
    name: Option<String>,
    properties: Option<Value>,
    evidence: Option<meeting_knowledge::Cue>,
    expected_revision: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct LinkEndpoint {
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

pub(crate) fn write_error(error: sqlx::Error, what: &'static str) -> AppError {
    if matches!(&error, sqlx::Error::Database(cause) if cause.code().as_deref() == Some("42501")) {
        return err(
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"}),
        );
    }
    db_error(error, what)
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
    let mut tx = tx::begin_graph(&db, &actor).await?;
    check_edge_shape(&mut tx, &new, "true").await?;
    let src = edge_node_id(&mut tx, &new.src).await?;
    let dst = edge_node_id(&mut tx, &new.dst).await?;
    let (id, _) = insert_edge(&mut tx, src, dst, &new, false).await?;
    let out = edge(&mut tx, id).await?.context("edge after insert")?;
    tx.commit().await.context("commit edge")?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn check_edge_shape(
    tx: &mut Transaction<'_, Postgres>,
    new: &NewEdge,
    support: &str,
) -> Result<(), AppError> {
    let shape: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select ({support}) from graph.rel_shape r \
         where r.account = public.instance_account() and r.rel = $1 \
         and r.src_kind = $2 and r.dst_kind = $3 and graph.visible(r.circle_labels)",
    )))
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

async fn edge_node_id(tx: &mut Transaction<'_, Postgres>, node: &NodeRef) -> Result<i64, AppError> {
    node_id(tx, node).await?.ok_or_else(|| {
        err(
            StatusCode::NOT_FOUND,
            json!({"error": "unknown_node", "kind": node.kind, "key": node.key}),
        )
    })
}

async fn insert_edge(
    tx: &mut Transaction<'_, Postgres>,
    src: i64,
    dst: i64,
    new: &NewEdge,
    replay: bool,
) -> Result<(i64, bool), AppError> {
    #[cfg(test)]
    let historical = replay && crate::pg_tests::replaying_history(tx).await?;
    #[cfg(not(test))]
    let historical = false;
    let conflict = match (replay, historical) {
        (true, true) => "on conflict (account,src,rel,dst) where valid_to is null do nothing",
        (true, false) => {
            "on conflict (account,src,rel,dst,(graph.canonical_edge_labels(circle_labels))) \
                         where valid_to is null do nothing"
        }
        (false, _) => "",
    };
    let evidence = new
        .evidence
        .as_ref()
        .filter(|e| !e.is_null())
        .map(Value::to_string);
    let state = new.state.as_deref().unwrap_or("confirmed");
    let created: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "insert into graph.edge (src, src_kind, rel, dst, dst_kind, state, evidence, name, properties) \
         values ($1, $2, $3, $4, $5, $6, $7::text::jsonb, $8, coalesce($9, '{{}}'::jsonb))
         {conflict} returning id"
    )))
    .bind(src)
    .bind(&new.src.kind)
    .bind(&new.rel)
    .bind(dst)
    .bind(&new.dst.kind)
    .bind(state)
    .bind(&evidence)
    .bind(new.name.as_deref())
    .bind(&new.properties)
    .fetch_optional(&mut **tx)
    .instrument(telemetry::db_span("insert edge"))
    .await
    .map_err(|error| write_error(error, "insert edge"))?;
    if let Some(id) = created {
        return Ok((id, true));
    }
    let audience = if historical {
        ""
    } else {
        "and graph.canonical_edge_labels(e.circle_labels) =
               graph.edge_audience(e.account,e.src,e.rel,e.dst,e.src_kind,e.dst_kind)"
    };
    let id = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select e.id from graph.edge e join graph.rel_shape r using (account,rel,src_kind,dst_kind)
         where e.account = public.instance_account() and e.src = $1 and e.dst = $2 and e.rel = $3
           and e.valid_to is null and graph.writable(e.circle_labels,e.writer_circle)
           {audience}
           and e.state = case when $4 = 'confirmed' and r.needs_confirm
                and current_setting('hub.actor_kind',true) not in ('human','seed')
                then 'proposed' else $4 end
           and e.evidence is not distinct from $5::text::jsonb and e.name is not distinct from $6
           and e.properties = coalesce($7, '{{}}'::jsonb)"
    )))
    .bind(src)
    .bind(dst)
    .bind(&new.rel)
    .bind(state)
    .bind(evidence)
    .bind(new.name.as_deref())
    .bind(&new.properties)
    .fetch_optional(&mut **tx)
    .await
    .context("replay graph link")?
    .ok_or_else(|| err(StatusCode::CONFLICT, json!({"error":"exists"})))?;
    Ok((id, false))
}

pub(crate) async fn create_edge_by_id(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(query): Query<EdgeResponseQuery>,
    Json(new): Json<NewEdgeById>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    graph_records::check_writer(&caller, &actor)?;
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let graph_representation = matches!(query.representation, Some(EdgeRepresentation::Graph));
    let (created, result) = write_edge_by_id(&mut tx, new, graph_representation).await?;
    tx.commit().await.context("commit graph link")?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(result),
    ))
}

pub(crate) async fn write_edge_by_id(
    tx: &mut Transaction<'_, Postgres>,
    new: NewEdgeById,
    graph_representation: bool,
) -> Result<(bool, Value), AppError> {
    if !property_graph::valid_id(&new.from) || !property_graph::valid_id(&new.to) {
        return Err(bad("invalid node id"));
    }
    let meeting_parent = if migrations::uses_baseline() {
        "coalesce(n.meeting_parent_id,o.node_id)"
    } else {
        "null::bigint"
    };
    let nodes: Vec<LinkEndpoint> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select n.id,n.kind,graph.node_label(n.id) as key,{meeting_parent} as meeting_parent \
         from graph.node n join graph.node_kind k using (account,kind) \
         left join graph.meeting_occurrence o on (o.account,o.node_id) = (n.account,n.id) \
         where n.account = public.instance_account() and n.retired_at is null \
         and n.id::text in ($1,$2) \
         and graph.visible(n.circle_labels) and graph.visible(k.circle_labels) \
         and n.kind not in ('meeting_series','transcript') \
         and ($3 or o.node_id is null)",
    )))
    .bind(&new.from)
    .bind(&new.to)
    .bind(migrations::uses_baseline())
    .fetch_all(&mut **tx)
    .await
    .context("resolve graph link endpoints")?;
    let endpoint = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id.to_string() == id)
            .ok_or(AppError::Client(StatusCode::NOT_FOUND, "no such node"))
    };
    let src = endpoint(&new.from)?;
    let dst = endpoint(&new.to)?;
    if matches!(
        (src.meeting_parent, dst.meeting_parent),
        (Some(a), Some(b)) if a != b,
    ) {
        return Err(err(
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"}),
        ));
    }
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
    let parent = match src.meeting_parent.or(dst.meeting_parent) {
        Some(parent) => Some(
            meeting_knowledge::authorize_parent(tx, &parent.to_string(), new.expected_revision)
                .await?,
        ),
        None if new.expected_revision.is_some() => {
            return Err(bad("expected revision requires an occurrence"));
        }
        None => None,
    };
    if src.kind == "ticket"
        && dst.kind == "meeting"
        && meeting_knowledge::is_ticket_evidence_relation(&link.rel)
    {
        let parent = parent
            .as_ref()
            .filter(|parent| dst.id == parent.id)
            .ok_or_else(|| bad("ticket evidence requires an imported meeting occurrence"))?;
        let cue = new
            .evidence
            .as_ref()
            .ok_or_else(|| bad("ticket evidence requires a shared transcript cue"))?;
        if link
            .state
            .as_deref()
            .is_some_and(|state| state != "confirmed")
            || link.name.is_some()
            || link.properties.as_ref().is_some_and(|p| p != &json!({}))
        {
            return Err(bad("ticket evidence properties are supplied by the source"));
        }
        check_edge_shape(tx, &link, &edge_linkable_catalog()).await?;
        return meeting_knowledge::write_ticket_evidence(
            tx,
            parent,
            src.id,
            &link.rel,
            cue,
            graph_representation,
        )
        .await;
    }
    if new.evidence.is_some() {
        return Err(bad(
            "shared transcript evidence is only supported for an occurrence ticket link",
        ));
    }
    let replay = graph_representation || parent.is_some();
    let support = if replay {
        GENERIC_EDGE_LINKABLE
    } else {
        "true"
    };
    check_edge_shape(tx, &link, support).await?;
    let (edge_id, created) = insert_edge(tx, src.id, dst.id, &link, replay).await?;
    let (id, properties): (String, Value) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id::text, \
            case when $2 then {EDGE_PROPERTIES} \
                else graph.project_properties(e.rel, e.src_kind, e.dst_kind, e.circle_labels, e.properties) end \
         from graph.edge e where e.account = public.instance_account() and e.id = $1",
    )))
    .bind(edge_id)
    .bind(graph_representation)
    .fetch_one(&mut **tx)
    .await
    .context("project graph link")?;
    let mut result = json!({
        "id": id, "label": link.rel, "name": link.name.as_deref().unwrap_or(&link.rel),
        "from": src.id.to_string(), "to": dst.id.to_string(), "properties": properties
    });
    if graph_representation {
        result["from_label"] = json!(src.kind);
        result["to_label"] = json!(dst.kind);
    }
    Ok((created, result))
}

/// Asserts or withdraws one link between two objects, as a fact of a program.
pub(crate) async fn write_link(
    tx: &mut Transaction<'_, Postgres>,
    actor: &Actor,
    src: i64,
    relation: &str,
    dst: i64,
    assert: bool,
) -> Result<(), AppError> {
    let linkable = edge_linkable_catalog();
    let find = format!(
        "select e.id, graph.writable(e.circle_labels,e.writer_circle) and ({linkable})
                and graph.meeting_knowledge_edge_writable(e.account,e.src,e.dst)
         from graph.edge e join graph.rel_shape r using(account,rel,src_kind,dst_kind)
         where e.account=public.instance_account() and (e.src,e.rel,e.dst)=($1,$2,$3)
           and e.state='confirmed' and e.valid_to is null"
    );
    let live = async |tx: &mut Transaction<'_, Postgres>| -> Result<Vec<(i64, bool)>, AppError> {
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(find.as_str()))
            .bind(src)
            .bind(relation)
            .bind(dst)
            .fetch_all(&mut **tx)
            .await
            .context("find link")?)
    };
    let found = live(tx).await?;
    if !assert {
        let missing = AppError::Client(StatusCode::CONFLICT, "nothing to withdraw");
        if found.is_empty() {
            return Err(missing);
        }
        for (id, writable) in found {
            if !writable {
                return Err(AppError::Client(
                    StatusCode::FORBIDDEN,
                    "the link is not writable",
                ));
            }
            if !close_edge_row(tx, actor, id, "removed").await? {
                return Err(missing);
            }
        }
        return Ok(());
    }
    if !found.is_empty() {
        return Ok(());
    }
    if actor.is_human() {
        // A person who asserts a proposed link confirms it.
        let confirmed = sqlx::query(
            "update graph.edge set state='confirmed',confirmed_at=now(),confirmed_by=$4
             where account=public.instance_account() and (src,rel,dst)=($1,$2,$3) and state='proposed' and valid_to is null",
        )
        .bind(src)
        .bind(relation)
        .bind(dst)
        .bind(&actor.id)
        .execute(&mut **tx)
        .await
        .map_err(|e| db_error(e, "confirm link"))?;
        if confirmed.rows_affected() > 0 {
            return Ok(());
        }
    }
    let new = NewEdgeById {
        from: src.to_string(),
        to: dst.to_string(),
        label: relation.into(),
        expected_from_label: None,
        expected_to_label: None,
        state: None,
        name: None,
        properties: None,
        evidence: None,
        expected_revision: None,
    };
    write_edge_by_id(tx, new, true).await?;
    // Some relations only become proposals until a person confirms them, and a proposal is not a fact.
    if live(tx).await?.is_empty() {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "only a person can assert this link",
        ));
    }
    Ok(())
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
    let mut tx = tx::begin_graph(&db, &actor).await?;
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
    let reason = close_reason(&close.reason)?;
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let changed = close_edge_row(&mut tx, &actor, id, reason).await?;
    let out = edge(&mut tx, id)
        .await?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, json!({"error": "unknown_edge"})))?;
    if !changed {
        return Err(err(StatusCode::CONFLICT, json!({"error": "closed"})));
    }
    tx.commit().await.context("commit close")?;
    Ok(Json(out))
}

fn close_reason(reason: &str) -> Result<&str, AppError> {
    let reason = reason.trim();
    if matches!(reason, "removed" | "rejected") {
        Ok(reason)
    } else {
        Err(bad("reason: removed or rejected"))
    }
}

async fn close_edge_row(
    tx: &mut Transaction<'_, Postgres>,
    actor: &Actor,
    id: i64,
    reason: &str,
) -> Result<bool, AppError> {
    let row: Option<i64> = sqlx::query_scalar(
        "update graph.edge set valid_to = now(), close_reason = $2, closed_by = $3 \
         where account = (select public.instance_account()) and id = $1 and valid_to is null returning id",
    )
    .bind(id)
    .bind(reason)
    .bind(&actor.id)
    .fetch_optional(&mut **tx)
    .instrument(telemetry::db_span("close edge"))
    .await
    .map_err(|e| write_error(e, "close edge"))?;
    Ok(row.is_some())
}

pub(crate) async fn close_edge_by_id(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Path(id): Path<String>,
    Json(input): Json<CloseEdge>,
) -> Result<Json<Value>, AppError> {
    graph_records::check_writer(&caller, &actor)?;
    let reason = close_reason(&input.reason)?;
    if !property_graph::valid_id(&id) {
        return Err(bad("invalid edge id"));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let linkable = edge_linkable_catalog();
    let occurrence_policy = if migrations::uses_baseline() {
        "graph.meeting_knowledge_edge_writable(e.account,e.src,e.dst)"
    } else {
        "true"
    };
    // A scoped writer closes what it may connect: the same shape catalog, circle write grant and occurrence policy.
    let (internal, writable): (i64, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, graph.writable(e.circle_labels,e.writer_circle) and ({linkable}) and ({occurrence_policy})
         from graph.edge e join graph.rel_shape r using(account,rel,src_kind,dst_kind)
         where e.account=public.instance_account()
           and e.id::text=$1"
    )))
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await.context("resolve graph edge to close")?
    .ok_or_else(|| err(StatusCode::NOT_FOUND, json!({"error":"unknown_edge"})))?;
    if !writable {
        return Err(err(
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"}),
        ));
    }
    let changed = close_edge_row(&mut tx, &actor, internal, reason).await?;
    if !changed
        && edge(&mut tx, internal)
            .await?
            .and_then(|edge| edge.close_reason)
            .as_deref()
            != Some(reason)
    {
        return Err(err(StatusCode::CONFLICT, json!({"error":"closed"})));
    }
    tx.commit().await.context("commit graph edge closure")?;
    Ok(Json(json!({"id":internal.to_string(),"changed":changed})))
}

pub async fn ticket_links(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
) -> Result<Json<Links>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let node: Option<(i64, i64)> = sqlx::query_as(
        "select gt.node_id, t.seq from tickets t join graph.ticket gt on gt.ticket_seq = t.seq where t.code = $1",
    )
    .bind(&code)
    .fetch_optional(&mut *tx)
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
    .fetch_all(&mut *tx)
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
    .fetch_all(&mut *tx)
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
