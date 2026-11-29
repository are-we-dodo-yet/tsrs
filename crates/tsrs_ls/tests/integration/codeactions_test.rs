// Not a Go test: the code fixes and refactors ported from TypeScript 6.0 that the Go language service does not
// have yet (add async modifier, infer function return type), over an in-memory program. The expected edits follow
// the TypeScript 6.0 fourslash cases named on each test. Fixes that add imports need a session with an auto-import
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
    let (ls, ctx) = setup(&[TSCONFIG, ("/index.ts", text)]);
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
    let only = only.map_or(String::new(), |only| format!(r#","only":["{only}"]"#));
    let params = format!(
        r#"{{"textDocument":{{"uri":"file:///index.ts"}},"range":{range},"context":{{"diagnostics":[{}]{only}}}}}"#,
        diagnostics.join(",")
    );
    let params = lsproto::CodeActionParams::from_json(&json::unmarshal(&params).unwrap()).unwrap();
    let response = ls.provide_code_actions(&ctx, &params).unwrap();
    let mut lines = Vec::new();
    for action in response.command_or_code_action_array.unwrap_or_default() {
        let Some(action) = action.code_action else {
            continue;
        };
        let edit = action.edit.map_or(String::new(), |edit| json::marshal(&edit.to_json()).unwrap());
        lines.push(format!(
            "{} [{}] {edit}",
            action.title,
            action.kind.map_or("", |kind| kind.0)
        ));
    }
    lines.join("\n")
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
