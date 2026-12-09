//! Hub seeds from a directory (step 2.6 of the factory plan): `people.toml`, `components.toml`, `scopes.toml`,
//! `repositories.toml`, `tracker.toml`, `delivery.json`, `meeting-knowledge-grants.json`, `tickets/*.jsonl`
//! and `links/*.jsonl` (by file name) are read at startup from `HUB_SEED_DIR` instead of being embedded in the binary.
//! That way an installation carries its data next to the image, not inside it.
//!
//! No directory (the variable is unset or the path does not exist) or not a single seed file in it: with `HUB_SEED_REQUIRED=true`
//! the start fails, otherwise hub starts without seeds. Missing files skip their seed, except that meeting knowledge
//! grants replace the set with empty. A file that cannot be read or parsed makes startup fail.
//!
//! The image may carry the seeds `services/hub/seed` in `/seed` (`services/Dockerfile`) until step 5.4, where the
//! directory comes from a ConfigMap in the installation values; the installation values set `HUB_SEED_DIR=/seed` and
//! `HUB_SEED_REQUIRED=true` (hub.env).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json};

use crate::{meetings, migrations, people, tx};

const MEETING_KNOWLEDGE_GRANTS: &str = "meeting-knowledge-grants.json";
const TICKET_READINESS: &str = "ticket-readiness.json";
const PROJECT_SCHEDULE: &str = "project-schedule.json";
const PROJECT_FLOW: &str = "project-flow.json";

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
struct MeetingKnowledgeGrant {
    series: String,
    occurrence: String,
    person: String,
}

/// Seed file texts; `None`: the file is not in the directory.
#[derive(Default, Debug)]
pub struct Seeds {
    pub people: Option<String>,
    pub components: Option<String>,
    pub scopes: Option<String>,
    pub repositories: Option<String>,
    /// `tracker.toml`: the tracker sync is on only with this file.
    pub tracker: Option<String>,
    pub delivery: Option<String>,
    pub ticket_readiness: Option<String>,
    pub project_schedule: Option<String>,
    pub project_flow: Option<String>,
    meeting_knowledge_grants: Option<Vec<MeetingKnowledgeGrant>>,
    /// `tickets/*.jsonl`: file name and text, in ascending name order.
    pub tickets: Vec<(String, String)>,
    /// `links/*.jsonl`: file name and text, in ascending name order.
    pub links: Vec<(String, String)>,
}

