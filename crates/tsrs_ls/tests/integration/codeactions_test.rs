// Not a Go test: the code fixes and refactors ported from TypeScript 6.0 that the Go language service does not
// have yet (add async modifier, infer function return type, move to a new file, extract function and constant,
// extract type, convert import and convert export), over an in-memory program. The expected edits follow the
// TypeScript 6.0 fourslash cases named on each test; the move to a new file cases other than the first and the
// extract function and constant cases pin the output of this port. Fixes that add imports need a session with an
// auto-import registry and are not covered here.

use tsrs_core::json::{self, Value};
use tsrs_lsproto::{self as lsproto, Json as _};

use super::ls_smoke_test::{setup, setup_with_indent_size};

const TSCONFIG: (&str, &str) =
    ("/tsconfig.json", r#"{"compilerOptions":{"strict":true},"files":["index.ts"]}"#);

fn position_of(text: &str, offset: usize) -> String {
    let before = &text[..offset];
    let line = before.matches('\n').count();
    let character = offset - before.rfind('\n').map_or(0, |i| i + 1);
    format!(r#"{{"line":{line},"character":{character}}}"#)
}

/// The code actions for the range of `marker` in `text`, as (title, kind, edits of index.ts) triples rendered one
/// per line. `only` filters the requested kinds; the request carries the diagnostics that overlap the range.
fn code_actions(text: &str, marker: &str, only: Option<&str>) -> String {
    render_code_actions(request_code_actions(&[("/index.ts", text)], marker, only, false))
}

/// The code actions for the range of `marker` in `/index.ts`, which is the first of `files`; the others are
/// further files on disk, and a `/tsconfig.json` among them replaces the default one.
fn request_code_actions(
    files: &[(&str, &str)],
    marker: &str,
    only: Option<&str>,
    invoked: bool,
) -> Vec<lsproto::CodeAction> {
    request_code_actions_with(files, marker, only, invoked, false, false, None)
}

/// `request_code_actions` with three more switches: `cursor` requests the empty range at the start of `marker`,
/// `disabled_support` makes the client announce `codeAction.disabledSupport`, and `indent_size` sets the
/// editor's indent size.
fn request_code_actions_with(
    files: &[(&str, &str)],
    marker: &str,
    only: Option<&str>,
    invoked: bool,
    cursor: bool,
    disabled_support: bool,
    indent_size: Option<i32>,
) -> Vec<lsproto::CodeAction> {
    let start = files[0].1.find(marker).unwrap();
    let length = if cursor { 0 } else { marker.len() };
    request_code_actions_in(files, (start, length), only, invoked, disabled_support, indent_size)
}

/// `request_code_actions` for the range of `length` bytes at `start`, for a client that does or does not support
/// disabled code actions.
fn request_code_actions_at(
    files: &[(&str, &str)],
    range: (usize, usize),
    only: Option<&str>,
    invoked: bool,
    disabled_support: bool,
) -> Vec<lsproto::CodeAction> {
    request_code_actions_in(files, range, only, invoked, disabled_support, None)
}

fn request_code_actions_in(
    files: &[(&str, &str)],
    (start, length): (usize, usize),
    only: Option<&str>,
    invoked: bool,
    disabled_support: bool,
    indent_size: Option<i32>,
) -> Vec<lsproto::CodeAction> {
    let text = files[0].1;
    let mut all_files = files.to_vec();
    if !files.iter().any(|&(name, _)| name == TSCONFIG.0) {
        all_files.push(TSCONFIG);
    }
    let (ls, ctx) = match indent_size {
        Some(indent_size) => setup_with_indent_size(&all_files, indent_size),
        None => setup(&all_files),
    };
    let ctx = if disabled_support {
        let mut caps = (*lsproto::get_client_capabilities(&ctx)).clone();
        caps.text_document.code_action.disabled_support = true;
        lsproto::with_client_capabilities(&ctx, std::sync::Arc::new(caps))
    } else {
        ctx
    };
    let uri = lsproto::DocumentUri("file:///index.ts".to_string());
    let range = format!(
        r#"{{"start":{},"end":{}}}"#,
        position_of(text, start),
        position_of(text, start + length)
    );
    let report = ls.provide_diagnostics(&ctx, &uri).unwrap().to_json();
    let diagnostics = match &report {
        Value::Object(report) => match report.get("items") {
            Some(Value::Array(items)) => items
                .iter()
                .filter(|item| json::marshal(item).unwrap().contains(&format!(r#""start":{}"#, position_of(text, start))))
                .map(|item| json::marshal(item).unwrap())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut only = only.map_or(String::new(), |only| format!(r#","only":["{only}"]"#));
    if invoked {
        only.push_str(r#","triggerKind":1"#);
    }
    let params = format!(
        r#"{{"textDocument":{{"uri":"file:///index.ts"}},"range":{range},"context":{{"diagnostics":[{}]{only}}}}}"#,
        diagnostics.join(",")
    );
    let params = lsproto::CodeActionParams::from_json(&json::unmarshal(&params).unwrap()).unwrap();
    let response = ls.provide_code_actions(&ctx, &params).unwrap();
    response
        .command_or_code_action_array
        .unwrap_or_default()
        .into_iter()
        .filter_map(|action| action.code_action)
        .collect()
}

fn render_code_actions(actions: Vec<lsproto::CodeAction>) -> String {
    let mut lines = Vec::new();
    for action in actions {
        let edit = action.edit.map_or(String::new(), |edit| json::marshal(&edit.to_json()).unwrap());
        lines.push(format!(
            "{} [{}] {edit}",
            action.title,
            action.kind.map_or("", |kind| kind.0)
        ));
    }
    lines.join("\n")
}

/// The refactor actions of the kinds under `only` for the range of `marker`, one per line as `title [kind]`,
/// followed by `disabled: reason` for an action that is not applicable.
fn extract_type_list(
    files: &[(&str, &str)],
    marker: &str,
    only: &str,
    invoked: bool,
    cursor: bool,
    disabled_support: bool,
) -> String {
    refactor_list(files, marker, only, invoked, cursor, disabled_support)
        .lines()
        .filter(|line| {
            line.contains("[refactor.extract.type]") || line.contains("[refactor.extract.interface]")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn refactor_list(
    files: &[(&str, &str)],
    marker: &str,
    only: &str,
    invoked: bool,
    cursor: bool,
    disabled_support: bool,
) -> String {
    request_code_actions_with(files, marker, Some(only), invoked, cursor, disabled_support, None)
        .into_iter()
        .map(|action| {
            let disabled =
                action.disabled.map_or(String::new(), |d| format!(" disabled: {}", d.reason));
            format!("{} [{}]{disabled}", action.title, action.kind.map_or("", |kind| kind.0))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn apply_text_edits(original: &str, edits: Vec<lsproto::TextEdit>) -> String {
    let mut text = original.to_string();
    let mut edits: Vec<(usize, usize, usize, String)> = edits
        .into_iter()
        .enumerate()
        .map(|(index, edit)| {
            (
                offset_of(original, edit.range.start),
                offset_of(original, edit.range.end),
                index,
                edit.new_text,
            )
        })
        .collect();
    edits.sort();
    for (start, end, _, new_text) in edits.into_iter().rev() {
        text.replace_range(start..end, &new_text);
    }
    text
}

/// The files after applying the edit of the refactor titled `title` for the range of `marker` in the first of
/// `files`: each changed file as a `== name ==` line followed by its new text, the first file first. A rename
/// command adds a `rename: line:character` line. Empty when the refactor is not offered.
fn apply_refactor(files: &[(&str, &str)], marker: &str, title: &str, invoked: bool) -> String {
    let actions =
        request_code_actions_with(files, marker, Some("refactor"), invoked, false, false, None);
    let Some(action) = actions.into_iter().find(|action| action.title == title) else {
        return String::new();
    };
    let edit = action.edit.unwrap();
    let mut changed: Vec<(String, Vec<lsproto::TextEdit>)> = Vec::new();
    for (uri, edits) in edit.changes.unwrap_or_default() {
        changed.push((uri.0.strip_prefix("file://").unwrap().to_string(), edits));
    }
    for change in edit.document_changes.unwrap_or_default() {
        let change = change.text_document_edit.unwrap();
        changed.push((
            change.text_document.uri.0.strip_prefix("file://").unwrap().to_string(),
            change.edits.into_iter().map(|edit| edit.text_edit.unwrap()).collect(),
        ));
    }
    changed.sort_by_key(|(name, _)| files.iter().position(|&(file, _)| file == name));
    let mut result = String::new();
    for (name, edits) in changed {
        let original = files.iter().find(|&&(file, _)| file == name).unwrap().1;
        result.push_str("== ");
        result.push_str(&name);
        result.push_str(" ==\n");
        result.push_str(&apply_text_edits(original, edits));
        if !result.ends_with('\n') {
            result.push('\n');
        }
    }
    if let Some(command) = action.command {
        assert_eq!(command.command, "editor.action.rename");
        let arguments = json::marshal(&Value::Array(command.arguments.unwrap())).unwrap();
        result.push_str("rename: ");
        result.push_str(&arguments);
        result.push('\n');
    }
    result
}

fn offset_of(text: &str, position: lsproto::Position) -> usize {
    let line_start: usize =
        text.split_inclusive('\n').take(position.line as usize).map(str::len).sum();
    line_start + position.character as usize
}

/// The files after applying the edit of the "Move to a new file" refactor for the range of `marker` in the first
/// of `files`: each changed or created file as a `== name ==` line followed by its new text. Empty when the
/// refactor is not offered. `invoked` marks the request as explicitly made by the user.
fn move_to_new_file(files: &[(&str, &str)], marker: &str, invoked: bool) -> String {
    let actions = request_code_actions(files, marker, Some("refactor.move.newFile"), invoked);
    let Some(action) = actions.into_iter().next() else {
        return String::new();
    };
    assert_eq!(action.title, "Move to a new file");
    let mut result = String::new();
    for change in action.edit.unwrap().document_changes.unwrap() {
        let Some(change) = change.text_document_edit else {
            continue;
        };
        let name = change.text_document.uri.0.strip_prefix("file://").unwrap().to_string();
        let mut text = files
            .iter()
            .chain([&TSCONFIG])
            .find(|&&(file, _)| file == name)
            .map_or("", |&(_, text)| text)
            .to_string();
        let original = text.clone();
        let mut edits: Vec<(usize, usize, usize, String)> = change
            .edits
            .into_iter()
            .enumerate()
            .map(|(index, edit)| {
                let edit = edit.text_edit.unwrap();
                (
                    offset_of(&original, edit.range.start),
                    offset_of(&original, edit.range.end),
                    index,
                    edit.new_text,
                )
            })
            .collect();
        edits.sort();
        for (start, end, _, new_text) in edits.into_iter().rev() {
            text.replace_range(start..end, &new_text);
        }
        result.push_str("== ");
        result.push_str(&name);
        result.push_str(" ==\n");
        result.push_str(&text);
    }
    result
}

fn range_of(text: &str, marker: &str) -> (usize, usize) {
    (text.find(marker).unwrap(), marker.len())
}

/// The "Extract Symbol" actions of kind `only` for `range` in the first of `files`, for a client that supports
/// disabled code actions: each as a `== title [kind] ==` line followed by the text after applying its edit, with
/// `/*rename*/` at the position handed to the rename command, or by `disabled: reason`.
fn extract_symbol(files: &[(&str, &str)], range: (usize, usize), only: &str, invoked: bool) -> String {
    let text = files[0].1;
    let actions = request_code_actions_at(files, range, Some(only), invoked, true);
    let mut result = String::new();
    for action in actions {
        if !action.kind.is_some_and(|kind| {
            kind.0.starts_with("refactor.extract.function")
                || kind.0.starts_with("refactor.extract.constant")
        }) {
            continue;
        }
        result.push_str("== ");
        result.push_str(&action.title);
        result.push_str(" [");
        result.push_str(action.kind.map_or("", |kind| kind.0));
        result.push_str("] ==\n");
        if let Some(disabled) = action.disabled {
            result.push_str("disabled: ");
            result.push_str(&disabled.reason);
            result.push('\n');
            continue;
        }
        let mut new_text = text.to_string();
        let mut edits: Vec<(usize, usize, usize, String)> = action
            .edit
            .unwrap()
            .changes
            .unwrap()
            .into_iter()
            .flat_map(|(_, edits)| edits)
            .enumerate()
            .map(|(index, edit)| {
                (offset_of(text, edit.range.start), offset_of(text, edit.range.end), index, edit.new_text)
            })
            .collect();
        edits.sort();
        for (start, end, _, edit_text) in edits.into_iter().rev() {
            new_text.replace_range(start..end, &edit_text);
        }
        let command = action.command.unwrap();
        assert_eq!(command.command, "editor.action.rename");
        let arguments = json::marshal(&command.arguments.unwrap()[0]).unwrap();
        let position = lsproto::Position::from_json(
            &json::unmarshal(&arguments[arguments.find(",{").unwrap() + 1..arguments.len() - 1]).unwrap(),
        )
        .unwrap();
        new_text.insert_str(offset_of(&new_text, position), "/*rename*/");
        result.push_str(&new_text);
        if !new_text.ends_with('\n') {
            result.push('\n');
        }
    }
    result
}

/// The titles and kinds of the "Extract Symbol" actions among all refactors for `range`, for a client that does
/// not support disabled code actions.
fn extract_symbol_titles(files: &[(&str, &str)], range: (usize, usize), invoked: bool) -> String {
    let mut result = String::new();
    for action in request_code_actions_at(files, range, Some("refactor"), invoked, false) {
        if action.title.starts_with("Extract") {
            result.push_str(&action.title);
            result.push_str(" [");
            result.push_str(action.kind.map_or("", |kind| kind.0));
            result.push_str("]\n");
        }
    }
    result
}

const FORCE_MODULE: (&str, &str) = (
    "/tsconfig.json",
    r#"{"compilerOptions":{"strict":true,"moduleDetection":"force"},"files":["index.ts"]}"#,
);

// TypeScript 6.0 fourslash: codeFixAwaitInSyncFunction1, codeFixAwaitInSyncFunction6 and
// codeFixAwaitInSyncFunction_all.
#[test]
fn add_async_modifier() {
    assert_eq!(
        code_actions(
            "export function a(): void {\n  await Promise.resolve(1);\n}\nexport const b = () => {\n  await Promise.resolve(2);\n};\n",
            "await Promise.resolve(1)",
            Some("quickfix"),
        ),
        concat!(
            r#"Add async modifier to containing function [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":7}},"newText":"async "},{"range":{"start":{"line":0,"character":21},"end":{"line":0,"character":25}},"newText":"Promise<void>"}]}}"#,
            "\n",
            r#"Add all missing 'async' modifiers [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":7}},"newText":"async "},{"range":{"start":{"line":0,"character":21},"end":{"line":0,"character":25}},"newText":"Promise<void>"},{"range":{"start":{"line":3,"character":17},"end":{"line":3,"character":17}},"newText":"async "}]}}"#,
        ),
    );
}

// TypeScript 6.0 fourslash: refactorInferFunctionReturnType1.
#[test]
fn infer_function_return_type() {
    assert_eq!(
        code_actions(
            "function foo(a: number) {\n  return a > 1 ? \"x\" : a;\n}\nfoo(1);\n",
            "foo",
            Some("refactor.rewrite.function.returnType"),
        ),
        r#"Infer function return type [refactor.rewrite.function.returnType] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":23},"end":{"line":0,"character":23}},"newText":": number | \"x\""}]}}"#,
    );
}

#[test]
fn infer_function_return_type_not_offered_with_annotation() {
    assert_eq!(
        code_actions(
            "function foo(a: number): number {\n  return a;\n}\n",
            "foo",
            Some("refactor.rewrite.function.returnType"),
        ),
        "",
    );
}

// TypeScript 6.0 src/services/codefixes/inferFromUsage.ts; the expected edits are this implementation's output.
#[test]
fn infer_parameter_from_usage_without_evidence() {
    assert_eq!(
        code_actions(
            "export function foo(param) { console.log(param); }\n",
            "param",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":25},"end":{"line":0,"character":25}},"newText":": any"}]}}"#,
    );
}

#[test]
fn infer_parameter_from_arithmetic() {
    assert_eq!(
        code_actions(
            "function f(x) { return x * 2; }\nf(1);\n",
            "x",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":12},"end":{"line":0,"character":12}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_parameters_from_calls() {
    assert_eq!(
        code_actions(
            "function f(x, y) { return y; }\nf(1);\nf(1, \"a\");\n",
            "x",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":12},"end":{"line":0,"character":12}},"newText":": number"},{"range":{"start":{"line":0,"character":15},"end":{"line":0,"character":15}},"newText":": string | undefined"}]}}"#,
    );
}

#[test]
fn infer_parameters_from_property_access() {
    assert_eq!(
        code_actions(
            "function f(a, m, x) {\n  a.b.c;\n  var numeric = 0;\n  numeric = m.n();\n  x.y.z;\n  x.y.z.push(0);\n  return x.y.z;\n}\n",
            "a",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":12},"end":{"line":0,"character":12}},"newText":": { b: { c: any; }; }"},{"range":{"start":{"line":0,"character":15},"end":{"line":0,"character":15}},"newText":": { n: () => number; }"},{"range":{"start":{"line":0,"character":18},"end":{"line":0,"character":18}},"newText":": { y: { z: number[]; }; }"}]}}"#,
    );
}

#[test]
fn infer_parameter_from_builtin_members() {
    assert_eq!(
        code_actions(
            "function f(x) { return x.then((v: number) => v.toFixed()); }\n",
            "x",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":12},"end":{"line":0,"character":12}},"newText":": Promise<number>"}]}}"#,
    );
}

#[test]
fn infer_rest_parameter_from_calls() {
    assert_eq!(
        code_actions(
            "function f(...rest) { return rest; }\nf(1, 2);\n",
            "...rest",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":18},"end":{"line":0,"character":18}},"newText":": number[]"}]}}"#,
    );
}

#[test]
fn infer_arrow_parameter_adds_parentheses() {
    assert_eq!(
        code_actions(
            "const g = x => x.length + 1;\ng(\"a\");\n",
            "x",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":10},"end":{"line":0,"character":10}},"newText":"("},{"range":{"start":{"line":0,"character":11},"end":{"line":0,"character":11}},"newText":": string | any[]"},{"range":{"start":{"line":0,"character":11},"end":{"line":0,"character":11}},"newText":")"}]}}"#,
    );
}

#[test]
fn infer_constructor_parameter_from_new() {
    assert_eq!(
        code_actions(
            "class C {\n  constructor(a) { a; }\n}\nnew C(\"x\");\n",
            "a)",
            Some("quickfix"),
        ),
        r#"Infer parameter types from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":1,"character":15},"end":{"line":1,"character":15}},"newText":": string"}]}}"#,
    );
}

#[test]
fn infer_variable_from_usage_at_declaration() {
    assert_eq!(
        code_actions(
            "let v;\nfunction g() { return v; }\nv = 1;\ng();\n",
            "v;",
            Some("quickfix"),
        ),
        r#"Infer type of 'v' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":5},"end":{"line":0,"character":5}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_variable_from_usage_at_use() {
    assert_eq!(
        code_actions(
            "let v;\nfunction g() { return v; }\nv = 1;\ng();\n",
            "v; }",
            Some("quickfix"),
        ),
        r#"Infer type of 'v' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":5},"end":{"line":0,"character":5}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_property_from_usage() {
    assert_eq!(
        code_actions(
            "class C {\n  p;\n  m() { this.p = 1; }\n}\nnew C();\n",
            "p",
            Some("quickfix"),
        ),
        r#"Infer type of 'p' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":1,"character":3},"end":{"line":1,"character":3}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_property_signature_from_usage() {
    assert_eq!(
        code_actions(
            "interface I {\n  p;\n}\ndeclare const i: I;\ni.p = \"a\";\n",
            "p",
            Some("quickfix"),
        ),
        r#"Infer type of 'p' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":1,"character":3},"end":{"line":1,"character":3}},"newText":": string"}]}}"#,
    );
}

#[test]
fn infer_set_accessor_parameter_from_usage() {
    assert_eq!(
        code_actions(
            "class C {\n  set s(v) { v.toFixed(); }\n}\nnew C().s = 1;\n",
            "v",
            Some("quickfix"),
        ),
        r#"Infer type of 's' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":1,"character":9},"end":{"line":1,"character":9}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_get_accessor_from_usage() {
    assert_eq!(
        code_actions(
            "declare class C {\n  get s();\n}\nconst n: number = new C().s;\nn.toFixed();\n",
            "s()",
            Some("quickfix"),
        ),
        r#"Infer type of 's' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":1,"character":9},"end":{"line":1,"character":9}},"newText":": number"}]}}"#,
    );
}

#[test]
fn infer_this_from_usage() {
    assert_eq!(
        code_actions(
            "function f() { return this.x; }\nconst o = { x: 1, f };\no.f();\n",
            "this",
            Some("quickfix"),
        ),
        r#"Infer 'this' type of 'f' from usage [quickfix] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":11},"end":{"line":0,"character":11}},"newText":"this: { x: number; f: () => any; }"}]}}"#,
    );
}

#[test]
fn infer_from_usage_not_offered_for_binding_pattern() {
    assert_eq!(
        code_actions(
            "function f({ a }) { return a; }\nf({ a: 1 });\n",
            "a",
            Some("quickfix"),
        ),
        "",
    );
}

// TypeScript 6.0 src/services/refactors/moveToNewFile.ts. The import the moved statement uses goes with it and is
// deleted from the old file; the specifier does not resolve here and is copied as written. The new file is added
// to the "files" of the tsconfig.
#[test]
fn move_to_new_file_with_import() {
    assert_eq!(
        code_actions(
            "\n      import { someFunction } from \"jsr:@denotest/types-file\";\n      export const someValue = someFunction();\n    ",
            "someValue",
            None,
        ),
        r#"Move to a new file [refactor.move.newFile] {"documentChanges":[{"textDocument":{"uri":"file:///index.ts","version":null},"edits":[{"range":{"start":{"line":1,"character":6},"end":{"line":2,"character":0}},"newText":""},{"range":{"start":{"line":2,"character":0},"end":{"line":3,"character":4}},"newText":""}]},{"textDocument":{"uri":"file:///tsconfig.json","version":null},"edits":[{"range":{"start":{"line":0,"character":54},"end":{"line":0,"character":54}},"newText":", \"./someValue.ts\""}]},{"kind":"create","uri":"file:///someValue.ts","options":{"ignoreIfExists":true}},{"textDocument":{"uri":"file:///someValue.ts","version":null},"edits":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"newText":"import { someFunction } from \"jsr:@denotest/types-file\";\n\nexport const someValue = someFunction();\n"}]}]}"#,
    );
}

// The import is split: the moved statement takes `dep` and the old file keeps `other`.
#[test]
fn move_to_new_file_moves_part_of_import() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "import { dep, other } from \"./dep\";\nexport const someValue = dep();\nother();\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
            ],
            "someValue",
            false,
        ),
        "== /index.ts ==\nimport { other } from \"./dep\";\nother();\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./someValue.ts\"]}== /someValue.ts ==\nimport { dep } from \"./dep\";\n\nexport const someValue = dep();\n",
    );
}

// The old file still calls the moved function: it is exported from the new file and imported back, and its
// leading comment and its import move with it.
#[test]
fn move_to_new_file_imports_moved_function_back() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "import { dep } from \"./dep\";\n// helper\nfunction helper(n: number) {\n  return n + dep();\n}\n\nexport const a = helper(1);\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
            ],
            "function helper",
            false,
        ),
        "== /index.ts ==\nimport { helper } from \"./helper\";\n\nexport const a = helper(1);\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./helper.ts\"]}== /helper.ts ==\nimport { dep } from \"./dep\";\n\n// helper\nexport function helper(n: number) {\n  return n + dep();\n}\n",
    );
}

// The import back goes after the imports that stay.
#[test]
fn move_to_new_file_imports_moved_function_after_remaining_import() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "import { dep, other } from \"./dep\";\nexport function f() { return dep(); }\nexport const g = f() + other();\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
            ],
            "function f",
            false,
        ),
        "== /index.ts ==\nimport { other } from \"./dep\";\nimport { f } from \"./f\";\nexport const g = f() + other();\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./f.ts\"]}== /f.ts ==\nimport { dep } from \"./dep\";\n\nexport function f() { return dep(); }\n",
    );
}

// The moved function uses a constant and an interface that stay: both get exported and the new file imports them.
#[test]
fn move_to_new_file_exports_symbols_left_behind() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "const base = 1;\ninterface Opts { x: number }\nexport function f(o: Opts) {\n  return o.x + base;\n}\n"),
            ],
            "function f",
            false,
        ),
        "== /index.ts ==\nexport const base = 1;\nexport interface Opts { x: number }\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./f.ts\"]}== /f.ts ==\nimport { Opts, base } from \".\";\n\nexport function f(o: Opts) {\n  return o.x + base;\n}\n",
    );
}

// An export list that stays re-exports the moved declarations through the import back.
#[test]
fn move_to_new_file_keeps_local_export_list() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "const a = 1;\nimport { dep } from \"./dep\";\nconst b = dep();\nexport { a, b };\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
            ],
            "const a = 1;\nimport { dep } from \"./dep\";\nconst b",
            false,
        ),
        "== /index.ts ==\nimport { a, b } from \"./a\";\n\nexport { a, b };\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./a.ts\"]}== /a.ts ==\nimport { dep } from \"./dep\";\n\nexport const a = 1;\nexport const b = dep();\n",
    );
}

// A prologue directive is copied, the header comment stays, the imports are filtered by name, the import back
// follows the file's `.ts` endings, and the indented statement is unindented except inside its template literal.
#[test]
fn move_to_new_file_default_class_with_directive_and_type_imports() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "\"use strict\";\n// header\nimport def, { dep, other, type T } from \"./dep.ts\";\nimport * as ns from \"./dep.ts\";\n  /** doc */\n  export default class C {\n    t: T = { a: dep() };\n    s = `\n    x`;\n    m() { return ns.other() + def(); }\n  } // trailing\nexport const c = new C();\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
                ("/tsconfig.json", r#"{"compilerOptions":{"strict":true,"allowImportingTsExtensions":true,"noEmit":true,"verbatimModuleSyntax":true}}"#),
            ],
            "class C",
            false,
        ),
        "== /index.ts ==\n\"use strict\";\n// header\nimport { other } from \"./dep.ts\";\nimport C from \"./C.ts\";\nexport const c = new C();\n== /C.ts ==\n\"use strict\";\nimport def, { dep, type T } from \"./dep.ts\";\nimport * as ns from \"./dep.ts\";\n\n/** doc */\nexport default class C {\n  t: T = { a: dep() };\n  s = `\n    x`;\n  m() { return ns.other() + def(); }\n} // trailing\n",
    );
}

// With verbatimModuleSyntax a type that stays is imported with `import type`.
#[test]
fn move_to_new_file_type_only_import_of_old_file() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "interface I { a: number }\ntype X = I;\nexport const v: X = { a: 1 };\nconst w = 2, y = 3;\nexport const q = { w };\n"),
                ("/tsconfig.json", r#"{"compilerOptions":{"strict":true,"verbatimModuleSyntax":true}}"#),
            ],
            "export const v: X = { a: 1 };\nconst w = 2, y = 3;\nexport const q",
            false,
        ),
        "== /index.ts ==\ninterface I { a: number }\nexport type X = I;\n== /v.ts ==\nimport type { X } from \".\";\n\nexport const v: X = { a: 1 };\nconst w = 2, y = 3;\nexport const q = { w };\n",
    );
}

