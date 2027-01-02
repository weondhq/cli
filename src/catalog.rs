//! Commands that are described in `operations.json`. The MCP server uses the same file, so both can do the same things.

use crate::commands::workspaces::resolve_workspace;
use crate::commands::{Context, resolve_project};
use crate::http::{ApiFailure, graphql_request, rest_request};
use crate::sanitize::sanitize_terminal_text;
use crate::ui;
use anyhow::{Context as _, Result, bail};
use clap::builder::{BoolishValueParser, PossibleValuesParser};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::sync::OnceLock;

const PATH_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Catalog {
    pub groups: BTreeMap<String, String>,
    pub operations: Vec<Operation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub about: String,
    pub kind: Kind,
    request: Request,
    params: Vec<Param>,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    columns: Vec<String>,
    /// Parts of the request body that are always the same.
    #[serde(default)]
    fixed: Option<Value>,
    #[serde(default)]
    fixed_query: BTreeMap<String, String>,
    /// Name of the project parameter whose workspace the request needs.
    #[serde(default)]
    workspace_of: Option<String>,
    #[serde(default)]
    shows_secret: bool,
    /// Access tokens cannot do this, only a signed in person can.
    #[serde(default)]
    pub personal: bool,
    /// Field that is printed as it is, for example the content of a file.
    #[serde(default)]
    raw: Option<String>,
    /// The keys of the answer are names the user chose, so they are printed as they are.
    #[serde(default)]
    verbatim: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Read,
    Change,
    Delete,
}

#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    graphql: String,
}

#[derive(Debug, Deserialize)]
struct Lookup {
    path: String,
    answer: String,
}

#[derive(Debug, Deserialize)]
struct Param {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "in")]
    place: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    explicit: bool,
    #[serde(default)]
    positional: bool,
    #[serde(default, rename = "enum")]
    choices: Vec<String>,
    #[serde(default)]
    default: Option<Value>,
    #[serde(default)]
    lookup: Option<Lookup>,
    /// Never repeated on the screen.
    #[serde(default)]
    secret: bool,
    about: String,
}

impl Param {
    fn key(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.name)
    }

    /// Part of the `input` object of an update, but not the id of what is updated.
    fn is_setting(&self) -> bool {
        !self.positional && self.key().starts_with("input.")
    }

    fn flag(&self) -> String {
        let mut out = String::new();
        for ch in self.name.chars() {
            if ch.is_ascii_uppercase() {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        }
        out
    }
}

pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("operations.json")).expect("operations.json is valid")
    })
}

/// Adds every operation to the command tree, next to the commands that are written by hand.
pub fn extend(mut root: Command) -> Command {
    let catalog = catalog();
    for (group, about) in &catalog.groups {
        let commands: Vec<Command> = catalog
            .operations
            .iter()
            .filter(|op| op.id.split_once(' ').is_some_and(|(g, _)| g == group))
            .map(command_of)
            .collect();
        if root.find_subcommand(group).is_some() {
            root = root.mut_subcommand(group, |existing| existing.subcommands(commands));
        } else {
            root = root.subcommand(
                Command::new(group.clone())
                    .about(about.clone())
                    .subcommand_required(true)
                    .arg_required_else_help(true)
                    .subcommands(commands),
            );
        }
    }
    root
}

fn command_of(op: &'static Operation) -> Command {
    let name = op.id.split_once(' ').map_or(op.id.as_str(), |(_, n)| n);
    let mut command = Command::new(name).about(op.about.as_str());
    for param in &op.params {
        let mut arg = Arg::new(param.name.as_str()).help(help_of(param));
        if param.positional {
            arg = arg.required(true);
        } else {
            arg = arg.long(param.flag());
            // Projects and workspaces fall back to the linked folder and the saved default.
            let resolved = matches!(param.kind.as_str(), "project" | "workspace");
            arg = arg.required(param.required && (param.explicit || !resolved));
            match param.kind.as_str() {
                "project" => arg = arg.short('p'),
                "workspace" => arg = arg.short('w'),
                _ => {}
            }
        }
        arg = match param.kind.as_str() {
            "integer" => arg
                .value_parser(value_parser!(i64))
                .allow_negative_numbers(true),
            "number" => arg
                .value_parser(value_parser!(f64))
                .allow_negative_numbers(true),
            "boolean" => arg
                .value_parser(BoolishValueParser::new())
                .num_args(0..=1)
                .default_missing_value("true"),
            "integers" => arg
                .value_parser(value_parser!(i64))
                .value_delimiter(',')
                .action(ArgAction::Append),
            "strings" => {
                let arg = arg.value_delimiter(',').action(ArgAction::Append);
                if param.choices.is_empty() {
                    arg
                } else {
                    arg.value_parser(PossibleValuesParser::new(param.choices.iter().cloned()))
                }
            }
            _ if !param.choices.is_empty() => {
                arg.value_parser(PossibleValuesParser::new(param.choices.iter().cloned()))
            }
            _ => arg,
        };
        arg = arg.value_name(match param.kind.as_str() {
            "boolean" => "true|false".to_string(),
            "json" if !param.positional => "JSON".to_string(),
            "time" => "TIME".to_string(),
            _ => param.flag().replace('-', "_").to_uppercase(),
        });
        command = command.arg(arg);
    }
    if op.kind == Kind::Delete {
        command = command.arg(
            Arg::new("yes")
                .long("yes")
                .short('y')
                .action(ArgAction::SetTrue)
                .help("Do not ask for confirmation"),
        );
    }
    command
}

