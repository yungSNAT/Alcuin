//! `--output-schema`: a JSON Schema subset the saved answer is checked against.
use crate::{artifacts::sha256, sessions::SessionStore};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Number, Value, json};
use std::{cmp::Ordering, io::Read, path::Path};

/// Exit code of a run whose answer does not match its schema.
pub const MISMATCH_EXIT: i32 = 3;
/// Keywords checked locally; any other keyword is refused rather than silently ignored.
const KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "anyOf",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
];
/// The JSON type names a schema's `type` may use.
const TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];
/// The largest schema file, and the deepest nesting anywhere in it (data under `const` or
/// `default` included), that are accepted. A schema nested near the JSON parser's limit would
/// break the session record that stores it.
const MAX_BYTES: usize = 1 << 20;
const MAX_DEPTH: usize = 64;
const NOTES: &[&str] = &[
    "$schema",
    "title",
    "description",
    "default",
    "examples",
    "$comment",
];

/// Reads and checks a schema file.
pub fn load(path: &Path) -> Result<Value> {
    let mut bytes = vec![];
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes))
        .with_context(|| format!("Cannot read the output schema {}", path.display()))?;
    // The size comes first: a cut inside a multi-byte character must not hide it.
    ensure_size(bytes.len()).with_context(|| format!("Output schema {}", path.display()))?;
    let text = String::from_utf8(bytes)
        .with_context(|| format!("Cannot read the output schema {}", path.display()))?;
    parse(&text).with_context(|| format!("Output schema {}", path.display()))
}
/// Parses schema text, refusing anything the local check cannot enforce.
pub fn parse(text: &str) -> Result<Value> {
    ensure_size(text.len())?;
    let schema: Value =
        serde_json::from_str(text).context("The output schema is not valid JSON")?;
    ensure!(
        schema.is_object(),
        "The output schema must be a JSON object."
    );
    ensure!(
        depth(&schema) <= MAX_DEPTH,
        "The output schema nests more than {MAX_DEPTH} levels."
    );
    supported(&schema, "schema")?;
    Ok(schema)
}
fn ensure_size(bytes: usize) -> Result<()> {
    ensure!(
        bytes <= MAX_BYTES,
        "The output schema is larger than 1 MiB."
    );
    Ok(())
}
/// How many arrays and objects deep the value nests.
fn depth(value: &Value) -> usize {
    let children: Vec<usize> = match value {
        Value::Array(items) => items.iter().map(depth).collect(),
        Value::Object(entries) => entries.values().map(depth).collect(),
        _ => return 0,
    };
    1 + children.into_iter().max().unwrap_or(0)
}
/// A non-negative whole number written in any JSON spelling (`2`, `2.0`, `2e0`), judged by its
/// text so that `1e-400` is not read as 0. `-0` is the one negative sign allowed.
fn limit(value: &Value) -> Option<u64> {
    let Value::Number(number) = value else {
        return None;
    };
    value.as_u64().or_else(|| {
        let text = number.to_string();
        if text.starts_with('-') && text != "-0" {
            return None;
        }
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((&text, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let point = i64::try_from(whole.len())
            .ok()?
            .saturating_add(exponent.parse::<i64>().ok()?)
            .max(0);
        digits
            .get(usize::try_from(point).ok()?..)
            .is_none_or(|tail| tail.bytes().all(|b| b == b'0'))
            .then_some(value.as_f64().filter(|n| n.is_finite())? as u64)
    })
}
fn supported(schema: &Value, at: &str) -> Result<()> {
    let Some(object) = schema.as_object() else {
        bail!("{at}: a schema must be an object");
    };
    for (key, value) in object {
        if NOTES.contains(&key.as_str()) {
            continue;
        }
        ensure!(
            KEYWORDS.contains(&key.as_str()),
            "{at}: keyword '{key}' is not supported (supported: {})",
            KEYWORDS.join(", ")
        );
        match key.as_str() {
            "type" => {
                let names = value
                    .as_array()
                    .filter(|names| !names.is_empty())
                    .map_or_else(|| vec![value], |names| names.iter().collect());
                ensure!(
                    names
                        .iter()
                        .all(|name| name.as_str().is_some_and(|name| TYPES.contains(&name))),
                    "{at}.type must be a type name or an array of them: {}",
                    TYPES.join(", ")
                );
            }
            "enum" => {
                let options = value
                    .as_array()
                    .with_context(|| format!("{at}.enum must be an array"))?;
                ensure!(!options.is_empty(), "{at}.enum must not be empty");
            }
            "minimum" | "maximum" => ensure!(
                value.as_f64().is_some_and(f64::is_finite),
                "{at}.{key} must be a number that fits a 64-bit float"
            ),
            "minLength" | "maxLength" | "minItems" | "maxItems" => ensure!(
                limit(value).is_some(),
                "{at}.{key} must be a non-negative integer"
            ),
            "required" => ensure!(
                value
                    .as_array()
                    .is_some_and(|v| v.iter().all(Value::is_string)),
                "{at}.required must be an array of strings"
            ),
            "additionalProperties" => {
                ensure!(
                    value.is_boolean(),
                    "{at}.additionalProperties must be true or false"
                );
            }
            "properties" => {
                let properties = value
                    .as_object()
                    .with_context(|| format!("{at}.properties must be an object"))?;
                for (name, child) in properties {
                    supported(child, &format!("{at}.properties.{name}"))?;
                }
            }
            "anyOf" => {
                let options = value
                    .as_array()
                    .with_context(|| format!("{at}.anyOf must be an array"))?;
                ensure!(!options.is_empty(), "{at}.anyOf must not be empty");
                for (index, child) in options.iter().enumerate() {
                    supported(child, &format!("{at}.anyOf[{index}]"))?;
                }
            }
            "items" => supported(value, &format!("{at}.items"))?,
            _ => {}
        }
    }
    Ok(())
}
/// The instruction a browser run appends to its prompt, which has no native schema parameter.
pub fn prompt_suffix(schema: &Value) -> String {
    format!(
        "Reply with only a JSON value that conforms to this JSON Schema, and no other text:\n{schema}"
    )
}
fn is_type(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        "boolean" => value.is_boolean(),
        _ => value.is_null(), // `supported` admits only the 7 type names
    }
}
/// Two numbers by value: exact when both are integers, otherwise as 64-bit floats. `None` when
/// either has no finite 64-bit float.
fn compare(a: &Number, b: &Number) -> Option<Ordering> {
    match (a.to_string().parse::<i128>(), b.to_string().parse::<i128>()) {
        (Ok(a), Ok(b)) => Some(a.cmp(&b)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}
/// JSON equality: numbers by value, arrays by element, objects by key whatever their order.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a_n), Value::Number(b_n)) => {
            compare(a_n, b_n) == Some(Ordering::Equal) || a_n == b_n
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| equal(a, b)))
        }
        _ => a == b,
    }
}
/// Whether a number lies on the wrong side (`bad`) of a bound, or cannot be compared with it.
fn breaks(number: &Number, bound: &Value, bad: Ordering) -> bool {
    bound
        .as_number()
        .is_some_and(|bound| compare(number, bound).is_none_or(|order| order == bad))
}
fn plural(count: u64) -> String {
    format!("{count} item{}", if count == 1 { "" } else { "s" })
}
fn check(value: &Value, schema: &Value, at: &str, errors: &mut Vec<String>) {
    if let Some(types) = schema.get("type") {
        let names: Vec<&str> = match types {
            Value::String(name) => vec![name.as_str()],
            other => other
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect(),
        };
        if !names.iter().any(|name| is_type(value, name)) {
            errors.push(format!("{at}: expected {}", names.join(" or ")));
            return;
        }
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.iter().any(|option| equal(option, value))
    {
        errors.push(format!("{at}: not one of the allowed values"));
    }
    if let Some(expected) = schema.get("const")
        && !equal(expected, value)
    {
        errors.push(format!("{at}: must equal the required constant"));
    }
    if let Some(options) = schema["anyOf"].as_array()
        && !options.iter().any(|option| {
            let mut inner = vec![];
            check(value, option, at, &mut inner);
            inner.is_empty()
        })
    {
        errors.push(format!("{at}: matches none of the anyOf options"));
    }
    if let Some(number) = value.as_number() {
        if breaks(number, &schema["minimum"], Ordering::Less) {
            errors.push(format!("{at}: below the minimum {}", schema["minimum"]));
        }
        if breaks(number, &schema["maximum"], Ordering::Greater) {
            errors.push(format!("{at}: above the maximum {}", schema["maximum"]));
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if let Some(min) = limit(&schema["minLength"]).filter(|min| length < *min) {
            errors.push(format!("{at}: shorter than {min}"));
        }
        if let Some(max) = limit(&schema["maxLength"]).filter(|max| length > *max) {
            errors.push(format!("{at}: longer than {max}"));
        }
    }
    if let Some(object) = value.as_object() {
        for key in schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !object.contains_key(key) {
                errors.push(format!("{at}.{key}: required property is missing"));
            }
        }
        for (key, child) in object {
            match schema["properties"].get(key) {
                Some(child_schema) => check(child, child_schema, &format!("{at}.{key}"), errors),
                None if schema["additionalProperties"] == false => {
                    errors.push(format!("{at}.{key}: property is not allowed"));
                }
                None => {}
            }
        }
    }
    if let Some(items) = value.as_array() {
        let count = items.len() as u64;
        if let Some(min) = limit(&schema["minItems"]).filter(|min| count < *min) {
            errors.push(format!("{at}: fewer than {}", plural(min)));
        }
        if let Some(max) = limit(&schema["maxItems"]).filter(|max| count > *max) {
            errors.push(format!("{at}: more than {}", plural(max)));
        }
        if schema.get("items").is_some() {
            for (index, item) in items.iter().enumerate() {
                check(item, &schema["items"], &format!("{at}[{index}]"), errors);
            }
        }
    }
}
/// The answer without a byte order mark or the one code fence that holds all of it, as a chat
/// model often adds. The first line after the opening fence goes only when it is a language
/// word (or empty).
fn unfenced(answer: &str) -> &str {
    let text = answer.trim_start_matches('\u{feff}').trim();
    text.strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .map_or(text, |body| match body.split_once('\n') {
            Some((tag, rest))
                if tag
                    .trim_end()
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_ascii_alphabetic())
                    && tag
                        .trim_end()
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_+-".contains(c)) =>
            {
                rest
            }
            _ => body,
        })
        .trim()
}
/// Checks an answer against a schema: `{sha256, valid, errors}`, at most 10 errors.
pub fn report(schema: &Value, answer: &str) -> Value {
    let mut errors = vec![];
    match serde_json::from_str::<Value>(unfenced(answer)) {
        Ok(value) => check(&value, schema, "$", &mut errors),
        Err(error) => errors.push(format!("the answer is not valid JSON: {error}")),
    }
    errors.truncate(10);
    json!({"sha256":sha256(schema.to_string().as_bytes()),"valid":errors.is_empty(),"errors":errors})
}
/// Checks a completed session's saved answer against its run's schema and records the result.
/// `None` when the run had no schema or has not completed.
pub fn check_session(store: &SessionStore, id: &str) -> Result<Option<Value>> {
    let meta = store.require(id)?;
    let schema = &meta["options"]["outputSchema"];
    if schema.is_null() || !crate::sessions::answered(&meta["status"]) {
        return Ok(None);
    }
    let answer = crate::mcp::saved_answer(store, id, &meta)?;
    let result = report(schema, &answer);
    store.update(id, |_| Ok(Some(json!({"outputSchema":result}))))?;
    Ok(Some(result))
}
/// The one-line failure for a result that is not valid.
pub fn mismatch(result: &Value) -> String {
    let errors: Vec<&str> = result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    format!(
        "Answer does not match the output schema: {}",
        errors.join("; ")
    )
}
/// Refuses a run that does not wait for its answer, which could not be checked.
pub fn require_wait(options: &Value, wait: bool) -> Result<()> {
    ensure!(
        wait || options.get("outputSchema").is_none(),
        "--output-schema needs a run that waits for its answer: remove --no-wait or add --wait."
    );
    Ok(())
}
/// The exit code of a waited run that had a schema: 0, or `MISMATCH_EXIT` with the reason on stderr.
pub fn finish(store: &SessionStore, id: &str) -> Result<i32> {
    match check_session(store, id)? {
        Some(result) if result["valid"] == false => {
            eprintln!("\u{2716} {} (session {id})", mismatch(&result));
            Ok(MISMATCH_EXIT)
        }
        _ => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{capture, sha256};
    use tokio_util::sync::CancellationToken;

    fn schema() -> Value {
        parse(
            r#"{"$schema":"x","title":"t","type":"object","required":["name","tags"],"additionalProperties":false,
            "properties":{"name":{"type":"string","minLength":2,"maxLength":5},
            "age":{"type":["integer","null"],"minimum":0,"maximum":150},
            "kind":{"enum":["a","b"]},"fixed":{"const":7},
            "tags":{"type":"array","minItems":1,"maxItems":2,"items":{"type":"string"}},
            "either":{"anyOf":[{"type":"string"},{"type":"boolean"}]}}}"#,
        )
        .unwrap()
    }
    fn errors(answer: &str) -> Vec<String> {
        report(&schema(), answer)["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap().to_owned())
            .collect()
    }
    #[test]
    fn a_conforming_answer_is_valid_and_carries_the_schema_hash() {
        let result = report(
            &schema(),
            r#"{"name":"ab","age":null,"kind":"a","fixed":7,"tags":["x"],"either":true}"#,
        );
        assert_eq!(result["valid"], true, "{result}");
        assert_eq!(result["errors"], json!([]));
        assert_eq!(result["sha256"], sha256(schema().to_string().as_bytes()));
    }
    #[test]
    fn every_supported_keyword_reports_its_violation_at_its_path() {
        let cases = [
            (r#"{"tags":["x"]}"#, "$.name: required property is missing"),
            (r#"{"name":"a","tags":["x"]}"#, "$.name: shorter than 2"),
            (r#"{"name":"abcdef","tags":["x"]}"#, "$.name: longer than 5"),
            (
                r#"{"name":"ab","tags":["x"],"age":1.5}"#,
                "$.age: expected integer or null",
            ),
            (
                r#"{"name":"ab","tags":["x"],"age":-1}"#,
                "$.age: below the minimum 0",
            ),
            (
                r#"{"name":"ab","tags":["x"],"age":151}"#,
                "$.age: above the maximum 150",
            ),
            (
                r#"{"name":"ab","tags":["x"],"kind":"c"}"#,
                "$.kind: not one of the allowed values",
            ),
            (
                r#"{"name":"ab","tags":["x"],"fixed":8}"#,
                "$.fixed: must equal the required constant",
            ),
            (r#"{"name":"ab","tags":[]}"#, "$.tags: fewer than 1 item"),
            (
                r#"{"name":"ab","tags":["x","y","z"]}"#,
                "$.tags: more than 2 items",
            ),
            (r#"{"name":"ab","tags":[1]}"#, "$.tags[0]: expected string"),
            (
                r#"{"name":"ab","tags":["x"],"either":1}"#,
                "$.either: matches none of the anyOf options",
            ),
            (
                r#"{"name":"ab","tags":["x"],"extra":1}"#,
                "$.extra: property is not allowed",
            ),
            (r#"[]"#, "$: expected object"),
        ];
        for (answer, expected) in cases {
            assert_eq!(errors(answer), [expected], "{answer}");
        }
    }
    #[test]
    fn an_array_needs_no_items_schema() {
        let loose = parse(r#"{"type":"array"}"#).unwrap();
        assert_eq!(report(&loose, "[1,\"a\"]")["valid"], json!(true));
    }
    #[test]
    fn an_answer_is_read_through_one_code_fence_and_must_be_json() {
        let fenced = "```json\n{\"name\":\"ab\",\"tags\":[\"x\"]}\n```";
        assert_eq!(report(&schema(), fenced)["valid"], true);
        let bare = "```{\"name\":\"ab\",\"tags\":[\"x\"]}```";
        assert_eq!(report(&schema(), bare)["valid"], true);
        let prose = errors("Here is the JSON you asked for.");
        assert!(
            prose[0].starts_with("the answer is not valid JSON"),
            "{prose:?}"
        );
    }
    #[test]
    fn at_most_ten_errors_are_kept() {
        let schema = parse(r#"{"type":"array","items":{"type":"string"}}"#).unwrap();
        let result = report(&schema, "[1,2,3,4,5,6,7,8,9,10,11,12]");
        assert_eq!(result["errors"].as_array().unwrap().len(), 10);
    }
    #[test]
    fn a_schema_the_local_check_cannot_enforce_is_refused() {
        for (text, reason) in [
            ("nope", "not valid JSON"),
            ("[]", "must be a JSON object"),
            (r##"{"$ref":"#/x"}"##, "keyword '$ref' is not supported"),
            (
                r#"{"properties":{"a":{"pattern":"x"}}}"#,
                "schema.properties.a: keyword 'pattern'",
            ),
            (r#"{"items":{"oneOf":[]}}"#, "schema.items: keyword 'oneOf'"),
            (
                r#"{"anyOf":[{"format":"x"}]}"#,
                "schema.anyOf[0]: keyword 'format'",
            ),
            (
                r#"{"properties":[]}"#,
                "schema.properties must be an object",
            ),
            (r#"{"anyOf":{}}"#, "schema.anyOf must be an array"),
            (
                r#"{"additionalProperties":{}}"#,
                "schema.additionalProperties must be true or false",
            ),
            (
                r#"{"required":"a"}"#,
                "schema.required must be an array of strings",
            ),
            (
                r#"{"type":3}"#,
                "schema.type must be a type name or an array of them",
            ),
            (r#"{"items":3}"#, "schema.items: a schema must be an object"),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }
    #[test]
    fn a_run_that_cannot_wait_is_refused_when_it_has_a_schema() {
        assert!(require_wait(&json!({"prompt":"PUBLIC"}), false).is_ok());
        assert!(require_wait(&json!({"outputSchema":{}}), true).is_ok());
        let error = require_wait(&json!({"outputSchema":{}}), false).unwrap_err();
        assert!(
            error.to_string().contains("needs a run that waits"),
            "{error}"
        );
    }
    #[test]
    fn a_completed_session_with_no_saved_answer_fails_its_schema_instead_of_erroring() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("store"));
        let options = json!({"prompt":"PUBLIC","outputSchema":{"type":"object"}});
        let id = session(&store, dir.path(), options, None);
        store
            .update(&id, |_| Ok(Some(json!({"status":"completed"}))))
            .unwrap();
        let result = check_session(&store, &id).unwrap().unwrap();
        assert_eq!(result["valid"], false);
        assert_eq!(finish(&store, &id).unwrap(), MISMATCH_EXIT);
    }
    fn verdicts(cases: &[(&str, &str)]) -> Vec<bool> {
        cases
            .iter()
            .map(|(schema, answer)| report(&parse(schema).unwrap(), answer)["valid"] == true)
            .collect()
    }
    #[test]
    fn enum_and_const_compare_values_not_spellings() {
        let same = [
            (r#"{"const":1}"#, "1.0"),
            (r#"{"type":"integer","enum":[1,2,3]}"#, "2.0"),
            (r#"{"const":1.0}"#, "1.00"),
            (r#"{"const":100}"#, "1e2"),
            (r#"{"const":0}"#, "-0"),
            (r#"{"const":0.1}"#, "0.10"),
            (r#"{"const":{"a":1,"b":[2]}}"#, r#"{"b":[2.0],"a":1e0}"#),
            (r#"{"enum":[[1,2]]}"#, "[1,2.0]"),
            (r#"{"const":"x"}"#, r#""x""#),
            (r#"{"const":1e309}"#, "1e309"),
        ];
        assert_eq!(verdicts(&same), [true; 10]);
        let different = [
            (r#"{"const":1}"#, "2.0"),
            (r#"{"const":1}"#, "true"),
            (r#"{"const":[1]}"#, "[1,2]"),
            (r#"{"const":[1,2]}"#, "[1,3]"),
            (r#"{"const":{"a":1}}"#, r#"{"a":1,"b":1}"#),
            (r#"{"const":{"a":1}}"#, r#"{"b":1}"#),
            (r#"{"const":{"a":1}}"#, r#"{"a":2}"#),
        ];
        assert_eq!(verdicts(&different), [false; 7]);
    }
    #[test]
    fn a_limit_is_read_as_a_number_whatever_its_spelling() {
        let cases = [
            (r#"{"minLength":2.0}"#, r#""a""#),
            (r#"{"maxLength":1.0}"#, r#""ab""#),
            (r#"{"minItems":1e0}"#, "[]"),
            (r#"{"maxItems":1.0}"#, "[1,2]"),
            (r#"{"minLength":2}"#, r#""a""#),
        ];
        assert_eq!(verdicts(&cases), [false; 5]);
        let fits = [
            (r#"{"minLength":2.0}"#, r#""ab""#),
            (r#"{"maxItems":1e0}"#, "[1]"),
            (r#"{"minItems":-0}"#, "[]"),
            (r#"{"maxItems":1e2}"#, "[1]"),
            (r#"{"minItems":0.0}"#, "[]"),
        ];
        assert_eq!(verdicts(&fits), [true; 5]);
    }
    #[test]
    fn a_limit_whose_text_is_not_a_whole_number_is_refused() {
        for text in [
            "-1e-400",
            "1e-400",
            "-0.0",
            "1.5",
            "1e400",
            "2.0000000000000001",
            "-1",
            "1e99999999999999999999",
        ] {
            for key in ["minLength", "maxLength", "minItems", "maxItems"] {
                let error = parse(&format!(r#"{{"{key}":{text}}}"#))
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("must be a non-negative integer"),
                    "{key} {text}: {error}"
                );
            }
        }
    }
    #[test]
    fn a_keyword_value_of_the_wrong_shape_is_refused() {
        for (text, reason) in [
            (r#"{"minimum":"5"}"#, "schema.minimum must be a number"),
            (r#"{"maximum":true}"#, "schema.maximum must be a number"),
            (r#"{"enum":"a"}"#, "schema.enum must be an array"),
            (
                r#"{"maxLength":"1"}"#,
                "schema.maxLength must be a non-negative integer",
            ),
            (
                r#"{"minItems":-1}"#,
                "schema.minItems must be a non-negative integer",
            ),
            (
                r#"{"minLength":0.5}"#,
                "schema.minLength must be a non-negative integer",
            ),
            (
                r#"{"maxItems":1e400}"#,
                "schema.maxItems must be a non-negative integer",
            ),
            (
                r#"{"type":"blob"}"#,
                "schema.type must be a type name or an array of them",
            ),
            (
                r#"{"type":"Integer"}"#,
                "schema.type must be a type name or an array of them",
            ),
            (
                r#"{"type":[]}"#,
                "schema.type must be a type name or an array of them",
            ),
            (
                r#"{"type":["string","any"]}"#,
                "schema.type must be a type name or an array of them",
            ),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
        for name in [
            "object", "array", "string", "number", "integer", "boolean", "null",
        ] {
            assert!(parse(&format!(r#"{{"type":"{name}"}}"#)).is_ok(), "{name}");
        }
    }
    #[test]
    fn a_bound_compares_exact_integers_and_fails_a_number_it_cannot_compare() {
        let outside = [
            (r#"{"maximum":9007199254740992}"#, "9007199254740993"),
            (r#"{"maximum":9223372036854775807}"#, "9223372036854775808"),
            (
                r#"{"minimum":-9223372036854775808}"#,
                "-9223372036854775809",
            ),
            (r#"{"maximum":1e308}"#, "1e309"),
            (r#"{"minimum":1}"#, "0.5"),
        ];
        assert_eq!(verdicts(&outside), [false; 5]);
        let inside = [
            (r#"{"maximum":9007199254740993}"#, "9007199254740993"),
            (r#"{"minimum":1}"#, "1.0"),
            (r#"{"maximum":5.5}"#, "5.5"),
            (r#"{"minimum":-1e2}"#, "-99"),
        ];
        assert_eq!(verdicts(&inside), [true; 4]);
    }
    /// The edge cases `docs/cli-reference.md` describes: exact integers, 64-bit floats for any
    /// other pair, a failed bound for a number with no finite float and a float-valued `integer`.
    #[test]
    fn a_bound_and_the_integer_type_judge_edge_numbers_as_documented() {
        let outside = [
            (r#"{"maximum":2.5}"#, "3"),
            (r#"{"minimum":2.5}"#, "2"),
            (r#"{"maximum":2}"#, "2.5"),
            (r#"{"minimum":-2}"#, "-2.5"),
            (r#"{"maximum":10}"#, "1e400"),
            (r#"{"minimum":0}"#, "1e400"),
            (r#"{"maximum":0}"#, "-1e400"),
            (r#"{"type":"integer"}"#, "1e400"),
            (r#"{"type":"integer"}"#, "2.5"),
            (r#"{"const":9007199254740993}"#, "9007199254740992"),
        ];
        assert_eq!(verdicts(&outside), [false; 10]);
        let inside = [
            (r#"{"maximum":2.5}"#, "2"),
            (r#"{"minimum":2.5}"#, "3"),
            (r#"{"minimum":0}"#, "-0"),
            (r#"{"minimum":0}"#, "-0.0"),
            (r#"{"maximum":-0.0}"#, "0"),
            (r#"{"minimum":0,"maximum":0}"#, "-0e5"),
            (r#"{"type":"integer"}"#, "-0.0"),
            (r#"{"type":"number"}"#, "1e400"),
            (r#"{"minimum":0}"#, "-1e-400"),
            (r#"{"maximum":9007199254740992.5}"#, "9007199254740993"),
            (r#"{"type":"integer"}"#, "9007199254740993.5"),
            (r#"{"type":"integer"}"#, "1e-400"),
        ];
        assert_eq!(verdicts(&inside), [true; 12]);
    }
    #[test]
    fn a_keyword_beyond_the_subset_is_refused_whatever_its_number() {
        for (key, value) in [
            ("multipleOf", "0.1"),
            ("multipleOf", "1"),
            ("exclusiveMinimum", "0"),
            ("exclusiveMaximum", "1.5"),
            ("minProperties", "1"),
            ("maxProperties", "1.5"),
        ] {
            let error = parse(&format!(r#"{{"type":"number","{key}":{value}}}"#))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("keyword '{key}' is not supported")),
                "{key} {value}: {error}"
            );
        }
    }
    #[test]
    fn a_schema_nested_too_deeply_or_too_large_is_refused() {
        let nest = |levels: usize| {
            let mut text = r#"{"type":"string"}"#.to_owned();
            for _ in 1..levels {
                text = format!(r#"{{"items":{text}}}"#);
            }
            text
        };
        assert!(parse(&nest(64)).is_ok());
        let error = parse(&nest(65)).unwrap_err().to_string();
        assert!(error.contains("nests more than 64 levels"), "{error}");
        let wrapped = json!({"a":{"b":{"c":parse(&nest(64)).unwrap()}}});
        assert!(serde_json::from_str::<Value>(&wrapped.to_string()).is_ok());
        // Data under a keyword counts too: it is stored with the session as the schema is.
        for key in ["const", "enum", "default", "examples"] {
            let data = format!("{}1{}", "[".repeat(100), "]".repeat(100));
            let error = parse(&format!(r#"{{"{key}":{data}}}"#))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("nests more than 64 levels"),
                "{key}: {error}"
            );
            assert!(parse(&format!(r#"{{"{key}":[[1]]}}"#)).is_ok(), "{key}");
        }

        let big = format!(r#"{{"description":"{}"}}"#, "x".repeat(1 << 20));
        let error = parse(&big).unwrap_err().to_string();
        assert!(error.contains("larger than 1 MiB"), "{error}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, &big).unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("larger than 1 MiB"), "{error}");
        std::fs::write(&path, "\u{feff}{}").unwrap();
        assert!(format!("{:#}", load(&path).unwrap_err()).contains("not valid JSON"));
        // A cut inside a multi-byte character is still named as too large.
        let head = r#"{"description":""#;
        let cut = format!("{head}{}\u{20ac}\"}}", "x".repeat((1 << 20) - head.len()));
        std::fs::write(&path, cut).unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("larger than 1 MiB"), "{error}");
    }
    #[test]
    fn a_fence_is_dropped_only_when_it_holds_the_whole_answer() {
        let name =
            r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}"#;
        let valid = [
            "```json\n{\"name\":\"x\"}\n```",
            "```\n{\"name\":\"x\"}\n```",
            "```json5 \n{\"name\":\"x\"}```",
            "```{\"name\":\"x\"}```",
            "```{\"name\":\n\"x\"}```",
            "\u{feff}{\"name\":\"x\"}",
            "\u{feff}```json\n{\"name\":\"x\"}\n```",
        ];
        let schema = parse(name).unwrap();
        for answer in valid {
            assert_eq!(report(&schema, answer)["valid"], true, "{answer:?}");
        }
        let integer = parse(r#"{"type":"integer"}"#).unwrap();
        for (schema, answer) in [
            (&integer, "```[\"x\",\n5```"),
            (&schema, "```{\"name\":1}\n{\"name\":\"x\"}\n```"),
            (&schema, "text\n```json\n{\"name\":\"x\"}\n```"),
            (&schema, "```json\n{\"name\":\"x\"}\n```\nmore"),
        ] {
            let result = report(schema, answer);
            assert_eq!(result["valid"], false, "{answer:?}");
            assert!(
                result["errors"][0]
                    .as_str()
                    .unwrap()
                    .starts_with("the answer is not valid JSON"),
                "{answer:?}: {result}"
            );
        }
    }
    #[test]
    fn a_partial_session_is_checked_like_a_completed_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("store"));
        let options = json!({"prompt":"PUBLIC","outputSchema":{"type":"object"}});
        let id = session(&store, dir.path(), options, Some("[1]"));
        store
            .update(&id, |_| Ok(Some(json!({"status":"partial"}))))
            .unwrap();
        assert_eq!(check_session(&store, &id).unwrap().unwrap()["valid"], false);
        store
            .update(&id, |_| Ok(Some(json!({"status":"error"}))))
            .unwrap();
        assert_eq!(check_session(&store, &id).unwrap(), None);
    }
    #[test]
    fn a_schema_nothing_can_satisfy_is_refused() {
        for (text, reason) in [
            (r#"{"anyOf":[]}"#, "schema.anyOf must not be empty"),
            (r#"{"enum":[]}"#, "schema.enum must not be empty"),
            (
                r#"{"anyOf":[{"enum":[]}]}"#,
                "schema.anyOf[0].enum must not be empty",
            ),
            (
                r#"{"properties":{"a":{"anyOf":[]}}}"#,
                "schema.properties.a.anyOf must not be empty",
            ),
            (
                r#"{"maximum":1e309}"#,
                "schema.maximum must be a number that fits a 64-bit float",
            ),
            (
                r#"{"minimum":-1e309}"#,
                "schema.minimum must be a number that fits a 64-bit float",
            ),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
        assert!(parse(r#"{"maximum":170141183460469231731687303715884105728}"#).is_ok());
    }
    #[test]
    fn a_schema_file_is_read_relative_to_the_path_given() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{ "type" : "string" }"#).unwrap();
        assert_eq!(load(&path).unwrap(), json!({"type":"string"}));
        let error = load(&dir.path().join("missing.json"))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Cannot read the output schema"),
            "{error}"
        );
        std::fs::write(&path, "{").unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("not valid JSON"), "{error}");
    }
    #[test]
    fn a_browser_prompt_names_the_schema() {
        let suffix = prompt_suffix(&json!({"type":"string"}));
        assert!(suffix.contains("JSON Schema") && suffix.contains(r#"{"type":"string"}"#));
    }
    fn session(store: &SessionStore, dir: &Path, options: Value, answer: Option<&str>) -> String {
        let id = store.create(options, dir, None).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        if let Some(answer) = answer {
            let receipt = capture(
                store,
                &id,
                "captured-answer-1.md",
                answer.as_bytes(),
                &CancellationToken::new(),
            )
            .unwrap();
            store
                .update(&id, |_| {
                    Ok(Some(json!({"status":"completed","capturedAnswer":receipt})))
                })
                .unwrap();
        }
        id
    }
    #[test]
    fn a_completed_session_records_the_schema_hash_and_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("store"));
        let options = json!({"prompt":"PUBLIC","outputSchema":{"type":"object"}});
        let good = session(&store, dir.path(), options.clone(), Some(r#"{"a":1}"#));
        let result = check_session(&store, &good).unwrap().unwrap();
        assert_eq!(result["valid"], true);
        let saved = store.require(&good).unwrap();
        assert_eq!(saved["outputSchema"], result);
        assert_eq!(
            saved["outputSchema"]["sha256"],
            sha256(br#"{"type":"object"}"#)
        );
        assert_eq!(finish(&store, &good).unwrap(), 0);

        let options = json!({"prompt":"PUBLIC two","outputSchema":{"type":"object"}});
        let bad = session(&store, dir.path(), options, Some("[1]"));
        assert_eq!(finish(&store, &bad).unwrap(), MISMATCH_EXIT);
        let saved = store.require(&bad).unwrap();
        assert_eq!(saved["outputSchema"]["valid"], false);
        assert_eq!(
            mismatch(&saved["outputSchema"]),
            "Answer does not match the output schema: $: expected object"
        );
    }
    #[test]
    fn a_run_without_a_schema_or_an_answer_is_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("store"));
        let plain = session(&store, dir.path(), json!({"prompt":"PUBLIC"}), Some("x"));
        assert_eq!(check_session(&store, &plain).unwrap(), None);
        let options = json!({"prompt":"PUBLIC two","outputSchema":{"type":"object"}});
        let pending = session(&store, dir.path(), options, None);
        assert_eq!(check_session(&store, &pending).unwrap(), None);
        assert_eq!(finish(&store, &pending).unwrap(), 0);
        assert!(
            store
                .require(&pending)
                .unwrap()
                .get("outputSchema")
                .is_none()
        );
    }
}
