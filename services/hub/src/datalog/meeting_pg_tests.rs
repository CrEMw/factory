//! The predicates of meetings for each reader, under the Hub runtime role.

use super::program;

#[tokio::test]
#[ignore = "needs the Aspire Hub PostgreSQL test database"]
async fn a_meeting_part_needs_its_reader() -> anyhow::Result<()> {
    let (admin, database, owner, db, _hub) =
        crate::scoped_domain_pg_tests::fixture("captures").await;
    sqlx::raw_sql(
        "begin;
         set local hub.actor='fixture';
         set local hub.actor_kind='seed';
         insert into public.tickets(code,project,summary) values ('a','demo','Design');
         insert into graph.circle values ('home',true),('team',false);
         insert into graph.circle_parent values ('team','home');
         insert into graph.circle_ontology(circle,namespace) values ('home','factory');
         insert into graph.circle_member(circle,principal,can_write,can_schema) values
            ('home','user:alice',true,true), ('team','user:alice',true,false),
            ('team','user:bob',false,false), ('team','user:carol',false,false);
         insert into graph.node(kind,key,circle_labels,writer_circle) values
            ('meeting_series','planning',array['team'],'team'),
            ('meeting','import/planning/first',array['home'],'home');
         insert into graph.meeting_series(series,node_id,title,readers,properties)
            select 'planning',id,'Planning',array['alice','bob'],'[]' from graph.node where kind='meeting_series';
         insert into graph.meeting_occurrence(series,occurrence,node_id,title,starts_at,properties)
            select 'planning','first',id,'Planning',now(),'[]' from graph.node where kind='meeting';
         insert into graph.meeting_capture(series,occurrence,external_id,source,segments,private_owner,embedding)
            select 'planning','first',part,source,
               (select jsonb_agg(jsonb_build_object('start_ms',i*1000,'end_ms',i*1000+700,
                  'text','Fixture','embedding',array[0.125]) order by i) from generate_series(0,n-1) i),
               principal,array[0.25,0.5]::real[]
            from (values ('part-a','teams',14,null),('part-b','teams',241,null),
                         ('personal:note','personal',1,'user:alice')) input(part,source,n,principal);
         update graph.node set circle_labels=array['home'],writer_circle='home' where kind in ('ticket','transcript');
         insert into graph.meeting_ticket(series,occurrence,ticket_seq,relation,capture_id,segment_index)
            select 'planning','first',seq,'discussed_in',part,idx from public.tickets
            cross join (values ('part-b',11), ('personal:note',0)) evidence(part,idx);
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
    sqlx::raw_sql("set local role hub; set local hub.actor_kind='human';")
        .execute(&mut *tx)
        .await?;
    for (actor, parts, links) in [
        ("user:alice", 3, 2),
        ("user:bob", 2, 1),
        ("user:carol", 0, 0),
    ] {
        sqlx::query("select set_config('hub.actor',$1,true)")
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        let vocab = program::catalog(&mut tx).await?;
        let total = program::ask(&mut tx, &vocab, "?- hub_teams_total(M,N).", 10, None)
            .await
            .unwrap();
        if parts == 0 {
            assert_eq!(total["rows"], serde_json::json!([]));
        } else {
            assert_eq!(total["rows"].as_array().unwrap().len(), 1);
            assert_eq!(total["rows"][0][1], 255);
        }
        let evidence = program::ask(
            &mut tx,
            &vocab,
            "?- hub_evidence(T,P,I,R), hub_segment(P,I,S,E).",
            10,
            None,
        )
        .await
        .unwrap();
        assert_eq!(evidence["rows"].as_array().unwrap().len(), links);
    }
    // Without its meeting a part is gone also for its owner.
    sqlx::raw_sql(
        "savepoint archive;reset role;set local hub.actor='fixture';set local hub.actor_kind='seed';
        update graph.node set retired_at=now(), retire_reason='fixture' where kind='meeting';
        set local role hub;set local hub.actor='user:alice';set local hub.actor_kind='human';",
    )
    .execute(&mut *tx)
    .await?;
    let archived: bool = sqlx::query_scalar("select not exists(table datalog.hub_capture)")
        .fetch_one(&mut *tx)
        .await?;
    assert!(archived);
    sqlx::raw_sql("rollback to archive")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(
        "reset role;set local hub.actor='fixture';set local hub.actor_kind='seed';
        update graph.meeting_series set readers=array['alice'] where series='planning';
        set local role hub;set local hub.actor='user:bob';set local hub.actor_kind='human';",
    )
    .execute(&mut *tx)
    .await?;
    let hidden: bool = sqlx::query_scalar("select not exists(table datalog.hub_capture)")
        .fetch_one(&mut *tx)
        .await?;
    assert!(hidden);
    tx.rollback().await?;
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {database}")))
        .execute(&admin)
        .await?;
    Ok(())
}
