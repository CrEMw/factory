//! Migration 1051 on seeded data: references, rights and facts survive the move to one object counter.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    datalog, migrations,
    scoped_domain_pg_tests::{call, fixture_at},
};

// Everything that points at a node, by the stable scope_id, and everything the move must leave untouched.
const REFERENCES: &str = "select jsonb_build_object(
    'nodes',(select jsonb_agg(jsonb_build_array(n.scope_id,n.kind,p.scope_id,w.scope_id,to_jsonb(n)-'{id,key,meeting_parent_id,work_ticket}'::text[]) order by n.scope_id)
        from graph.node n left join graph.node p on p.id=n.meeting_parent_id left join graph.node w on w.id=n.work_ticket),
    'edges',(select jsonb_agg(jsonb_build_array(a.scope_id,b.scope_id,to_jsonb(e)-'{src,dst}'::text[]) order by e.id)
        from graph.edge e left join graph.node a on a.id=e.src left join graph.node b on b.id=e.dst),
    'events',(select jsonb_agg(jsonb_build_array(a.scope_id,b.scope_id,to_jsonb(e)-'{node_id,other_node_id}'::text[]) order by e.id)
        from graph.event e left join graph.node a on a.id=e.node_id left join graph.node b on b.id=e.other_node_id),
    'others',(select jsonb_agg(jsonb_build_array(x.source,n.scope_id,x.item) order by x.source,x.item::text) from (
        select 'ticket' source,node_id id,to_jsonb(t)-'node_id' item from graph.ticket t
        union all select 'person',node_id,to_jsonb(t)-'node_id' from graph.person t
        union all select 'series',node_id,to_jsonb(t)-'node_id' from graph.meeting_series t
        union all select 'occurrence',node_id,to_jsonb(t)-'node_id' from graph.meeting_occurrence t
        union all select 'capture',node_id,to_jsonb(t)-'node_id' from graph.meeting_capture t
        union all select 'anchor',node_id,to_jsonb(t)-'node_id' from graph.circle_node_anchor t
        union all select 'outbox',node_id,to_jsonb(t)-'node_id' from graph.handoff_outbox t
        union all select 'handoff',node_id,to_jsonb(t)-'node_id' from graph.handoff_event t
        union all select 'audit',meeting_id,to_jsonb(t)-'meeting_id' from graph.meeting_write_grant_audit t
    ) x left join graph.node n on n.id=x.id),
    'journal',(select count(*) from datalog.event),
    'constraints',(select jsonb_agg(jsonb_build_array(conrelid::regclass,conname,pg_get_constraintdef(oid),convalidated) order by conrelid::regclass::text,conname)
        from pg_constraint where connamespace='graph'::regnamespace),
    'triggers',(select jsonb_agg(jsonb_build_array(tgrelid::regclass,tgname,pg_get_triggerdef(oid),tgenabled) order by tgrelid::regclass::text,tgname)
        from pg_trigger where not tgisinternal))";

