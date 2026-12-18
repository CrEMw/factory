//! Real Hub role, migrations, authenticated routes and generated GraphQL.
use crate::{
    callers,
    scoped_domain_pg_tests::{WEB, call, fixture},
    tx,
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn send(hub: &Router, user: &str, operation: &str, request: Value) -> Value {
    let (status, result) = call(
        hub,
        user,
        "agent",
        "POST",
        super::PATH,
        json!({"operation": operation,"request": request}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    result
}

async fn apply(hub: &Router, user: &str, program: &str, private: bool) -> (StatusCode, Value) {
    call(
        hub,
        user,
        "agent",
        "POST",
        super::WRITE_PATH,
        json!({
            "program":program,"circle":"home","sourceKey":"import","private":private
        }),
    )
    .await
}

async fn first_change(hub: &Router, user: &str, cursor: &Value) -> Value {
    let body = json!({"operation":"subscription","request":{
        "query":"subscription($after:String!){ changes(predicate:\"home_total\", after:$after){predicate kind op cursor} }",
        "variables":{"after":cursor}
    }});
    let request = Request::post(super::PATH)
        .header("authorization", format!("Bearer {WEB}"))
        .header(callers::CALLER_HEADER, "hub-web")
        .header(tx::ACTOR_HEADER, format!("user:{user}"))
        .header(tx::ACTOR_KIND_HEADER, "agent")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = hub.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn plain_programs(hub: &Router, owner: &sqlx::PgPool) {
    let write = |program: &str, private: bool| {
        json!({
            "program":program,"circle":"home","sourceKey":"sample:links","private":private
        })
    };
    let shared = r#"decl home_link(src:string,dst:string).
        home_link("a","b"). home_link("b","c")."#;
    for _ in 0..2 {
        for (program, private, count) in [(shared, false, 3), (r#"home_link("c","d")."#, true, 1)] {
            let (status, result) = call(
                hub,
                "alice",
                "agent",
                "POST",
                super::WRITE_PATH,
                write(program, private),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            assert_eq!(
                result,
                json!({"sourceKey":"sample:links","statements":count})
            );
        }
    }
    let text = |user, path| {
        Request::post(path)
            .header("authorization", format!("Bearer {WEB}"))
            .header(callers::CALLER_HEADER, "hub-web")
            .header(tx::ACTOR_HEADER, format!("user:{user}"))
            .header(tx::ACTOR_KIND_HEADER, "agent")
            .header(
                tx::ACTOR_META_HEADER,
                r#"{"claim":{"why":"Text transport test"}}"#,
            )
            .header("content-type", "text/plain; charset=utf-8")
    };
    for (who, private, expected) in [
        ("alice", None, StatusCode::BAD_REQUEST),
        ("bob", Some("false"), StatusCode::FORBIDDEN),
        ("alice", Some("true"), StatusCode::OK),
    ] {
        let mut req = text(who, super::WRITE_PATH)
            .header("x-hub-circle", "home")
            .header("x-hub-source-key", "sample:links");
        if let Some(flag) = private {
            req = req.header("x-hub-private", flag);
        }
        let req = req.body(Body::from(r#"home_link("c","d")."#)).unwrap();
        let (status, result) = crate::scoped_domain_pg_tests::send(hub, req).await;
        assert_eq!(status, expected, "{result}");
    }
    let denied = call(
        hub,
        "bob",
        "agent",
        "POST",
        super::WRITE_PATH,
        write(r#"home_link("a","z")."#, false),
    )
    .await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN);
    // A refused query rolls the write back. The reads below would otherwise find "z".
    for program in [
        r#"home_link("a","z"). ?- missing(X)."#,
        r#"?- home_link(X,Y). home_link("a","z")."#,
        r#"home_link("a","z"). ?- home_link(X,Y). ?- home_link(X,Y)."#,
        "?- home_link(X,Y).",
    ] {
        let refused = call(
            hub,
            "alice",
            "agent",
            "POST",
            super::WRITE_PATH,
            write(program, false),
        )
        .await;
        assert_eq!(refused.0, StatusCode::BAD_REQUEST, "{program}");
    }
    let (status, result) = call(
        hub,
        "alice",
        "agent",
        "POST",
        super::WRITE_PATH,
        write(r#"home_link("c","d"). ?- home_link("c",Y)."#, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result,
        json!({"sourceKey":"sample:links","statements":1,"columns":["Y"],"rows":[["d"]],"truncated":false})
    );
    let before: i64 = sqlx::query_scalar("select count(*) from datalog.event")
        .fetch_one(owner)
        .await
        .unwrap();
    let program = r#"start("a").
        reach(X,Y) :- home_link(X,Y).
        reach(X,Z) :- reach(X,Y), home_link(Y,Z).
        ?- start(X), reach(X,Y)."#;
    for (actor, limit, truncated, rows) in [
        (
            "alice",
            10,
            false,
            json!([["a", "b"], ["a", "c"], ["a", "d"]]),
        ),
        ("bob", 10, false, json!([["a", "b"], ["a", "c"]])),
        ("bob", 1, true, json!([["a", "b"]])),
    ] {
        let (status, result) = call(
            hub,
            actor,
            "agent",
            "POST",
            super::READ_PATH,
            json!({"program":program,"limit":limit}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        if !truncated {
            let req = text(actor, super::READ_PATH)
                .body(Body::from(program))
                .unwrap();
            let plain = crate::scoped_domain_pg_tests::send(hub, req).await;
            assert_eq!(plain, (status, result.clone()));
        }
        assert_eq!(
            result,
            json!({"columns":["X","Y"],"rows":rows,"truncated":truncated})
        );
    }
    for program in [
        "?- reach(X,Y).",
        "?- start(X).",
        "decl local(key:string). ?- local(X).",
        "home_link(X,Y) :- home_link(Y,X). ?- home_link(X,Y).",
        r#"home_link("x","y"). ?- home_link(X,Y)."#,
        r#"retract home_link("a","b"). ?- home_link(X,Y)."#,
        "?- home_link(X,Y). ?- home_link(Y,X).",
        "q(X,Y) :- home_link(X,Y).",
    ] {
        let (status, result) = call(
            hub,
            "alice",
            "agent",
            "POST",
            super::READ_PATH,
            json!({"program":program}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{program}: {result}");
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from datalog.event),
           (select count(*) from datalog.predicate where name in ('start','reach')),
           (select count(*) from datalog.event where source_key='sample:links' and kind='fact'
                and actor='user:alice' and actor_meta #>> '{claim,why}' is not null)",
    )
    .fetch_one(owner)
    .await
    .unwrap();
    assert_eq!(counts, (before, 0, 3));
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn native_programs_use_the_readers_facts_even_for_rules_and_events() {
    let (admin, database, owner, db, hub) = fixture("datalog").await;
    sqlx::raw_sql(
        "insert into graph.circle (id,home) values ('home',true);
         insert into graph.circle_ontology(circle,namespace) values ('home','home');
         insert into graph.circle_member(circle,principal,can_write,can_schema,agent_read,agent_write) values
            ('home','user:alice',true,true,true,true), ('home','user:bob',false,false,true,false),
            ('home','user:carol',true,false,true,true);"
    ).execute(&owner).await.unwrap();
    let example = r#"link("a","b"). link("b","c").
        reach(X,Y) :- link(X,Y).
        reach(X,Z) :- reach(X,Y), link(Y,Z).
        ?- reach("a",Y)."#;
    let (status, result) = call(
        &hub,
        "bob",
        "agent",
        "POST",
        super::READ_PATH,
        json!({"program":example}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result,
        json!({"columns":["Y"],"rows":[["b"],["c"]],"truncated":false})
    );
    let declarations = include_str!("../../examples/transcripts.dl");
    for _ in 0..2 {
        let result = apply(&hub, "alice", declarations, false).await;
        assert_eq!(result.0, StatusCode::OK, "{:?}", result.1);
    }
    for (user, program) in [
        ("carol", "decl home_rogue(x: string)."),
        ("alice", "decl foreign_rogue(x: string)."),
        ("bob", r#"home_segment("m","t","p",0)."#),
        ("alice", r#"home_total("m","forged",123)."#),
        (
            "alice",
            r#"home_segment("m","bad","p",0). home_segment("m","bad","p","oops")."#,
        ),
    ] {
        let result = apply(&hub, user, program, false).await;
        assert!(result.0.is_client_error(), "{:?}", result.1);
    }
    let mismatch = send(
        &hub,
        "alice",
        "query",
        json!({"query":"mutation { __typename }"}),
    )
    .await;
    assert!(mismatch["errors"].is_array());
    let schema = send(
        &hub,
        "alice",
        "query",
        json!({"query":"{ __schema { mutationType { name } } }"}),
    )
    .await;
    assert_eq!(schema, json!({"data":{"__schema":{"mutationType":null}}}));
    let rejected = send(
        &hub,
        "alice",
        "mutation",
        json!({"query":"mutation { applyDatalog }"}),
    )
    .await;
    assert_eq!(
        rejected["errors"][0]["message"],
        "Use write_datalog for writes"
    );
    // A failed assertion must also roll back a declaration in the same program.
    let bad = apply(
        &hub,
        "alice",
        r#"decl home_abort(x:string). home_abort("x"). home_abort("x")."#,
        false,
    )
    .await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "select exists(select from datalog.predicate where name='home_abort')"
        )
        .fetch_one(&owner)
        .await
        .unwrap()
    );
    let reserved = call(&hub,"alice","agent","POST",super::WRITE_PATH,json!({
        "program":r#"home_segment("m","early","p",0)."#,"circle":"home","sourceKey":"legacy:ticket:bad"
    })).await;
    assert_eq!(reserved.0, StatusCode::BAD_REQUEST);
    let ask = json!({"query":"{ changeCursor homeHasTranscript { meeting transcript } homeTotal { meeting transcript segments } }"});
    let before = send(&hub, "bob", "query", ask.clone()).await;
    assert_eq!(before["data"]["homeTotal"], json!([]), "{before}");
    let cursor = &before["data"]["changeCursor"];
    assert!(cursor.as_str().unwrap().starts_with("v2."));
    let shared = [("a", 14), ("b", 241)]
        .into_iter()
        .flat_map(|(part, len)| {
            (0..len).map(move |i| format!(r#"home_segment("m","teams","{part}",{i})."#))
        })
        .collect::<String>();
    for _ in 0..2 {
        for (program, private) in [
            (r#"home_segment("m","personal","g",0)."#, true),
            (shared.as_str(), false),
        ] {
            let result = apply(&hub, "alice", program, private).await;
            assert_eq!(result.0, StatusCode::OK, "{:?}", result.1);
        }
    }
    let peer = send(&hub, "bob", "query", ask.clone()).await;
    assert_eq!(
        peer["data"]["homeHasTranscript"],
        json!([{"meeting":"m","transcript":"teams"}]),
        "{peer}"
    );
    assert_eq!(
        peer["data"]["homeTotal"],
        json!([{"meeting":"m","transcript":"teams","segments":255}]),
        "{peer}"
    );
    let mine = send(&hub, "alice", "query", ask.clone()).await;
    assert_eq!(
        mine["data"]["homeHasTranscript"].as_array().unwrap().len(),
        2
    );
    assert!(
        mine["data"]["homeTotal"]
            .as_array()
            .unwrap()
            .contains(&json!({"meeting":"m","transcript":"personal","segments":1}))
    );
    let count: i64 = sqlx::query_scalar("select count(*) from datalog.event where kind='fact'")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(count, 256);
    let event = first_change(&hub, "bob", cursor).await;
    assert_eq!(
        event["data"]["changes"]["predicate"], "home_segment",
        "{event}"
    );
    let (secret, first_shared):(Vec<u8>, i64) = sqlx::query_as(
        "select secret,(select min(id) from datalog.event where kind='fact' and private_owner is null) from graph.event_cursor_key"
    ).fetch_one(&owner).await.unwrap();
    let reader = tx::Actor {
        id: "user:bob".into(),
        kind: "agent".into(),
        meta: None,
    };
    let delivered = crate::graph_events::DatalogCursor::new(&secret, &reader)
        .unwrap()
        .decode(event["data"]["changes"]["cursor"].as_str().unwrap())
        .unwrap();
    assert_eq!(delivered, first_shared);
    let direct = send(
        &hub,
        "bob",
        "query",
        json!({"query":"{ askDatalog(query:\"?- home_total(M,T,N).\") }"}),
    )
    .await;
    assert_eq!(
        direct["data"]["askDatalog"],
        json!({"columns":["M","T","N"],"rows":[["m","teams",255]],"truncated":false}),
        "{direct}"
    );
    let rejected = send(
        &hub,
        "alice",
        "query",
        json!({"query":"{ askDatalog(query:\"home_segment(1,2,3,4).\") }"}),
    )
    .await;
    assert!(rejected["errors"].is_array());
    let functional = r#"decl home_item(key: number). decl home_name(item: home_item, value: string) one.
        home_item(1). home_name(1,"old")."#;
    for program in [
        functional,
        r#"home_name(1,"new")."#,
        r#"home_name(1,"new")."#,
    ] {
        let out = apply(&hub, "alice", program, false).await;
        assert_eq!(out.0, StatusCode::OK, "{:?}", out.1);
    }
    let bad = apply(
        &hub,
        "alice",
        r#"home_name(1,"a"). home_name(1,"b")."#,
        false,
    )
    .await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);
    let nested = send(
        &hub,
        "bob",
        "query",
        json!({"query":"{ homeItem { id homeName } }"}),
    )
    .await;
    assert_eq!(
        nested["data"]["homeItem"],
        json!([{"id":1,"homeName":"new"}]),
        "{nested}"
    );
    for _ in 0..2 {
        let out = apply(&hub, "alice", r#"retract home_name(1,"new")."#, false).await;
        assert_eq!(out.0, StatusCode::OK, "{:?}", out.1);
    }
    let count:i64=sqlx::query_scalar("select count(*) from datalog.event where kind='fact' and predicate=(select id from datalog.predicate where name='home_name')").fetch_one(&owner).await.unwrap();
    assert_eq!(count, 4);
    plain_programs(&hub, &owner).await;
    let short = json!({"program":r#"discussed("AIM-1057", "5VE", 29).
        discussed("AIM-1119", "5VE", 30).
        meeting_ticket(M, T) :- discussed(T, M, _)."#});
    for user in ["bob", "carol", "alice", "alice"] {
        let (status, result) = call(
            &hub,
            user,
            "agent",
            "POST",
            super::WRITE_PATH,
            short.clone(),
        )
        .await;
        if user != "alice" {
            assert!(status.is_client_error());
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["statements"], 3);
        assert!(
            result["sourceKey"]
                .as_str()
                .unwrap()
                .starts_with("program:")
        );
    }
    let question = r#"?- meeting_ticket("5VE",T)."#;
    let (_, result) = call(
        &hub,
        "alice",
        "agent",
        "POST",
        super::READ_PATH,
        json!({"program":question}),
    )
    .await;
    let tickets = json!([["AIM-1057"], ["AIM-1119"]]);
    assert_eq!(result["rows"], tickets, "{result}");
    // The same facts with a final query replay under the same key. The event count below stays at 2.
    let (status, result) = call(
        &hub,
        "alice",
        "agent",
        "POST",
        super::WRITE_PATH,
        json!({"program":format!("{}\n{question}", short["program"].as_str().unwrap())}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["rows"], tickets, "{result}");
    assert_eq!(result["statements"], 3);
    let count:i64=sqlx::query_scalar("select count(*) from datalog.event where kind='fact' and predicate=(select id from datalog.predicate where name='home_discussed')").fetch_one(&owner).await.unwrap();
    assert_eq!(count, 2);
    let denied = first_change(&hub, "alice", cursor).await;
    assert!(denied["errors"].is_array(), "{denied}");
    sqlx::query("delete from graph.circle_member where principal='user:bob'")
        .execute(&owner)
        .await
        .unwrap();
    let (status, _) = call(
        &hub,
        "bob",
        "agent",
        "POST",
        super::PATH,
        json!({"operation":"query","request":ask}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database} with (force)"))
        .execute(&admin)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn circle_owner_controls_only_their_team() {
    for native in [false, true] {
        check_team_ownership(native).await;
    }
}

async fn check_team_ownership(native: bool) {
    let (admin, database, owner, db, hub) = fixture("owners").await;
    sqlx::raw_sql(
        "insert into graph.circle (id,home) values ('home',true);
        insert into graph.circle_member(circle,principal,agent_read) values
        ('home','user:alice',true),('home','user:bob',true);",
    )
    .execute(&owner)
    .await
    .unwrap();
    if native {
        let mut tx = owner.begin().await.unwrap();
        sqlx::raw_sql("set local hub.native_copy='isolated';set local hub.actor='fixture'; set local hub.actor_kind='seed'")
        .execute(&mut *tx).await.unwrap();
        sqlx::raw_sql(include_str!("native.sql"))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let write = |user: &'static str, circle: &str, key: &str, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":program,"circle":circle,"sourceKey":key}),
        )
    };
    let create = r#"hub_circle_create(0,"home")."#;
    for _ in 0..2 {
        let result = write("alice", "team", "create", create).await;
        assert_eq!(
            result,
            (
                StatusCode::OK,
                json!({"revision":1,"sourceKey":"create","statements":1})
            )
        );
    }
    let read = |user: &'static str, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            super::READ_PATH,
            json!({"program":program}),
        )
    };
    let parent = "?- hub_parent(C,P).";
    let team = r#"?- hub_member(U,"team")."#;
    let (status, mine) = read("alice", team).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine["rows"], json!([["user:alice"]]));
    assert_eq!(
        read("alice", parent).await.1["rows"],
        json!([["team", "home"]])
    );
    assert_eq!(read("bob", parent).await.1["rows"], json!([]));
    let gql = send(
        &hub,
        "alice",
        "query",
        json!({"query":"{hubBelongs(circle: \"team\") { principal circle }}"}),
    )
    .await;
    assert_eq!(
        gql["data"]["hubBelongs"],
        json!([{"principal":"user:alice","circle":"team"}]),
        "{gql}"
    );
    for forged in [
        r#"hub_member("user:bob","team")."#,
        "hub_belongs(U,C) :- hub_member(U,C).",
        r#"hub_parent("home","team")."#,
    ] {
        assert!(
            write("alice", "team", "forged", forged)
                .await
                .0
                .is_client_error()
        );
    }
    let grant = r#"hub_circle_member(1,"bob",true,true,false,true,true)."#;
    for (user, circle, fact) in [
        ("bob", "team", grant),
        (
            "alice",
            "team",
            r#"hub_circle_member(1,"mallory",true,true,true,true,true)."#,
        ),
        ("alice", "home", grant),
        ("bob", "team", r#"hub_circle_create(1,"home")."#),
        ("alice", "team", r#"hub_circle_revoke(1,"alice")."#),
        ("alice", "new", r#"hub_circle_create(1,"team")."#),
    ] {
        let result = write(user, circle, "deny", fact).await;
        assert_eq!(result.0, StatusCode::FORBIDDEN, "{fact}: {result:?}");
    }
    let ns: String =
        sqlx::query_scalar("select namespace from graph.circle_ontology where circle='team'")
            .fetch_one(&owner)
            .await
            .unwrap();
    let result = write(
        "alice",
        "team",
        "schema",
        &format!("decl {ns}_note(x: string)."),
    )
    .await;
    assert_eq!(result.0, StatusCode::OK, "{result:?}");
    let result = write("alice", "team", "grant", grant).await;
    assert_eq!(
        result,
        (
            StatusCode::OK,
            json!({"revision":2,"sourceKey":"grant","statements":1})
        )
    );
    assert_eq!(
        write("alice", "team", "stale", grant).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        write("bob", "team", "remove", r#"hub_circle_revoke(2,"alice")."#)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        write("alice", "team", "remove", r#"hub_circle_revoke(2,"bob")."#)
            .await
            .0,
        StatusCode::OK
    );
    let owner_grant = r#"hub_circle_member(3,"bob",true,true,true,true,true)."#;
    assert_eq!(
        write("alice", "team", "promote", owner_grant).await.0,
        StatusCode::OK
    );
    assert_eq!(read("bob", team).await.1["rows"], json!([["user:bob"]]));
    let transfer = r#"hub_circle_revoke(4,"alice")."#;
    assert_eq!(
        write("bob", "team", "handoff", transfer).await.0,
        StatusCode::OK
    );
    assert_eq!(
        write(
            "alice",
            "team",
            "takeback",
            r#"hub_circle_revoke(5,"bob")."#
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(read("alice", team).await.1["rows"], json!([]));
    assert_eq!(read("alice", parent).await.1["rows"], json!([]));
    let (status, current) = call(
        &hub,
        "bob",
        "agent",
        "POST",
        super::READ_PATH,
        json!({"program":"?- hub_policy_revision(R)."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_eq!(current["rows"], json!([[5]]));
    let (status, catalog) = call(&hub, "bob", "agent", "GET", "/api/ontology", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["member_policy_revision"], 5);
    assert!(catalog["circle_policy_revision"].is_null());
    let create = r#"hub_circle_create(5,"home"). ?- hub_policy_revision(R)."#;
    let created = write("bob", "other", "second", create).await;
    assert_eq!(created.0, StatusCode::OK, "{created:?}");
    assert_eq!(created.1["rows"], json!([[6]]), "{created:?}");
    let mut input = json!({"program":r#"discussed("AIM-1057","5VE",29)."#});
    for (circle, expected) in [
        (None, StatusCode::BAD_REQUEST),
        (Some("team"), StatusCode::OK),
    ] {
        if let Some(target) = circle {
            input["circle"] = json!(target);
        }
        let result = call(
            &hub,
            "bob",
            "agent",
            "POST",
            super::WRITE_PATH,
            input.clone(),
        )
        .await;
        assert_eq!(result.0, expected, "{result:?}");
    }
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database} with (force)"))
        .execute(&admin)
        .await
        .unwrap();
}
