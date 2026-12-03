//! Declarative world parameter validation, with no world imports or filesystem access.
//!
//! The SDK packages the same declaration data. Effective defaults are returned for display;
//! callers retain the requested mapping because presence enables some optional world features.

use std::{cmp::Ordering, collections::BTreeMap, sync::OnceLock};

use serde_json::{Map, Value};

const CATALOG: &str = include_str!("../../../py/openswarm/src/openswarm/param_schemas.json");
const MAX_SCHEMA: usize = 65_536;

fn builtin_schema(name: &str) -> Result<&'static Value, String> {
    static DATA: OnceLock<Value> = OnceLock::new();
    let catalog =
        DATA.get_or_init(|| serde_json::from_str(CATALOG).expect("checked parameter data"));
    catalog["worlds"]
        .get(name)
        .ok_or_else(|| format!("world {name:?}: a custom world needs a typed manifest api 2"))
}

/// The built-in action and channel defaults declared by the world. Engine defaults and spec
/// overrides are layered by the caller; these maps never change the requested specification.
pub fn world_defaults(name: &str) -> Result<(WorldSettings, WorldSettings), String> {
    let schema = builtin_schema(name)?;
    let map = |key| -> Result<BTreeMap<String, Value>, String> {
        schema
            .get(key)
            .and_then(Value::as_object)
            .map(|m| m.clone().into_iter().collect())
            .ok_or_else(|| format!("world {name:?}: missing {key} declaration"))
    };
    Ok((map("budget")?, map("channels")?))
}

/// Declarative setting names and their JSON values.
pub type WorldSettings = BTreeMap<String, Value>;

/// Validate one of the built-in registry keys and return effective display values.
/// Unknown/custom worlds require a typed manifest supplied to [`validate_schema_params`].
pub fn validate_world_params(
    name: &str,
    params: &BTreeMap<String, Value>,
    agents: u32,
) -> Result<BTreeMap<String, Value>, String> {
    validate_schema_params(builtin_schema(name)?, params, agents)
}

