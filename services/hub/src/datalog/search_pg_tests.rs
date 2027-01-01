//! Search returns only what the caller's Datalog reads see.
use crate::scoped_domain_pg_tests::{call, fixture};
use axum::{Router, http::StatusCode};
use serde_json::{Value, json};

async fn search(hub: &Router, user: &str, kind: &str, args: &str) -> Vec<Value> {
    let query = format!("{{ search({args}) {{ id kind code title rank }} }}");
    let (status, result) = call(
        hub,
        user,
        kind,
        "POST",
        super::PATH,
        json!({"operation":"query","request":{"query":query}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result["errors"].is_null(), "{result}");
    result["data"]["search"].as_array().unwrap().clone()
}

fn titles(hits: &[Value]) -> Vec<&str> {
    let mut titles: Vec<_> = hits.iter().map(|h| h["title"].as_str().unwrap()).collect();
    titles.sort();
    titles
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn search_returns_only_visible_objects_ranked() {
    let (admin, database, owner, db, hub) = fixture("search").await;
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.circle values ('home',true),('secret',false),('humans',false);
         insert into graph.circle_parent values ('secret','home'),('humans','home');
         insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write,can_schema,is_owner) values
           ('home','user:alice',false,true,false,false,false),('home','user:bob',false,true,false,false,false),
           ('secret','user:bob',false,true,false,false,false),('humans','user:alice',false,false,false,false,false);
         insert into public.tickets(code,project,summary,body) values
           ('shown','demo','Invoices','\u{41f}\u{43b}\u{430}\u{442}\u{435}\u{436}\u{438} \u{43a}\u{43b}\u{438}\u{435}\u{43d}\u{442}\u{43e}\u{432}'),
           ('body','demo','Other','one invoice'),
           ('hidden','demo','Hidden invoice',''),
           ('retired','demo','Retired invoice',''),
           ('humans','demo','Human invoice','');
         insert into public.documents(repo,path,role,title,body,sha256,created_at,synced_at) values
           ('apps','docs/a.md','spec','Guide','running invoices','x',now(),now()),
           ('apps','docs/old.md','spec','Retired invoice guide','','x',now(),now());
         update public.documents set retired_at=now() where path='docs/old.md';
         -- Unique hyphenated words of four-byte letters: the largest tsvector per character.
         with big as (select string_agg(chr(131072+i%40000)||'-'||chr(131072+i/40000), ' ') as text
           from generate_series(1,100000) i)
         insert into public.documents(repo,path,role,title,body,sha256,created_at,synced_at)
           select 'apps','docs/long.md','spec',text,text,'x',now(),now() from big;
         update graph.node n set circle_labels=array[c.circle],writer_circle=c.circle
           from (select n.id, case t.code when 'hidden' then 'secret' when 'humans' then 'humans' else 'home' end as circle
             from graph.node n left join graph.ticket g on g.node_id=n.id left join public.tickets t on t.seq=g.ticket_seq
             where n.kind in ('ticket','document')) c
           where c.id=n.id;
         update graph.node n set retired_at=now(), retire_reason='fixture'
           from graph.ticket g join public.tickets t on t.seq=g.ticket_seq where g.node_id=n.id and t.code='retired';
         commit;",
    )
    .execute(&owner)
    .await
    .unwrap();

    // No ticket or document can be private: only work objects have an owner. Search still reads
    // datalog.object, which hides the private objects of others.
    let private = sqlx::query("update graph.node set work_owner='user:bob' where kind='ticket'")
        .execute(&owner)
        .await
        .unwrap_err();
    let constraint = private.as_database_error().and_then(|e| e.constraint());
    assert_eq!(constraint, Some("work_owner_required"));
    // English stemming, ticket and document, title and body. Another circle, a retired object and a circle closed to agents stay out.
    let hits = search(&hub, "alice", "agent", r#"text: "invoice""#).await;
    assert_eq!(titles(&hits), ["Guide", "Invoices", "Other"], "{hits:?}");
    // The title match comes first, and limit keeps the best.
    assert_eq!(hits[0]["title"], "Invoices");
    assert_eq!(hits[0]["code"], "shown");
    assert!(
        hits[0]["rank"].as_f64() > hits[1]["rank"].as_f64(),
        "{hits:?}"
    );
    let first = search(&hub, "alice", "agent", r#"text: "invoice", limit: 1"#).await;
    assert_eq!(first, hits[..1]);
    let docs = search(
        &hub,
        "alice",
        "agent",
        r#"text: "invoice", kinds: ["document"]"#,
    )
    .await;
    assert_eq!(titles(&docs), ["Guide"]);
    assert_eq!(docs[0]["code"], Value::Null);
    let russian = search(&hub, "alice", "agent", "text: \"\u{43f}\u{43b}\u{430}\u{442}\u{435}\u{436} \u{43a}\u{43b}\u{438}\u{435}\u{43d}\u{442}\"").await;
    assert_eq!(titles(&russian), ["Invoices"]);
    // Letter case does not matter, also in a database with locale C.
    let capitals = search(
        &hub,
        "alice",
        "agent",
        "text: \"\u{41a}\u{41b}\u{418}\u{415}\u{41d}\u{422}\"",
    )
    .await;
    assert_eq!(titles(&capitals), ["Invoices"]);
    // The person sees what their agents may not.
    let human = search(&hub, "alice", "human", r#"text: "invoice""#).await;
    assert_eq!(
        titles(&human),
        ["Guide", "Human invoice", "Invoices", "Other"]
    );
    let bob = search(&hub, "bob", "agent", r#"text: "invoice""#).await;
    assert_eq!(
        titles(&bob),
        ["Guide", "Hidden invoice", "Invoices", "Other"]
    );
    assert!(
        search(&hub, "mallory", "agent", r#"text: "invoice""#)
            .await
            .is_empty()
    );

    // The search box of the ticket pages finds a word of the text too, in the same circles. The
    // list keeps the tickets of retired nodes, as without a search.
    let page = |user: &'static str, q: &str| {
        let path = format!("/api/ticket-page?q={q}");
        let hub = &hub;
        async move {
            let (status, page) = call(hub, user, "human", "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            let mut codes: Vec<_> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["code"].as_str().unwrap().to_owned())
                .collect();
            codes.sort();
            codes
        }
    };
    assert_eq!(
        page("alice", "invoicing").await,
        ["body", "humans", "retired", "shown"]
    );
    assert_eq!(
        page("bob", "invoicing").await,
        ["body", "hidden", "retired", "shown"]
    );
    assert_eq!(page("alice", "nvoic").await, ["humans", "retired", "shown"]);

    // A new predicate cannot take the name of the search.
    sqlx::raw_sql(
        "update graph.circle_member set can_write=true, agent_write=true, can_schema=true
         where circle='home' and principal='user:alice'",
    )
    .execute(&owner)
    .await
    .unwrap();
    // An edit of the version that the person read is saved once; a second one from the same version is refused.
    let (_, ticket) = call(
        &hub,
        "alice",
        "human",
        "GET",
        "/api/tickets/body",
        Value::Null,
    )
    .await;
    let edit = |body: &str| {
        let patch = json!({"body": body, "if_updated_at": ticket["updated_at"]});
        let hub = &hub;
        async move { call(hub, "alice", "human", "PATCH", "/api/tickets/body", patch).await }
    };
    let (status, saved) = edit("a parcel").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, refused) = edit("lost").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "ticket_changed");
    // The stored words follow the text.
    assert_eq!(page("alice", "parcels").await, ["body"]);
    assert_eq!(
        page("alice", "invoicing").await,
        ["humans", "retired", "shown"]
    );

    let program = r#"decl search(id: string)@"home"."#;
    let (status, result) = call(
        &hub,
        "alice",
        "agent",
        "POST",
        super::WRITE_PATH,
        json!({ "program": program }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    assert!(
        result.to_string().contains("reserved for search"),
        "{result}"
    );

    drop(hub);
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {database}")))
        .execute(&admin)
        .await
        .unwrap();
}
