//! Additive records anchored to an imported meeting and its reader scope.

use std::collections::HashSet;

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};

use crate::{AppError, bad, callers::Caller, graph, meetings, transcripts::clean, tx::Actor};

#[cfg(test)]
mod pg_tests;

pub(crate) const PATH: &str = "/api/meetings/{series}/{occurrence}/knowledge";
pub(crate) const GRAPH_EVIDENCE_PROPERTIES: &str =
    "case when n.meeting_parent_id is not null and n.properties ? 'source_cue_sha256' then
        jsonb_build_object('source_evidence_current',
            graph.meeting_knowledge_evidence_current(n.account,n.meeting_parent_id,n.properties))
        else '{}'::jsonb end";

pub(crate) fn is_route(path: &str) -> bool {
    path.strip_suffix("/knowledge")
        .is_some_and(meetings::is_occurrence_route)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddKnowledge {
    series_revision: i64,
    #[serde(default)]
    attendees: Vec<String>,
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    ticket_links: Vec<TicketLink>,
    #[serde(default)]
    document_ids: Vec<String>,
    #[serde(default)]
    materials: Vec<Material>,
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cue {
    capture_id: String,
    segment_index: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketLink {
    legacy_id: String,
    relation: String,
    evidence: Cue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Material {
    title: String,
    url: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
enum Kind {
    #[serde(rename = "meeting_action")]
    Action,
    #[serde(rename = "meeting_decision")]
    Decision,
    #[serde(rename = "meeting_proposal")]
    Proposal,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Action => "meeting_action",
            Self::Decision => "meeting_decision",
            Self::Proposal => "meeting_proposal",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    kind: Kind,
    key: String,
    title: String,
    description: String,
    evidence: Cue,
    #[serde(default)]
    owner_ids: Vec<String>,
    status: Option<String>,
}

fn title_ok(title: &str) -> bool {
    clean(title, 512) && !title.chars().any(char::is_control)
}

impl AddKnowledge {
    fn validate(&self) -> Result<(), AppError> {
        let count = self.attendees.len()
            + self.projects.len()
            + self.ticket_links.len()
            + self.document_ids.len()
            + self.materials.len()
            + self.items.len()
            + self
                .items
                .iter()
                .map(|item| item.owner_ids.len())
                .sum::<usize>();
        if !(1..=100).contains(&count) || self.series_revision < 1 {
            return Err(bad(
                "expected 1 to 100 meeting records and a series revision",
            ));
        }
        let mut keys = HashSet::new();
        if self.items.iter().any(|item| {
            !meetings::key(&item.key)
                || !title_ok(&item.title)
                || !clean(&item.description, 4096)
                || !keys.insert((item.kind, &item.key))
                || (item.kind != Kind::Action && !item.owner_ids.is_empty())
                || item
                    .status
                    .as_ref()
                    .is_some_and(|status| item.kind != Kind::Proposal || !clean(status, 100))
        }) {
            return Err(bad("invalid or duplicate meeting item"));
        }
        if self.materials.iter().any(|material| {
            !title_ok(&material.title)
                || !clean(&material.url, 4096)
                || !reqwest::Url::parse(&material.url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
        }) {
            return Err(bad("invalid material reference"));
        }
        if self.ticket_links.iter().any(|link| {
            !clean(&link.legacy_id, 256)
                || !matches!(
                    link.relation.as_str(),
                    "discussed_in" | "mentioned_in" | "raised_in" | "decided_in"
                )
        }) {
            return Err(bad("invalid meeting ticket evidence"));
        }
        if self
            .ticket_links
            .iter()
            .map(|link| &link.evidence)
            .chain(self.items.iter().map(|item| &item.evidence))
            .any(|cue| !clean(&cue.capture_id, 512) || cue.segment_index < 0)
        {
            return Err(bad("invalid transcript coordinate"));
        }
        Ok(())
    }
}

pub(crate) async fn add(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    Path((series, occurrence)): Path<(String, String)>,
    actor: Actor,
    Json(input): Json<AddKnowledge>,
) -> Result<Json<Value>, AppError> {
    let reader = meetings::graph_reader(&caller, &actor)?.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    if !meetings::key(&series) || !meetings::key(&occurrence) {
        return Err(bad("invalid series or occurrence key"));
    }
    input.validate()?;
    let mut tx = meetings::begin_series_write(&db, &actor, true).await?;
    let (parent, revision, can_write): (i64, i64, bool) = sqlx::query_as(
        "select o.node_id,s.series_revision,graph.meeting_knowledge_authorized(o.account,o.node_id)
         from graph.meeting_occurrence o join graph.meeting_series s using (account,series)
         join graph.node n on (n.account,n.id) = (o.account,o.node_id)
         where o.account = public.instance_account() and o.series = $1 and o.occurrence = $2
           and $3 = any(s.readers) and n.retired_at is null",
    )
    .bind(&series)
    .bind(&occurrence)
    .bind(&reader)
    .fetch_optional(&mut *tx)
    .await
    .context("resolve writable meeting")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "meeting not found"))?;
    if !can_write {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "meeting knowledge permission required",
        ));
    }
    if revision != input.series_revision {
        return Err(AppError::Client(
            StatusCode::CONFLICT,
            "meeting series revision changed",
        ));
    }
    sqlx::query("select set_config('factory.meeting_knowledge_write','on',true)")
        .execute(&mut *tx)
        .await
        .context("authorize the meeting knowledge transaction")?;
    meetings::check_relations(
        &mut tx,
        input.ticket_links.iter().map(|link| link.relation.as_str()),
    )
    .await?;

    for id in &input.attendees {
        let person = visible_node(&mut tx, parent, "person", id).await?;
        add_edge(&mut tx, person, "attended", parent).await?;
    }
    for id in &input.projects {
        let project = visible_node(&mut tx, parent, "project", id).await?;
        add_edge(&mut tx, parent, "about", project).await?;
    }
    for id in &input.document_ids {
        let document = visible_node(&mut tx, parent, "document", id).await?;
        add_edge(&mut tx, parent, "has_material", document).await?;
    }
    let mut materials = Vec::new();
    for material in &input.materials {
        let key = format!("material:{:x}", Sha256::digest(material.url.as_bytes()));
        let document = add_record(
            &mut tx,
            parent,
            "document",
            &key,
            &material.title,
            json!({"url":material.url}),
        )
        .await?;
        add_edge(&mut tx, parent, "has_material", document).await?;
        materials.push(json!({"node_id":document.to_string(),"url":material.url}));
    }
    for link in &input.ticket_links {
        shared_cue(&mut tx, &series, &occurrence, &link.evidence).await?;
        let seq: i64 = sqlx::query_scalar(
            "select t.seq from public.tickets t join graph.ticket gt on gt.ticket_seq = t.seq
             join graph.node n on (n.account,n.id) = (gt.account,gt.node_id)
             where gt.account = public.instance_account() and t.legacy_id = $1 and n.retired_at is null",
        )
        .bind(&link.legacy_id)
        .fetch_optional(&mut *tx)
        .await
        .context("resolve meeting evidence ticket")?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "ticket not found"))?;
        sqlx::query(
            "insert into graph.meeting_ticket (series,occurrence,ticket_seq,relation,capture_id,segment_index,properties)
             values ($1,$2,$3,$4,$5,$6,'{\"source\":\"meeting_knowledge\"}') on conflict do nothing",
        )
        .bind(&series)
        .bind(&occurrence)
        .bind(seq)
        .bind(&link.relation)
        .bind(&link.evidence.capture_id)
        .bind(link.evidence.segment_index)
        .execute(&mut *tx)
        .await
        .context("add public ticket evidence")?;
    }

    let mut items = Vec::new();
    for item in &input.items {
        let (start_ms, source_cue_sha256) =
            shared_cue(&mut tx, &series, &occurrence, &item.evidence).await?;
        let mut properties = json!({
            "description":item.description,
            "source_capture_id":item.evidence.capture_id,
            "source_segment_index":item.evidence.segment_index,
            "source_cue_sha256":source_cue_sha256,
            "start_ms":start_ms,
        });
        if let Some(status) = &item.status {
            properties["status"] = json!(status);
        }
        let id = add_record(
            &mut tx,
            parent,
            item.kind.label(),
            &item.key,
            &item.title,
            properties,
        )
        .await?;
        add_edge(&mut tx, id, "recorded_in", parent).await?;
        for owner in &item.owner_ids {
            let person = visible_node(&mut tx, parent, "person", owner).await?;
            add_edge(&mut tx, id, "owned_by", person).await?;
        }
        items.push(json!({"key":item.key,"label":item.kind.label(),"node_id":id.to_string()}));
    }
    tx.commit().await.context("commit meeting knowledge")?;
    Ok(Json(json!({
        "node_id":parent.to_string(), "items":items, "materials":materials,
        "ticket_links":input.ticket_links.len(),
    })))
}

