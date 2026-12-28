//! The ferry/2 wire shape, as Ferry's src/datasets.mjs defines it. A request object becomes the iRequest DataSet:
//! scalars go in the single Request row, nested objects become "Parent__Child" tables, and arrays become
//! collection tables listed in CollectionTables. Results come back the same way and are rebuilt as objects.

use crate::error::{Fault, ToolError};
use crate::json::{self, Object, Value};

const PLUGIN_ROUTED: [&str; 6] = ["plugin.call", "stat", "read", "list", "updateMetadata", "delete"];

fn invalid(message: impl Into<String>) -> Fault {
    Fault::Tool(ToolError::new("INVALID_REQUEST", message))
}

fn response(message: impl Into<String>) -> Fault {
    Fault::Tool(ToolError::new("FERRY_RESPONSE", message))
}

pub fn request(operation: &str, args: &Object) -> Result<Object, Fault> {
    let request = if PLUGIN_ROUTED.contains(&operation) {
        let mut request = Object::new();
        request.insert("plugin", args.get("plugin").cloned().unwrap_or(Value::Null));
        if let Some(plugin_operation) = args.get("pluginOperation").filter(|v| !v.is_null()) {
            request.insert("pluginOperation", plugin_operation.clone());
        }
        match args.get("arguments") {
            Some(Value::Object(arguments)) => {
                for (name, value) in arguments.iter() {
                    if name.eq_ignore_ascii_case("plugin") || name.eq_ignore_ascii_case("pluginOperation") {
                        return Err(invalid(format!("Reserved provider routing field: {name}")));
                    }
                    request.insert(name.as_str(), value.clone());
                }
            }
            None | Some(Value::Null) => {}
            Some(_) => return Err(invalid("Provider arguments must be an object.")),
        }
        request
    } else {
        args.clone()
    };
    let mut dataset = Object::new();
    let mut collections = Vec::new();
    add(&mut dataset, &mut collections, &request, "Request")?;
    if !collections.is_empty() {
        dataset.insert("CollectionTables", Value::Array(collections));
    }
    Ok(dataset)
}

fn add(dataset: &mut Object, collections: &mut Vec<Value>, value: &Object, path: &str) -> Result<(), Fault> {
    let mut row = Object::new();
    for (name, item) in value.iter() {
        let normalized = pascal(field(name)?);
        let child_path = if path == "Request" { normalized.clone() } else { format!("{path}__{normalized}") };
        if child_path == "CollectionTables" {
            return Err(invalid("CollectionTables is reserved transport metadata."));
        }
        match item {
            Value::Array(array) => {
                collections.push(json::obj([("Path", Value::str(&child_path))]));
                let mut rows = Vec::new();
                for entry in array {
                    rows.push(match entry {
                        Value::Object(record) => Value::Object(record_row(record)?),
                        other => json::obj([("Value", scalar(Some(other))?)]),
                    });
                }
                unique(dataset, &child_path, Value::Array(rows))?;
            }
            Value::Object(child) => add(dataset, collections, child, &child_path)?,
            other => unique(&mut row, &normalized, scalar(Some(other))?)?,
        }
    }
    unique(dataset, path, Value::Array(vec![Value::Object(row)]))
}

fn record_row(entry: &Object) -> Result<Object, Fault> {
    let mut record = Object::new();
    for (key, cell) in entry.iter() {
        unique(&mut record, &pascal(field(key)?), scalar(Some(cell))?)?;
    }
    Ok(record)
}

