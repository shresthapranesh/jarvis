//! A call's arguments: read from the command line (`jarvis memory search
//! "q" --k 3`) or from JSON (`jarvis call search_memory '{"query": "q"}'`),
//! then bound to the function's parameters as Python's `Signature.bind`
//! binds them — and worded as it words a wrong call, so the usage error a
//! wrong call prints (`usage`) reads as `jarvis.<fn>()` always has.

use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::catalog::{Def, Function, Ty, field_type};

/// The arguments as given.
#[derive(Default, Debug)]
pub struct Call {
    pub positional: Vec<Value>,
    pub keywords: IndexMap<String, Value>,
    /// From the command line: every value a string, converted by its
    /// parameter's type. From JSON: typed already, and checked.
    pub text: bool,
}

/// The arguments bound: every parameter, defaults filled in, then the
/// `**fields` / `**kwargs` past them.
#[derive(Debug, Default)]
pub struct Bound {
    pub args: Map<String, Value>,
    pub rest: Map<String, Value>,
}

impl Bound {
    pub fn value(&self, name: &str) -> &Value {
        self.args.get(name).unwrap_or(&Value::Null)
    }

    pub fn str(&self, name: &str) -> Option<String> {
        self.value(name).as_str().map(String::from)
    }

    pub fn int(&self, name: &str) -> i64 {
        self.value(name).as_i64().unwrap_or_default()
    }

    pub fn float(&self, name: &str) -> f64 {
        self.value(name).as_f64().unwrap_or_default()
    }

    pub fn bool(&self, name: &str) -> bool {
        self.value(name).as_bool().unwrap_or_default()
    }
}

/// Parse the command line after `<category> <verb>`: positionals in
/// order, `--name value` / `--name=value` keywords (`-` and `_` alike), a
/// bool as `--flag` / `--no-flag` / `--flag false`, a list flag repeated or
/// comma-separated, and everything after `--` positional.
pub fn parse_command_line(f: &Function, argv: &[String]) -> Result<Call, String> {
    let mut call = Call { text: true, ..Default::default() };
    let mut rest_positional = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        if !rest_positional && arg == "--" {
            rest_positional = true;
            continue;
        }
        if rest_positional || !arg.starts_with("--") {
            call.positional.push(Value::String(arg.clone()));
            continue;
        }
        let body = &arg[2..];
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n.replace('-', "_"), Some(v.to_string())),
            None => (body.replace('-', "_"), None),
        };
        let param = f.params.iter().find(|p| p.name == name);
        // `--no-flag`.
        if inline.is_none()
            && param.is_none()
            && let Some(p) = name.strip_prefix("no_").and_then(|n| f.params.iter().find(|p| p.name == n && p.ty == Ty::Bool))
        {
            keyword(&mut call, p.name, Value::String("false".into()), false)?;
            continue;
        }
        let is_bool = param.is_some_and(|p| p.ty == Ty::Bool) || field_type(f.name, &name) == Some(Ty::Bool);
        let value = match inline {
            Some(v) => v,
            None if is_bool => match argv.get(i) {
                Some(next) if parse_bool(next).is_some() => {
                    i += 1;
                    next.clone()
                }
                _ => "true".into(),
            },
            None => match argv.get(i) {
                Some(next) => {
                    i += 1;
                    next.clone()
                }
                None => return Err(format!("--{} needs a value", name.replace('_', "-"))),
            },
        };
        let list = param.is_some_and(|p| matches!(p.ty, Ty::OptList | Ty::List));
        keyword(&mut call, &name, Value::String(value), list)?;
    }
    // A required list takes every positional argument.
    if f.params.first().is_some_and(|p| p.ty == Ty::List) && !call.positional.is_empty() {
        call.positional = vec![Value::Array(std::mem::take(&mut call.positional))];
    }
    Ok(call)
}

fn keyword(call: &mut Call, name: &str, value: Value, list: bool) -> Result<(), String> {
    match call.keywords.get_mut(name) {
        Some(Value::Array(items)) if list => items.push(value),
        Some(_) => return Err(format!("multiple values for argument '{name}'")),
        None if list => {
            call.keywords.insert(name.into(), Value::Array(vec![value]));
        }
        None => {
            call.keywords.insert(name.into(), value);
        }
    }
    Ok(())
}

