use regex_lite::Regex;
use reqwest::Url;
use serde_json::{Map, Value};

const DATABASE_PASSWORD_PATTERN: &str = r"^[a-zA-Z0-9@#%^&*()_+\-=[\]{}|;:,.<>?~`]*$";
const DATABASE_PASSWORD_PUNCTUATION: &str = "@#%^&*()_+-=[]{}|;:,.<>?~`";

pub fn validate_tool_input(input: &Value, schema: &Value) -> Result<Value, String> {
    let validated = validate_schema(input, schema, "")?;
    if !validated.is_object() {
        return Err("must be an object".to_string());
    }
    Ok(validated)
}

pub fn validate_schema(value: &Value, schema: &Value, path: &str) -> Result<Value, String> {
    let Some(schema) = schema.as_object() else {
        return Ok(value.clone());
    };

    if let Some(constant) = schema.get("const") {
        if value != constant {
            return Err(validation_error(
                path,
                &format!("must equal {}", compact_json(constant)),
            ));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|candidate| candidate == value) {
            return Err(validation_error(
                path,
                &format!(
                    "must be one of {}",
                    allowed
                        .iter()
                        .map(compact_json)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }

    if let Some(alternatives) = schema.get("anyOf").and_then(Value::as_array) {
        for alternative in alternatives {
            if let Ok(validated) = validate_schema(value, alternative, path) {
                return Ok(validated);
            }
        }
        return Err(validation_error(path, "does not match any allowed value"));
    }

    if let Some(alternatives) = schema.get("oneOf").and_then(Value::as_array) {
        let mut matches = alternatives
            .iter()
            .filter_map(|alternative| validate_schema(value, alternative, path).ok());
        let Some(validated) = matches.next() else {
            return Err(validation_error(path, "does not match any allowed value"));
        };
        if matches.next().is_some() {
            return Err(validation_error(
                path,
                "matches more than one allowed value",
            ));
        }
        return Ok(validated);
    }

    let mut validated = value.clone();
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        for part in parts {
            validated = validate_schema(&validated, part, path)?;
        }
    }

    if let Some(expected_type) = schema.get("type") {
        if !matches_type(&validated, expected_type) {
            return Err(validation_error(
                path,
                &format!("must be {}", describe_type(expected_type)),
            ));
        }
    }

    if let Some(text) = validated.as_str() {
        validate_string(text, schema, path)?;
    }

    if validated.is_number() {
        validate_number(&validated, schema, path)?;
    }

    if let Some(items) = validated.as_array() {
        validated = validate_array(items, schema, path)?;
    }

    if let Some(object) = validated.as_object() {
        if schema.get("type").and_then(Value::as_str) == Some("object")
            || schema.contains_key("properties")
            || schema.contains_key("additionalProperties")
        {
            validated = validate_object(object, schema, path)?;
        }
    }

    Ok(validated)
}

fn validate_string(text: &str, schema: &Map<String, Value>, path: &str) -> Result<(), String> {
    // Zod runs in JavaScript and counts UTF-16 code units, not Unicode scalar
    // values. Matching that detail avoids accepting overlong emoji-rich input.
    let length = text.encode_utf16().count() as u64;
    if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
        if length < minimum {
            return Err(validation_error(
                path,
                &format!("must contain at least {minimum} characters"),
            ));
        }
    }
    if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64) {
        if length > maximum {
            return Err(validation_error(
                path,
                &format!("must contain at most {maximum} characters"),
            ));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        let matches = matches_pattern(text, pattern).map_err(|error| {
            validation_error(path, &format!("uses an invalid pattern: {error}"))
        })?;
        if !matches {
            return Err(validation_error(path, "has an invalid format"));
        }
    }
    if let Some(format) = schema.get("format").and_then(Value::as_str) {
        let matches = match format {
            "uri" | "uri-reference" => Url::parse(text).is_ok(),
            "email" => is_catalog_email(text),
            "uuid" => is_uuid(text),
            "date-time" => looks_like_date_time(text),
            _ => true,
        };
        if !matches {
            return Err(validation_error(
                path,
                &format!("must match format {format}"),
            ));
        }
    }
    Ok(())
}

fn matches_pattern(text: &str, pattern: &str) -> Result<bool, String> {
    if pattern.contains("(?") {
        return Ok(is_catalog_email(text));
    }
    if pattern == DATABASE_PASSWORD_PATTERN {
        return Ok(text.chars().all(|character| {
            character.is_ascii_alphanumeric() || DATABASE_PASSWORD_PUNCTUATION.contains(character)
        }));
    }
    Regex::new(pattern)
        .map(|regex| regex.is_match(text))
        .map_err(|error| error.to_string())
}

fn validate_number(value: &Value, schema: &Map<String, Value>, path: &str) -> Result<(), String> {
    let number = value
        .as_f64()
        .ok_or_else(|| validation_error(path, "must be a finite number"))?;
    if schema.get("type").and_then(Value::as_str) == Some("integer") && number.fract() != 0.0 {
        return Err(validation_error(path, "must be an integer"));
    }
    if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
        if number < minimum {
            return Err(validation_error(
                path,
                &format!("must be greater than or equal to {minimum}"),
            ));
        }
    }
    if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
        if number > maximum {
            return Err(validation_error(
                path,
                &format!("must be less than or equal to {maximum}"),
            ));
        }
    }
    if let Some(minimum) = exclusive_bound(schema, "exclusiveMinimum", "minimum") {
        if number <= minimum {
            return Err(validation_error(
                path,
                &format!("must be greater than {minimum}"),
            ));
        }
    }
    if let Some(maximum) = exclusive_bound(schema, "exclusiveMaximum", "maximum") {
        if number >= maximum {
            return Err(validation_error(
                path,
                &format!("must be less than {maximum}"),
            ));
        }
    }
    Ok(())
}