// Selecting one overload moves them all.
#[test]
fn move_to_new_file_moves_all_overloads() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "export function f(a: string): string;\nexport function f(a: number): number;\nexport function f(a: any) { return a; }\nexport type U = ReturnType<typeof f>;\n"),
            ],
            "f(a: number)",
            false,
        ),
        "== /index.ts ==\nimport { f } from \"./f\";\n\nexport type U = ReturnType<typeof f>;\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./f.ts\"]}== /f.ts ==\nexport function f(a: string): string;\nexport function f(a: number): number;\nexport function f(a: any) { return a; }\n",
    );
}

// The name of the first moved declaration is taken, so the new file gets a numbered name.
#[test]
fn move_to_new_file_unique_file_name() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "export const someValue = 1;\n"),
                ("/someValue.ts", "export {};\n"),
            ],
            "someValue",
            false,
        ),
        "== /index.ts ==\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./someValue.1.ts\"]}== /someValue.1.ts ==\nexport const someValue = 1;\n",
    );
}

// Imports of the moved export in other files point at the new file.
#[test]
fn move_to_new_file_updates_imports_in_other_files() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "export function moved() { return 1; }\nexport function kept() { return 2; }\n"),
                ("/other.ts", "import { moved, kept } from \"./index\";\nimport { moved as m } from \"./index\";\nmoved(); kept(); m();\n"),
                ("/tsconfig.json", r#"{"compilerOptions":{"strict":true},"files":["index.ts","other.ts"]}"#),
            ],
            "moved",
            false,
        ),
        "== /index.ts ==\nexport function kept() { return 2; }\n== /other.ts ==\nimport { kept } from \"./index\";\nimport { moved } from \"./moved\";\nimport { moved as m } from \"./moved\";\nmoved(); kept(); m();\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\",\"other.ts\", \"./moved.ts\"]}== /moved.ts ==\nexport function moved() { return 1; }\n",
    );
}