/// Rebuilds the result object from oData, the way src/datasets.mjs resultDataSet does.
pub fn result(operation: &str, data: Option<&Object>, next_cursor: &str, error_data: Option<&Object>) -> Result<Object, Fault> {
    let empty = Object::new();
    let data = data.unwrap_or(&empty);
    let error_data = error_data.unwrap_or(&empty);
    let result_rows = rows(data, "Result")?;
    if result_rows.len() > 1 {
        return Err(response("Multiple singular result records."));
    }
    let mut value = if result_rows.len() == 1 { data_row(result_rows[0])? } else { Object::new() };
    if operation == "list" {
        let files = rows(data, "Files")?.into_iter().map(|r| data_row(r).map(Value::Object)).collect::<Result<Vec<_>, _>>()?;
        value.insert("files", Value::Array(files));
        value.insert("nextCursor", if next_cursor.is_empty() { Value::Null } else { Value::str(next_cursor) });
    } else if operation == "stat" || operation == "updateMetadata" {
        let files = rows(data, "Files")?;
        if files.len() > 1 {
            return Err(response("Stat returned multiple file records."));
        }
        if files.len() == 1 {
            value.insert("file", Value::Object(data_row(files[0])?));
        }
    } else if data.contains_key("Plugins") {
        let mut plugins = Object::new();
        for row in rows(data, "Plugins")? {
            let mut plugin = data_row(row)?;
            let id = match plugin.get("pluginId").and_then(Value::as_str) {
                Some(id) if !id.is_empty() && !plugins.contains_key(id) => id.to_string(),
                _ => return Err(response("Invalid native plugin identity.")),
            };
            plugin.remove("pluginId");
            let described = descriptor(data, plugin, Some(&id))?;
            plugins.insert(id, Value::Object(described));
        }
        for (table, rows) in data.iter() {
            if table == "Plugins" {
                continue;
            }
            if let Value::Array(list) = rows {
                for row in list.iter().filter_map(Value::as_object) {
                    if row.contains_key("PluginId") && row.get("PluginId").and_then(Value::as_str).is_none_or(|owner| !plugins.contains_key(owner)) {
                        return Err(response(format!("Orphan native descriptor row: {table}")));
                    }
                }
            }
        }
        value.insert("plugins", Value::Object(plugins));
        let errors = rows(error_data, "DiscoveryErrors")?.into_iter().map(|r| data_row(r).map(Value::Object)).collect::<Result<Vec<_>, _>>()?;
        value.insert("errors", Value::Array(errors));
    } else if value.contains_key("contractVersion") && data.contains_key("Operations") {
        value = descriptor(data, value, None)?;
    } else {
        for (name, table) in data.iter() {
            if name == "Result" {
                continue;
            }
            let Value::Array(list) = table else { return Err(response(format!("Invalid {name} dataset table."))) };
            let mut items = Vec::new();
            for row in list {
                items.push(match row {
                    Value::Object(r) if r.len() == 1 && r.contains_key("Value") => r.get("Value").cloned().unwrap_or(Value::Null),
                    Value::Object(r) => Value::Object(data_row(r)?),
                    _ => return Err(response("Invalid native dataset row.")),
                });
            }
            let path: Vec<&str> = name.split("__").collect();
            assign(&mut value, &path, Value::Array(items))?;
        }
        if !next_cursor.is_empty() || value.contains_key("pageComplete") || operation == "upload.cleanup.scan" {
            value.insert("nextCursor", if next_cursor.is_empty() { Value::Null } else { Value::str(next_cursor) });
        }
    }
    restore_typed_values(&mut value)?;
    Ok(value)
}

// DataSet cells have one type per column, so providers send typed values as a discriminator plus one column per
// type. They are rebuilt as the SDK does: metadataOutcomes[].observedValue and differences[].expected/actual.
fn restore_typed_values(value: &mut Object) -> Result<(), Fault> {
    if let Some(Value::Array(outcomes)) = value.get_mut("metadataOutcomes") {
        for outcome in outcomes.iter_mut().filter_map(Value::as_object_mut) {
            if outcome.get("valueType").is_none_or(Value::is_null) {
                continue;
            }
            let kind = outcome.get("valueType").and_then(Value::as_str).map(str::to_string);
            let kind = match kind.as_deref() {
                Some(k @ ("null" | "string" | "boolean" | "number")) => k.to_string(),
                _ => return Err(response("Invalid metadata outcome value type.")),
            };
            let observed = if kind == "null" { None } else { outcome.get(&format!("{kind}Value")).filter(|v| !v.is_null()).cloned() };
            if kind != "null" && !is_kind(observed.as_ref(), &kind) {
                return Err(response("Metadata outcome scalar discriminator mismatch."));
            }
            outcome.insert("observedValue", observed.unwrap_or(Value::Null));
        }
    }
    restore_differences(value)
}

