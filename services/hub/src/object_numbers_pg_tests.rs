//! Migration 1051 on seeded data: references, rights and facts survive the move to one object counter.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    datalog, migrations,
    scoped_domain_pg_tests::{call, fixture_at},
};

// Everything that points at a node, by a name the move keeps, and everything the move must leave untouched.
const REFERENCES: &str = "select jsonb_build_object(
    'nodes',(select jsonb_agg(jsonb_build_array(n.name,x.kind,p.name,w.name,to_jsonb(x)-'{id,scope_id,key,meeting_parent_id,work_ticket}'::text[]) order by n.name,w.name)
        from graph.node x join public.named n using(id) left join public.named p on p.id=x.meeting_parent_id left join public.named w on w.id=x.work_ticket),
    'edges',(select jsonb_agg(jsonb_build_array(a.name,b.name,to_jsonb(e)-'{scope_id,src,dst}'::text[]) order by e.id)
        from graph.edge e left join public.named a on a.id=e.src left join public.named b on b.id=e.dst),
    'events',(select jsonb_agg(jsonb_build_array(a.name,b.name,to_jsonb(e)-'{node_id,other_node_id}'::text[]) order by e.id)
        from graph.event e left join public.named a on a.id=e.node_id left join public.named b on b.id=e.other_node_id),
    'others',(select jsonb_agg(jsonb_build_array(x.source,n.name,x.item) order by x.source,x.item::text) from (
        select 'ticket' source,node_id id,to_jsonb(t)-'node_id' item from graph.ticket t
        union all select 'person',node_id,to_jsonb(t)-'node_id' from graph.person t
        union all select 'series',node_id,to_jsonb(t)-'node_id' from graph.meeting_series t
        union all select 'occurrence',node_id,to_jsonb(t)-'node_id' from graph.meeting_occurrence t
        union all select 'capture',node_id,to_jsonb(t)-'node_id' from graph.meeting_capture t
        union all select 'anchor',node_id,to_jsonb(t)-'node_id' from graph.circle_node_anchor t
        union all select 'outbox',node_id,to_jsonb(t)-'node_id' from graph.handoff_outbox t
        union all select 'handoff',node_id,to_jsonb(t)-'node_id' from graph.handoff_event t
        union all select 'audit',meeting_id,to_jsonb(t)-'meeting_id' from graph.meeting_write_grant_audit t
    ) x left join public.named n on n.id=x.id),
    'journal',(select count(*) from datalog.event where not coalesce(starts_with(source_key,'legacy:graph:'),false)),
    'constraints',(select jsonb_agg(jsonb_build_array(conrelid::regclass,conname,pg_get_constraintdef(oid),convalidated) order by conrelid::regclass::text,conname)
        from pg_constraint where connamespace='graph'::regnamespace and pg_get_constraintdef(oid) !~ 'scope_id' and conname<>'circle_id_check'),
    'triggers',(select jsonb_agg(jsonb_build_array(tgrelid::regclass,tgname,pg_get_triggerdef(oid),tgenabled) order by tgrelid::regclass::text,tgname)
        from pg_trigger where not tgisinternal and tgname not in ('check_circle_node_collision','bind_circle_node','check_team_name','notify_people','record_comment_event','ticket_comment_log','ticket_finished','ticket_answered','ticket_repeated','ticket_due_changed')
            and not (tgrelid='graph.node'::regclass and tgname in ('check_fact_scope','check_new_fact_scope')) and pg_get_triggerdef(oid) !~ 'datalog.(mark|flush)_graph'))";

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
            ('acme_blocked','[{"name":"ticket","type":"hub_node"}]',false,array['home'],'home'),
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
         insert into datalog.clause select id,0,'acme_blocked(Y) :- hub_edge(_, X, "blocks", Y), hub_status(X, _).'
            from datalog.predicate where name='acme_blocked';
         insert into graph.node(kind,key,name,circle_labels,writer_circle) values ('virtual_team','crew','Crew Team',array['home'],'home');
         insert into graph.circle select graph.circle_node_ref(scope_id),false from graph.node where key='crew';
         insert into graph.circle_parent select graph.circle_node_ref(scope_id),'home' from graph.node where key='crew';
         insert into graph.circle_member(circle,principal) select graph.circle_node_ref(t.scope_id),'person:'||datalog.public_id(p.scope_id)
            from graph.node t,graph.node p where t.key='crew' and p.kind='person';
         insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write)
            select circle,'user:alice',true,true,true from graph.circle_node_anchor;
         insert into graph.node(kind,key,circle_labels,writer_circle)
            select 'project','crewed',array['home',circle],circle from graph.circle_node_anchor;
         insert into graph.node_kind(kind) values ('note');
         insert into graph.node_write_policy(kind) values ('note');
         insert into graph.node(kind,key,name,circle_labels,writer_circle)
            select 'note','scoped-record:'||circle||':'||encode(sha256(convert_to(array['home',circle]::text,'UTF8')),'hex')||':weekly',
                'Weekly',array['home',circle],circle from graph.circle_node_anchor;
         insert into datalog.predicate(name,places,circle_labels,writer_circle)
            select 'crew_note','[{"name":"text","type":"string"}]',array[circle],circle from graph.circle_node_anchor;
         insert into datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
            select p.id,'["old"]',p.circle_labels,p.writer_circle,'test:manual' from datalog.predicate p where name='crew_note';
         select datalog.reconcile_graph();
         create view public.named as select id,concat_ws(':',kind,coalesce(properties->>'source_ref',properties->>'request_key',
            case when kind not in ('meeting_action','note') then key end)) as name from graph.node;
         commit;"#,
    )
    .execute(&owner)
    .await?;
    let actor = crate::tx::Actor {
        id: "user:alice".into(),
        kind: "agent".into(),
        meta: Some(json!({"claim":{"why":"object number test"}})),
    };
    let handoff = |key: &str, ticket: &str, message: &str| {
        json!({"request_key":key,"ticket_code":ticket,"source_session":"from","destination_session":"to",
            "message_at":"2026-01-01T00:00:00Z","message_ref":message,"message_text":"test"})
        .as_object()
        .unwrap()
        .clone()
    };
    crate::handoffs::queue(&db, &actor, "Test", handoff("one", "b", "first"))
        .await
        .unwrap();
    // One session hands off two tickets, and one ticket takes the node number of the other.
    let (later, earlier): (String, String) = sqlx::query_as(
        "select a.code,b.code from graph.ticket x join public.tickets a on a.seq=x.ticket_seq
         join graph.ticket y on y.node_id=x.ticket_seq join public.tickets b on b.seq=y.ticket_seq limit 1",
    )
    .fetch_one(&owner)
    .await?;
    for (key, ticket) in [("chain one", &later), ("chain two", &earlier)] {
        crate::handoffs::queue(&db, &actor, "Chain", handoff(key, ticket, "first"))
            .await
            .unwrap();
    }

    let collisions = "select count(*) from graph.node n join public.tickets t on t.seq=n.id left join graph.ticket g on g.node_id=n.id where g.ticket_seq is distinct from t.seq";
    assert!(
        sqlx::query_scalar::<_, i64>(collisions)
            .fetch_one(&owner)
            .await?
            > 5
    );
    let before: Value = sqlx::query_scalar(REFERENCES).fetch_one(&owner).await?;
    let migrator = migrations::baseline();
    let circle = "select circle from graph.circle_node_anchor";
    let old: String = sqlx::query_scalar(circle).fetch_one(&owner).await?;
    migrator.run(&owner).await?;
    let crew: String = sqlx::query_scalar(circle).fetch_one(&owner).await?;
    assert!(old.len() > 25 && crew.len() < 4, "{old} {crew}");
    let before: Value = serde_json::from_str(&before.to_string().replace(&old, &crew))?;
    let leftover: i64 = sqlx::query_scalar(
        "select (select count(*) from graph.node where $1=any(circle_labels) or writer_circle=$1)
              + (select count(*) from datalog.fact where $1=any(circle_labels) or args::text like '%'||$1||'%')
              + (select count(*) from datalog.event where $1=any(circle_labels) or payload::text like '%'||$1||'%')
              + (select count(*) from graph.circle_member where circle=$1)",
    )
    .bind(&old)
    .fetch_one(&owner)
    .await?;
    assert_eq!(leftover, 0);

    let after: Value = sqlx::query_scalar(REFERENCES).fetch_one(&owner).await?;
    for (part, value) in before.as_object().unwrap() {
        assert_eq!(&after[part], value, "{part}");
    }
    let roster: bool = sqlx::query_scalar(
        "select m.principal='person:'||graph.short_id(n.id) from graph.circle_member m cross join graph.node n
         join graph.node t on graph.short_id(t.id)=m.circle and t.kind='virtual_team' where n.kind='person' and m.principal like 'person:%'",
    )
    .fetch_one(&owner)
    .await?;
    assert!(roster);
    let (wrong, stale): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select ({collisions}) + (select count(*) from graph.ticket where node_id<>ticket_seq),
            (select count(*) from graph.node where kind='meeting_action' and key<>'meeting:'||meeting_parent_id||':action')"
    )))
    .fetch_one(&owner)
    .await?;
    assert_eq!((wrong, stale), (0, 0));
    assert_eq!(facts(&owner, "acme_owner").await, json!([["2", "alice"]]));
    assert_eq!(facts(&owner, "acme_topic").await, json!([["2"]]));
    assert_eq!(facts(&owner, "acme_about").await, json!([["2", 2]]));
    assert_eq!(
        facts(&owner, "acme_mixed").await,
        json!([["2"], ["plain text"]])
    );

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
        ("?- acme_first(X).", json!([["1"]])),
        (
            "?- acme_owner(T,\"alice\"), hub_status(T,_), acme_topic(T), acme_about(T,_).",
            json!([["2"]]),
        ),
    ] {
        let (status, result) = ask(program).await;
        assert_eq!(
            (status.as_u16(), &result["rows"]),
            (200, &rows),
            "{program} {result}"
        );
    }

    // A retried record keeps its identity, and only a policy admin renames a team.
    let record = json!({"label":"note","key":"weekly","name":"Weekly","circle_labels":["home",crew],"writer_circle":crew});
    let (status, retried) = call(
        &hub,
        "alice",
        "agent",
        "POST",
        "/api/property-graph/nodes",
        record,
    )
    .await;
    assert!(status.is_success(), "{retried}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from graph.node where kind='note'")
            .fetch_one(&owner)
            .await?,
        1
    );
    let renamed = call(
        &hub,
        "alice",
        "human",
        "PATCH",
        &format!(
            "/api/property-graph/nodes/{}",
            sqlx::query_scalar::<_, i64>("select node_id from graph.circle_node_anchor")
                .fetch_one(&owner)
                .await?
        ),
        json!({"name":"Other Team"}),
    )
    .await;
    assert_eq!(renamed.0.as_u16(), 403, "{renamed:?}");

    // A circle is named by its ID or by the name of its team.
    for name in [crew.as_str(), "Crew Team"] {
        let program = format!(r#"crew_note("{name}")@"{name}". ?- crew_note(X)."#);
        let (status, result) = call(
            &hub,
            "alice",
            "agent",
            "POST",
            datalog::WRITE_PATH,
            json!({"program":program}),
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{result}");
        assert_eq!(result["private"], 0, "{result}");
    }
    let notes = ask("?- crew_note(X).").await.1;
    assert_eq!(notes["rows"].as_array().unwrap().len(), 3, "{notes}");

    // A link has no ID. Its relation reads as a predicate, and a stored rule over links still works.
    let (_, links) = ask("?- blocks(X,Y).").await;
    let (_, edges) = ask("?- hub_edge(X,\"blocks\",Y).").await;
    assert_eq!(links["rows"], edges["rows"], "{links}");
    let total = links["rows"].as_array().unwrap().len();
    assert!(total > 0, "{links}");
    let (_, blocked) = ask("?- acme_blocked(Y).").await;
    assert_eq!(
        blocked["rows"].as_array().unwrap().len(),
        total,
        "{blocked}"
    );

    // The same source session in a new handoff is found under its new key.
    crate::handoffs::queue(&db, &actor, "Again", handoff("two", "b", "second"))
        .await
        .unwrap();
    let sessions: i64 =
        sqlx::query_scalar("select count(*) from graph.node where kind='work_session'")
            .fetch_one(&owner)
            .await?;
    assert_eq!(sessions, 6);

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

    // The counter passes over the name of an ordinary circle.
    sqlx::raw_sql("insert into graph.circle values ('a00',false); insert into graph.circle_parent values ('a00','home'); select setval('public.tickets_seq_seq',10239)")
        .execute(&owner)
        .await?;
    let next: i64 = sqlx::query_scalar("select graph.next_node_id()")
        .fetch_one(&owner)
        .await?;
    assert_eq!(next, 10241);

    // A hidden object is refused like a missing one, and a UUID is not an ID.
    for (who, total) in [("alice", 1), ("bob", 0)] {
        let (status, page) = call(
            &hub,
            who,
            "human",
            "GET",
            "/api/property-graph?id=3",
            Value::Null,
        )
        .await;
        assert_eq!(
            (status.as_u16(), &page["total"]),
            (200, &json!(total)),
            "{who} {page}"
        );
    }
    let edge: i64 = sqlx::query_scalar("select id from graph.edge where rel='blocks' and src=3")
        .fetch_one(&owner)
        .await?;
    for (kind, id, body) in [
        ("nodes", 3, json!({"name":"Changed"})),
        ("edges", edge, json!({"reason":"removed"})),
    ] {
        let patch = |id: String, body| {
            let path = format!("/api/property-graph/{kind}/{id}");
            let hub = &hub;
            async move { call(hub, "bob", "human", "PATCH", &path, body).await }
        };
        let refused = patch(id.to_string(), body.clone()).await;
        assert_eq!(refused.0.as_u16(), 404, "{refused:?}");
        assert_eq!(refused, patch("999999".into(), body.clone()).await);
        let uuid = patch("a5533300-0000-4000-8000-000000000003".into(), body).await;
        assert_eq!(uuid.0.as_u16(), 400, "{uuid:?}");
    }

    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await?;
    Ok(())
}
