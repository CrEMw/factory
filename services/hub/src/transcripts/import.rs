use anyhow::Context;
use serde::Serialize;
use serde_json::Value;
use sqlx::{Postgres, Transaction, types::Json as DbJson};

use crate::{AppError, bad};

use super::{Capture, MAX_CAPTURES, SOURCE, TicketLinkInput, group_key};

pub(crate) struct SharedImport {
    pub unmatched_tickets: Vec<UnmatchedTicket>,
    pub source_text_changed: bool,
}

pub(crate) async fn import_shared(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    parts: &[Capture],
    removed: &[String],
    links: &[TicketLinkInput],
) -> Result<SharedImport, AppError> {
    // Keep evidence for unchanged cues and embeddings for unchanged source text.
    let group_key = group_key();
    let equivalent_source = SOURCE.equivalent_source;
    let equivalent_speaker = SOURCE.equivalent_speaker;
    let (retained_mentions, retained_links, retained_parts, source_text_changed): (Value, Value, Value, bool) =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "with prior as materialized (\
            select c.external_id,({group_key}) is not null as grouped,c.segments,c.properties,c.embedding, \
              f.segments as fresh_segments,f.properties as fresh_properties \
            from graph.meeting_capture c \
            join jsonb_to_recordset($3) f(external_id text,source text,segments jsonb,properties jsonb) \
              on f.external_id = c.external_id \
              and (f.source = c.source or ({equivalent_source})) \
            where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2 and c.private_owner is null\
         ), compared_parts as materialized (\
            select p.external_id,coalesce(cues.unchanged,array[]::boolean[]) as unchanged, \
              coalesce(cues.same_text,true) as same_text,coalesce(cues.embeddings,'{{}}') as embeddings \
            from prior p cross join lateral (\
              select array_agg(coalesce(\
                case when p.grouped then \
                  (a.segment - array['properties','embedding','speaker']) = \
                  (b.segment - array['properties','embedding','speaker']) and ({equivalent_speaker}) \
                else (a.segment - array['properties','embedding']) = (b.segment - array['properties','embedding']) end, \
                false) order by idx) as unchanged, \
                bool_and(coalesce(a.segment->>'text' = b.segment->>'text',false)) as same_text, \
                jsonb_object_agg(idx - 1,a.segment->'embedding') filter (\
                  where a.segment->>'text' = b.segment->>'text' and jsonb_typeof(a.segment->'embedding') = 'array' \
                    and not (b.segment ? 'embedding')) as embeddings \
              from jsonb_array_elements(p.segments) with ordinality a(segment,idx) \
              full join jsonb_array_elements(p.fresh_segments) with ordinality b(segment,idx) using (idx)\
            ) cues\
         ) \
         select coalesce((select jsonb_agg(jsonb_build_object(\
            'legacy_id',m.legacy_id,'relation',m.relation,'capture_id',m.capture_id,\
            'segment_index',m.segment_index,'ticket_seq',m.ticket_seq)) \
            from graph.meeting_ticket_mention m join compared_parts cues on cues.external_id = m.capture_id \
            where m.account = public.instance_account() and m.series = $1 and m.occurrence = $2 \
              and cues.unchanged[m.segment_index + 1]), '[]'), \
         coalesce((select jsonb_agg(jsonb_build_object(\
            'ticket_seq',t.ticket_seq,'relation',t.relation,'capture_id',t.capture_id,\
            'segment_index',t.segment_index,'name',t.name,'properties',t.properties)) \
            from graph.meeting_ticket t join compared_parts cues on cues.external_id = t.capture_id \
            join prior p on p.external_id = t.capture_id \
            where t.account = public.instance_account() and t.series = $1 and t.occurrence = $2 \
              and (p.grouped or t.properties->>'source' = 'meeting_knowledge') \
              and t.private_owner is null and cues.unchanged[t.segment_index + 1]), '[]'), \
         coalesce((select jsonb_agg(jsonb_build_object(\
            'external_id',p.external_id,'embedding',case when cues.same_text then p.embedding end,\
            'cue_embeddings',cues.embeddings,'properties',coalesce((\
            select jsonb_agg(old.property order by old.idx) from jsonb_array_elements(p.properties) \
              with ordinality as old(property,idx) \
            where p.grouped and old.property->>'key' in ('capture_started_at','capture_ended_at','capture_created_at', \
              'content_correlation_id',$4::text) \
              and not exists (select from jsonb_array_elements(p.fresh_properties) f(property) \
                where f.property->>'key' = old.property->>'key') \
              and (old.property->>'key' <> $4 or true = all(cues.unchanged))\
            ), '[]'))) from prior p join compared_parts cues using (external_id)), '[]'), \
         exists (select from jsonb_to_recordset($3) f(external_id text) \
           left join compared_parts cues using (external_id) where cues.same_text is distinct from true) \
         or exists (select from graph.meeting_capture c where c.account = public.instance_account() \
           and c.series = $1 and c.occurrence = $2 and c.private_owner is null and c.external_id = any($5))",
    )))
    .bind(series)
    .bind(occurrence)
    .bind(DbJson(parts))
    .bind(SOURCE.content_hash)
    .bind(removed)
    .fetch_one(&mut **tx)
    .await
    .context("keep meeting ticket evidence and part provenance")?;
    // A provider can stop returning older captures. Replace evidence only for supplied captures and explicit tombstones.
    let touched: Vec<_> = parts
        .iter()
        .map(|capture| capture.external_id.as_str())
        .chain(removed.iter().map(String::as_str))
        .collect();
    sqlx::query("delete from graph.meeting_capture where account = public.instance_account() and series = $1 and occurrence = $2 and private_owner is null and external_id = any($3)")
        .bind(series).bind(occurrence).bind(&touched).execute(&mut **tx).await.context("reconcile meeting captures")?;
    sqlx::query(
        "insert into graph.meeting_capture (series, occurrence, external_id, source, segments, properties, embedding) \
         select $1,$2,c.external_id,c.source, \
           case when p.cue_embeddings is null or p.cue_embeddings = '{}' then c.segments else (\
             select jsonb_agg(case when p.cue_embeddings ? ((s.idx - 1)::text) then \
               s.segment || jsonb_build_object('embedding',p.cue_embeddings->((s.idx - 1)::text)) \
               else s.segment end order by s.idx) \
             from jsonb_array_elements(c.segments) with ordinality as s(segment,idx)\
           ) end, coalesce(p.properties,'[]') || c.properties,coalesce(c.embedding,p.embedding) \
         from jsonb_to_recordset($3) c(external_id text, source text, segments jsonb, properties jsonb, embedding real[]) \
         left join jsonb_to_recordset($4) p(external_id text, properties jsonb, embedding real[], cue_embeddings jsonb) using (external_id)",
    )
    .bind(series).bind(occurrence).bind(DbJson(parts)).bind(DbJson(retained_parts))
    .execute(&mut **tx).await.context("save meeting captures")?;
    let captures: i64 = sqlx::query_scalar(
        "select count(*) from graph.meeting_capture where account = public.instance_account() and series = $1 and occurrence = $2 and private_owner is null",
    )
    .bind(series)
    .bind(occurrence)
    .fetch_one(&mut **tx)
    .await
    .context("count retained meeting captures")?;
    if captures > MAX_CAPTURES {
        return Err(bad("too many retained captures"));
    }
    sqlx::query(
        "insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index, name, properties) \
         select $1,$2,t.ticket_seq,t.relation,t.capture_id,t.segment_index,t.name,t.properties \
         from jsonb_to_recordset($3) t(ticket_seq bigint,relation text,capture_id text,segment_index integer,name text,properties jsonb)",
    )
    .bind(series).bind(occurrence).bind(DbJson(retained_links))
    .execute(&mut **tx).await.context("restore matched transcript ticket evidence")?;
    sqlx::query(
        "with links as (\
             select l.*, t.seq from jsonb_to_recordset($3) l(legacy_id text, relation text, capture_id text, segment_index integer) \
             left join public.tickets t on t.legacy_id = l.legacy_id\
         ), carried as (\
             select r.legacy_id,r.relation,r.capture_id,r.segment_index,coalesce(l.seq,r.ticket_seq) as ticket_seq \
             from jsonb_to_recordset($4) r(legacy_id text, relation text, capture_id text, segment_index integer, ticket_seq bigint) \
             left join links l using (legacy_id,relation,capture_id,segment_index)\
         ), matched as (\
             insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index) \
             select $1,$2,seq,relation,capture_id,segment_index from links where seq is not null \
             union all \
             select $1,$2,ticket_seq,relation,capture_id,segment_index from carried where ticket_seq is not null \
             on conflict do nothing\
         ) \
         insert into graph.meeting_ticket_mention (series, occurrence, legacy_id, relation, capture_id, segment_index, ticket_seq) \
         select $1,$2,l.legacy_id,l.relation,l.capture_id,l.segment_index,null::bigint from links l \
         where l.seq is null and not exists (select 1 from carried r where \
             (l.legacy_id,l.relation,l.capture_id,l.segment_index) = (r.legacy_id,r.relation,r.capture_id,r.segment_index)) \
         union all \
         select $1,$2,legacy_id,relation,capture_id,segment_index,ticket_seq from carried \
         on conflict do nothing",
    )
    .bind(series).bind(occurrence).bind(DbJson(links)).bind(DbJson(retained_mentions))
    .execute(&mut **tx).await.context("save meeting ticket links")?;
    Ok(SharedImport {
        unmatched_tickets: unmatched_tickets(tx, series, occurrence, None, false).await?,
        source_text_changed,
    })
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct UnmatchedTicket {
    legacy_id: String,
    relation: String,
    capture_id: String,
    segment_index: i32,
    start_ms: i64,
}

pub(crate) async fn unmatched_tickets(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    capture_id: Option<&str>,
    include_private: bool,
) -> Result<Vec<UnmatchedTicket>, AppError> {
    sqlx::query_as(
        "select m.legacy_id,m.relation,m.capture_id,m.segment_index,(c.segments->m.segment_index->>'start_ms')::bigint start_ms \
         from graph.meeting_ticket_mention m join graph.meeting_capture c \
           on (c.account,c.series,c.occurrence,c.external_id) = (m.account,m.series,m.occurrence,m.capture_id) \
         where m.account = public.instance_account() and m.series = $1 and m.occurrence = $2 and m.ticket_seq is null \
           and ($3::text is null or m.capture_id = $3) and ($4 or c.private_owner is null) \
         order by m.capture_id,m.segment_index,m.legacy_id,m.relation",
    )
    .bind(series)
    .bind(occurrence)
    .bind(capture_id)
    .bind(include_private)
    .fetch_all(&mut **tx)
    .await
    .context("read unmatched meeting ticket mentions")
    .map_err(Into::into)
}