fn restore_differences(current: &mut Object) -> Result<(), Fault> {
    if let Some(Value::Array(differences)) = current.get_mut("differences") {
        for difference in differences.iter_mut().filter_map(Value::as_object_mut) {
            for name in ["expected", "actual"] {
                let type_key = format!("{name}ValueType");
                if difference.get(&type_key).is_none_or(Value::is_null) {
                    continue;
                }
                let kind = match difference.get(&type_key).and_then(Value::as_str) {
                    Some(k @ ("null" | "string" | "boolean" | "number" | "json")) => k.to_string(),
                    _ => return Err(response("Invalid difference value type.")),
                };
                let cell = if kind == "null" {
                    None
                } else {
                    difference.get(&format!("{name}{}Value", pascal(kind.clone()))).filter(|v| !v.is_null()).cloned()
                };
                if kind != "null" && !is_kind(cell.as_ref(), if kind == "json" { "string" } else { &kind }) {
                    return Err(response("Difference scalar discriminator mismatch."));
                }
                let restored = if kind == "json" {
                    let text = cell.as_ref().and_then(Value::as_str).unwrap_or_default();
                    json::parse(text).map_err(|_| response("Difference JSON value is not valid JSON."))?
                } else {
                    cell.unwrap_or(Value::Null)
                };
                difference.insert(name, restored);
            }
        }
    }
    let keys: Vec<String> = current.iter().filter(|(_, v)| matches!(v, Value::Object(_))).map(|(k, _)| k.clone()).collect();
    for key in keys {
        if let Some(Value::Object(child)) = current.get_mut(&key) {
            restore_differences(child)?;
        }
    }
    Ok(())
}

fn is_kind(node: Option<&Value>, kind: &str) -> bool {
    matches!(
        (node, kind),
        (Some(Value::String(_)), "string") | (Some(Value::Number(_)), "number") | (Some(Value::Bool(_)), "boolean")
    )
}

// Every table whose rows carry PluginId belongs to that provider's descriptor.
fn descriptor(data: &Object, mut root: Object, plugin_id: Option<&str>) -> Result<Object, Fault> {
    let selected = |table: &str| -> Result<Vec<&Object>, Fault> {
        Ok(rows(data, table)?
            .into_iter()
            .filter(|r| plugin_id.is_none() || r.get("PluginId").and_then(Value::as_str) == plugin_id)
            .collect())
    };
    let without_plugin = |row: &Object| -> Result<Value, Fault> {
        let mut result = data_row(row)?;
        result.remove("pluginId");
        Ok(Value::Object(result))
    };
    let mut operations = Vec::new();
    for row in selected("Operations")? {
        match row.get("Value").and_then(Value::as_str) {
            Some(op) => operations.push(Value::str(op)),
            None => return Err(response("Invalid operation name.")),
        }
    }
    root.insert("operations", Value::Array(operations));
    // Present even when empty, as in the SDK.
    root.insert("locationFields", Value::Array(Vec::new()));
    root.insert("metadataFields", Value::Array(Vec::new()));
    let effects = selected("OperationEffects")?.into_iter().map(without_plugin).collect::<Result<Vec<_>, _>>()?;
    root.insert("operationEffects", Value::Array(effects));
    let mut enums = match root.get("enums") {
        Some(Value::Object(o)) => o.clone(),
        _ => Object::new(),
    };
    let mut capabilities = match root.get("capabilities") {
        Some(Value::Object(o)) => o.clone(),
        _ => Object::new(),
    };
    for (table, destination) in [("EnumValues", &mut enums), ("CapabilityValues", &mut capabilities)] {
        for row in selected(table)? {
            let name = field(row.get("Field").and_then(Value::as_str).unwrap_or(""))?.to_string();
            let cell = scalar(row.get("Value"))?;
            match destination.get_mut(&name) {
                Some(Value::Array(list)) => list.push(cell),
                _ => destination.insert(name, Value::Array(vec![cell])),
            }
        }
    }
    root.insert("enums", Value::Object(enums));
    root.insert("capabilities", Value::Object(capabilities));
    for (name, table) in data.iter() {
        if matches!(name.as_str(), "Plugins" | "Operations" | "OperationEffects" | "EnumValues" | "CapabilityValues" | "Result") {
            continue;
        }
        if let Value::Array(list) = table
            && list.iter().filter_map(Value::as_object).any(|r| r.contains_key("PluginId"))
        {
            let rows = selected(name)?.into_iter().map(without_plugin).collect::<Result<Vec<_>, _>>()?;
            root.insert(camel(name.clone()), Value::Array(rows));
        }
    }
    Ok(root)
}

