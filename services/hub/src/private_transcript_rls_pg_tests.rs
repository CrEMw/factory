use axum::{Json, extract::State};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};

use crate::{graph, migrations, tx};

async fn reader(db: &PgPool, kind: &str, id: &str) -> Transaction<'static, Postgres> {
    tx::begin(
        db,
        &tx::Actor {
            id: id.into(),
            kind: kind.into(),
            meta: None,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn private_transcript_and_graph_rls_enforce_the_reader_and_both_endpoints() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_private_rls_{}", std::process::id());
    sqlx::query(&format!("create database {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let uri = format!("{base}/{database}");
    let owner = PgPool::connect(&uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:privacy-fixture"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}');
         insert into public.tickets (project, code, summary, legacy_id) values ('demo', 'ticket', 'Ticket', 'DEMO-1');
         insert into graph.node (kind, key) values ('meeting_series', 'planning'),
           ('meeting', 'import/planning/first'), ('meeting', 'import/planning/pending'),
           ('meeting', 'manual-meeting'), ('meeting', 'legacy/manual'), ('meeting', 'old-projection-key');
         insert into graph.meeting_series (series, node_id, title, readers, properties)
           select 'planning', id, 'Planning', array['alice','bob'], '[]' from graph.node where kind = 'meeting_series';
         insert into graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, properties)
           select 'planning', requested.occurrence, n.id, 'Meeting', now(), '[]'
           from (values ('first', 'import/planning/first'), ('old', 'old-projection-key')) requested(occurrence, key)
           join graph.node n on n.kind = 'meeting' and n.key = requested.key;
         insert into graph.meeting_capture (series, occurrence, external_id, source, segments)
           values ('planning', 'first', 'shared', 'teams', '[]');
         insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index)
           select 'planning', 'first', seq, 'discussed_in', 'shared', 0 from public.tickets where code = 'ticket';
         insert into graph.rel_shape (rel, src_kind, dst_kind) values ('fixture_link', 'ticket', 'transcript');",
    ).execute(&mut *setup).await.unwrap();
    setup.commit().await.unwrap();

    let runtime = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&uri)
        .await
        .unwrap();
    let active: (bool, bool) = sqlx::query_as(
        "select row_security_active('graph.node'), row_security_active('graph.edge')",
    )
    .fetch_one(&runtime)
    .await
    .unwrap();
    assert_eq!(active, (true, true));

    let outsider = tx::Actor {
        id: "user:outside".into(),
        kind: "human".into(),
        meta: None,
    };
    let mut tx = tx::begin(&runtime, &outsider).await.unwrap();
    let meeting_keys: Vec<String> =
        sqlx::query_scalar("select key from graph.node where kind = 'meeting' order by key")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert_eq!(meeting_keys, ["legacy/manual", "manual-meeting"]);
    tx.rollback().await.unwrap();
    let (_, Json(edge)) = graph::create_edge(
        State(runtime.clone()),
        outsider,
        Json(graph::NewEdge {
            src: graph::NodeRef {
                kind: "ticket".into(),
                key: "ticket".into(),
            },
            rel: "mentioned_in".into(),
            dst: graph::NodeRef {
                kind: "meeting".into(),
                key: "legacy/manual".into(),
            },
            state: None,
            evidence: None,
            name: None,
            properties: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(edge.dst, "legacy/manual");

    let mut alice = reader(&runtime, "agent", "user:alice").await;
    let private: i64 = sqlx::query_scalar(
        "insert into graph.meeting_capture (series, occurrence, external_id, source, segments, private_owner)
         values ('planning', 'first', 'private', 'personal', '[]', 'user:alice') returning node_id",
    ).fetch_one(&mut *alice).await.unwrap();
    sqlx::raw_sql(
        "insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index)
           select 'planning', 'first', seq, 'discussed_in', 'private', 0 from public.tickets where code = 'ticket';
         insert into graph.meeting_ticket_mention (series, occurrence, capture_id, segment_index, legacy_id, relation)
           values ('planning', 'first', 'private', 0, 'DEMO-2', 'discussed_in');",
    ).execute(&mut *alice).await.unwrap();
    alice.commit().await.unwrap();
    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:privacy-fixture"))
        .await
        .unwrap();
    sqlx::query(
        "insert into graph.edge (src, src_kind, dst, dst_kind, rel)
         select g.node_id, 'ticket', $1, 'transcript', 'fixture_link' from graph.ticket g",
    )
    .bind(private)
    .execute(&mut *setup)
    .await
    .unwrap();
    setup.commit().await.unwrap();

    let mut legacy_read = runtime.begin().await.unwrap();
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *legacy_read)
        .await
        .unwrap();
    let legacy_captures: Vec<String> =
        sqlx::query_scalar("select external_id from graph.meeting_capture")
            .fetch_all(&mut *legacy_read)
            .await
            .unwrap();
    assert_eq!(legacy_captures, ["shared"]);
    let legacy_graph_counts: (i64, i64) = sqlx::query_as(
        "select (select count(*) from graph.meeting_ticket),
                (select count(*) from graph.node where kind = 'transcript')",
    )
    .fetch_one(&mut *legacy_read)
    .await
    .unwrap();
    assert_eq!(legacy_graph_counts, (1, 0));
    let legacy_journal: Vec<String> =
        sqlx::query_scalar("select field from public.ticket_change where edge_id is not null")
            .fetch_all(&mut *legacy_read)
            .await
            .unwrap();
    assert_eq!(legacy_journal, ["edge:mentioned_in"]);
    legacy_read.rollback().await.unwrap();

    let mut legacy_write = reader(&runtime, "service:hub-meetings", "hub-meetings").await;
    sqlx::raw_sql(
        "select set_config('factory.graph_owned_meeting_series', 'on', true);
         insert into graph.node (kind, key) values ('meeting_series','legacy');
         insert into graph.meeting_series (series, node_id, title, readers, properties)
           select 'legacy',id,'Legacy',array['bob'],'[]' from graph.node where (kind,key)=('meeting_series','legacy');
         insert into graph.node (kind, key) values ('meeting','import/legacy/first');
         insert into graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, properties)
           select 'legacy','first',id,'First',now(),'[]' from graph.node where (kind,key)=('meeting','import/legacy/first');",
    ).execute(&mut *legacy_write).await.unwrap();
    let legacy_node: i64 =
        sqlx::query_scalar("select node_id from graph.meeting_occurrence where series = 'legacy'")
            .fetch_one(&mut *legacy_write)
            .await
            .unwrap();
    assert!(legacy_node > 0);
    for (external_id, source) in [("personal:forbidden", "teams"), ("other", "PERSONAL")] {
        sqlx::query("savepoint shared_personal")
            .execute(&mut *legacy_write)
            .await
            .unwrap();
        let downgrade = sqlx::query(
            "insert into graph.meeting_capture (series, occurrence, external_id, source, segments)
             values ('legacy', 'first', $1, $2, '[]')",
        )
        .bind(external_id)
        .bind(source)
        .execute(&mut *legacy_write)
        .await
        .unwrap_err();
        assert_eq!(
            downgrade.as_database_error().unwrap().code().as_deref(),
            Some("23514")
        );
        sqlx::raw_sql("rollback to shared_personal; release savepoint shared_personal")
            .execute(&mut *legacy_write)
            .await
            .unwrap();
    }
    legacy_write.rollback().await.unwrap();

    let mut legacy_importer = reader(&runtime, "agent", "user:alice").await;
    sqlx::query("select set_config('factory.graph_owned_meeting_series', 'on', true)")
        .execute(&mut *legacy_importer)
        .await
        .unwrap();
    let private_visible: i64 = sqlx::query_scalar(
        "select count(*) from graph.meeting_capture where private_owner is not null",
    )
    .fetch_one(&mut *legacy_importer)
    .await
    .unwrap();
    assert_eq!(private_visible, 0);
    legacy_importer.rollback().await.unwrap();

    let mut worker = reader(&runtime, "service:hub-meetings", "hub-meetings").await;
    let renamed = sqlx::query(
        "update graph.node set name = 'Planning metadata' where kind = 'meeting_series'",
    )
    .execute(&mut *worker)
    .await
    .unwrap();
    assert_eq!(renamed.rows_affected(), 1);
    worker.commit().await.unwrap();

    for sql in [
        "delete from graph.meeting_occurrence where series = 'planning' and occurrence = 'first'",
        "delete from graph.meeting_series where series = 'planning'",
    ] {
        let mut worker = reader(&runtime, "service:hub-meetings", "hub-meetings").await;
        let error = sqlx::query(sql).execute(&mut *worker).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        worker.rollback().await.unwrap();
    }

    for (kind, user, captures, link_count) in [
        ("agent", "user:alice", vec!["private", "shared"], 1),
        ("human", "user:bob", vec!["shared"], 0),
        ("service:hub-meetings", "hub-meetings", vec!["shared"], 0),
        ("human", "user:outside", Vec::new(), 0),
    ] {
        let mut tx = reader(&runtime, kind, user).await;
        let actual: Vec<String> = sqlx::query_scalar(
            "select external_id from graph.meeting_capture order by external_id",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(actual, captures, "{user}");
        let row: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "select (select count(*) from graph.node where id = $1),
                    (select count(*) from graph.edge where dst = $1),
                    (select count(*) from graph.edge_v where dst = $1),
                    (select count(*) from graph.meeting_ticket where private_owner = 'user:alice'),
                    (select count(*) from graph.meeting_ticket_mention where capture_id = 'private')",
        ).bind(private).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(
            row,
            (link_count, link_count, link_count, link_count, link_count),
            "{user}"
        );
        let edge_journal_count: i64 = sqlx::query_scalar(
            "select count(*) from public.ticket_change where field = 'edge:fixture_link'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(edge_journal_count, link_count, "{user}");
        tx.rollback().await.unwrap();
    }

    let mut bob = reader(&runtime, "human", "user:bob").await;
    let spoof = sqlx::query(
        "insert into graph.meeting_capture (series, occurrence, external_id, source, segments, private_owner)
         values ('planning', 'first', 'spoofed', 'personal', '[]', 'user:alice')",
    ).execute(&mut *bob).await.unwrap_err();
    assert_eq!(
        spoof.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    bob.rollback().await.unwrap();

    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:privacy-fixture"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into graph.circle (id, home) values ('home', true), ('closed', false);
         insert into graph.circle_parent (child, parent) values ('closed', 'home');
         insert into graph.circle_member (circle, principal) values ('closed', 'user:alice'), ('home', 'user:bob');
         insert into graph.node_kind (kind, circle_labels, writer_circle) values ('fixture_record', array['home'], 'home');
         insert into graph.rel_shape (rel, src_kind, dst_kind, circle_labels, writer_circle)
           values ('fixture_link', 'fixture_record', 'fixture_record', array['home'], 'home');
         insert into graph.node (kind, key, circle_labels, writer_circle) values
           ('fixture_record', 'open', array['home'], 'home'), ('fixture_record', 'closed', array['closed'], 'closed');
         insert into graph.edge (rel, src, dst, src_kind, dst_kind)
           select 'fixture_link', a.id, b.id, a.kind, b.kind from graph.node a, graph.node b
           where (a.kind, a.key, b.kind, b.key) = ('fixture_record','open','fixture_record','closed');",
    ).execute(&mut *setup).await.unwrap();
    setup.commit().await.unwrap();
    for (user, nodes, edges) in [("user:alice", 2, 1), ("user:bob", 1, 0)] {
        let mut tx = reader(&runtime, "human", user).await;
        let counts: (i64, i64) = sqlx::query_as(
            "select (select count(*) from graph.node where kind = 'fixture_record'),
                    (select count(*) from graph.edge where src_kind = 'fixture_record')",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(counts, (nodes, edges), "{user}");
        tx.rollback().await.unwrap();
    }
}
