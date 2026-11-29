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
