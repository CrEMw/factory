//! Generic records are writable only for node kinds enabled by the installation owner.

use std::collections::HashMap;

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sqlx::{PgPool, Postgres, Transaction, types::Json as DbJson};

use crate::{
    AppError, bad,
    callers::Caller,
    directory_identity::{self, DirectoryIdentity},
    graph, handoffs, logins, meeting_knowledge,
    tx::{self, Actor},
    virtual_teams,
};

pub(crate) const NODES_PATH: &str = "/api/property-graph/nodes";
pub(crate) const NODE_PATH: &str = "/api/property-graph/nodes/{id}";
pub(crate) const WRITE_PATH: &str = "/api/property-graph/write";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateNode {
    label: String,
    name: String,
    #[serde(default)]
    properties: Map<String, Value>,
    circle_labels: Option<Vec<String>>,
    writer_circle: Option<String>,
    key: Option<String>,
    parent: Option<String>,
    expected_revision: Option<i64>,
    evidence: Option<meeting_knowledge::Cue>,
    directory_identity: Option<DirectoryIdentity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GraphWrite {
    #[serde(default)]
    nodes: Vec<BatchNode>,
    #[serde(default)]
    edges: Vec<BatchEdge>,
}

#[derive(Deserialize)]
struct BatchNode {
    r#ref: Option<String>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
struct BatchEdge {
    from: Endpoint,
    to: Endpoint,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Endpoint {
    Id(String),
    Ref(String),
}

impl Endpoint {
    fn resolve(self, refs: &HashMap<String, String>) -> Result<String, AppError> {
        match self {
            Self::Id(id) => Ok(id),
            Self::Ref(key) => refs
                .get(&key)
                .cloned()
                .ok_or_else(|| bad("unknown batch node reference")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchNode {
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    properties: Option<Map<String, Value>>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub(crate) struct NodeRecord {
    id: String,
    name: String,
    label: String,
    properties: Value,
}

#[derive(Serialize)]
pub(crate) struct GraphWriteResult {
    nodes: Vec<NodeRecord>,
    edges: Vec<Value>,
}

pub(crate) fn check_writer(caller: &Caller, actor: &Actor) -> Result<(), AppError> {
    let verified = logins::login_user(actor).is_some_and(|id| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    });
    if caller.0 != "hub-web" || !matches!(actor.kind.as_str(), "human" | "agent") || !verified {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "a verified sign-in is required",
        ));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), AppError> {
    if name.trim().is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
        return Err(bad("invalid node name"));
    }
    Ok(())
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.' | b'+'))
        && !matches!(key, "." | "..")
}

fn evidence_property(key: &str) -> bool {
    matches!(
        key,
        "source_capture_id"
            | "source_segment_index"
            | "source_cue_sha256"
            | "source_evidence_current"
            | "start_ms"
    )
}

const PROJECT: &str = "project";

const WRITABLE_NODE_LABEL: AppError =
    AppError::Client(StatusCode::FORBIDDEN, "graph label is not writable");

pub(crate) async fn write_graph(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<GraphWrite>,
) -> Result<Json<GraphWriteResult>, AppError> {
    check_writer(&caller, &actor)?;
    if !(1..=100).contains(&(input.nodes.len() + input.edges.len())) {
        return Err(bad("expected 1 to 100 graph records"));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let mut refs = HashMap::new();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for node in input.nodes {
        let fields: CreateNode = serde_json::from_value(Value::Object(node.fields))
            .map_err(|_| bad("invalid graph node input"))?;
        if (fields.key.is_none() && fields.directory_identity.is_none())
            || fields.label == handoffs::KIND
        {
            return Err(bad(
                "batch nodes require a stable key and must support record creation",
            ));
        }
        if node
            .r#ref
            .as_ref()
            .is_some_and(|key| !valid_key(key) || refs.contains_key(key))
        {
            return Err(bad("invalid or duplicate batch node reference"));
        }
        let (_, record) = write_node(&mut tx, fields).await?;
        if let Some(key) = node.r#ref {
            refs.insert(key, record.id.clone());
        }
        nodes.push(record);
    }
    for mut edge in input.edges {
        edge.fields
            .insert("from".into(), Value::String(edge.from.resolve(&refs)?));
        edge.fields
            .insert("to".into(), Value::String(edge.to.resolve(&refs)?));
        let fields = serde_json::from_value(Value::Object(edge.fields))
            .map_err(|_| bad("invalid graph edge input"))?;
        let (_, record) = graph::write_edge_by_id(&mut tx, fields, true).await?;
        edges.push(record);
    }
    tx.commit().await.context("commit graph write")?;
    Ok(Json(GraphWriteResult { nodes, edges }))
}

pub(crate) async fn create_node(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<CreateNode>,
) -> Result<(StatusCode, Json<NodeRecord>), AppError> {
    check_writer(&caller, &actor)?;
    if input.label == handoffs::KIND {
        check_name(&input.name)?;
        if input.circle_labels.is_some() || input.writer_circle.is_some() {
            return Err(bad("handoff scope comes from its ticket"));
        }
        if input.key.is_some()
            || input.parent.is_some()
            || input.evidence.is_some()
            || input.expected_revision.is_some()
            || input.directory_identity.is_some()
        {
            return Err(bad("handoff identity comes from its domain properties"));
        }
        let (created, record) = handoffs::queue(&db, &actor, &input.name, input.properties).await?;
        return Ok((
            if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(record),
        ));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let (created, node) = write_node(&mut tx, input).await?;
    tx.commit().await.context("commit graph record creation")?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(node),
    ))
}

async fn write_node(
    tx: &mut Transaction<'_, Postgres>,
    mut input: CreateNode,
) -> Result<(bool, NodeRecord), AppError> {
    if !graph::valid_word(&input.label) {
        return Err(bad("invalid graph label"));
    }
    check_name(&input.name)?;
    if let Some(identity) = input.directory_identity.take() {
        if input.label != "person"
            || input.key.is_some()
            || input.parent.is_some()
            || input.expected_revision.is_some()
            || input.evidence.is_some()
            || !input.properties.is_empty()
            || input.circle_labels.is_some()
            || input.writer_circle.is_some()
        {
            return Err(bad(
                "directory registration supplies the person key and accepts only its name",
            ));
        }
        return directory_identity::register(tx, identity, &input.name).await;
    }
    if input.key.as_deref().is_some_and(|key| !valid_key(key)) {
        return Err(bad("invalid stable graph key"));
    }
    if input.label == virtual_teams::KIND {
        let Some(key) = input.key.as_deref() else {
            return Err(bad("virtual team registration requires a stable key"));
        };
        let (Some([circle]), Some(writer)) = (
            input.circle_labels.as_deref(),
            input.writer_circle.as_deref(),
        ) else {
            return Err(bad("virtual team registration requires one circle"));
        };
        if circle != writer
            || input.parent.is_some()
            || input.evidence.is_some()
            || input.expected_revision.is_some()
            || !input.properties.is_empty()
        {
            return Err(bad("invalid virtual team registration"));
        }
        return virtual_teams::register(tx, key, &input.name, circle).await;
    }
    // Tickets, documents, plans and flows refer to a project by its key: it is the slug itself, not a scoped record key.
    // A slug is installation-wide, so only a writer of the home circle creates a project (writer circle = home);
    // its circle labels may still narrow who reads it.
    if input.label == PROJECT
        && (input.parent.is_some() || !input.key.as_deref().is_some_and(crate::valid_project))
    {
        return Err(bad(
            "a project requires a slug key of lowercase letters, digits and hyphens",
        ));
    }
    let parent = prepare_parent(tx, &mut input).await?;
    // Include the reader labels in the unique key so a hidden record cannot affect a visible write.
    let (labels, writer, key): (Option<Vec<String>>, Option<String>, String) = sqlx::query_as(
        "select coalesce($2,k.circle_labels), coalesce($3,k.writer_circle), \
            case when $4::text is null then gen_random_uuid()::text \
                when k.kind = 'project' then $4 \
                when $5::bigint is not null then 'meeting:' || $5 || ':' || $4 \
                when graph.scoped() then coalesce(( \
                    select n.key from graph.node n where (n.account,n.kind) = (k.account,k.kind) \
                      and n.key in ('record:' || scope.writer || ':' || $4, 'record:' || $4) \
                      and n.circle_labels @> scope.labels and n.circle_labels <@ scope.labels \
                      and n.writer_circle = scope.writer \
                    order by (n.key = 'record:' || scope.writer || ':' || $4) desc limit 1 \
                ), 'scoped-record:' || scope.writer || ':' || encode(sha256(convert_to( \
                    array(select distinct label collate \"C\" from unnest(scope.labels) label order by 1)::text, 'UTF8')), 'hex') \
                    || ':' || $4) \
                else 'record:' || $4 end \
         from graph.node_kind k cross join lateral (select graph.scope_labels(coalesce($2,k.circle_labels)) as labels, \
             graph.scope_writer(coalesce($3,k.writer_circle)) as writer) scope \
         where k.account = public.instance_account() and k.kind = $1 \
           and graph.visible(k.circle_labels) and graph.writable(coalesce($2,k.circle_labels), coalesce($3,k.writer_circle)) \
           and case when $5 is not null then graph.node_parent_writable_kind(k.account,k.kind) \
                else exists (select from graph.node_write_policy p where (p.account,p.kind) = (k.account,k.kind)) end \
           and (k.kind <> 'project' or graph.scope_writer(coalesce($3,k.writer_circle)) = graph.scope_writer(null))",
    )
    .bind(&input.label)
    .bind(input.circle_labels)
    .bind(input.writer_circle)
    .bind(input.key)
    .bind(parent)
    .fetch_optional(&mut **tx).await.context("resolve writable graph label")?
    .ok_or(WRITABLE_NODE_LABEL)?;

    let properties = DbJson(input.properties);
    let projected_evidence = meeting_knowledge::GRAPH_EVIDENCE_PROPERTIES;
    let record = format!(
        "case when graph.scoped() then scope_id::text else id::text end as id, \
        name, kind as label, graph.project_properties(kind, null, null, circle_labels, \
        properties || ({projected_evidence})) as properties"
    );
    let node = sqlx::query_as(&format!(
        "insert into graph.node as n (kind,key,name,properties,circle_labels,writer_circle,meeting_parent_id) \
         values ($1,$2,$3,$4,$5,$6,$7) on conflict (account,kind,key) do nothing returning {record}"
    ))
    .bind(&input.label).bind(&key).bind(&input.name).bind(&properties).bind(&labels).bind(&writer).bind(parent)
    .fetch_optional(&mut **tx).await
    .map_err(|error| graph::write_error(error, "create graph record"))?;
    if let Some(node) = node {
        return Ok((true, node));
    }
    let node = sqlx::query_as(&format!(
        "select {record} from graph.node n where account = public.instance_account() and kind = $1 and key = $2 \
         and retired_at is null and name = $3 and properties = $4 \
         and (not graph.scoped() or (graph.scope_labels(circle_labels) @> graph.scope_labels($5) \
            and graph.scope_labels(circle_labels) <@ graph.scope_labels($5) and graph.scope_writer(writer_circle) = graph.scope_writer($6))) \
         and graph.writable(circle_labels,writer_circle) and meeting_parent_id is not distinct from $7"
    ))
    .bind(&input.label).bind(&key).bind(input.name).bind(properties).bind(labels).bind(writer).bind(parent)
    .fetch_optional(&mut **tx).await.context("replay graph record creation")?;
    if let Some(node) = node {
        return Ok((false, node));
    }
    // Project slugs are installation-wide: a slug taken in a circle the caller cannot see answers like an
    // unauthorized write, so the response reveals no hidden project.
    if input.label == PROJECT
        && !sqlx::query_scalar::<_, bool>(
            "select exists (select from graph.node where account = public.instance_account() \
             and kind = 'project' and key = $1 and graph.fact_visible(circle_labels))",
        )
        .bind(&key)
        .fetch_one(&mut **tx)
        .await
        .context("check visible project slug")?
    {
        return Err(WRITABLE_NODE_LABEL);
    }
    Err(AppError::Client(
        StatusCode::CONFLICT,
        "graph key already exists with different content or scope",
    ))
}

async fn prepare_parent(
    tx: &mut Transaction<'_, Postgres>,
    input: &mut CreateNode,
) -> Result<Option<i64>, AppError> {
    let Some(parent) = input.parent.as_deref() else {
        if input.evidence.is_some() || input.expected_revision.is_some() {
            return Err(bad("evidence and expected revision require a parent"));
        }
        return Ok(None);
    };
    if input.circle_labels.is_some() || input.writer_circle.is_some() || input.key.is_none() {
        return Err(bad(
            "a parent requires a stable key and supplies the record's access scope",
        ));
    }
    if input.properties.keys().any(|key| evidence_property(key)) {
        return Err(bad("transcript evidence fields are supplied by the source"));
    }
    let revision = input
        .expected_revision
        .filter(|revision| *revision > 0)
        .ok_or_else(|| bad("the current parent revision is required"))?;
    let parent = meeting_knowledge::authorize_parent(tx, parent, Some(revision)).await?;
    meeting_knowledge::validate_record(
        &input.label,
        input.key.as_deref().unwrap(),
        &input.properties,
        input.evidence.is_some(),
    )?;
    if let Some(evidence) = &input.evidence {
        input
            .properties
            .extend(meeting_knowledge::cue_properties(tx, &parent, evidence).await?);
    }
    Ok(Some(parent.id))
}

pub(crate) async fn patch_node(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Path(id): Path<String>,
    Json(input): Json<PatchNode>,
) -> Result<Json<NodeRecord>, AppError> {
    check_writer(&caller, &actor)?;
    if !crate::property_graph::valid_id(&id) {
        return Err(bad("invalid node id"));
    }
    if input.name.is_none() && input.properties.is_none() {
        return Err(bad("name or properties is required"));
    }
    if let Some(name) = &input.name {
        check_name(name)?;
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    if input
        .properties
        .as_ref()
        .is_some_and(|properties| properties.contains_key("transition"))
        && sqlx::query_scalar(
            "select exists(select from graph.node where kind='handoff' and retired_at is null \
             and (case when graph.scoped() then scope_id::text else id::text end)=$1)",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .context("resolve graph transition target")?
    {
        // The domain handler still requires a visible handoff belonging to this actor.
        if input.name.is_some() {
            return Err(bad("a handoff transition cannot rename the record"));
        }
        tx.commit().await.context("close graph transition lookup")?;
        return handoffs::advance(&db, &actor, &id, input.properties.unwrap())
            .await
            .map(Json);
    }
    let node = sqlx::query_as(
        "update graph.node n set name = coalesce($2, n.name), \
         properties = n.properties || coalesce($3, '{}'::jsonb) \
         where n.account = public.instance_account() and n.retired_at is null \
         and (case when graph.scoped() then n.scope_id::text else n.id::text end) = $1 \
         and graph.writable(n.circle_labels, n.writer_circle) \
         and exists (select 1 from graph.node_write_policy p join graph.node_kind k using (account, kind) \
             where (p.account, p.kind) = (n.account, n.kind) and graph.visible(k.circle_labels)) \
         returning $1::text as id, coalesce(n.name, n.key) as name, n.kind as label, \
            graph.project_properties(n.kind, null, null, n.circle_labels, n.properties) as properties",
    )
    .bind(id)
    .bind(input.name)
    .bind(input.properties.map(DbJson))
    .fetch_optional(&mut *tx)
    .await
    .context("update graph record")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "writable graph node not found"))?;
    tx.commit().await.context("commit graph record update")?;
    Ok(Json(node))
}

#[cfg(test)]
fn actor(kind: &str, id: &str) -> Actor {
    Actor {
        kind: kind.into(),
        id: id.into(),
        meta: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_input_excludes_identity_and_null_patch_fields() {
        assert!(
            serde_json::from_value::<CreateNode>(json!({"label":"record", "name":"Record"}))
                .is_ok()
        );
        assert!(
            serde_json::from_value::<CreateNode>(
                json!({"label":"record", "name":"Record", "properties":null})
            )
            .is_err()
        );
        assert!(serde_json::from_value::<PatchNode>(json!({"label":"ticket"})).is_err());
        assert!(serde_json::from_value::<PatchNode>(json!({"properties":[]})).is_err());
        assert!(serde_json::from_value::<PatchNode>(json!({"name":null})).is_err());
    }

    #[test]
    fn only_a_signed_hub_web_actor_can_write() {
        let caller = Caller("hub-web".into());
        assert!(check_writer(&caller, &actor("human", "user:reader")).is_ok());
        assert!(check_writer(&caller, &actor("agent", "user:reader")).is_ok());
        assert!(check_writer(&caller, &actor("agent", "reader")).is_err());
        assert!(check_writer(&caller, &actor("agent", "user:with a space")).is_err());
        assert!(
            check_writer(
                &Caller("unauthenticated".into()),
                &actor("human", "user:reader")
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use axum::response::IntoResponse;
    use serde_json::json;

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn graph_record_writes_follow_policy_and_merge_only_supplied_properties() {
        let db = crate::pg_tests::db().await;
        let owner = PgPool::connect(&std::env::var("HUB_TEST_DB_URI").unwrap())
            .await
            .unwrap();
        sqlx::raw_sql(
            "insert into graph.node_kind (account, kind) values (public.instance_account(), 'record_api_fixture'); \
             insert into graph.node_write_policy (account, kind) values (public.instance_account(), 'record_api_fixture'); \
             insert into graph.rel_shape (rel, src_kind, dst_kind) values \
               ('reviewed_by', 'record_api_fixture', 'record_api_fixture'), \
               ('record_state', 'record_api_fixture', 'record_api_fixture'); \
             insert into graph.property_definition (node_kind, key, descriptor) values \
               ('record_api_fixture', 'rank', '{\"type\":\"integer\",\"required\":true}'), \
               ('record_api_fixture', 'note', '{\"type\":\"string\"}')",
        )
        .execute(&owner)
        .await
        .unwrap();
        // Simulate a stored state definition that predates the reserved lifecycle key.
        let mut legacy_catalog = owner.begin().await.unwrap();
        sqlx::raw_sql(
            "set local session_replication_role = replica; \
             insert into graph.property_definition (rel, src_kind, dst_kind, key, descriptor) values \
               ('record_state','record_api_fixture','record_api_fixture','state','{\"type\":\"integer\"}')",
        )
        .execute(&mut *legacy_catalog)
        .await
        .unwrap();
        legacy_catalog.commit().await.unwrap();
        let (status, Json(created)) = create_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Json(
                serde_json::from_value(json!({"label":"record_api_fixture", "name":"Record",
                "properties":{"rank":2,"note":"original"}}))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created.label, "record_api_fixture");
        let id: i64 = created.id.parse().unwrap();

        let Json(updated) = patch_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("agent", "user:record-writer"),
            Path(id.to_string()),
            Json(serde_json::from_value(json!({"properties":{"rank":3}})).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.name, "Record");
        assert_eq!(updated.properties, json!({"rank":3,"note":"original"}));

        let (_, Json(reviewer)) = create_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Json(
                serde_json::from_value(
                    json!({"label":created.label,"name":"Reviewer","properties":{"rank":4}}),
                )
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        let (status, Json(link)) = graph::create_edge_by_id(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            axum::extract::Query(graph::EdgeResponseQuery::default()),
            Json(
                serde_json::from_value(json!({
                    "from": created.id, "to": reviewer.id, "label": "reviewed_by",
                    "name": "Reviewed", "properties": {"notes": "follow up"}
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(link["label"], "reviewed_by");
        assert_eq!(link["properties"], json!({"notes":"follow up"}));
        assert!(link.get("from_label").is_none());
        assert!(link.get("to_label").is_none());

        let declared_link = |fields: Value| {
            let mut input = json!({
                "from": reviewer.id, "to": created.id, "label": "reviewed_by",
                "name":"Typed review", "state":"proposed", "properties":{"notes":"typed"}
            });
            input
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            graph::create_edge_by_id(
                State(db.clone()),
                Extension(Caller("hub-web".into())),
                actor("human", "user:record-writer"),
                axum::extract::Query(
                    serde_json::from_value(json!({"representation":"graph"})).unwrap(),
                ),
                Json(serde_json::from_value(input).unwrap()),
            )
        };
        for expected in [
            json!({"expected_from_label":created.label}),
            json!({"expected_from_label":created.label,"expected_to_label":"project"}),
        ] {
            assert!(matches!(
                declared_link(expected).await,
                Err(AppError::Client(StatusCode::BAD_REQUEST, _))
            ));
        }
        let (status, Json(typed)) = declared_link(json!({
            "expected_from_label":created.label,"expected_to_label":created.label
        }))
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(typed["from_label"], created.label);
        assert_eq!(typed["to_label"], created.label);
        assert_eq!(
            typed["properties"],
            json!({"notes":"typed","state":"proposed"})
        );
        let (_, Json(third)) = create_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Json(
                serde_json::from_value(
                    json!({"label":created.label,"name":"Third record","properties":{"rank":5}}),
                )
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        let mut receipts = Vec::new();
        for (from, to, properties) in [
            (&reviewer.id, &created.id, json!({"state":7})),
            (&created.id, &reviewer.id, json!({"state":null})),
            (&third.id, &reviewer.id, json!({})),
        ] {
            let (status, Json(link)) = declared_link(json!({
                "from":from,"to":to,"label":"record_state","properties":properties,
                "expected_from_label":created.label,"expected_to_label":created.label
            }))
            .await
            .unwrap();
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(link["properties"], properties);
            receipts.push(link);
        }
        let Json(graph) = crate::property_graph::get(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            axum::extract::Query(
                serde_json::from_value(json!({"kind":"edge","label":"record_state"})).unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(graph["total"], 3);
        assert!(
            receipts
                .iter()
                .all(|edge| graph["items"].as_array().unwrap().contains(edge))
        );

        let invalid = patch_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Path(id.to_string()),
            Json(serde_json::from_value(json!({"properties":{"rank":"invalid"}})).unwrap()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            invalid.into_response().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let stored: Value = sqlx::query_scalar("select properties from graph.node where id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(stored, updated.properties);

        let batch = |relation: &str, rank| {
            write_graph(
                State(db.clone()),
                Extension(Caller("hub-web".into())),
                actor("human", "user:record-writer"),
                Json(serde_json::from_value(json!({
                    "nodes":[{"ref":"note","key":"atomic+note","label":created.label,"name":"Atomic note","properties":{"rank":rank}}],
                    "edges":[{"from":{"ref":"note"},"to":{"id":created.id},"label":relation}]
                })).unwrap()),
            )
        };
        assert!(batch("unregistered_link", 6).await.is_err());
        let rolled_back: bool = sqlx::query_scalar(
            "select exists(select from graph.node where kind='record_api_fixture' and key='record:atomic+note')",
        ).fetch_one(&owner).await.unwrap();
        assert!(!rolled_back);
        let Json(initial) = batch("reviewed_by", 6).await.unwrap();
        let Json(replay) = batch("reviewed_by", 6).await.unwrap();
        assert_eq!(initial.nodes[0].id, replay.nodes[0].id);
        assert_eq!(initial.edges[0]["id"], replay.edges[0]["id"]);
        assert!(matches!(
            batch("reviewed_by", 7).await,
            Err(AppError::Client(StatusCode::CONFLICT, _))
        ));

        let Json(found) = crate::property_graph::get(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            axum::extract::Query(
                serde_json::from_value(json!({
                    "kind":"node","label":created.label,"reference":"record:atomic+note"
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(found["total"], 1);
        assert_eq!(found["items"][0]["id"], initial.nodes[0].id);
        let close = |kind, reason: &str| {
            graph::close_edge_by_id(
                State(db.clone()),
                Extension(Caller("hub-web".into())),
                actor(kind, "user:record-writer"),
                Path(initial.edges[0]["id"].as_str().unwrap().parse().unwrap()),
                Json(serde_json::from_value(json!({"reason":reason})).unwrap()),
            )
        };
        assert_eq!(
            close("agent", "removed")
                .await
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(close("human", "removed").await.unwrap().0["changed"], true);
        assert_eq!(close("human", "removed").await.unwrap().0["changed"], false);
        assert_eq!(
            close("human", "rejected")
                .await
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::CONFLICT
        );

        let forbidden = create_node(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Json(
                serde_json::from_value(json!({"label":"ticket", "name":"Native ticket"})).unwrap(),
            ),
        )
        .await;
        assert!(matches!(
            forbidden,
            Err(AppError::Client(StatusCode::FORBIDDEN, _))
        ));
        sqlx::query("delete from graph.node_write_policy where account = public.instance_account() and kind = 'record_api_fixture'")
            .execute(&owner)
            .await
            .unwrap();
        let missing = patch_node(
            State(db),
            Extension(Caller("hub-web".into())),
            actor("human", "user:record-writer"),
            Path(id.to_string()),
            Json(serde_json::from_value(json!({"name":"Forbidden rename"})).unwrap()),
        )
        .await;
        assert!(matches!(
            missing,
            Err(AppError::Client(StatusCode::NOT_FOUND, _))
        ));
    }
}

#[cfg(test)]
mod handoff_pg_tests {
    use super::*;
    use axum::response::IntoResponse;
    use serde_json::json;

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn graph_handoff_is_durable_private_and_delivered_once() {
        let db = crate::pg_tests::db().await;
        let mut reporter = actor("human", "user:handoff-reporter");
        reporter.meta = Some(json!({"claim":{"why":"Verify the handoff contract"}}));
        let mut seed = tx::begin(&db, &reporter).await.unwrap();
        sqlx::query("insert into public.tickets(project, code, summary) values ('work-probe','handoff-probe','Handoff fixture')")
            .execute(&mut *seed).await.unwrap();
        seed.commit().await.unwrap();

        let request = json!({"label":"handoff","name":"Ticket transfer","properties":{
            "request_key":"request-1","ticket_code":"handoff-probe",
            "source_session":"codex:source","destination_session":"codex:target",
            "message_ref":"codex:message-1","message_at":"2026-01-02T03:04:05Z","message_text":"Example task brief",
            "decision":"Use the shared graph","decision_ref":"codex:decision-1"
        }});
        let create = || {
            create_node(
                State(db.clone()),
                Extension(Caller("hub-web".into())),
                reporter.clone(),
                Json(serde_json::from_value(request.clone()).unwrap()),
            )
        };
        let (status, Json(queued)) = create().await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(queued.properties["delivery_state"], "queued");
        let (status, Json(replay)) = create().await.unwrap();
        assert_eq!((status, replay.id), (StatusCode::OK, queued.id.clone()));

        // The transaction handling the original request is over. Independent dispatchers
        // race from separate connections. Only the winner may call the destination.
        let transition = |who: Actor, input: Value| {
            patch_node(
                State(db.clone()),
                Extension(Caller("hub-web".into())),
                who,
                Path(queued.id.clone()),
                Json(serde_json::from_value(json!({"properties":input})).unwrap()),
            )
        };
        let (a, b) = tokio::join!(
            transition(
                reporter.clone(),
                json!({"transition":"claim","event_key":"claim-1"})
            ),
            transition(
                reporter.clone(),
                json!({"transition":"claim","event_key":"claim-2"})
            )
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(
            a.err().or(b.err()).unwrap().into_response().status(),
            StatusCode::CONFLICT
        );
        let fake_receipt =
            json!({"transition":"accepted","event_key":"accepted-1","receipt":"source:receipt"});
        assert_eq!(
            transition(actor("human", "user:outside"), fake_receipt.clone())
                .await
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        let mut outside = tx::begin(&db, &actor("human", "user:outside"))
            .await
            .unwrap();
        for table in ["graph.handoff_outbox", "graph.handoff_event"] {
            let count: i64 = sqlx::query_scalar(&format!("select count(*) from {table}"))
                .fetch_one(&mut *outside)
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
        let hidden: i64 =
            sqlx::query_scalar("select count(*) from graph.node where work_owner is not null")
                .fetch_one(&mut *outside)
                .await
                .unwrap();
        assert_eq!(hidden, 0);
        let leaked_history: i64 = sqlx::query_scalar("select count(*) from public.ticket_change where field in ('edge:handoff_ticket','edge:ticket_implements')")
            .fetch_one(&mut *outside).await.unwrap();
        assert_eq!(leaked_history, 0);
        outside.commit().await.unwrap();

        let (evidence, source_revision) = ("https://example.com/pull/1", "0123456789abcdef");
        for (input, state) in [
            (fake_receipt.clone(), "accepted"),
            (fake_receipt, "accepted"),
            (
                json!({"transition":"delivered","event_key":"delivered-1",
                "evidence":[{"kind":"delivery","source_ref":"codex:delivered-message-1"}]}),
                "delivered",
            ),
            (
                json!({"transition":"acknowledged","event_key":"ack-1",
                    "evidence":[{"kind":"acknowledgement","source_ref":"codex:ack-1"}]}),
                "acknowledged",
            ),
            (
                json!({"transition":"attach_evidence","event_key":"attach-1",
                    "evidence":[{"kind":"pull_request","source_ref":evidence,"revision":source_revision}]}),
                "acknowledged",
            ),
            (
                json!({"transition":"completed","event_key":"done-1",
                "evidence":[{"kind":"pull_request","source_ref":evidence,"revision":source_revision},
                    {"kind":"verification","source_ref":"https://example.com/check/1","revision":source_revision}]}),
                "completed",
            ),
            (
                json!({"transition":"released","event_key":"release-1",
                "evidence":[{"kind":"deployment","source_ref":"https://example.com/deploy/1","revision":source_revision}]}),
                "released",
            ),
        ] {
            let Json(node) = transition(reporter.clone(), input).await.unwrap();
            assert_eq!(node.id, queued.id);
            assert_eq!(node.properties["delivery_state"], state);
        }
        let mut reader = tx::begin(&db, &reporter).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("select count(*) from graph.handoff_event where node_id=$1")
                .bind(queued.id.parse::<i64>().unwrap())
                .fetch_one(&mut *reader)
                .await
                .unwrap();
        assert_eq!(count, 8);
        let relations: Vec<String> =
            sqlx::query_scalar("select rel from graph.edge where src=$1 order by rel")
                .bind(queued.id.parse::<i64>().unwrap())
                .fetch_all(&mut *reader)
                .await
                .unwrap();
        assert_eq!(
            relations,
            [
                "handoff_decision",
                "handoff_destination",
                "handoff_evidence",
                "handoff_evidence",
                "handoff_evidence",
                "handoff_evidence",
                "handoff_evidence",
                "handoff_request",
                "handoff_source",
                "handoff_ticket"
            ]
        );
        reader.commit().await.unwrap();
    }
}