/// Validate a data-only schema/manifest and requested parameters, without altering the request.
/// A manifest uses `api: 2`; its `params` holds typed declarations and `constraints` is optional.
/// This manifest version does not change the world program's stdio wire API.
pub fn validate_schema_params(
    schema: &Value,
    params: &BTreeMap<String, Value>,
    agents: u32,
) -> Result<BTreeMap<String, Value>, String> {
    let object = schema.as_object().ok_or("world.params: schema must be an object")?;
    if crate::canonical(schema).len() > MAX_SCHEMA {
        return Err("world.params: schema exceeds 65536 canonical JSON bytes".into());
    }
    if object.get("api").is_some_and(|api| api.as_u64() != Some(2)) {
        return Err("world.params: new typed launches require manifest api 2".into());
    }
    let requested = Value::Object(params.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    let effective = fields(&schema["params"], &requested, "world.params", 0)?;
    constraints(object.get("constraints"), &effective, agents)?;
    Ok(effective.into_iter().collect())
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.chars().enumerate() {
        let mut next = vec![i + 1];
        for (j, right) in b.iter().enumerate() {
            next.push((next[j] + 1).min(row[j + 1] + 1).min(row[j] + usize::from(left != *right)));
        }
        row = next;
    }
    row[b.len()]
}

fn unknown(key: &str, known: &Map<String, Value>, path: &str) -> String {
    let bounded: String = key.chars().take(64).collect();
    let closest = known.keys().map(|other| (distance(&bounded, other), other)).min();
    let hint = match closest {
        Some((d, other)) if d <= 2 => format!("; did you mean {other:?}?"),
        _ => String::new(),
    };
    format!("{path}.{}: unknown parameter{hint}", key.chars().take(64).collect::<String>())
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn integer(value: &Value) -> Option<i128> {
    value.as_i64().map(i128::from).or_else(|| value.as_u64().map(i128::from))
}

// Converting both operands to f64 loses adjacent integers above 2^53. Comparing the integer
// against the float's integral/fractional parts also preserves mixed integer/float semantics.
fn numeric_cmp(left: &Value, right: &Value) -> Option<Ordering> {
    let int_float = |integer: i128, float: f64| match integer.cmp(&(float as i128)) {
        Ordering::Equal => 0.0_f64.partial_cmp(&float.fract()).unwrap_or(Ordering::Equal),
        other => other,
    };
    match (integer(left), integer(right)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        (Some(a), None) => number(right).map(|b| int_float(a, b)),
        (None, Some(b)) => number(left).map(|a| int_float(b, a).reverse()),
        (None, None) => number(left)?.partial_cmp(&number(right)?),
    }
}

fn numeric_bounds(node: &Value, path: &str) -> Result<(f64, f64), String> {
    match (number(&node["min"]), number(&node["max"])) {
        (Some(lo), Some(hi))
            if numeric_cmp(&node["min"], &node["max"]) != Some(Ordering::Greater) =>
        {
            Ok((lo, hi))
        }
        _ => Err(format!("{path}: numeric schema needs finite min <= max")),
    }
}

fn array_bounds(node: &Value, path: &str) -> Result<(u64, u64), String> {
    let lo = node.get("minItems").map_or(Some(0), Value::as_u64);
    match (lo, node["maxItems"].as_u64()) {
        (Some(lo), Some(hi)) if lo <= hi && hi <= 4096 => Ok((lo, hi)),
        _ => Err(format!("{path}: array needs bounded minItems/maxItems")),
    }
}

fn check_node(node: &Value, path: &str, depth: usize) -> Result<(), String> {
    let object =
        node.as_object().ok_or_else(|| format!("{path}: parameter schema must be an object"))?;
    if depth > 8 {
        return Err(format!("{path}: parameter schema nesting exceeds 8"));
    }
    let common = ["type", "default", "doc", "nullable"];
    let specific: &[&str] = match node["type"].as_str() {
        Some("int" | "number") => &["min", "max"],
        Some("bool") => &[],
        Some("enum") => &["values"],
        Some("string" | "seed") => &["maxLength", "charset"],
        Some("array") => &["items", "minItems", "maxItems", "unique"],
        Some("tuple") => &["items"],
        Some("object") => &["properties"],
        _ => return Err(format!("{path}: unsupported parameter type")),
    };
    if object.keys().any(|k| !common.contains(&k.as_str()) && !specific.contains(&k.as_str())) {
        return Err(format!("{path}: unknown parameter schema field"));
    }
    if object.get("nullable").is_some_and(|v| !v.is_boolean()) ||
        object.get("doc").is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 512))
    {
        return Err(format!("{path}: invalid nullable/documentation"));
    }
    match node["type"].as_str().unwrap_or_default() {
        "int" => match (integer(&node["min"]), integer(&node["max"])) {
            (Some(lo), Some(hi)) if lo <= hi => {}
            _ => return Err(format!("{path}: integer bounds must fit i64/u64 with min <= max")),
        },
        "number" => {
            numeric_bounds(node, path)?;
        }
        "enum" => {
            if node["values"].as_array().is_none_or(|a| {
                a.is_empty() ||
                    a.len() > 64 ||
                    a.iter().any(|v| v.as_str().is_none_or(|s| s.len() > 256))
            }) {
                return Err(format!("{path}: enum needs 1..64 bounded strings"));
            }
        }
        "string" | "seed" => {
            if node["maxLength"].as_u64().is_none_or(|n| n > 4096) ||
                object
                    .get("charset")
                    .is_some_and(|v| !matches!(v.as_str(), Some("ascii" | "identifier")))
            {
                return Err(format!("{path}: string needs bounded maxLength and known charset"));
            }
        }
        "array" => {
            array_bounds(node, path)?;
            if object.get("unique").is_some_and(|v| !v.is_boolean()) {
                return Err(format!("{path}: unique must be boolean"));
            }
            check_node(&node["items"], path, depth + 1)?;
        }
        "tuple" => {
            let items = node["items"]
                .as_array()
                .filter(|a| a.len() <= 16)
                .ok_or_else(|| format!("{path}: tuple needs at most 16 items"))?;
            for item in items {
                check_node(item, path, depth + 1)?;
            }
        }
        "object" => {
            check_fields(&node["properties"], path, depth + 1)?;
        }
        _ => {}
    }
    Ok(())
}

