use std::sync::Arc;

use tsrs_ast::{self as ast, FindAncestorResult, Kind, Node, SourceFile};
use tsrs_checker::{self as checker, Flags, InternalFlags};
use tsrs_core::P;
use tsrs_core::collections::OrderedMap;
use tsrs_core::context::Context;
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;

use crate::astnav;
use crate::change::{self, LeadingTriviaOption, NodeOptions};
use crate::codeactions_refactor::{RefactorAction, RefactorContext, RefactorProvider};

// Port of TypeScript 6.0 src/services/refactors/inferFunctionReturnType.ts; the Go language service has no
// counterpart yet. The union of overload return types for an overload implementation is not ported.
const INFER_FUNCTION_RETURN_TYPE_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.function.returnType");

pub static INFER_FUNCTION_RETURN_TYPE_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[INFER_FUNCTION_RETURN_TYPE_KIND],
        get_refactor_actions: get_refactor_actions_to_infer_return_type,
    });

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_refactor_actions_to_infer_return_type(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let source_file = refactor_context.source_file;
    if ast::is_source_file_js(source_file) {
        return Ok(Vec::new());
    }
    let start = refactor_context.span.pos().expect_source("refactor spans have source positions");
    let token = astnav::get_touching_property_name(source_file, start);
    let declaration = ast::find_ancestor_or_quit(token, |node| {
        let in_arrow_body = node.parent().is_some_and(|parent| {
            ast::is_arrow_function(parent)
                && (node.kind() == Kind::EqualsGreaterThanToken || parent.body() == Some(node))
        });
        if ast::is_block(node) || in_arrow_body {
            FindAncestorResult::Quit
        } else if is_convertible_declaration(node) {
            FindAncestorResult::True
        } else {
            FindAncestorResult::False
        }
    });
    let Some(declaration) = declaration else {
        return Ok(Vec::new());
    };
    if declaration.body().is_none() || declaration.type_node().is_some() {
        return Ok(Vec::new());
    }

    let mut type_checker = refactor_context.program.get_type_checker_for_file(context, source_file);
    let mut change_tracker = change::new_tracker(
        context,
        &refactor_context.program.options(),
        refactor_context.ls.format_options(),
        Arc::clone(&refactor_context.ls.converters),
    );
    let node_builder =
        checker::new_node_builder_ex(&type_checker, change_tracker.emit_context, None);
    let signature = type_checker.get_signature_from_declaration_exported(declaration);
    let type_predicate = type_checker.get_type_predicate_of_signature_exported(signature);
    let return_type_node = match type_predicate {
        Some(type_predicate) if type_predicate.type_().is_some() => type_checker
            .type_predicate_to_type_predicate_node(
                type_predicate,
                Some(declaration),
                Flags::NoTruncation,
                None,
            ),
        Some(_) => None,
        None => {
            let return_type = type_checker.get_return_type_of_signature_exported(signature);
            node_builder.type_to_type_node(
                &mut type_checker,
                return_type,
                Some(declaration),
                Flags::NoTruncation,
                InternalFlags::AllowUnresolvedNames,
                None,
            )
        }
    };
    let Some(return_type_node) = return_type_node else {
        return Ok(Vec::new());
    };

    do_change(&mut change_tracker, source_file, declaration, return_type_node);
    let (mut changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return Ok(Vec::new());
    }
    let file_changes = changes
        .shift_remove(crate::lsconv::Script::original_file_name(&source_file))
        .unwrap_or_default();
    if file_changes.is_empty() {
        return Ok(Vec::new());
    }
    let mut lsp_changes = OrderedMap::default();
    lsp_changes.insert(refactor_context.uri.clone(), file_changes);
    Ok(vec![RefactorAction {
        description: diagnostics::INFER_FUNCTION_RETURN_TYPE.localize(&[]),
        kind: INFER_FUNCTION_RETURN_TYPE_KIND,
        edit: lsproto::WorkspaceEdit { changes: Some(lsp_changes), ..Default::default() },
        ..Default::default()
    }])
}

fn do_change(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    declaration: P<Node>,
    type_node: P<Node>,
) {
    let close_paren = astnav::find_child_of_kind(declaration, Kind::CloseParenToken, source_file);
    let need_parens = ast::is_arrow_function(declaration) && close_paren.is_none();
    let end_node =
        if need_parens { declaration.parameters().first().copied() } else { close_paren };
    let Some(end_node) = end_node else {
        return;
    };
    if need_parens {
        let open = change_tracker.new_token(Kind::OpenParenToken);
        change_tracker.insert_node_before(
            source_file,
            end_node,
            open,
            false,
            LeadingTriviaOption::default(),
        );
        let close = change_tracker.new_token(Kind::CloseParenToken);
        change_tracker.insert_node_after(source_file, end_node, close);
    }
    change_tracker.insert_node_at(
        source_file,
        end_node.end().expect_source("parsed nodes have source positions"),
        type_node,
        NodeOptions { prefix: ": ".to_string(), ..Default::default() },
    );
}

fn is_convertible_declaration(node: P<Node>) -> bool {
    matches!(
        node.kind(),
        Kind::FunctionDeclaration
            | Kind::FunctionExpression
            | Kind::ArrowFunction
            | Kind::MethodDeclaration
    )
}
