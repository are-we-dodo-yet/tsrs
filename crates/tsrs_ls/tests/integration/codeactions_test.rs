// Not a Go test: the code fixes and refactors ported from TypeScript 6.0 that the Go language service does not
// have yet (add async modifier, infer function return type, move to a new file, extract type, convert import and
// convert export), over an in-memory program. The
// expected edits follow the TypeScript 6.0 fourslash cases named on each test; the move to a new file cases
// other than the first pin the output of this port. Fixes that add imports need a session with an auto-import
// registry and are not covered here.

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
    let start = text.find(marker).unwrap();
    let range = format!(
        r#"{{"start":{},"end":{}}}"#,
        position_of(text, start),
        position_of(text, if cursor { start } else { start + marker.len() })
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
        "Move to a new file [refactor.move.newFile]"
    );
}

// The second request of the downstream test: the type literal, resolved to the "Extract to interface" edit. The
// downstream client formats with two spaces, which the last assertion repeats.
#[test]
fn extract_type_downstream_edit() {
    let marker = "{ a?: number; b?: string }";
    assert_eq!(
        render_code_actions(request_code_actions_with(
            &[("/index.ts", DOWNSTREAM)],
            marker,
            Some("refactor.extract"),
            false,
            false,
            true,
            None
        )),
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
        refactor_list(&[("/index.ts", text)], marker, "refactor.extract", false, false, true)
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
        refactor_list(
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
