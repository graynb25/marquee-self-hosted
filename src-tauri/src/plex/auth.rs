use std::fmt;
use std::time::{Duration, Instant};

use reqwest::header::ACCEPT;
use reqwest::{Client, Method, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::plex::client::CLIENT_ID;

const PLEX_TV: &str = "https://plex.tv";
const PIN_PATH: &str = "api/v2/pins";
const RESOURCES_PATH: &str = "api/v2/resources";
const PIN_WAIT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlexPinStart {
    pub id: String,
    pub code: String,
    pub expires_at: Option<String>,
}

#[derive(Clone)]
pub struct PlexServerResource {
    pub name: String,
    pub client_identifier: String,
    pub access_token: String,
    pub connections: Vec<PlexConnection>,
}

impl fmt::Debug for PlexServerResource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlexServerResource")
            .field("name", &self.name)
            .field("client_identifier", &self.client_identifier)
            .field("access_token", &"[redacted]")
            .field("connections", &self.connections)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct PlexConnection {
    pub uri: String,
    pub local: bool,
    pub relay: bool,
}

pub struct PlexAuthClient {
    http: Client,
    base: Url,
    version: String,
}

impl PlexAuthClient {
    pub fn new(version: &str) -> AppResult<Self> {
        let base = Url::parse(PLEX_TV)
            .map_err(|_| AppError::internal("The Plex sign-in address is invalid."))?;
        Self::with_base(base, version)
    }

    pub(crate) fn with_base(base: Url, version: &str) -> AppResult<Self> {
        let http = crate::outbound::public()
            .user_agent(format!("Marquee/{version}"))
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .gzip(true)
            .build()
            .map_err(|_| AppError::internal("The Plex sign-in client could not start."))?;
        Ok(Self {
            http,
            base,
            version: version.to_string(),
        })
    }

    pub async fn start_pin(&self) -> AppResult<PlexPinStart> {
        let mut url = self
            .base
            .join(PIN_PATH)
            .map_err(|_| AppError::internal("The Plex sign-in address is invalid."))?;
        url.set_query(Some("strong=false"));
        let response = self
            .request(Method::POST, url)
            .send()
            .await
            .map_err(network_error)?;
        let body = response_json(response).await?;
        let id = body
            .get("id")
            .and_then(Value::as_i64)
            .or_else(|| {
                body.get("id")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse().ok())
            })
            .filter(|value| *value > 0)
            .ok_or_else(invalid_response)?;
        let code = body
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 16)
            .ok_or_else(invalid_response)?
            .to_string();
        let expires_at = body
            .get("expiresAt")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(PlexPinStart {
            id: id.to_string(),
            code,
            expires_at,
        })
    }

    pub async fn poll_pin(&self, pin_id: &str) -> AppResult<Option<String>> {
        if !safe_pin_id(pin_id) {
            return Err(AppError::media_server_auth(
                "The Plex sign-in code is not valid.",
            ));
        }
        let url = self
            .base
            .join(&format!("{PIN_PATH}/{pin_id}"))
            .map_err(|_| AppError::internal("The Plex sign-in address is invalid."))?;
        let response = self
            .request(Method::GET, url)
            .send()
            .await
            .map_err(network_error)?;
        let body = response_json(response).await?;
        Ok(body
            .get("authToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string))
    }

    pub async fn wait_for_pin(&self, pin_id: &str, wait: Duration) -> AppResult<String> {
        let deadline = Instant::now() + wait.min(PIN_WAIT);
        loop {
            if let Some(token) = self.poll_pin(pin_id).await? {
                return Ok(token);
            }
            if Instant::now() >= deadline {
                return Err(AppError::media_server_auth(
                    "Plex did not authorize the sign-in in time. Start again.",
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn resources(&self, token: &str) -> AppResult<Vec<PlexServerResource>> {
        let url = self
            .base
            .join(RESOURCES_PATH)
            .map_err(|_| AppError::internal("The Plex sign-in address is invalid."))?;
        let response = self
            .request(Method::GET, url)
            .header(crate::plex::client::TOKEN_HEADER, token)
            .send()
            .await
            .map_err(network_error)?;
        let body = response_json(response).await?;
        let Some(items) = body.as_array() else {
            return Err(invalid_response());
        };
        let mut servers = Vec::new();
        for item in items {
            let provides = item.get("provides").and_then(Value::as_str).unwrap_or("");
            if !provides
                .split(',')
                .any(|value| value.trim().eq_ignore_ascii_case("server"))
            {
                continue;
            }
            if !item.get("owned").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let Some(access_token) = item
                .get("accessToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("Plex")
                .to_string();
            let client_identifier = item
                .get("clientIdentifier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("plex")
                .to_string();
            let connections = item
                .get("connections")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|connection| {
                            let uri = connection
                                .get("uri")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| !value.is_empty())?
                                .to_string();
                            Some(PlexConnection {
                                uri,
                                local: connection
                                    .get("local")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                relay: connection
                                    .get("relay")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            servers.push(PlexServerResource {
                name,
                client_identifier,
                access_token: access_token.to_string(),
                connections,
            });
        }
        Ok(servers)
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Platform", "Windows")
    }
}

pub fn best_connection(
    server: &PlexServerResource,
    allow_private_network: bool,
) -> AppResult<&PlexConnection> {
    let usable = |connection: &PlexConnection| {
        !connection.relay
            && Url::parse(&connection.uri).is_ok_and(|url| {
                url.scheme() == "https" || (allow_private_network && url.scheme() == "http")
            })
    };
    let https_local = server.connections.iter().find(|connection| {
        usable(connection) && connection.local && connection.uri.starts_with("https://")
    });
    let https = server
        .connections
        .iter()
        .find(|connection| usable(connection) && connection.uri.starts_with("https://"));
    let http_local = if allow_private_network {
        server.connections.iter().find(|connection| {
            usable(connection) && connection.local && connection.uri.starts_with("http://")
        })
    } else {
        None
    };
    https_local.or(https).or(http_local).ok_or_else(|| {
        AppError::media_server_auth(
            "Plex has no usable public connection. Allow LAN access and try again, or enable remote access in Plex.",
        )
    })
}

pub fn first_owned_server(servers: &[PlexServerResource]) -> AppResult<&PlexServerResource> {
    servers.first().ok_or_else(|| {
        AppError::media_server_auth(
            "Plex returned no owned server for this account. Add a server to the account first.",
        )
    })
}

fn network_error(_: reqwest::Error) -> AppError {
    AppError::media_server_auth(
        "Plex sign-in could not reach plex.tv. Check the connection and try again.",
    )
}

fn invalid_response() -> AppError {
    AppError::media_server_auth("Plex returned an unexpected sign-in response.")
}

async fn response_json(response: reqwest::Response) -> AppResult<Value> {
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(AppError::media_server_auth(
            "Plex is rate limiting sign-in attempts. Wait a moment and try again.",
        ));
    }
    if !status.is_success() {
        return Err(AppError::media_server_auth(
            "Plex rejected the sign-in request. Start again.",
        ));
    }
    response.json().await.map_err(|_| invalid_response())
}

fn safe_pin_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|character| character.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::mock::{MockJellyfin, Reply};

    fn client(server: &MockJellyfin) -> PlexAuthClient {
        PlexAuthClient::with_base(server.base_url().clone(), "0.86.0").expect("auth client")
    }

    #[tokio::test]
    async fn starts_a_pin_and_reads_resources_without_exposing_tokens() {
        let server = MockJellyfin::start(|request| match request.path.as_str() {
            "/api/v2/pins?strong=false" => Reply::json(
                200,
                r#"{"id":123,"code":"ABCD","expiresAt":"2026-11-22T02:30:00Z"}"#,
            ),
            "/api/v2/pins/123" => Reply::json(200, r#"{"id":123,"authToken":"account-token-123"}"#),
            "/api/v2/resources" => Reply::json(
                200,
                r#"[{"name":"Living Room Plex","provides":"server,transcoder","owned":true,
                    "accessToken":"server-token-456","clientIdentifier":"machine-1",
                    "connections":[
                      {"uri":"http://192.168.50.20:32400","local":true,"relay":false},
                      {"uri":"https://192-168-1-20.hash.plex.direct:32400","local":true,"relay":false}
                    ]},
                    {"name":"Shared Plex","provides":"server","owned":false,"accessToken":"other","connections":[]}]"#,
            ),
            _ => Reply::status(404),
        });
        let client = client(&server);
        let pin = client.start_pin().await.expect("pin");
        assert_eq!(pin.id, "123");
        assert_eq!(pin.code, "ABCD");
        let token = client
            .wait_for_pin(&pin.id, Duration::from_secs(5))
            .await
            .expect("token");
        assert_eq!(token, "account-token-123");
        let servers = client.resources(&token).await.expect("resources");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "Living Room Plex");
        assert_eq!(servers[0].access_token, "server-token-456");
        let connection = best_connection(&servers[0], false).expect("connection");
        assert_eq!(
            connection.uri,
            "https://192-168-1-20.hash.plex.direct:32400"
        );
        let debug = format!("{:?}", servers[0]);
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("server-token-456"));

        let resources_request = server
            .requests()
            .into_iter()
            .find(|request| request.path == "/api/v2/resources")
            .expect("resources request");
        assert_eq!(
            resources_request
                .headers
                .get("x-plex-token")
                .map(String::as_str),
            Some("account-token-123")
        );
        assert!(!resources_request.path.contains("account-token-123"));
    }

    #[tokio::test]
    async fn a_pending_pin_polls_without_a_token() {
        let server = MockJellyfin::start(|_| Reply::json(200, r#"{"id":123}"#));
        let client = client(&server);
        assert!(client.poll_pin("123").await.expect("poll").is_none());
        assert!(client.poll_pin("../123").await.is_err());
    }

    #[test]
    fn private_http_needs_a_grant() {
        let server = PlexServerResource {
            name: "Plex".to_string(),
            client_identifier: "machine-1".to_string(),
            access_token: "server-token".to_string(),
            connections: vec![PlexConnection {
                uri: "http://192.168.50.20:32400".to_string(),
                local: true,
                relay: false,
            }],
        };
        assert!(best_connection(&server, false).is_err());
        assert_eq!(
            best_connection(&server, true)
                .expect("granted connection")
                .uri,
            "http://192.168.50.20:32400"
        );
    }
}
