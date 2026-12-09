use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::{app, callers, ticket_seed, tx};

const SERIES: &str = "knowledge-route-fixture";
const OCCURRENCE: &str = "/api/meetings/knowledge-route-fixture/occurrence";
const KNOWLEDGE: &str = "/api/meetings/knowledge-route-fixture/occurrence/knowledge";
const IMPORTER: &str = "knowledge-fixture-importer";
const READER: &str = "knowledge-fixture-reader";
const OUTSIDER: &str = "knowledge-fixture-outsider";
const WEB: &str = "synthetic-knowledge-web-caller-secret";
const WORKER: &str = "synthetic-knowledge-worker-caller-secret";

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    user: Option<&str>,
    payload: Value,
) -> (StatusCode, Value) {
    let (caller, secret) = match user {
        Some(_) => ("hub-web", WEB),
        None => ("hub-meetings", WORKER),
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header(callers::CALLER_HEADER, caller)
        .header("authorization", format!("Bearer {secret}"));
    if let Some(user) = user {
        request = request
            .header(tx::ACTOR_HEADER, format!("user:{user}"))
            .header(tx::ACTOR_KIND_HEADER, "agent");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn stored_snapshot(owner: &PgPool) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object('occurrence',to_jsonb(o),'series',to_jsonb(s),'captures',(
            select jsonb_agg(to_jsonb(c) order by c.external_id) from graph.meeting_capture c
            where (c.account,c.series,c.occurrence) = (o.account,o.series,o.occurrence)))
         from graph.meeting_occurrence o join graph.meeting_series s using (account,series)
         where o.account = public.instance_account() and o.series = $1 and o.occurrence = 'occurrence'",
    )
    .bind(SERIES)
    .fetch_one(owner)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn meeting_knowledge_retries_preserve_source_and_access() {
    let db = crate::pg_tests::db().await;
    let owner = PgPool::connect(&std::env::var("HUB_TEST_DB_URI").unwrap())
        .await
        .unwrap();
    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:meeting-knowledge-fixture"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into graph.node_kind (kind) values ('meeting_action'), ('meeting_decision'), ('meeting_proposal')
           on conflict do nothing;
         insert into graph.rel_shape (rel,src_kind,dst_kind) values
           ('attended','person','meeting'), ('about','meeting','project'), ('has_material','meeting','document'),
           ('recorded_in','meeting_action','meeting'), ('recorded_in','meeting_decision','meeting'),
           ('recorded_in','meeting_proposal','meeting'), ('owned_by','meeting_action','person'),
           ('knowledge_material_ref','document','document') on conflict do nothing;",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    let fixture_nodes: Vec<(String, String)> = sqlx::query_as(
        "insert into graph.node (kind,key,name) values
           ('person','knowledge-fixture-person','Fixture Person'),
           ('person','knowledge-fixture-co-owner','Fixture Co-owner'),
           ('project','knowledge-fixture-project','Fixture Project'),
           ('document','knowledge-fixture-document','Fixture Existing Material')
         returning key,id::text",
    )
    .fetch_all(&mut *setup)
    .await
    .unwrap();
    sqlx::query(
        "insert into graph.person (node_id,handle,name)
         select id,key,name from graph.node where account = public.instance_account() and key = 'knowledge-fixture-person'",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    setup.commit().await.unwrap();
    let login_actor = tx::Actor {
        id: format!("user:{IMPORTER}"),
        kind: "human".into(),
        meta: None,
    };
    let mut binding = tx::begin(&owner, &login_actor).await.unwrap();
    tx::set_fresh(&mut binding).await.unwrap();
    sqlx::query(
        "insert into graph.person_login (user_id,handle) values ($1,'knowledge-fixture-person')",
    )
    .bind(IMPORTER)
    .execute(&mut *binding)
    .await
    .unwrap();
    binding.commit().await.unwrap();
    let fixture = |suffix: &str| {
        let key = format!("knowledge-fixture-{suffix}");
        fixture_nodes
            .iter()
            .find(|row| row.0 == key)
            .unwrap()
            .1
            .as_str()
    };
    let person = fixture("person");
    let co_owner = fixture("co-owner");
    let project = fixture("project");
    let existing_doc = fixture("document");
    ticket_seed::seed(&db, &[(
        "knowledge-source-fixture.jsonl".into(),
        r#"{"legacy_id":"KNOW-FIXTURE-1","project":"knowledge-fixture","summary":"Synthetic evidence ticket"}"#.into(),
    )])
    .await
    .unwrap();
    let callers = callers::CallerSet::new([("hub-meetings", WORKER), ("hub-web", WEB)]).unwrap();
    let app = app(db.clone(), callers::Callers::from_set(callers));
    let series_path = format!("/api/meeting-series/{SERIES}");
    let mut registry = json!({
        "title":"Synthetic meeting knowledge series", "readers":[IMPORTER, READER], "importers":[],
        "binding":{"organizer_id":"knowledge-organizer", "online_meeting_id":"knowledge-meeting", "calendar_series_id":"knowledge-calendar"}
    });
    let registration = request(&app, "PUT", &series_path, None, registry.clone()).await;
    assert_eq!(registration.0, StatusCode::OK, "{}", registration.1);
    assert_eq!(registration.1["series_revision"], 1);
    let mut snapshot = json!({
        "series_revision":1,"title":"Synthetic meeting knowledge", "starts_at":"2026-01-05T13:00:00Z",
        "properties":[{"key":"summary","value":"Preserve this synthetic snapshot"}],
        "embeddings":{"series":[0.1,0.2],"occurrence":[0.3,0.4]},
        "captures":[{"source":"fixture-recorder","external_id":"knowledge-shared","embedding":[0.5,0.6],"segments":[
            {"start_ms":120,"end_ms":340,"text":"Original evidence","embedding":[0.7,0.8]},
            {"start_ms":450,"end_ms":680,"text":"New shared evidence","embedding":[0.9,1.0]}
        ]}],
        "ticket_links":[{"legacy_id":"KNOW-FIXTURE-1","relation":"discussed_in","capture_id":"knowledge-shared","segment_index":0}]
    });
    let shared = request(&app, "PUT", OCCURRENCE, None, snapshot.clone()).await;
    assert_eq!(shared.0, StatusCode::OK, "{}", shared.1);
    let meeting = shared.1["node_id"].as_str().unwrap();
    let mut install = tx::begin(&db, &tx::Actor::seed("meeting-knowledge-grants"))
        .await
        .unwrap();
    sqlx::query("select graph.replace_meeting_knowledge_grants($1)")
        .bind(json!([{"series":SERIES,"occurrence":"occurrence","person":"knowledge-fixture-person"}]))
        .execute(&mut *install)
        .await
        .unwrap();
    install.commit().await.unwrap();
    assert_eq!(
        request(&app, "PUT", OCCURRENCE, Some(IMPORTER), snapshot.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let private = request(&app, "POST", &format!("{OCCURRENCE}/private-transcripts"), Some(IMPORTER), json!({
        "external_id":"knowledge-private","segments":[{"start_ms":12345,"end_ms":12700,"text":"Private synthetic evidence"}]
    })).await;
    assert_eq!(private.0, StatusCode::OK, "{}", private.1);
    registry["title"] = json!("Synthetic meeting knowledge series revised");
    let revised = request(&app, "PUT", &series_path, None, registry).await;
    assert_eq!(revised.0, StatusCode::OK, "{}", revised.1);
    assert_eq!(revised.1["series_revision"], 2);

    let read = |path: String, reader: &'static str| {
        let app = app.clone();
        async move {
            let (status, body) = request(&app, "GET", &path, Some(reader), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
    };
    let edge_path = format!("/api/property-graph?kind=edge&node={meeting}");
    let initial = read(edge_path.clone(), READER).await;
    let existing_evidence = initial["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["label"] == "discussed_in")
        .unwrap();
    assert_eq!(existing_evidence["properties"]["segment_index"], 0);
    let source_before = stored_snapshot(&owner).await;
    assert_eq!(source_before["captures"].as_array().unwrap().len(), 2);

    let add = |user, body| request(&app, "POST", KNOWLEDGE, user, body);
    let cue = json!({"capture_id":"knowledge-shared","segment_index":1});
    let payload = json!({
        "series_revision":2, "attendees":[person], "projects":[project], "document_ids":[existing_doc],
        "materials":[{"title":"Fixture New Material","url":"https://example.com/knowledge-deck"}],
        "ticket_links":[{"legacy_id":"KNOW-FIXTURE-1","relation":"mentioned_in","evidence":cue}],
        "items":[
            {"kind":"meeting_action","key":"action","title":"Fixture Action","description":"Verify the record","evidence":cue,"owner_ids":[person,co_owner]},
            {"kind":"meeting_decision","key":"decision","title":"Fixture Decision","description":"Use this shared cue","evidence":cue},
            {"kind":"meeting_proposal","key":"proposal","title":"Fixture Proposal","description":"Try for one sprint","evidence":cue,"status":"Proposed"}
        ]
    });
    for (actor, expected) in [
        (Some(READER), StatusCode::FORBIDDEN),
        (Some(OUTSIDER), StatusCode::NOT_FOUND),
        (None, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(add(actor, payload.clone()).await.0, expected);
    }
    let mut stale = payload.clone();
    stale["series_revision"] = json!(1);
    assert_eq!(add(Some(IMPORTER), stale).await.0, StatusCode::CONFLICT);
    assert_eq!(read(edge_path.clone(), READER).await, initial);

    let first = add(Some(IMPORTER), payload.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first.1["node_id"], meeting);
    assert_eq!(first.1["ticket_links"], 1);
    assert_eq!(add(Some(IMPORTER), payload.clone()).await, first);
    let mut changed_replay = payload;
    changed_replay["items"][0]["description"] = json!("Different content for the same key");
    assert_eq!(
        add(Some(IMPORTER), changed_replay).await.0,
        StatusCode::CONFLICT
    );
    let item_ids: Vec<&str> = first.1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(item_ids.len(), 3);
    let material = first.1["materials"][0]["node_id"].as_str().unwrap();

    let after = read(edge_path.clone(), READER).await;
    let links = after["items"].as_array().unwrap();
    assert!(links.contains(existing_evidence));
    assert_eq!(
        after["total"].as_u64().unwrap(),
        initial["total"].as_u64().unwrap() + 8
    );
    for (relation, from, to) in [
        ("attended", person, meeting),
        ("about", meeting, project),
        ("has_material", meeting, existing_doc),
        ("has_material", meeting, material),
        ("recorded_in", item_ids[0], meeting),
        ("recorded_in", item_ids[1], meeting),
        ("recorded_in", item_ids[2], meeting),
        (
            "mentioned_in",
            existing_evidence["from"].as_str().unwrap(),
            meeting,
        ),
    ] {
        assert_eq!(
            links
                .iter()
                .filter(|e| e["label"] == relation && e["from"] == from && e["to"] == to)
                .count(),
            1
        );
    }
    let added_evidence = links
        .iter()
        .find(|edge| edge["label"] == "mentioned_in")
        .unwrap();
    assert_eq!(added_evidence["properties"]["segment_index"], 1);
    assert_eq!(
        added_evidence["properties"]["capture_id"],
        "knowledge-shared"
    );
    for (id, label) in
        item_ids
            .iter()
            .copied()
            .zip(["meeting_action", "meeting_decision", "meeting_proposal"])
    {
        let path = format!("/api/property-graph?kind=node&id={id}");
        let node = read(path.clone(), READER).await;
        assert_eq!(node["total"], 1);
        assert_eq!(node["items"][0]["label"], label);
        let properties = &node["items"][0]["properties"];
        assert_eq!(properties["start_ms"], 450);
        assert_eq!(properties["source_capture_id"], "knowledge-shared");
        assert_eq!(properties["source_segment_index"], 1);
        assert_eq!(properties["source_evidence_current"], true);
        if label == "meeting_proposal" {
            assert_eq!(properties["status"], "Proposed");
        }
        assert_eq!(read(path, OUTSIDER).await["total"], 0);
    }
    let material_path = format!("/api/property-graph?kind=node&id={material}");
    assert_eq!(
        read(material_path.clone(), READER).await["items"][0]["properties"]["url"],
        "https://example.com/knowledge-deck"
    );
    assert_eq!(read(material_path, OUTSIDER).await["total"], 0);
    let material_link = json!({"from":material,"to":existing_doc,"label":"knowledge_material_ref"});
    let legacy = request(
        &app,
        "POST",
        "/api/property-graph/edges",
        Some(IMPORTER),
        material_link.clone(),
    )
    .await;
    assert_eq!(legacy.0, StatusCode::INTERNAL_SERVER_ERROR);
    let canonical = request(
        &app,
        "POST",
        "/api/property-graph/edges?representation=graph",
        Some(IMPORTER),
        material_link,
    )
    .await;
    assert_eq!(
        canonical,
        (
            StatusCode::FORBIDDEN,
            json!({"error":"graph_write_not_authorized"})
        )
    );
    assert_eq!(
        read(
            "/api/property-graph?kind=edge&label=knowledge_material_ref".into(),
            IMPORTER
        )
        .await["total"],
        0
    );
    for owner in [person, co_owner] {
        let owned_by = format!("/api/property-graph?kind=edge&label=owned_by&node={owner}");
        let owned = read(owned_by.clone(), READER).await;
        assert_eq!(owned["total"], 1);
        assert_eq!(owned["items"][0]["from"], item_ids[0]);
        assert_eq!(read(owned_by, OUTSIDER).await["total"], 0);
    }
    assert_eq!(read(edge_path.clone(), OUTSIDER).await["total"], 0);

    let private_cue = json!({"capture_id":private.1["capture_id"],"segment_index":0});
    let rolled_back = add(Some(IMPORTER), json!({
        "series_revision":2,
        "materials":[{"title":"Discard this material","url":"https://example.com/knowledge-discard"}],
        "items":[
            {"kind":"meeting_action","key":"rollback-valid","title":"Discard this action","description":"Valid first item","evidence":cue},
            {"kind":"meeting_decision","key":"rollback-private","title":"Reject this private cue","description":"Invalid second item","evidence":private_cue}
        ]
    })).await;
    assert_eq!(rolled_back.0, StatusCode::BAD_REQUEST, "{}", rolled_back.1);
    assert_eq!(read(edge_path.clone(), READER).await, after);
    let parent = meeting.parse::<i64>().unwrap();
    let children: i64 =
        sqlx::query_scalar("select count(*) from graph.node where meeting_parent_id = $1")
            .bind(parent)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(children, 4);
    assert_eq!(stored_snapshot(&owner).await, source_before);

    snapshot["series_revision"] = json!(2);
    let scheduled = request(&app, "PUT", OCCURRENCE, None, snapshot.clone()).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    assert_eq!(read(edge_path, READER).await, after);

    let generic_actor = tx::Actor {
        id: format!("user:{IMPORTER}"),
        kind: "agent".to_owned(),
        meta: None,
    };
    let mut generic = tx::begin(&db, &generic_actor).await.unwrap();
    let error = sqlx::query(
        "insert into graph.node (kind,key,name,meeting_parent_id) values ('meeting_action','generic-bypass','Generic bypass',$1)",
    ).bind(parent).execute(&mut *generic).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    generic.rollback().await.unwrap();

    let mut generic = tx::begin(&db, &generic_actor).await.unwrap();
    let error = sqlx::query(
        "insert into graph.edge (src,src_kind,rel,dst,dst_kind,state)
         values ($1,'person','attended',$2,'meeting','confirmed')",
    )
    .bind(co_owner.parse::<i64>().unwrap())
    .bind(parent)
    .execute(&mut *generic)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    generic.rollback().await.unwrap();

    snapshot["captures"][0]["segments"][1]["speaker"] = json!("A corrected speaker");
    let edited = request(&app, "PUT", OCCURRENCE, None, snapshot).await;
    assert_eq!(edited.0, StatusCode::OK, "{}", edited.1);
    let historical = read(format!("/api/property-graph?id={}", item_ids[0]), READER).await;
    assert_eq!(
        historical["items"][0]["properties"]["source_evidence_current"],
        false
    );

    let cleared = request(
        &app,
        "PUT",
        &series_path,
        None,
        json!({
            "title":"Synthetic meeting knowledge series revised", "readers":[], "importers":[]
        }),
    )
    .await;
    assert_eq!(cleared.0, StatusCode::OK, "{}", cleared.1);
    assert_eq!(
        read(format!("/api/property-graph?id={}", item_ids[0]), READER).await["total"],
        0
    );
}