async fn facts(owner: &PgPool, name: &str) -> Value {
    sqlx::query_scalar("select coalesce(jsonb_agg(f.args order by f.id),'[]') from datalog.fact f join datalog.predicate p on p.id=f.predicate where p.name=$1")
        .bind(name)
        .fetch_one(owner)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn one_counter_numbers_every_object() -> anyhow::Result<()> {
    let (admin, database, owner, db, hub) = fixture_at("numbers", Some(1049)).await;
    sqlx::raw_sql(
        r#"begin;
         set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.node_kind(kind) values ('person'),('virtual_team'),('project'),('meeting_action') on conflict do nothing;
         insert into graph.circle values ('home',true),('team',false);
         insert into graph.circle_parent values ('team','home');
         insert into graph.circle_member(circle,principal,can_write,can_schema,agent_read,agent_write) values
            ('home','user:alice',true,true,true,true),('team','user:alice',true,false,true,true),
            ('home','user:bob',true,false,true,true);
         insert into graph.node(kind,key,circle_labels,writer_circle) values
            ('person','alice',array['home'],'home'),('project','demo',array['home'],'home'),
            ('project','other',array['team'],'team'),('meeting_series','planning',array['home'],'home');
         insert into graph.node(kind,key,circle_labels,writer_circle) values ('meeting','first',array['home'],'home');
         insert into graph.person(node_id,handle,name) select id,'alice','Alice' from graph.node where kind='person';
         insert into graph.meeting_series(series,node_id,title,readers,properties)
            select 'planning',id,'Planning',array['alice'],'[]' from graph.node where kind='meeting_series';
         insert into graph.meeting_occurrence(series,occurrence,node_id,title,starts_at,properties)
            select 'planning','first',id,'Planning',now(),'[]' from graph.node where kind='meeting';
         insert into graph.meeting_capture(series,occurrence,external_id,source,segments)
            values ('planning','first','part','teams','[{"start_ms":0,"end_ms":1,"text":"Fixture"}]');
         insert into graph.node(kind,key,meeting_parent_id,circle_labels,writer_circle)
            select 'meeting_action','meeting:'||id||':action',id,array['home'],'home' from graph.node where kind='meeting';
         insert into graph.meeting_write_grant_audit(meeting_id,person,user_id,login_id,enabled,actor,actor_kind)
            select id,'alice','alice',1,true,'fixture','seed' from graph.node where kind='meeting';
         insert into public.tickets(code,project,summary) select chr(96+i),'demo','Ticket '||i from generate_series(1,9) i;
         update graph.node set circle_labels=array['home'],writer_circle='home' where kind in ('ticket','transcript') and key<>'3';
         update graph.node set circle_labels=array['team'],writer_circle='team' where kind='ticket' and key='3';
         insert into graph.edge(src,src_kind,rel,dst,dst_kind)
            select a.node_id,'ticket','blocks',b.node_id,'ticket' from graph.ticket a join graph.ticket b on b.ticket_seq=a.ticket_seq+1;
         insert into datalog.predicate(name,places,circle_labels,writer_circle,managed) values
            ('hub_node','[{"name":"id","type":"string"}]',array['home'],'home',true),
            ('hub_status','[{"name":"ticket","type":"hub_node"},{"name":"status","type":"string"}]',array['home'],'home',true),
            ('hub_edge','[{"name":"id","type":"string"},{"name":"src","type":"hub_node"},{"name":"relation","type":"string"},{"name":"dst","type":"hub_node"}]',array['home'],'home',true);
         insert into datalog.predicate(name,places,one,circle_labels,writer_circle) values
            ('acme_owner','[{"name":"ticket","type":"hub_node"},{"name":"owner","type":"string"}]',true,array['home'],'home'),
            ('acme_topic','[{"name":"id","type":"string"}]',false,array['home'],'home'),
            ('acme_about','[{"name":"topic","type":"acme_topic"},{"name":"weight","type":"number"}]',false,array['home'],'home'),
            ('acme_mixed','[{"name":"text","type":"string"}]',false,array['home'],'home'),
            ('acme_first','[{"name":"ticket","type":"hub_node"}]',false,array['home'],'home');
         insert into datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
            select p.id,case p.name when 'acme_owner' then jsonb_build_array(r.ref,'alice')
                when 'acme_about' then jsonb_build_array(r.ref,2) else jsonb_build_array(r.ref) end,array['home'],'home','test:manual'
            from datalog.predicate p cross join (select datalog.public_id(n.scope_id) ref from graph.node n where kind='ticket' and key='2') r
            where p.name in ('acme_owner','acme_topic','acme_about','acme_mixed');
         insert into datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
            select id,'["plain text"]',array['home'],'home','test:manual' from datalog.predicate where name='acme_mixed';
         insert into datalog.clause select p.id,0,format('acme_first(X) :- hub_status(X,_), X = "%s".',
                (select datalog.public_id(scope_id) from graph.node where kind='ticket' and key='1'))
            from datalog.predicate p where p.name='acme_first';
         select datalog.reconcile_graph();
         commit;"#,
    )
    .execute(&owner)
    .await?;
    let actor = crate::tx::Actor {
        id: "user:alice".into(),
        kind: "agent".into(),
        meta: Some(json!({"claim":{"why":"object number test"}})),
    };
    let handoff = |key: &str, message: &str| {
        json!({"request_key":key,"ticket_code":"b","source_session":"from","destination_session":"to",
            "message_at":"2026-01-01T00:00:00Z","message_ref":message,"message_text":"test"})
        .as_object()
        .unwrap()
        .clone()
    };
    crate::handoffs::queue(&db, &actor, "Test", handoff("one", "first"))
        .await
        .unwrap();

    let collisions = "select count(*) from graph.node n join public.tickets t on t.seq=n.id left join graph.ticket g on g.node_id=n.id where g.ticket_seq is distinct from t.seq";
    assert!(
        sqlx::query_scalar::<_, i64>(collisions)
            .fetch_one(&owner)
            .await?
            > 5
    );
    let before: Value = sqlx::query_scalar(REFERENCES).fetch_one(&owner).await?;
    let migrator = migrations::baseline();
    let error = migrator.run(&owner).await.unwrap_err().to_string();
    assert!(
        error.contains("place 1 of acme_mixed mixes object references with other text"),
        "{error}"
    );
    assert_eq!(
        sqlx::query_scalar::<_, Value>(REFERENCES)
            .fetch_one(&owner)
            .await?,
        before
    );
    sqlx::raw_sql("begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
        delete from datalog.fact where source_key='test:manual' and args='[\"plain text\"]'; commit;")
        .execute(&owner)
        .await?;
    let before: Value = sqlx::query_scalar(REFERENCES).fetch_one(&owner).await?;
    migrator.run(&owner).await?;

    let after: Value = sqlx::query_scalar(REFERENCES).fetch_one(&owner).await?;
    for (part, value) in before.as_object().unwrap() {
        assert_eq!(&after[part], value, "{part}");
    }
    let (wrong, stale, changed): (i64, i64, i64) = sqlx::query_as(&format!(
        "select ({collisions}) + (select count(*) from graph.ticket where node_id<>ticket_seq),
            (select count(*) from graph.node where kind='meeting_action' and key<>'meeting:'||meeting_parent_id||':action'),
            datalog.reconcile_graph()"
    ))
    .fetch_one(&owner)
    .await?;
    assert_eq!((wrong, stale, changed), (0, 0, 0));
    assert_eq!(facts(&owner, "acme_owner").await, json!([[2, "alice"]]));
    assert_eq!(facts(&owner, "acme_topic").await, json!([[2]]));
    assert_eq!(facts(&owner, "acme_about").await, json!([[2, 2]]));
    assert_eq!(facts(&owner, "acme_mixed").await, json!([[2]]));

    // The stored facts, kinds and rules still load and join with the graph.
    let ask = |program: &'static str| {
        call(
            &hub,
            "alice",
            "human",
            "POST",
            datalog::READ_PATH,
            json!({"program":program}),
        )
    };
    for (program, rows) in [
        ("?- acme_first(X).", json!([[1]])),
        (
            "?- acme_owner(T,\"alice\"), hub_status(T,_), acme_topic(T), acme_about(T,_).",
            json!([[2]]),
        ),
    ] {
        let (status, result) = ask(program).await;
        assert_eq!(
            (status.as_u16(), &result["rows"]),
            (200, &rows),
            "{program} {result}"
        );
    }

    // The same source session in a new handoff is found under its new key.
    crate::handoffs::queue(&db, &actor, "Again", handoff("two", "second"))
        .await
        .unwrap();
    let sessions: i64 =
        sqlx::query_scalar("select count(*) from graph.node where kind='work_session'")
            .fetch_one(&owner)
            .await?;
    assert_eq!(sessions, 2);

    // Tickets and other objects take turns on one counter.
    let mut tx = owner.begin().await?;
    sqlx::raw_sql("set local hub.actor='fixture'; set local hub.actor_kind='seed'")
        .execute(&mut *tx)
        .await?;
    let top: i64 = sqlx::query_scalar("select max(id) from graph.node")
        .fetch_one(&mut *tx)
        .await?;
    let first: i64 = sqlx::query_scalar("insert into public.tickets(code,project,summary) values ('next','demo','Next') returning seq")
        .fetch_one(&mut *tx).await?;
    let node: i64 = sqlx::query_scalar(
        "insert into graph.node(kind,key) values ('project','next') returning id",
    )
    .fetch_one(&mut *tx)
    .await?;
    let last: i64 = sqlx::query_scalar("insert into public.tickets(code,project,summary) values ('last','demo','Last') returning seq")
        .fetch_one(&mut *tx).await?;
    assert!(top < first && first < node && node < last);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(collisions)
            .fetch_one(&mut *tx)
            .await?,
        0
    );
    tx.commit().await?;

    // Both spellings open, change and refuse the same object.
    let (hidden, hidden_edge): (String, String) = sqlx::query_as(
        "select n.scope_id::text,e.scope_id::text from graph.node n join graph.edge e on e.src=n.id and e.rel='blocks' where n.id=3",
    )
    .fetch_one(&owner)
    .await?;
    let edge: i64 = sqlx::query_scalar("select id from graph.edge where scope_id::text=$1")
        .bind(&hidden_edge)
        .fetch_one(&owner)
        .await?;
    for (who, total) in [("alice", 1), ("bob", 0)] {
        for id in ["3", hidden.as_str()] {
            let path = format!("/api/property-graph?id={id}");
            let (status, page) = call(&hub, who, "human", "GET", &path, Value::Null).await;
            assert_eq!(
                (status.as_u16(), &page["total"]),
                (200, &json!(total)),
                "{who} {page}"
            );
            if total == 1 {
                assert_eq!(page["items"][0]["id"], "3");
            }
        }
    }
    for (method, number, old, body) in [
        (
            "PATCH",
            format!("nodes/{}", 3),
            format!("nodes/{hidden}"),
            json!({"name":"Changed"}),
        ),
        (
            "PATCH",
            format!("edges/{edge}"),
            format!("edges/{hidden_edge}"),
            json!({"reason":"removed"}),
        ),
    ] {
        let path = |id: &str| format!("/api/property-graph/{id}");
        let refused = call(&hub, "bob", "human", method, &path(&number), body.clone()).await;
        assert!(refused.0.is_client_error(), "{refused:?}");
        assert_eq!(
            refused,
            call(&hub, "bob", "human", method, &path(&old), body).await
        );
    }

    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database} with (force)"))
        .execute(&admin)
        .await?;
    Ok(())
}