fn help_of(param: &Param) -> String {
    let mut help = param.about.replace(
        "The CLI falls back to the linked folder.",
        "Defaults to the linked folder.",
    );
    match &param.default {
        Some(Value::String(s)) => help.push_str(&format!(" [default: {s}]")),
        Some(other) => help.push_str(&format!(" [default: {other}]")),
        None => {}
    }
    help
}

/// The operation behind the parsed arguments, if they belong to the catalog.
pub fn find(matches: &ArgMatches) -> Option<(&'static Operation, &ArgMatches)> {
    let (group, inner) = matches.subcommand()?;
    let (name, own) = inner.subcommand()?;
    let id = format!("{group} {name}");
    catalog()
        .operations
        .iter()
        .find(|op| op.id == id)
        .map(|op| (op, own))
}

/// `-` reads standard input and `@file` reads a file, so secrets stay out of the shell history.
fn read_text(raw: &str) -> Result<String> {
    if raw == "-" {
        let mut text = String::new();
        std::io::stdin()
            .take(MAX_FILE_BYTES)
            .read_to_string(&mut text)
            .context("failed to read standard input")?;
        return Ok(text.trim_end_matches(['\r', '\n']).to_string());
    }
    Ok(raw.to_string())
}

fn read_file(raw: &str) -> Result<Option<String>> {
    let Some(path) = raw.strip_prefix('@') else {
        return Ok(None);
    };
    let file = std::fs::File::open(path)
        .with_context(|| format!("cannot open '{}'", sanitize_terminal_text(path)))?;
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("cannot read '{}'", sanitize_terminal_text(path)))?;
    if text.len() as u64 > MAX_FILE_BYTES {
        bail!("'{}' is larger than 2 MB", sanitize_terminal_text(path));
    }
    Ok(Some(text))
}

fn parse_json(param: &Param, raw: &str) -> Result<Value> {
    let text = match read_file(raw)? {
        Some(text) => text,
        None => read_text(raw)?,
    };
    match serde_json::from_str(&text) {
        Ok(value) => Ok(value),
        // `wec config set shop greeting hello` means the text "hello".
        Err(_) if param.positional && !text.trim_start().starts_with(['{', '[', '"']) => {
            Ok(Value::String(text))
        }
        Err(err) => bail!("--{} is not valid JSON: {err}", param.flag()),
    }
}

fn given(param: &Param, matches: &ArgMatches) -> Result<Option<Value>> {
    let name = param.name.as_str();
    let value = match param.kind.as_str() {
        "integer" => matches.get_one::<i64>(name).map(|v| json!(v)),
        "number" => matches.get_one::<f64>(name).map(|v| json!(v)),
        "boolean" => matches.get_one::<bool>(name).map(|v| json!(v)),
        "integers" => matches
            .get_many::<i64>(name)
            .map(|v| json!(v.copied().collect::<Vec<_>>())),
        "strings" => matches
            .get_many::<String>(name)
            // An empty value clears the list.
            .map(|v| json!(v.filter(|s| !s.trim().is_empty()).collect::<Vec<_>>())),
        "json" => match matches.get_one::<String>(name) {
            Some(raw) => Some(parse_json(param, raw)?),
            None => None,
        },
        _ => match matches.get_one::<String>(name) {
            Some(raw) if matches!(name, "idpCertPem" | "certificate" | "privateKey") => {
                Some(json!(read_file(raw)?.unwrap_or_else(|| raw.clone())))
            }
            Some(raw) => Some(json!(read_text(raw)?)),
            None => None,
        },
    };
    Ok(value.or_else(|| param.default.clone()))
}

