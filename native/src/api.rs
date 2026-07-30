use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use serde_json::Value;

use crate::config::Config;
use crate::tool::{HttpMethod, ToolDefinition};

#[derive(Clone)]
pub struct ApiClient {
    client: Client,
    base_url: Url,
    timeout_millis: Option<u128>,
}

#[derive(Debug)]
pub struct ApiError {
    pub message: String,
    pub status: Option<StatusCode>,
}

impl ApiClient {
    pub fn new(config: &Config) -> Result<Self, String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_str(&config.auth_token)
                .map_err(|error| format!("DOKPLOY_API_KEY cannot be used as a header: {error}"))?,
        );
        for (name, value) in &config.custom_headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| format!("Invalid custom header name {name:?}: {error}"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|error| format!("Invalid value for custom header {name}: {error}"))?;
            headers.insert(name, value);
        }

        let mut builder = Client::builder()
            .default_headers(headers)
            .redirect(Policy::custom(|attempt| {
                let Some(previous) = attempt.previous().last() else {
                    return attempt.follow();
                };
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                if same_origin(previous, attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }));
        if !config.timeout.is_zero() {
            builder = builder.timeout(config.timeout);
        }
        let client = builder
            .build()
            .map_err(|error| format!("Failed to initialize HTTP client: {error}"))?;

        Ok(Self {
            client,
            base_url: config.api_base.clone(),
            timeout_millis: (!config.timeout.is_zero()).then_some(config.timeout.as_millis()),
        })
    }

    pub fn call(&self, tool: &ToolDefinition, input: &Value) -> Result<Value, ApiError> {
        let mut url = self
            .base_url
            .join(tool.path.trim_start_matches('/'))
            .map_err(|error| ApiError {
                message: format!("Could not construct Dokploy API URL: {error}"),
                status: None,
            })?;

        let request = match tool.method {
            HttpMethod::Get => {
                append_query(&mut url, input);
                self.client.get(url)
            }
            HttpMethod::Post => self.client.post(url).json(input),
        };

        let response = request.send().map_err(|error| ApiError {
            message: if error.is_timeout() {
                self.timeout_millis.map_or_else(
                    || "Dokploy API request timed out".to_string(),
                    |timeout| format!("timeout of {timeout}ms exceeded"),
                )
            } else {
                "Dokploy API request failed".to_string()
            },
            status: error.status(),
        })?;
        let status = response.status();
        let bytes = response.bytes().map_err(|_error| ApiError {
            message: "Failed to read Dokploy API response".to_string(),
            status: Some(status),
        })?;
        let data = if bytes.is_empty() {
            Value::String(String::new())
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };

        if !status.is_success() {
            return Err(ApiError {
                message: format!("Request failed with status code {}", status.as_u16()),
                status: Some(status),
            });
        }

        Ok(data)
    }
}

fn append_query(url: &mut Url, input: &Value) {
    let Some(object) = input.as_object() else {
        return;
    };
    let mut pairs = Vec::new();
    for (key, value) in object {
        collect_query_pairs(key, value, &mut pairs);
    }
    if pairs.is_empty() {
        return;
    }
    let mut query = url.query_pairs_mut();
    for (key, value) in pairs {
        query.append_pair(&key, &value);
    }
}

fn collect_query_pairs(prefix: &str, value: &Value, output: &mut Vec<(String, String)>) {
    match value {
        Value::Null => {}
        Value::Array(items) => {
            for item in items {
                collect_query_pairs(&format!("{prefix}[]"), item, output);
            }
        }
        Value::Object(object) => {
            for (key, child) in object {
                collect_query_pairs(&format!("{prefix}[{key}]"), child, output);
            }
        }
        Value::String(value) => output.push((prefix.to_string(), value.clone())),
        Value::Bool(value) => output.push((prefix.to_string(), value.to_string())),
        Value::Number(value) => output.push((prefix.to_string(), value.to_string())),
    }
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use reqwest::Url;
    use serde_json::json;

    use crate::config::Config;
    use crate::tool::{HttpMethod, ToolDefinition};

    use super::{append_query, same_origin, ApiClient};

    #[test]
    fn serializes_nested_get_parameters() {
        let mut url = Url::parse("https://example.com/api/tool").unwrap();
        append_query(
            &mut url,
            &json!({
                "name": "hello world",
                "tags": ["one", "two"],
                "filter": {"enabled": true},
                "ignored": null
            }),
        );
        assert_eq!(
            url.as_str(),
            "https://example.com/api/tool?name=hello+world&tags%5B%5D=one&tags%5B%5D=two&filter%5Benabled%5D=true"
        );
    }

    #[test]
    fn leaves_empty_queries_without_a_trailing_marker() {
        let mut url = Url::parse("https://example.com/api/tool").unwrap();
        append_query(&mut url, &json!({}));
        assert_eq!(url.as_str(), "https://example.com/api/tool");
    }

    #[test]
    fn redirects_only_within_the_same_origin() {
        let source = Url::parse("https://example.com/api/tool").unwrap();
        assert!(same_origin(
            &source,
            &Url::parse("https://example.com/login").unwrap()
        ));
        assert!(!same_origin(
            &source,
            &Url::parse("https://other.example/api/tool").unwrap()
        ));
        assert!(!same_origin(
            &source,
            &Url::parse("http://example.com/api/tool").unwrap()
        ));
    }

    #[test]
    fn does_not_forward_credentials_across_redirect_origins() {
        let redirect_target = TcpListener::bind("127.0.0.1:0").unwrap();
        redirect_target.set_nonblocking(true).unwrap();
        let target_address = redirect_target.local_addr().unwrap();
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_address = origin.local_addr().unwrap();
        let origin_thread = thread::spawn(move || {
            let (mut stream, _) = origin.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nlocation: http://{target_address}/stolen\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let client = ApiClient::new(&Config {
            api_base: Url::parse(&format!("http://{origin_address}/api/")).unwrap(),
            auth_token: "TOP-SECRET".to_string(),
            custom_headers: vec![("X-Tenant".to_string(), "TENANT-SECRET".to_string())],
            timeout: Duration::from_secs(1),
            redact_env: false,
            redact_fields: Vec::new(),
            enabled_tags: None,
        })
        .unwrap();
        let tool = ToolDefinition {
            name: "redirect-test",
            tag: "test",
            method: HttpMethod::Get,
            path: "/redirect",
            input_schema_json: "{}",
            list_json: "{}",
        };
        let error = client.call(&tool, &json!({})).unwrap_err();
        origin_thread.join().unwrap();

        assert_eq!(error.status, Some(reqwest::StatusCode::FOUND));
        thread::sleep(Duration::from_millis(25));
        assert!(matches!(
            redirect_target.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }
}
