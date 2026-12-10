//! An authenticated GraphQL executor over the Hub graph and its ontology.

mod identity;
mod types;
mod writes;

use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_graphql::{
    Error, ErrorExtensions, Request, Response as GraphqlResponse, Result as GraphqlResult,
    ServerError, Value,
    dynamic::{
        Field, FieldFuture, FieldValue, InputObject, InputValue, Object, ResolverContext, Schema,
        Subscription, SubscriptionField, SubscriptionFieldFuture, TypeRef,
    },
    parser::types::OperationType,
};
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response, Sse, sse::Event},
};
use futures_util::{StreamExt, stream};
use serde::de::DeserializeOwned;
use serde_json::{Value as Record, json};
use sqlx::PgPool;
use tokio::sync::OnceCell;

use crate::{AppError, callers, graph_events, meetings, ontology, property_graph, tx::Actor};
use types::Types;

pub(crate) const PATH: &str = "/api/graphql";
pub(crate) const BODY_LIMIT: usize = 2 * 1024 * 1024;
const MAX_QUERY_BYTES: usize = 32_000;
const MAX_SERVICE_CALLS: usize = 256;
const STREAM_LEASE: Duration = Duration::from_secs(60);
const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct GraphContext {
    db: PgPool,
    caller: callers::Caller,
    actor: Actor,
    scoped: bool,
    service_calls: Arc<AtomicUsize>,
}

impl GraphContext {
    fn charge(&self) -> GraphqlResult<()> {
        if self.service_calls.fetch_add(1, Ordering::Relaxed) < MAX_SERVICE_CALLS {
            Ok(())
        } else {
            Err(Error::new(
                "GraphQL operation exceeds the Hub request budget",
            ))
        }
    }
}

fn graphql_error(error: AppError) -> Error {
    let (status, body) = error.public();
    Error::new(format!("Hub request failed ({})", status.as_u16())).extend_with(|_, ext| {
        ext.set("httpStatus", status.as_u16());
        if status.is_client_error() {
            let value = match body {
                crate::PublicError::Text(text) => Value::from(text),
                crate::PublicError::Json(value) => Value::from_json(value).unwrap_or(Value::Null),
            };
            ext.set("hub", value);
        }
    })
}

fn decode_filter<T: DeserializeOwned>(input: Record) -> GraphqlResult<Query<T>> {
    serde_json::from_value(input)
        .map(Query)
        .map_err(|_| Error::new("Invalid graph arguments"))
}

async fn paged_graph(context: &GraphContext, filter: Record) -> GraphqlResult<Record> {
    property_graph::get(
        State(context.db.clone()),
        Extension(context.caller.clone()),
        context.actor.clone(),
        decode_filter(filter)?,
    )
    .await
    .map(|Json(page)| page)
    .map_err(graphql_error)
}

async fn read_page(context: &GraphContext, filter: Record) -> GraphqlResult<Record> {
    context.charge()?;
    paged_graph(context, filter).await
}

async fn read_node(
    context: &GraphContext,
    id: &str,
    label: Option<&str>,
) -> GraphqlResult<Option<Record>> {
    let mut page = read_page(context, json!({"id": id, "label": label, "limit": 1})).await?;
    Ok(page["items"].as_array_mut().and_then(Vec::pop))
}

async fn event_page(context: &GraphContext, after: Option<&str>) -> GraphqlResult<Record> {
    graph_events::get(
        State(context.db.clone()),
        Extension(context.caller.clone()),
        context.actor.clone(),
        decode_filter(json!({"after":after, "limit":1}))?,
    )
    .await
    .map(|Json(page)| page)
    .map_err(graphql_error)
}

fn get_context<'a>(ctx: &'a ResolverContext<'_>) -> GraphqlResult<&'a GraphContext> {
    ctx.data::<GraphContext>()
}

fn get_types<'a>(ctx: &'a ResolverContext<'_>) -> GraphqlResult<&'a Types> {
    ctx.data::<Arc<Types>>().map(Arc::as_ref)
}

fn text<'a>(row: &'a Record, key: &str) -> GraphqlResult<&'a str> {
    row[key]
        .as_str()
        .ok_or_else(|| Error::new("Invalid graph result"))
}

