//! Parsing and filling of placeholders in workflow command templates:
//!
//! - `{{name}}` — free text, asked for at run time
//! - `{{name:default}}` — free text with a prefilled default
//! - `{{name|a,b,c}}` — a choice: the run dialog shows a dropdown with
//!   exactly these options (the first is preselected)
//! - `{{name:b|a,b,c}}` — a choice with an explicit default
//!
//! The options list is what makes a placeholder a choice; `:` still
//! introduces the default in both forms.
//!
//! Names starting with `$` are *built-ins* — `{{$cwd}}`, `{{$host}}`,
//! `{{$date}}`, `{{$clipboard}}` and so on. They are never prompted for: the
//! UI knows the answer (which thread is focused, what the clock says) and
//! supplies it in the values map at run time. This module only has to keep
//! them out of the prompt list and say which ones a template uses, so the
//! UI reads the clipboard, say, only when a template actually asks for it.
//!
//! Names starting with `@` are *shared variables* — `{{@NAME}}`, or
//! `{{@NAME:default}}` for a fallback when the variable is undefined or
//! empty. The user defines them once (`Stores::save_workflow_vars`) and any
//! template may use them. Like built-ins they are never prompted for; the
//! app puts them in the values map under their `@`-prefixed key.
//!
//! Names starting with `>` are *includes* — `{{>Name}}` is replaced by the
//! command template of another workflow, inline, before anything else
//! happens (see [`expand_includes`]). `{{>Group/Sub/Name}}` disambiguates by
//! group path, and `{{>Name|key=value,key2=value2}}` pins placeholders of the
//! included template to literal values. Includes nest (up to
//! [`MAX_INCLUDE_DEPTH`] levels); a cycle is an error. After expansion no
//! include remains, so the prompt/fill steps never see one: they ignore `>`
//! names, and an unexpanded one fills as an empty string.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::models::Workflow;

/// How many workflows may be nested inside one another.
pub const MAX_INCLUDE_DEPTH: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Placeholder {
    pub name: String,
    pub default: Option<String>,
    /// Fixed choices for a `{{name|a,b,c}}` placeholder. Empty for free
    /// text. When non-empty and `default` is `None`, the first option is the
    /// effective default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

impl Placeholder {
    /// The value used when the user supplies none: the explicit default,
    /// else the first option of a choice, else nothing.
    pub fn effective_default(&self) -> Option<&str> {
        self.default
            .as_deref()
            .or_else(|| self.options.first().map(String::as_str))
    }
}

/// A `$`-prefixed name: filled in by the app, never asked of the user.
pub fn is_builtin(name: &str) -> bool {
    name.starts_with('$')
}

/// An `@`-prefixed name: a user-defined shared variable, never asked of the
/// user at run time.
pub fn is_shared(name: &str) -> bool {
    name.starts_with('@')
}

/// A `>`-prefixed name: an include of another workflow.
pub fn is_include(name: &str) -> bool {
    name.starts_with('>')
}

/// Why an include could not be expanded. Serialized as
/// `{ "kind": "notFound" | "ambiguous" | "cycle" | "depth" | "badArg", ... }`
/// so the UI can show a translated message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum IncludeError {
    /// No workflow matches the reference.
    NotFound { name: String },
    /// The bare name matches several workflows; a group path is needed.
    Ambiguous { name: String },
    /// A workflow includes itself, directly or not. `chain` is `A → B → A`.
    Cycle { chain: String },
    /// Nesting went deeper than [`MAX_INCLUDE_DEPTH`].
    Depth { chain: String },
    /// An argument that is not `key=value`; `name` is the offending text.
    BadArg { name: String },
}

impl std::fmt::Display for IncludeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { name } => write!(f, "workflow not found: {name}"),
            Self::Ambiguous { name } => {
                write!(f, "workflow name is ambiguous: {name} (use the group path)")
            }
            Self::Cycle { chain } => write!(f, "workflow include cycle: {chain}"),
            Self::Depth { chain } => {
                write!(f, "workflow includes nested deeper than {MAX_INCLUDE_DEPTH}: {chain}")
            }
            Self::BadArg { name } => write!(f, "include argument must be key=value: {name}"),
        }
    }
}

