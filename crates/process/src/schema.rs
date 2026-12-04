//! Zero-dependency lightweight JSON Schema subset validator for optional service / T3 IO gates.

use serde_json::Value;

const MAX_SCHEMA_DEPTH: usize = 64;

/// Optional input/output JSON Schema pair attached to a single service method.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MethodIoSchema {
    pub input: Option<Value>,
    pub output: Option<Value>,
}

impl MethodIoSchema {
    pub fn input_only(schema: Value) -> Self {
        Self {
            input: Some(schema),
            output: None,
        }
    }

    pub fn output_only(schema: Value) -> Self {
        Self {
            input: None,
            output: Some(schema),
        }
    }

    pub fn both(input: Value, output: Value) -> Self {
        Self {
            input: Some(input),
            output: Some(output),
        }
    }

    /// Pre-validate both input and output schema definitions against the supported subset.
    pub fn validate_definition(&self) -> std::result::Result<(), String> {
        if let Some(input) = self.input.as_ref() {
            validate_json_schema_definition(input).map_err(|e| format!("input schema: {e}"))?;
        }
        if let Some(output) = self.output.as_ref() {
            validate_json_schema_definition(output).map_err(|e| format!("output schema: {e}"))?;
        }
        Ok(())
    }
}

fn is_supported_schema_keyword(key: &str) -> bool {
    matches!(
        key,
        "type"
            | "enum"
            | "minLength"
            | "maxLength"
            | "minimum"
            | "maximum"
            | "items"
            | "required"
            | "properties"
            | "additionalProperties"
            | "$schema"
            | "$id"
            | "title"
            | "description"
            | "default"
            | "examples"
            | "$comment"
    )
}

fn is_supported_type_name(ty: &str) -> bool {
    matches!(
        ty,
        "null" | "boolean" | "integer" | "number" | "string" | "array" | "object"
    )
}

/// Pre-validate a JSON Schema definition so unsupported keywords or malformed sub-schemas
/// fail fast at mount/configuration time instead of waiting until the first call.
pub fn validate_json_schema_definition(schema: &Value) -> std::result::Result<(), String> {
    validate_definition_at(schema, "$", 0)
}

fn validate_definition_at(
    schema: &Value,
    path: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "{path}: JSON schema recursion depth exceeded {MAX_SCHEMA_DEPTH}"
        ));
    }
    let Some(obj) = schema.as_object() else {
        return match schema {
            Value::Bool(_) => Ok(()),
            _ => Err(format!("{path}: schema must be an object or boolean")),
        };
    };

    for key in obj.keys() {
        if !is_supported_schema_keyword(key) {
            return Err(format!(
                "{path}: unsupported JSON schema keyword `{key}` (rejected fail-closed)"
            ));
        }
    }

    if let Some(expected_type) = obj.get("type") {
        match expected_type {
            Value::String(s) => {
                if !is_supported_type_name(s) {
                    return Err(format!("{path}.type: unsupported type `{s}`"));
                }
            }
            Value::Array(list) => {
                if list.is_empty() {
                    return Err(format!("{path}.type: type array must not be empty"));
                }
                for item in list {
                    let Some(s) = item.as_str() else {
                        return Err(format!("{path}.type: array entries must be strings"));
                    };
                    if !is_supported_type_name(s) {
                        return Err(format!("{path}.type: unsupported type `{s}`"));
                    }
                }
            }
            _ => return Err(format!("{path}.type: must be a string or array")),
        }
    }

    if let Some(allowed) = obj.get("enum") {
        let Some(arr) = allowed.as_array() else {
            return Err(format!("{path}.enum: must be an array"));
        };
        if arr.is_empty() {
            return Err(format!("{path}.enum: must not be empty"));
        }
    }

    if let Some(v) = obj.get("minLength") {
        if v.as_u64().is_none() {
            return Err(format!("{path}.minLength: must be a non-negative integer"));
        }
    }
    if let Some(v) = obj.get("maxLength") {
        if v.as_u64().is_none() {
            return Err(format!("{path}.maxLength: must be a non-negative integer"));
        }
    }

    if let Some(v) = obj.get("minimum") {
        if v.as_f64().is_none() {
            return Err(format!("{path}.minimum: must be a finite number"));
        }
    }
    if let Some(v) = obj.get("maximum") {
        if v.as_f64().is_none() {
            return Err(format!("{path}.maximum: must be a finite number"));
        }
    }

    if let Some(req) = obj.get("required") {
        let Some(arr) = req.as_array() else {
            return Err(format!("{path}.required: must be an array of strings"));
        };
        if arr.iter().any(|v| !v.is_string()) {
            return Err(format!("{path}.required: all entries must be strings"));
        }
    }

    if let Some(items_schema) = obj.get("items") {
        if items_schema.is_array() {
            return Err(format!(
                "{path}.items: tuple-array items schema is not supported"
            ));
        }
        validate_definition_at(items_schema, &format!("{path}.items"), depth + 1)?;
    }

    if let Some(props) = obj.get("properties") {
        let Some(prop_map) = props.as_object() else {
            return Err(format!("{path}.properties: must be an object"));
        };
        for (prop_name, prop_schema) in prop_map {
            validate_definition_at(
                prop_schema,
                &format!("{path}.properties.{prop_name}"),
                depth + 1,
            )?;
        }
    }

    if let Some(addl) = obj.get("additionalProperties") {
        validate_definition_at(addl, &format!("{path}.additionalProperties"), depth + 1)?;
    }

    Ok(())
}