fn exclusive_bound(
    schema: &Map<String, Value>,
    exclusive_name: &str,
    inclusive_name: &str,
) -> Option<f64> {
    match schema.get(exclusive_name) {
        Some(Value::Bool(true)) => schema.get(inclusive_name).and_then(Value::as_f64),
        Some(value) => value.as_f64(),
        None => None,
    }
}

fn validate_array(
    items: &[Value],
    schema: &Map<String, Value>,
    path: &str,
) -> Result<Value, String> {
    if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
        if (items.len() as u64) < minimum {
            return Err(validation_error(
                path,
                &format!("must contain at least {minimum} items"),
            ));
        }
    }
    if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64) {
        if (items.len() as u64) > maximum {
            return Err(validation_error(
                path,
                &format!("must contain at most {maximum} items"),
            ));
        }
    }

    let Some(item_schema) = schema.get("items") else {
        return Ok(Value::Array(items.to_vec()));
    };
    let mut output = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        output.push(validate_schema(
            item,
            item_schema,
            &format!("{path}[{index}]"),
        )?);
    }
    Ok(Value::Array(output))
}

fn validate_object(
    object: &Map<String, Value>,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<Value, String> {
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut output = Map::with_capacity(object.len());

    if let Some(property_names) = schema.get("propertyNames") {
        for key in object.keys() {
            validate_schema(&Value::String(key.clone()), property_names, path)?;
        }
    }

    for (key, property_schema) in &properties {
        let child_path = join_path(path, key);
        if let Some(child) = object.get(key) {
            output.insert(
                key.clone(),
                validate_schema(child, property_schema, &child_path)?,
            );
        } else if let Some(default) = direct_schema_default(property_schema) {
            output.insert(
                key.clone(),
                validate_schema(&default, property_schema, &child_path)?,
            );
        } else if required.iter().any(|required_key| required_key == key) {
            if let Some(default) = schema_default(property_schema) {
                output.insert(
                    key.clone(),
                    validate_schema(&default, property_schema, &child_path)?,
                );
            } else {
                return Err(validation_error(&child_path, "is required"));
            }
        }
    }

    for (key, child) in object {
        if properties.contains_key(key) {
            continue;
        }
        let child_path = join_path(path, key);
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {
                return Err(validation_error(&child_path, "is not allowed"));
            }
            Some(Value::Bool(true)) => {
                output.insert(key.clone(), child.clone());
            }
            Some(additional_schema) if additional_schema.is_object() => {
                output.insert(
                    key.clone(),
                    validate_schema(child, additional_schema, &child_path)?,
                );
            }
            _ => {
                // The generated Zod path uses z.object(), which strips unknown
                // fields when OpenAPI leaves additionalProperties unspecified.
            }
        }
    }

    Ok(Value::Object(output))
}

fn direct_schema_default(schema: &Value) -> Option<Value> {
    schema.as_object()?.get("default").cloned()
}

fn schema_default(schema: &Value) -> Option<Value> {
    let object = schema.as_object()?;
    if let Some(default) = object.get("default") {
        return Some(default.clone());
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(parts) = object.get(keyword).and_then(Value::as_array) {
            if let Some(default) = parts.iter().find_map(schema_default) {
                return Some(default);
            }
        }
    }
    None
}

fn matches_type(value: &Value, expected: &Value) -> bool {
    match expected {
        Value::String(expected) => matches_single_type(value, expected),
        Value::Array(types) => types
            .iter()
            .filter_map(Value::as_str)
            .any(|expected| matches_single_type(value, expected)),
        _ => true,
    }
}