/// What a reference resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeTarget {
    /// Identity used for cycle detection (the workflow id).
    pub key: String,
    /// Display name for error chains (the full group path).
    pub label: String,
    pub command: String,
}

fn full_path(w: &Workflow) -> String {
    let (g, n) = (w.group.trim(), w.name.trim());
    if g.is_empty() { n.to_string() } else { format!("{g}/{n}") }
}

/// Finds the workflow a `{{>reference}}` names: the exact full path
/// (`group/name`, or just `name` when ungrouped) first, then the bare name.
/// More than one match at either step is ambiguous.
pub fn resolve_include(workflows: &[Workflow], reference: &str) -> Result<IncludeTarget, IncludeError> {
    let reference = reference.trim();
    let pick = |matches: Vec<&Workflow>| -> Result<Option<IncludeTarget>, IncludeError> {
        match matches.as_slice() {
            [] => Ok(None),
            [w] => Ok(Some(IncludeTarget {
                key: if w.id.is_empty() { full_path(w) } else { w.id.clone() },
                label: full_path(w),
                command: w.command.clone(),
            })),
            _ => Err(IncludeError::Ambiguous { name: reference.to_string() }),
        }
    };
    if let Some(t) = pick(workflows.iter().filter(|w| full_path(w) == reference).collect())? {
        return Ok(t);
    }
    pick(workflows.iter().filter(|w| w.name.trim() == reference).collect())?
        .ok_or_else(|| IncludeError::NotFound { name: reference.to_string() })
}

/// [`expand_includes`] against a list of workflows.
pub fn expand_workflow_includes(command: &str, workflows: &[Workflow]) -> Result<String, IncludeError> {
    expand_includes(command, &|r| resolve_include(workflows, r))
}

/// Replaces every `{{>reference|args}}` with the referenced template,
/// recursively. `lookup` resolves a reference. Arguments (`key=value`,
/// comma-separated) replace every placeholder named `key` in the fully
/// expanded child, whatever its form. Other placeholders are left for the
/// normal prompt step, where same-named ones from parent and child merge.
pub fn expand_includes(
    command: &str,
    lookup: &dyn Fn(&str) -> Result<IncludeTarget, IncludeError>,
) -> Result<String, IncludeError> {
    expand_inner(command, lookup, &mut Vec::new())
}

fn expand_inner(
    command: &str,
    lookup: &dyn Fn(&str) -> Result<IncludeTarget, IncludeError>,
    stack: &mut Vec<(String, String)>,
) -> Result<String, IncludeError> {
    let mut result = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let inner = &after[..end];
        result.push_str(&rest[..start]);
        if inner.trim_start().starts_with('>') {
            let (reference, args) = parse_include(inner)?;
            let chain = |last: &str| {
                let mut names: Vec<&str> = stack.iter().map(|(_, l)| l.as_str()).collect();
                names.push(last);
                names.join(" → ")
            };
            let target = lookup(&reference)?;
            if stack.iter().any(|(k, _)| *k == target.key) {
                return Err(IncludeError::Cycle { chain: chain(&target.label) });
            }
            if stack.len() >= MAX_INCLUDE_DEPTH {
                return Err(IncludeError::Depth { chain: chain(&target.label) });
            }
            stack.push((target.key, target.label));
            let child = expand_inner(&target.command, lookup, stack);
            stack.pop();
            result.push_str(&apply_args(&child?, &args));
        } else {
            result.push_str("{{");
            result.push_str(inner);
            result.push_str("}}");
        }
        rest = &after[end + 2..];
    }
    result.push_str(rest);
    Ok(result)
}

/// `>Name` / `> Group/Name|k=v,k2=v2` → (reference, args). The reference is
/// everything before `|`, so it may contain `:`.
fn parse_include(inner: &str) -> Result<(String, Vec<(String, String)>), IncludeError> {
    let (head, opts) = match inner.split_once('|') {
        Some((h, o)) => (h, Some(o)),
        None => (inner, None),
    };
    let reference = head.trim().trim_start_matches('>').trim().to_string();
    let mut args = Vec::new();
    for opt in opts.into_iter().flat_map(|o| o.split(',')).map(str::trim).filter(|s| !s.is_empty()) {
        match opt.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => args.push((k.trim().to_string(), v.trim().to_string())),
            _ => return Err(IncludeError::BadArg { name: opt.to_string() }),
        }
    }
    Ok((reference, args))
}