async fn shared_cue(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    cue: &Cue,
) -> Result<(i64, String), AppError> {
    sqlx::query_as(
        "select (c.segments->$4->>'start_ms')::bigint, graph.meeting_knowledge_cue_hash(c.segments->$4)
         from graph.meeting_capture c
         join graph.node n on (n.account,n.id) = (c.account,c.node_id)
         where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2
           and c.external_id = $3 and c.private_owner is null and n.retired_at is null
           and c.segments->$4 is not null",
    )
    .bind(series)
    .bind(occurrence)
    .bind(&cue.capture_id)
    .bind(cue.segment_index)
    .fetch_optional(&mut **tx)
    .await
    .context("validate a shared transcript cue")?
    .ok_or_else(|| bad("shared transcript cue not found"))
}

async fn visible_node(
    tx: &mut Transaction<'_, Postgres>,
    meeting: i64,
    kind: &str,
    id: &str,
) -> Result<i64, AppError> {
    let id: i64 = id.parse().map_err(|_| bad("invalid node ID"))?;
    sqlx::query_scalar(
        "select n.id from graph.node n where n.account = public.instance_account() and n.id = $1
         and n.kind = $2 and n.retired_at is null
         and (n.meeting_parent_id is null or n.meeting_parent_id = $3)",
    )
    .bind(id)
    .bind(kind)
    .bind(meeting)
    .fetch_optional(&mut **tx)
    .await
    .context("resolve meeting knowledge endpoint")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "no such node"))
}

