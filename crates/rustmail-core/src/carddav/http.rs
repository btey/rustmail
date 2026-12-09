//! Bounded HTTP transport for CardDAV's WebDAV methods.

use crate::error::{CoreError, Result};
use crate::http_body;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_URL_BYTES: usize = 16 * 1024;

pub fn validated_url(value: &str) -> Result<url::Url> {
    if value.len() > MAX_URL_BYTES {
        return Err(super::err("server URL is too long"));
    }
    let url = url::Url::parse(value).map_err(|e| super::err(format!("invalid server URL: {e}")))?;
    let loopback = match url
        .host()
        .ok_or_else(|| super::err("server URL has no host"))?
    {
        url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(address) => address.is_loopback(),
        url::Host::Ipv6(address) => address.is_loopback(),
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(super::err(
            "CardDAV credentials require HTTPS (plain HTTP is allowed only on loopback)",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(super::err(
            "CardDAV URLs cannot contain credentials or fragments",
        ));
    }
    Ok(url)
}

#[derive(Debug, Clone, Default)]
pub struct DavResponse {
    pub status: u16,
    pub etag: Option<String>,
    pub body: String,
}

impl DavResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn request(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        headers: &[(&str, &str)],
        content_type: Option<&str>,
        body: Option<String>,
    ) -> Result<DavResponse>;
}

/// How requests sign in.
enum Auth {
    Basic(String, String),
    Bearer(String),
}

pub struct HttpTransport {
    client: reqwest::Client,
    auth: Auth,
    origin: url::Origin,
}

impl HttpTransport {
    pub fn new(
        username: String,
        password: String,
        base_url: &str,
        proxy: Option<&str>,
    ) -> Result<Self> {
        Self::with_auth(Auth::Basic(username, password), base_url, proxy)
    }

    /// Signs in with an OAuth access token (Google contacts).
    pub fn new_bearer(token: String, base_url: &str, proxy: Option<&str>) -> Result<Self> {
        Self::with_auth(Auth::Bearer(token), base_url, proxy)
    }

    fn with_auth(auth: Auth, base_url: &str, proxy: Option<&str>) -> Result<Self> {
        let base = validated_url(base_url)?;
        let origin = base.origin();
        let redirect_origin = origin.clone();
        let mut builder = reqwest::Client::builder()
            .user_agent("rustmail-carddav/0.1")
            .timeout(std::time::Duration::from_secs(45))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many CardDAV redirects")
                } else if attempt.url().origin() != redirect_origin {
                    attempt.error("CardDAV redirect changed origin")
                } else {
                    attempt.follow()
                }
            }));
        if let Some(proxy) = proxy {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy)
                    .map_err(|e| super::err(format!("proxy setting: {e}")))?,
            );
        }
        let client = builder
            .build()
            .map_err(|e| super::err(format!("HTTP client: {e}")))?;
        Ok(Self {
            client,
            auth,
            origin,
        })
    }
}

#[async_trait::async_trait]
impl Transport for HttpTransport {
    async fn request(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        headers: &[(&str, &str)],
        content_type: Option<&str>,
        body: Option<String>,
    ) -> Result<DavResponse> {
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| super::err(format!("invalid HTTP method {method}")))?;
        let url = validated_url(url)?;
        if url.origin() != self.origin {
            return Err(super::err(
                "CardDAV URL changed origin; refusing to forward credentials",
            ));
        }
        let request = self.client.request(method, url);
        let mut request = match &self.auth {
            Auth::Basic(username, password) => request.basic_auth(username, Some(password)),
            Auth::Bearer(token) => request.bearer_auth(token),
        };
        if let Some(depth) = depth {
            request = request.header("Depth", depth);
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request
                .header(
                    "Content-Type",
                    content_type.unwrap_or("application/xml; charset=utf-8"),
                )
                .body(body);
        }
        let response = request.send().await.map_err(|e| {
            if e.is_connect() || e.is_timeout() {
                CoreError::Offline
            } else {
                super::err(format!("request failed: {e}"))
            }
        })?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(CoreError::NeedsReauth);
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = http_body::text(response, MAX_BODY_BYTES, "CardDAV response body").await?;
        Ok(DavResponse { status, etag, body })
    }
}

#[cfg(test)]
pub type MockRequest = (
    String,
    String,
    Vec<(String, String)>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[cfg(test)]
pub struct MockTransport {
    pub responses: std::sync::Mutex<std::collections::VecDeque<DavResponse>>,
    pub seen: std::sync::Mutex<Vec<MockRequest>>,
}

#[cfg(test)]
impl MockTransport {
    pub fn new(responses: Vec<DavResponse>) -> Self {
        Self {
            responses: std::sync::Mutex::new(responses.into()),
            seen: Default::default(),
        }
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Transport for MockTransport {
    async fn request(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        headers: &[(&str, &str)],
        content_type: Option<&str>,
        body: Option<String>,
    ) -> Result<DavResponse> {
        self.seen.lock().unwrap().push((
            method.into(),
            url.into(),
            headers
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect(),
            content_type.map(str::to_owned),
            body,
            depth.map(str::to_owned),
        ));
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| super::err("mock transport exhausted"))
    }
}

#[cfg(test)]
mod bearer_tests {
    use super::*;
    use crate::exchange::testing::{FakeServer, Reply};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn a_google_connection_signs_in_with_its_token_and_a_refusal_means_sign_in_again() {
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let log = seen.clone();
        let server = FakeServer::start(move |request| {
            log.lock()
                .unwrap()
                .push(request.header("authorization").map(str::to_owned));
            if request.path.ends_with("/denied") {
                Reply::json(401, "{}")
            } else {
                Reply::json(207, "<multistatus/>")
            }
        })
        .await;
        let base = format!("{}/dav/", server.url());
        let transport = HttpTransport::new_bearer("TOKEN".into(), &base, None).unwrap();
        let ok = transport
            .request("PROPFIND", &base, Some("0"), &[], None, None)
            .await
            .unwrap();
        assert_eq!(ok.status, 207);
        let denied = transport
            .request(
                "PROPFIND",
                &format!("{base}denied"),
                Some("0"),
                &[],
                None,
                None,
            )
            .await;
        assert!(matches!(denied, Err(CoreError::NeedsReauth)));
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|h| h.as_deref() == Some("Bearer TOKEN"))
        );
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    use crate::proxy_url::test_proxy;

    #[tokio::test]
    async fn requests_go_through_the_account_proxy_with_its_login() {
        let (port, heads) = test_proxy::http_proxy("{}").await;
        let proxy = format!("http://ben:sesame@127.0.0.1:{port}/");
        let transport = HttpTransport::new(
            "user".into(),
            "pass".into(),
            "http://127.0.0.1:9/dav/",
            Some(&proxy),
        )
        .unwrap();
        let reply = transport
            .request(
                "PROPFIND",
                "http://127.0.0.1:9/dav/",
                Some("0"),
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        let heads = heads.lock().unwrap();
        assert!(
            heads[0].starts_with("PROPFIND http://127.0.0.1:9/dav/ "),
            "{}",
            heads[0]
        );
        let login = format!(
            "proxy-authorization: Basic {}",
            test_proxy::basic("ben", "sesame")
        );
        assert!(
            heads[0].to_lowercase().contains(&login.to_lowercase()),
            "{}",
            heads[0]
        );
    }
}