fn page_query(kind: &'static str, field: &'static str, page_type: &'static str) -> Field {
    let field = Field::new(field, TypeRef::named_nn(page_type), move |ctx| {
        FieldFuture::new(async move {
            let graph = get_context(&ctx)?;
            let mut filters = json!({
                "kind":kind,
                "label":ctx.args.get("label").filter(|arg| !arg.is_null()).map(|v| v.string()).transpose()?,
                "offset":ctx.args.get("offset").filter(|arg| !arg.is_null()).map(|v| v.i64()).transpose()?,
                "limit":ctx.args.get("limit").filter(|arg| !arg.is_null()).map(|v| v.i64()).transpose()?,
            });
            if let Some(node) = ctx.args.get("node").filter(|arg| !arg.is_null()) {
                let input = node.deserialize::<Record>()?;
                filters["node"] =
                    json!(identity::decode_node_id(&writes::id_text(&input)?, graph.scoped)?);
            }
            Ok(Some(get_types(&ctx)?.page(read_page(graph, filters).await?)))
        })
    })
    .argument(InputValue::new("label", TypeRef::named(TypeRef::STRING)))
    .argument(InputValue::new("offset", TypeRef::named(TypeRef::INT)))
    .argument(InputValue::new("limit", TypeRef::named(TypeRef::INT)));
    if kind == "edge" {
        field
            .argument(InputValue::new("node", TypeRef::named(TypeRef::ID)))
            .description("Read visible directed edges. Filter by relation label or by either endpoint's node ID.")
    } else {
        field.description("Read a page of visible nodes. Filter by a node label from the schema.")
    }
}

async fn read_reference(
    context: &GraphContext,
    label: &str,
    code: &str,
) -> GraphqlResult<Option<Record>> {
    let mut page = read_page(context, json!({"label":label, "reference":code, "limit":1})).await?;
    Ok((page["total"].as_u64() == Some(1))
        .then(|| page["items"].as_array_mut().and_then(Vec::pop))
        .flatten())
}

fn query() -> Object {
    Object::new("Query")
        .field(
            Field::new("node", TypeRef::named(types::NODE), |ctx| {
                FieldFuture::new(async move {
                    let graph = get_context(&ctx)?;
                    let one = ctx.args.get("by").filter(|arg| !arg.is_null());
                    let prior = ctx.args.get("id").filter(|arg| !arg.is_null());
                    let node = match (one, prior) {
                        (Some(input), None) => {
                            let input = input.object()?;
                            if let Some(id) = input.get("id") {
                                let id = id.deserialize::<Record>()?;
                                let id =
                                    identity::decode_node_id(&writes::id_text(&id)?, graph.scoped)?;
                                read_node(graph, &id, None).await?
                            } else {
                                let code = input.try_get("code")?.object()?;
                                read_reference(
                                    graph,
                                    code.try_get("label")?.string()?,
                                    code.try_get("code")?.string()?,
                                )
                                .await?
                            }
                        }
                        (None, Some(id)) => {
                            let id = id.deserialize::<Record>()?;
                            let id =
                                identity::decode_node_id(&writes::id_text(&id)?, graph.scoped)?;
                            read_node(graph, &id, None).await?
                        }
                        _ => return Err(Error::new("Provide exactly one node lookup argument")),
                    };
                    let types = get_types(&ctx)?;
                    Ok(node.map(|node| types.node(node)))
                })
            })
            .description("Read a visible node by global ID or by its label and short code. Choose one key in by.")
            .argument(InputValue::new("by", TypeRef::named("NodeLookup")))
            .argument(InputValue::new("id", TypeRef::named(TypeRef::ID))),
        )
        .field(
            Field::new("nodeByReference", TypeRef::named(types::NODE), |ctx| {
                FieldFuture::new(async move {
                    let value = read_reference(
                        get_context(&ctx)?,
                        ctx.args.try_get("label")?.string()?,
                        ctx.args.try_get("code")?.string()?,
                    )
                    .await?;
                    let types = get_types(&ctx)?;
                    Ok(value.map(|value| types.node(value)))
                })
            })
            .argument(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING)))
            .argument(InputValue::new("code", TypeRef::named_nn(TypeRef::STRING)))
            .deprecation(Some("Use node(by: {code: {label, code}}).")),
        )
        .field(page_query("node", "nodes", types::NODE_PAGE))
        .field(page_query("edge", "edges", types::EDGE_PAGE))
        .field(
            Field::new("ontology", TypeRef::named_nn(types::ONTOLOGY), |ctx| {
                FieldFuture::new(async move { Ok(Some(get_types(&ctx)?.ontology())) })
            })
            .description("Read the authorized catalog and catalog revision. Discover GraphQL operations and types with __schema and __type."),
        )
        .field(
            Field::new("changeCursor", TypeRef::named_nn(TypeRef::STRING), |ctx| {
                FieldFuture::new(async move {
                    let graph = get_context(&ctx)?;
                    graph.charge()?;
                    let page = event_page(graph, None).await?;
                    Ok(Some(Value::from(text(&page, "cursor")?)))
                })
            })
            .description("Read the current cursor before starting a changes subscription."),
        )
}