async fn add_record(
    tx: &mut Transaction<'_, Postgres>,
    parent: i64,
    kind: &str,
    key: &str,
    title: &str,
    properties: Value,
) -> Result<i64, AppError> {
    let key = format!("meeting:{parent}:{key}");
    let created: Option<i64> = sqlx::query_scalar(
        "insert into graph.node (kind,key,name,properties,meeting_parent_id)
         values ($1,$2,$3,$4,$5)
         on conflict (account,kind,key) do nothing returning id",
    )
    .bind(kind)
    .bind(&key)
    .bind(title)
    .bind(&properties)
    .bind(parent)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| graph::db_error(error, "add meeting record"))?;
    if let Some(id) = created {
        return Ok(id);
    }
    sqlx::query_scalar(
        "select id from graph.node where account = public.instance_account() and kind = $1 and key = $2
          and name = $3 and properties = $4 and meeting_parent_id = $5 and retired_at is null",
    )
    .bind(kind)
    .bind(&key)
    .bind(title)
    .bind(properties)
    .bind(parent)
    .fetch_optional(&mut **tx)
    .await
    .context("read existing meeting record")?
    .ok_or(AppError::Client(
        StatusCode::CONFLICT,
        "meeting record key already exists with different content",
    ))
}

pub(crate) async fn add_edge(
    tx: &mut Transaction<'_, Postgres>,
    src: i64,
    relation: &str,
    dst: i64,
) -> Result<bool, AppError> {
    let inserted = sqlx::query(
        "insert into graph.edge (src,src_kind,rel,dst,dst_kind,state)
         select s.id,s.kind,$3,d.id,d.kind,'confirmed' from graph.node s join graph.node d using (account)
         where s.account = public.instance_account() and s.id = $1 and d.id = $2
         on conflict (account,src,rel,dst) where valid_to is null do nothing",
    )
    .bind(src)
    .bind(dst)
    .bind(relation)
    .execute(&mut **tx)
    .await
    .map_err(|error| graph::db_error(error, "add meeting link"))?;
    Ok(inserted.rows_affected() != 0)
}