#[test]
fn move_to_new_file_not_offered_for_imports() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "import { dep } from \"./dep\";\ndep();\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\nexport interface T { a: number }\nexport default function def() {}\n"),
            ],
            "import",
            false,
        ),
        "",
    );
}

#[test]
fn move_to_new_file_not_offered_inside_function() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "export function f() {\n  const inner = 1;\n  return inner;\n}\n"),
            ],
            "inner",
            false,
        ),
        "",
    );
}

// An explicit request inside a function moves the enclosing statement.
#[test]
fn move_to_new_file_invoked_inside_function() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "export function f() {\n  const inner = 1;\n  return inner;\n}\n"),
            ],
            "inner",
            true,
        ),
        "== /index.ts ==\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./f.ts\"]}== /f.ts ==\nexport function f() {\n  const inner = 1;\n  return inner;\n}\n",
    );
}

// A shorthand property in the moved statement takes its import along, and an export list that stays keeps its own.
#[test]
fn move_to_new_file_shorthand_property_uses_import() {
    assert_eq!(
        move_to_new_file(
            &[
                ("/index.ts", "import { dep, other } from \"./dep\";\nexport const o = { dep };\nexport { other };\n"),
                ("/dep.ts", "export function dep() { return 1; }\nexport function other() {}\n"),
            ],
            "const o",
            false,
        ),
        "== /index.ts ==\nimport { other } from \"./dep\";\nexport { other };\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./o.ts\"]}== /o.ts ==\nimport { dep } from \"./dep\";\n\nexport const o = { dep };\n",
    );
}

