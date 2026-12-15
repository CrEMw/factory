//! Generate a GraphQL schema from the caller's visible Datalog vocabulary.
//! Stored and derived predicates use the same query path.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use async_graphql::{
    Error, Value,
    dynamic::{
        Field, FieldFuture, FieldValue, InputValue, Object, Scalar, Schema, SchemaError, TypeRef,
    },
};
use dl::{Pred, Vocab};
use serde_json::Value as Json;

const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;

fn pascal(name: &str) -> String {
    let mut result = String::new();
    for word in name.split('_') {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            result.push(first.to_ascii_uppercase());
            result.push_str(chars.as_str());
        }
    }
    result
}

fn camel(name: &str) -> String {
    let mut result = pascal(name);
    if let Some(first) = result.get_mut(..1) {
        first.make_ascii_lowercase();
    }
    result
}

// Object::field panics on duplicate fields, while register silently replaces duplicate types.
fn reserve(seen: &mut HashSet<String>, name: &str) -> Result<(), SchemaError> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name.bytes().all(|c| c.is_ascii_alphanumeric())
        || !seen.insert(name.to_owned())
    {
        return Err(format!("invalid or conflicting GraphQL name: {name}").into());
    }
    Ok(())
}

struct Shape {
    vocab: Vocab,
    types: HashMap<String, Vec<String>>,
}

impl Shape {
    // A unary predicate of scalar values defines an object type. A unary predicate
    // of an existing kind is a boolean field on that kind.
    fn kind(&self, name: &str) -> Option<&str> {
        match self.types.get(name)?.as_slice() {
            [ty] if dl::TYPES.contains(&ty.as_str()) => Some(ty),
            _ => None,
        }
    }

    fn scalar(&self, ty: &str) -> &'static str {
        match self.kind(ty).unwrap_or(ty) {
            "string" | "date" => TypeRef::STRING,
            "number" => TypeRef::FLOAT,
            "boolean" => TypeRef::BOOLEAN,
            _ => "JSON",
        }
    }

    fn output(&self, ty: &str) -> String {
        if self.kind(ty).is_some() {
            pascal(ty)
        } else {
            self.scalar(ty).into()
        }
    }

    fn value(&self, ty: &str, value: Json) -> async_graphql::Result<FieldValue<'static>> {
        let valid = match self.scalar(ty) {
            TypeRef::STRING => value.is_string(),
            TypeRef::FLOAT => value.is_number(),
            TypeRef::BOOLEAN => value.is_boolean(),
            _ => value.is_boolean() || value.is_number() || value.is_string(),
        };
        if !valid {
            return Err(Error::new("Invalid result type for predicate"));
        }
        if self.kind(ty).is_some() {
            Ok(FieldValue::owned_any(value))
        } else {
            Ok(FieldValue::value(Value::from_json(value)?))
        }
    }
}

#[derive(Clone, Copy)]
enum Pick {
    Rows,
    Column(usize),
    Exists,
}

fn names(predicate: &Pred) -> Vec<String> {
    if predicate.places.len() == 1 {
        vec!["id".into()]
    } else {
        predicate.places.iter().map(|p| camel(&p.name)).collect()
    }
}

