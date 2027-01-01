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
    attention(&hub, &owner, &id).await;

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

/// Who holds a ticket, whom it waits for, when it is due, and the changes as facts (migration 1060).
async fn attention(hub: &Router, owner: &PgPool, id: &str) {
    let write = |user: &'static str, program: &str| {
        let body = json!({ "program": program.replace("$A", id) });
        async move { call(hub, user, "agent", "POST", crate::datalog::WRITE_PATH, body).await }
    };
    let rows = |program: &str| {
        let body = json!({ "program": program.replace("$A", id) });
        async move {
            let path = crate::datalog::READ_PATH;
            ok(hub, "carol", "human", "POST", path, body).await["rows"].clone()
        }
    };
    let page = |query: &'static str| async move {
        let path = format!("/api/ticket-page?{query}");
        let page = ok(hub, "carol", "human", "GET", &path, Value::Null).await;
        let codes = page["items"].as_array().unwrap().iter();
        codes
            .map(|t| t["code"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for user in ["alice", "bob", "carol"] {
        clear(hub, user).await;
    }

    // The agent of Bob takes the ticket and asks Bob. His own agent acts under his login, and he hears of it all the same.
    let take = r#"retract hub_status("$A","doing"). hub_status("$A","open")."#;
    assert_eq!(write("bob", take).await.0, StatusCode::OK);
    let take =
        r#"retract hub_status("$A","open"). hub_status("$A","doing"). hub_waiting("$A","bob")."#;
    let (status, out) = write("bob", take).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        rows(r#"?- hub_holder("$A",Who,Session,_)."#).await,
        json!([["bob", "s-1"]])
    );
    assert_eq!(unread(hub, "bob").await, heard("waiting", "a"));
    for query in ["waiting=bob", "waiting=any", "holder=bob"] {
        assert_eq!(page(query).await, ["a"], "{query}");
    }
    for query in ["waiting=carol", "holder=alice", "quiet=1", "overdue=true"] {
        assert!(page(query).await.is_empty(), "{query}");
    }
    let ticket = ok(hub, "carol", "human", "GET", "/api/tickets/a", Value::Null).await;
    assert_eq!(ticket["holder"]["session"], "s-1");

    // Only the person ends the wait with an answer: not the agent, and not somebody else.
    let comments = "/api/tickets/a/comments";
    for (user, kind, waits) in [
        ("bob", "agent", true),
        ("alice", "human", true),
        ("bob", "human", false),
    ] {
        ok(hub, user, kind, "POST", comments, json!({"text": kind})).await;
        assert_eq!(
            !page("waiting=bob").await.is_empty(),
            waits,
            "{user} {kind}"
        );
    }
    // The answer counts as a change: an edit begun before it cannot put the wait back.
    let stale = json!({"waiting_for": "bob", "if_updated_at": ticket["updated_at"]});
    let path = "/api/tickets/a";
    assert_eq!(
        refused(hub, "alice", "human", "PATCH", path, stale).await,
        StatusCode::CONFLICT
    );
    // A person who left stays on the ticket, and nobody can be asked anew.
    let gone =
        json!({"handle": "gone", "name": "Gone", "email": null, "aliases": [], "is_agent": false});
    ok(hub, "alice", "human", "POST", "/api/people", gone).await;
    ok(
        hub,
        "alice",
        "human",
        "PATCH",
        path,
        json!({"waiting_for": "gone"}),
    )
    .await;
    let retire = "update graph.node set retired_at = now(), retire_reason = 'test' where kind = 'person' and key = 'gone'";
    let retired = sqlx::query(retire).execute(owner).await.unwrap();
    assert_eq!(retired.rows_affected(), 1);
    let same = json!({"waiting_for": "gone", "priority": "p1"});
    ok(hub, "alice", "human", "PATCH", path, same.clone()).await;
    ok(
        hub,
        "alice",
        "human",
        "PATCH",
        path,
        json!({"waiting_for": null}),
    )
    .await;
    assert_eq!(
        refused(hub, "alice", "human", "PATCH", path, same).await,
        StatusCode::CONFLICT
    );
    clear(hub, "bob").await;
    // A finished ticket waits for nobody, and nobody holds it.
    let finish = r#"hub_waiting("$A","alice"). ?- hub_waiting("$A",W)."#;
    assert_eq!(write("bob", finish).await.1["rows"], json!([["alice"]]));
    for (program, status) in [
        (r#"hub_waiting("$A","nobody")."#, StatusCode::BAD_REQUEST),
        (r#"hub_due("$A","2027-02-30")."#, StatusCode::BAD_REQUEST),
        (r#"hub_due("$A","0000-01-01")."#, StatusCode::BAD_REQUEST),
        (r#"hub_due("$A","2027-2-3")."#, StatusCode::BAD_REQUEST),
        (r#"hub_status("$A","done")."#, StatusCode::OK),
    ] {
        assert_eq!(write("bob", program).await.0, status, "{program}");
    }
    assert_eq!(rows(r#"?- hub_waiting("$A",W)."#).await, json!([]));
    assert_eq!(rows(r#"?- hub_holder("$A",W,S,T)."#).await, json!([]));

    // A due date reminds once, and again after it moved. A date far ahead is silent.
    let patch = |body: Value| ok(hub, "alice", "human", "PATCH", "/api/tickets/a", body);
    patch(json!({"status": "open", "assignee": "bob"})).await;
    clear(hub, "bob").await;
    for (day, reminded) in [
        ("2999-01-01", false),
        ("2026-01-01", true),
        ("2026-01-02", true),
    ] {
        patch(json!({ "due_on": day })).await;
        let expected = if reminded { heard("due", "a") } else { vec![] };
        for _ in 0..2 {
            assert_eq!(unread(hub, "bob").await, expected, "{day}");
        }
        clear(hub, "bob").await;
    }
    assert!(unread(hub, "carol").await.is_empty());
    assert_eq!(page("overdue=true").await, ["a"]);
    let bad = refused(
        hub,
        "alice",
        "human",
        "PATCH",
        "/api/tickets/a",
        json!({"due_on": "soon"}),
    )
    .await;
    assert_eq!(bad, StatusCode::BAD_REQUEST);

    // New tickets take both, and the journal is readable as facts.
    let new = r#"ticket(T)@"home". hub_title(T,"New"). hub_project(T,"demo"). hub_due(T,"2030-05-06"). hub_waiting(T,"carol").
        ?- hub_due(T,D), hub_waiting(T,W), ticket(T)."#;
    let (status, out) = write("bob", new).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(unread(hub, "carol").await.len(), 1);
    assert_eq!(
        rows(r#"?- hub_change("$A",_,"due",Who,"human","",Old,"2026-01-02"), hub_due("$A",D)."#)
            .await,
        json!([["alice", "2026-01-01", "2026-01-02"]])
    );
    assert_eq!(
        rows(r#"?- hub_change("$A",_,"status","bob",_,S,"open","doing")."#).await,
        json!([["s-1"]])
    );
    let recent =
        r#"?- hub_updated(T,At), At > "2026-01-01", hub_created(T,Made), Made <= At, T = "$A"."#;
    assert_eq!(rows(recent).await.as_array().unwrap().len(), 1);

    // A repeated ticket makes the next one once, with its date, people and circle (migration 1061).
    let due =
        json!({"due_on": "2026-01-31", "repeat_every": "P1M", "status": "open", "tags": ["rent"]});
    patch(due).await;
    patch(json!({"status": "done"})).await;
    let next = page("tag=rent&status=open").await;
    assert_eq!(next.len(), 1);
    let path = format!("/api/tickets/{}", next[0]);
    let made = ok(hub, "carol", "human", "GET", &path, Value::Null).await;
    assert_eq!(made["repeat_every"], "P1M");
    assert_eq!(made["assignee"], "bob");
    let day = made["due_on"].as_str().unwrap();
    assert!(day > "2026-12", "{day}");
    assert_eq!(page("tag=rent&due_to=2027-01-01").await, ["a"]);
    for status in ["open", "done"] {
        patch(json!({ "status": status })).await;
    }
    assert_eq!(page("tag=rent&status=open").await, next);
    for bad in ["P0D", "P1H", "weekly"] {
        let body = json!({ "repeat_every": bad });
        let status = refused(hub, "alice", "human", "PATCH", "/api/tickets/a", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let again = format!(
        r#"hub_status("{0}","done"). ?- hub_repeat(T,"P1M"), hub_due(T,D)."#,
        next[0]
    );
    let (status, out) = write("bob", &again).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["rows"].as_array().unwrap().len(), 1, "{out}");
    // The month end stays the month end, and a program that finishes a ticket counts with its own date and repetition.
    let mut at = id.to_owned();
    for (program, due) in [
        (
            r#"hub_due("$T","2096-01-31"). hub_repeat("$T","P1M"). hub_status("$T","open")."#,
            "2096-01-31",
        ),
        (r#"hub_status("$T","done")."#, "2096-02-29"),
        (r#"hub_status("$T","done")."#, "2096-03-31"),
        // A month end that people choose is a new beginning.
        (
            r#"hub_due("$T","2096-04-30"). hub_status("$T","done")."#,
            "2096-05-30",
        ),
        (
            r#"hub_due("$T","2097-06-15"). hub_status("$T","done")."#,
            "2097-07-15",
        ),
        (
            r#"retract hub_repeat("$T","P1M"). hub_status("$T","done")."#,
            "",
        ),
    ] {
        let (status, out) = write("bob", &program.replace("$T", &at)).await;
        assert_eq!(status, StatusCode::OK, "{program}: {out}");
        let open =
            rows(r#"?- hub_status(T,"open"), hub_repeat(T,"P1M"), hub_due(T,D), D > "2090"."#)
                .await;
        if due.is_empty() {
            assert_eq!(open, json!([]));
        } else {
            assert_eq!(open[0][1], due, "{program}: {open}");
            at = open[0][0].as_str().unwrap().to_owned();
        }
    }
    // To open a ticket again and say whom it waits for is one program too.
    let (status, out) = write(
        "bob",
        r#"hub_status("$A","open"). hub_waiting("$A","bob"). ?- hub_waiting("$A",W)."#,
    )
    .await;
    assert_eq!(
        (status, &out["rows"]),
        (StatusCode::OK, &json!([["bob"]])),
        "{out}"
    );
    let (status, out) = write("bob", r#"hub_status("$A","done")."#).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let weeks = ok(
        hub,
        "carol",
        "human",
        "GET",
        "/api/ticket-weeks?project=demo",
        Value::Null,
    )
    .await;
    let weeks = weeks.as_array().unwrap();
    assert_eq!(weeks.len(), 12);
    assert!(weeks[11]["done"].as_i64() >= Some(2), "{weeks:?}");

    // A saved selection is private, and shared when it names a circle.
    for program in [
        r#"hub_view("Mine","assignee=bob")."#,
        r#"hub_view("Mine","assignee=bob&view=list")."#,
        r#"hub_view("All","view=list")@"home"."#,
    ] {
        let (status, out) = call(
            hub,
            "bob",
            "human",
            "POST",
            crate::datalog::WRITE_PATH,
            json!({"program": program}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    assert_eq!(
        rows("?- hub_view(N,Q).").await,
        json!([["All", "view=list"]])
    );
}