/// Replaces every placeholder whose name is an argument key with its value.
fn apply_args(template: &str, args: &[(String, String)]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        result.push_str(&rest[..start]);
        let name = split_inner(&after[..end]).name;
        // Later duplicates of a key win, like repeated flags.
        match args.iter().rev().find(|(k, _)| *k == name) {
            Some((_, v)) => result.push_str(v),
            None => {
                result.push_str("{{");
                result.push_str(&after[..end]);
                result.push_str("}}");
            }
        }
        rest = &after[end + 2..];
    }
    result.push_str(rest);
    result
}

/// The built-in names a template references, each once, in order.
pub fn builtin_names(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in scan(command) {
        if is_builtin(&p.name) && !out.contains(&p.name) {
            out.push(p.name);
        }
    }
    out
}

/// Extracts the placeholders to prompt for, in order of first appearance.
/// Built-ins, shared variables and includes are left out. Duplicate names are reported once; the first
/// occurrence that carries a default wins, and the first occurrence that
/// carries options wins.
pub fn extract_placeholders(command: &str) -> Vec<Placeholder> {
    let mut out: Vec<Placeholder> = Vec::new();
    for p in scan(command) {
        if is_builtin(&p.name) || is_shared(&p.name) || is_include(&p.name) {
            continue;
        }
        match out.iter_mut().find(|e| e.name == p.name) {
            Some(existing) => {
                if existing.default.is_none() {
                    existing.default = p.default;
                }
                if existing.options.is_empty() {
                    existing.options = p.options;
                }
            }
            None => out.push(p),
        }
    }
    out
}

/// Replaces every placeholder with `values[name]`, falling back to the
/// placeholder's inline default (for a choice: its first option), then to
/// an empty string.
pub fn fill_placeholders(command: &str, values: &HashMap<String, String>) -> String {
    let mut result = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let p = split_inner(&after[..end]);
                result.push_str(&rest[..start]);
                // An include that was never expanded is empty, not its args.
                let value = if is_include(&p.name) {
                    ""
                } else {
                    values
                        .get(&p.name)
                        .map(String::as_str)
                        .or_else(|| p.effective_default())
                        .unwrap_or_default()
                };
                result.push_str(value);
                rest = &after[end + 2..];
            }
            None => break,
        }
    }
    result.push_str(rest);
    result
}

fn scan(command: &str) -> Vec<Placeholder> {
    let mut found = Vec::new();
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                found.push(split_inner(&after[..end]));
                rest = &after[end + 2..];
            }
            None => break,
        }
    }
    found
}