/// `jarvis call <fn> [json …]`: each JSON object adds keyword arguments,
/// each array positional ones.
pub fn parse_json(args: &[String]) -> Result<Call, String> {
    let mut call = Call::default();
    for raw in args {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => {
                for (k, v) in map {
                    if call.keywords.insert(k.clone(), v).is_some() {
                        return Err(format!("multiple values for argument '{k}'"));
                    }
                }
            }
            Ok(Value::Array(items)) => call.positional.extend(items),
            Ok(_) => return Err(format!("expected a JSON object of keyword arguments, got {raw}")),
            Err(e) => return Err(format!("the arguments are not valid JSON ({e}): {raw}")),
        }
    }
    Ok(call)
}

/// The arguments as given, by name — what an approval request shows
/// (`bind_partial`'s arguments; past the parameters, the keywords alone).
pub fn shown(f: &Function, call: &Call) -> Map<String, Value> {
    let mut out = Map::new();
    if call.positional.len() <= f.params.len() {
        for (p, v) in f.params.iter().zip(&call.positional) {
            out.insert(p.name.into(), v.clone());
        }
    }
    for (k, v) in &call.keywords {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Bind `call` to `f`'s parameters. The problem, worded as Python words it.
pub fn bind(f: &Function, call: &Call) -> Result<Bound, String> {
    // A misspelt keyword is named first, as Python names it — `bind` would
    // report the required argument it left missing instead.
    if f.rest.is_none() {
        let unknown: Vec<String> = call
            .keywords
            .keys()
            .filter(|k| !f.params.iter().any(|p| p.name == k.as_str()))
            .map(|k| crate::pyjson::repr_str(k))
            .collect();
        match unknown.len() {
            0 => {}
            1 => return Err(format!("got an unexpected keyword argument {}", unknown[0])),
            _ => return Err(format!("got unexpected keyword arguments {}", unknown.join(", "))),
        }
    }
    if call.positional.len() > f.params.len() {
        return Err("too many positional arguments".into());
    }
    let mut bound = Bound { args: Map::new(), rest: Map::new() };
    for (i, p) in f.params.iter().enumerate() {
        let given = match (call.positional.get(i), call.keywords.get(p.name)) {
            (Some(_), Some(_)) => return Err(format!("multiple values for argument '{}'", p.name)),
            (Some(v), None) | (None, Some(v)) => Some(v),
            (None, None) => None,
        };
        let value = match (given, p.default) {
            (Some(v), _) => convert(p.name, p.ty, v, call.text)?,
            (None, Def::Required) => return Err(format!("missing a required argument: '{}'", p.name)),
            (None, d) => d.value(),
        };
        bound.args.insert(p.name.into(), value);
    }
    for (k, v) in &call.keywords {
        if f.params.iter().any(|p| p.name == k.as_str()) {
            continue;
        }
        let value = match field_type(f.name, k) {
            Some(ty) => convert(k, ty, v, call.text)?,
            None if call.text => match v.as_str() {
                // An untyped keyword (an MCP tool's): JSON when it reads as
                // JSON (`5`, `true`, `[1, 2]`), else the text.
                Some(s) => serde_json::from_str(s).unwrap_or_else(|_| v.clone()),
                None => v.clone(),
            },
            None => v.clone(),
        };
        bound.rest.insert(k.clone(), value);
    }
    Ok(bound)
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// One argument, as its parameter's type: from text, converted; from JSON,
/// checked (a dict for `str | dict` becomes its JSON, a list for
/// `str | list[str]` a shell-quoted command line).
fn convert(name: &str, ty: Ty, value: &Value, text: bool) -> Result<Value, String> {
    let wrong = |want: &str| {
        let got = match value {
            Value::String(s) => crate::pyjson::repr_str(s),
            other => crate::pyjson::py_type(other).to_string(),
        };
        Err(format!("argument '{name}' must be {want}, got {got}"))
    };
    if value.is_null() {
        return if ty.nullable() { Ok(Value::Null) } else { wrong(ty.python()) };
    }
    if text {
        let s = match value {
            Value::String(s) => s.as_str(),
            // URLs may hold commas: a required list's items are taken whole.
            Value::Array(items) if ty == Ty::List => return Ok(Value::Array(items.clone())),
            // A repeated list flag.
            Value::Array(items) if ty == Ty::OptList => {
                let mut out = vec![];
                for item in items {
                    out.extend(list_items(item.as_str().unwrap_or_default()).map_err(|_| format!("argument '{name}' must be a list of strings"))?);
                }
                return Ok(Value::Array(out));
            }
            _ => return wrong(ty.python()),
        };
        return match ty {
            Ty::Str | Ty::OptStr | Ty::StrOrDict | Ty::StrOrList => Ok(Value::String(s.into())),
            Ty::Int | Ty::OptInt => s.trim().parse::<i64>().map(Value::from).or_else(|_| wrong("an integer")),
            Ty::Float => s.trim().parse::<f64>().map(Value::from).or_else(|_| wrong("a number")),
            Ty::Bool => parse_bool(s).map(Value::Bool).map_or_else(|| wrong("true or false"), Ok),
            Ty::OptList => list_items(s).map(Value::Array).or_else(|_| wrong("a list of strings")),
            Ty::List if !s.trim_start().starts_with('[') => Ok(Value::Array(vec![Value::String(s.into())])),
            Ty::List => list_items(s).map(Value::Array).or_else(|_| wrong("a list of strings")),
            Ty::OptDict => match serde_json::from_str::<Value>(s) {
                Ok(v @ Value::Object(_)) => Ok(v),
                _ => wrong("a JSON object"),
            },
        };
    }
    match (ty, value) {
        (Ty::Str | Ty::OptStr, Value::String(_)) => Ok(value.clone()),
        (Ty::Int | Ty::OptInt, Value::Number(n)) if n.is_i64() => Ok(value.clone()),
        (Ty::Int | Ty::OptInt, _) => wrong("an integer"),
        (Ty::Float, Value::Number(_)) => Ok(value.clone()),
        (Ty::Float, _) => wrong("a number"),
        (Ty::Bool, Value::Bool(_)) => Ok(value.clone()),
        (Ty::Bool, Value::Number(n)) if n.as_i64().is_some_and(|n| n == 0 || n == 1) => Ok(Value::Bool(n.as_i64() == Some(1))),
        (Ty::Bool, _) => wrong("true or false"),
        (Ty::StrOrDict, Value::String(_)) => Ok(value.clone()),
        (Ty::StrOrDict, Value::Object(_)) => Ok(Value::String(crate::pyjson::dumps(value))),
        (Ty::OptList | Ty::List, Value::Array(items)) if items.iter().all(Value::is_string) => Ok(value.clone()),
        // `read_many("https://…")`: one string is a list of one.
        (Ty::List, Value::String(_)) => Ok(Value::Array(vec![value.clone()])),
        (Ty::OptList | Ty::List, _) => wrong("a list of strings"),
        (Ty::StrOrList, Value::String(_)) => Ok(value.clone()),
        (Ty::StrOrList, Value::Array(items)) => {
            let words: Vec<String> = items.iter().map(|a| shell_quote(&crate::pyjson::py_str(a))).collect();
            Ok(Value::String(words.join(" ")))
        }
        (Ty::OptDict, Value::Object(_)) => Ok(value.clone()),
        (Ty::OptDict, _) => wrong("a JSON object"),
        _ => wrong(ty.python()),
    }
}

/// A list flag's text: a JSON array, or comma-separated.
fn list_items(s: &str) -> Result<Vec<Value>, ()> {
    if s.trim_start().starts_with('[') {
        return match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(items)) if items.iter().all(Value::is_string) => Ok(items),
            _ => Err(()),
        };
    }
    Ok(s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|p| Value::String(p.into())).collect())
}