struct Change {
    event: Record,
    node: OnceCell<Option<Record>>,
}

fn change_type() -> Object {
    let mut change = Object::new("GraphChange").description(
        "An authorized graph invalidation. Retain the cursor to resume a subscription.",
    );
    for field in ["cursor", "kind", "nodeId"] {
        let scalar = if field == "nodeId" {
            TypeRef::ID
        } else {
            TypeRef::STRING
        };
        change = change.field(Field::new(field, TypeRef::named_nn(scalar), move |ctx| {
            FieldFuture::new(async move {
                let change = ctx.parent_value.try_downcast_ref::<Change>()?;
                let value = text(&change.event, field)?;
                let value = if field == "nodeId" {
                    identity::encode_node_id(value)?
                } else {
                    value.to_owned()
                };
                Ok(Some(Value::from(value)))
            })
        }));
    }
    change.field(
        Field::new("node", TypeRef::named(types::NODE), |ctx| {
            FieldFuture::new(async move {
                let graph = get_context(&ctx)?;
                let types = get_types(&ctx)?;
                let change = ctx.parent_value.try_downcast_ref::<Change>()?;
                let id = text(&change.event, "nodeId")?;
                let node = change
                    .node
                    .get_or_try_init(|| async {
                        let mut page = paged_graph(graph, json!({"id": id, "limit": 1})).await?;
                        Ok::<_, Error>(page["items"].as_array_mut().and_then(Vec::pop))
                    })
                    .await?;
                Ok(node.clone().map(|node| types.node(node)))
            })
        })
        .description(
            "Read the current node. The server checks its visibility again for this event.",
        ),
    )
}

fn subscription() -> Subscription {
    Subscription::new("Subscription").field(
        SubscriptionField::new("changes", TypeRef::named_nn("GraphChange"), |ctx| {
            SubscriptionFieldFuture::new(async move {
                let graph = get_context(&ctx)?.clone();
                let mut after = ctx
                    .args
                    .get("after")
                    .filter(|arg| !arg.is_null())
                    .map(|arg| arg.string().map(ToOwned::to_owned))
                    .transpose()?;
                Ok(async_stream::try_stream! {
                    loop {
                        let page = event_page(&graph, after.as_deref()).await?;
                        after = Some(text(&page, "cursor")?.to_owned());
                        let items = page["items"]
                            .as_array().ok_or_else(|| Error::new("Invalid graph event page"))?;
                        if items.is_empty() {
                            tokio::time::sleep(EVENT_POLL_INTERVAL).await;
                        }
                        for event in items {
                            yield FieldValue::owned_any(Change {
                                event: event.clone(),
                                node: OnceCell::new(),
                            });
                        }
                    }
                })
            })
        })
        .argument(InputValue::new("after", TypeRef::named(TypeRef::STRING)))
        .description(
            "Subscribe to authorized graph changes. Resume with the last cursor received.",
        ),
    )
}