/// `name`, `name:default`, `name|a,b`, `name:b|a,b` → a Placeholder. The
/// options part is split off first so a default may never contain `|`, and
/// a `:` inside an option stays part of that option. Blank options are
/// dropped; a `|` with no usable options is treated as free text.
fn split_inner(inner: &str) -> Placeholder {
    let (head, opts) = match inner.split_once('|') {
        Some((head, opts)) => (head, Some(opts)),
        None => (inner, None),
    };
    let (name, default) = match head.split_once(':') {
        Some((name, default)) => (name.trim().to_string(), Some(default.trim().to_string())),
        None => (head.trim().to_string(), None),
    };
    let options: Vec<String> = opts
        .map(|o| {
            o.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    Placeholder { name, default, options }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn free(name: &str, default: Option<&str>) -> Placeholder {
        Placeholder {
            name: name.into(),
            default: default.map(String::from),
            options: vec![],
        }
    }

    #[test]
    fn extracts_names_and_defaults() {
        let ps = extract_placeholders("git log -n {{count:20}} --author {{author}}");
        assert_eq!(ps, vec![free("count", Some("20")), free("author", None)]);
    }

    #[test]
    fn deduplicates_and_keeps_first_default() {
        let ps = extract_placeholders("{{x}} {{x:1}} {{x:2}}");
        assert_eq!(ps, vec![free("x", Some("1"))]);
    }

    #[test]
    fn fills_values_defaults_and_missing() {
        let cmd = "du -ah {{path:.}} | head -n {{count}} # {{missing}}";
        let filled = fill_placeholders(cmd, &values(&[("count", "5")]));
        assert_eq!(filled, "du -ah . | head -n 5 # ");
    }

    #[test]
    fn ignores_unclosed_braces() {
        assert!(extract_placeholders("echo {{oops").is_empty());
        assert_eq!(fill_placeholders("echo {{oops", &HashMap::new()), "echo {{oops");
    }

    #[test]
    fn choice_placeholders_parse_options_and_defaults() {
        let ps = extract_placeholders("deploy --env {{env|dev, staging,prod}} --region {{region:eu|us,eu}}");
        assert_eq!(
            ps,
            vec![
                Placeholder {
                    name: "env".into(),
                    default: None,
                    options: vec!["dev".into(), "staging".into(), "prod".into()],
                },
                Placeholder {
                    name: "region".into(),
                    default: Some("eu".into()),
                    options: vec!["us".into(), "eu".into()],
                },
            ]
        );
        assert_eq!(ps[0].effective_default(), Some("dev"));
        assert_eq!(ps[1].effective_default(), Some("eu"));
    }

    #[test]
    fn choice_fill_uses_value_then_default_then_first_option() {
        let cmd = "{{env|dev,prod}} {{region:eu|us,eu}} {{x:1|}}";
        assert_eq!(fill_placeholders(cmd, &values(&[("env", "prod")])), "prod eu 1");
        assert_eq!(fill_placeholders(cmd, &HashMap::new()), "dev eu 1");
    }

    #[test]
    fn choice_options_may_contain_colons_and_blank_entries_are_dropped() {
        let ps = extract_placeholders("{{url|http://a,,http://b, }}");
        assert_eq!(ps[0].options, vec!["http://a".to_string(), "http://b".to_string()]);
        assert_eq!(ps[0].default, None);
        // A bare `|` degrades to free text rather than an empty dropdown.
        let ps = extract_placeholders("{{name|}}");
        assert!(ps[0].options.is_empty());
    }

    #[test]
    fn choice_merge_keeps_first_options_and_default() {
        let ps = extract_placeholders("{{e}} {{e|a,b}} {{e:b|x,y}}");
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].options, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(ps[0].default, Some("b".into()));
    }

    #[test]
    fn no_placeholders_is_identity() {
        let cmd = "ls -la";
        assert!(extract_placeholders(cmd).is_empty());
        assert_eq!(fill_placeholders(cmd, &HashMap::new()), cmd);
    }

    #[test]
    fn builtins_are_not_prompted_but_are_filled() {
        let t = "scp {{file}} {{$user}}@{{$host}}:{{$cwd}}/backup-{{$date}}.tgz";
        let prompts: Vec<_> = extract_placeholders(t).into_iter().map(|p| p.name).collect();
        assert_eq!(prompts, vec!["file".to_string()]);
        assert_eq!(builtin_names(t), vec!["$user", "$host", "$cwd", "$date"]);
        let mut v = HashMap::new();
        for (k, val) in [("file", "db.sql"), ("$user", "deploy"), ("$host", "web-01"), ("$cwd", "/srv"), ("$date", "2026-10-02")] {
            v.insert(k.to_string(), val.to_string());
        }
        assert_eq!(fill_placeholders(t, &v), "scp db.sql deploy@web-01:/srv/backup-2026-10-02.tgz");
    }

    #[test]
    fn builtin_names_are_unique_and_unknown_ones_fill_empty() {
        assert_eq!(builtin_names("{{$date}} {{$date}} {{x}}"), vec!["$date"]);
        assert!(builtin_names("echo {{x:1}}").is_empty());
        // A built-in the UI does not know stays empty rather than literal:
        // the same rule as any other missing value.
        assert_eq!(fill_placeholders("a{{$nope}}b", &HashMap::new()), "ab");
        // A default on a built-in still applies when the UI has no value.
        assert_eq!(fill_placeholders("{{$cwd:~}}", &HashMap::new()), "~");
    }

    #[test]
    fn builtins_with_options_are_still_builtins() {
        // A choice on a built-in makes no sense, but it must not turn the
        // built-in into a prompt either.
        assert!(extract_placeholders("{{$host|a,b}}").is_empty());
        assert_eq!(builtin_names("{{$host|a,b}}"), vec!["$host"]);
    }

    #[test]
    fn shared_variables_are_not_prompted_but_are_filled() {
        let t = "echo {{@TOKEN}} {{name}} {{@x:fallback}}";
        let prompts: Vec<_> = extract_placeholders(t).into_iter().map(|p| p.name).collect();
        assert_eq!(prompts, vec!["name".to_string()]);
        assert!(is_shared("@TOKEN") && !is_shared("TOKEN") && !is_shared("$cwd"));
        let v = values(&[("@TOKEN", "abc"), ("name", "n")]);
        assert_eq!(fill_placeholders(t, &v), "echo abc n fallback");
    }

    #[test]
    fn shared_variable_falls_back_to_its_default_when_undefined() {
        assert_eq!(fill_placeholders("{{@host:localhost}}:80", &HashMap::new()), "localhost:80");
        assert_eq!(fill_placeholders("{{@host:localhost}}:80", &values(&[("@host", "db")])), "db:80");
        assert_eq!(fill_placeholders("a{{@nope}}b", &HashMap::new()), "ab");
    }

    #[test]
    fn shared_variables_with_options_are_still_not_prompts() {
        assert!(extract_placeholders("{{@x|a,b}}").is_empty());
    }

    fn wf(id: &str, group: &str, name: &str, command: &str) -> Workflow {
        Workflow {
            id: id.into(),
            name: name.into(),
            description: String::new(),
            command: command.into(),
            tags: vec![],
            group: group.into(),
            shortcut: String::new(),
            show_button: false,
        }
    }

    fn expand(cmd: &str, ws: &[Workflow]) -> Result<String, IncludeError> {
        expand_workflow_includes(cmd, ws)
    }

    #[test]
    fn simple_include_is_inlined() {
        let ws = [wf("1", "", "Build", "cargo build")];
        assert_eq!(expand("{{>Build}} && ls", &ws).unwrap(), "cargo build && ls");
        assert_eq!(expand("{{> Build }}", &ws).unwrap(), "cargo build");
        assert_eq!(expand("no includes {{x}}", &ws).unwrap(), "no includes {{x}}");
        assert_eq!(expand("unclosed {{>Build", &ws).unwrap(), "unclosed {{>Build");
    }

    #[test]
    fn nested_include() {
        let ws = [
            wf("1", "", "A", "a {{>B}}"),
            wf("2", "", "B", "b {{>C}}"),
            wf("3", "", "C", "c"),
        ];
        assert_eq!(expand("{{>A}}", &ws).unwrap(), "a b c");
    }

    #[test]
    fn multi_line_child_is_kept_verbatim() {
        let ws = [wf("1", "", "Two", "echo 1\necho 2")];
        assert_eq!(expand("start\n{{>Two}}\nend", &ws).unwrap(), "start\necho 1\necho 2\nend");
    }

    #[test]
    fn group_path_lookup_and_fallback_to_name() {
        let ws = [
            wf("1", "Deploy/Staging", "Push", "push staging"),
            wf("2", "Deploy/Prod", "Push", "push prod"),
            wf("3", "", "Solo", "solo"),
            wf("4", "G", "Only", "only"),
        ];
        assert_eq!(expand("{{>Deploy/Prod/Push}}", &ws).unwrap(), "push prod");
        assert_eq!(expand("{{> Deploy/Staging/Push }}", &ws).unwrap(), "push staging");
        // Bare name works when unique, even though the workflow is grouped.
        assert_eq!(expand("{{>Only}}", &ws).unwrap(), "only");
        assert_eq!(expand("{{>G/Only}}", &ws).unwrap(), "only");
        assert_eq!(expand("{{>Solo}}", &ws).unwrap(), "solo");
    }

    #[test]
    fn ambiguous_and_not_found() {
        let ws = [wf("1", "A", "Push", "x"), wf("2", "B", "Push", "y")];
        assert_eq!(expand("{{>Push}}", &ws), Err(IncludeError::Ambiguous { name: "Push".into() }));
        assert_eq!(expand("{{>Nope}}", &ws), Err(IncludeError::NotFound { name: "Nope".into() }));
        assert_eq!(expand("{{>C/Push}}", &ws), Err(IncludeError::NotFound { name: "C/Push".into() }));
    }

    #[test]
    fn cycle_names_the_chain() {
        let ws = [wf("1", "", "A", "{{>B}}"), wf("2", "", "B", "{{>A}}")];
        assert_eq!(expand("{{>A}}", &ws), Err(IncludeError::Cycle { chain: "A → B → A".into() }));
        let me = [wf("1", "G", "Me", "{{>G/Me}}")];
        assert_eq!(expand("{{>Me}}", &me), Err(IncludeError::Cycle { chain: "G/Me → G/Me".into() }));
    }

    #[test]
    fn depth_limit_is_eight_levels() {
        let chain = |n: usize| -> Vec<Workflow> {
            (0..n)
                .map(|i| {
                    let cmd = if i + 1 < n { format!("{{{{>w{}}}}}", i + 1) } else { "end".into() };
                    wf(&format!("id{i}"), "", &format!("w{i}"), &cmd)
                })
                .collect()
        };
        assert_eq!(expand("{{>w0}}", &chain(MAX_INCLUDE_DEPTH)).unwrap(), "end");
        assert!(matches!(
            expand("{{>w0}}", &chain(MAX_INCLUDE_DEPTH + 1)),
            Err(IncludeError::Depth { .. })
        ));
    }

    #[test]
    fn args_replace_every_placeholder_form() {
        let ws = [wf("1", "", "Deploy", "d {{env}} {{env:dev}} {{env|a,b}} {{ env : x | a }} {{other:o}} {{$cwd}}")];
        assert_eq!(
            expand("{{>Deploy|env=prod}}", &ws).unwrap(),
            "d prod prod prod prod {{other:o}} {{$cwd}}"
        );
        // Several args, whitespace trimmed, `=` inside a value kept.
        let ws = [wf("1", "", "T", "{{a}}-{{b}}")];
        assert_eq!(expand("{{>T| a = 1 , b=x=y }}", &ws).unwrap(), "1-x=y");
    }

    #[test]
    fn args_apply_to_the_expanded_grandchild_too() {
        let ws = [wf("1", "", "A", "a {{>B}} {{k}}"), wf("2", "", "B", "b {{k:d}}")];
        assert_eq!(expand("{{>A|k=v}}", &ws).unwrap(), "a b v v");
    }

    #[test]
    fn arg_without_equals_is_an_error() {
        let ws = [wf("1", "", "T", "{{a}}")];
        assert_eq!(expand("{{>T|oops}}", &ws), Err(IncludeError::BadArg { name: "oops".into() }));
        assert_eq!(expand("{{>T|=v}}", &ws), Err(IncludeError::BadArg { name: "=v".into() }));
    }

    #[test]
    fn includes_are_excluded_from_prompts_and_builtins_and_fill_empty() {
        let t = "{{>Build|env=prod}} {{x}} {{>Other}} {{$cwd}}";
        let prompts: Vec<_> = extract_placeholders(t).into_iter().map(|p| p.name).collect();
        assert_eq!(prompts, vec!["x".to_string()]);
        assert_eq!(builtin_names(t), vec!["$cwd"]);
        assert!(is_include(">Build") && !is_include("Build"));
        assert_eq!(fill_placeholders("a{{>Build|env=prod}}b{{>X}}c", &HashMap::new()), "abc");
    }

    #[test]
    fn same_name_placeholders_merge_across_parent_and_child() {
        let ws = [wf("1", "", "Child", "git push {{remote:origin}} {{branch}} {{only_child}}")];
        let out = expand("echo {{branch:main}} && {{>Child}}", &ws).unwrap();
        let ps = extract_placeholders(&out);
        let names: Vec<_> = ps.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["branch", "remote", "only_child"]);
        assert_eq!(ps[0].default, Some("main".into()));
        let v = values(&[("branch", "dev")]);
        assert_eq!(fill_placeholders(&out, &v), "echo dev && git push origin dev ");
    }
}
