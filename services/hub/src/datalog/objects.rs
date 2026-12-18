//! Tickets and links, written as the facts they are read as.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::http::StatusCode;
use dl::{Lit, Stmt, Term, Val, Vocab};

use super::program::{Error, Result, converted};
use super::{Actor, Tx, db_error};
use crate::{AppError, graph};

const FIELDS: [&str; 6] = [
    "hub_title",
    "hub_project",
    "hub_body",
    "hub_priority",
    "hub_status",
    "hub_tag",
];

/// The new objects of a program by the variable that names each.
pub(super) type New = HashMap<String, String>;

type Fields = BTreeMap<String, BTreeSet<String>>;

/// A fact about a ticket or a link between objects, by the full name of its predicate.
pub(super) fn is_fact(statement: &Stmt, vocab: &Vocab) -> bool {
    let lit = match statement {
        Stmt::RetractFact(lit) => lit,
        Stmt::Clause(c) if c.body.is_empty() => &c.head,
        _ => return false,
    };
    let Some(pred) = vocab.get(&lit.pred) else {
        return false;
    };
    // The catalog gives ontology relations the IDs below -1000000 and node kinds the IDs above.
    pred.id < -1_000_000
        || (lit.pred == "ticket" && pred.id < 0)
        || (!pred.writes && FIELDS.contains(&lit.pred.as_str()))
}

/// Puts the IDs of new objects in place of their variables.
pub(super) fn bind(lit: &mut Lit, new: &New) {
    for arg in &mut lit.args {
        if let Term::Var(name) = arg
            && let Some(id) = new.get(name)
        {
            *arg = Term::Val(Val::Str(id.clone()));
        }
    }
}

pub(super) fn failed(error: AppError) -> Error {
    match error {
        AppError::Client(status, message) => Error(status, message.into()),
        AppError::Json(status, body) => Error(
            status,
            body["error"].as_str().unwrap_or("Write refused").into(),
        ),
        AppError::Internal(error) => error.downcast().map_or_else(
            |error| {
                tracing::error!(?error, "Datalog object write");
                Error(StatusCode::INTERNAL_SERVER_ERROR, "Write failed".into())
            },
            db_error,
        ),
    }
}

pub(super) async fn write(
    tx: &mut Tx,
    actor: &Actor,
    facts: Vec<(Stmt, &Option<String>)>,
) -> Result<New> {
    let mut new = New::new();
    if !facts.is_empty() && converted(tx).await? {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Tickets and links are read-only in a converted copy".into(),
        ));
    }
    let mut tickets = BTreeMap::<String, (Option<&str>, Vec<(String, String, bool)>)>::new();
    let mut links = vec![];
    for (statement, circle) in facts {
        let (lit, retract) = match statement {
            Stmt::RetractFact(lit) => (lit, true),
            Stmt::Clause(c) => (c.head, false),
            _ => unreachable!("only facts are objects"),
        };
        if lit.pred != "ticket" {
            if circle.is_some() {
                return Err(Error::new(format!(
                    "{} belongs to the circles of its objects. Write it without @",
                    lit.pred
                )));
            }
            links.push((lit, retract));
            continue;
        }
        let ([Term::Var(name)], false) = (lit.args.as_slice(), retract) else {
            return Err(Error::new(
                "A new ticket is a variable: ticket(T)@\"circle\". Cancel a ticket with hub_status(\"ID\", \"cancelled\")",
            ));
        };
        let Some(circle) = circle.as_deref().filter(|_| name != "_") else {
            return Err(Error::new(
                "Name a new ticket and its circle: ticket(T)@\"circle\"",
            ));
        };
        let id: String = sqlx::query_scalar("select graph.short_id(graph.next_node_id())")
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        tickets.insert(id.clone(), (Some(circle), vec![]));
        if new.insert(name.clone(), id).is_some() {
            return Err(Error::new("Only one change per fact key in a program"));
        }
    }
    let mut seen = BTreeSet::new();
    let mut edges = vec![];
    for (mut lit, retract) in links {
        bind(&mut lit, &new);
        let [Term::Val(Val::Str(id)), Term::Val(Val::Str(value))] = lit.args.as_slice() else {
            return Err(Error::new(format!(
                "{} takes two strings. A variable names a new ticket of the same program",
                lit.pred
            )));
        };
        if !seen.insert((lit.pred.clone(), id.clone(), value.clone())) {
            return Err(Error::new("Only one change per fact key in a program"));
        }
        if FIELDS.contains(&lit.pred.as_str()) {
            let change = (lit.pred.clone(), value.clone(), retract);
            tickets.entry(id.clone()).or_default().1.push(change);
        } else {
            edges.push((!retract, lit.pred.clone(), id.clone(), value.clone()));
        }
    }
    for (id, (circle, changes)) in tickets {
        ticket(tx, &id, circle, changes).await?;
    }
    // Withdrawals come first, so a program can replace the only link of its kind.
    edges.sort();
    for (assert, relation, from, to) in edges {
        let found = object(&from).zip(object(&to));
        let (src, dst) = found.ok_or_else(|| Error::new("Link two object IDs"))?;
        graph::write_link(tx, actor, src, &relation, dst, assert)
            .await
            .map_err(|e| {
                let Error(status, message) = failed(e);
                Error(
                    status,
                    format!("{relation}(\"{from}\",\"{to}\"): {message}"),
                )
            })?;
    }
    Ok(new)
}

