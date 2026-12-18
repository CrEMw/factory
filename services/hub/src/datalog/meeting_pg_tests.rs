//! Rehearse a scoped meeting copy in an isolated database under the Hub runtime role.

use serde_json::Value;

use super::{evaluate, program};

const SOURCE: &str = include_str!("meeting_source.sql");

#[tokio::test]
#[ignore = "needs the Aspire Hub PostgreSQL test database"]
async fn scoped_capture_backfill_rehearsal() -> anyhow::Result<()> {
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
        r#"set transaction isolation level repeatable read;
           set local role hub;
           set local search_path=pg_catalog,datalog,pg_temp;
           set local hub.actor='user:alice';
           set local hub.actor_kind='human';
           set constraints all immediate;
           insert into predicate(name,places,circle_labels,writer_circle) values
             ('factory_capture','[{"name":"meeting","type":"string"},{"name":"series","type":"string"},
                {"name":"occurrence","type":"string"},{"name":"part","type":"string"},
                {"name":"external_id","type":"string"},{"name":"source","type":"string"}]',array['home'],'home'),
             ('factory_segment','[{"name":"part","type":"string"},{"name":"idx","type":"number"},
                {"name":"start_ms","type":"number"},{"name":"end_ms","type":"number"}]',array['home'],'home');"#,
    )
    .execute(&mut *tx)
    .await?;
    for inserted in [259, 0] {
        let rows = sqlx::query(&format!(
            "insert into datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
             select p.id,s.args,s.labels,s.writer_circle,s.private_owner,s.source_key
             from ({SOURCE}) s join datalog.predicate p using(name)
             on conflict (predicate,circle_labels,private_owner,source_key,fact_key) do nothing"
        ))
        .execute(&mut *tx)
        .await?;
        assert_eq!(rows.rows_affected(), inserted);
    }

    // Carol belongs to the same team but is outside the series reader list.
    for (actor, parts, cues, links) in [
        ("user:alice", 3, 256, 2),
        ("user:bob", 2, 255, 1),
        ("user:carol", 0, 0, 0),
    ] {
        sqlx::query("select set_config('hub.actor',$1,true)")
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        let vocab = program::catalog(&mut tx).await?;
        let query = "?- factory_capture(M,S,O,P,C,K), factory_segment(P,I,F,T).";
        let dl::Stmt::Ask { body, .. } = &dl::parse_check(query, &vocab).unwrap()[0] else {
            unreachable!()
        };
        let (_, actual) = evaluate(&mut tx, &vocab, body, 300).await.unwrap();
        let expected: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_array(datalog.public_id(m.scope_id),c.series,c.occurrence,
                       datalog.public_id(t.scope_id),c.external_id,c.source,i,i*1000,i*1000+700)
             from graph.meeting_capture c join graph.meeting_occurrence o using(account,series,occurrence)
             join graph.node m on m.id=o.node_id join graph.node t on t.id=c.node_id
             cross join lateral generate_series(0,jsonb_array_length(c.segments)-1) i order by 1",
        )
        .fetch_all(&mut *tx)
        .await?;
        assert_eq!(expected.len() as i64, cues);
        assert_eq!(serde_json::to_value(actual)?, Value::Array(expected));
        let recovered: (i64, i64, i64, i64) = sqlx::query_as(
            "with segments as materialized (
                select f.* from datalog.fact f join datalog.predicate p on p.id=f.predicate
                where p.name='factory_segment' and f.circle_labels=array['home','team'] and f.writer_circle='home'
             )
             select count(distinct c.node_id) filter (where cardinality(c.embedding)=2),
                    count(*) filter (where c.segments->(f.args->>1)::int ? 'embedding'), count(l.ticket_seq),
                    (select count(*) from datalog.event where kind='fact')
             from segments f
             join graph.node n on f.source_key='legacy:capture:'||n.scope_id
             join graph.meeting_capture c on c.node_id=n.id and c.private_owner is not distinct from f.private_owner
             left join graph.meeting_ticket l on (l.account,l.series,l.occurrence,l.capture_id,l.segment_index)=
                 (c.account,c.series,c.occurrence,c.external_id,(f.args->>1)::int)",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(recovered, (parts, cues, links, parts + cues));
    }
    // Archive just the parent. The original owner must lose even the historical invalidations.
    sqlx::raw_sql(
        "reset role;
         set local hub.actor='fixture';
         set local hub.actor_kind='seed';
         update graph.node set retired_at=now(), retire_reason='fixture' where kind='meeting';
         set local role hub;
         set local hub.actor='user:alice';
         set local hub.actor_kind='human';",
    )
    .execute(&mut *tx)
    .await?;
    let archived: bool = sqlx::query_scalar(
        "select not exists(table datalog.fact) and not exists(select from datalog.event where kind='fact')"
    ).fetch_one(&mut *tx).await?;
    assert!(archived);
    tx.rollback().await?;
    let empty: bool = sqlx::query_scalar(
        "select not exists(table datalog.fact) and not exists(table datalog.event)
                and (select count(*) from graph.meeting_capture)=3",
    )
    .fetch_one(&owner)
    .await?;
    assert!(empty);
    let mut tx = owner.begin().await?;
    sqlx::raw_sql(
        "set transaction isolation level repeatable read;
          set local search_path=pg_catalog,datalog,pg_temp;
          set local hub.actor='fixture'; set local hub.actor_kind='seed';
          set constraints all immediate;",
    )
    .execute(&mut *tx)
    .await?;
    assert!(super::rehearsal_pg_tests::refresh(&mut tx).await? > 0);
    assert_eq!(super::rehearsal_pg_tests::refresh(&mut tx).await?, 0);
    sqlx::raw_sql("savepoint before_cutover; set local hub.native_copy='isolated'")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(include_str!("native.sql"))
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql("set local search_path=pg_catalog,datalog,pg_temp")
        .execute(&mut *tx)
        .await?;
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
        let total = program::ask(&mut tx, &vocab, "?- hub_teams_total(M,N).", 10)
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
        )
        .await
        .unwrap();
        assert_eq!(evidence["rows"].as_array().unwrap().len(), links);
        let events:i64=sqlx::query_scalar("select count(*) from datalog.event e join datalog.predicate p on e.predicate=p.id where p.name='hub_capture' and e.kind='fact'").fetch_one(&mut *tx).await?;
        assert_eq!(events, parts);
    }
    sqlx::raw_sql(
        "rollback to before_cutover; reset role;set local hub.actor='fixture';set local hub.actor_kind='seed';
        update graph.meeting_series set readers=array['alice'] where series='planning';
        set local role hub;set local hub.actor='user:bob';set local hub.actor_kind='human';",
    )
    .execute(&mut *tx)
    .await?;
    let hidden: bool = sqlx::query_scalar(
         "select not exists(select from datalog.event where source_key like 'legacy:graph:capture:%')
          and not exists(select from datalog.fact where source_key like 'legacy:graph:capture:%')").fetch_one(&mut *tx).await?;
    assert!(hidden);
    tx.rollback().await?;
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database}"))
        .execute(&admin)
        .await?;
    Ok(())
}