fn matches_single_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn describe_type(expected: &Value) -> String {
    match expected {
        Value::String(expected) => expected.clone(),
        Value::Array(types) => types
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => "a valid value".to_string(),
    }
}

fn is_catalog_email(value: &str) -> bool {
    let Some((local, domain)) = value.rsplit_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.is_empty()
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_'+-.".contains(character))
    {
        return false;
    }
    let labels = domain.split('.').collect::<Vec<_>>();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && label
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
        && labels
            .last()
            .is_some_and(|label| label.len() >= 2 && label.chars().all(|c| c.is_ascii_alphabetic()))
}

fn is_uuid(value: &str) -> bool {
    let groups = value.split('-').map(str::len).collect::<Vec<_>>();
    groups == [8, 4, 4, 4, 12]
        && value
            .chars()
            .filter(|character| *character != '-')
            .all(|character| character.is_ascii_hexdigit())
}

fn looks_like_date_time(value: &str) -> bool {
    value.contains('T') && (value.ends_with('Z') || value.rfind(['+', '-']).is_some())
}

fn validation_error(path: &str, message: &str) -> String {
    if path.is_empty() {
        message.to_string()
    } else {
        format!("{message} at {path}")
    }
}

fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::tool::{parse_schema, GENERATED_TOOLS};

    use super::{matches_pattern, validate_schema, validate_tool_input};

    #[test]
    fn applies_defaults_and_strips_unknown_fields() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "mode": {"type": "string", "default": "safe"}
            },
            "required": ["name", "mode"]
        });
        let validated =
            validate_tool_input(&json!({"name": "example", "ignored": true}), &schema).unwrap();
        assert_eq!(validated, json!({"name": "example", "mode": "safe"}));
    }

    #[test]
    fn rejects_unknown_fields_for_strict_objects() {
        let schema = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "additionalProperties": false
        });
        assert!(validate_schema(&json!({"name": "ok", "extra": true}), &schema, "").is_err());
    }

    #[test]
    fn applies_defaults_nested_inside_unions() {
        let schema = json!({
            "type": "object",
            "properties": {
                "additionalFlags": {
                    "anyOf": [
                        {"type": "array", "items": {"type": "string"}, "default": []},
                        {"type": "null"}
                    ]
                }
            },
            "required": ["additionalFlags"]
        });
        let validated = validate_tool_input(&json!({}), &schema).unwrap();
        assert_eq!(validated, json!({"additionalFlags": []}));
    }

    #[test]
    fn does_not_apply_nested_defaults_to_optional_unions() {
        let schema = json!({
            "type": "object",
            "properties": {
                "replicaSets": {
                    "anyOf": [
                        {"type": "boolean", "default": false},
                        {"type": "null"}
                    ]
                }
            }
        });
        let validated = validate_tool_input(&json!({}), &schema).unwrap();
        assert_eq!(validated, json!({}));
    }

    #[test]
    fn every_generated_pattern_is_supported() {
        fn walk(value: &serde_json::Value, tool_name: &str) {
            match value {
                serde_json::Value::Array(items) => {
                    for item in items {
                        walk(item, tool_name);
                    }
                }
                serde_json::Value::Object(object) => {
                    if let Some(pattern) = object.get("pattern").and_then(serde_json::Value::as_str)
                    {
                        assert!(
                            matches_pattern("", pattern).is_ok(),
                            "unsupported pattern in {tool_name}: {pattern}"
                        );
                    }
                    for child in object.values() {
                        walk(child, tool_name);
                    }
                }
                _ => {}
            }
        }

        for tool in GENERATED_TOOLS {
            walk(&parse_schema(tool).unwrap(), tool.name);
        }
    }

    #[test]
    fn validates_catalog_password_and_email_patterns() {
        assert!(matches_pattern("p@ss[word]", super::DATABASE_PASSWORD_PATTERN).unwrap());
        assert!(super::is_catalog_email("a@abc-.com"));
        assert!(!super::is_catalog_email("a..b@example.com"));
    }

    #[test]
    fn validates_nullable_ranges_patterns_and_uris() {
        let schema = json!({
            "type": "object",
            "properties": {
                "description": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "count": {"type": "integer", "minimum": 1},
                "slug": {"type": "string", "pattern": "^[a-z-]+$"},
                "callback": {"type": "string", "format": "uri"}
            },
            "required": ["description", "count", "slug", "callback"]
        });
        assert!(validate_schema(
            &json!({
                "description": null,
                "count": 2,
                "slug": "valid-slug",
                "callback": "https://example.com"
            }),
            &schema,
            ""
        )
        .is_ok());
        assert!(validate_schema(
            &json!({
                "description": "ok",
                "count": 0,
                "slug": "INVALID",
                "callback": "not a uri"
            }),
            &schema,
            ""
        )
        .is_err());
    }
}
