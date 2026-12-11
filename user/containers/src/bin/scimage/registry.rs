//! A client of the OCI distribution API (registry v2), for pulling.

use reqwest::{Client, Response, StatusCode, header};
use scarlet_containers::image::{Digest, MANIFEST_ACCEPT, Reference, bearer_challenge};
use sha2::{Digest as _, Sha256};
use std::io::Write;
use std::path::Path;

pub struct Registry {
    client: Client,
    /// `https://<host>/v2/<repository>`.
    base: String,
    repository: String,
    token: Option<String>,
}

impl Registry {
    pub fn new(reference: &Reference) -> Result<Self, String> {
        let client = Client::builder()
            .user_agent("scimage")
            .build()
            .map_err(|error| format!("cannot make an HTTP client: {error}"))?;
        Ok(Self {
            client,
            base: format!("https://{}/v2/{}", reference.host(), reference.repository),
            repository: reference.repository.clone(),
            token: None,
        })
    }

    /// Get a token for pulling as the registry's challenge says to.
    async fn authenticate(&mut self, challenge: &str) -> Result<(), String> {
        let parameters = bearer_challenge(challenge)
            .ok_or_else(|| format!("unsupported authentication: {challenge}"))?;
        let realm = parameters
            .iter()
            .find(|(key, _)| key == "realm")
            .map(|(_, value)| value.clone())
            .ok_or("authentication challenge without a realm")?;
        let mut url = reqwest::Url::parse(&realm).map_err(|_| format!("bad realm {realm}"))?;
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in &parameters {
                if key == "service" {
                    query.append_pair("service", value);
                }
            }
            let scope = parameters
                .iter()
                .find(|(key, _)| key == "scope")
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| format!("repository:{}:pull", self.repository));
            query.append_pair("scope", &scope);
        }
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|error| format!("cannot get a token: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("token request failed: {}", response.status()));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| format!("cannot read the token: {error}"))?;
        let body: serde_json::Value =
            serde_json::from_slice(&body).map_err(|error| format!("malformed token: {error}"))?;
        let token = body
            .get("token")
            .or_else(|| body.get("access_token"))
            .and_then(|token| token.as_str())
            .ok_or("no token in the token response")?;
        self.token = Some(token.to_owned());
        Ok(())
    }

    /// GET `path` under the repository, authenticating once if asked to.
    async fn get(&mut self, path: &str, accept: Option<&str>) -> Result<Response, String> {
        let url = format!("{}/{path}", self.base);
        for attempt in 0..2 {
            let mut request = self.client.get(&url);
            if let Some(accept) = accept {
                request = request.header(header::ACCEPT, accept);
            }
            if let Some(token) = &self.token {
                // reqwest drops this header on a redirect to another host,
                // as blob downloads to a CDN are.
                request = request.bearer_auth(token);
            }
            let response = request
                .send()
                .await
                .map_err(|error| format!("{url}: {error}"))?;
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                let challenge = response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| format!("{url}: unauthorized"))?
                    .to_owned();
                self.authenticate(&challenge).await?;
                continue;
            }
            if !response.status().is_success() {
                return Err(match response.status() {
                    StatusCode::NOT_FOUND => format!("{url}: not found"),
                    status => format!("{url}: {status}"),
                });
            }
            return Ok(response);
        }
        Err(format!("{url}: unauthorized"))
    }

    /// A manifest or index by tag or digest: its media type and body.
    pub async fn manifest(&mut self, reference: &str) -> Result<(Option<String>, Vec<u8>), String> {
        let response = self
            .get(&format!("manifests/{reference}"), Some(MANIFEST_ACCEPT))
            .await?;
        let kind = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .bytes()
            .await
            .map_err(|error| format!("cannot read the manifest: {error}"))?;
        if body.len() > 4 << 20 {
            return Err(String::from("manifest too large"));
        }
        Ok((kind, body.to_vec()))
    }

    /// A small blob, checked against its digest.
    pub async fn blob(&mut self, digest: &Digest) -> Result<Vec<u8>, String> {
        let body = self
            .get(&format!("blobs/{digest}"), None)
            .await?
            .bytes()
            .await
            .map_err(|error| format!("cannot read {digest}: {error}"))?;
        if Digest::of(&body) != *digest {
            return Err(format!("{digest}: content does not match the digest"));
        }
        Ok(body.to_vec())
    }

    /// Download a blob into `file`, checking it against its digest.
    pub async fn download(
        &mut self,
        digest: &Digest,
        size: u64,
        file: &Path,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<(), String> {
        let mut response = self.get(&format!("blobs/{digest}"), None).await?;
        let mut out = std::fs::File::create(file)
            .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
        let mut hasher = Sha256::new();
        let mut received = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("downloading {digest}: {error}"))?
        {
            hasher.update(&chunk);
            out.write_all(&chunk)
                .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
            received += chunk.len() as u64;
            progress(received, size);
        }
        if Digest::from_hasher(hasher) != *digest {
            return Err(format!("{digest}: content does not match the digest"));
        }
        Ok(())
    }
}
