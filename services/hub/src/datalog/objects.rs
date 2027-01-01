//! Tickets and links, written as the facts they are read as.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::http::StatusCode;
use dl::{Lit, Stmt, Term, Val, Vocab};

use super::program::{Error, Result};
use super::{Actor, Tx, db_error};
use crate::{AppError, graph};

const FIELDS: [&str; 12] = [
    "hub_title",
    "hub_project",
    "hub_body",
    "hub_priority",
    "hub_status",
    "hub_tag",
    "hub_due",
    "hub_waiting",
    "hub_repeat",
    "hub_effort",
    "hub_delay",
    "hub_comment",
];

/// The new objects of a program by the variable that names each.
pub(super) type New = HashMap<String, String>;

type Fields = BTreeMap<String, BTreeSet<String>>;

/// A fact about a ticket or a link between objects, by the full name of its predicate.
pub(super) fn is_fact(statement: &Stmt, vocab: &Vocab) -> bool {
    let lit = match statement {
        Stmt::RetractFact(lit) => lit,
        Stmt::Derive(c) => &c.head,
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

#[derive(Default)]
struct TicketChange {
    circle: Option<String>,
    fields: Vec<(String, String, bool)>,
    effort: Option<i64>,
    delay: Option<[i64; 3]>,
}

fn points(term: &Term) -> Result<i64> {
    if let Term::Val(Val::Num(n)) = term
        && let Some(value) = crate::plan::FIB.into_iter().find(|&v| v as f64 == n.0)
    {
        return Ok(value);
    }
    Err(Error::new(
        "Use numeric planning points: 1, 2, 3, 5, 8, 13 or 21",
    ))
}

impl TicketChange {
    fn planning(&mut self, field: &str, values: &[Term], retract: bool) -> Result<()> {
        if retract {
            return Err(Error::new("Replace planning inputs without retract"));
        }
        let duplicate = match (field, values) {
            ("hub_effort", [e]) => self.effort.replace(points(e)?).is_some(),
            ("hub_delay", [b, c, o]) => self
                .delay
                .replace([points(b)?, points(c)?, points(o)?])
                .is_some(),
            _ => return Err(Error::new("Use hub_effort(T,P) or hub_delay(T,B,C,O)")),
        };
        if duplicate {
            return Err(Error::new("Only one change per planning field per ticket"));
        }
        Ok(())
    }

    // Append versions under the caller's row policies. Preserve the schedule, and skip identical retries.
    async fn save_plan(&self, tx: &mut Tx, seq: i64) -> Result<()> {
        if self.effort.is_none() && self.delay.is_none() {
            return Ok(());
        }
        // The estimate form holds only the key of the ticket. Wait for it, so that the next statement reads its schedule.
        sqlx::query("select from public.tickets where seq=$1 for update")
            .bind(seq)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        if let Some(e) = self.effort {
            sqlx::query(
                "insert into plan.ticket_estimate
                 (ticket_seq, effort_sp, aggressive_hd, safe_hd, remaining_hd, start_not_before)
                 select $1, $2::int, p.aggressive_hd, p.safe_hd, p.remaining_hd, p.start_not_before
                 from (values (1)) as seed(n) left join plan.ticket_estimate p
                 on p.account=public.instance_account() and p.ticket_seq=$1 and p.valid_to is null
                 where p.effort_sp is distinct from $2::int",
            )
            .bind(seq)
            .bind(e)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        }
        if let Some([b, c, o]) = self.delay {
            sqlx::query(
                "insert into plan.ticket_wsjf (ticket_seq, business_value, time_criticality, risk_opportunity)
                 select $1, $2::int, $3::int, $4::int where not exists (
                    select from plan.ticket_wsjf where account=public.instance_account()
                    and ticket_seq=$1 and valid_to is null
                    and (business_value,time_criticality,risk_opportunity)=($2::int,$3::int,$4::int))",
            )
            .bind(seq).bind(b).bind(c).bind(o).execute(&mut **tx).await.map_err(db_error)?;
        }
        Ok(())
    }
}

pub(super) async fn write(
    tx: &mut Tx,
    actor: &Actor,
    facts: Vec<(Stmt, Option<String>)>,
) -> Result<New> {
    let mut new = New::new();
    let mut tickets = BTreeMap::<String, TicketChange>::new();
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
        let Some(circle) = circle.filter(|_| name != "_") else {
            return Err(Error::new(
                "Name a new ticket and its circle: ticket(T)@\"circle\"",
            ));
        };
        let id: String = sqlx::query_scalar("select graph.short_id(graph.next_node_id())")
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        tickets.entry(id.clone()).or_default().circle = Some(circle);
        if new.insert(name.clone(), id).is_some() {
            return Err(Error::new("Only one change per fact key in a program"));
        }
    }
    let mut seen = BTreeSet::new();
    let mut edges = vec![];
    let mut comments = vec![];
    for (mut lit, retract) in links {
        bind(&mut lit, &new);
        if matches!(lit.pred.as_str(), "hub_effort" | "hub_delay") {
            let [Term::Val(Val::Str(id)), values @ ..] = lit.args.as_slice() else {
                return Err(Error::new("Planning inputs need a ticket ID"));
            };
            tickets
                .entry(id.clone())
                .or_default()
                .planning(&lit.pred, values, retract)?;
            continue;
        }
        let [Term::Val(Val::Str(id)), Term::Val(Val::Str(value))] = lit.args.as_slice() else {
            return Err(Error::new(format!(
                "{} takes two strings. A variable names a new ticket of the same program",
                lit.pred
            )));
        };
        if !seen.insert((lit.pred.clone(), id.clone(), value.clone())) {
            return Err(Error::new("Only one change per fact key in a program"));
        }
        if lit.pred == "hub_comment" {
            comments.push((id.clone(), value.clone(), retract));
        } else if FIELDS.contains(&lit.pred.as_str()) {
            let change = (lit.pred.clone(), value.clone(), retract);
            tickets.entry(id.clone()).or_default().fields.push(change);
        } else {
            edges.push((!retract, lit.pred.clone(), id.clone(), value.clone()));
        }
    }
    // A comment also writes rows of its ticket (the journal of the tracker), so the order of a program must not matter.
    if !comments.is_empty() {
        let all = tickets.keys().chain(comments.iter().map(|c| &c.0));
        lock(tx, &all.cloned().collect()).await?;
    }
    for (id, change) in tickets {
        let seq = ticket(tx, &id, change.circle.as_deref(), &change.fields).await?;
        change.save_plan(tx, seq).await?;
    }
    for (id, text, retract) in comments {
        comment(tx, &id, &text, retract).await?;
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

/// Adds a comment to a ticket or withdraws the actor's own comments with this text.
async fn comment(tx: &mut Tx, id: &str, text: &str, retract: bool) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::new("hub_comment needs a text"));
    }
    let seq: Option<i64> = sqlx::query_scalar(
        "select ticket_seq from graph.ticket where account=public.instance_account() and node_id=$1",
    )
    .bind(object(id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    let seq = seq.ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("No ticket {id}")))?;
    if !retract {
        return crate::comments::add(tx, seq, text, true)
            .await
            .map_err(db_error);
    }
    let gone = sqlx::query("delete from public.ticket_comment where ticket_seq=$1 and text=$2")
        .bind(seq)
        .bind(text)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?
        .rows_affected();
    if gone == 0 {
        return Err(Error(
            StatusCode::CONFLICT,
            format!("No comment of yours with this text on ticket {id}"),
        ));
    }
    Ok(())
}