/// Writes a value at `items.0.key`, creating objects and lists on the way.
fn insert(target: &mut Value, key: &str, value: Value) {
    let mut at = target;
    for part in key.split('.') {
        if let Ok(index) = part.parse::<usize>() {
            if !at.is_array() {
                *at = json!([]);
            }
            let list = at.as_array_mut().expect("list was just created");
            while list.len() <= index {
                list.push(Value::Null);
            }
            at = &mut list[index];
        } else {
            if !at.is_object() {
                *at = json!({});
            }
            at = at
                .as_object_mut()
                .expect("object was just created")
                .entry(part)
                .or_insert(Value::Null);
        }
    }
    *at = value;
}

/// Follows `catalog.projects[project].deployments`. The brackets pick the entry with the id of that parameter.
fn select(answer: Value, path: &str, ids: &Map<String, Value>) -> Result<Value> {
    let mut at = answer;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        let (key, pick) = match part.split_once('[') {
            Some((key, rest)) => (key, Some(rest.trim_end_matches(']'))),
            None => (part, None),
        };
        at = at.get_mut(key).map(Value::take).unwrap_or(Value::Null);
        if let Some(param) = pick {
            let id = ids.get(param).cloned().unwrap_or(Value::Null);
            at = at
                .as_array_mut()
                .and_then(|list| list.iter_mut().find(|item| item.get("id") == Some(&id)))
                .map(Value::take)
                .with_context(|| format!("{param} not found"))?;
        }
    }
    Ok(at)
}

fn looks_like_id(text: &str) -> bool {
    text.chars().filter(char::is_ascii_hexdigit).count() >= 24 && !text.contains(' ')
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn fill(template: &str, values: &BTreeMap<String, String>) -> Result<String> {
    let mut path = template.to_string();
    for (key, value) in values {
        if matches!(value.as_str(), "." | "..") {
            bail!("'{value}' is not a valid value");
        }
        let encoded = utf8_percent_encode(value, PATH_SAFE).to_string();
        path = path.replace(&format!("{{{key}}}"), &encoded);
    }
    Ok(path)
}

/// Reports whether the command has to ask first, and fails where nobody can answer.
fn needs_answer(ctx: &Context, op: &Operation, matches: &ArgMatches) -> Result<bool> {
    if op.kind != Kind::Delete || matches.get_flag("yes") {
        return Ok(false);
    }
    if ctx.json || !std::io::stdin().is_terminal() {
        bail!("this needs a confirmation; add --yes to run it without a question");
    }
    Ok(true)
}

/// Names what was found for each parameter. The project often comes from a file in the folder, which anyone who writes to
/// the repository can change.
fn confirm(op: &Operation, details: &[(String, String)]) -> Result<()> {
    eprintln!("{}", op.about);
    for (name, value) in details {
        eprintln!("  {name}: {}", sanitize_terminal_text(value));
    }
    eprint!("Continue? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("failed to read the answer")?;
    if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("cancelled");
    }
    Ok(())
}

/// What the question shows for a parameter: never a secret, and the name next to the ID it led to.
fn detail_of(param: &Param, value: &Value, name: &str) -> (String, String) {
    let value = text_of(value);
    let shown = if param.secret {
        "(hidden)".to_string()
    } else if name.is_empty() || name == value {
        value
    } else {
        format!("{name} ({value})")
    };
    (param.flag(), shown)
}

pub fn run(ctx: &Context, op: &Operation, matches: &ArgMatches) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let asks = needs_answer(ctx, op, matches)?;
    let mut details: Vec<(String, String)> = Vec::new();

    let mut in_path: BTreeMap<String, String> = BTreeMap::new();
    let mut query: Vec<(String, String)> = op
        .fixed_query
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut body = op.fixed.clone().unwrap_or_else(|| json!({}));
    let mut bearer = token.to_string();
    let mut ids = Map::new();
    let mut project_workspace: Option<String> = None;
    let mut changed = false;

    // A project decides the workspace unless one is given, so projects come first and lookups by name come last.
    let mut params: Vec<&Param> = op.params.iter().collect();
    params.sort_by_key(|p| match p.kind.as_str() {
        "project" => 0,
        "workspace" => 1,
        _ => 2,
    });
    for param in params {
        let mut name = matches
            .try_get_one::<String>(&param.name)
            .ok()
            .flatten()
            .cloned()
            .unwrap_or_default();
        let value = match param.kind.as_str() {
            "project" => {
                let named = matches.get_one::<String>(&param.name).map(String::as_str);
                if named.is_none() && !param.required {
                    continue;
                }
                let project = resolve_project(ctx, token, named)?;
                if op.workspace_of.as_deref() == Some(param.name.as_str()) {
                    insert(&mut body, "workspaceId", json!(project.workspace_id));
                }
                name = project.slug.clone();
                project_workspace = Some(project.workspace_id).filter(|w| !w.is_empty());
                json!(project.id)
            }
            "workspace" => {
                let named = matches.get_one::<String>(&param.name).map(String::as_str);
                match (named, &project_workspace) {
                    (None, Some(id)) => json!(id),
                    _ => {
                        let workspace = resolve_workspace(ctx, token, named)?;
                        name = workspace.name.clone();
                        json!(workspace.id)
                    }
                }
            }
            _ => match given(param, matches)? {
                Some(value) => value,
                None => continue,
            },
        };
        let value = match (&param.lookup, value.as_str()) {
            (Some(lookup), Some(name)) if !looks_like_id(name) => {
                json!(find_id(ctx, token, lookup, name, &ids)?)
            }
            _ => value,
        };
        if param.kind == "workspace" {
            ids.insert("workspaceId".into(), value.clone());
        }
        details.push(detail_of(param, &value, &name));
        changed |= param.is_setting();
        ids.insert(param.name.clone(), value.clone());
        match param.place.as_str() {
            "path" => {
                in_path.insert(param.key().to_string(), text_of(&value));
            }
            "query" => query.push((param.key().to_string(), text_of(&value))),
            "body" => insert(&mut body, param.key(), value),
            "bearer" => bearer = text_of(&value),
            _ => {}
        }
    }
    if !changed
        && op.request.graphql.starts_with("Update")
        && op.params.iter().any(Param::is_setting)
    {
        bail!("nothing to change; see 'wec {} --help'", op.id);
    }

    if asks {
        confirm(op, &details)?;
    }
    let answer = send(ctx, op, &bearer, &in_path, &query, body)?;
    let answer = select(answer, &op.answer, &ids)?;
    show(ctx, op, &answer)
}