fn check_fields<'a>(
    value: &'a Value,
    path: &str,
    depth: usize,
) -> Result<&'a Map<String, Value>, String> {
    let declarations = value
        .as_object()
        .filter(|m| m.len() <= 64)
        .ok_or_else(|| format!("{path}: expected at most 64 parameter declarations"))?;
    for (key, node) in declarations {
        if key.is_empty() ||
            key.len() > 64 ||
            !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') ||
            node.get("default").is_none()
        {
            return Err(format!("{path}: parameter schema needs named fields with defaults"));
        }
        check_node(node, &format!("{path}.{key}"), depth)?;
    }
    Ok(declarations)
}

fn fields(
    schema: &Value,
    requested: &Value,
    path: &str,
    depth: usize,
) -> Result<Map<String, Value>, String> {
    let declarations = check_fields(schema, path, depth)?;
    let requested =
        requested.as_object().ok_or_else(|| format!("{path}: expected parameter object"))?;
    for key in requested.keys() {
        if !declarations.contains_key(key) {
            return Err(unknown(key, declarations, path));
        }
    }
    declarations
        .iter()
        .map(|(key, declaration)| {
            let path = format!("{path}.{key}");
            let default = &declaration["default"];
            validate_node(declaration, default, &path, depth)?;
            let value =
                validate_node(declaration, requested.get(key).unwrap_or(default), &path, depth)?;
            Ok((key.clone(), value))
        })
        .collect()
}