/// Holds the rows behind these objects until the transaction ends. An object without a row of its own needs no lock:
/// facts and links have the locks of their writers. The order is that of write(), so that two programs do not wait for
/// each other.
pub(super) async fn lock(tx: &mut Tx, ids: &BTreeSet<String>) -> Result<()> {
    let ids: Vec<i64> = ids.iter().filter_map(|id| object(id)).collect();
    // A link to a ticket needs only its key, so it does not wait for this lock.
    // An array is known before the scan. With a join PostgreSQL checks the right to write on every ticket first.
    sqlx::query(
        "select from public.tickets
         where seq=any(array(select ticket_seq from graph.ticket where account=public.instance_account() and node_id=any($1)))
         order by array_position($1, (select node_id from graph.ticket where account=public.instance_account() and ticket_seq=seq))
         for no key update",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// The number behind an object ID.
pub(super) fn object(id: &str) -> Option<i64> {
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
    changes: &[(String, String, bool)],
) -> Result<i64> {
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
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Row> = sqlx::query_as(
            "select t.seq,t.summary,t.project,t.body,t.priority,t.status,t.tags,t.due_on::text,t.waiting_for,t.repeat_every from public.tickets t
             where t.seq=(select g.ticket_seq from graph.ticket g where g.account=public.instance_account() and g.node_id=$1)
             for no key update",
        )
        .bind(number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
        let Some((found, title, project, body, priority, status, tags, due, waiting, repeat)) = row
        else {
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
            ("hub_due", due),
            ("hub_waiting", waiting),
            ("hub_repeat", repeat),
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
        return Ok(seq);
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
    let (due, waiting, repeat) = (one("hub_due"), one("hub_waiting"), one("hub_repeat"));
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
        (due.is_none_or(crate::valid_day), crate::DUE_RULE),
        (repeat.is_none_or(crate::valid_repeat), crate::REPEAT_RULE),
    ] {
        if !valid {
            return Err(Error::new(message));
        }
    }
    if waiting
        != before
            .get("hub_waiting")
            .and_then(|v| v.first().map(String::as_str))
    {
        crate::people::check_waiting(tx, waiting)
            .await
            .map_err(failed)?;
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
    // An update of its own, so that the journal and the inbox hear of them on a new ticket too. Before the status of a ticket
    // that is being finished, which passes the repetition on. Only the changed ones.
    let changed = ["hub_due", "hub_waiting", "hub_repeat"]
        .map(|f| one(f) != before.get(f).and_then(|v| v.first().map(String::as_str)));
    let mut details = changed.contains(&true).then(|| {
        sqlx::query(
            "update public.tickets set due_on=case when $2 then $3::date else due_on end,
             waiting_for=case when $4 then $5 else waiting_for end,
             repeat_every=case when $6 then $7 else repeat_every end where seq=$1",
        )
        .bind(seq)
        .bind(changed[0])
        .bind(due)
        .bind(changed[1])
        .bind(waiting)
        .bind(changed[2])
        .bind(repeat)
    });
    if circle.is_none()
        && status == "done"
        && let Some(details) = details.take()
    {
        details.execute(&mut **tx).await.map_err(db_error)?;
    }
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
    if let Some(details) = details {
        details.execute(&mut **tx).await.map_err(db_error)?;
    }
    Ok(seq)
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
