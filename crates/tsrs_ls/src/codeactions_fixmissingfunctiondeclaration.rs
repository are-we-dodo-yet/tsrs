use std::sync::Arc;

use tsrs_ast::{self as ast, Node, SourceFile};
use tsrs_checker::Checker;
use tsrs_core::P;
use tsrs_core::collections::Set;
use tsrs_core::context::{Context, locale_from_context};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;

use crate::astnav;
use crate::autoimport::{self, ImportAdder};
use crate::change::{self, LeadingTriviaOption, NodeOptions};
use crate::codeactions::{
    CodeAction, CodeFixContext, CodeFixProvider, CombinedCodeActions, is_fixable_diagnostic,
};
use crate::codeactions_missingmemberfixer::new_missing_member_fixer;
use crate::diagnostics::get_all_diagnostics;

// Port of the function declaration part of TypeScript 6.0 src/services/codefixes/fixAddMissingMember.ts
// (fixMissingFunctionDeclaration for a call of an undeclared identifier); the Go language service has no
// counterpart yet.
const FIX_MISSING_FUNCTION_DECLARATION_FIX_ID: &str = "fixMissingFunctionDeclaration";

fn fix_missing_function_declaration_error_codes() -> &'static [i32] {
    static CODES: std::sync::LazyLock<Vec<i32>> =
        std::sync::LazyLock::new(|| vec![diagnostics::CANNOT_FIND_NAME_0.code()]);
    &CODES
}

pub static FIX_MISSING_FUNCTION_DECLARATION_PROVIDER: std::sync::LazyLock<CodeFixProvider> =
    std::sync::LazyLock::new(|| CodeFixProvider {
        error_codes: fix_missing_function_declaration_error_codes(),
        get_code_actions: get_code_actions_to_fix_missing_function_declaration,
        get_all_code_actions: Some(get_all_code_actions_to_fix_missing_function_declaration),
    });

struct Info {
    token: P<Node>,
    call: P<Node>,
}

fn get_code_actions_to_fix_missing_function_declaration(
    context: &Context,
    fix_context: &CodeFixContext,
) -> Result<Vec<CodeAction>, lsproto::Error> {
    let Some(info) = get_info(
        fix_context.source_file,
        fix_context.span.pos().expect_source("code-fix spans have source positions"),
    ) else {
        return Ok(Vec::new());
    };
    let mut type_checker =
        fix_context.program.get_type_checker_for_file(context, fix_context.source_file);
    let mut change_tracker = new_tracker(context, fix_context);
    let mut import_adder = create_import_adder(context, fix_context, &mut type_checker)?;
    add_function_declaration(
        context,
        fix_context,
        &mut change_tracker,
        import_adder.as_deref_mut(),
        &mut type_checker,
        &info,
    );
    let changes =
        get_changes(&mut change_tracker, import_adder.as_deref_mut(), fix_context.source_file);
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![CodeAction {
        description: diagnostics::ADD_MISSING_FUNCTION_DECLARATION_0.localize(&[&info.token.text()]),
        changes,
        fix_id: FIX_MISSING_FUNCTION_DECLARATION_FIX_ID.to_string(),
    }])
}

fn get_all_code_actions_to_fix_missing_function_declaration(
    context: &Context,
    fix_context: &CodeFixContext,
) -> Result<Option<CombinedCodeActions>, lsproto::Error> {
    let all_diags = get_all_diagnostics(context, fix_context.program, fix_context.source_file);
    let mut type_checker =
        fix_context.program.get_type_checker_for_file(context, fix_context.source_file);
    let mut change_tracker = new_tracker(context, fix_context);
    let mut import_adder = create_import_adder(context, fix_context, &mut type_checker)?;
    let mut seen: Set<&'static str> = Set::new();
    for diag in all_diags {
        if !is_fixable_diagnostic(diag, fix_missing_function_declaration_error_codes()) {
            continue;
        }
        let Some(diag_loc) = diag.loc() else {
            continue;
        };
        let Some(info) = get_info(
            fix_context.source_file,
            diag_loc.pos().expect_source("diagnostics in source files have source positions"),
        ) else {
            continue;
        };
        if !seen.add_if_absent(info.token.text()) {
            continue;
        }
        add_function_declaration(
            context,
            fix_context,
            &mut change_tracker,
            import_adder.as_deref_mut(),
            &mut type_checker,
            &info,
        );
    }
    let changes =
        get_changes(&mut change_tracker, import_adder.as_deref_mut(), fix_context.source_file);
    if changes.is_empty() {
        return Ok(None);
    }
    Ok(Some(CombinedCodeActions {
        description: diagnostics::ADD_ALL_MISSING_FUNCTION_DECLARATIONS.localize(&[]),
        changes,
    }))
}