fn send(
    ctx: &Context,
    op: &Operation,
    bearer: &str,
    in_path: &BTreeMap<String, String>,
    query: &[(String, String)],
    mut body: Value,
) -> Result<Value> {
    let attempt = |body: &Value| {
        if op.request.graphql.is_empty() {
            let path = fill(&op.request.path, in_path)?;
            let sends_body = !matches!(op.request.method.as_str(), "GET" | "DELETE");
            rest_request(
                &ctx.api_base,
                bearer,
                ctx.verbose,
                &op.request.method,
                &path,
                query,
                sends_body.then_some(body),
            )
        } else {
            let name = op.request.graphql.as_str();
            let field = name[..1].to_ascii_lowercase() + &name[1..];
            let word = if op.kind == Kind::Read {
                "query"
            } else {
                "mutation"
            };
            graphql_request(
                &ctx.api_base,
                bearer,
                ctx.verbose,
                name,
                &format!("{word} {name} {{ {field} }}"),
                body.clone(),
            )
        }
    };
    match attempt(&body) {
        Err(err) if asks_for_code(op, &err) && !ctx.json && std::io::stdin().is_terminal() => {
            eprint!("Two-factor code: ");
            let _ = std::io::stderr().flush();
            let mut code = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut code)
                .context("failed to read the code")?;
            insert(&mut body, "totpCode", json!(code.trim()));
            attempt(&body)
        }
        Err(err) if asks_for_code(op, &err) => Err(ApiFailure {
            code: "totp_required".into(),
            message: "this account uses two-factor authentication; add --totp-code".into(),
        }
        .into()),
        other => other,
    }
}

fn asks_for_code(op: &Operation, err: &anyhow::Error) -> bool {
    op.params.iter().any(|p| p.name == "totpCode")
        && err
            .downcast_ref::<ApiFailure>()
            .is_some_and(|f| f.code == "totp_required")
}