impl Seeds {
    /// Seeds by `HUB_SEED_DIR` and `HUB_SEED_REQUIRED` (`true` or `1`).
    pub fn from_env() -> anyhow::Result<Self> {
        let dir = std::env::var_os("HUB_SEED_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from);
        let required = matches!(
            std::env::var("HUB_SEED_REQUIRED").as_deref(),
            Ok("true" | "1")
        );
        Self::load(dir.as_deref(), required)
    }

    /// The seed directory, or an empty set if there is no directory and it is not required.
    pub fn load(dir: Option<&Path>, required: bool) -> anyhow::Result<Self> {
        let Some(dir) = dir.filter(|d| d.is_dir()) else {
            anyhow::ensure!(
                !required,
                "HUB_SEED_REQUIRED=true, but HUB_SEED_DIR ({}) is not a directory",
                dir.map_or("unset".into(), |d| d.display().to_string())
            );
            tracing::warn!(
                dir = dir.map(|d| d.display().to_string()),
                "no seed directory (HUB_SEED_DIR unset or missing): starting without seeds"
            );
            return Ok(Self::default());
        };
        let seeds = Self::read(dir)?;
        anyhow::ensure!(
            !required || !seeds.files().is_empty(),
            "HUB_SEED_REQUIRED=true, but {} has no seed files",
            dir.display()
        );
        tracing::info!(dir = %dir.display(), files = ?seeds.files(), "seed directory");
        Ok(seeds)
    }

    /// Reading an existing directory.
    pub fn read(dir: &Path) -> anyhow::Result<Self> {
        let file = |name: &str| optional(&dir.join(name));
        Ok(Self {
            people: file("people.toml")?,
            components: file("components.toml")?,
            scopes: file("scopes.toml")?,
            repositories: file("repositories.toml")?,
            tracker: file("tracker.toml")?,
            delivery: file("delivery.json")?,
            ticket_readiness: file(TICKET_READINESS)?,
            project_schedule: file(PROJECT_SCHEDULE)?,
            project_flow: file(PROJECT_FLOW)?,
            meeting_knowledge_grants: file(MEETING_KNOWLEDGE_GRANTS)?
                .as_deref()
                .map(parse_meeting_knowledge_grants)
                .transpose()
                .with_context(|| {
                    format!("parse {}", dir.join(MEETING_KNOWLEDGE_GRANTS).display())
                })?,
            tickets: jsonl(&dir.join("tickets"))?,
            links: jsonl(&dir.join("links"))?,
        })
    }

    /// Names of the files found, for the log.
    pub fn files(&self) -> Vec<String> {
        [
            ("people.toml", &self.people),
            ("components.toml", &self.components),
            ("scopes.toml", &self.scopes),
            ("repositories.toml", &self.repositories),
            ("tracker.toml", &self.tracker),
            ("delivery.json", &self.delivery),
            (TICKET_READINESS, &self.ticket_readiness),
            (PROJECT_SCHEDULE, &self.project_schedule),
            (PROJECT_FLOW, &self.project_flow),
        ]
        .into_iter()
        .filter(|(_, t)| t.is_some())
        .map(|(n, _)| n.to_owned())
        .chain(
            self.meeting_knowledge_grants
                .as_ref()
                .map(|_| MEETING_KNOWLEDGE_GRANTS.to_owned()),
        )
        .chain(self.tickets.iter().map(|(n, _)| format!("tickets/{n}")))
        .chain(self.links.iter().map(|(n, _)| format!("links/{n}")))
        .collect()
    }

    pub(crate) async fn sync_meeting_knowledge_grants(&self, db: &PgPool) -> anyhow::Result<()> {
        if migrations::Source::from_env()? != migrations::Source::Baseline {
            return Ok(());
        }
        let grants = self.meeting_knowledge_grants.as_deref().unwrap_or_default();
        let mut transaction = db
            .begin()
            .await
            .context("begin meeting knowledge grants seed")?;
        tx::set_actor(
            &mut transaction,
            &tx::Actor::seed("meeting-knowledge-grants"),
        )
        .await?;
        sqlx::query("select graph.replace_meeting_knowledge_grants($1)")
            .bind(Json(grants))
            .execute(&mut *transaction)
            .await
            .context("replace meeting knowledge grants")?;
        transaction
            .commit()
            .await
            .context("commit meeting knowledge grants seed")
    }
}

pub(crate) async fn sync_scoped_ticket_readiness(db: &PgPool) -> anyhow::Result<()> {
    let Some(dir) = std::env::var_os("HUB_SEED_DIR").filter(|dir| !dir.is_empty()) else {
        return Ok(());
    };
    let text = optional(&PathBuf::from(dir).join(TICKET_READINESS))?;
    sync_ticket_readiness(db, text.as_deref()).await
}

pub(crate) async fn sync_project_flow(db: &PgPool, text: Option<&str>) -> anyhow::Result<()> {
    let Some(text) = text else { return Ok(()) };
    anyhow::ensure!(
        migrations::uses_baseline(),
        "project flow requires the baseline"
    );
    let streams: serde_json::Value =
        serde_json::from_str(text).context("parse project-flow.json")?;
    let mut transaction = db.begin().await.context("begin project flow seed")?;
    tx::set_actor(&mut transaction, &tx::Actor::seed("project-flow")).await?;
    sqlx::query("select plan.replace_flow_streams($1)")
        .bind(Json(streams))
        .execute(&mut *transaction)
        .await
        .context("replace project flow declarations")?;
    transaction
        .commit()
        .await
        .context("commit project flow declarations")
}

pub(crate) async fn sync_ticket_readiness(db: &PgPool, text: Option<&str>) -> anyhow::Result<()> {
    let Some(text) = text else {
        return Ok(());
    };
    anyhow::ensure!(
        migrations::uses_baseline(),
        "ticket readiness requires baseline migration 1024"
    );
    let policies: Vec<serde_json::Value> =
        serde_json::from_str(text).context("parse ticket-readiness.json")?;
    let mut transaction = db.begin().await.context("begin ticket readiness seed")?;
    tx::set_actor(&mut transaction, &tx::Actor::seed("ticket-readiness")).await?;
    sqlx::query("select plan.replace_readiness_policies($1)")
        .bind(Json(policies))
        .execute(&mut *transaction)
        .await
        .context("replace ticket readiness policies")?;
    transaction
        .commit()
        .await
        .context("commit ticket readiness policies")
}

fn parse_meeting_knowledge_grants(text: &str) -> anyhow::Result<Vec<MeetingKnowledgeGrant>> {
    let grants: Vec<MeetingKnowledgeGrant> = serde_json::from_str(text)?;
    anyhow::ensure!(
        grants.len() <= 500,
        "meeting knowledge grants allow at most 500 entries"
    );
    let mut seen = HashSet::new();
    for grant in &grants {
        anyhow::ensure!(
            meetings::key(&grant.series)
                && meetings::key(&grant.occurrence)
                && people::valid_handle(&grant.person),
            "meeting knowledge grant has an invalid series, occurrence or person"
        );
        anyhow::ensure!(seen.insert(grant), "duplicate meeting knowledge grant");
    }
    Ok(grants)
}

/// The `*.jsonl` files of a subdirectory: name and text in ascending name order; no subdirectory: none.
fn jsonl(dir: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry
            .with_context(|| format!("read {}", dir.display()))?
            .path();
        if path.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(|| format!("{}: name is not UTF-8", path.display()))?
                .to_owned();
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            out.push((name, text));
        }
    }
    out.sort();
    Ok(out)
}

