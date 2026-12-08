//! Personal Jira Cloud API tokens from the installation's mounted secret.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::header::HeaderValue;
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    email: String,
    token: String,
}

impl Credential {
    fn basic_header(self) -> anyhow::Result<HeaderValue> {
        let valid_email = self.email.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        }) && !self
            .email
            .chars()
            .any(|c| c == ':' || c.is_whitespace() || c.is_control());
        let valid_token = !self.token.is_empty()
            && !self
                .token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control());
        ensure!(
            valid_email && valid_token,
            "invalid Jira PAT email or token"
        );
        let value = STANDARD.encode(format!("{}:{}", self.email, self.token));
        let mut header = HeaderValue::try_from(format!("Basic {value}"))
            .context("invalid Jira PAT authorization header")?;
        header.set_sensitive(true);
        Ok(header)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialFile {
    poll: Credential,
    #[serde(default, deserialize_with = "unique_users")]
    users: BTreeMap<String, Credential>,
}

fn unique_users<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Credential>, D::Error> {
    struct Users;
    impl<'de> Visitor<'de> for Users {
        type Value = BTreeMap<String, Credential>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of unique Hub actors to Jira credentials")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut users = BTreeMap::new();
            while let Some((actor, credential)) = map.next_entry()? {
                if users.insert(actor, credential).is_some() {
                    return Err(A::Error::custom("duplicate Jira PAT actor"));
                }
            }
            Ok(users)
        }
    }
    deserializer.deserialize_map(Users)
}

pub(crate) struct PatCredentials {
    poll: HeaderValue,
    users: BTreeMap<String, HeaderValue>,
}

impl PatCredentials {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        let json = std::fs::read(path).context("read Jira PAT credential file")?;
        Self::parse(&json)
    }

    fn parse(json: &[u8]) -> anyhow::Result<Self> {
        let file: CredentialFile = serde_json::from_slice(json)
            .map_err(|_| anyhow!("invalid Jira PAT credential JSON"))?;
        let poll = file.poll.basic_header()?;
        let mut users = BTreeMap::new();
        for (actor, credential) in file.users {
            ensure!(
                actor.len() <= 200
                    && !actor.chars().any(char::is_control)
                    && actor
                        .strip_prefix("user:")
                        .is_some_and(|id| !id.is_empty() && id.trim() == id),
                "Jira PAT actor must be a Hub user identifier"
            );
            users.insert(actor, credential.basic_header()?);
        }
        Ok(Self { poll, users })
    }

    pub(crate) fn poll_header(&self) -> HeaderValue {
        self.poll.clone()
    }

    pub(crate) fn user_header(&self, actor: &str) -> Option<HeaderValue> {
        self.users.get(actor).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_basic_credentials_by_exact_user_and_marks_headers_sensitive() {
        let credentials = PatCredentials::parse(
            br#"{
                "poll": {"email":"poll@example.test","token":"read-only"},
                "users": {"user:hub-user": {"email":"writer@example.test","token":"write-example"}}
            }"#,
        )
        .unwrap();
        let poll = credentials.poll_header();
        let writer = credentials.user_header("user:hub-user").unwrap();
        for (header, expected) in [
            (poll, "poll@example.test:read-only"),
            (writer, "writer@example.test:write-example"),
        ] {
            assert!(header.is_sensitive());
            assert!(header == format!("Basic {}", STANDARD.encode(expected)));
        }
        assert!(credentials.user_header("user:missing").is_none());
        assert!(credentials.user_header("agent:hub-user").is_none());

        let read_only =
            PatCredentials::parse(br#"{"poll":{"email":"poll@example.test","token":"example"}}"#)
                .unwrap();
        assert!(read_only.user_header("user:hub-user").is_none());
    }

    #[test]
    fn rejects_bad_credentials_without_including_their_values_in_errors() {
        let invalid = [
            br#"{"poll":{"email":"invalid:email@example.test","token":"private-example"}}"#.as_slice(),
            br#"{"poll":{"email":"poll@example.test","token":"private-example\n"}}"#,
            br#"{"poll":{"email":"poll@example.test","token":"private-example"},"users":{"user: ":{"email":"writer@example.test","token":"private-example"}}}"#,
            br#"{"poll":{"email":"poll@example.test","token":"private-example"},"users":{"user:a":{"email":"a@example.test","token":"private-example"},"user:a":{"email":"b@example.test","token":"private-example"}}}"#,
            br#"{"poll":{"email":"poll@example.test","token":"private-example","private-example":true}}"#,
        ];
        for bytes in invalid {
            let error = PatCredentials::parse(bytes).err().expect("bad credentials");
            assert!(!format!("{error:#}").contains("private-example"));
        }
    }
}