// A shorthand property that stays and names a moved declaration imports it back.
#[test]
fn move_to_new_file_shorthand_property_uses_moved_declaration() {
    assert_eq!(
        move_to_new_file(
            &[("/index.ts", "const moved = 1;\nexport const o = { moved };\n")],
            "const moved",
            false,
        ),
        "== /index.ts ==\nimport { moved } from \"./moved\";\n\nexport const o = { moved };\n== /tsconfig.json ==\n{\"compilerOptions\":{\"strict\":true},\"files\":[\"index.ts\", \"./moved.ts\"]}== /moved.ts ==\nexport const moved = 1;\n",
    );
}

const DOWNSTREAM: &str = "var x: { a?: number; b?: string } = {};\n";

const MODULES: (&str, &str) = (
    "/m.d.ts",
    r#"declare module "m" {
    export const a: number;
    export const b: number;
    export const x: number;
    export const y: number;
    export type T = number;
}
declare module "cjs" {
    interface Process { pid: number; on(event: string): void }
    var process: Process;
    export = process;
}
"#,
);

const FOO: (&str, &str) = (
    "/foo.ts",
    "export const a = 1;\nexport const b = 2;\nexport const c = 3;\nexport const foo = 4;\nexport default 5;\n",
);

const IMPORT_TSCONFIG: (&str, &str) = (
    "/tsconfig.json",
    r#"{"compilerOptions":{"strict":true},"files":["index.ts","m.d.ts","foo.ts"]}"#,
);

