// Not a Go test: the code fixes and refactors ported from TypeScript 6.0 that the Go language service does not
// have yet (add async modifier, infer function return type, move to a new file), over an in-memory program. The
// expected edits follow the TypeScript 6.0 fourslash cases named on each test; the move to a new file cases
// other than the first pin the output of this port. Fixes that add imports need a session with an auto-import
// registry and are not covered here.

use tsrs_core::json::{self, Value};
use tsrs_lsproto::{self as lsproto, Json as _};

use super::ls_smoke_test::setup;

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
    let text = files[0].1;
    let mut all_files = files.to_vec();
    if !files.iter().any(|&(name, _)| name == TSCONFIG.0) {
        all_files.push(TSCONFIG);
    }
    let (ls, ctx) = setup(&all_files);
    let uri = lsproto::DocumentUri("file:///index.ts".to_string());
    let start = text.find(marker).unwrap();
    let range = format!(
        r#"{{"start":{},"end":{}}}"#,
        position_of(text, start),
        position_of(text, start + marker.len())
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