/// File text; `None` if there is no file. Any other read error fails the start.
fn optional(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// The seed directories in the tree for the parse tests: the neutral example and, when the tree carries one, the seed of
/// the install the image is built for (`services/hub/seed`, copied to /seed by services/Dockerfile).
#[cfg(test)]
pub fn tree_dirs() -> Vec<PathBuf> {
    let install = Path::new(env!("CARGO_MANIFEST_DIR")).join("seed");
    let mut dirs = vec![example_dir()];
    if install.is_dir() {
        dirs.push(install);
    }
    dirs
}

/// Neutral seed example (`examples/seed` at the repository root).
#[cfg(test)]
pub fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/seed")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Temporary test directory; removed when the test exits, including on panic.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("hub-seed-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_dir_fails_only_when_required() {
        let tmp = Tmp::new("missing");
        let gone = tmp.0.join("nope");
        let e = Seeds::load(Some(&gone), true).unwrap_err().to_string();
        assert!(e.contains("HUB_SEED_REQUIRED"), "{e}");
        assert!(Seeds::load(None, true).is_err());
        let s = Seeds::load(Some(&gone), false).unwrap();
        assert!(s.files().is_empty());
        assert!(Seeds::load(None, false).unwrap().files().is_empty());
    }

    // An empty directory with a required seed (image built without `seed/`) fails the start instead of starting without data.
    #[test]
    fn empty_dir_fails_only_when_required() {
        let tmp = Tmp::new("empty");
        let e = Seeds::load(Some(&tmp.0), true).unwrap_err().to_string();
        assert!(e.contains("no seed files"), "{e}");
        assert!(Seeds::load(Some(&tmp.0), false).unwrap().files().is_empty());
    }

    #[test]
    fn reads_files_and_links_by_name() {
        let tmp = Tmp::new("read");
        std::fs::write(tmp.0.join("people.toml"), "[[person]]\n").unwrap();
        std::fs::write(tmp.0.join("delivery.json"), "{}").unwrap();
        std::fs::create_dir(tmp.0.join("links")).unwrap();
        std::fs::write(tmp.0.join("links/b.jsonl"), "b").unwrap();
        std::fs::write(tmp.0.join("links/a.jsonl"), "a").unwrap();
        std::fs::write(tmp.0.join("links/notes.txt"), "x").unwrap();
        std::fs::create_dir(tmp.0.join("tickets")).unwrap();
        std::fs::write(tmp.0.join("tickets/t.jsonl"), "t").unwrap();
        let s = Seeds::load(Some(&tmp.0), true).unwrap();
        assert_eq!(s.people.as_deref(), Some("[[person]]\n"));
        assert_eq!(s.components, None);
        assert_eq!(s.delivery.as_deref(), Some("{}"));
        assert_eq!(
            s.links,
            [
                ("a.jsonl".into(), "a".into()),
                ("b.jsonl".into(), "b".into())
            ]
        );
        assert_eq!(s.tickets, [("t.jsonl".into(), "t".into())]);
        assert_eq!(
            s.files(),
            [
                "people.toml",
                "delivery.json",
                "tickets/t.jsonl",
                "links/a.jsonl",
                "links/b.jsonl"
            ]
        );
    }

    #[test]
    fn unreadable_file_fails() {
        let tmp = Tmp::new("bad");
        // A directory in place of a file: reading fails with something other than NotFound.
        std::fs::create_dir(tmp.0.join("scopes.toml")).unwrap();
        assert!(Seeds::read(&tmp.0).is_err());
    }

    #[test]
    fn reads_optional_meeting_knowledge_grants() {
        let tmp = Tmp::new("knowledge-grants");
        let file = tmp.0.join(MEETING_KNOWLEDGE_GRANTS);
        std::fs::write(
            &file,
            r#"[{"series":"planning","occurrence":"weekly-1","person":"alice"}]"#,
        )
        .unwrap();
        let seeds = Seeds::load(Some(&tmp.0), true).unwrap();
        assert_eq!(seeds.files(), [MEETING_KNOWLEDGE_GRANTS]);
        let grants = seeds.meeting_knowledge_grants.unwrap();
        assert_eq!(grants[0].series, "planning");
        assert_eq!(grants[0].occurrence, "weekly-1");
        assert_eq!(grants[0].person, "alice");

        std::fs::write(&file, "[]").unwrap();
        assert_eq!(
            Seeds::load(Some(&tmp.0), true)
                .unwrap()
                .meeting_knowledge_grants,
            Some(vec![])
        );
        std::fs::remove_file(file).unwrap();
        assert!(
            Seeds::load(Some(&tmp.0), false)
                .unwrap()
                .meeting_knowledge_grants
                .is_none()
        );
    }

    #[test]
    fn rejects_invalid_meeting_knowledge_grants() {
        let entry = r#"{"series":"planning","occurrence":"weekly-1","person":"alice"}"#;
        for invalid in [
            format!("[{entry},{entry}]"),
            format!("[{}]", [entry; 501].join(",")),
            format!("[{}]", entry.replace("weekly-1", "..")),
            format!("[{}]", entry.replace("alice", "none")),
            format!("[{}]", entry.replace("planning", ".")),
            format!("[{}]", entry.replace("}", r#","unexpected":true}"#)),
        ] {
            assert!(parse_meeting_knowledge_grants(&invalid).is_err());
        }
    }

    // The ticket seed and the tracker are optional for an install (tickets usually come from the hub itself); the example has one.
    #[test]
    fn tree_seed_dirs_have_every_file() {
        for dir in tree_dirs() {
            let s = Seeds::read(&dir).unwrap();
            let n = s
                .files()
                .iter()
                .filter(|f| {
                    !f.starts_with("tickets/")
                        && *f != "tracker.toml"
                        && *f != "delivery.json"
                        && *f != MEETING_KNOWLEDGE_GRANTS
                })
                .count();
            assert_eq!(n, 5, "{}: {:?}", dir.display(), s.files());
        }
        assert!(!Seeds::read(&example_dir()).unwrap().tickets.is_empty());
    }
}
