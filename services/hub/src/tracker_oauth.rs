//! Short-lived Jira access tokens for Atlassian OAuth 2.0 service accounts.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, ensure};
use reqwest::{header::HeaderValue, redirect::Policy};
use serde::Deserialize;
use tokio::sync::Mutex;

const TOKEN_ENDPOINT: &str = "https://auth.atlassian.com/oauth/token";

#[derive(Deserialize)]
struct Credential {
    client_id: String,
    client_secret: String,
}

impl Credential {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let json = std::fs::read(path).context("read Jira OAuth credential file")?;
        let credential: Self = serde_json::from_slice(&json)
            .map_err(|_| anyhow!("invalid Jira OAuth credential JSON"))?;
        ensure!(
            !credential.client_id.trim().is_empty() && !credential.client_secret.trim().is_empty(),
            "Jira OAuth credential requires client_id and client_secret"
        );
        Ok(credential)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
}

struct CachedToken {
    header: HeaderValue,
    refresh_at: Instant,
}

#[derive(Default)]
struct Cache {
    token: Option<CachedToken>,
    retry_at: Option<Instant>,
}

pub(crate) struct OAuth {
    credential_path: PathBuf,
    endpoint: String,
    http: reqwest::Client,
    cache: Mutex<Cache>,
}

impl OAuth {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        Credential::read(path)?;
        Ok(Self {
            credential_path: path.to_owned(),
            endpoint: TOKEN_ENDPOINT.to_owned(),
            http: reqwest::Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(20))
                .build()
                .context("Jira OAuth HTTP client")?,
            cache: Mutex::new(Cache::default()),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint(path: &Path, endpoint: String) -> anyhow::Result<Self> {
        Ok(Self {
            endpoint,
            ..Self::load(path)?
        })
    }

    pub(crate) async fn token(&self) -> anyhow::Result<HeaderValue> {
        let mut cache = self.cache.lock().await;
        let now = Instant::now();
        if let Some(token) = &cache.token
            && now < token.refresh_at
        {
            return Ok(token.header.clone());
        }
        ensure!(
            cache.retry_at.is_none_or(|retry| now >= retry),
            "Jira OAuth refresh is temporarily paused"
        );
        match self.refresh(now).await {
            Ok(token) => {
                let header = token.header.clone();
                cache.token = Some(token);
                cache.retry_at = None;
                Ok(header)
            }
            Err(error) => {
                cache.retry_at = Some(Instant::now() + Duration::from_secs(30));
                Err(error)
            }
        }
    }

    pub(crate) async fn invalidate(&self, header: &HeaderValue) {
        let mut cache = self.cache.lock().await;
        if cache
            .token
            .as_ref()
            .is_some_and(|token| token.header.eq(header))
        {
            cache.token = None;
        }
    }

    async fn refresh(&self, now: Instant) -> anyhow::Result<CachedToken> {
        let credential = Credential::read(&self.credential_path)?;
        let response = self
            .http
            .post(&self.endpoint)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", &credential.client_id),
                ("client_secret", &credential.client_secret),
            ])
            .send()
            .await
            .context("request Jira OAuth token")?;
        ensure!(
            response.status().is_success(),
            "Jira OAuth token endpoint returned {}",
            response.status()
        );
        let body = response
            .bytes()
            .await
            .context("read Jira OAuth token response")?;
        let token: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("invalid Jira OAuth token response"))?;
        ensure!(
            token.token_type.eq_ignore_ascii_case("bearer")
                && token.expires_in > 0
                && !token.access_token.is_empty()
                && !token.access_token.bytes().any(|b| b.is_ascii_whitespace()),
            "invalid Jira OAuth bearer token"
        );
        let mut header = HeaderValue::try_from(format!("Bearer {}", token.access_token))
            .context("invalid Jira OAuth Authorization header")?;
        header.set_sensitive(true);
        let lifetime = Duration::from_secs(token.expires_in.min(3600));
        let refresh_at = now + lifetime - (lifetime / 10).min(Duration::from_secs(30));
        Ok(CachedToken { header, refresh_at })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::Arc,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Form, Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn oauth_caches_and_refreshes_using_the_current_credentials() {
        async fn exchange(
            State(requests): State<Arc<AtomicUsize>>,
            Form(fields): Form<HashMap<String, String>>,
        ) -> impl IntoResponse {
            let attempt = requests.fetch_add(1, Ordering::SeqCst) + 1;
            assert_eq!(fields["grant_type"], "client_credentials");
            assert_eq!(fields.len(), 3);
            match fields["client_id"].as_str() {
                "sample +&" => assert_eq!(fields["client_secret"], "original&example"),
                "sample rotated" => assert_eq!(fields["client_secret"], "rotated+example"),
                "sample invalid" => {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error_description": fields["client_secret"]})),
                    );
                }
                _ => panic!("unexpected mock credential"),
            }
            (
                StatusCode::OK,
                Json(
                    json!({"token_type":"Bearer", "expires_in":3600, "access_token":format!("mock-{attempt}")}),
                ),
            )
        }

        let requests = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/oauth/token", post(exchange))
            .with_state(requests.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = std::env::temp_dir().join(format!("hub-jira-oauth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("credential.json");
        let write_credential = |id, secret| {
            std::fs::write(
                &file,
                json!({"client_id": id, "client_secret": secret}).to_string(),
            )
            .unwrap();
        };
        write_credential("sample +&", "original&example");
        let oauth = OAuth::with_endpoint(&file, endpoint).unwrap();
        let (first, shared) = tokio::join!(oauth.token(), oauth.token());
        let first = first.unwrap();
        assert_eq!(first, "Bearer mock-1");
        assert_eq!(shared.unwrap(), first);
        assert!(first.is_sensitive());
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        write_credential("sample rotated", "rotated+example");
        oauth.cache.lock().await.token.as_mut().unwrap().refresh_at = Instant::now();
        let second = oauth.token().await.unwrap();
        assert_eq!(second, "Bearer mock-2");
        oauth.invalidate(&first).await;
        assert_eq!(oauth.token().await.unwrap(), second);

        write_credential("sample invalid", "redact-this-example");
        oauth.invalidate(&second).await;
        let error = oauth.token().await.unwrap_err();
        assert!(!format!("{error:#}").contains("redact-this-example"));
        assert!(oauth.token().await.is_err());
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
