use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpMethod {
    Get,
    Post,
}

#[derive(Clone, Copy, Debug)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub tag: &'static str,
    pub method: HttpMethod,
    pub path: &'static str,
    pub input_schema_json: &'static str,
    pub list_json: &'static str,
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/tools.rs"));

pub fn find_enabled_tool(
    name: &str,
    enabled_tags: &Option<Vec<String>>,
) -> Option<&'static ToolDefinition> {
    GENERATED_TOOLS
        .iter()
        .find(|tool| tool.name == name && is_tool_enabled(tool, enabled_tags))
}

pub fn is_tool_enabled(tool: &ToolDefinition, enabled_tags: &Option<Vec<String>>) -> bool {
    enabled_tags
        .as_ref()
        .is_none_or(|tags| tags.iter().any(|tag| tool.tag.eq_ignore_ascii_case(tag)))
}

pub fn parse_schema(tool: &ToolDefinition) -> Result<Value, String> {
    serde_json::from_str(tool.input_schema_json)
        .map_err(|error| format!("Generated schema for {} is invalid: {error}", tool.name))
}