/// `shlex.quote`.
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// A wrong call's error, worded so it can be fixed in one step: what was
/// wrong, the real signature (and the command line), and the head of the
/// docstring `help` shows.
pub fn usage(f: &Function, problem: &str) -> String {
    let mut lines = vec![
        format!("jarvis.{}(): {problem}", f.name),
        format!("Usage: {}", f.signature()),
        format!("       {}", f.command()),
    ];
    lines.extend(f.head().into_iter().map(|l| format!("    {}", l.trim())));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::catalog::by_name;
    use super::*;
    use serde_json::json;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_command_line_binds_by_type() {
        let f = by_name("search_memory").unwrap();
        let call = parse_command_line(f, &argv(&["green tea", "--k", "3", "--include-archived"])).unwrap();
        let b = bind(f, &call).unwrap();
        assert_eq!(Value::Object(b.args), json!({"query": "green tea", "k": 3, "include_archived": true}));

        let f = by_name("create_task").unwrap();
        let call =
            parse_command_line(f, &argv(&["T", "B", "--depends-on", "a,b", "--depends-on=c", "--no-start", "--priority=2"])).unwrap();
        let b = bind(f, &call).unwrap();
        assert_eq!(b.value("depends_on"), &json!(["a", "b", "c"]));
        assert_eq!((b.bool("start"), b.int("priority"), b.bool("decompose")), (false, 2, false));

        let f = by_name("update_automation").unwrap();
        let call = parse_command_line(f, &argv(&["a1", "--enabled", "false", "--schedule", "0 9 * * *"])).unwrap();
        let b = bind(f, &call).unwrap();
        assert_eq!(Value::Object(b.rest), json!({"enabled": false, "schedule": "0 9 * * *"}));

        let f = by_name("start_job").unwrap();
        let call = parse_command_line(f, &argv(&["--name", "x", "--", "--not-a-flag"])).unwrap();
        assert_eq!(bind(f, &call).unwrap().str("command").unwrap(), "--not-a-flag");
    }

    #[test]
    fn a_wrong_call_is_worded_as_python_words_it() {
        let f = by_name("read_artifact").unwrap();
        let wrong = |call: Call| bind(f, &call).unwrap_err();
        let kw = |pairs: &[(&str, Value)]| Call {
            keywords: pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            ..Default::default()
        };
        assert_eq!(wrong(kw(&[("artifact", json!("a1"))])), "got an unexpected keyword argument 'artifact'");
        assert_eq!(wrong(kw(&[("a", json!(1)), ("b", json!(2))])), "got unexpected keyword arguments 'a', 'b'");
        assert_eq!(wrong(Call::default()), "missing a required argument: 'artifact_id'");
        let three = Call { positional: vec![json!("a"), json!(1), json!(2)], ..Default::default() };
        assert_eq!(wrong(three), "too many positional arguments");
        let twice = Call { positional: vec![json!("a")], keywords: [("artifact_id".to_string(), json!("b"))].into_iter().collect(), ..Default::default() };
        assert_eq!(wrong(twice), "multiple values for argument 'artifact_id'");
        assert_eq!(wrong(kw(&[("artifact_id", json!("a")), ("version", json!("two"))])), "argument 'version' must be an integer, got 'two'");

        let text = usage(f, "missing a required argument: 'artifact_id'");
        assert_eq!(
            text,
            "jarvis.read_artifact(): missing a required argument: 'artifact_id'\n\
             Usage: jarvis.read_artifact(artifact_id: str, version: int | None = None) -> str\n       \
             jarvis artifacts read ARTIFACT_ID [--version VERSION]\n    \
             Markdown content of an artifact — latest, or a specific version."
        );
    }

    #[test]
    fn json_arguments_are_checked_and_shaped() {
        let f = by_name("start_job").unwrap();
        let call = parse_json(&argv(&[r#"{"command": ["sh", "-c", "echo 'hi there'"]}"#])).unwrap();
        assert_eq!(bind(f, &call).unwrap().str("command").unwrap(), r#"sh -c 'echo '"'"'hi there'"'"''"#);
        let f = by_name("create_workflow").unwrap();
        let call = parse_json(&argv(&[r#"["w"]"#, r#"{"definition": {"nodes": [], "edges": []}}"#])).unwrap();
        assert_eq!(bind(f, &call).unwrap().str("definition").unwrap(), r#"{"nodes": [], "edges": []}"#);
        let f = by_name("search_memory").unwrap();
        let call = parse_json(&argv(&[r#"{"query": "q", "k": "3"}"#])).unwrap();
        assert_eq!(bind(f, &call).unwrap_err(), "argument 'k' must be an integer, got '3'");
    }

    #[test]
    fn the_docstring_head_is_two_lines_of_its_first_paragraph() {
        let f = by_name("list_conversations").unwrap();
        assert_eq!(f.head(), ["The other conversations in this project, most recently active first."]);
        let f = by_name("search_conversations").unwrap();
        assert_eq!(f.head().len(), 1);
        let f = by_name("project_memory").unwrap();
        assert_eq!(f.head().len(), 1);
        let f = by_name("create_automation").unwrap();
        assert_eq!(f.head().len(), 1);
    }
}
