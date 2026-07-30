use std::env;
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

const RESERVED_HEADERS: &[&str] = &["x-api-key", "content-type", "accept"];

pub const DEFAULT_REDACTED_FIELDS: &[&str] = &[
    "env",
    "buildArgs",
    "composeFile",
    "dockerCompose",
    "environment",
    "buildSecrets",
    "previewBuildSecrets",
    "password",
    "currentPassword",
    "appPassword",
    "databasePassword",
    "databaseRootPassword",
    "redisPassword",
    "mariadbPassword",
    "mongoPassword",
    "mysqlPassword",
    "postgresPassword",
    "registryPassword",
    "token",
    "accessToken",
    "appToken",
    "apiToken",
    "botToken",
    "refreshToken",
    "secret",
    "clientSecret",
    "apiKey",
    "secretAccessKey",
    "accessKey",
    "licenseKey",
    "userKey",
    "privateKey",
    "privateKeyPass",
    "encPrivateKey",
    "encPrivateKeyPass",
    "sshKey",
    "sshPrivateKey",
    "customGitSSHKey",
    "dockerAuth",
];

#[derive(Debug)]
pub struct Config {
    pub api_base: Url,
    pub auth_token: String,
    pub custom_headers: Vec<(String, String)>,
    pub timeout: Duration,
    pub redact_env: bool,
    pub redact_fields: Vec<String>,
    pub enabled_tags: Option<Vec<String>>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let dokploy_url = required_env("DOKPLOY_URL")?;
        let auth_token = required_env("DOKPLOY_API_KEY")?;
        let api_base = parse_api_base(&dokploy_url)?;
        let custom_headers =
            parse_custom_headers(env::var("DOKPLOY_CUSTOM_HEADERS").ok().as_deref())?;
        let timeout = parse_timeout(env::var("DOKPLOY_TIMEOUT").ok().as_deref())?;
        let redact_env = parse_boolean(env::var("DOKPLOY_REDACT_ENV").ok().as_deref(), false);
        let redact_fields = parse_redact_fields(env::var("DOKPLOY_REDACT_FIELDS").ok().as_deref());
        let enabled_tags = parse_enabled_tags(env::var("DOKPLOY_ENABLED_TAGS").ok().as_deref());

        Ok(Self {
            api_base,
            auth_token,
            custom_headers,
            timeout,
            redact_env,
            redact_fields,
            enabled_tags,
        })
    }
}

fn required_env(name: &str) -> Result<String, String> {
    match env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(format!("Environment variable {name} is not defined")),
    }
}

fn parse_api_base(value: &str) -> Result<Url, String> {
    let normalized = format!("{}/api/", value.trim_end_matches('/'));
    let url = Url::parse(&normalized)
        .map_err(|error| format!("Environment variable DOKPLOY_URL is invalid: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Environment variable DOKPLOY_URL must use http or https".to_string());
    }
    Ok(url)
}

fn parse_timeout(value: Option<&str>) -> Result<Duration, String> {
    let raw = value.unwrap_or("30000");
    let milliseconds = raw.parse::<u64>().map_err(|_| {
        "Environment variable DOKPLOY_TIMEOUT must be a non-negative integer".to_string()
    })?;
    Ok(Duration::from_millis(milliseconds))
}

pub fn parse_boolean(value: Option<&str>, fallback: bool) -> bool {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("true" | "1" | "yes" | "on") => true,
        Some("false" | "0" | "no" | "off" | "") => false,
        _ => fallback,
    }
}

fn parse_redact_fields(value: Option<&str>) -> Vec<String> {
    let configured = value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();

    if configured.is_empty() {
        DEFAULT_REDACTED_FIELDS
            .iter()
            .map(|field| field.to_ascii_lowercase())
            .collect()
    } else {
        configured
    }
}

fn parse_enabled_tags(value: Option<&str>) -> Option<Vec<String>> {
    let raw = value?;
    if raw.is_empty() {
        return None;
    }
    let tags = raw
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    Some(tags)
}

pub fn parse_custom_headers(value: Option<&str>) -> Result<Vec<(String, String)>, String> {
    let Some(raw) = value else {
        return Ok(Vec::new());
    };

    let parsed: Value = serde_json::from_str(raw).map_err(|error| {
        format!(
            "Environment variable DOKPLOY_CUSTOM_HEADERS must be valid JSON containing an object of string header names to string values: {error}"
        )
    })?;
    let object = parsed.as_object().ok_or_else(|| {
        "Environment variable DOKPLOY_CUSTOM_HEADERS must be a JSON object of string header names to string values".to_string()
    })?;

    let mut headers = Vec::with_capacity(object.len());
    for (name, value) in object {
        if name.trim().is_empty() {
            return Err(
                "Environment variable DOKPLOY_CUSTOM_HEADERS contains an empty header name"
                    .to_string(),
            );
        }
        if RESERVED_HEADERS
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            return Err(
                "Environment variable DOKPLOY_CUSTOM_HEADERS cannot override reserved headers x-api-key, content-type, or accept; configure Dokploy authentication with DOKPLOY_API_KEY"
                    .to_string(),
            );
        }
        let value = value.as_str().ok_or_else(|| {
            "Environment variable DOKPLOY_CUSTOM_HEADERS must contain only string header values"
                .to_string()
        })?;
        headers.push((name.clone(), value.to_string()));
    }

    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::{parse_boolean, parse_custom_headers, parse_enabled_tags};

    #[test]
    fn parses_boolean_values() {
        assert!(parse_boolean(Some("YES"), false));
        assert!(!parse_boolean(Some("off"), true));
        assert!(parse_boolean(Some("surprise"), true));
    }

    #[test]
    fn validates_custom_headers() {
        let parsed = parse_custom_headers(Some(r#"{"X-Tenant":"acme"}"#)).unwrap();
        assert_eq!(parsed, vec![("X-Tenant".to_string(), "acme".to_string())]);
        assert!(parse_custom_headers(Some(r#"{"x-api-key":"nope"}"#)).is_err());
        assert!(parse_custom_headers(Some(r#"{"X-Tenant":42}"#)).is_err());
    }

    #[test]
    fn distinguishes_unset_empty_and_tokenless_tag_filters() {
        assert_eq!(parse_enabled_tags(None), None);
        assert_eq!(parse_enabled_tags(Some("")), None);
        assert_eq!(parse_enabled_tags(Some(" , ")), Some(Vec::new()));
        assert_eq!(
            parse_enabled_tags(Some(" Project,APPLICATION ")),
            Some(vec!["project".to_string(), "application".to_string()])
        );
    }
}