/// Validate `instance` against a lightweight JSON Schema subset (`type`, `required`, `properties`,
/// `additionalProperties`, `items`, `enum`, `minLength`, `maxLength`, `minimum`, `maximum`).
pub fn validate_json_schema(schema: &Value, instance: &Value) -> std::result::Result<(), String> {
    validate_json_schema_definition(schema)?;
    validate_at(schema, instance, "$", 0)
}

fn validate_at(
    schema: &Value,
    instance: &Value,
    path: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "{path}: JSON schema recursion depth exceeded {MAX_SCHEMA_DEPTH}"
        ));
    }
    let Some(obj) = schema.as_object() else {
        return match schema {
            Value::Bool(true) => Ok(()),
            Value::Bool(false) => Err(format!("{path}: schema is `false` (all values rejected)")),
            _ => Err(format!("{path}: schema must be an object or boolean")),
        };
    };

    if let Some(expected_type) = obj.get("type") {
        check_type(expected_type, instance, path)?;
    }

    if let Some(allowed_values) = obj.get("enum").and_then(Value::as_array) {
        if !allowed_values.iter().any(|cand| cand == instance) {
            return Err(format!("{path}: value is not in `enum`"));
        }
    }

    let min_len = obj.get("minLength").and_then(Value::as_u64);
    let max_len = obj.get("maxLength").and_then(Value::as_u64);
    let min_num = obj.get("minimum").and_then(Value::as_f64);
    let max_num = obj.get("maximum").and_then(Value::as_f64);
    let required_keys: Option<Vec<&str>> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect());
    let props_obj = obj.get("properties").and_then(Value::as_object);

    match instance {
        Value::String(s) => {
            let char_len = s.chars().count();
            if let Some(min) = min_len {
                if (char_len as u64) < min {
                    return Err(format!(
                        "{path}: string length {char_len} is less than minLength {min}"
                    ));
                }
            }
            if let Some(max) = max_len {
                if (char_len as u64) > max {
                    return Err(format!(
                        "{path}: string length {char_len} exceeds maxLength {max}"
                    ));
                }
            }
        }
        Value::Number(num) => {
            if let Some(val) = num.as_f64() {
                if let Some(min) = min_num {
                    if val < min {
                        return Err(format!("{path}: number {val} is less than minimum {min}"));
                    }
                }
                if let Some(max) = max_num {
                    if val > max {
                        return Err(format!("{path}: number {val} exceeds maximum {max}"));
                    }
                }
            }
        }
        Value::Array(arr) => {
            if let Some(item_schema) = obj.get("items") {
                for (idx, item) in arr.iter().enumerate() {
                    let child_path = format!("{path}[{idx}]");
                    validate_at(item_schema, item, &child_path, depth + 1)?;
                }
            }
        }
        Value::Object(map) => {
            if let Some(req) = &required_keys {
                for key in req {
                    if !map.contains_key(*key) {
                        return Err(format!("{path}: missing required property `{key}`"));
                    }
                }
            }
            let addl = obj.get("additionalProperties");
            for (k, v) in map {
                let child_path = format!("{path}.{k}");
                if let Some(prop_schema) = props_obj.and_then(|p| p.get(k)) {
                    validate_at(prop_schema, v, &child_path, depth + 1)?;
                } else if let Some(addl_schema) = addl {
                    match addl_schema {
                        Value::Bool(true) => {}
                        Value::Bool(false) => {
                            return Err(format!("{path}: unexpected additional property `{k}`"));
                        }
                        other => validate_at(other, v, &child_path, depth + 1)?,
                    }
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn check_type(expected: &Value, instance: &Value, path: &str) -> std::result::Result<(), String> {
    let matches_one = |ty: &str| -> bool {
        match ty {
            "null" => instance.is_null(),
            "boolean" => instance.is_boolean(),
            "integer" => instance.as_i64().is_some() || instance.as_u64().is_some(),
            "number" => instance.is_number(),
            "string" => instance.is_string(),
            "array" => instance.is_array(),
            "object" => instance.is_object(),
            _ => false,
        }
    };
    match expected {
        Value::String(s) => {
            if matches_one(s) {
                Ok(())
            } else {
                Err(format!("{path}: expected type `{s}`"))
            }
        }
        Value::Array(list) => {
            let ok = list.iter().filter_map(Value::as_str).any(matches_one);
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "{path}: value did not match any expected type in {expected}"
                ))
            }
        }
        _ => Err(format!("{path}: schema `type` must be a string or array")),
    }
}

#[cfg(test)]
mod tests {
    use super::{validate_json_schema, validate_json_schema_definition, MethodIoSchema};
    use serde_json::json;

    #[test]
    fn validates_objects_arrays_types_and_bounds() {
        let schema = json!({
            "type": "object",
            "required": ["a", "b"],
            "additionalProperties": false,
            "properties": {
                "a": { "type": "integer", "minimum": 0 },
                "b": { "type": "integer" },
                "tags": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 }
                }
            }
        });
        assert!(validate_json_schema(&schema, &json!({"a": 1, "b": -2})).is_ok());
        assert!(validate_json_schema(&schema, &json!({"a": 1, "b": 2, "tags": ["ok"]})).is_ok());
        assert!(validate_json_schema(&schema, &json!({"a": 1})).is_err());
        assert!(validate_json_schema(&schema, &json!({"a": -1, "b": 2})).is_err());
        assert!(validate_json_schema(&schema, &json!({"a": 1, "b": 2, "extra": true})).is_err());
        assert!(validate_json_schema(&schema, &json!({"a": 1, "b": 2, "tags": [""]})).is_err());
    }

    #[test]
    fn rejects_unsupported_schema_keywords_and_tuple_items_fail_closed() {
        for kw_schema in [
            json!({"type": "string", "pattern": "^[a-z]+$"}),
            json!({"oneOf": [{"type": "string"}, {"type": "integer"}]}),
            json!({"const": "fixed"}),
            json!({"$ref": "#/defs/foo"}),
            json!({"type": "array", "items": [{"type": "string"}]}),
        ] {
            let err = validate_json_schema(&kw_schema, &json!("abc"))
                .expect_err("unsupported schema keyword must fail closed");
            assert!(
                err.contains("unsupported") || err.contains("not supported"),
                "{err}"
            );
        }
    }

    #[test]
    fn definition_prevalidation_rejects_nested_unsupported_keywords_and_malformed_fields() {
        let valid = MethodIoSchema::both(
            json!({
                "type": "object",
                "required": ["name"],
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string", "minLength": 1 },
                    "tags": { "type": "array", "items": { "type": "string" } }
                }
            }),
            json!({ "type": ["string", "null"] }),
        );
        assert!(valid.validate_definition().is_ok());

        for bad in [
            json!({ "type": "object", "properties": { "a": { "type": "string", "pattern": "^x$" } } }),
            json!({ "type": "array", "items": [{ "type": "string" }] }),
            json!({ "type": "object", "additionalProperties": { "oneOf": [{ "type": "string" }] } }),
            json!({ "type": "unknown_type" }),
            json!({ "required": [123] }),
            json!({ "minLength": -1 }),
        ] {
            assert!(
                validate_json_schema_definition(&bad).is_err(),
                "expected invalid schema definition to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn direct_validate_json_schema_fails_closed_on_malformed_keywords() {
        for (bad_schema, sample) in [
            (json!({"enum": 123}), json!(123)),
            (json!({"enum": []}), json!(123)),
            (json!({"required": "a"}), json!({"a": 1})),
            (json!({"required": [1]}), json!({"a": 1})),
            (json!({"properties": []}), json!({"a": 1})),
            (json!({"minLength": -1}), json!("abc")),
            (json!({"minimum": "x"}), json!(5)),
        ] {
            assert!(
                validate_json_schema(&bad_schema, &sample).is_err(),
                "direct validate_json_schema must fail closed on malformed schema: {bad_schema}"
            );
            assert!(
                validate_json_schema_definition(&bad_schema).is_err(),
                "validate_json_schema_definition must reject malformed schema: {bad_schema}"
            );
        }
    }

    #[test]
    fn contradictory_bounds_allow_non_matching_types_and_absent_optional_properties_while_rejecting_matching_instances(
    ) {
        let nullable_num = json!({"type": ["number", "null"], "minimum": 10, "maximum": 5});
        assert!(validate_json_schema_definition(&nullable_num).is_ok());
        assert!(validate_json_schema(&nullable_num, &json!(null)).is_ok());
        assert!(validate_json_schema(&nullable_num, &json!(7)).is_err());

        let optional_str = json!({
            "type": "object",
            "properties": {
                "opt": { "type": "string", "minLength": 5, "maxLength": 2 }
            }
        });
        assert!(validate_json_schema_definition(&optional_str).is_ok());
        assert!(validate_json_schema(&optional_str, &json!({})).is_ok());
        assert!(validate_json_schema(&optional_str, &json!({"opt": "abc"})).is_err());
    }

    #[test]
    fn direct_validate_json_schema_rejects_unvisited_malformed_nested_subschemas() {
        for (bad_schema, sample) in [
            (
                json!({ "type": "array", "items": { "type": "string", "pattern": "^x$" } }),
                json!([]),
            ),
            (
                json!({ "type": "object", "additionalProperties": { "oneOf": [{ "type": "string" }] } }),
                json!({}),
            ),
            (
                json!({ "type": "object", "properties": { "unused": { "minLength": -1 } } }),
                json!({}),
            ),
        ] {
            assert!(
                validate_json_schema(&bad_schema, &sample).is_err(),
                "direct validate_json_schema must reject unvisited malformed nested schema: {bad_schema}"
            );
        }
    }
}