const EXPORT_TSCONFIG: (&str, &str) =
    ("/tsconfig.json", r#"{"compilerOptions":{"strict":true},"files":["index.ts","b.ts"]}"#);

fn extract_type(text: &str, marker: &str, title: &str) -> String {
    apply_refactor(&[("/index.ts", text)], marker, title, false)
}

fn convert_import(text: &str, marker: &str, title: &str, invoked: bool) -> String {
    apply_refactor(&[("/index.ts", text), MODULES, FOO, IMPORT_TSCONFIG], marker, title, invoked)
}

fn convert_export(text: &str, title: &str) -> String {
    apply_refactor(&[("/index.ts", text)], text, title, false)
}

// The request of the downstream language server test (lsp_code_actions_refactor): the whole first line, with a
// client that shows disabled actions. TypeScript 6.0 getApplicableRefactors also returns the extract type actions
// as not applicable for this range; the downstream expectation lists the first five disabled refactors only.
#[test]
fn refactors_not_applicable_with_disabled_support() {
    assert_eq!(
        refactor_list(&[("/index.ts", DOWNSTREAM)], DOWNSTREAM, "refactor", false, false, true),
        "Move to a new file [refactor.move.newFile]
Extract to function in global scope [refactor.extract.function]
Extract to constant in enclosing scope [refactor.extract.constant]
Convert default export to named export [refactor.rewrite.export.named] disabled: This file already has a default export
Convert named export to default export [refactor.rewrite.export.default] disabled: This file already has a default export
Convert namespace import to named imports [refactor.rewrite.import.named] disabled: Selection is not an import declaration.
Convert named imports to default import [refactor.rewrite.import.default] disabled: Selection is not an import declaration.
Convert named imports to namespace import [refactor.rewrite.import.namespace] disabled: Selection is not an import declaration.
Extract to type alias [refactor.extract.type] disabled: Selection is not a valid type node
Extract to interface [refactor.extract.interface] disabled: Selection is not a valid type node"
    );
}

#[test]
fn refactors_not_applicable_without_disabled_support() {
    assert_eq!(
        refactor_list(&[("/index.ts", DOWNSTREAM)], DOWNSTREAM, "refactor", false, false, false),
        "Move to a new file [refactor.move.newFile]
Extract to function in global scope [refactor.extract.function]
Extract to constant in enclosing scope [refactor.extract.constant]"
    );
}

// The second request of the downstream test: the type literal, resolved to the "Extract to interface" edit. The
// downstream client formats with two spaces, which the last assertion repeats.
#[test]
fn extract_type_downstream_edit() {
    let marker = "{ a?: number; b?: string }";
    assert_eq!(
        render_code_actions(
            request_code_actions_with(
                &[("/index.ts", DOWNSTREAM)],
                marker,
                Some("refactor.extract"),
                false,
                false,
                true,
                None
            )
            .into_iter()
            .filter(|action| {
                action.kind.is_some_and(|kind| {
                    matches!(kind.0, "refactor.extract.type" | "refactor.extract.interface")
                })
            })
            .collect()
        ),
        r#"Extract to type alias [refactor.extract.type] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"newText":"type NewType = {\n    a?: number;\n    b?: string;\n};\n\n"},{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":33}},"newText":"NewType"}]}}
Extract to interface [refactor.extract.interface] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"newText":"interface NewType {\n    a?: number;\n    b?: string;\n}\n\n"},{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":33}},"newText":"NewType"}]}}"#
    );
    assert_eq!(
        extract_type(DOWNSTREAM, marker, "Extract to interface"),
        "== /index.ts ==
interface NewType {
    a?: number;
    b?: string;
}

var x: NewType = {};
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":10}]]
"
    );
    let interface = request_code_actions_with(
        &[("/index.ts", DOWNSTREAM)],
        marker,
        Some("refactor.extract.interface"),
        false,
        false,
        false,
        Some(2),
    );
    assert_eq!(
        render_code_actions(interface),
        r#"Extract to interface [refactor.extract.interface] {"changes":{"file:///index.ts":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"newText":"interface NewType {\n  a?: number;\n  b?: string;\n}\n\n"},{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":33}},"newText":"NewType"}]}}"#
    );
}

// TypeScript 6.0 fourslash: refactorExtractType1, refactorExtractType2 and refactorExtractType3.
#[test]
fn extract_type_alias() {
    assert_eq!(
        extract_type(
            "var x: { a?: number, b?: string } = { };",
            "{ a?: number, b?: string }",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType = {
    a?: number;
    b?: string;
};

var x: NewType = { };
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
    assert_eq!(
        extract_type("var x: string = '';", "string", "Extract to type alias"),
        "== /index.ts ==
type NewType = string;

var x: NewType = '';
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
    assert_eq!(
        extract_type(
            "var x: string | number | boolean = '';",
            "string | number | boolean",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType = string | number | boolean;

var x: NewType = '';
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
}

// TypeScript 6.0 fourslash: refactorExtractType13. TypeScript expects "type NewType = boolean" without the
// semicolon there; this pins the output of this port, which keeps it.
#[test]
fn extract_type_alias_from_interface_member() {
    assert_eq!(
        extract_type(
            "interface A<T = string> {\n    a: boolean\n    b: number\n    c: T\n}",
            "boolean",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType = boolean;

interface A<T = string> {
    a: NewType
    b: number
    c: T
}
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
}

// TypeScript 6.0 fourslash: refactorExtractType34 and refactorExtractType70.
#[test]
fn extract_type_alias_with_type_parameters() {
    assert_eq!(
        extract_type(
            "type Item<T> = T extends (infer P)[] ? P : never;",
            "T extends (infer P)[] ? P : never",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType<T> = T extends (infer P)[] ? P : never;

type Item<T> = NewType<T>;
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
    assert_eq!(
        extract_type(
            "type Foo<T1, T2, T3> = {\n    fn: (a: T1, b: T2, c: T3, a1: T1, a2: T2, a3: T3) => void;\n}",
            "(a: T1, b: T2, c: T3, a1: T1, a2: T2, a3: T3) => void;",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType<T1, T2, T3> = (a: T1, b: T2, c: T3, a1: T1, a2: T2, a3: T3) => void;

type Foo<T1, T2, T3> = {
    fn: NewType<T1, T2, T3>;
}
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":5}]]
"
    );
}

// TypeScript 6.0 fourslash: refactorExtractType57.
#[test]
fn extract_type_alias_inside_block() {
    assert_eq!(
        extract_type(
            "function id<T>(x: T): T {\n    return (() => {\n        const s: typeof x = x;\n        return s;\n    })();\n}",
            "typeof x",
            "Extract to type alias"
        ),
        "== /index.ts ==
function id<T>(x: T): T {
    return (() => {
        type NewType = typeof x;

        const s: NewType = x;
        return s;
    })();
}
rename: [[\"file:///index.ts\",{\"line\":2,\"character\":13}]]
"
    );
}

// TypeScript 6.0 fourslash: refactorExtractType61.
#[test]
fn extract_interface_from_intersection() {
    assert_eq!(
        extract_type(
            "function foo(a: { a: number | string, b: string } & { c: string } & { d: boolean }) { }",
            "{ a: number | string, b: string } & { c: string } & { d: boolean }",
            "Extract to interface"
        ),
        "== /index.ts ==
interface NewType {
    a: number | string;
    b: string;
    c: string;
    d: boolean;
}

function foo(a: NewType) { }
rename: [[\"file:///index.ts\",{\"line\":0,\"character\":10}]]
"
    );
}

// Not a TypeScript fourslash case: part of a union with a single line tuple, and a name that is taken.
#[test]
fn extract_type_alias_from_part_of_union() {
    assert_eq!(
        extract_type(
            "type NewType = 1;\ntype A<T, U> = [a: T, b: U] | string | number;",
            "[a: T, b: U] | string",
            "Extract to type alias"
        ),
        "== /index.ts ==
type NewType = 1;
type NewType_1<T, U> = [a: T, b: U] | string;

type A<T, U> = NewType_1<T, U> | number;
rename: [[\"file:///index.ts\",{\"line\":1,\"character\":5}]]
"
    );
}

// TypeScript 6.0 fourslash: refactorExtractType40, refactorExtractType58 and refactorExtractType75 (with one
// interface declaration instead of the two merged ones).
#[test]
fn extract_type_not_applicable() {
    let reasons = |text: &str, marker: &str| {
        extract_type_list(&[("/index.ts", text)], marker, "refactor.extract", false, false, true)
    };
    let no_type = "Extract to type alias [refactor.extract.type] disabled: No type could be extracted from this type node
Extract to interface [refactor.extract.interface] disabled: No type could be extracted from this type node";
    assert_eq!(reasons("type A = (v: string | number) => typeof v", "typeof v"), no_type);
    assert_eq!(
        reasons(
            "interface I { f: (this: O, b: number) => true | this | false };",
            "true | this | false"
        ),
        no_type
    );
    assert_eq!(reasons("interface Foo<T extends { prop: T }> {}", "T }"), no_type);
    assert_eq!(
        extract_type_list(
            &[("/index.ts", "type A = (v: string | number) => typeof v")],
            "typeof v",
            "refactor.extract",
            false,
            false,
            false
        ),
        ""
    );
}

// TypeScript 6.0 fourslash: refactorExtractTypeForTriggerReason1 (an empty span needs an explicit request).
#[test]
fn extract_type_empty_span_needs_invocation() {
    let files = [("/index.ts", "var x: string = '';")];
    assert_eq!(refactor_list(&files, "string", "refactor.extract", false, true, false), "");
    assert_eq!(
        refactor_list(&files, "string", "refactor.extract", true, true, false),
        "Extract to type alias [refactor.extract.type]"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namedToNamespace (the indented "m_1.y" is GH#23781 there too).
#[test]
fn convert_named_imports_to_namespace_import() {
    let text = r#"import { x, y as z, T } from "m";
const m = 0;
const o = { x };
export { x }; // Need a named import for this
z;
const n: T = 0;"#;
    assert_eq!(
        convert_import(
            text,
            r#"import { x, y as z, T } from "m";"#,
            "Convert named imports to namespace import",
            false
        ),
        r#"== /index.ts ==
import * as m_1 from "m";
import { x } from "m";
const m = 0;
const o = { x: m_1.x };
export { x }; // Need a named import for this
    m_1.y;
const n: m_1.T = 0;
"#
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namedToNamespace1, refactorConvertImport_namedToNamespace2
// and refactorConvertImport_namedToNamespace5.
#[test]
fn convert_named_imports_to_namespace_import_names() {
    assert_eq!(
        convert_import(
            "import { a, b, foo } from \"./foo\";\na;\nb;\nfoo;",
            "import { a, b, foo } from \"./foo\";",
            "Convert named imports to namespace import",
            false
        ),
        "== /index.ts ==
import * as foo from \"./foo\";
foo.a;
foo.b;
foo.foo;
"
    );
    assert_eq!(
        convert_import(
            "import foo, { a, b, c as d } from \"./foo\";\na;\nb;\nd;\nfoo;\nexport default a;\nexport { b };\nexport { d };\nexport { foo };",
            "{ a, b, c as d }",
            "Convert named imports to namespace import",
            true
        ),
        "== /index.ts ==
import foo, * as foo_1 from \"./foo\";
import { b, c as d } from \"./foo\";
foo_1.a;
foo_1.b;
foo_1.c;
foo;
export default foo_1.a;
export { b };
export { d };
export { foo };
"
    );
    assert_eq!(
        convert_import(
            "import { a, b, foo } from \"./foo\";\na;\nb;\nfoo;\nexport { foo };\nexport { foo as bar };",
            "import { a, b, foo } from \"./foo\";",
            "Convert named imports to namespace import",
            false
        ),
        "== /index.ts ==
import * as foo_1 from \"./foo\";
import { foo } from \"./foo\";
foo_1.a;
foo_1.b;
foo_1.foo;
export { foo };
export { foo as bar };
"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namedToNamespace3, with single quotes to show that the module
// specifier of the kept import is copied as written.
#[test]
fn convert_named_imports_to_namespace_import_name_conflict_in_scope() {
    assert_eq!(
        convert_import(
            "import { a, b } from './foo';\na;\nb;\nfunction newScope() {\n    const foo = \"foo\";\n    foo;\n    return a;\n}\nnewScope();\nexport { b };",
            "import { a, b } from './foo'",
            "Convert named imports to namespace import",
            true
        ),
        "== /index.ts ==
import * as foo_1 from './foo';
import { b } from './foo';
foo_1.a;
foo_1.b;
function newScope() {
    const foo = \"foo\";
    foo;
    return foo_1.a;
}
newScope();
export { b };
"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namespaceToNamed1 and refactorConvertImport_useDefault.
#[test]
fn convert_namespace_import_to_named_imports() {
    assert_eq!(
        convert_import(
            "import * as m from \"m\";\nconst a = 0;\nm.a;\nm.b;",
            "import * as m from \"m\";",
            "Convert namespace import to named imports",
            false
        ),
        "== /index.ts ==
import { a as a_1, b } from \"m\";
const a = 0;
a_1;
b;
"
    );
    assert_eq!(
        convert_import(
            "import * as m from \"m\";\nm();",
            "import * as m from \"m\";",
            "Convert namespace import to named imports",
            false
        ),
        "== /index.ts ==
import m from \"m\";
m();
"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namespaceToNamed_namespaceUsed, which sets
// allowSyntheticDefaultImports to false and keeps the namespace import. That setting is a removed option here,
// so the namespace becomes a default import, as TypeScript does when the option is on.
#[test]
fn convert_namespace_import_to_named_imports_namespace_used() {
    assert_eq!(
        convert_import(
            "import * as m from \"m\";\nm.a;\nm;",
            "import * as m from \"m\";",
            "Convert namespace import to named imports",
            false
        ),
        "== /index.ts ==
import m, { a } from \"m\";
a;
m;
"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_namedToDefault1.
#[test]
fn convert_named_imports_to_default_import() {
    let files = [
        ("/index.ts", "import { pid, on } from \"cjs\";\non(\"message\");\nconsole.log(pid);"),
        MODULES,
        FOO,
        IMPORT_TSCONFIG,
    ];
    assert_eq!(
        refactor_list(
            &files,
            "import { pid, on } from \"cjs\";",
            "refactor.rewrite.import",
            false,
            false,
            true
        ),
        "Convert named imports to default import [refactor.rewrite.import.default]"
    );
    assert_eq!(
        apply_refactor(
            &files,
            "import { pid, on } from \"cjs\";",
            "Convert named imports to default import",
            false
        ),
        "== /index.ts ==
import cjs from \"cjs\";
cjs.on(\"message\");
console.log(cjs.pid);
"
    );
    assert_eq!(
        refactor_list(
            &[("/index.ts", "import { a } from \"m\";\na;"), MODULES, FOO, IMPORT_TSCONFIG],
            "import { a } from \"m\";",
            "refactor.rewrite.import",
            false,
            false,
            true
        ),
        "Convert named imports to namespace import [refactor.rewrite.import.namespace]"
    );
}

// TypeScript 6.0 fourslash: refactorConvertImport_notAtDefaultName and refactorConvertImportForTriggerReason1;
// the reasons are those of getImportConversionInfo.
#[test]
fn convert_import_not_applicable() {
    let list = |text: &str, marker: &str, invoked: bool, cursor: bool, disabled_support: bool| {
        refactor_list(
            &[("/index.ts", text), MODULES, FOO, IMPORT_TSCONFIG],
            marker,
            "refactor.rewrite.import",
            invoked,
            cursor,
            disabled_support,
        )
    };
    let text = "import d, * as n from \"m\";";
    assert_eq!(list(text, "d", false, false, false), "");
    assert_eq!(list(text, "d, ", false, true, false), "");
    assert_eq!(
        list(text, "d, ", true, true, false),
        "Convert namespace import to named imports [refactor.rewrite.import.named]"
    );
    assert_eq!(
        list("import \"m\";", "import \"m\";", false, false, true),
        "Convert namespace import to named imports [refactor.rewrite.import.named] disabled: Could not find import clause
Convert named imports to default import [refactor.rewrite.import.default] disabled: Could not find import clause
Convert named imports to namespace import [refactor.rewrite.import.namespace] disabled: Could not find import clause"
    );
    assert_eq!(
        list("import d from \"m\";", "import d from \"m\";", false, false, true),
        "Convert namespace import to named imports [refactor.rewrite.import.named] disabled: Could not find namespace import or named imports
Convert named imports to default import [refactor.rewrite.import.default] disabled: Could not find namespace import or named imports
Convert named imports to namespace import [refactor.rewrite.import.namespace] disabled: Could not find namespace import or named imports"
    );
    assert_eq!(
        list(
            "import * as m from \"m\";\nm.a;\nm.b;",
            "import * as m from \"m\";\nm.a;",
            false,
            false,
            true
        ),
        ""
    );
}

// TypeScript 6.0 fourslash: refactorConvertExport_defaultToNamed, with an import that has named bindings and an
// import type added.
#[test]
fn convert_default_export_to_named_export() {
    let importer = r#"import f from "./index";
import { default as f } from "./index";
import { default as g } from "./index";
import f, * as a from "./index";

export { default } from "./index";
export { default as f } from "./index";
export { default as i } from "./index";

import * as a from "./index";
a.default();
import f, { other } from "./index";
type X = import("./index").default;"#;
    assert_eq!(
        apply_refactor(
            &[
                ("/index.ts", "export default function f() {}\nexport const other = 1;"),
                ("/b.ts", importer),
                EXPORT_TSCONFIG
            ],
            "export default function f() {}",
            "Convert default export to named export",
            false
        ),
        r#"== /index.ts ==
export function f() {}
export const other = 1;
== /b.ts ==
import { f } from "./index";
import { f } from "./index";
import { f as g } from "./index";
import * as a from "./index";
import { f } from "./index";

export { f as default } from "./index";
export { f } from "./index";
export { f as i } from "./index";

import * as a from "./index";
a.f();
import { other, f } from "./index";
type X = import("./index").f;
"#
    );
}

// TypeScript 6.0 fourslash: refactorConvertExport_namedToDefault1.
#[test]
fn convert_named_export_to_default_export() {
    let importer = r#"import { f } from "./index";
import { f as g } from "./index";
import { f, other } from "./index";

export { f } from "./index";
export { f as i } from "./index";
export { f as default } from "./index";

import * as a from "./index";
a.f();"#;
    assert_eq!(
        apply_refactor(
            &[
                ("/index.ts", "export function f() {}\nexport const other = 1;"),
                ("/b.ts", importer),
                EXPORT_TSCONFIG
            ],
            "export function f() {}",
            "Convert named export to default export",
            false
        ),
        r#"== /index.ts ==
export default function f() {}
export const other = 1;
== /b.ts ==
import f from "./index";
import g from "./index";
import f, { other } from "./index";

export { default as f } from "./index";
export { default as i } from "./index";
export { default } from "./index";

import * as a from "./index";
a.default();
"#
    );
}

// TypeScript 6.0 fourslash: refactorConvertExport_exportNodeKinds and refactorConvertExport_namedToDefault2.
#[test]
fn convert_named_export_to_default_export_node_kinds() {
    let convert = |text: &str| convert_export(text, "Convert named export to default export");
    assert_eq!(
        convert("export function f() {}"),
        "== /index.ts ==\nexport default function f() {}\n"
    );
    assert_eq!(convert("export class C {}"), "== /index.ts ==\nexport default class C {}\n");
    assert_eq!(
        convert("export interface I {}"),
        "== /index.ts ==\nexport default interface I {}\n"
    );
    assert_eq!(
        convert("export const enum E {}"),
        "== /index.ts ==\nconst enum E {}\nexport default E;\n"
    );
    assert_eq!(
        convert("export namespace N {}"),
        "== /index.ts ==\nnamespace N {}\n\nexport default N;\n"
    );
    assert_eq!(
        convert("export type T = number;"),
        "== /index.ts ==\ntype T = number;\nexport default T;\n"
    );
    assert_eq!(convert("export const x = 0;"), "== /index.ts ==\nexport default 0;\n");
    assert_eq!(convert("export const x;"), "");
    assert_eq!(
        convert("export const x = 0;\nx;"),
        "== /index.ts ==\nconst x = 0;\nexport default x;\nx;\n"
    );
    assert_eq!(
        convert("export const fn: (n: number) => number = (n) => 1;"),
        "== /index.ts ==\nconst fn: (n: number) => number = (n) => 1;\nexport default fn;\n"
    );
    let text = "export const f = () => {
    return class C {
        constructor(@Foo() param: any) { }
    }
}
function Foo(...args: any[]): any {}";
    assert_eq!(
        apply_refactor(
            &[("/index.ts", text)],
            &text[..text.find("\nfunction Foo").unwrap()],
            "Convert named export to default export",
            false
        ),
        "== /index.ts ==
export default () => {
    return class C {
        constructor(@Foo() param: any) { }
    }
}
function Foo(...args: any[]): any {}
"
    );
}

// TypeScript 6.0 fourslash: refactorConvertExport_ambientModule.
#[test]
fn convert_default_export_to_named_export_in_ambient_module() {
    assert_eq!(
        apply_refactor(
            &[
                (
                    "/index.ts",
                    "declare module \"foo\" {\n    export default function foo(): void;\n}"
                ),
                ("/b.ts", "import foo from \"foo\";"),
                EXPORT_TSCONFIG
            ],
            "export default function foo(): void;",
            "Convert default export to named export",
            false
        ),
        "== /index.ts ==
declare module \"foo\" {
    export function foo(): void;
}
== /b.ts ==
import { foo } from \"foo\";
"
    );
}

// Not a TypeScript fourslash case: "export default x" becomes an export list.
#[test]
fn convert_default_export_assignment_to_named_export() {
    assert_eq!(
        apply_refactor(
            &[("/index.ts", "const x = 1;\nexport default x;")],
            "export default x;",
            "Convert default export to named export",
            false
        ),
        "== /index.ts ==\nconst x = 1;\nexport { x };\n"
    );
}

// TypeScript 6.0 fourslash: refactorConvertExport_namedToDefault_alreadyHasDefault,
// refactorConvertExport_onlyValidIdentifiers and refactorConvertExportForTriggerReason; the reasons are those of
// getInfo.
#[test]
fn convert_export_not_applicable() {
    let list = |text: &str, marker: &str, invoked: bool, cursor: bool, disabled_support: bool| {
        refactor_list(
            &[("/index.ts", text)],
            marker,
            "refactor.rewrite.export",
            invoked,
            cursor,
            disabled_support,
        )
    };
    let text = "export function f() {}\nexport default function g() {}";
    assert_eq!(list(text, "export function f() {}", false, false, false), "");
    assert_eq!(
        list(text, "export function f() {}", false, false, true),
        "Convert default export to named export [refactor.rewrite.export.named] disabled: This file already has a default export
Convert named export to default export [refactor.rewrite.export.default] disabled: This file already has a default export"
    );
    assert_eq!(
        list("export default 1;", "export default 1;", false, false, true),
        "Convert default export to named export [refactor.rewrite.export.named] disabled: Can only convert named export
Convert named export to default export [refactor.rewrite.export.default] disabled: Can only convert named export"
    );
    assert_eq!(
        list("function f() {\n    const x = 1;\n}", "const x = 1;", false, false, true),
        "Convert default export to named export [refactor.rewrite.export.named] disabled: Could not find export statement
Convert named export to default export [refactor.rewrite.export.default] disabled: Could not find export statement"
    );
    assert_eq!(
        list("export function f() {}", "function", false, true, true),
        "Convert default export to named export [refactor.rewrite.export.named] disabled: Could not find export statement
Convert named export to default export [refactor.rewrite.export.default] disabled: Could not find export statement"
    );
    assert_eq!(
        list("export function f() {}", "function", true, true, false),
        "Convert named export to default export [refactor.rewrite.export.default]"
    );
}

// Not a TypeScript case: the whole line of a variable statement is refined to its only initializer
// (refineNode), so both a function and a constant are offered, as TypeScript 6.0 does.
#[test]
fn extract_symbol_whole_variable_statement() {
    let text = "var x: { a?: number; b?: string } = {};\n";
    assert_eq!(
        extract_symbol_titles(&[("/index.ts", text), FORCE_MODULE], (0, text.len()), false),
        r"Extract to function in module scope [refactor.extract.function]
Extract to constant in enclosing scope [refactor.extract.constant]
"
    );
}

// The edits of the case above.
#[test]
fn extract_symbol_whole_variable_statement_edits() {
    let text = "var x: { a?: number; b?: string } = {};\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text), FORCE_MODULE], (0, text.len()), "refactor.extract", false),
        r"== Extract to function in module scope [refactor.extract.function] ==
var x: { a?: number; b?: string } = /*rename*/newFunction();

function newFunction(): { a?: number; b?: string; } {
    return {};
}
== Extract to constant in enclosing scope [refactor.extract.constant] ==
const newLocal = {};
var x: { a?: number; b?: string } = /*rename*/newLocal;
"
    );
}

// Not a TypeScript case: a statement range has no constant extraction, and the disabled action is only
// reported to a client that supports it.
#[test]
fn extract_symbol_statements_without_disabled_support() {
    let text = "interface A {\n  a: string;\n}\n\ninterface B {\n  b: string;\n}\n\nclass AB implements A, B {\n  a = \"a\";\n  b = \"b\";\n}\n\nnew AB().a;\n";
    assert_eq!(
        extract_symbol_titles(&[("/index.ts", text), FORCE_MODULE], (0, text.len()), false),
        r"Extract to function in module scope [refactor.extract.function]
"
    );
}

// The case above for a client that supports disabled actions.
#[test]
fn extract_symbol_statements_with_disabled_support() {
    let text = "interface A {\n  a: string;\n}\n\ninterface B {\n  b: string;\n}\n\nclass AB implements A, B {\n  a = \"a\";\n  b = \"b\";\n}\n\nnew AB().a;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text), FORCE_MODULE], (0, text.len()), "refactor.extract", false),
        r#"== Extract to function in module scope [refactor.extract.function] ==
/*rename*/newFunction();

function newFunction() {
    interface A {
        a: string;
    }
    interface B {
        b: string;
    }
    class AB implements A, B {
        a = "a";
        b = "b";
    }
    new AB().a;
}
== Extract to constant in enclosing scope [refactor.extract.constant] ==
disabled: expression expected.
"#
    );
}

// TypeScript 6.0 unit test extractRanges.ts: a class or function declared in a global file cannot be extracted.
#[test]
fn extract_symbol_global_class_not_visible() {
    let text = "interface A {\n  a: string;\n}\n\ninterface B {\n  b: string;\n}\n\nclass AB implements A, B {\n  a = \"a\";\n  b = \"b\";\n}\n\nnew AB().a;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], (0, text.len()), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Function will not visible in the new scope.
== Extract constant [refactor.extract.constant] ==
disabled: Function will not visible in the new scope.
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_TopLevel.
#[test]
fn extract_constant_top_level() {
    let text = "let x = 1;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
const newLocal = 1;
let x = /*rename*/newLocal;
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_Namespace.
#[test]
fn extract_constant_namespace() {
    let text = "namespace N {\n    let x = 1;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
namespace N {
    const newLocal = 1;
    let x = /*rename*/newLocal;
}
== Extract to constant in global scope [refactor.extract.constant] ==
const newLocal = 1;
namespace N {
    let x = /*rename*/newLocal;
}
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_Class.
#[test]
fn extract_constant_class() {
    let text = "class C {\n    x = 1;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1"), "refactor.extract.constant", false),
        r"== Extract to readonly field in class 'C' [refactor.extract.constant] ==
class C {
    private readonly newProperty = 1;

    x = this./*rename*/newProperty;
}
== Extract to constant in global scope [refactor.extract.constant] ==
const newLocal = 1;
class C {
    x = /*rename*/newLocal;
}
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_Method.
#[test]
fn extract_constant_method() {
    let text = "class C {\n    M() {\n        let x = 1;\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
class C {
    M() {
        const newLocal = 1;
        let x = /*rename*/newLocal;
    }
}
== Extract to readonly field in class 'C' [refactor.extract.constant] ==
class C {
    private readonly newProperty = 1;

    M() {
        let x = this./*rename*/newProperty;
    }
}
== Extract to constant in global scope [refactor.extract.constant] ==
const newLocal = 1;
class C {
    M() {
        let x = /*rename*/newLocal;
    }
}
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_ClassInsertionPosition and the static
// property cases.
#[test]
fn extract_constant_static_region() {
    let text = "class C {\n    a = 1;\n    static b = 2 + 3;\n    M() { }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "2 + 3"), "refactor.extract.constant", false),
        r"== Extract to readonly field in class 'C' [refactor.extract.constant] ==
class C {
    a = 1;
    private static readonly newProperty = 2 + 3;

    static b = C./*rename*/newProperty;
    M() { }
}
== Extract to constant in global scope [refactor.extract.constant] ==
const newLocal = 2 + 3;
class C {
    a = 1;
    static b = /*rename*/newLocal;
    M() { }
}
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_ExpressionStatement.
#[test]
fn extract_constant_expression_statement() {
    let text = "function F() {\n    \"hello\";\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "\"hello\";"), "refactor.extract.constant", false),
        r#"== Extract to constant in enclosing scope [refactor.extract.constant] ==
function F() {
    const /*rename*/newLocal = "hello";
}
== Extract to constant in global scope [refactor.extract.constant] ==
const /*rename*/newLocal = "hello";
function F() {
}
"#
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_VariableList_Const.
#[test]
fn extract_constant_variable_list() {
    let text = "const a = 1, b = a + 1;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "a + 1"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
const a = 1, newLocal = a + 1, b = /*rename*/newLocal;
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_PropertyName.
#[test]
fn extract_constant_property_name() {
    let text = "const x = { y: { z() { } } };\nx.y.z();\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "x.y"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
const x = { y: { z() { } } };
const y = x.y;
/*rename*/y.z();
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_ContextualType_Lambda.
#[test]
fn extract_constant_contextual_lambda() {
    let text = "const myObj: { member(x: number, y: string): void } = {\n    member: (x, y) => x + y,\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "(x, y) => x + y"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
const newLocal = (x: number, y: string): string => x + y;
const myObj: { member(x: number, y: string): void } = {
    member: /*rename*/newLocal,
}
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstant_RepeatedSubstitution.
#[test]
fn extract_constant_repeated_substitution() {
    let text = "namespace X {\n    export const j = 10;\n    export const y = j * j;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "j * j"), "refactor.extract.constant", false),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
namespace X {
    export const j = 10;
    const newLocal = j * j;
    export const y = /*rename*/newLocal;
}
== Extract to constant in global scope [refactor.extract.constant] ==
const newLocal = X.j * X.j;
namespace X {
    export const j = 10;
    export const y = /*rename*/newLocal;
}
"
    );
}

// TypeScript 6.0 fourslash: extract-const_triggerReason_invoked (an invoked cursor request extracts the
// nearest expression that is not an operand of a binary expression).
#[test]
fn extract_constant_cursor() {
    let text = "const a = 1 + 2 * 3;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], (text.find('2').unwrap(), 0), "refactor.extract.constant", true),
        r"== Extract to constant in enclosing scope [refactor.extract.constant] ==
const newLocal = 1 + 2 * 3;
const a = /*rename*/newLocal;
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction1.
#[test]
fn extract_function_writes_and_return() {
    let text = "namespace A {\n    let x = 1;\n    function foo() {\n    }\n    namespace B {\n        function a() {\n            let a = 1;\n\n            let y = 5;\n            let z = x;\n            a = y;\n            foo();\n        }\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "let y = 5;\n            let z = x;\n            a = y;\n            foo();"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'a' [refactor.extract.function] ==
namespace A {
    let x = 1;
    function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            /*rename*/newFunction();

            function newFunction() {
                let y = 5;
                let z = x;
                a = y;
                foo();
            }
        }
    }
}
== Extract to function in namespace 'B' [refactor.extract.function] ==
namespace A {
    let x = 1;
    function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            a = /*rename*/newFunction(a);
        }

        function newFunction(a: number) {
            let y = 5;
            let z = x;
            a = y;
            foo();
            return a;
        }
    }
}
== Extract to function in namespace 'A' [refactor.extract.function] ==
namespace A {
    let x = 1;
    function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            a = /*rename*/newFunction(a);
        }
    }

    function newFunction(a: number) {
        let y = 5;
        let z = x;
        a = y;
        foo();
        return a;
    }
}
== Extract to function in global scope [refactor.extract.function] ==
namespace A {
    let x = 1;
    function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            a = /*rename*/newFunction(x, a, foo);
        }
    }
}

function newFunction(x: number, a: number, foo: () => void) {
    let y = 5;
    let z = x;
    a = y;
    foo();
    return a;
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction5.
#[test]
fn extract_function_return_value_and_write() {
    let text = "namespace A {\n    let x = 1;\n    export function foo() {\n    }\n    namespace B {\n        function a() {\n            let a = 1;\n\n            let y = 5;\n            let z = x;\n            a = y;\n            return foo();\n        }\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "let y = 5;\n            let z = x;\n            a = y;\n            return foo();"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'a' [refactor.extract.function] ==
namespace A {
    let x = 1;
    export function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            return /*rename*/newFunction();

            function newFunction() {
                let y = 5;
                let z = x;
                a = y;
                return foo();
            }
        }
    }
}
== Extract to function in namespace 'B' [refactor.extract.function] ==
namespace A {
    let x = 1;
    export function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            let __return;
            ({ __return, a } = /*rename*/newFunction(a));
            return __return;
        }

        function newFunction(a: number) {
            let y = 5;
            let z = x;
            a = y;
            return { __return: foo(), a };
        }
    }
}
== Extract to function in namespace 'A' [refactor.extract.function] ==
namespace A {
    let x = 1;
    export function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            let __return;
            ({ __return, a } = /*rename*/newFunction(a));
            return __return;
        }
    }

    function newFunction(a: number) {
        let y = 5;
        let z = x;
        a = y;
        return { __return: foo(), a };
    }
}
== Extract to function in global scope [refactor.extract.function] ==
namespace A {
    let x = 1;
    export function foo() {
    }
    namespace B {
        function a() {
            let a = 1;

            let __return;
            ({ __return, a } = /*rename*/newFunction(x, a));
            return __return;
        }
    }
}

function newFunction(x: number, a: number) {
    let y = 5;
    let z = x;
    a = y;
    return { __return: A.foo(), a };
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_RepeatedSubstitution.
#[test]
fn extract_function_expression_with_substitution() {
    let text = "namespace X {\n    export const j = 10;\n    export const y = j * j;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "j * j"), "refactor.extract.function", false),
        r"== Extract to function in namespace 'X' [refactor.extract.function] ==
namespace X {
    export const j = 10;
    export const y = /*rename*/newFunction();

    function newFunction() {
        return j * j;
    }
}
== Extract to function in global scope [refactor.extract.function] ==
namespace X {
    export const j = 10;
    export const y = /*rename*/newFunction();
}

function newFunction() {
    return X.j * X.j;
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction17 and extractFunction20 (type parameters
// of the enclosing declarations are passed on, in declaration order).
#[test]
fn extract_function_type_parameters() {
    let text = "class C<T1, T2> {\n    M<U extends T1>(t1: T1, t2: T2, u: U) {\n        return [t1, u];\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "[t1, u]"), "refactor.extract.function", false),
        r"== Extract to inner function in method 'M' [refactor.extract.function] ==
class C<T1, T2> {
    M<U extends T1>(t1: T1, t2: T2, u: U) {
        return /*rename*/newFunction();

        function newFunction() {
            return [t1, u];
        }
    }
}
== Extract to method in class 'C' [refactor.extract.function] ==
class C<T1, T2> {
    M<U extends T1>(t1: T1, t2: T2, u: U) {
        return this./*rename*/newMethod<U>(t1, u);
    }

    private newMethod<U extends T1>(t1: T1, u: U) {
        return [t1, u];
    }
}
== Extract to function in global scope [refactor.extract.function] ==
class C<T1, T2> {
    M<U extends T1>(t1: T1, t2: T2, u: U) {
        return /*rename*/newFunction<T1, U>(t1, u);
    }
}

function newFunction<T1, U extends T1>(t1: T1, u: U) {
    return [t1, u];
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction13 style await handling.
#[test]
fn extract_function_async() {
    let text = "export async function f(p: Promise<number>) {\n    const n = await p;\n    console.log(n);\n    return n;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "const n = await p;\n    console.log(n);"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'f' [refactor.extract.function] ==
export async function f(p: Promise<number>) {
    const n = await /*rename*/newFunction();
    return n;

    async function newFunction() {
        const n = await p;
        console.log(n);
        return n;
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export async function f(p: Promise<number>) {
    const n = await /*rename*/newFunction(p);
    return n;
}

async function newFunction(p: Promise<number>) {
    const n = await p;
    console.log(n);
    return n;
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: yield in the range makes a generator called with yield*.
#[test]
fn extract_function_generator() {
    let text = "export function* g(n: number) {\n    let i = 0;\n    yield n + 1;\n    i++;\n    return i;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "yield n + 1;"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'g' [refactor.extract.function] ==
export function* g(n: number) {
    let i = 0;
    yield* /*rename*/newFunction();
    i++;
    return i;

    function* newFunction() {
        yield n + 1;
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export function* g(n: number) {
    let i = 0;
    yield* /*rename*/newFunction(n);
    i++;
    return i;
}

function* newFunction(n: number) {
    yield n + 1;
}
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: writes to outer references are not supported in generators.
#[test]
fn extract_function_generator_write() {
    let text = "export function* g(n: number) {\n    let i = 0;\n    yield n + 1;\n    i++;\n    return i;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "yield n + 1;\n    i++;"), "refactor.extract", false),
        r"== Extract to inner function in function 'g' [refactor.extract.function] ==
disabled: Cannot extract range containing writes to references located outside of the target range in generators.
== Extract to constant in enclosing scope [refactor.extract.constant] ==
disabled: expression expected.
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_ThisInClass style (a range using this in a
// class is only extracted to the containing function or the class).
#[test]
fn extract_function_this_in_method() {
    let text = "export class C {\n    a = 1;\n    static s() {\n        return 1 + 2;\n    }\n    M(p: number) {\n        return this.a + p;\n    }\n    N() { }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "this.a + p"), "refactor.extract.function", false),
        r"== Extract to inner function in method 'M' [refactor.extract.function] ==
export class C {
    a = 1;
    static s() {
        return 1 + 2;
    }
    M(p: number) {
        return /*rename*/newFunction();

        function newFunction() {
            return this.a + p;
        }
    }
    N() { }
}
== Extract to method in class 'C' [refactor.extract.function] ==
export class C {
    a = 1;
    static s() {
        return 1 + 2;
    }
    M(p: number) {
        return this./*rename*/newMethod(p);
    }
    private newMethod(p: number) {
        return this.a + p;
    }

    N() { }
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: a range in a static method is extracted to a static method.
#[test]
fn extract_function_static_method() {
    let text = "export class C {\n    a = 1;\n    static s() {\n        return 1 + 2;\n    }\n    M(p: number) {\n        return this.a + p;\n    }\n    N() { }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1 + 2"), "refactor.extract.function", false),
        r"== Extract to inner function in method 's' [refactor.extract.function] ==
export class C {
    a = 1;
    static s() {
        return /*rename*/newFunction();

        function newFunction() {
            return 1 + 2;
        }
    }
    M(p: number) {
        return this.a + p;
    }
    N() { }
}
== Extract to method in class 'C' [refactor.extract.function] ==
export class C {
    a = 1;
    static s() {
        return C./*rename*/newMethod();
    }
    private static newMethod() {
        return 1 + 2;
    }

    M(p: number) {
        return this.a + p;
    }
    N() { }
}
== Extract to function in module scope [refactor.extract.function] ==
export class C {
    a = 1;
    static s() {
        return /*rename*/newFunction();
    }
    M(p: number) {
        return this.a + p;
    }
    N() { }
}

function newFunction() {
    return 1 + 2;
}
"
    );
}

// TypeScript 6.0 fourslash: extract-method_thisParam (this of a function becomes a this parameter, and the
// call goes through call).
#[test]
fn extract_function_this_in_function() {
    let text = "export function h(this: { v: number }, k: number) {\n    return this.v + k;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "this.v + k"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'h' [refactor.extract.function] ==
export function h(this: { v: number }, k: number) {
    return /*rename*/newFunction.call(this);

    function newFunction(this: { v: number; }) {
        return this.v + k;
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export function h(this: { v: number }, k: number) {
    return /*rename*/newFunction.call(this, k);
}

function newFunction(this: { v: number; }, k: number) {
    return this.v + k;
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_VariableDeclaration_Multiple and
// extractFunction_VariableDeclaration_Writes_Let.
#[test]
fn extract_function_exposed_variables() {
    let text = "export function m(k: number) {\n    let a = 1;\n    const d: number = a + k;\n    const e = d + 1;\n    a++;\n    return e + a + d;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "const d: number = a + k;\n    const e = d + 1;"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'm' [refactor.extract.function] ==
export function m(k: number) {
    let a = 1;
    const { e, d }: { e: number; d: number; } = /*rename*/newFunction();
    a++;
    return e + a + d;

    function newFunction() {
        const d: number = a + k;
        const e = d + 1;
        return { e, d };
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export function m(k: number) {
    let a = 1;
    const { e, d }: { e: number; d: number; } = /*rename*/newFunction(a, k);
    a++;
    return e + a + d;
}

function newFunction(a: number, k: number) {
    const d: number = a + k;
    const e = d + 1;
    return { e, d };
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_VariableDeclaration_Writes_Const_NoType.
#[test]
fn extract_function_exposed_variable_with_write() {
    let text = "export function m(k: number) {\n    let a = 1;\n    const d: number = a + k;\n    const e = d + 1;\n    a++;\n    return e + a + d;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "const e = d + 1;\n    a++;"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'm' [refactor.extract.function] ==
export function m(k: number) {
    let a = 1;
    const d: number = a + k;
    const e = /*rename*/newFunction();
    return e + a + d;

    function newFunction() {
        const e = d + 1;
        a++;
        return e;
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export function m(k: number) {
    let a = 1;
    const d: number = a + k;
    let e;
    ({ e, a } = /*rename*/newFunction(d, a));
    return e + a + d;
}

function newFunction(d: number, a: number) {
    const e = d + 1;
    a++;
    return { e, a };
}
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_ContextualType style (the contextual type of
// an extracted expression becomes the return type).
#[test]
fn extract_function_contextual_return_type() {
    let text = "export const cb: (s: string) => number = s => s.length;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "s => s.length"), "refactor.extract", false),
        r"== Extract to function in module scope [refactor.extract.function] ==
export const cb: (s: string) => number = /*rename*/newFunction();

function newFunction(): (s: string) => number {
    return s => s.length;
}
== Extract to constant in enclosing scope [refactor.extract.constant] ==
const newLocal = (s: string): number => s.length;
export const cb: (s: string) => number = /*rename*/newLocal;
"
    );
}

// TypeScript 6.0 unit test extractFunctions.ts: extractFunction_PreserveTrivia style (comments around the
// range stay at the call).
#[test]
fn extract_function_keeps_comments_outside() {
    let text = "export function f(a: number) {\n    let b = 1;\n    // c\n    b = a + b; /* t */\n    return b;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "b = a + b;"), "refactor.extract.function", false),
        r"== Extract to inner function in function 'f' [refactor.extract.function] ==
export function f(a: number) {
    let b = 1;
    // c
    /*rename*/newFunction(); /* t */
    return b;

    function newFunction() {
        b = a + b;
    }
}
== Extract to function in module scope [refactor.extract.function] ==
export function f(a: number) {
    let b = 1;
    // c
    b = /*rename*/newFunction(b, a); /* t */
    return b;
}

function newFunction(b: number, a: number) {
    b = a + b; /* t */
    return b;
}
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: extractRangeFailed9 (an empty range that was not invoked).
#[test]
fn extract_symbol_empty_range() {
    let text = "var x = (1 + 2);\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], (text.find('1').unwrap(), 0), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract empty range.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract empty range.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: extractRangeFailed1.
#[test]
fn extract_symbol_conditional_return() {
    let text = "namespace A {\n    function f() {\n        let x = 1;\n        if (x) {\n            return;\n        }\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "let x = 1;\n        if (x) {\n            return;\n        }"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract range containing conditional return statement.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract range containing conditional return statement.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: extractRangeFailed7.
#[test]
fn extract_symbol_conditional_break() {
    let text = "function test(x: number) {\n    while (x) {\n        x--;\n        break;\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "break;"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract range containing conditional break or continue statements.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract range containing conditional break or continue statements.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: extractRangeFailed3 style (jump to a label outside the range).
#[test]
fn extract_symbol_labeled_break() {
    let text = "function test(x: number) {\n    l1: while (x) {\n        x--;\n        if (x) { break l1; }\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "x--;\n        if (x) { break l1; }"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract range containing labeled break or continue with target outside of the range.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract range containing labeled break or continue with target outside of the range.
"
    );
}

// TypeScript 6.0 fourslash: extract-method_notForImport style.
#[test]
fn extract_symbol_import() {
    let text = "import { x } from \"./y\";\nx;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "import { x } from \"./y\";"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract import statement.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract import statement.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: extractRangeFailed for a super constructor call.
#[test]
fn extract_symbol_super_call() {
    let text = "class B { }\nexport class D extends B {\n    constructor() {\n        super();\n    }\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "super();"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract super call.
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract super call.
"
    );
}

// TypeScript 6.0 fourslash: extract-method-not-for-token-expression-statement.
#[test]
fn extract_symbol_single_identifier() {
    let text = "export let a = 1;\na;\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "a;"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Select more than a single identifier.
== Extract constant [refactor.extract.constant] ==
disabled: Select more than a single identifier.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: an exported declaration cannot be extracted.
#[test]
fn extract_symbol_exported_declaration() {
    let text = "namespace N {\n    export const a = 1;\n    const b = 2;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "export const a = 1;\n    const b = 2;"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract exported declaration
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract exported declaration
"
    );
}

// TypeScript 6.0 fourslash: extract-method_ambient style.
#[test]
fn extract_symbol_ambient() {
    let text = "declare namespace N {\n    const a = 1 + 2;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "1 + 2"), "refactor.extract", false),
        r"== Extract function [refactor.extract.function] ==
disabled: Cannot extract code from ambient contexts
== Extract constant [refactor.extract.constant] ==
disabled: Cannot extract code from ambient contexts
"
    );
}

// TypeScript 6.0 unit test extractConstants.ts: extractConstantFailed for a void expression (the function
// is still offered).
#[test]
fn extract_symbol_void_expression() {
    let text = "export function f() { }\nf();\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "f();"), "refactor.extract", false),
        r"== Extract to function in module scope [refactor.extract.function] ==
export function f() { }
/*rename*/newFunction();

function newFunction() {
    f();
}
== Extract to constant in enclosing scope [refactor.extract.constant] ==
disabled: No reason to extract constant of type.
"
    );
}

// TypeScript 6.0 unit test extractRanges.ts: cannotWriteInExpression (only the scopes that have to pass the
// written variable are rejected).
#[test]
fn extract_symbol_write_in_expression() {
    let text = "export function f() {\n    let a = 1;\n    const b = 2 + a++;\n    return a + b;\n}\n";
    assert_eq!(
        extract_symbol(&[("/index.ts", text)], range_of(text, "2 + a++"), "refactor.extract", false),
        r"== Extract to inner function in function 'f' [refactor.extract.function] ==
export function f() {
    let a = 1;
    const b = /*rename*/newFunction();
    return a + b;

    function newFunction() {
        return 2 + a++;
    }
}
== Extract to constant in enclosing scope [refactor.extract.constant] ==
export function f() {
    let a = 1;
    const newLocal = 2 + a++;
    const b = /*rename*/newLocal;
    return a + b;
}
"
    );
}

// TypeScript 6.0 fourslash: extract-method1 style descriptions for a global file.
#[test]
fn extract_symbol_global_scope() {
    let text = "let x = 1 + 2;\n";
    assert_eq!(
        extract_symbol_titles(&[("/index.ts", text)], range_of(text, "1 + 2"), false),
        r"Extract to function in global scope [refactor.extract.function]
Extract to constant in enclosing scope [refactor.extract.constant]
"
    );
}
