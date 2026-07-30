use serde_json::Value;

const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

pub fn redact_sensitive(value: &Value, fields: &[String]) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_sensitive(item, fields))
                .collect(),
        ),
        Value::Object(object) => {
            let mut output = serde_json::Map::with_capacity(object.len());
            for (key, child) in object {
                if matches!(key.as_str(), "__proto__" | "constructor" | "prototype") {
                    continue;
                }
                if fields.iter().any(|field| key.eq_ignore_ascii_case(field)) && !child.is_null() {
                    output.insert(key.clone(), Value::String(REDACTED_PLACEHOLDER.to_string()));
                } else {
                    output.insert(key.clone(), redact_sensitive(child, fields));
                }
            }
            Value::Object(output)
        }
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::redact_sensitive;

    #[test]
    fn redacts_nested_fields_case_insensitively() {
        let value = json!({
            "token": "top-secret",
            "nested": [{"PASSWORD": "also-secret", "safe": true}],
            "nullSecret": null
        });
        let redacted = redact_sensitive(&value, &["token".to_string(), "password".to_string()]);

        assert_eq!(redacted["token"], "[REDACTED]");
        assert_eq!(redacted["nested"][0]["PASSWORD"], "[REDACTED]");
        assert_eq!(redacted["nested"][0]["safe"], true);
    }
}