/// The number behind an object ID.
fn object(id: &str) -> Option<i64> {
    let number = id.bytes().try_fold(0_i64, |n, c| {
        let digit = crate::CODE_ALPHABET.iter().position(|a| *a == c)?;
        n.checked_mul(32)?.checked_add(digit as i64)
    })?;
    // An ID made of digits only has a leading zero, so it never looks like a number.
    let code = crate::code_for(number);
    let digits = code.len() > 1 && code.bytes().all(|c| c.is_ascii_digit());
    (id.strip_prefix(if digits { "0" } else { "" }) == Some(code.as_str())).then_some(number)
}

/// Creates a ticket in its circle or changes one. A withdrawn value must be the current one.
async fn ticket(
    tx: &mut Tx,
    id: &str,
    circle: Option<&str>,
    changes: Vec<(String, String, bool)>,
) -> Result<()> {
    let number = object(id).ok_or_else(|| Error::new(format!("{id} is not an object ID")))?;
    let mut old_tags: Vec<String> = vec![];
    let mut seq = number;
    let before: Fields = if circle.is_some() {
        Fields::from([("hub_status".into(), ["open".into()].into())])
    } else {
        type Row = (
            i64,
            String,
            String,
            String,
            Option<String>,
            String,
            Vec<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "select t.seq,t.summary,t.project,t.body,t.priority,t.status,t.tags from public.tickets t
             where t.seq=(select g.ticket_seq from graph.ticket g where g.account=public.instance_account() and g.node_id=$1)
             for update",
        )
        .bind(number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
        let Some((found, title, project, body, priority, status, tags)) = row else {
            // Row security skips a visible ticket that the actor may not write.
            let visible: bool = sqlx::query_scalar(
                "select exists(select from graph.ticket where account=public.instance_account() and node_id=$1)",
            )
            .bind(number)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
            return Err(if visible {
                Error(
                    StatusCode::FORBIDDEN,
                    format!("Ticket {id} is not writable"),
                )
            } else {
                Error(StatusCode::NOT_FOUND, format!("No ticket {id}"))
            });
        };
        seq = found;
        old_tags = tags;
        [
            ("hub_title", Some(title)),
            ("hub_project", Some(project)),
            ("hub_body", Some(body).filter(|b| !b.is_empty())),
            ("hub_priority", priority),
            ("hub_status", Some(status)),
        ]
        .into_iter()
        .filter_map(|(field, value)| Some((field.to_owned(), [value?].into())))
        .chain([("hub_tag".to_owned(), old_tags.iter().cloned().collect())])
        .collect()
    };
    let mut after = before.clone();
    for (field, value, _) in changes.iter().filter(|c| c.2) {
        if !after.get_mut(field).is_some_and(|v| v.remove(value)) {
            let missing = format!("Nothing to withdraw: {field}(\"{id}\",\"{value}\")");
            return Err(Error(StatusCode::CONFLICT, missing));
        }
    }
    let mut asserted = BTreeSet::new();
    for (field, value, _) in changes.iter().filter(|c| !c.2) {
        let values = after.entry(field.clone()).or_default();
        if field != "hub_tag" {
            if !asserted.insert(field) {
                return Err(Error::new("Only one change per fact key in a program"));
            }
            values.clear();
        }
        values.insert(value.trim().to_owned());
    }
    if circle.is_none() && after == before {
        return Ok(());
    }
    let one = |field: &str| after.get(field)?.first().map(String::as_str);
    let required = |field: &str| {
        one(field)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Error::new(format!("Ticket {id} needs {field}")))
    };
    let (title, project, status) = (
        required("hub_title")?,
        required("hub_project")?,
        required("hub_status")?,
    );
    let priority = one("hub_priority");
    let wanted = after.get("hub_tag").cloned().unwrap_or_default();
    let mut tags = old_tags;
    tags.retain(|t| wanted.contains(t));
    tags.extend(wanted.into_iter().filter(|t| !before_has(&before, t)));
    for (valid, message) in [
        (
            crate::valid_project(project),
            "hub_project: lowercase latin letters, digits and dashes, up to 40",
        ),
        (
            crate::valid_status(status),
            "hub_status: open, doing, done or cancelled",
        ),
        (
            priority.is_none_or(crate::valid_priority),
            "hub_priority: p0, p1, p2 or p3",
        ),
        (
            crate::valid_tags(&tags),
            "hub_tag: up to 30, each 1 to 60 bytes",
        ),
    ] {
        if !valid {
            return Err(Error::new(message));
        }
    }
    // A new project is an object of the home circle.
    let known: bool = sqlx::query_scalar(
        "select exists(select from graph.node where account=public.instance_account() and kind='project' and key=$1)
             or graph.ticket_creatable()",
    )
    .bind(project)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if !known {
        return Err(Error(
            StatusCode::FORBIDDEN,
            format!("The new project {project} needs the right to write in the home circle"),
        ));
    }
    let write = if let Some(circle) = circle {
        // The ticket trigger keeps a node that is already there, and with it the circle.
        sqlx::query(
            "insert into graph.node(id,kind,key,circle_labels,writer_circle) values($1,'ticket',$1::text,array[$2],$2)",
        )
        .bind(seq)
        .bind(circle)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
        "insert into public.tickets(seq,code,summary,project,body,priority,status,tags) overriding system value
         values($1,$8,$2,$3,$4,$5,$6,$7)"
    } else {
        "update public.tickets set summary=$2,project=$3,body=$4,priority=$5,status=$6,tags=$7,updated_at=now()
         where seq=$1 and $8<>''"
    };
    sqlx::query(write)
        .bind(seq)
        .bind(title)
        .bind(project)
        .bind(one("hub_body").unwrap_or_default())
        .bind(priority)
        .bind(status)
        .bind(&tags)
        .bind(crate::code_for(seq))
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

fn before_has(before: &Fields, tag: &str) -> bool {
    before.get("hub_tag").is_some_and(|tags| tags.contains(tag))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_object_id_has_one_spelling() {
        for (id, number) in [("0", 0), ("z", 31), ("010", 32), ("4r", 152), ("1a0", 1344)] {
            assert_eq!(super::object(id), Some(number), "{id}");
        }
        for id in ["", "10", "00", "04r", "4R", "4-r", "zzzzzzzzzzzzzzz"] {
            assert_eq!(super::object(id), None, "{id}");
        }
    }
}
