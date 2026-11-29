use std::sync::Arc;

use tsrs_ast::{self as ast, Kind, Node, SourceFile};
use tsrs_core::P;
use tsrs_core::collections::Set;
use tsrs_core::context::Context;
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;

use crate::astnav;
use crate::change;
use crate::codeactions::{
    CodeAction, CodeFixContext, CodeFixProvider, CombinedCodeActions, is_fixable_diagnostic,
};
use crate::diagnostics::get_all_diagnostics;

// Port of TypeScript 6.0 src/services/codefixes/fixAwaitInSyncFunction.ts; the Go language service has no
// counterpart yet.
const FIX_AWAIT_IN_SYNC_FUNCTION_FIX_ID: &str = "fixAwaitInSyncFunction";

fn fix_await_in_sync_function_error_codes() -> &'static [i32] {
    static CODES: std::sync::LazyLock<Vec<i32>> = std::sync::LazyLock::new(|| {
        vec![
            diagnostics::X_AWAIT_EXPRESSIONS_ARE_ONLY_ALLOWED_WITHIN_ASYNC_FUNCTIONS_AND_AT_THE_TOP_LEVELS_OF_MODULES.code(),
            diagnostics::X_AWAIT_USING_STATEMENTS_ARE_ONLY_ALLOWED_WITHIN_ASYNC_FUNCTIONS_AND_AT_THE_TOP_LEVELS_OF_MODULES.code(),
            diagnostics::X_FOR_AWAIT_LOOPS_ARE_ONLY_ALLOWED_WITHIN_ASYNC_FUNCTIONS_AND_AT_THE_TOP_LEVELS_OF_MODULES.code(),
            diagnostics::CANNOT_FIND_NAME_0_DID_YOU_MEAN_TO_WRITE_THIS_IN_AN_ASYNC_FUNCTION.code(),
        ]
    });
    &CODES
}

pub static FIX_AWAIT_IN_SYNC_FUNCTION_PROVIDER: std::sync::LazyLock<CodeFixProvider> =
    std::sync::LazyLock::new(|| CodeFixProvider {
        error_codes: fix_await_in_sync_function_error_codes(),
        get_code_actions: get_code_actions_to_fix_await_in_sync_function,
        get_all_code_actions: Some(get_all_code_actions_to_fix_await_in_sync_function),
    });

struct Nodes {
    insert_before: P<Node>,
    return_type: Option<P<Node>>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_code_actions_to_fix_await_in_sync_function(
    context: &Context,
    fix_context: &CodeFixContext,
) -> Result<Vec<CodeAction>, lsproto::Error> {
    let Some(nodes) = get_nodes(
        fix_context.source_file,
        fix_context.span.pos().expect_source("code-fix spans have source positions"),
    ) else {
        return Ok(Vec::new());
    };
    let mut change_tracker = new_tracker(context, fix_context);
    do_change(&mut change_tracker, fix_context.source_file, &nodes);
    let changes = get_changes(&mut change_tracker, fix_context.source_file);
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![CodeAction {
        description: diagnostics::ADD_ASYNC_MODIFIER_TO_CONTAINING_FUNCTION.localize(&[]),
        changes,
        fix_id: FIX_AWAIT_IN_SYNC_FUNCTION_FIX_ID.to_string(),
    }])
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_all_code_actions_to_fix_await_in_sync_function(
    context: &Context,
    fix_context: &CodeFixContext,
) -> Result<Option<CombinedCodeActions>, lsproto::Error> {
    let all_diags = get_all_diagnostics(context, fix_context.program, fix_context.source_file);
    let mut change_tracker = new_tracker(context, fix_context);
    let mut seen: Set<P<Node>> = Set::new();
    for diag in all_diags {
        if !is_fixable_diagnostic(diag, fix_await_in_sync_function_error_codes()) {
            continue;
        }
        let Some(diag_loc) = diag.loc() else {
            continue;
        };
        let Some(nodes) = get_nodes(
            fix_context.source_file,
            diag_loc.pos().expect_source("diagnostics in source files have source positions"),
        ) else {
            continue;
        };
        if !seen.add_if_absent(nodes.insert_before) {
            continue;
        }
        do_change(&mut change_tracker, fix_context.source_file, &nodes);
    }
    let changes = get_changes(&mut change_tracker, fix_context.source_file);
    if changes.is_empty() {
        return Ok(None);
    }
    Ok(Some(CombinedCodeActions {
        description: diagnostics::ADD_ALL_MISSING_ASYNC_MODIFIERS.localize(&[]),
        changes,
    }))
}

fn new_tracker(context: &Context, fix_context: &CodeFixContext) -> change::Tracker {
    change::new_tracker(
        context,
        &fix_context.program.options(),
        fix_context.ls.format_options(),
        Arc::clone(&fix_context.ls.converters),
    )
}

fn get_changes(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
) -> Vec<lsproto::TextEdit> {
    let (mut changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return Vec::new();
    }
    changes.shift_remove(crate::lsconv::Script::original_file_name(&source_file)).unwrap_or_default()
}

fn get_return_type(function: P<Node>) -> Option<P<Node>> {
    if let Some(return_type) = function.type_node() {
        return Some(return_type);
    }
    let parent = function.parent()?;
    if ast::is_variable_declaration(parent)
        && let Some(declared_type) = parent.type_node()
        && ast::is_function_type_node(declared_type)
    {
        return declared_type.type_node();
    }
    None
}

fn get_nodes(source_file: P<SourceFile>, start: u32) -> Option<Nodes> {
    let token = astnav::get_token_at_position(source_file, start);
    let containing_function = ast::get_containing_function(token)?;

    let insert_before = match containing_function.kind() {
        Kind::MethodDeclaration => containing_function.name(),
        Kind::FunctionDeclaration | Kind::FunctionExpression => {
            astnav::find_child_of_kind(containing_function, Kind::FunctionKeyword, source_file)
        }
        Kind::ArrowFunction => {
            let kind = if containing_function.type_parameters().is_empty() {
                Kind::OpenParenToken
            } else {
                Kind::LessThanToken
            };
            astnav::find_child_of_kind(containing_function, kind, source_file)
                .or_else(|| containing_function.parameters().first().copied())
        }
        _ => return None,
    }?;

    Some(Nodes { insert_before, return_type: get_return_type(containing_function) })
}

fn is_promise_reference(return_type: P<Node>) -> bool {
    if return_type.kind() != Kind::TypeReference {
        return false;
    }
    let type_name = return_type.as_type_reference_node().type_name();
    ast::is_identifier(type_name) && type_name.text() == "Promise"
}

fn do_change(change_tracker: &mut change::Tracker, source_file: P<SourceFile>, nodes: &Nodes) {
    if let Some(return_type) = nodes.return_type
        && !is_promise_reference(return_type)
    {
        let type_name = change_tracker.new_identifier("Promise");
        let type_arguments = change_tracker.new_node_list(vec![return_type]);
        let promise = change_tracker.new_type_reference_node(type_name, Some(type_arguments));
        change_tracker.replace_node(source_file, return_type, promise, None);
    }
    change_tracker.insert_modifier_before(source_file, Kind::AsyncKeyword, nodes.insert_before);
}