fn find_id(
    ctx: &Context,
    token: &str,
    lookup: &Lookup,
    name: &str,
    ids: &Map<String, Value>,
) -> Result<String> {
    let known: BTreeMap<String, String> =
        ids.iter().map(|(k, v)| (k.clone(), text_of(v))).collect();
    let path = fill(&lookup.path, &known)?;
    let list = rest_request(&ctx.api_base, token, ctx.verbose, "GET", &path, &[], None)?;
    list.get(&lookup.answer)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|item| {
            ["id", "name"].iter().any(|key| {
                item.get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(name.trim()))
            })
        })
        .and_then(|item| item.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| {
            format!(
                "'{}' not found in this workspace",
                sanitize_terminal_text(name)
            )
        })
}

fn show(ctx: &Context, op: &Operation, answer: &Value) -> Result<()> {
    if ctx.json {
        return ctx.print_json(answer);
    }
    if let Some(content) = op
        .raw
        .as_deref()
        .and_then(|field| answer.get(field))
        .and_then(Value::as_str)
    {
        for line in content.lines() {
            println!("{}", sanitize_terminal_text(line));
        }
        return Ok(());
    }
    if op.kind != Kind::Read {
        ui::success(&format!("{} done", op.id));
        // A bare "it worked" needs no table.
        let bare = answer.as_object().is_none_or(|o| {
            o.iter()
                .all(|(k, v)| v.is_boolean() || (k == "status" && v == "ok"))
        });
        if bare {
            return Ok(());
        }
    }
    if op.verbatim {
        ui::answer_verbatim(answer);
    } else {
        ui::answer(answer, &op.columns);
    }
    if op.shows_secret {
        println!(
            "\n{}",
            ui::paint(
                ui::Tone::Wait,
                "Secrets are shown only now. Store them in a safe place."
            )
        );
    }
    if let Some(url) = answer.get("url").and_then(Value::as_str)
        && op.id.starts_with("billing ")
    {
        println!(
            "\nOpen this address to continue: {}",
            sanitize_terminal_text(url)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_question_names_the_target_and_hides_secrets() {
        let catalog: Vec<&Param> = catalog()
            .operations
            .iter()
            .flat_map(|op| &op.params)
            .collect();
        let secret = catalog.iter().find(|p| p.secret).unwrap();
        let (_, shown) = detail_of(secret, &json!("s3cret"), "s3cret");
        assert!(!shown.contains("s3cret"));
        let project = catalog.iter().find(|p| p.kind == "project").unwrap();
        let (_, shown) = detail_of(project, &json!("prj-1"), "shop");
        assert_eq!(shown, "shop (prj-1)");
    }

    #[test]
    fn every_operation_becomes_a_valid_command() {
        extend(crate::cli::Cli::command()).debug_assert();
        for op in &catalog().operations {
            let (group, name) = op.id.split_once(' ').expect("group and name");
            assert!(catalog().groups.contains_key(group), "{group}");
            let root = extend(crate::cli::Cli::command());
            let command = root.find_subcommand(group).unwrap();
            assert_eq!(
                command
                    .get_subcommands()
                    .filter(|c| c.get_name() == name)
                    .count(),
                1,
                "{} exists twice",
                op.id
            );
        }
    }

    #[test]
    fn values_land_where_the_api_expects_them() {
        let mut body = json!({"items": [{"operation": "upsert"}]});
        insert(&mut body, "items.0.key", json!("beta"));
        insert(&mut body, "input.isr.enabled", json!(true));
        assert_eq!(
            body,
            json!({"items": [{"operation": "upsert", "key": "beta"}], "input": {"isr": {"enabled": true}}})
        );
        let ids = json!({"project": "p2"}).as_object().cloned().unwrap();
        let answer =
            json!({"catalog": {"projects": [{"id": "p1"}, {"id": "p2", "deployments": [1]}]}});
        assert_eq!(
            select(
                answer.clone(),
                "catalog.projects[project].deployments",
                &ids
            )
            .unwrap(),
            json!([1])
        );
        assert!(select(answer, "catalog.projects[other]", &ids).is_err());
    }

    #[test]
    fn path_values_cannot_leave_their_segment() {
        let values = BTreeMap::from([("id".to_string(), "../admin?x=1".to_string())]);
        assert_eq!(
            fill("/api/projects/{id}/x", &values).unwrap(),
            "/api/projects/..%2Fadmin%3Fx%3D1/x"
        );
        let dots = BTreeMap::from([("id".to_string(), "..".to_string())]);
        assert!(fill("/api/projects/{id}", &dots).is_err());
    }
}