pub fn data_row(row: &Object) -> Result<Object, Fault> {
    let mut value = Object::new();
    for (column, cell) in row.iter() {
        let path: Vec<&str> = column.split("__").collect();
        assign(&mut value, &path, scalar(Some(cell))?)?;
    }
    Ok(value)
}

// The deepest native field path that is expanded. A reply nested more than 64 levels is refused at the tool boundary
// anyway (tools::MAX_REPLY_DEPTH), so this only keeps a hostile name from exhausting the stack. 1.0.1 expanded 1,001
// levels and then refused the reply; at 5,000 its process ended with a stack overflow.
const MAX_PATH: usize = 1000;

fn assign(target: &mut Object, path: &[&str], value: Value) -> Result<(), Fault> {
    if path.len() > MAX_PATH {
        return Err(Fault::Other("A native field path is nested too deeply.".to_string()));
    }
    let mut current = target;
    for part in &path[..path.len() - 1] {
        let name = camel(field(part)?.to_string());
        let is_object = matches!(current.get(&name), Some(Value::Object(_)));
        if !is_object {
            if current.contains_key(&name) {
                return Err(response(format!("Conflicting native field path: {name}")));
            }
            current.insert(name.clone(), Value::Object(Object::new()));
        }
        current = current.get_mut(&name).and_then(Value::as_object_mut).expect("just ensured");
    }
    unique(current, &camel(field(path[path.len() - 1])?.to_string()), value)
}

fn rows<'a>(dataset: &'a Object, name: &str) -> Result<Vec<&'a Object>, Fault> {
    match dataset.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(table)) => table
            .iter()
            .map(|row| row.as_object().ok_or_else(|| response(format!("Invalid {name} dataset row."))))
            .collect(),
        Some(_) => Err(response(format!("Invalid {name} dataset table."))),
    }
}

fn scalar(cell: Option<&Value>) -> Result<Value, Fault> {
    match cell {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v @ (Value::String(_) | Value::Number(_) | Value::Bool(_))) => Ok(v.clone()),
        Some(_) => Err(invalid("Ferry DataSet cells must be strings, numbers, booleans or null.")),
    }
}

fn field(name: &str) -> Result<&str, Fault> {
    if name.is_empty() || name.contains("__") || matches!(name, "__proto__" | "prototype" | "constructor") {
        return Err(invalid(format!("Invalid native dataset field name: '{name}'.")));
    }
    Ok(name)
}

fn unique(target: &mut Object, name: &str, value: Value) -> Result<(), Fault> {
    if target.contains_key(name) {
        return Err(invalid(format!("Duplicate native field or table: {name}")));
    }
    target.insert(name, value);
    Ok(())
}

/// char.ToUpperInvariant on the first UTF-16 unit: a one-to-one mapping in the Basic Multilingual Plane, else unchanged.
fn map_first(value: String, upper: bool) -> String {
    let mut chars = value.chars();
    let Some(first) = chars.next() else { return value };
    if (first as u32) > 0xFFFF {
        return value;
    }
    let mapped: Vec<char> = if upper { first.to_uppercase().collect() } else { first.to_lowercase().collect() };
    let first = if mapped.len() == 1 && (mapped[0] as u32) <= 0xFFFF { mapped[0] } else { first };
    let mut out = String::with_capacity(value.len());
    out.push(first);
    out.push_str(chars.as_str());
    out
}

pub fn pascal(value: impl Into<String>) -> String {
    map_first(value.into(), true)
}

pub fn camel(value: impl Into<String>) -> String {
    map_first(value.into(), false)
}
