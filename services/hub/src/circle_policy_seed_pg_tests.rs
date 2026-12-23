//! The `circle-policy.json` seed of `hub migrate` on a real Postgres with every baseline migration. The database comes
//! from `tools/test-graph-pg.sh` (`HUB_TEST_DB_URI`).

use serde_json::json;
use sqlx::PgPool;

use crate::{migrations, seed};

async fn state(owner: &PgPool) -> (bool, i32, i64) {
    sqlx::query_as(
        "select graph.scope_ready(), (select revision from graph.circle_policy_state), \
         (select count(*) from graph.circle_policy_request where user_id = 'seed:circle-policy' and actor_kind = 'seed')",
    )
    .fetch_one(owner)
    .await
    .unwrap()
}

async fn members(owner: &PgPool) -> Vec<String> {
    sqlx::query_scalar("select principal from graph.circle_member order by principal")
        .fetch_all(owner)
        .await
        .unwrap()
}

/// Nodes and edges a human sees as role hub.
async fn visible(owner: &PgPool, user: &str) -> (i64, i64) {
    let mut tx = owner.begin().await.unwrap();
    sqlx::query(
        "select set_config('role', 'hub', true), set_config('hub.actor', $1, true), \
         set_config('hub.actor_kind', 'human', true)",
    )
    .bind(format!("user:{user}"))
    .execute(&mut *tx)
    .await
    .unwrap();
    let seen = sqlx::query_as(
        "select (select count(*) from graph.node where kind = 'ticket'), (select count(*) from graph.edge)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    seen
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn circle_policy_seed_bootstraps_an_existing_installation() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_circle_seed_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let owner = PgPool::connect(&format!("{base}/{database}"))
        .await
        .unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    // Facts written before any circle policy carry no labels.
    sqlx::raw_sql(
        "select public.seed_instance('acme', 'Etc/UTC', 20, null, '{docs/superpowers}');
         insert into auth.\"user\" (id, name, email, \"emailVerified\", \"updatedAt\") values
           ('operator', 'Operator', 'operator@example.com', true, now()),
           ('alice', 'Alice', 'alice@example.com', true, now()),
           ('bob', 'Bob', 'bob@example.com', true, now());
         begin;
         select set_config('hub.actor', 'seed:test', true), set_config('hub.actor_kind', 'seed', true);
         insert into tickets(project, code, summary) values ('apps', 'a', 'a'), ('apps', 'b', 'b');
         insert into graph.edge(src, src_kind, rel, dst, dst_kind)
           select s.node_id, 'ticket', 'blocks', d.node_id, 'ticket'
           from graph.ticket s join tickets st on st.seq = s.ticket_seq,
                graph.ticket d join tickets dt on dt.seq = d.ticket_seq
           where st.code = 'a' and dt.code = 'b';
         commit;",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(state(&owner).await, (false, 0, 0));

    // An empty admin list is refused and changes nothing.
    let empty = seed::apply_circle_policy(&owner, Some(r#"{"admins": []}"#)).await;
    assert!(format!("{:#}", empty.unwrap_err()).contains("must not be empty"));
    assert_eq!(state(&owner).await, (false, 0, 0));

    let member = |user: &str| {
        json!({"circle": "example", "userId": user, "canWrite": true, "agentRead": true,
            "agentWrite": true, "canSchema": false, "isOwner": false})
    };
    let file = |users: &[&str]| {
        json!({
            "admins": ["operator", "ghost"],
            "policy": {
                "circles": [{"id": "example", "home": true}],
                "memberships": users.iter().map(|u| member(u)).collect::<Vec<_>>()
            },
            "classifyUnlabeled": {"circleLabels": ["example"], "writerCircle": "example"}
        })
        .to_string()
    };

    // One revision: admins, home, memberships and the classification of every unlabeled fact. Identities without a
    // sign-in are skipped.
    seed::apply_circle_policy(&owner, Some(&file(&["alice", "ghost"])))
        .await
        .unwrap();
    assert_eq!(state(&owner).await, (true, 1, 1));
    let admins: Vec<String> = sqlx::query_scalar("select user_id from graph.circle_policy_admin")
        .fetch_all(&owner)
        .await
        .unwrap();
    assert_eq!(admins, ["operator"]);
    assert_eq!(members(&owner).await, ["user:alice"]);
    let unlabeled: (i64, i64) = sqlx::query_as(
        "select (select count(*) from graph.node where circle_labels is null), \
                (select count(*) from graph.edge where circle_labels is null)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(unlabeled, (0, 0));
    assert_eq!(visible(&owner, "alice").await, (2, 1));
    assert_eq!(visible(&owner, "bob").await, (0, 0));

    // The same file again changes nothing and adds no revision.
    seed::apply_circle_policy(&owner, Some(&file(&["alice", "ghost"])))
        .await
        .unwrap();
    assert_eq!(state(&owner).await, (true, 1, 1));

    // A changed membership list is the exact set: one new revision grants bob and revokes alice.
    seed::apply_circle_policy(&owner, Some(&file(&["bob"])))
        .await
        .unwrap();
    assert_eq!(state(&owner).await, (true, 2, 2));
    assert_eq!(members(&owner).await, ["user:bob"]);
    assert_eq!(visible(&owner, "alice").await, (0, 0));
    assert_eq!(visible(&owner, "bob").await, (2, 1));

    // Without "policy" the memberships stay. Without the file nothing changes.
    seed::apply_circle_policy(&owner, Some(r#"{"admins": ["operator"]}"#))
        .await
        .unwrap();
    seed::apply_circle_policy(&owner, None).await.unwrap();
    assert_eq!(state(&owner).await, (true, 2, 2));
    assert_eq!(members(&owner).await, ["user:bob"]);

    // The runtime role cannot run the seed.
    let mut tx = owner.begin().await.unwrap();
    sqlx::query("set local role hub")
        .execute(&mut *tx)
        .await
        .unwrap();
    let denied = sqlx::query("select graph.seed_circle_policy('{\"admins\": [\"bob\"]}')")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        denied.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();

    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}