/// At the root, arguments bind the places. On a type the parent binds one place.
fn ask(shape: &Arc<Shape>, field: String, pred: &Pred, parent: Option<usize>, pick: Pick) -> Field {
    let types = if shape.kind(&pred.name).is_some() {
        vec![pred.name.clone()]
    } else {
        shape.types[&pred.name].clone()
    };
    let one = pred.one && parent == Some(0) && matches!(pick, Pick::Column(1));
    let list = !one && !matches!(pick, Pick::Exists);
    let out = match pick {
        Pick::Rows => pascal(&pred.name),
        Pick::Column(index) => shape.output(&types[index]),
        Pick::Exists => TypeRef::BOOLEAN.into(),
    };
    let ty = if list {
        TypeRef::named_nn_list_nn(out)
    } else if one {
        TypeRef::named(out)
    } else {
        TypeRef::named_nn(out)
    };
    let args = if parent.is_none() {
        names(pred)
    } else {
        vec![]
    };
    let inputs: Vec<_> = args
        .iter()
        .zip(&types)
        .map(|(name, ty)| InputValue::new(name, TypeRef::named(shape.scalar(ty))))
        .collect();
    let shape = shape.clone();
    let name = pred.name.clone();
    let mut field = Field::new(field, ty, move |ctx| {
        let (shape, name, args, types) = (shape.clone(), name.clone(), args.clone(), types.clone());
        FieldFuture::new(async move {
            let known = if let Some(index) = parent {
                let mut known = vec![None; types.len()];
                known[index] = Some(ctx.parent_value.try_downcast_ref::<Json>()?.clone());
                known
            } else {
                args.iter()
                    .map(|arg| {
                        ctx.args
                            .get(arg)
                            .filter(|v| !v.is_null())
                            .map(|v| v.as_value().clone().into_json())
                            .transpose()
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            let limit = if list {
                ctx.args
                    .get("limit")
                    .filter(|arg| !arg.is_null())
                    .map(|arg| arg.i64())
                    .transpose()?
                    .unwrap_or(DEFAULT_LIMIT)
            } else {
                1
            };
            if !(1..=MAX_LIMIT).contains(&limit) {
                return Err(Error::new(format!(
                    "limit must be between 1 and {MAX_LIMIT}"
                )));
            }
            let limit = limit as usize;
            let rows = super::rows_of(&ctx, &shape.vocab, &name, &known, limit).await?;
            if rows.iter().any(|row| row.len() != types.len()) {
                return Err(Error::new("invalid predicate result arity"));
            }
            if matches!(pick, Pick::Exists) {
                return Ok(Some(FieldValue::value(!rows.is_empty())));
            }
            if one && rows.len() > 1 {
                return Err(Error::new(
                    "single-valued predicate returned multiple values",
                ));
            }
            let mut values = rows.into_iter().take(limit).map(|row| match pick {
                Pick::Column(index) => shape.value(&types[index], row[index].clone()),
                _ => Ok(FieldValue::owned_any(row)),
            });
            if one {
                values.next().transpose()
            } else {
                Ok(Some(FieldValue::list(
                    values.collect::<async_graphql::Result<Vec<_>>>()?,
                )))
            }
        })
    })
    .description(pred.decl());
    for input in inputs {
        field = field.argument(input);
    }
    if list {
        field = field.argument(
            InputValue::new("limit", TypeRef::named(TypeRef::INT)).default_value(DEFAULT_LIMIT),
        );
    }
    field
}

fn kind_type(shape: &Arc<Shape>, kind: &Pred, ty: &str) -> Result<Object, SchemaError> {
    let mut object = Object::new(pascal(&kind.name))
        .description(kind.decl())
        .field(Field::new(
            "id",
            TypeRef::named_nn(shape.scalar(ty)),
            |ctx| {
                FieldFuture::new(async move {
                    Ok(Some(Value::from_json(
                        ctx.parent_value.try_downcast_ref::<Json>()?.clone(),
                    )?))
                })
            },
        ));
    let mut seen = HashSet::from(["id".to_owned()]);
    for pred in &shape.vocab.0 {
        let positions = shape.types[&pred.name]
            .iter()
            .enumerate()
            .filter(|(_, ty)| **ty == kind.name);
        for (occurrence, (index, _)) in positions.enumerate() {
            let (field, pick) = match (pred.places.len(), index) {
                (1, _) => (camel(&pred.name), Pick::Exists),
                (2, 0) => (camel(&pred.name), Pick::Column(1)),
                (2, _) => {
                    let Some(inverse) = &pred.inverse else {
                        continue;
                    };
                    (camel(inverse), Pick::Column(0))
                }
                _ if occurrence == 0 => (camel(&pred.name), Pick::Rows),
                _ => (
                    camel(&format!("{}_as_{}", pred.name, pred.places[index].name)),
                    Pick::Rows,
                ),
            };
            reserve(&mut seen, &field)?;
            object = object.field(ask(shape, field, pred, Some(index), pick));
        }
    }
    Ok(object)
}

fn row_type(shape: &Arc<Shape>, pred: &Pred) -> Object {
    let mut object = Object::new(pascal(&pred.name)).description(pred.decl());
    for (index, (name, ty)) in names(pred)
        .into_iter()
        .zip(&shape.types[&pred.name])
        .enumerate()
    {
        let (shape, ty) = (shape.clone(), ty.clone());
        object = object.field(Field::new(
            name,
            TypeRef::named_nn(shape.output(&ty)),
            move |ctx| {
                let (shape, ty) = (shape.clone(), ty.clone());
                FieldFuture::new(async move {
                    let row = ctx.parent_value.try_downcast_ref::<Vec<Json>>()?;
                    Ok(Some(shape.value(&ty, row[index].clone())?))
                })
            },
        ));
    }
    object
}

fn predicates(shape: &Arc<Shape>) -> Field {
    let shape = shape.clone();
    Field::new(
        "predicates",
        TypeRef::named_nn_list_nn("Predicate"),
        move |_| {
            let predicates: Vec<_> = shape
                .vocab
                .0
                .iter()
                .map(|p| {
                    FieldValue::owned_any(serde_json::json!({
                        "name": p.name, "declaration": p.decl(),
                        "rules": p.clauses.iter().map(dl::print_clause).collect::<Vec<_>>(),
                    }))
                })
                .collect();
            FieldFuture::new(async move { Ok(Some(FieldValue::list(predicates))) })
        },
    )
}

fn predicate_type() -> Object {
    let mut object = Object::new("Predicate");
    for (key, ty) in [
        ("name", TypeRef::named_nn(TypeRef::STRING)),
        ("declaration", TypeRef::named_nn(TypeRef::STRING)),
        ("rules", TypeRef::named_nn_list_nn(TypeRef::STRING)),
    ] {
        object = object.field(Field::new(key, ty, move |ctx| {
            FieldFuture::new(async move {
                let pred = ctx.parent_value.try_downcast_ref::<Json>()?;
                Ok(Some(Value::from_json(pred[key].clone())?))
            })
        }));
    }
    object
}

fn ask_datalog(shape: Arc<Shape>) -> Field {
    Field::new("askDatalog", TypeRef::named_nn("JSON"), move |ctx| {
        let shape = shape.clone();
        FieldFuture::new(async move {
            let query = ctx.args.try_get("query")?.string()?;
            let limit = ctx.args.try_get("limit")?.i64()?;
            if query.len() > 32_000 || !(1..=MAX_LIMIT).contains(&limit) {
                return Err(Error::new("Invalid query length or row limit"));
            }
            let parsed =
                dl::parse_check(query, &shape.vocab).map_err(|e| Error::new(e.show(query)))?;
            let [dl::Stmt::Ask { body, .. }] = parsed.as_slice() else {
                return Err(Error::new("Expected a single read-only ?- query"));
            };
            let mut guard = ctx.data::<super::SharedTx>()?.lock().await;
            let limit = limit as usize;
            let (columns, mut rows) = super::evaluate(
                guard.as_mut().expect("active graph operation"),
                &shape.vocab,
                body,
                limit,
            )
            .await?;
            let truncated = rows.len() > limit;
            rows.truncate(limit);
            Ok(Some(Value::from_json(
                serde_json::json!({"columns":columns,"rows":rows,"truncated":truncated}),
            )?))
        })
    })
    .argument(InputValue::new("query", TypeRef::named_nn(TypeRef::STRING)))
    .argument(
        InputValue::new("limit", TypeRef::named_nn(TypeRef::INT)).default_value(DEFAULT_LIMIT),
    )
}

fn mutation() -> Object {
    let field = Field::new("applyDatalog", TypeRef::named_nn("JSON"), |ctx| {
        FieldFuture::new(async move {
            let program = ctx.args.try_get("program")?.string()?;
            let circle = ctx.args.try_get("circle")?.string()?;
            let private = ctx.args.try_get("private")?.boolean()?;
            let source_key = ctx.args.try_get("sourceKey")?.string()?;
            let result = super::apply_program(&ctx, program, circle, private, source_key).await?;
            Ok(Some(Value::from_json(result)?))
        })
    })
    .argument(InputValue::new(
        "program",
        TypeRef::named_nn(TypeRef::STRING),
    ))
    .argument(InputValue::new(
        "circle",
        TypeRef::named_nn(TypeRef::STRING),
    ))
    .argument(InputValue::new("private", TypeRef::named_nn(TypeRef::BOOLEAN)).default_value(false))
    .argument(InputValue::new(
        "sourceKey",
        TypeRef::named_nn(TypeRef::STRING),
    ));
    Object::new("Mutation").field(field)
}

#[tracing::instrument(name = "datalog.graphql.schema", skip_all, fields(predicates = vocab.0.len()))]
pub(super) fn build(vocab: Vocab) -> Result<Schema, SchemaError> {
    let mut roots = HashSet::from([
        "predicates".to_owned(),
        "changeCursor".to_owned(),
        "askDatalog".to_owned(),
    ]);
    let mut types: HashSet<_> = [
        "Query",
        "Mutation",
        "Subscription",
        "Predicate",
        "Change",
        "String",
        "Float",
        "Boolean",
        "Int",
        "ID",
        "JSON",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for pred in &vocab.0 {
        if pred.places.is_empty()
            || pred
                .clauses
                .iter()
                .any(|c| c.head.args.len() != pred.places.len())
        {
            return Err("invalid predicate arity".into());
        }
        reserve(&mut roots, &camel(&pred.name))?;
        reserve(&mut types, &pascal(&pred.name))?;
        let mut seen = HashSet::from(["limit".to_owned()]);
        for arg in names(pred) {
            reserve(&mut seen, &arg)?;
        }
    }
    let shape = Arc::new(Shape {
        types: vocab.types(),
        vocab,
    });
    let mut builder = Schema::build("Query", Some("Mutation"), Some("Subscription"))
        .limit_depth(16)
        .limit_complexity(512)
        .register(Scalar::new("JSON"))
        .register(predicate_type())
        .register(super::events::change_type())
        .register(mutation())
        .register(super::subscription());
    let mut query = Object::new("Query")
        .field(predicates(&shape))
        .field(super::events::cursor_field())
        .field(ask_datalog(shape.clone()));
    for pred in &shape.vocab.0 {
        let pick = if pred.places.len() == 1 {
            Pick::Column(0)
        } else {
            Pick::Rows
        };
        query = query.field(ask(&shape, camel(&pred.name), pred, None, pick));
        if let Some(ty) = shape.kind(&pred.name) {
            builder = builder.register(kind_type(&shape, pred, ty)?);
        } else if pred.places.len() > 1 {
            builder = builder.register(row_type(&shape, pred));
        }
    }
    builder.register(query).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocabulary(program: &str) -> Vocab {
        let statements = dl::parse(program).unwrap();
        let mut vocab = dl::declared(&statements, &Vocab::default());
        for stmt in statements {
            if let dl::Stmt::Clause(clause) = stmt {
                let pred = vocab
                    .0
                    .iter_mut()
                    .find(|p| p.name == clause.head.pred)
                    .unwrap();
                pred.clauses.push(clause);
            }
        }
        vocab
    }

    #[test]
    fn generates_typed_links_inverses_and_rules() {
        let vocab = vocabulary(
            "
            decl person(key: string).
            decl team(key: string).
            decl member_of(person: person, team: team) one inverse members.
            colleague(X,Y) :- member_of(X,T), member_of(Y,T), X != Y.
        ",
        );
        let sdl = build(vocab).unwrap().sdl();
        assert!(sdl.contains("memberOf: Team\n"));
        assert!(sdl.contains("members(limit: Int = 100): [Person!]!"));
        assert!(sdl.contains("colleague(limit: Int = 100): [Person!]!"));
    }

    #[test]
    fn rejects_collisions_before_registering_the_schema() {
        for program in [
            "decl predicates(key: string).",
            "decl query(key: string).",
            "decl a_b(key: string). decl a__b(key: string).",
            "decl pair(a: string, limit: number).",
            "decl person(key: string). decl id(person: person, value: string).",
            "decl person(key: string). decl team(key: string).
             decl joined(person: person, team: team) inverse members.
             decl members(team: team, person: person).",
        ] {
            assert!(build(vocabulary(program)).is_err(), "{program}");
        }
    }
}