fn schema(types: &Arc<Types>) -> GraphqlResult<Schema> {
    let lookup = InputObject::new("NodeLookup")
        .description("Identify one node by global ID or by label and short code.")
        .oneof()
        .field(InputValue::new("id", TypeRef::named(TypeRef::ID)))
        .field(InputValue::new("code", TypeRef::named("NodeReference")));
    let reference = InputObject::new("NodeReference")
        .description("A short code in the namespace of one node label.")
        .field(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING)))
        .field(InputValue::new("code", TypeRef::named_nn(TypeRef::STRING)));
    let builder = Schema::build("Query", Some("Mutation"), Some("Subscription"))
        .limit_depth(16)
        .limit_complexity(512)
        .register(query())
        .register(change_type())
        .register(subscription())
        .register(lookup)
        .register(reference);
    let (builder, mutation) = writes::register(builder, Object::new("Mutation"), types);
    types
        .register(builder.register(mutation))
        .finish()
        .map_err(|error| {
            tracing::error!(%error, "invalid generated GraphQL schema");
            Error::new("GraphQL schema compilation failed")
        })
}

fn selected_operation(request: &mut Request) -> Result<OperationType, ServerError> {
    if request.query.is_empty() || request.query.len() > MAX_QUERY_BYTES {
        return Err(ServerError::new("Invalid GraphQL query length", None));
    }
    let name = request.operation_name.clone();
    let operations = request.parsed_query()?.operations.iter();
    let operation = if let Some(expected) = &name {
        operations
            .into_iter()
            .find(|(name, _)| name.is_some_and(|name| name.as_str() == expected))
    } else if operations.len() == 1 {
        operations.into_iter().next()
    } else {
        None
    };
    operation
        .map(|(_, operation)| operation.node.ty)
        .ok_or_else(|| ServerError::new("Select a GraphQL operation with operationName", None))
}

pub(crate) async fn execute(
    State(db): State<PgPool>,
    Extension(caller): Extension<callers::Caller>,
    actor: Actor,
    headers: HeaderMap,
    Json(mut request): Json<Request>,
) -> Result<Response, AppError> {
    if caller.0 == callers::UNAUTHENTICATED {
        return Err(AppError::Client(
            StatusCode::UNAUTHORIZED,
            "A verified caller is required",
        ));
    }
    if caller.0 != "hub-web" || meetings::graph_reader(&caller, &actor)?.is_none() {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "A verified Hub user is required",
        ));
    }
    let operation = match selected_operation(&mut request) {
        Ok(operation) => operation,
        Err(error) => return Ok(Json(GraphqlResponse::from_errors(vec![error])).into_response()),
    };
    if let Some(expected) = headers.get("x-hub-graphql-operation") {
        let current = match operation {
            OperationType::Query => "query",
            OperationType::Mutation => "mutation",
            OperationType::Subscription => "subscription",
        };
        if expected != current {
            let error = ServerError::new("This tool requires a matching GraphQL operation", None);
            return Ok(Json(GraphqlResponse::from_errors(vec![error])).into_response());
        }
    }
    let Json(catalog) =
        ontology::get(State(db.clone()), Extension(caller.clone()), actor.clone()).await?;
    let types = Arc::new(Types::new(catalog));
    let schema = match schema(&types) {
        Ok(schema) => schema,
        Err(error) => {
            return Ok(Json(GraphqlResponse::from_errors(vec![ServerError::new(
                error.message,
                None,
            )]))
            .into_response());
        }
    };
    let request = request.data(GraphContext {
        db,
        caller,
        actor,
        scoped: types.scoped(),
        service_calls: Arc::default(),
    });
    let accepts_events = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|entry| {
                entry
                    .split(';')
                    .next()
                    .is_some_and(|media| media.trim() == "text/event-stream")
            })
        });
    if operation == OperationType::Subscription {
        if !accepts_events {
            return Err(AppError::Client(
                StatusCode::NOT_ACCEPTABLE,
                "GraphQL subscriptions require text/event-stream",
            ));
        }
        let deadline = tokio::time::sleep(STREAM_LEASE);
        let events = schema
            .execute_stream(request)
            .take_until(deadline)
            .map(|response| {
                let event = match Event::default().event("next").json_data(response) {
                    Ok(event) => event,
                    Err(_) => Event::default()
                        .event("next")
                        .data(r#"{"errors":[{"message":"GraphQL operation failed"}]}"#),
                };
                Ok::<_, Infallible>(event)
            });
        let complete = stream::once(async { Ok(Event::default().event("complete").data("")) });
        return Ok(Sse::new(events.chain(complete)).into_response());
    }
    Ok(Json(schema.execute(request).await).into_response())
}