fn validate_node(node: &Value, value: &Value, path: &str, depth: usize) -> Result<Value, String> {
    if value.is_null() && node["nullable"] == true {
        return Ok(Value::Null);
    }
    let kind = node["type"].as_str().unwrap_or_default();
    match kind {
        "int" => {
            let n = integer(value).ok_or_else(|| format!("{path}: expected int"))?;
            let lo = integer(&node["min"]).ok_or_else(|| format!("{path}: invalid minimum"))?;
            let hi = integer(&node["max"]).ok_or_else(|| format!("{path}: invalid maximum"))?;
            if n < lo || n > hi {
                return Err(format!("{path}: expected {lo} <= value <= {hi}"));
            }
        }
        "number" => {
            let (lo, hi) = numeric_bounds(node, path)?;
            number(value).ok_or_else(|| format!("{path}: expected {kind}"))?;
            if numeric_cmp(value, &node["min"]) == Some(Ordering::Less) ||
                numeric_cmp(value, &node["max"]) == Some(Ordering::Greater)
            {
                return Err(format!("{path}: expected {lo} <= value <= {hi}"));
            }
        }
        "bool" if !value.is_boolean() => return Err(format!("{path}: expected bool")),
        "enum" => {
            let choices =
                node["values"].as_array().ok_or_else(|| format!("{path}: invalid enum"))?;
            if !value.is_string() || !choices.contains(value) {
                return Err(format!("{path}: expected one of {}", Value::Array(choices.clone())));
            }
        }
        "string" | "seed" => {
            if kind == "seed" && value.as_i64().is_some() {
                return Ok(value.clone());
            }
            let max = node["maxLength"].as_u64().unwrap_or(0) as usize;
            let s = value
                .as_str()
                .filter(|s| s.len() <= max)
                .ok_or_else(|| format!("{path}: expected string of at most {max} bytes"))?;
            if !s.bytes().all(|b| (32..=126).contains(&b)) ||
                (node["charset"] == "identifier" &&
                    !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
            {
                return Err(format!("{path}: unsupported characters"));
            }
        }
        "array" | "tuple" => {
            let values = value.as_array().ok_or_else(|| format!("{path}: expected array"))?;
            let mut out = Vec::new();
            if kind == "tuple" {
                let items =
                    node["items"].as_array().ok_or_else(|| format!("{path}: invalid tuple"))?;
                if items.len() != values.len() {
                    return Err(format!("{path}: wrong tuple length"));
                }
                for (i, (item, value)) in items.iter().zip(values).enumerate() {
                    out.push(validate_node(item, value, &format!("{path}[{i}]"), depth + 1)?);
                }
            } else {
                let (lo, hi) = array_bounds(node, path)?;
                if (values.len() as u64) < lo || values.len() as u64 > hi {
                    return Err(format!("{path}: expected {lo}..{hi} items"));
                }
                for (i, value) in values.iter().enumerate() {
                    out.push(validate_node(
                        &node["items"],
                        value,
                        &format!("{path}[{i}]"),
                        depth + 1,
                    )?);
                }
                if node["unique"] == true &&
                    out.iter().enumerate().any(|(i, v)| out[..i].contains(v))
                {
                    return Err(format!("{path}: items must be unique"));
                }
            }
            return Ok(Value::Array(out));
        }
        "object" => return fields(&node["properties"], value, path, depth + 1).map(Value::Object),
        _ => {}
    }
    Ok(value.clone())
}

fn constraints(
    rules: Option<&Value>,
    values: &Map<String, Value>,
    agents: u32,
) -> Result<(), String> {
    let Some(rules) = rules else {
        return Ok(());
    };
    let rules = rules
        .as_array()
        .filter(|r| r.len() <= 64)
        .ok_or("world.params: constraints must be a bounded list")?;
    let get = |rule: &Value, field: &str| rule[field].as_str().and_then(|name| values.get(name));
    for rule in rules {
        let object = rule.as_object().ok_or("world.params: invalid constraint")?;
        let op = rule["op"].as_str().unwrap_or_default();
        let keys: &[&str] = match op {
            "lte" | "lt" | "multiple_of" => &["op", "left", "right"],
            "increasing" => &["op", "param", "first"],
            "agent" => &["op", "param"],
            "requires_agents" => &["op", "param", "equals", "min"],
            "tuple_index_lt" => &["op", "param", "index", "right"],
            "mapnet_graph" => &["op"],
            _ => return Err(format!("world.params: unsupported constraint {op:?}")),
        };
        if object.keys().any(|k| !keys.contains(&k.as_str())) ||
            keys.iter().any(|key| *key != "first" && !object.contains_key(*key))
        {
            return Err(format!("world.params: unsupported constraint shape {op}"));
        }
        for field in ["left", "right", "param"] {
            if object.contains_key(field) && get(rule, field).is_none() {
                return Err("world.params: constraint names an unknown parameter".into());
            }
        }
        if object.get("index").is_some_and(|v| v.as_u64().is_none_or(|n| n > 15)) ||
            object
                .get("min")
                .is_some_and(|v| v.as_u64().is_none_or(|n| !(1..=1000).contains(&n))) ||
            object.get("first").is_some_and(|v| number(v).is_none())
        {
            return Err("world.params: invalid constraint operand".into());
        }
        let ok = match op {
            "lte" | "lt" | "multiple_of" => match (get(rule, "left"), get(rule, "right")) {
                (Some(a), Some(b)) => match op {
                    "lte" => matches!(numeric_cmp(a, b), Some(Ordering::Less | Ordering::Equal)),
                    "lt" => numeric_cmp(a, b) == Some(Ordering::Less),
                    _ => match (integer(a), integer(b)) {
                        (Some(a), Some(b)) => b != 0 && a % b == 0,
                        _ => match (number(a), number(b)) {
                            (Some(a), Some(b)) => b != 0.0 && a % b == 0.0,
                            _ => false,
                        },
                    },
                },
                _ => false,
            },
            "increasing" => get(rule, "param").and_then(Value::as_array).is_some_and(|a| {
                a.iter().all(|v| number(v).is_some()) &&
                    a.windows(2).all(|w| numeric_cmp(&w[0], &w[1]) == Some(Ordering::Less)) &&
                    rule.get("first").is_none_or(|v| {
                        a.first()
                            .is_some_and(|first| numeric_cmp(first, v) == Some(Ordering::Equal))
                    })
            }),
            "agent" => get(rule, "param")
                .and_then(Value::as_str)
                .is_some_and(|s| s.is_empty() || (1..=agents).any(|i| s == format!("agent-{i}"))),
            "requires_agents" => get(rule, "param").is_some_and(|v| {
                v != &rule["equals"] || rule["min"].as_u64().is_some_and(|n| u64::from(agents) >= n)
            }),
            "tuple_index_lt" => get(rule, "param").is_some_and(|v| {
                v.is_null() ||
                    v.as_array().is_some_and(|a| {
                        match (rule["index"].as_u64(), get(rule, "right")) {
                            (Some(index), Some(bound)) if index <= 15 => a.iter().all(|row| {
                                row.get(index as usize)
                                    .is_some_and(|n| numeric_cmp(n, bound) == Some(Ordering::Less))
                            }),
                            _ => false,
                        }
                    })
            }),
            "mapnet_graph" => {
                let nums: Option<Vec<u64>> = ["towns", "regions", "roads", "crossRoads"]
                    .iter()
                    .map(|key| values.get(*key).and_then(Value::as_u64))
                    .collect();
                nums.is_some_and(|v| {
                    let (n, k, total, cross) = (v[0], v[1], v[2], v[3]);
                    if !(2..=10).contains(&k) ||
                        !(20..=200).contains(&n) ||
                        n % k != 0 ||
                        cross > total
                    {
                        return false;
                    }
                    let per = n / k;
                    k - 1 <= cross &&
                        n - k <= total - cross &&
                        (total - cross) / k <= per * (per - 1) / 2 &&
                        cross <= k * (k - 1) / 2 * per * per
                })
            }
            _ => false,
        };
        if !ok {
            return Err(format!("world.params: constraint {op} failed ({rule})"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_parameter_conformance_corpus() {
        let cases: Value =
            serde_json::from_str(include_str!("../../../py/openswarm/tests/params_cases.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let requested: BTreeMap<String, Value> =
                serde_json::from_value(case["requested"].clone()).unwrap();
            let before = requested.clone();
            let agents = case["agents"].as_u64().unwrap() as u32;
            let result = if let Some(world) = case["world"].as_str() {
                validate_world_params(world, &requested, agents)
            } else {
                validate_schema_params(&case["schema"], &requested, agents)
            };
            assert_eq!(
                result.is_ok(),
                case["valid"].as_bool().unwrap(),
                "{}: {result:?}",
                case["name"]
            );
            if let Some(expected) = case.get("effective") {
                assert_eq!(
                    serde_json::to_value(result.unwrap()).unwrap(),
                    *expected,
                    "{}",
                    case["name"]
                );
            }
            assert_eq!(requested, before);
        }
    }

    #[test]
    fn catalog_defaults_are_valid_and_optional_keys_are_display_only() {
        let catalog: Value = serde_json::from_str(CATALOG).unwrap();
        assert_eq!(catalog["worlds"].as_object().unwrap().len(), 17);
        for name in catalog["worlds"].as_object().unwrap().keys() {
            validate_world_params(name, &BTreeMap::new(), 4).unwrap();
            let (budget, _) = world_defaults(name).unwrap();
            assert!(budget.contains_key("actions"), "{name}");
        }
        let requested = BTreeMap::new();
        let effective = validate_world_params("escrow", &requested, 2).unwrap();
        assert_eq!(effective["finality"], "first");
        assert!(requested.is_empty());
        let misspelled = BTreeMap::from([("priceMx".into(), Value::from(20))]);
        let error = validate_world_params("market", &misspelled, 2).unwrap_err();
        assert!(error.contains("did you mean \"priceMax\""), "{error}");
    }
}