fn get_info(source_file: P<SourceFile>, token_pos: u32) -> Option<Info> {
    let token = astnav::get_token_at_position(source_file, token_pos);
    let parent = token.parent()?;
    if ast::is_identifier(token)
        && ast::is_call_expression(parent)
        && parent.expression() == Some(token)
    {
        return Some(Info { token, call: parent });
    }
    None
}

fn add_function_declaration(
    context: &Context,
    fix_context: &CodeFixContext,
    change_tracker: &mut change::Tracker,
    import_adder: Option<&mut (dyn ImportAdder + 'static)>,
    type_checker: &mut Checker,
    info: &Info,
) {
    let source_file = fix_context.source_file;
    let function_declaration = {
        let mut missing_member_fixer = new_missing_member_fixer(
            change_tracker,
            fix_context.program,
            type_checker,
            fix_context.ls.user_preferences().clone(),
            import_adder,
            locale_from_context(context),
        );
        missing_member_fixer.create_function_declaration_from_call_expression(
            info.call,
            info.token.text(),
            source_file.as_node(),
            source_file,
        )
    };
    insert_node_at_end_of_scope(change_tracker, source_file, function_declaration);
}

// TypeScript 6.0 ChangeTracker.insertNodeAtEndOfScope, for a source file scope.
fn insert_node_at_end_of_scope(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    new_node: P<Node>,
) {
    let last_token = source_file.end_of_file_token;
    let pos = change_tracker.get_adjusted_start_position(
        source_file,
        last_token,
        LeadingTriviaOption::None,
        false,
    );
    let new_line = change_tracker.new_line.clone();
    let last_token_pos =
        last_token.pos().expect_source("parsed nodes have source positions") as usize;
    let starts_with_line_break =
        matches!(source_file.text().as_bytes().get(last_token_pos), Some(b'\n' | b'\r'));
    let prefix = if starts_with_line_break { new_line.clone() } else { format!("{new_line}{new_line}") };
    change_tracker.insert_node_at(
        source_file,
        pos,
        new_node,
        NodeOptions { prefix, suffix: new_line, ..Default::default() },
    );
}

fn new_tracker(context: &Context, fix_context: &CodeFixContext) -> change::Tracker {
    change::new_tracker(
        context,
        &fix_context.program.options(),
        fix_context.ls.format_options(),
        Arc::clone(&fix_context.ls.converters),
    )
}

fn create_import_adder(
    context: &Context,
    fix_context: &CodeFixContext,
    type_checker: &mut Checker,
) -> Result<Option<Box<dyn ImportAdder>>, lsproto::Error> {
    let view =
        fix_context.ls.get_prepared_auto_import_view(fix_context.source_file, type_checker)?;
    Ok(Some(autoimport::new_import_adder(
        context,
        fix_context.program,
        type_checker,
        fix_context.source_file,
        view,
        fix_context.ls.format_options(),
        Arc::clone(&fix_context.ls.converters),
        fix_context.ls.user_preferences().clone(),
    )))
}

fn get_changes(
    change_tracker: &mut change::Tracker,
    import_adder: Option<&mut (dyn ImportAdder + 'static)>,
    source_file: P<SourceFile>,
) -> Vec<lsproto::TextEdit> {
    let (mut changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return Vec::new();
    }
    let mut file_changes = changes
        .shift_remove(crate::lsconv::Script::original_file_name(&source_file))
        .unwrap_or_default();
    if let Some(import_adder) = import_adder
        && import_adder.has_fixes()
    {
        file_changes.extend(import_adder.edits());
    }
    file_changes
}
