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
            "program":if private { program.into() } else { format!(r#"in_circle(_,"home"). {program}"#) }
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

async fn default_audience(hub: &Router, owner: &sqlx::PgPool) {
    let post = |user: &'static str, path, program: &str| {
        call(hub, user, "agent", "POST", path, json!({"program":program}))
    };
    let notes = |user| post(user, super::READ_PATH, "?- home_note(X,T).");
    let write = |program| post("alice", super::WRITE_PATH, program);
    let made = write(r#"in_circle(_,"home"). decl note(about:string, text:string)."#).await;
    assert_eq!(made.0, StatusCode::OK, "{made:?}");
    // One program: "a" is shared, "b" stays with its author.
    let program = r#"in_circle("a","home"). note("a","shared"). note("b","mine")."#;
    for _ in 0..2 {
        let (status, result) = write(program).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result, json!({"statements":2,"private":1}));
    }
    let both = json!([["a", "shared"], ["b", "mine"]]);
    assert_eq!(notes("alice").await.1["rows"], both);
    assert_eq!(notes("bob").await.1["rows"], json!([["a", "shared"]]));
    for (program, expected) in [
        // Nothing to move, no object for a rule, two circles for one object, an unseen circle.
        (r#"in_circle("a","home")."#, StatusCode::BAD_REQUEST),
        (
            r#"in_circle("c","home"). note("a","x")."#,
            StatusCode::BAD_REQUEST,
        ),
        ("same(X) :- note(X,_).", StatusCode::BAD_REQUEST),
        (
            r#"in_circle("a","home"). in_circle("a","x"). note("a","x")."#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"in_circle("a",C). note("a","x")."#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"in_circle("a","x"). note("a","x")."#,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let result = write(program).await;
        assert_eq!(result.0, expected, "{program} {result:?}");
    }
    // Without a circle a withdrawal reaches private facts only.
    let (_, result) =
        write(r#"retract note("a","shared"). retract note("b","mine"). ?- note(X,_)."#).await;
    assert_eq!(result["rows"], json!([["a"]]), "{result}");
    // In the circle it applies whatever source first recorded the fact, with no duplicates before that.
    sqlx::query("update datalog.fact set source_key='import' where args='[\"a\",\"shared\"]'")
        .execute(owner)
        .await
        .unwrap();
    for (program, rows) in [
        (
            r#"in_circle(_,"home"). note("a","shared"). ?- note(X,_)."#,
            json!([["a"]]),
        ),
        (
            r#"in_circle("a","home"). retract note("a","shared"). ?- note(X,_)."#,
            json!([]),
        ),
    ] {
        let (_, result) = write(program).await;
        assert_eq!(result["rows"], rows, "{result}");
    }
    let count: i64 = sqlx::query_scalar("select count(*) from datalog.fact where args->>0 in ('a','b') and args->>1 in ('shared','mine')")
        .fetch_one(owner)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

async fn plain_programs(hub: &Router, owner: &sqlx::PgPool) {
    let write = |program: &str, private: bool| {
        let circle = if private {
            ""
        } else {
            r#"in_circle(_,"home"). "#
        };
        json!({"program":format!("{circle}{program}")})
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
                json!({"statements":count,"private":u8::from(private)})
            );
        }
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
        json!({"statements":1,"private":1,"columns":["Y"],"rows":[["d"]],"truncated":false})
    );
    let before: i64 = sqlx::query_scalar("select count(*) from datalog.event")
        .fetch_one(owner)
        .await
        .unwrap();
    let program = r#"start("a").
        reach(X,Y) :- home_link(X,Y).
        reach(X,Z) :- reach(X,Y), home_link(Y,Z).
        ?- start(X), reach(X,Y)."#;
    for (actor, rows) in [
        ("alice", json!([["a", "b"], ["a", "c"], ["a", "d"]])),
        ("bob", json!([["a", "b"], ["a", "c"]])),
    ] {
        let (status, result) = call(
            hub,
            actor,
            "agent",
            "POST",
            super::READ_PATH,
            json!({"program":program}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(
            result,
            json!({"columns":["X","Y"],"rows":rows,"truncated":false})
        );
    }
    let many: String = (0..101).map(|i| format!("n({i}). ")).collect();
    let (_, result) = call(
        hub,
        "bob",
        "agent",
        "POST",
        super::READ_PATH,
        json!({"program":format!("{many} ?- n(X).")}),
    )
    .await;
    assert_eq!(result["rows"].as_array().unwrap().len(), 100);
    assert_eq!(result["truncated"], true);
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
           (select count(*) from datalog.event where payload->>0 in ('a','b','c') and source_key='program' and kind='fact'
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
    for field in ["circle", "sourceKey", "private", "claim", "limit"] {
        let mut old = json!({"program":r#"home_segment("m","early","p",0)."#});
        old[field] = json!("home");
        let refused = call(&hub, "alice", "agent", "POST", super::WRITE_PATH, old).await;
        assert!(refused.0.is_client_error(), "{field}");
    }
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
    default_audience(&hub, &owner).await;
    let short = json!({"program":r#"in_circle(_, "home"). discussed("AIM-1057", "5VE", 29).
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
    // The same facts with a final query replay. The event count below stays at 2.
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
    let write = |user: &'static str, circle: &str, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":format!(r#"in_circle(_,"{circle}"). {program}"#)}),
        )
    };
    let create = r#"hub_circle_create(0,"home")."#;
    for _ in 0..2 {
        let result = write("alice", "team", create).await;
        assert_eq!(
            result,
            (StatusCode::OK, json!({"revision":1,"statements":1}))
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
        assert!(write("alice", "team", forged).await.0.is_client_error());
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
        let result = write(user, circle, fact).await;
        assert_eq!(result.0, StatusCode::FORBIDDEN, "{fact}: {result:?}");
    }
    let ns: String =
        sqlx::query_scalar("select namespace from graph.circle_ontology where circle='team'")
            .fetch_one(&owner)
            .await
            .unwrap();
    let result = write("alice", "team", &format!("decl {ns}_note(x: string).")).await;
    assert_eq!(result.0, StatusCode::OK, "{result:?}");
    let result = write("alice", "team", grant).await;
    assert_eq!(
        result,
        (StatusCode::OK, json!({"revision":2,"statements":1}))
    );
    assert_eq!(
        write(
            "alice",
            "team",
            r#"hub_circle_member(1,"bob",true,true,true,true,true)."#
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        write("bob", "team", r#"hub_circle_revoke(2,"alice")."#)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        write("alice", "team", r#"hub_circle_revoke(2,"bob")."#)
            .await
            .0,
        StatusCode::OK
    );
    let owner_grant = r#"hub_circle_member(3,"bob",true,true,true,true,true)."#;
    assert_eq!(write("alice", "team", owner_grant).await.0, StatusCode::OK);
    assert_eq!(read("bob", team).await.1["rows"], json!([["user:bob"]]));
    let transfer = r#"hub_circle_revoke(4,"alice")."#;
    assert_eq!(write("bob", "team", transfer).await.0, StatusCode::OK);
    assert_eq!(
        write("alice", "team", r#"hub_circle_revoke(5,"bob")."#)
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
    let created = write("bob", "other", create).await;
    assert_eq!(created.0, StatusCode::OK, "{created:?}");
    assert_eq!(created.1["rows"], json!([[6]]), "{created:?}");
    let direct = |program: &str| {
        call(
            &hub,
            "bob",
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":program}),
        )
    };
    let fact = r#"discussed("AIM-1057","5VE",29)."#;
    assert_eq!(direct(fact).await.0, StatusCode::BAD_REQUEST);
    for circle in ["team", "other"] {
        let result = write("bob", circle, fact).await;
        assert_eq!(result.0, StatusCode::OK, "{circle} {result:?}");
    }
    // Both circles now have the short name. The named circle decides, otherwise it is ambiguous.
    let (status, result) = direct(fact).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(result.to_string().contains("full name"), "{result}");
    let only = write(
        "bob",
        "other",
        r#"retract discussed("AIM-1057","5VE",29). ?- discussed(T,_,_)."#,
    )
    .await;
    assert_eq!(only.1["rows"], json!([]), "{only:?}");
    let kept = write(
        "bob",
        "team",
        r#"discussed("AIM-1","5VE",1). ?- discussed(T,_,_)."#,
    )
    .await;
    assert_eq!(kept.1["rows"], json!([["AIM-1"], ["AIM-1057"]]), "{kept:?}");
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database} with (force)"))
        .execute(&admin)
        .await
        .unwrap();
}
