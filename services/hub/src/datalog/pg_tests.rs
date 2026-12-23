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

/// Puts every statement of a program that names no circle in one circle.
pub(super) fn shared(circle: &str, program: &str) -> String {
    let (mut out, mut quoted, mut depth) = (String::new(), false, 0);
    let (mut head, mut escaped) = (true, false);
    let mut chars = program.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '{' => depth += 1,
            ')' | '}' => {
                depth -= 1;
                if head && depth == 0 && chars.peek() != Some(&'@') {
                    out.push_str(&format!("@{circle:?}"));
                }
                head &= depth > 0;
            }
            '?' => head = false,
            '.' if depth == 0 && !chars.peek().is_some_and(char::is_ascii_digit) => head = true,
            _ => {}
        }
    }
    out
}

async fn apply(hub: &Router, user: &str, program: &str, private: bool) -> (StatusCode, Value) {
    call(
        hub,
        user,
        "agent",
        "POST",
        super::WRITE_PATH,
        json!({
            "program":if private { program.into() } else { shared("home", program) }
        }),
    )
    .await
}

pub(super) async fn first_change(
    hub: &Router,
    user: &str,
    predicate: &str,
    cursor: &Value,
) -> Value {
    let body = json!({"operation":"subscription","request":{
        "query":"subscription($name:String!,$after:String!){ changes(predicate:$name, after:$after){predicate kind op cursor} }",
        "variables":{"name":predicate,"after":cursor}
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
    let made = write(r#"decl note(about:string, text:string)@"home"."#).await;
    assert_eq!(made.0, StatusCode::OK, "{made:?}");
    // One program: "a" is shared, "b" stays with its author.
    let program = r#"note("a","shared")@"home". note("b","mine")."#;
    for _ in 0..2 {
        let (status, result) = write(program).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result, json!({"statements":2,"private":1}));
    }
    let both = json!([["a", "shared"], ["b", "mine"]]);
    assert_eq!(notes("alice").await.1["rows"], both);
    assert_eq!(notes("bob").await.1["rows"], json!([["a", "shared"]]));
    for (program, expected) in [
        // A rule or a new predicate without a circle, no named circle, an unseen circle, one tuple twice.
        ("same(X) :- note(X,_).", StatusCode::BAD_REQUEST),
        (r#"fresh("a")@"home"."#, StatusCode::BAD_REQUEST),
        (r#"note("a","x")@C."#, StatusCode::BAD_REQUEST),
        (r#"note("a","x")@"x"."#, StatusCode::FORBIDDEN),
        (
            r#"retract note("a","shared")@"home". note("a","shared")@"home"."#,
            StatusCode::BAD_REQUEST,
        ),
        // A withdrawal must find its fact, and in its own audience.
        (r#"retract note("a","gone")@"home"."#, StatusCode::CONFLICT),
        (r#"retract note("a","shared")."#, StatusCode::CONFLICT),
        (r#"retract note("b","mine")@"home"."#, StatusCode::CONFLICT),
    ] {
        let result = write(program).await;
        assert_eq!(result.0, expected, "{program} {result:?}");
    }
    // A private fact has no circle.
    let (_, result) = post("alice", super::READ_PATH, "?- note(X,_)@C.").await;
    assert_eq!(result["rows"], json!([["a", "home"]]), "{result}");
    let (_, result) = post("alice", super::READ_PATH, "?- note(X,_), not note(X,_)@_.").await;
    assert_eq!(result["rows"], json!([["b"]]), "{result}");
    let (_, result) = write(r#"retract note("b","mine"). ?- note(X,_)."#).await;
    assert_eq!(result["rows"], json!([["a"]]), "{result}");
    // A value changes only from the value the program names, so one of two competing programs wins.
    let made =
        write(r#"decl state(job:string, is:string)@"home" one. state("j","queued")@"home"."#).await;
    assert_eq!(made.0, StatusCode::OK, "{made:?}");
    let take = |who| format!(r#"retract state("j","queued")@"home". state("j","{who}")@"home"."#);
    let (one, two) = (take("one"), take("two"));
    let (a, b) = tokio::join!(write(&one), write(&two));
    let mut codes = [a.0, b.0];
    codes.sort();
    assert_eq!(codes, [StatusCode::OK, StatusCode::CONFLICT], "{a:?} {b:?}");
    // In the circle it applies whatever source first recorded the fact, with no duplicates before that.
    sqlx::query("update datalog.fact set source_key='import' where args='[\"a\",\"shared\"]'")
        .execute(owner)
        .await
        .unwrap();
    for (program, rows) in [
        (
            r#"note("a","shared")@"home". ?- note(X,_)."#,
            json!([["a"]]),
        ),
        (
            r#"retract note("a","shared")@"home". ?- note(X,_)."#,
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
    let write = |program: &str, private: bool| json!({"program":if private { program.into() } else { shared("home", program) }});
    let links = r#"decl home_link(src:string,dst:string).
        home_link("a","b"). home_link("b","c")."#;
    for _ in 0..2 {
        for (program, private, count) in [(links, false, 3), (r#"home_link("c","d")."#, true, 1)] {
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
        let result = apply(&hub, "alice", declarations, true).await;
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
    let event = first_change(&hub, "bob", "home_total", cursor).await;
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
    assert_eq!(delivered.0, first_shared);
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
    for expected in [StatusCode::OK, StatusCode::CONFLICT] {
        let out = apply(&hub, "alice", r#"retract home_name(1,"new")."#, false).await;
        assert_eq!(out.0, expected, "{:?}", out.1);
    }
    let count:i64=sqlx::query_scalar("select count(*) from datalog.event where kind='fact' and predicate=(select id from datalog.predicate where name='home_name')").fetch_one(&owner).await.unwrap();
    assert_eq!(count, 4);
    plain_programs(&hub, &owner).await;
    default_audience(&hub, &owner).await;
    let short = json!({"program":self::shared("home", r#"decl discussed(t: string, m: string, n: number).
        discussed("AIM-1057", "5VE", 29).
        discussed("AIM-1119", "5VE", 30).
        meeting_ticket(M, T) :- discussed(T, M, _)."#)});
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
        assert_eq!(result["statements"], 4);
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
    assert_eq!(result["statements"], 4);
    let count:i64=sqlx::query_scalar("select count(*) from datalog.event where kind='fact' and predicate=(select id from datalog.predicate where name='home_discussed')").fetch_one(&owner).await.unwrap();
    assert_eq!(count, 2);
    let denied = first_change(&hub, "alice", "home_total", cursor).await;
    assert!(denied["errors"].is_array(), "{denied}");
    sqlx::query("delete from graph.circle_member where principal='user:bob'")
        .execute(&owner)
        .await
        .unwrap();
    // Without a circle the predicates of the circle no longer exist for the reader.
    let (status, result) = call(
        &hub,
        "bob",
        "agent",
        "POST",
        super::PATH,
        json!({"operation":"query","request":ask}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(
        result["errors"].is_array() && result["data"].is_null(),
        "{result}"
    );
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn circle_owner_controls_only_their_team() {
    let (admin, database, owner, db, hub) = fixture("owners").await;
    sqlx::raw_sql(
        "insert into graph.circle (id,home) values ('home',true);
        insert into graph.circle_member(circle,principal,agent_read) values
        ('home','user:alice',true),('home','user:bob',true);",
    )
    .execute(&owner)
    .await
    .unwrap();
    let write = |user: &'static str, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":program}),
        )
    };
    // A repeated program changes nothing, so it adds no revision.
    let create = r#"hub_parent("team","home")."#;
    for _ in 0..2 {
        let result = write("alice", create).await;
        assert_eq!(
            result,
            (StatusCode::OK, json!({"private":0,"statements":1}))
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
    let grants = r#"?- hub_grant(U,"team",R)."#;
    assert_eq!(
        read("alice", grants).await.1["rows"],
        json!(["agent_read", "agent_write", "owner", "schema", "write"].map(|r| ["user:alice", r]))
    );
    let grant =
        r#"hub_grant("user:bob","team","write"). hub_grant("user:bob","team","agent_read")."#;
    let refused = |user, program: String, expected| {
        let sent = write(user, &program);
        async move {
            let result = sent.await;
            assert_eq!(result.0, expected, "{program}: {result:?}");
        }
    };
    for program in [
        "hub_belongs(U,C) :- hub_member(U,C).",
        "hub_member(U,C) :- hub_parent(C,U).",
        r#"hub_grant("user:bob","team","admin")."#,
        r#"hub_grant("user:bob","team","owner")."#,
        r#"hub_grant("user:bob","team","agent_write")."#,
        r#"hub_member("bob","team")."#,
        r#"hub_member("user:bob","team",5)."#,
        r#"retract hub_member("user:bob","team"). hub_grant("user:bob","team","write")."#,
        r#"retract hub_parent("team","home")."#,
    ] {
        refused("alice", program.into(), StatusCode::BAD_REQUEST).await;
    }
    for (user, program) in [
        ("bob", grant),
        ("alice", r#"hub_member("user:mallory","team")."#),
        ("alice", r#"hub_member("user:bob","home")."#),
        ("alice", r#"hub_parent("home","team")."#),
        ("bob", r#"hub_parent("team","home")."#),
        ("alice", r#"retract hub_member("user:alice","team")."#),
        ("alice", r#"hub_parent("new","team")."#),
    ] {
        refused(user, program.into(), StatusCode::FORBIDDEN).await;
    }
    let ns: String =
        sqlx::query_scalar("select namespace from graph.circle_ontology where circle='team'")
            .fetch_one(&owner)
            .await
            .unwrap();
    let result = write(
        "alice",
        &shared("team", &format!("decl {ns}_note(x: string).")),
    )
    .await;
    assert_eq!(result.0, StatusCode::OK, "{result:?}");
    // The owner reads the whole roster as it was written. A member reads only their own part.
    let (status, result) = write("alice", &format!("{grant} {grants}")).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rows = result["rows"].as_array().unwrap();
    assert!(rows.contains(&json!(["user:bob", "write"])), "{result}");
    assert_eq!(rows.len(), 7, "{result}");
    let both = json!([["user:alice"], ["user:bob"]]);
    assert_eq!(read("alice", team).await.1["rows"], both);
    assert_eq!(read("bob", team).await.1["rows"], json!([["user:bob"]]));
    assert_eq!(
        read("bob", grants).await.1["rows"],
        json!([["user:bob", "agent_read"], ["user:bob", "write"]])
    );
    refused(
        "bob",
        r#"retract hub_member("user:alice","team")."#.into(),
        StatusCode::FORBIDDEN,
    )
    .await;
    // One right goes, the rest stay. Without the membership all of them go.
    for (program, rows) in [
        (
            r#"retract hub_grant("user:bob","team","write"). ?- hub_grant("user:bob","team",R)."#,
            json!([["agent_read"]]),
        ),
        (
            r#"retract hub_member("user:bob","team"). ?- hub_member("user:bob",C)."#,
            json!([]),
        ),
    ] {
        let (status, result) = write("alice", program).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["rows"], rows, "{program} {result}");
    }
    // One program hands the circle over, whatever the order of its facts.
    let transfer = format!(
        r#"retract hub_member("user:alice","team"). {grant} hub_grant("user:bob","team","owner").
           hub_grant("user:bob","team","agent_write"). hub_grant("user:bob","team","schema")."#
    );
    assert_eq!(write("alice", &transfer).await.0, StatusCode::OK);
    refused(
        "alice",
        r#"retract hub_member("user:bob","team")."#.into(),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(read("alice", team).await.1["rows"], json!([]));
    assert_eq!(read("alice", parent).await.1["rows"], json!([]));
    // A program can create a circle and write into it.
    let created = write(
        "bob",
        r#"hub_member("user:alice","other"). hub_parent("other","home"). decl memo(x: string)@"other". memo("a")@"other". ?- memo(X)@"other"."#,
    )
    .await;
    assert_eq!(created.0, StatusCode::OK, "{created:?}");
    assert_eq!(created.1["rows"], json!([["a"]]), "{created:?}");
    assert_eq!(created.1["private"], 0, "{created:?}");
    // A rule that others read cannot mention a predicate that the same program hides from them.
    let leak = write(
        "bob",
        r#"decl secret(x: string)@"team". leak(X)@"other" :- secret(X)."#,
    )
    .await;
    assert!(leak.1.to_string().contains("Hidden dependency"), "{leak:?}");
    // Nor the ID of a circle that they do not see.
    let leak = write("bob", r#"leak(X)@"other" :- memo(X)@"team"."#).await;
    assert!(leak.1.to_string().contains("Hidden dependency"), "{leak:?}");
    // An agent does not see the roster of a circle that its owner closed to agents.
    sqlx::query("update graph.circle_member set is_owner=true,can_write=true,agent_read=false where circle='home' and principal='user:bob'")
    .execute(&owner)
    .await
    .unwrap();
    let home = r#"?- hub_member(U,"home")."#;
    assert_eq!(read("bob", home).await.1["rows"], json!([]));
    let human = call(
        &hub,
        "bob",
        "human",
        "POST",
        super::READ_PATH,
        json!({"program":home}),
    )
    .await;
    assert_eq!(
        human.1["rows"],
        json!([["user:alice"], ["user:bob"]]),
        "{human:?}"
    );
    let write = |user, circle: &str, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            super::WRITE_PATH,
            json!({"program":shared(circle, program)}),
        )
    };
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
        let fact = format!("decl discussed(t: string, m: string, n: number). {fact}");
        let result = write("bob", circle, &fact).await;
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
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

/// A person without any right, and one without any circle, keep facts that only they and their agent read.
#[tokio::test]
#[ignore = "needs Aspire PostgreSQL"]
async fn everyone_writes_their_own_facts() {
    let (admin, database, owner, db, hub) = fixture("private").await;
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.circle values ('home',true),('team',false);
         insert into graph.circle_parent values ('team','home');
         insert into graph.circle_ontology(circle,namespace) values ('team','crew');
         insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write,can_schema,is_owner) values
           ('team','user:alice',true,true,true,true,true),('home','user:bob',false,true,false,false,false);
         insert into public.tickets(code,project,summary) values ('a','demo','Hidden');
         update graph.node set circle_labels=array['home'],writer_circle='home' where kind='ticket';
         commit;",
    )
    .execute(&owner)
    .await
    .unwrap();
    // A repeated seed keeps the predicate and the notes.
    for _ in 0..2 {
        let mut tx = owner.begin().await.unwrap();
        sqlx::raw_sql("set local hub.actor='fixture';set local hub.actor_kind='seed'")
            .execute(&mut *tx)
            .await
            .unwrap();
        super::declare_graph(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    let post = |user: &'static str, path, program: &str| {
        call(
            &hub,
            user,
            "agent",
            "POST",
            path,
            json!({"program":program}),
        )
    };
    let write = |user, program: &str| post(user, super::WRITE_PATH, program);
    let read = |user, program: &str| post(user, super::READ_PATH, program);
    let made = write("alice", r#"decl plan(x:string)@"team"."#).await;
    assert_eq!(made.0, StatusCode::OK, "{made:?}");

    let cursor = send(
        &hub,
        "mallory",
        "query",
        json!({"query":"{ changeCursor }"}),
    )
    .await["data"]["changeCursor"]
        .clone();
    // Nothing to deliver is a wait, not a refusal.
    let idle = first_change(&hub, "mallory", "hub_title", &cursor);
    let idle = tokio::time::timeout(std::time::Duration::from_secs(1), idle).await;
    assert!(idle.is_err(), "{idle:?}");
    let notes = "?- hub_note(X,T).";
    // The same note of two people does not collide, and a repeat adds nothing.
    for user in ["bob", "mallory", "mallory"] {
        let (status, result) =
            write(user, &format!(r#"hub_note("4r","call back"). {notes}"#)).await;
        assert_eq!(status, StatusCode::OK, "{user} {result}");
        assert_eq!(result["private"], 1, "{result}");
        assert_eq!(result["rows"], json!([["4r", "call back"]]), "{result}");
    }
    let change = first_change(&hub, "mallory", "hub_note", &cursor).await;
    assert_eq!(
        change["data"]["changes"]["predicate"], "hub_note",
        "{change}"
    );
    let events: i64 = sqlx::query_scalar("select count(*) from datalog.event where kind='fact'")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(events, 2);
    assert_eq!(read("alice", notes).await.1["rows"], json!([]));

    // The vocabulary gives a person without a circle no data of the installation.
    for program in [
        "?- hub_title(X,T).",
        "?- hub_name(X,N).",
        "?- hub_kind(X,K).",
        "?- hub_member(U,C).",
        "?- hub_precedes(X,Y).",
    ] {
        let (status, result) = read("mallory", program).await;
        assert_eq!(status, StatusCode::OK, "{program} {result}");
        assert_eq!(result["rows"], json!([]), "{program}");
    }
    assert_eq!(
        read("bob", "?- hub_title(X,T).").await.1["rows"][0][1],
        "Hidden"
    );
    for (user, program) in [
        // A shared fact, a ticket and a circle still need their rights. A hidden predicate stays unknown.
        ("bob", r#"hub_note("4r","all")@"home"."#),
        ("mallory", r#"hub_note("4r","all")@"home"."#),
        (
            "bob",
            r#"ticket(T)@"home". hub_title(T,"x"). hub_project(T,"demo")."#,
        ),
        ("mallory", r#"hub_parent("mine","home")."#),
        ("mallory", r#"decl own(x:string)@"home"."#),
        ("bob", r#"crew_plan("x")."#),
        ("mallory", r#"hub_status("4r","done")."#),
        ("bob", r#"retract hub_note("4r","call back")@"home"."#),
        ("alice", r#"retract hub_note("4r","call back")."#),
    ] {
        let (status, result) = write(user, program).await;
        assert!(
            status.is_client_error(),
            "{user} {program} {status} {result}"
        );
    }
    // The database refuses a fact of somebody else, whatever the service sends.
    let mut tx = db.begin().await.unwrap();
    sqlx::raw_sql("set local hub.actor='user:mallory'; set local hub.actor_kind='agent'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let forged = sqlx::query(
        "insert into datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
         select id,'[\"4r\",\"forged\"]',circle_labels,writer_circle,'user:bob','program' from datalog.predicate where name='hub_note'",
    )
    .execute(&mut *tx)
    .await
    .unwrap_err();
    assert_eq!(
        forged.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    drop(tx);
    let gone = write(
        "mallory",
        &format!(r#"retract hub_note("4r","call back"). {notes}"#),
    )
    .await;
    assert_eq!(gone.1["rows"], json!([]), "{gone:?}");
    assert_eq!(
        read("bob", notes).await.1["rows"],
        json!([["4r", "call back"]])
    );
    // Other routes still need a circle.
    let closed = call(&hub, "mallory", "human", "GET", "/api/people", Value::Null).await;
    assert_eq!(closed.0, StatusCode::FORBIDDEN, "{closed:?}");

    let sign_in = |user: &'static str, object: Option<&'static str>, fresh: bool| {
        let mut request = Request::post(crate::logins::SIGN_IN_PATH)
            .header("authorization", format!("Bearer {WEB}"))
            .header(callers::CALLER_HEADER, "hub-web")
            .header(tx::ACTOR_HEADER, format!("user:{user}"))
            .header(tx::ACTOR_KIND_HEADER, "human")
            .header("content-type", "application/json");
        if fresh {
            request = request.header(tx::FRESH_HEADER, "1");
        }
        if let Some(object) = object {
            request = request
                .header(
                    "x-hub-entra-tenant-id",
                    "ab000000-0000-4000-8000-000000000000",
                )
                .header("x-hub-entra-object-id", object);
        }
        let request = request
            .body(Body::from(r#"{"name":"New Person"}"#))
            .unwrap();
        let hub = hub.clone();
        async move {
            let response = hub.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    let (one, two) = (
        "ab000000-0000-4000-8000-000000000001",
        "ab000000-0000-4000-8000-000000000002",
    );
    assert_eq!(
        sign_in("mallory", None, true).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sign_in("mallory", Some(one), false).await.0,
        StatusCode::FORBIDDEN
    );
    let (a, b) = tokio::join!(
        sign_in("mallory", Some(one), true),
        sign_in("mallory", Some(one), true)
    );
    assert_eq!(a.0, StatusCode::OK, "{a:?}");
    assert_eq!(a, b);
    // One directory identity is one person, and another identity does not get the account of the first.
    assert_eq!(
        sign_in("carol", Some(one), true).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        sign_in("mallory", Some(two), true).await,
        (StatusCode::FORBIDDEN, json!({"error":"not_your_login"}))
    );
    // The link of a person without a circle is their own provenance.
    let mut tx = db.begin().await.unwrap();
    let mallory = tx::Actor {
        id: "user:mallory".into(),
        kind: "agent".into(),
        meta: None,
    };
    let handle = tx::set_actor(&mut tx, &mallory).await.unwrap();
    assert_eq!(a.1["handle"].as_str(), handle.as_deref());
    drop(tx);
    // Somebody added by hand earlier is not registered twice.
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.node(kind,key) values ('person','bob');
         insert into graph.person(node_id,handle,name,email) select id,'bob','Bob','Bob@example.com' from graph.node where key='bob';
         commit;",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        sign_in("bob", Some(two), true).await,
        (StatusCode::OK, json!({"handle":null}))
    );
    let state: (i64, i64, bool) = sqlx::query_as(
        "select (select count(*) from graph.person), (select count(*) from graph.person_login),
            exists(select from graph.circle_member where principal in ('user:mallory','user:carol'))",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(state, (2, 1, false));
    let hidden: bool = sqlx::query_scalar(
        "select bool_and(circle_labels is null and writer_circle is null) from graph.node where kind='person'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(hidden);
    assert_eq!(
        read("mallory", "?- hub_name(X,N).").await.1["rows"],
        json!([])
    );

    drop(hub);
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {database}")))
        .execute(&admin)
        .await
        .unwrap();
}
