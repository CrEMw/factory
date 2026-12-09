use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Json};

use crate::{migrations, tx};

fn actor(kind: &str, user: &str) -> tx::Actor {
    tx::Actor {
        kind: kind.into(),
        id: format!("user:{user}"),
        meta: None,
    }
}

async fn apply(
    db: &PgPool,
    actor: &tx::Actor,
    circle: &str,
    revision: i32,
    definitions: &Value,
) -> Result<i32, sqlx::Error> {
    let mut tx = tx::begin(db, actor).await.unwrap();
    let next = sqlx::query_scalar("select graph.apply_ontology($1, $2, $3)")
        .bind(circle)
        .bind(revision)
        .bind(Json(definitions))
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(next)
}

async fn scopes(db: &PgPool, actor: &tx::Actor) -> Value {
    let mut tx = tx::begin(db, actor).await.unwrap();
    sqlx::query_scalar("select graph.ontology_schema_scopes()")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

fn code(err: sqlx::Error) -> String {
    err.as_database_error()
        .and_then(|error| error.code())
        .unwrap_or_else(|| panic!("expected a PostgreSQL error: {err}"))
        .into_owned()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn delegated_ontology_is_atomic_and_restricted_to_explicit_circle_grants() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_ontology_{}", std::process::id());
    sqlx::query(&format!("create database {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let uri = format!("{base}/{database}");
    let owner = PgPool::connect(&uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    sqlx::query("select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}')")
        .execute(&owner)
        .await
        .unwrap();
    let runtime = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&uri)
        .await
        .unwrap();
    let alice = actor("agent", "alice");
    let bob = actor("human", "bob");
    assert_eq!(scopes(&runtime, &alice).await, json!([]));
    assert_eq!(
        code(
            apply(&runtime, &alice, "alpha", 0, &json!({}))
                .await
                .unwrap_err()
        ),
        "GRDEN"
    );

    sqlx::raw_sql(
        "insert into graph.circle (id, home) values ('home', true), ('alpha', false), ('beta', false);
         insert into graph.circle_parent (child, parent) values ('alpha', 'home'), ('beta', 'home');
         insert into graph.circle_ontology (circle, namespace) values ('home', 'root'), ('alpha', 'alpha'), ('beta', 'beta');
         insert into graph.circle_member (circle, principal, can_write, agent_read, can_schema) values
           ('alpha', 'user:alice', false, true, true), ('beta', 'user:alice', false, true, false),
           ('alpha', 'user:bob', true, true, false), ('home', 'user:bob', true, true, true),
           ('alpha', 'user:charlie', false, false, true);
         insert into graph.node_kind (kind, circle_labels, writer_circle) values ('beta_record', array['beta'], 'beta');",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        scopes(&runtime, &alice).await,
        json!([{"circle":"alpha","namespace":"alpha","revision":0}])
    );
    assert_eq!(scopes(&runtime, &bob).await, json!([]));
    for (editor, circle) in [
        (&bob, "home"),
        (&bob, "alpha"),
        (&alice, "beta"),
        (&actor("agent", "charlie"), "alpha"),
    ] {
        assert_eq!(
            code(
                apply(&runtime, editor, circle, 0, &json!({}))
                    .await
                    .unwrap_err()
            ),
            "GRDEN"
        );
    }

    let definitions = json!({
        "nodeKinds": ["alpha_record"],
        "edgeTypes": [{"label":"alpha_refers_to", "from":"alpha_record", "to":"ticket"}],
        "properties": [
            {"nodeKind":"ticket", "key":"alpha_rank", "descriptor":{"type":"integer"}},
            {"relation":"alpha_refers_to", "from":"alpha_record", "to":"ticket", "key":"alpha_note", "descriptor":{"type":"string"}}
        ]
    });
    assert_eq!(
        apply(&runtime, &alice, "alpha", 0, &definitions)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        apply(&runtime, &alice, "alpha", 1, &definitions)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        code(
            apply(&runtime, &alice, "alpha", 0, &definitions)
                .await
                .unwrap_err()
        ),
        "GRCFL"
    );
    let updated = json!({"properties":[{"nodeKind":"ticket","key":"alpha_rank","descriptor":{"type":"integer","description":"Only Alpha"}}]});
    assert_eq!(
        apply(&runtime, &alice, "alpha", 1, &updated).await.unwrap(),
        2
    );

    for foreign in [
        json!({"nodeKinds":["beta_record"]}),
        json!({"edgeTypes":[{"label":"alpha_crosses","from":"alpha_record","to":"beta_record"}]}),
        json!({"properties":[{"nodeKind":"ticket","key":"code","descriptor":{"type":"string"}}]}),
    ] {
        assert_eq!(
            code(
                apply(&runtime, &alice, "alpha", 2, &foreign)
                    .await
                    .unwrap_err()
            ),
            "GRDEN"
        );
    }
    let invalid = json!({
        "nodeKinds":["alpha_rollback"],
        "properties":[{"nodeKind":"alpha_rollback","key":"alpha_wrong","descriptor":{"type":false}}]
    });
    assert_eq!(
        code(
            apply(&runtime, &alice, "alpha", 2, &invalid)
                .await
                .unwrap_err()
        ),
        "GPRVL"
    );
    assert_eq!(scopes(&runtime, &alice).await[0]["revision"], 2);
    let rolled_back: bool = sqlx::query_scalar(
        "select not exists (select 1 from graph.node_kind where kind = 'alpha_rollback')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(rolled_back);

    let mut data = tx::begin(&runtime, &actor("human", "alice")).await.unwrap();
    assert_eq!(
        code(
            sqlx::query(
                "insert into graph.node (kind, key) values ('alpha_record', 'no_data_grant')"
            )
            .execute(&mut *data)
            .await
            .unwrap_err()
        ),
        "GRDEN"
    );
    data.rollback().await.unwrap();
    let mut data = tx::begin(&runtime, &bob).await.unwrap();
    sqlx::query("insert into graph.node (kind, key) values ('alpha_record', 'existing_record')")
        .execute(&mut *data)
        .await
        .unwrap();
    data.commit().await.unwrap();
    let required = json!({"properties":[{
        "nodeKind":"alpha_record", "key":"alpha_required", "descriptor":{"type":"string","required":true}
    }]});
    assert_eq!(
        code(
            apply(&runtime, &alice, "alpha", 2, &required)
                .await
                .unwrap_err()
        ),
        "GPRVL"
    );
    assert_eq!(scopes(&runtime, &alice).await[0]["revision"], 2);

    let first = json!({"nodeKinds":["alpha_first"]});
    let second = json!({"nodeKinds":["alpha_second"]});
    let changes = tokio::join!(
        apply(&runtime, &alice, "alpha", 2, &first),
        apply(&runtime, &alice, "alpha", 2, &second)
    );
    let (applied, rejected) = match changes {
        (Ok(revision), Err(error)) | (Err(error), Ok(revision)) => (revision, error),
        outcomes => panic!("expected one successful concurrent write: {outcomes:?}"),
    };
    assert_eq!(applied, 3);
    assert_eq!(code(rejected), "GRCFL");

    assert_eq!(
        code(
            sqlx::query("update graph.circle_member set can_schema = true")
                .execute(&runtime)
                .await
                .unwrap_err()
        ),
        "42501"
    );
    assert_eq!(
        code(
            sqlx::query(
                "update graph.node_kind set writer_circle = 'beta' where kind = 'alpha_record'"
            )
            .execute(&runtime)
            .await
            .unwrap_err()
        ),
        "42501"
    );

    sqlx::query("update graph.circle_member set can_schema = false where circle = 'alpha' and principal = 'user:alice'")
        .execute(&owner).await.unwrap();
    assert_eq!(scopes(&runtime, &alice).await, json!([]));
    assert_eq!(
        code(
            apply(&runtime, &alice, "alpha", 3, &json!({}))
                .await
                .unwrap_err()
        ),
        "GRDEN"
    );
}
