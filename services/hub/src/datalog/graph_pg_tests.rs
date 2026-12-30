//! The predicates of the graph for each actor, and the committed owner seed.

use serde_json::Value;

use super::program;

#[tokio::test]
#[ignore = "needs the Aspire Hub PostgreSQL test database"]
async fn each_reader_sees_their_tickets_and_links() -> anyhow::Result<()> {
    let (admin, database, owner, db, hub) =
        crate::scoped_domain_pg_tests::fixture("predicates").await;
    sqlx::raw_sql(
        "begin;
         set local hub.actor='fixture';
         set local hub.actor_kind='seed';
         insert into public.tickets(code,project,summary,status) values
            ('a','demo','Design','doing'), ('b','demo','Build','open'),
            ('c','demo','Review','open'), ('d','demo','Unclassified','open');
         insert into graph.circle values ('home',true),('team',false);
         insert into graph.circle_parent values ('team','home');
         insert into graph.circle_ontology(circle,namespace) values ('home','factory');
         insert into graph.circle_member(circle,principal,can_write,can_schema) values
            ('home','user:alice',true,true), ('team','user:alice',true,false),
            ('home','user:bob',false,false),('home','user:carol',true,false);
         update graph.node n set circle_labels=array[m.scope], writer_circle=m.scope
         from graph.ticket g join public.tickets t on t.seq=g.ticket_seq
         join (values ('a','home'),('b','home'),('c','team')) m(code,scope) using(code)
         where n.id=g.node_id;
         insert into graph.edge(src,src_kind,rel,dst,dst_kind,state)
         select a.node_id,'ticket','blocks',b.node_id,'ticket',m.state
         from (values ('a','b','confirmed'),('b','c','confirmed'),('a','c','proposed')) m(src,dst,state)
         join public.tickets ta on ta.code=m.src join graph.ticket a on a.ticket_seq=ta.seq
         join public.tickets tb on tb.code=m.dst join graph.ticket b on b.ticket_seq=tb.seq;
         commit;",
    )
    .execute(&owner)
    .await?;

    let mut tx = owner.begin().await?;
    sqlx::raw_sql(
        "set transaction isolation level repeatable read;
         set local search_path=pg_catalog,datalog,pg_temp;
         set local hub.actor='fixture'; set local hub.actor_kind='seed';
         set constraints all immediate;",
    )
    .execute(&mut *tx)
    .await?;
    program::declare_graph(&mut tx).await?;
    sqlx::raw_sql(
        "set local jit=off;
         insert into graph.node_kind(kind,circle_labels,writer_circle) values
            ('flight_ticket',array['team'],'team'), ('task',array['team'],'team'),
            ('ask_datalog',array['home'],'home');
         insert into graph.node(kind,key,circle_labels,writer_circle) values
            ('flight_ticket','first',array['team'],'team');",
    )
    .execute(&mut *tx)
    .await?;
    for (actor, paths) in [("user:alice", 3), ("user:bob", 1)] {
        sqlx::raw_sql("set local role hub; set local hub.actor_kind='human';")
            .execute(&mut *tx)
            .await?;
        sqlx::query("select set_config('hub.actor',$1,true)")
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        let vocab = program::catalog(&mut tx).await?;
        super::schema::build(vocab.clone()).unwrap();
        assert!(vocab.get("ask_datalog").is_none());
        let tickets = program::ask(&mut tx, &vocab, "?- ticket(T).", 100, None)
            .await
            .unwrap();
        let kind = program::ask(&mut tx, &vocab, r#"?- hub_kind(T,"ticket")."#, 100, None)
            .await
            .unwrap();
        assert_eq!(tickets, kind);
        assert_eq!(
            tickets["rows"].as_array().unwrap().len(),
            if actor == "user:alice" { 3 } else { 2 }
        );
        assert!(dl::parse_check(r#"ticket("fake")."#, &vocab).is_err());
        let sample = program::ask(&mut tx, &vocab, "?- flight_ticket(X).", 100, None).await;
        if actor == "user:alice" {
            assert_eq!(sample.unwrap()["rows"].as_array().unwrap().len(), 1);
            let empty = program::ask(&mut tx, &vocab, "?- task(X).", 100, None)
                .await
                .unwrap();
            assert_eq!(empty["rows"], serde_json::json!([]));
        } else {
            assert!(sample.is_err());
            assert!(vocab.get("task").is_none());
        }
        let result = program::ask(&mut tx, &vocab, "?- hub_precedes(X,Y).", 100, None)
            .await
            .unwrap();
        assert_eq!(result["rows"].as_array().unwrap().len(), paths);
        assert!(dl::parse_check(r#"hub_kind("fake","ticket")."#, &vocab).is_err());
    }
    sqlx::raw_sql(
        "reset role; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.circle_member(circle,principal,agent_read) values ('team','user:child',true);
         set local role hub; set local hub.actor='user:child'; set local hub.actor_kind='agent';
         set local jit=off; set local statement_timeout='5s';",
    ).execute(&mut *tx).await?;
    let child = program::catalog(&mut tx).await?;
    let direct = program::ask(&mut tx, &child, "?- hub_member(U,C).", 100, None)
        .await
        .unwrap();
    assert_eq!(direct["rows"], serde_json::json!([["user:child", "team"]]));
    let inherited = program::ask(&mut tx, &child, r#"?- hub_belongs(U,"home")."#, 100, None)
        .await
        .unwrap();
    assert_eq!(inherited["rows"], serde_json::json!([["user:child"]]));
    sqlx::raw_sql(
        "reset role; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         update public.tickets set status='doing' where code='b';
         set local role hub; set local hub.actor='user:alice'; set local hub.actor_kind='human';",
    )
    .execute(&mut *tx)
    .await?;
    let vocab = program::catalog(&mut tx).await?;
    let live = program::ask(&mut tx, &vocab, "?- hub_status(X,Y).", 100, None)
        .await
        .unwrap();
    let rows = live["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.iter().filter(|row| row[1] == "doing").count(), 2);
    sqlx::raw_sql("reset role; set local hub.actor='fixture'; set local hub.actor_kind='seed';")
        .execute(&mut *tx)
        .await?;
    tx.rollback().await?;
    // Exercise the real seed hook and committed journal through the authenticated reader.
    let seeds = crate::seed::Seeds {
        datalog: Some(r#"{"graph":"classified"}"#.into()),
        ..Default::default()
    };
    sqlx::query("update graph.circle_member set agent_read=true, agent_write=true where principal='user:alice'")
        .execute(&owner)
        .await?;
    let mut previous = None;
    for _ in 0..2 {
        crate::seed::apply_domain(&owner, &seeds).await?;
        let cursor: (i64, i64) = sqlx::query_as("select count(*),max(id) from datalog.event")
            .fetch_one(&owner)
            .await?;
        assert_eq!(previous.get_or_insert(cursor), &cursor);
        let (status,result)=crate::scoped_domain_pg_tests::call(&hub,"alice","agent","POST",super::READ_PATH,
           serde_json::json!({"program":"root(X) :- hub_status(X,_), not hub_precedes(_,X). ?- root(X)."})).await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["rows"].as_array().unwrap().len(), 1);
    }
    // A committed source change reaches the authenticated reader without re-seeding.
    let before = previous.unwrap().0;
    let (_, result) = crate::scoped_domain_pg_tests::call(
        &hub,
        "alice",
        "agent",
        "POST",
        super::PATH,
        serde_json::json!({"operation":"query","request":{"query":"{ changeCursor }"}}),
    )
    .await;
    let cursor = result["data"]["changeCursor"].clone();
    for _ in 0..2 {
        sqlx::raw_sql(
            "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
             update public.tickets set status='doing' where code='b';
             commit;",
        )
        .execute(&owner)
        .await?;
        let (status, result) = crate::scoped_domain_pg_tests::call(
            &hub,
            "alice",
            "agent",
            "POST",
            super::READ_PATH,
            serde_json::json!({"program":r#"?- hub_status(X,"doing")."#}),
        )
        .await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["rows"].as_array().unwrap().len(), 2);
        let count: i64 = sqlx::query_scalar("select count(*) from datalog.event")
            .fetch_one(&owner)
            .await?;
        // The journal of facts has only the facts of people.
        assert_eq!(count, before);
    }
    // The change wakes a reader of a rule over tickets or links, once for all objects.
    let event = super::pg_tests::first_change(&hub, "alice", "hub_wsjf", &cursor).await;
    let change = &event["data"]["changes"];
    assert_eq!(
        (&change["predicate"], &change["op"]),
        (&Value::Null, &serde_json::json!("change")),
        "{event}"
    );
    // A verified delivery edge is still immutable when the operator classifies it.
    sqlx::raw_sql(r#"begin;
        set local hub.actor='seed:delivery'; set local hub.actor_kind='seed';
        insert into graph.node(kind,key) values ('pull_request','sample-pr'),('repository','sample-repo');
        insert into graph.edge(src,src_kind,rel,dst,dst_kind,state)
           select a.id,a.kind,'in_repository',b.id,b.kind,'confirmed'
           from graph.node a,graph.node b where a.key='sample-pr' and b.key='sample-repo';
        select set_config('fixture.delivery',jsonb_build_object(
            'classifyNodes',(select jsonb_agg(jsonb_build_object('recordId',id::text,'circleLabels',array['team'],'writerCircle','team'))
                 from graph.node where key in ('sample-pr','sample-repo')),
            'classifyEdges',(select jsonb_agg(jsonb_build_object('recordId',id::text,'circleLabels',array['home','team'],'writerCircle','team'))
                 from graph.edge where rel='in_repository'))::text,true);
        set local role hub;
        set local hub.actor='user:operator'; set local hub.actor_kind='agent';
        set local hub.actor_meta='{"claim":{"why":"classify delivery fixture"}}';
        select graph.apply_circle_policy(0,'fixture-delivery',current_setting('fixture.delivery')::jsonb);
        reset role;
        do $$ begin
            if not exists(select from graph.edge where rel='in_repository' and writer_circle='team') then
                raise exception 'missing classified edge';
            end if;
            begin
                update graph.edge set name='forged' where rel='in_repository';
                raise exception 'delivery evidence changed';
            exception when sqlstate 'GRDEL' then null;
            end;
        end $$;
        rollback;"#).execute(&owner).await?;
    let mut tx = owner.begin().await?;
    sqlx::raw_sql("set local role hub; set local hub.actor='user:alice'; set local hub.actor_kind='agent';set local jit=off;set local statement_timeout='5s';set local search_path=pg_catalog,datalog,pg_temp")
        .execute(&mut *tx).await?;
    let vocab = program::catalog(&mut tx).await?;
    let live = program::ask(&mut tx, &vocab, "?- hub_status(X,Y).", 100, None)
        .await
        .unwrap();
    assert_eq!(live["rows"].as_array().unwrap().len(), 3);
    let mine = program::ask(
        &mut tx,
        &vocab,
        "mine(T) :- hub_belongs(_,C), ticket(T)@C. ?- mine(T).",
        100,
        None,
    )
    .await
    .unwrap();
    assert_eq!(mine["rows"].as_array().unwrap().len(), 3);
    tx.commit().await?;
    check_plan(&hub, &db, &owner).await?;
    for (user, total) in [("alice", 3), ("bob", 2)] {
        let (status, result) = crate::scoped_domain_pg_tests::call(
            &hub,
            user,
            "human",
            "POST",
            super::PATH,
            serde_json::json!({"operation":"query","request":{"query":"{ticket{id}}"}}),
        )
        .await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(
            result["data"]["ticket"]
                .as_array()
                .expect("ticket list")
                .len(),
            total
        );
        for path in [
            "/api/ticket-page",
            "/api/ticket-stats",
            "/api/projects",
            "/api/people",
            "/api/components",
        ] {
            let (status, result) = crate::scoped_domain_pg_tests::call(
                &hub,
                user,
                "human",
                "GET",
                path,
                serde_json::Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{path} {result}");
            if path == "/api/ticket-page" {
                assert_eq!(result["total"], total, "{user}");
            }
        }
    }
    for _ in 0..2 {
        let (status,result) = crate::scoped_domain_pg_tests::call(
            &hub, "alice", "agent", "POST", super::WRITE_PATH,
            serde_json::json!({"program":super::pg_tests::shared("home", r#"decl note(key:string). note("new")."#)}),
        ).await;
        assert_eq!(status, 200, "{result}");
    }
    for (program, ok) in [
        (r#"ticket("fake")@"home"."#, false),
        (
            r#"ticket(T)@"home". hub_title(T,"x"). hub_project(T,"demo")."#,
            true,
        ),
        (r#"work(X)@"home" :- ticket(X)."#, true),
        // A circle can use the name of a relation for its own predicate.
        (
            r#"decl about(topic: string, weight: number)@"home". about("x",1)."#,
            true,
        ),
    ] {
        let (status, result) = crate::scoped_domain_pg_tests::call(
            &hub,
            "alice",
            "agent",
            "POST",
            super::WRITE_PATH,
            serde_json::json!({"program":program}),
        )
        .await;
        assert_eq!(status.is_success(), ok, "{result}");
        assert!(status.as_u16() < 500, "{result}");
    }
    let (status, result) = crate::scoped_domain_pg_tests::call(
        &hub,
        "alice",
        "agent",
        "POST",
        super::READ_PATH,
        serde_json::json!({"program":"?- factory_work(X)."}),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["rows"].as_array().unwrap().len(), 4);
    let (status, result) = crate::scoped_domain_pg_tests::call(
        &hub,"alice","agent","POST",super::PATH,
        serde_json::json!({"operation":"query","request":{"query":"{ changeCursor factoryNote { id } }"}})
    ).await;
    assert_eq!(status, 200, "{result}");
    assert!(result["data"]["changeCursor"].is_string(), "{result}");
    assert_eq!(
        result["data"]["factoryNote"],
        serde_json::json!([{"id":"new"}])
    );
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {database}")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs Aspire PostgreSQL"]
async fn tickets_and_links_are_written_as_facts() -> anyhow::Result<()> {
    use crate::scoped_domain_pg_tests::{call, fixture};
    use serde_json::json;
    let (admin, database, owner, db, hub) = fixture("objects").await;
    sqlx::raw_sql("begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
        insert into graph.circle values ('home',true),('team',false);
        insert into graph.circle_parent values ('team','home');
        insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write) values
          ('home','user:alice',true,true,true),('team','user:alice',true,true,true),
          ('home','user:bob',true,true,true),('home','user:carol',false,true,false),('team','user:dave',true,true,true);
        insert into graph.circle_ontology(circle,namespace) values ('home','home');
        update graph.circle_member set can_schema=true where (circle,principal)=('home','user:alice');
        commit;").execute(&owner).await?;
    let mut tx = owner.begin().await?;
    sqlx::raw_sql("set local hub.actor='fixture';set local hub.actor_kind='seed'")
        .execute(&mut *tx)
        .await?;
    program::declare_graph(&mut tx).await?;
    tx.commit().await?;
    let send = |who, path, program: &str| {
        call(&hub, who, "agent", "POST", path, json!({"program":program}))
    };
    let write = |who, program: &str| send(who, super::WRITE_PATH, program);
    let read = |who, program: &str| send(who, super::READ_PATH, program);
    let (status, made) = write(
        "alice",
        r#"ticket(T)@"home". hub_title(T,"Fix login"). hub_project(T,"demo"). hub_tag(T,"bug").
           ticket(S)@"team". hub_title(S,"Part"). hub_project(S,"demo"). hub_body(S,"Steps"). hub_status(S,"doing").
           ticket(E)@"home". hub_title(E,"End"). hub_project(E,"demo"). hub_effort(E,3). hub_delay(E,5,3,1).
           blocks(T,S). blocks(S,E).
           ?- blocks(T,S), blocks(S,E), hub_title(T,X), ticket(S)@C, hub_status(E,Y)."#,
    )
    .await;
    assert_eq!(status, 200, "{made}");
    assert_eq!(made["private"], 0, "{made}");
    assert_eq!(made["rows"].as_array().map(Vec::len), Some(1), "{made}");
    let value = |name: &str| {
        let columns = made["columns"].as_array().unwrap();
        let column = columns.iter().position(|c| c == name).unwrap();
        made["rows"][0][column].as_str().unwrap().to_owned()
    };
    assert_eq!(
        (value("X"), value("C"), value("Y")),
        ("Fix login".into(), "team".into(), "open".into())
    );
    let (t, s, e) = (value("T"), value("S"), value("E"));
    assert_eq!(
        read(
            "alice",
            &format!(r#"?- blocks("{t}","{s}"), hub_title("{t}",X)."#)
        )
        .await
        .1["rows"],
        json!([["Fix login"]])
    );
    assert_eq!(
        read(
            "alice",
            r#"?- hub_project(T,"demo"), hub_status(T,"doing"), hub_title(T,X)."#
        )
        .await
        .1["rows"],
        json!([[s, "Part"]])
    );
    let score = format!(r#"?- hub_wsjf("{e}",W)."#);
    assert_eq!(read("alice", &score).await.1["rows"], json!([[300]]));
    // A planner has already scheduled the ticket. An effort change is not a reschedule.
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into plan.ticket_estimate
             (ticket_seq, effort_sp, aggressive_hd, safe_hd, remaining_hd, start_not_before)
         select seq, 3, 2, 4, 1, date '2030-01-02' from public.tickets where summary='End';
         commit;",
    )
    .execute(&owner)
    .await?;
    for _ in 0..2 {
        let (status, result) = write(
            "alice",
            &format!(r#"hub_effort("{e}",5). hub_delay("{e}",8,3,2). {score}"#),
        )
        .await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["rows"], json!([[260]]));
    }
    for (who, change, expected) in [
        ("carol", format!(r#"hub_effort("{e}",8)."#), 403),
        ("bob", format!(r#"hub_delay("{s}",1,1,1)."#), 404),
        ("alice", format!(r#"hub_effort("{e}",2.5)."#), 400),
        ("alice", format!(r#"hub_delay("{e}",4,1,1)."#), 400),
        ("alice", format!(r#"hub_delay("{e}",1,1)."#), 400),
        (
            "alice",
            format!(r#"hub_effort("{e}",1). hub_effort("{e}",2)."#),
            400,
        ),
        ("alice", format!(r#"retract hub_effort("{e}",5)."#), 400),
        (
            "alice",
            format!(r#"hub_effort("{e}",8). ?- unknown_predicate(X)."#),
            400,
        ),
    ] {
        let (status, result) = write(who, &change).await;
        assert_eq!(status.as_u16(), expected, "{change} {result}");
    }
    assert_eq!(read("alice", &score).await.1["rows"], json!([[260]]));
    let inputs = format!(r#"?- hub_effort("{e}",A), hub_delay("{e}",B,C,D), hub_wsjf("{e}",W)."#);
    assert_eq!(
        read("alice", &inputs).await.1["rows"],
        json!([[5, 8, 3, 2, 260]])
    );
    let detail = format!(r#"?- hub_body("{s}",B)@"team"."#);
    assert_eq!(read("alice", &detail).await.1["rows"], json!([["Steps"]]));
    assert_eq!(
        read("bob", &format!(r#"?- hub_body("{s}",B)."#)).await.1["rows"],
        json!([])
    );
    let pair = format!(r#"?- hub_title("{t}",A), hub_title("{s}",B)."#);
    assert_eq!(
        read("alice", &pair).await.1["rows"],
        json!([["Fix login", "Part"]])
    );
    let versions: (i64, i64, bool) = sqlx::query_as(
        "select count(*), (select count(*) from plan.ticket_wsjf),
          bool_or(valid_to is null and effort_sp=5 and aggressive_hd=2 and safe_hd=4
                  and remaining_hd=1 and start_not_before=date '2030-01-02')
         from plan.ticket_estimate",
    )
    .fetch_one(&owner)
    .await?;
    assert_eq!(versions, (3, 2, true));
    sqlx::raw_sql(
        "begin;set local hub.actor='fixture';set local hub.actor_kind='seed';
         update public.tickets set legacy_id=case summary when 'Fix login' then 'OLD-1' else 'OLD-2' end where summary in ('Fix login','Part');commit;",
    )
    .execute(&owner)
    .await?;
    let project: String = sqlx::query_scalar(
        "select graph.short_id(id) from graph.node where kind='project' and key='demo'",
    )
    .fetch_one(&owner)
    .await?;
    // Bob sees neither the ticket of the team nor its links.
    for (program, rows) in [
        ("?- hub_title(_,X).", json!([["End"], ["Fix login"]])),
        ("?- blocks(X,Y).", json!([])),
        ("?- hub_body(X,Y).", json!([])),
        ("?- hub_tag(X,Y).", json!([[t, "bug"]])),
        ("?- hub_name(X,\"OLD-1\").", json!([[t]])),
        ("?- hub_name(X,\"OLD-2\").", json!([])),
        (
            "?- hub_name(X,\"demo\"), hub_kind(X,K).",
            json!([[project, "project"]]),
        ),
    ] {
        assert_eq!(read("bob", program).await.1["rows"], rows, "{program}");
    }
    // A repeated fact changes nothing.
    let count =
        "select (select count(*) from public.ticket_change)+(select count(*) from graph.edge)";
    let before: i64 = sqlx::query_scalar(count).fetch_one(&owner).await?;
    let again =
        format!(r#"blocks("{t}","{s}"). hub_title("{t}","Fix login"). hub_tag("{t}","bug")."#);
    let (status, result) = write("alice", &again).await;
    assert_eq!(status, 200, "{result}");
    let after: i64 = sqlx::query_scalar(count).fetch_one(&owner).await?;
    assert_eq!(after, before);
    // One of two programs that take the same ticket wins.
    let take = format!(r#"retract hub_status("{t}","open"). hub_status("{t}","doing")."#);
    let (a, b) = tokio::join!(write("alice", &take), write("bob", &take));
    let mut codes = [a.0.as_u16(), b.0.as_u16()];
    codes.sort();
    assert_eq!(codes, [200, 409], "{a:?} {b:?}");
    // A link through a hidden ticket closes a cycle. The refusal does not name the ticket.
    let (status, result) = write("bob", &format!(r#"blocks("{e}","{t}")."#)).await;
    assert_eq!(status, 409, "{result}");
    assert_eq!(
        result["error"],
        format!(r#"blocks("{e}","{t}"): cycle"#),
        "{result}"
    );
    for (who, program, expected) in [
        ("alice", format!(r#"retract blocks("{t}","{e}")."#), 409),
        (
            "alice",
            format!(r#"retract hub_title("{t}","Old"). hub_title("{t}","New")."#),
            409,
        ),
        (
            "alice",
            format!(r#"retract hub_title("{t}","Fix login")."#),
            400,
        ),
        (
            "alice",
            format!(r#"hub_title("{t}","A"). hub_title("{t}","B")."#),
            400,
        ),
        ("alice", format!(r#"hub_status("{t}","lost")."#), 400),
        ("alice", format!(r#"blocks("{t}","{e}")@"home"."#), 400),
        ("alice", format!(r#"ticket("{t}")@"home"."#), 400),
        (
            "alice",
            r#"ticket(N)@"home". hub_title(N,"No project")."#.into(),
            400,
        ),
        (
            "alice",
            r#"ticket(N). hub_title(N,"x"). hub_project(N,"demo")."#.into(),
            400,
        ),
        ("alice", r#"hub_title(N,"x")."#.into(), 400),
        ("alice", r#"blocks("zzzz","zzzy")."#.into(), 404),
        ("bob", format!(r#"hub_status("{s}","done")."#), 404),
        ("bob", format!(r#"retract blocks("{t}","{s}")."#), 409),
        (
            "bob",
            r#"ticket(N)@"team". hub_title(N,"x"). hub_project(N,"demo")."#.into(),
            403,
        ),
        ("carol", format!(r#"hub_title("{t}","x")."#), 403),
        ("carol", format!(r#"relates_to("{t}","{e}")."#), 403),
        ("dave", format!(r#"hub_title("{t}","x")."#), 403),
        (
            "dave",
            r#"ticket(N)@"team". hub_title(N,"x"). hub_project(N,"unknown")."#.into(),
            403,
        ),
    ] {
        let result = write(who, &program).await;
        assert_eq!(result.0.as_u16(), expected, "{who} {program} {result:?}");
    }
    // A member of the team who may not write in the home circle creates a ticket in the team.
    let (status, result) = write(
        "dave",
        r#"ticket(N)@"team". hub_title(N,"Mine"). hub_project(N,"demo"). ?- ticket(N)@C, hub_title(N,X)."#,
    )
    .await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["rows"][0][1], "team", "{result}");
    // A ticket is a part of one other ticket. A program replaces it, and fields change together.
    let program = format!(
        r#"part_of("{t}","{e}"). hub_priority("{t}","p1"). retract hub_tag("{t}","bug"). hub_tag("{t}","web").
           ?- part_of("{t}",X), hub_priority("{t}",P), hub_tag("{t}",G)."#
    );
    let (status, result) = write("alice", &program).await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["rows"], json!([[e, "p1", "web"]]), "{result}");
    let (status, result) = write(
        "alice",
        &format!(r#"retract blocks("{t}","{s}"). retract blocks("{s}","{e}"). retract part_of("{t}","{e}"). part_of("{t}","{s}").
                    retract hub_priority("{t}","p1"). ?- part_of("{t}",X), not blocks(X,_), not hub_priority("{t}",_)."#),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["rows"], json!([[s]]), "{result}");
    // One set of operations serves every type: tickets, and a type that a program declares.
    let post = |who, path, input| call(&hub, who, "agent", "POST", path, input);
    let once = |who, id: &str, program: &str| {
        post(
            who,
            super::WRITE_PATH,
            json!({"program":program, "operation_id":id}),
        )
    };
    let (status, made) = once(
        "alice",
        "devices",
        r#"decl device(id: string)@"home". decl device_label(device: device, label: string)@"home" one.
           device("x")@"home". device("y")@"home". device_label("x","100% Pump")@"home". device_label("y","Fan")@"home"."#,
    )
    .await;
    assert_eq!(status, 200, "{made}");
    for (query, rows) in [
        (
            r#"?- device_label(D,L), includes(L,"% pU")."#,
            json!([["x", "100% Pump"]]),
        ),
        (
            r#"?- device_label(D,L), not includes(L,"PUMP")."#,
            json!([["y", "Fan"]]),
        ),
        (
            r#"?- hub_project(T,"demo"), hub_title(T,L), includes(L,"PAR")."#,
            json!([[s, "Part"]]),
        ),
    ] {
        let (status, result) = read("alice", query).await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["rows"], rows, "{query}");
    }
    let hidden = r#"?- hub_title(T,L), includes(L,"part")."#;
    assert_eq!(read("bob", hidden).await.1["rows"], json!([]));
    for query in ["?- device_label(D,L).", "?- hub_title(T,L)."] {
        let all = read("alice", query).await.1["rows"].clone();
        let (mut pages, mut after) = (vec![], Value::Null);
        loop {
            let input = json!({"program":query, "limit":1, "after":after});
            let (status, page) = post("alice", super::READ_PATH, input).await;
            assert_eq!(status, 200, "{page}");
            after = page["rows"][0].clone();
            pages.push(after.clone());
            if page["truncated"] == false {
                break;
            }
        }
        assert_eq!(Value::Array(pages), all, "{query}");
        let short = json!({"program":query, "after":["x"]});
        assert_eq!(post("alice", super::READ_PATH, short).await.0, 400);
    }
    // The right to write is checked for the tickets of a program, not for every ticket.
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into public.tickets(code,project,summary,status)
             select 'bulk'||i,'bulk','Bulk '||i,'open' from generate_series(1,3000) i;
         update graph.node set circle_labels='{home}',writer_circle='home'
             where kind='ticket' and circle_labels is distinct from '{home}' and id in
                 (select g.node_id from graph.ticket g join public.tickets t on t.seq=g.ticket_seq where t.project='bulk');
         commit; analyze;",
    )
    .execute(&owner)
    .await?;
    // A new version closes only the live one of its ticket. Checking every live row runs out of time.
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into plan.ticket_estimate(ticket_seq,effort_sp)
             select seq,1 from public.tickets where project='bulk';
         insert into plan.ticket_wsjf(ticket_seq,business_value,time_criticality,risk_opportunity)
             select seq,1,1,1 from public.tickets where project='bulk';
         commit; analyze;",
    )
    .execute(&owner)
    .await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "select graph.short_id(g.node_id) from graph.ticket g join public.tickets t on t.seq=g.ticket_seq
         where t.project='bulk' order by t.seq limit 40",
    )
    .fetch_all(&owner)
    .await?;
    let plans: String = ids
        .iter()
        .map(|id| format!(r#"hub_effort("{id}",2). hub_delay("{id}",3,5,8)."#))
        .collect();
    let (status, saved) = write("alice", &plans).await;
    assert_eq!(status, 200, "{saved}");
    for (table, changed) in [
        ("ticket_estimate", "effort_sp=2"),
        ("ticket_wsjf", "risk_opportunity=8"),
    ] {
        let counts: (i64, i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select count(*) filter (where v.valid_to is null), count(*) filter (where v.valid_to is not null),
                 count(*) filter (where v.valid_to is null and {changed})
             from plan.{table} v join public.tickets t on t.seq=v.ticket_seq where t.project='bulk'"
        )))
        .fetch_one(&owner)
        .await?;
        assert_eq!(counts, (3000, 40, 40), "{table}");
    }
    // Two parallel appends both stay, and a retry adds nothing.
    let label = |id: &str, text: &str| {
        format!(
            r#"+device_label("{id}",N)@"home" :- device_label("{id}",O)@"home", concat(O,"\n{text}",N)."#
        )
    };
    let body = |id: &str, text: &str| {
        format!(r#"+hub_body("{id}",N) :- hub_body("{id}",O), concat(O,"\n{text}",N)."#)
    };
    assert_eq!(write("alice", &body(&e, "none")).await.0, 409);
    assert_eq!(
        write("alice", &format!(r#"hub_body("{e}","Fan")."#))
            .await
            .0,
        200
    );
    for (id, append, query) in [
        (
            "device",
            [label("y", "first"), label("y", "second")],
            r#"?- device_label("y",L)."#.to_owned(),
        ),
        (
            "ticket",
            [body(&e, "first"), body(&e, "second")],
            format!(r#"?- hub_body("{e}",L)."#),
        ),
    ] {
        let keys = [format!("{id}.1"), format!("{id}.2")];
        let results = tokio::join!(
            once("alice", &keys[0], &append[0]),
            once("alice", &keys[0], &append[0]),
            once("alice", &keys[1], &append[1]),
            once("alice", &keys[1], &append[1])
        );
        let results = [results.0, results.1, results.2, results.3];
        assert!(results.iter().all(|r| r.0 == 200), "{results:?}");
        let replays = results.iter().filter(|r| r.1["replayed"] == true).count();
        assert_eq!(replays, 2, "{results:?}");
        let result = read("alice", &query).await.1;
        assert!(
            matches!(
                result["rows"][0][0].as_str(),
                Some("Fan\nfirst\nsecond" | "Fan\nsecond\nfirst")
            ),
            "{result}"
        );
        assert_eq!(once("alice", &keys[0], &append[1]).await.0, 409);
    }
    // The first text of an empty field. Of two parallel programs one wins and the other gets a conflict.
    let begin = |text: &str| {
        format!(r#"+hub_body("{t}","{text}") :- ticket("{t}"), not hub_body("{t}",_)."#)
    };
    let (a, b) = (begin("a"), begin("b"));
    let (a, b) = tokio::join!(write("alice", &a), write("bob", &b));
    let mut codes = [a.0.as_u16(), b.0.as_u16()];
    codes.sort();
    assert_eq!(codes, [200, 409], "{a:?} {b:?}");
    // An ordinary program and a computed one of the same person take their locks in one order.
    let plain =
        format!(r#"hub_priority("{e}","p1"). hub_priority("{t}","p1"). device_label("x","mine")."#);
    let computed = format!(
        r#"{} {} +device_label("y",L) :- device_label("x",L)@"home"."#,
        body(&t, "."),
        body(&e, ".")
    );
    for _ in 0..15 {
        let (a, b) = tokio::join!(write("alice", &plain), write("alice", &computed));
        assert_eq!((a.0.as_u16(), b.0.as_u16()), (200, 200), "{a:?} {b:?}");
    }
    // A link locks the tickets at both ends, after the fields. A new project and a link take global locks.
    let linked = format!(
        r#"hub_priority("{t}","p2"). hub_priority("{e}","p2"). relates_to("{t}","{e}"). device_label("x","mine")."#
    );
    let unlinked = format!(r#"retract relates_to("{t}","{e}")."#);
    for round in 0..10 {
        let computed = format!(r#"{} hub_project("{e}","new{round}")."#, body(&e, "."));
        let (a, b) = tokio::join!(write("alice", &linked), write("bob", &computed));
        assert_eq!((a.0.as_u16(), b.0.as_u16()), (200, 200), "{a:?} {b:?}");
        assert_eq!(write("alice", &unlinked).await.0, 200);
    }
    // An estimate that is being saved elsewhere keeps its schedule.
    let effort = |n: u8| format!(r#"hub_effort("{e}",{n})."#);
    assert_eq!(write("alice", &effort(3)).await.0, 200);
    for (days, program) in [
        (6, effort(8)),
        (7, format!(r#"+hub_effort(T,13) :- ticket(T), T="{e}"."#)),
    ] {
        let mut form = owner.begin().await?;
        sqlx::raw_sql("set local hub.actor='fixture'; set local hub.actor_kind='seed'")
            .execute(&mut *form)
            .await?;
        sqlx::query(
            "insert into plan.ticket_estimate(ticket_seq,effort_sp,aggressive_hd,safe_hd,remaining_hd)
             select ticket_seq,5,2,$2,1 from graph.ticket where graph.short_id(node_id)=$1",
        )
        .bind(&e)
        .bind(days)
        .execute(&mut *form)
        .await?;
        let save = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            form.commit().await
        };
        let (saved, (status, result)) = tokio::join!(save, write("alice", &program));
        saved?;
        assert_eq!(status, 200, "{result}");
        let safe: i32 = sqlx::query_scalar(
            "select p.safe_hd::int from plan.ticket_estimate p join graph.ticket g using(ticket_seq)
             where graph.short_id(g.node_id)=$1 and p.valid_to is null",
        )
        .bind(&e)
        .fetch_one(&owner)
        .await?;
        assert_eq!(safe, days);
    }
    // Hundreds of tickets fit in the time of a program, and a refusal does not take longer.
    let tag = r#"+hub_tag(T,"mass") :- hub_title(T,X), includes(X,"Bulk 1"), includes(X,"0")."#;
    let (status, result) = write("carol", tag).await;
    assert_eq!(status, 403, "{result}");
    let (status, result) = write("alice", tag).await;
    assert_eq!(status, 200, "{result}");
    // Many matches that give one fact count once in the size.
    let text = "y".repeat(3000);
    let one = format!(
        r#"+device_label("y","{text}") :- hub_project(T,"bulk"), hub_title(T,X), includes(X,"Bulk 11")."#
    );
    let (status, result) = write("alice", &one).await;
    assert_eq!(status, 200, "{result}");
    let huge = format!(
        r#"+device_label(T,N) :- hub_project(T,"bulk"), hub_title(T,X), includes(X,"Bulk 11"), L="{}", concat(L,L,N)."#,
        "z".repeat(50_000)
    );
    let (status, result) = write("alice", &huge).await;
    assert_eq!(status, 400, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("8 MiB"),
        "{result}"
    );
    // The limits are for the whole program.
    let many = |n: usize| {
        format!(
            r#"+device_label(T,"{n}") :- hub_project(T,"bulk"), hub_title(T,X), includes(X,"Bulk 1")."#
        )
    };
    let (status, result) = write("alice", &many(1)).await;
    assert_eq!(status, 400, "{result}");
    let some = |n: usize| {
        format!(
            r#"+device_label(T,"{n}") :- hub_project(T,"bulk"), hub_title(T,X), includes(X,"Bulk 11")."#
        )
    };
    let program: String = (0..10).map(some).collect();
    let (status, result) = write("alice", &program).await;
    assert_eq!(status, 400, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("in one program"),
        "{result}"
    );
    let long = "x".repeat(100_000);
    let grow = format!(r#"+hub_body("{e}",N) :- ticket("{e}"), L="{long}", concat(L,L,L,N)."#);
    let (status, result) = write("alice", &grow).await;
    assert_eq!(status, 400, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("256 KiB"),
        "{result}"
    );
    assert_eq!(write("carol", &body(&e, "x")).await.0, 403);
    assert_eq!(write("bob", &body(&s, "x")).await.0, 409);
    assert_eq!(
        write("alice", r#"+hub_body(T,"x") :- device(D)."#).await.0,
        400
    );
    assert_eq!(
        write(
            "alice",
            r#"+hub_status(T,"done") :- hub_title(T,L), includes(L,"end"). ?- hub_status(T,"done"), hub_title(T,"End")."#
        )
        .await
        .1["rows"],
        json!([[e]])
    );
    // A retry returns the ticket that the first call made, under the access of today.
    let create = r#"ticket(T)@"home". hub_title(T,"Once"). hub_project(T,"demo"). hub_body(T,"a\".\n\\n").
        hub_effort(T,3). hub_delay(T,5,3,2). ?- hub_wsjf(T,W), hub_body(T,B), ticket(T)@C."#;
    let (_, first) = once("alice", "create", create).await;
    let (_, again) = once("alice", "create", create).await;
    assert_eq!(first["rows"], again["rows"]);
    assert_eq!(first["rows"][0][1], 333, "{first}");
    assert_eq!(
        (&first["replayed"], &again["replayed"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(once("alice", "", create).await.0, 400);
    let (_, other) = once("bob", "create", create).await;
    assert_ne!(other["rows"], first["rows"], "{other}");
    sqlx::query("update graph.circle_member set agent_write=false where principal='user:alice'")
        .execute(&owner)
        .await?;
    assert_eq!(write("alice", &body(&e, "x")).await.0, 403);
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs Aspire PostgreSQL"]
async fn owner_moves_a_handoff_on() -> anyhow::Result<()> {
    use crate::scoped_domain_pg_tests::{call, fixture};
    use serde_json::json;
    let (admin, database, owner, db, hub) = fixture("dispatch").await;
    sqlx::raw_sql("begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
        insert into public.tickets(code,project,summary,status) values ('a','demo','Design','doing');
        insert into graph.circle values ('home',true);
        insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write) values
          ('home','user:alice',true,true,true),('home','user:bob',true,true,true);
        update graph.node set circle_labels=array['home'],writer_circle='home' where kind='ticket';
        commit;").execute(&owner).await?;
    let actor = crate::tx::Actor {
        id: "user:alice".into(),
        kind: "agent".into(),
        meta: Some(json!({"claim":{"why":"delivery test"}})),
    };
    let request = json!({"request_key":"test","ticket_code":"a","source_session":"from","destination_session":"to",
        "message_at":"2026-01-01T00:00:00Z","message_ref":"request","message_text":"test"});
    crate::handoffs::queue(&db, &actor, "Test", request.as_object().unwrap().clone())
        .await
        .unwrap();
    let mut tx = owner.begin().await?;
    sqlx::raw_sql("set local hub.actor='fixture';set local hub.actor_kind='seed'")
        .execute(&mut *tx)
        .await?;
    program::declare_graph(&mut tx).await?;
    tx.commit().await?;
    let read = |who| {
        call(
            &hub,
            who,
            "agent",
            "POST",
            super::READ_PATH,
            json!({"program":"?- hub_dispatch(H,S,D,C)."}),
        )
    };
    let (status, result) = read("alice").await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["rows"][0][1], "queued", "{result}");
    let id = result["rows"][0][0].as_str().unwrap();
    let write = |who, step: &str, dest: &str, proof: &str| {
        call(
            &hub,
            who,
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":if step == "claim" {
                format!(r#"retract hub_queued("{id}","{dest}")."#)
            } else {
                format!(r#"hub_{step}("{id}","{dest}","{proof}"). ?- hub_{step}(H,D,P)."#)
            }}),
        )
    };
    assert_eq!(read("bob").await.1["rows"], json!([]));
    assert_eq!(write("bob", "claim", "to", "").await.0, 409);
    assert_eq!(write("alice", "claim", "other", "").await.0, 409);
    let (a, b) = tokio::join!(
        write("alice", "claim", "to", ""),
        write("alice", "claim", "to", "")
    );
    let mut codes = [a.0.as_u16(), b.0.as_u16()];
    codes.sort();
    assert_eq!(codes, [200, 409], "{a:?} {b:?}");
    assert_eq!(read("alice").await.1["rows"][0][1], "dispatching");
    assert_eq!(write("alice", "delivered", "other", "proof").await.0, 409);
    assert_eq!(write("alice", "claim", "to", "").await.0, 409);
    for step in ["accepted", "delivered", "acknowledged"] {
        for _ in 0..2 {
            let (status, result) = write("alice", step, "to", "proof").await;
            assert_eq!(status, 200, "{step} {result}");
            assert_eq!(result["rows"], json!([[id, "to", "proof"]]), "{step}");
        }
        let current = read("alice").await.1;
        assert_eq!(current["rows"][0][1], step, "{current}");
        assert_eq!(read("bob").await.1["rows"], json!([]));
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from graph.handoff_event")
            .fetch_one(&owner)
            .await?,
        5
    );
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await?;
    Ok(())
}

async fn check_plan(
    hub: &axum::Router,
    db: &sqlx::PgPool,
    owner: &sqlx::PgPool,
) -> anyhow::Result<()> {
    use crate::scoped_domain_pg_tests::call;
    use serde_json::json;
    let input = json!({"effort_sp":3,"aggressive_hd":2,"safe_hd":4});
    let path = "/api/tickets/a/estimate";
    assert!(
        !call(hub, "bob", "human", "PUT", path, input.clone())
            .await
            .0
            .is_success()
    );
    for (verb, url, data) in [
        ("PUT", path, input.clone()),
        (
            "PUT",
            "/api/tickets/a/wsjf",
            json!({"business_value":5,"time_criticality":3,"risk_opportunity":1}),
        ),
        ("POST", "/api/scopes", json!({"root":"a"})),
    ] {
        let (status, result) = call(hub, "alice", "human", verb, url, data).await;
        assert!(status.is_success(), "{url} {status} {result}");
    }
    let replay = call(hub, "alice", "human", "PUT", path, input).await;
    assert_eq!(replay.0, 200, "{replay:?}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from plan.ticket_estimate where valid_to is null"
        )
        .fetch_one(owner)
        .await?,
        1
    );
    let today = chrono::Utc::now().date_naive();
    assert!(crate::plan::recompute_dirty(db, today).await? > 0);
    let (status, plan) = call(hub, "alice", "human", "GET", "/api/plan/a", Value::Null).await;
    assert_eq!(status, 200, "{plan}");
    assert_eq!(plan["source"], "stored", "{plan}");
    let query = || {
        call(
            hub,
            "alice",
            "human",
            "POST",
            super::READ_PATH,
            json!({"program":"?- hub_wsjf(_,S)."}),
        )
    };
    let before = query().await.1;
    assert_eq!(before["rows"], json!([[300]]), "{before}");
    let approve = "/api/plan/a/baseline";
    let args = json!({"accept_defaults":true});
    assert_eq!(
        call(hub, "alice", "agent", "POST", approve, args.clone())
            .await
            .0,
        403
    );
    assert_eq!(
        call(hub, "alice", "human", "POST", approve, args.clone())
            .await
            .0,
        403
    );
    let (status, result) = call(hub, "carol", "human", "POST", approve, args).await;
    assert_eq!(status, 201, "{result}");
    let (status, result) = call(hub, "alice", "human", "PUT", path, json!({"effort_sp":5})).await;
    assert_eq!(status, 200, "{result}");
    assert!(crate::plan::recompute_dirty(db, today).await? > 0);
    assert_eq!(crate::plan::recompute_dirty(db, today).await?, 0);
    assert_eq!(query().await.1["rows"], json!([[180]]));
    let (status, graph) = call(
        hub,
        "alice",
        "human",
        "POST",
        super::PATH,
        json!({"operation":"query","request":{"query":"{hubWsjf {score}}"}}),
    )
    .await;
    assert_eq!(status, 200, "{graph}");
    assert_eq!(
        graph["data"]["hubWsjf"][0]["score"].as_f64(),
        Some(180.0),
        "{graph}"
    );
    Ok(())
}
