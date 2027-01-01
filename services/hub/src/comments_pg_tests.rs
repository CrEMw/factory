//! The discussion, the kept texts and the inbox through the API and Datalog, for readers of different circles.
use crate::scoped_domain_pg_tests::{call, fixture};
use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn ok(hub: &Router, user: &str, kind: &str, method: &str, path: &str, body: Value) -> Value {
    let (status, out) = call(hub, user, kind, method, path, body).await;
    assert!(
        status.is_success(),
        "{user} {kind} {method} {path}: {status} {out}"
    );
    out
}

async fn refused(
    hub: &Router,
    user: &str,
    kind: &str,
    method: &str,
    path: &str,
    body: Value,
) -> StatusCode {
    let (status, out) = call(hub, user, kind, method, path, body).await;
    assert!(
        status.is_client_error(),
        "{user} {kind} {method} {path}: {status} {out}"
    );
    status
}

/// A person of the home circle with a bound login of the same name.
async fn person(owner: &PgPool, name: &str, aliases: &[&str], object: &str) {
    let mut tx = owner.begin().await.unwrap();
    sqlx::query(
        "select set_config('hub.actor', 'user:' || $1, true), set_config('hub.actor_kind', 'human', true), \
                set_config('hub.fresh', 'on', true), set_config('hub.entra_tenant_id', $2, true), \
                set_config('hub.entra_object_id', $3, true), set_config('test.aliases', $4, true)",
    )
    .bind(name)
    .bind("aa000000-0000-4000-8000-000000000001")
    .bind(object)
    .bind(aliases.join(" "))
    .execute(&mut *tx)
    .await
    .unwrap();
    for sql in [
        "with n as (insert into graph.node (kind, key, circle_labels, writer_circle) values ('person', $1, array['home'], 'home') returning id) \
         insert into graph.person (node_id, handle, name, aliases) select id, $1, $1, string_to_array(current_setting('test.aliases'), ' ') from n",
        "insert into graph.person_directory_identity (handle, tenant_id, object_id, registered_by, registered_kind) \
         select $1, current_setting('hub.entra_tenant_id')::uuid, current_setting('hub.entra_object_id')::uuid, 'user:admin', 'human'",
        "insert into graph.person_login (user_id, handle) values ($1, $1)",
    ] {
        sqlx::query(sql).bind(name).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
}

/// Reason and ticket of each unread notification, newest first, and the number of them.
async fn unread(hub: &Router, user: &str) -> Vec<(String, String)> {
    let inbox = ok(hub, user, "human", "GET", "/api/notifications", Value::Null).await;
    let items: Vec<_> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["read"] == false)
        .map(|n| {
            (
                n["reason"].as_str().unwrap().to_owned(),
                n["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(inbox["unread"], items.len(), "{inbox}");
    items
}

async fn clear(hub: &Router, user: &str) {
    let inbox = ok(hub, user, "human", "GET", "/api/notifications", Value::Null).await;
    let ids: Vec<_> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].clone())
        .collect();
    ok(
        hub,
        user,
        "human",
        "POST",
        "/api/notifications/read",
        json!({ "ids": ids }),
    )
    .await;
    assert!(unread(hub, user).await.is_empty());
}

fn heard(reason: &str, code: &str) -> Vec<(String, String)> {
    vec![(reason.to_owned(), code.to_owned())]
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn discussion_texts_and_inbox_follow_the_circles() {
    let (admin, database, owner, db, hub) = fixture("discussion").await;
    sqlx::raw_sql(
        "begin; set local hub.actor='fixture'; set local hub.actor_kind='seed';
         insert into graph.circle values ('home',true),('secret',false);
         insert into graph.circle_parent values ('secret','home');
         insert into graph.circle_member(circle,principal,can_write,agent_read,agent_write,can_schema,is_owner) values
           ('home','user:alice',true,true,true,false,false),('home','user:bob',true,true,true,false,false),
           ('home','user:carol',false,true,false,false,false),('secret','user:alice',true,true,true,false,false);
         insert into public.tickets(code,project,summary,body) values ('a','demo','First','one'),('s','demo','Secret','');
         update graph.node n set circle_labels=array[c.circle],writer_circle=c.circle
           from (select g.node_id as id, case t.code when 's' then 'secret' else 'home' end as circle
             from graph.ticket g join public.tickets t on t.seq=g.ticket_seq) c where c.id=n.id;
         commit;",
    )
    .execute(&owner)
    .await
    .unwrap();
    for (name, aliases, object) in [
        ("alice", &[][..], "bb000000-0000-4000-8000-000000000001"),
        (
            "bob",
            &["bob.b"][..],
            "bb000000-0000-4000-8000-000000000002",
        ),
        (
            "carol",
            &["bob.c", "\u{411}\u{43e}\u{431}"][..],
            "bb000000-0000-4000-8000-000000000003",
        ),
    ] {
        person(&owner, name, aliases, object).await;
    }

    let seeds = crate::seed::Seeds {
        datalog: Some(r#"{"graph":"classified"}"#.into()),
        ..Default::default()
    };
    sqlx::query("insert into graph.circle_ontology(circle,namespace) values ('home','factory')")
        .execute(&owner)
        .await
        .unwrap();
    crate::seed::apply_domain(&owner, &seeds).await.unwrap();

    // Texts. Each change keeps the text before it; the text after it is the next one that was kept, or the current one.
    for body in ["two", "", "three"] {
        ok(
            &hub,
            "alice",
            "human",
            "PATCH",
            "/api/tickets/a",
            json!({ "body": body }),
        )
        .await;
    }
    let history = ok(
        &hub,
        "carol",
        "human",
        "GET",
        "/api/tickets/a/history",
        Value::Null,
    )
    .await;
    let versions: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["field"] == "body")
        .map(|r| r["version"].as_i64().unwrap())
        .collect();
    let text = |user: &'static str, code: &str, id: i64| {
        let path = format!("/api/tickets/{code}/history/{id}");
        let hub = &hub;
        async move {
            let (status, mut text) = call(hub, user, "human", "GET", &path, Value::Null).await;
            if status.is_success() {
                let change = text.as_object_mut().unwrap();
                assert!(change.remove("at").is_some());
                assert_eq!(change.remove("author"), Some(json!("alice")));
            }
            (status, text)
        }
    };
    for (id, before, after) in [
        (versions[0], "", "three"),
        (versions[1], "two", ""),
        (versions[2], "one", "two"),
    ] {
        assert_eq!(
            text("carol", "a", id).await,
            (StatusCode::OK, json!({"before": before, "after": after}))
        );
    }
    // A change belongs to its ticket, and a text that was not kept is not replaced by another one.
    assert_eq!(
        text("alice", "s", versions[0]).await.0,
        StatusCode::NOT_FOUND
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "begin; set local session_replication_role = replica;
         update public.ticket_change set body_before = null where id = {}; commit;",
        versions[1]
    )))
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        text("alice", "a", versions[1]).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        text("alice", "a", versions[2]).await.1,
        json!({"before": "one", "after": null})
    );

    // Discussion. Readers read, writers write, the author withdraws, and a person withdraws what their agent wrote.
    let comments = "/api/tickets/a/comments";
    let say = |text: &str| json!({ "text": text });
    ok(
        &hub,
        "alice",
        "human",
        "POST",
        comments,
        say(" Payments are late "),
    )
    .await;
    ok(&hub, "bob", "agent", "POST", comments, say("Agent note")).await;
    assert_eq!(
        refused(&hub, "alice", "human", "POST", comments, say("  ")).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        refused(&hub, "carol", "human", "POST", comments, say("x")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        refused(
            &hub,
            "bob",
            "human",
            "GET",
            "/api/tickets/s/comments",
            Value::Null
        )
        .await,
        StatusCode::NOT_FOUND
    );
    let seen = ok(&hub, "carol", "human", "GET", comments, Value::Null).await;
    assert_eq!(seen["writable"], false);
    assert_eq!(seen["comments"][0]["text"], "Payments are late");
    assert_eq!(seen["comments"][0]["mine"], false);
    let own = ok(&hub, "bob", "human", "GET", comments, Value::Null).await;
    assert_eq!(own["comments"][1]["kind"], "agent");
    assert_eq!(own["comments"][1]["mine"], true);
    let id = |n: usize| format!("{comments}/{}", own["comments"][n]["id"]);
    assert_eq!(
        refused(&hub, "bob", "human", "DELETE", &id(0), Value::Null).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        refused(&hub, "alice", "agent", "DELETE", &id(0), Value::Null).await,
        StatusCode::FORBIDDEN
    );
    ok(&hub, "bob", "human", "DELETE", &id(1), Value::Null).await;
    assert_eq!(
        refused(&hub, "bob", "human", "DELETE", &id(1), Value::Null).await,
        StatusCode::NOT_FOUND
    );

    // The same discussion in Datalog and in both searches. Datalog names a ticket by its object ID.
    let id: String = sqlx::query_scalar(
        "select graph.short_id(node_id) from graph.ticket g join public.tickets t on t.seq=g.ticket_seq where t.code='a'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let write = |user: &'static str, program: &str| {
        let body = json!({ "program": program.replace("$A", &id) });
        let hub = &hub;
        async move { call(hub, user, "agent", "POST", crate::datalog::WRITE_PATH, body).await }
    };
    // The same fact twice is one comment.
    for _ in 0..2 {
        let (status, out) = write("bob", r#"hub_comment("$A", "From Datalog")."#).await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    let (status, _) = write("carol", r#"hub_comment("$A", "No")."#).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = write("bob", r#"retract hub_comment("$A", "Payments are late")."#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let read = |program: &str| {
        let body = json!({ "program": program.replace("$A", &id) });
        let hub = &hub;
        async move {
            ok(
                hub,
                "carol",
                "human",
                "POST",
                crate::datalog::READ_PATH,
                body,
            )
            .await
        }
    };
    let rows = read(r#"?- hub_discussion("$A", At, Who, Kind, Text)."#).await;
    assert_eq!(rows["rows"].as_array().unwrap().len(), 2, "{rows}");
    let rows = read(r#"?- hub_text_before("$A", "body", At, Who, Text)."#).await;
    assert_eq!(rows["rows"].as_array().unwrap().len(), 1, "{rows}");
    let found = ok(
        &hub,
        "carol",
        "human",
        "GET",
        "/api/ticket-page?q=payment",
        Value::Null,
    )
    .await;
    assert_eq!(found["items"][0]["code"], "a");
    let found = read_graphql(&hub, r#"{ search(text: "payment") { code } }"#).await;
    assert_eq!(found["data"]["search"], json!([{"code": "a"}]));
    let (status, out) = write("bob", r#"retract hub_comment("$A", "From Datalog")."#).await;
    assert_eq!(status, StatusCode::OK, "{out}");

    // Inbox. Bob commented before, so he hears of the next comment only through what is left of his: nothing.
    for user in ["alice", "bob", "carol"] {
        clear(&hub, user).await;
    }
    ok(
        &hub,
        "alice",
        "human",
        "POST",
        comments,
        say("@bob.b look, mail x@carol.example"),
    )
    .await;
    assert_eq!(unread(&hub, "bob").await, heard("mentioned", "a"));
    assert!(unread(&hub, "carol").await.is_empty());
    assert!(
        unread(&hub, "alice").await.is_empty(),
        "nobody hears of their own change"
    );
    // The whole name counts: this is an alias of Carol, not Bob and a full stop. Letters of any script, in any case.
    for name in ["@bob.c", "(@\u{431}\u{43e}\u{431}.)"] {
        clear(&hub, "bob").await;
        ok(&hub, "alice", "human", "POST", comments, say(name)).await;
        assert_eq!(
            unread(&hub, "carol").await,
            heard("mentioned", "a"),
            "{name}"
        );
        assert!(unread(&hub, "bob").await.is_empty(), "{name}");
        clear(&hub, "carol").await;
    }
    // An agent reads the inbox of its person and cannot clear it.
    let read_it = json!({"ids": [1]});
    assert_eq!(
        refused(
            &hub,
            "bob",
            "agent",
            "POST",
            "/api/notifications/read",
            read_it
        )
        .await,
        StatusCode::FORBIDDEN
    );
    clear(&hub, "bob").await;
    // An answer reaches those who wrote before. A mention in the text is told once, however often the text changes.
    ok(&hub, "bob", "human", "POST", comments, say("Done")).await;
    assert_eq!(unread(&hub, "alice").await, heard("comment", "a"));
    for body in ["Ask @carol", "Ask @carol today"] {
        ok(
            &hub,
            "alice",
            "human",
            "PATCH",
            "/api/tickets/a",
            json!({ "body": body }),
        )
        .await;
    }
    assert_eq!(unread(&hub, "carol").await, heard("mentioned", "a"));
    // The new assignee, then the assignee on a new status.
    ok(
        &hub,
        "alice",
        "human",
        "PATCH",
        "/api/tickets/a",
        json!({"assignee": "bob"}),
    )
    .await;
    assert_eq!(unread(&hub, "bob").await, heard("assigned", "a"));
    clear(&hub, "bob").await;
    ok(
        &hub,
        "alice",
        "human",
        "PATCH",
        "/api/tickets/a",
        json!({"status": "doing"}),
    )
    .await;
    assert_eq!(unread(&hub, "bob").await, heard("status", "a"));
    // A ticket that the person may not see never shows in the inbox, and the number says nothing of it either.
    clear(&hub, "bob").await;
    ok(
        &hub,
        "alice",
        "human",
        "POST",
        "/api/tickets/s/comments",
        say("@bob secret"),
    )
    .await;
    assert!(unread(&hub, "bob").await.is_empty());

    drop(hub);
    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {database}")))
        .execute(&admin)
        .await
        .unwrap();
}

async fn read_graphql(hub: &Router, query: &str) -> Value {
    let body = json!({"operation": "query", "request": {"query": query}});
    ok(hub, "carol", "human", "POST", crate::datalog::PATH, body).await
}
