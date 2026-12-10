use serde_json::json;

use super::*;

fn review_types() -> Types {
    Types::new(json!({
        "node_kinds": [{
            "name": "Review Record",
            "label": "review_record",
            "writable": true,
            "properties": {
                "review_score": {"type": "number", "description": "Review score in points."},
                "computed_score": {"type": "number", "storage": "native"}
            }
        }]
    }))
}

#[test]
fn typed_write_properties_keep_catalog_keys_and_reject_a_second_input() {
    let types = review_types();
    let mut body = json!({
        "label": "review_record",
        "name": "Review",
        "typedProperties": {"review_record": {"reviewScore": 4.5}}
    })
    .as_object()
    .unwrap()
    .clone();
    let mut conflict = body.clone();
    conflict.insert("properties".into(), json!({}));
    assert!(typed_properties(&mut conflict, RecordKind::Node, &types).is_err());
    let declared = typed_properties(&mut body, RecordKind::Node, &types)
        .unwrap()
        .unwrap();
    assert_eq!(declared.label, "review_record");
    assert_eq!(body["properties"], json!({"review_score": 4.5}));
}

#[tokio::test]
async fn standard_introspection_describes_typed_write_inputs() {
    let types = Arc::new(review_types());
    let query =
        Object::new("Query").field(Field::new("guest", TypeRef::named(TypeRef::STRING), |_| {
            FieldFuture::from_value(None)
        }));
    let builder = async_graphql::dynamic::Schema::build("Query", Some("Mutation"), None);
    let (builder, mutation) = register(builder, Object::new("Mutation"), &types);
    let schema = types
        .register(builder)
        .register(query)
        .register(mutation)
        .finish()
        .unwrap();
    let response = schema
        .execute(
            r#"{
                typed: __type(name:"Graph_NodePropertiesInput") { isOneOf }
                fields: __type(name:"Graph_ReviewRecord_Properties") {
                    inputFields { name description }
                }
            }"#,
        )
        .await
        .into_result()
        .unwrap();
    assert_eq!(
        response.data.into_json().unwrap(),
        json!({
            "typed":{"isOneOf":true},
            "fields":{"inputFields":[{"name":"reviewScore","description":"Review score in points."}]}
        })
    );
}

#[test]
fn graph_id_numbers_must_be_safe_for_existing_clients() {
    assert_eq!(id_text(&json!(42)).unwrap(), "42");
    assert!(id_text(&json!(9_007_199_254_740_992_u64)).is_err());
    assert_eq!(
        id_text(&json!("9007199254740992")).unwrap(),
        "9007199254740992"
    );
}
