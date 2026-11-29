use std::sync::Arc;

use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SourceFile, Symbol, SymbolFlags};
use tsrs_checker::Checker;
use tsrs_core::collections::{OrderedMap, OrderedSet};
use tsrs_core::context::Context;
use tsrs_core::tspath::{self, ComparePathsOptions};
use tsrs_core::{P, ResolutionMode, TextRange, alloc_str};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;
use tsrs_modulespecifiers::{self as modulespecifiers, ModuleSpecifierOptions};
use tsrs_scanner as scanner;

use crate::astnav;
use crate::change::{self, LeadingTriviaOption};
use crate::codeactions_refactor::{RefactorAction, RefactorContext, RefactorProvider};
use crate::format;
use crate::lsconv;
use crate::lsutil;

// Port of TypeScript 6.0 src/services/refactors/moveToNewFile.ts and the parts of
// src/services/refactors/moveToFile.ts it uses; the Go language service has no counterpart yet. Not ported: the
// interactive "Move to file" refactor (moving into an existing file), CommonJS files (`require` and
// `module.exports`; the refactor is not offered for a CommonJS JavaScript file), the JSX namespace import, and
// the rewrite of namespace imports (`import * as ns`) of the old file in other files.
const MOVE_TO_NEW_FILE_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.move.newFile");

pub static MOVE_TO_NEW_FILE_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[MOVE_TO_NEW_FILE_KIND],
        get_refactor_actions: get_refactor_actions_to_move_to_new_file,
    });

struct StatementRange {
    first: usize,
    after_last: usize,
}

struct ToMove {
    all: Vec<P<Node>>,
    ranges: Vec<StatementRange>,
}

struct UsageInfo {
    moved_symbols: OrderedSet<P<Symbol>>,
    target_file_imports_from_old_file: OrderedMap<P<Symbol>, bool>,
    old_file_imports_from_target_file: OrderedMap<P<Symbol>, bool>,
    old_imports_needed_by_target_file: OrderedMap<P<Symbol>, bool>,
    unused_imports_from_old_file: OrderedSet<P<Symbol>>,
}

struct ImportedName {
    name: String,
    is_default: bool,
    type_only: bool,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature is the one of RefactorProvider::get_refactor_actions"
)]
fn get_refactor_actions_to_move_to_new_file(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let old_file = refactor_context.source_file;
    let program = refactor_context.program;
    if ast::is_source_file_js(old_file)
        && old_file.common_js_module_indicator().is_some()
        && old_file.external_module_indicator().is_none()
    {
        return Ok(Vec::new());
    }
    let Some(to_move) = get_statements_to_move(old_file, refactor_context.span) else {
        return Ok(Vec::new());
    };
    if refactor_context.trigger_kind != Some(lsproto::CodeActionTriggerKind::INVOKED)
        && is_inside_block(old_file, source_pos(refactor_context.span))
        && is_inside_block(old_file, source_end(refactor_context.span))
    {
        return Ok(Vec::new());
    }

    let mut type_checker = program.get_type_checker_for_file(context, old_file);
    let usage = get_usage_info(old_file, &to_move.all, &mut type_checker);
    let old_file_name = lsconv::Script::original_file_name(&old_file).to_string();
    let directory = tspath::get_directory_path(&old_file_name);
    let extension = tspath::try_get_extension_from_path(&old_file_name);
    let new_base_name = make_unique_file_name(
        refactor_context,
        &infer_new_file_name(&usage),
        extension,
        &directory,
    );
    let new_file_name =
        tspath::combine_paths(&directory, &[&format!("{new_base_name}{extension}")]);

    let mut change_tracker = change::new_tracker(
        context,
        &program.options(),
        refactor_context.ls.format_options(),
        Arc::clone(&refactor_context.ls.converters),
    );
    let new_line = change_tracker.new_line.clone();
    let quote = match lsutil::get_quote_preference(old_file, refactor_context.ls.user_preferences())
    {
        lsutil::QuotePreference::Single => '\'',
        _ => '"',
    };
    let verbatim_module_syntax = program.options().verbatim_module_syntax.is_true();
    let statements = old_file.statements.nodes();
    let text = old_file.text();

    let unused_alias = |alias: P<Node>| {
        alias.symbol().is_some_and(|symbol| usage.unused_imports_from_old_file.contains(&symbol))
    };
    let mut last_remaining_import = None;
    for &statement in statements {
        if to_move.all.contains(&statement) || !is_supported_import(statement) {
            continue;
        }
        if !delete_import_aliases(&mut change_tracker, old_file, statement, &unused_alias) {
            last_remaining_import = Some(statement);
        }
    }

    let imports_from_target = imported_names(
        &usage.old_file_imports_from_target_file,
        &mut type_checker,
        verbatim_module_syntax,
    );
    if !imports_from_target.is_empty() {
        let specifier = get_module_specifier(
            refactor_context,
            old_file,
            old_file.file_name(),
            "",
            &new_file_name,
            program.get_default_resolution_mode_for_file(old_file),
        );
        let import = new_import_text(&imports_from_target, &format!("{quote}{specifier}{quote}"));
        if let Some(anchor) = last_remaining_import {
            let end = node_end(anchor);
            change_tracker.replace_text_range_with_text(
                old_file,
                TextRange::new(end, end),
                &format!("{new_line}{import}"),
            );
        } else {
            let pos = change::Tracker::get_insertion_position_at_source_file_top(old_file);
            let prefix = if pos == 0 { "" } else { new_line.as_str() };
            let at_line_break =
                text.as_bytes().get(pos as usize).is_some_and(|&b| b == b'\n' || b == b'\r');
            let suffix = if at_line_break { "" } else { new_line.as_str() };
            change_tracker.replace_text_range_with_text(
                old_file,
                TextRange::new(pos, pos),
                &format!("{prefix}{import}{suffix}{new_line}"),
            );
        }
    }

    let mut body = String::new();
    for range in &to_move.ranges {
        let range_start = change_tracker.get_adjusted_start_position(
            old_file,
            statements[range.first],
            LeadingTriviaOption::IncludeAll,
            false,
        );
        let mut start = range_start;
        for index in range.first..range.after_last {
            let end = match statements.get(index + 1) {
                Some(&next) => change_tracker.get_adjusted_start_position(
                    old_file,
                    next,
                    LeadingTriviaOption::IncludeAll,
                    false,
                ),
                None => text.len() as u32,
            };
            let statement = statements[index];
            let add_export = needs_export(statement, &usage.old_file_imports_from_target_file);
            body.push_str(&moved_statement_text(old_file, statement, start, end, add_export));
            body.push_str(&new_line);
            start = end;
        }
        change_tracker.delete_range(old_file, TextRange::new(range_start, start));
    }

    update_imports_in_other_files(
        refactor_context,
        &mut change_tracker,
        old_file,
        &usage,
        &new_file_name,
    );
    add_exports_in_old_file(&mut change_tracker, old_file, &usage);
    add_new_file_to_tsconfig(refactor_context, &mut change_tracker, &new_file_name);

    let mut new_text = String::new();
    for &statement in statements.iter().take_while(|&&s| ast::is_prologue_directive(s)) {
        new_text.push_str(node_text(old_file, statement));
        new_text.push_str(&new_line);
    }
    let needed_alias = |alias: P<Node>| {
        alias
            .symbol()
            .is_some_and(|symbol| usage.old_imports_needed_by_target_file.contains_key(&symbol))
    };
    let mut has_imports = false;
    for &statement in statements {
        if to_move.all.contains(&statement) || !is_supported_import(statement) {
            continue;
        }
        if let Some(import) = filter_import(old_file, statement, &needed_alias, None) {
            new_text.push_str(&import);
            new_text.push_str(&new_line);
            has_imports = true;
        }
    }
    let imports_from_old = imported_names(
        &usage.target_file_imports_from_old_file,
        &mut type_checker,
        verbatim_module_syntax,
    );
    if !imports_from_old.is_empty() {
        let specifier = get_module_specifier(
            refactor_context,
            old_file,
            &new_file_name,
            "",
            old_file.file_name(),
            program.get_default_resolution_mode_for_file(old_file),
        );
        new_text
            .push_str(&new_import_text(&imports_from_old, &format!("{quote}{specifier}{quote}")));
        new_text.push_str(&new_line);
        has_imports = true;
    }
    if has_imports {
        new_text.push_str(&new_line);
    }
    new_text.push_str(&body);

    let (changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return Ok(Vec::new());
    }
    let mut document_changes = Vec::new();
    for (file_name, edits) in changes {
        let uri = if file_name == old_file_name {
            refactor_context.uri.clone()
        } else {
            lsconv::file_name_to_document_uri(&file_name)
        };
        document_changes.push(text_document_edit(uri, edits));
    }
    let new_uri = lsconv::file_name_to_document_uri(&new_file_name);
    let mut create_file = lsproto::CreateFile::default();
    create_file.uri = new_uri.clone();
    let mut create_options = lsproto::CreateFileOptions::default();
    create_options.ignore_if_exists = Some(true);
    create_file.options = Some(create_options);
    document_changes.push(lsproto::TextDocumentEditOrCreateFileOrRenameFileOrDeleteFile {
        create_file: Some(create_file),
        ..Default::default()
    });
    document_changes.push(text_document_edit(
        new_uri,
        vec![lsproto::TextEdit { range: lsproto::Range::default(), new_text }],
    ));
    Ok(vec![RefactorAction {
        description: diagnostics::MOVE_TO_A_NEW_FILE.localize(&[]),
        kind: MOVE_TO_NEW_FILE_KIND,
        edit: lsproto::WorkspaceEdit {
            document_changes: Some(document_changes),
            ..Default::default()
        },
        ..Default::default()
    }])
}

fn text_document_edit(
    uri: lsproto::DocumentUri,
    edits: Vec<lsproto::TextEdit>,
) -> lsproto::TextDocumentEditOrCreateFileOrRenameFileOrDeleteFile {
    lsproto::TextDocumentEditOrCreateFileOrRenameFileOrDeleteFile {
        text_document_edit: Some(lsproto::TextDocumentEdit {
            text_document: lsproto::OptionalVersionedTextDocumentIdentifier {
                uri,
                ..Default::default()
            },
            edits: edits
                .into_iter()
                .map(|edit| lsproto::TextEditOrAnnotatedTextEditOrSnippetTextEdit {
                    text_edit: Some(edit),
                    ..Default::default()
                })
                .collect(),
        }),
        ..Default::default()
    }
}

fn source_pos(range: TextRange) -> u32 {
    range.pos().expect_source("refactor spans have source positions")
}

fn source_end(range: TextRange) -> u32 {
    range.end().expect_source("refactor spans have source positions")
}

fn node_end(node: P<Node>) -> u32 {
    node.end().expect_source("parsed nodes have source positions")
}

fn node_text(source_file: P<SourceFile>, node: P<Node>) -> &'static str {
    let start = astnav::get_start_of_node(node, source_file, false);
    &source_file.text()[start as usize..node_end(node) as usize]
}

fn is_inside_block(source_file: P<SourceFile>, position: u32) -> bool {
    let token = astnav::get_token_at_position(source_file, position);
    let block = ast::find_ancestor(token, |node| {
        matches!(
            node.kind(),
            Kind::SourceFile
                | Kind::Block
                | Kind::ModuleBlock
                | Kind::CaseClause
                | Kind::DefaultClause
        )
    });
    block.is_some_and(|block| !ast::is_source_file(block))
}

fn get_statements_to_move(source_file: P<SourceFile>, span: TextRange) -> Option<ToMove> {
    let statements = source_file.statements.nodes();
    let (pos, end) = (source_pos(span), source_end(span));
    let mut start_index = statements.iter().position(|&s| node_end(s) > pos)?;
    if let Some((start, _)) = get_overload_range_to_move(source_file, statements[start_index]) {
        start_index = start;
    }
    let mut after_end_index = match (start_index..statements.len())
        .find(|&i| node_end(statements[i]) >= end)
    {
        Some(index) if end <= astnav::get_start_of_node(statements[index], source_file, false) => {
            index
        }
        Some(index) => index + 1,
        None => statements.len(),
    };
    if after_end_index > start_index
        && let Some((_, overload_end)) =
            get_overload_range_to_move(source_file, statements[after_end_index - 1])
    {
        after_end_index = overload_end + 1;
    }

    let mut all = Vec::new();
    let mut ranges = Vec::new();
    let mut index = start_index;
    while index < after_end_index {
        if !is_allowed_statement_to_move(statements[index]) {
            index += 1;
            continue;
        }
        let first = index;
        while index < after_end_index && is_allowed_statement_to_move(statements[index]) {
            all.push(statements[index]);
            index += 1;
        }
        ranges.push(StatementRange { first, after_last: index });
    }
    if all.is_empty() { None } else { Some(ToMove { all, ranges }) }
}

fn get_overload_range_to_move(
    source_file: P<SourceFile>,
    statement: P<Node>,
) -> Option<(usize, usize)> {
    if !ast::is_function_like_declaration(statement) {
        return None;
    }
    let declarations: Vec<P<Node>> = statement
        .symbol()?
        .declarations()
        .iter()
        .copied()
        .filter(|&d| ast::get_source_file_of_node(d) == Some(source_file))
        .collect();
    if declarations.len() <= 1 || !declarations.contains(&statement) {
        return None;
    }
    let statements = source_file.statements.nodes();
    let first_end = node_end(declarations[0]);
    let last_end = node_end(declarations[declarations.len() - 1]);
    let start = statements.iter().position(|&s| node_end(s) >= first_end)?;
    let end = statements.iter().position(|&s| node_end(s) >= last_end)?;
    Some((start, end))
}

fn is_allowed_statement_to_move(statement: P<Node>) -> bool {
    !is_pure_import(statement) && !ast::is_prologue_directive(statement)
}

fn is_pure_import(node: P<Node>) -> bool {
    match node.kind() {
        Kind::ImportDeclaration => true,
        Kind::ImportEqualsDeclaration => !ast::has_syntactic_modifier(node, ModifierFlags::Export),
        _ => false,
    }
}

fn is_supported_import(statement: P<Node>) -> bool {
    match statement.kind() {
        Kind::ImportDeclaration => statement.module_specifier().is_some_and(ast::is_string_literal),
        Kind::ImportEqualsDeclaration => {
            let reference = statement.as_import_equals_declaration().module_reference;
            ast::is_external_module_reference(reference)
                && reference.expression().is_some_and(ast::is_string_literal_like)
        }
        _ => false,
    }
}

fn get_usage_info(
    old_file: P<SourceFile>,
    to_move: &[P<Node>],
    checker: &mut Checker,
) -> UsageInfo {
    let mut moved_symbols = OrderedSet::default();
    let mut old_imports_needed_by_target_file: OrderedMap<P<Symbol>, bool> = OrderedMap::default();
    let mut target_file_imports_from_old_file = OrderedMap::default();
    for &statement in to_move {
        for_each_top_level_declaration(statement, &mut |declaration| {
            if let Some(symbol) = declaration.symbol() {
                moved_symbols.insert(symbol);
            }
        });
    }

    let mut unused_imports_from_old_file = OrderedSet::default();
    for &statement in to_move {
        for_each_reference(statement, checker, &mut |symbol, is_valid_type_only_use_site| {
            if symbol.declarations().is_empty() {
                return;
            }
            if symbol.declarations().iter().any(|&d| is_in_import(d)) {
                let previous = old_imports_needed_by_target_file.get(&symbol).copied();
                old_imports_needed_by_target_file
                    .insert(symbol, previous.unwrap_or(true) && is_valid_type_only_use_site);
            } else if !moved_symbols.contains(&symbol)
                && symbol
                    .declarations()
                    .iter()
                    .all(|&d| is_top_level_declaration(d, Some(old_file)))
            {
                target_file_imports_from_old_file.insert(symbol, is_valid_type_only_use_site);
            }
        });
    }
    for &symbol in old_imports_needed_by_target_file.keys() {
        unused_imports_from_old_file.insert(symbol);
    }

    let mut old_file_imports_from_target_file = OrderedMap::default();
    for &statement in old_file.statements.nodes() {
        if to_move.contains(&statement) {
            continue;
        }
        for_each_reference(statement, checker, &mut |symbol, is_valid_type_only_use_site| {
            if moved_symbols.contains(&symbol) {
                old_file_imports_from_target_file.insert(symbol, is_valid_type_only_use_site);
            }
            unused_imports_from_old_file.shift_remove(&symbol);
        });
    }

    UsageInfo {
        moved_symbols,
        target_file_imports_from_old_file,
        old_file_imports_from_target_file,
        old_imports_needed_by_target_file,
        unused_imports_from_old_file,
    }
}

fn for_each_reference(
    node: P<Node>,
    checker: &mut Checker,
    on_reference: &mut dyn FnMut(P<Symbol>, bool),
) {
    node.for_each_child(&mut |child| {
        if ast::is_identifier(child) {
            let symbol = match child.parent() {
                Some(parent)
                    if ast::is_shorthand_property_assignment(parent)
                        && parent.name() == Some(child) =>
                {
                    checker.get_shorthand_assignment_value_symbol(Some(parent))
                }
                Some(parent)
                    if ast::is_export_specifier(parent)
                        && parent.property_name_or_name() == Some(child)
                        && parent
                            .parent()
                            .and_then(|exports| exports.parent())
                            .is_some_and(|export| export.module_specifier().is_none()) =>
                {
                    checker.get_export_specifier_local_target_symbol(parent)
                }
                _ if ast::is_declaration_name(child) => None,
                _ => checker.get_symbol_at_location_exported(child),
            };
            if let Some(symbol) = symbol {
                on_reference(symbol, ast::is_valid_type_only_alias_use_site(child));
            }
        } else {
            for_each_reference(child, checker, on_reference);
        }
        false
    });
}

fn for_each_top_level_declaration(statement: P<Node>, cb: &mut dyn FnMut(P<Node>)) {
    match statement.kind() {
        Kind::FunctionDeclaration
        | Kind::ClassDeclaration
        | Kind::ModuleDeclaration
        | Kind::EnumDeclaration
        | Kind::TypeAliasDeclaration
        | Kind::InterfaceDeclaration
        | Kind::ImportEqualsDeclaration => cb(statement),
        Kind::VariableStatement => {
            let list = statement.as_variable_statement().declaration_list;
            for &declaration in list.as_variable_declaration_list().declarations.nodes() {
                for_each_top_level_declaration_in_binding_name(declaration, cb);
            }
        }
        _ => {}
    }
}

fn for_each_top_level_declaration_in_binding_name(
    declaration: P<Node>,
    cb: &mut dyn FnMut(P<Node>),
) {
    let Some(name) = declaration.name() else {
        return;
    };
    if ast::is_identifier(name) {
        cb(declaration);
    } else if ast::is_binding_pattern(name) {
        for &element in name.elements() {
            if !ast::is_omitted_expression(element) {
                for_each_top_level_declaration_in_binding_name(element, cb);
            }
        }
    }
}

fn is_in_import(declaration: P<Node>) -> bool {
    matches!(
        declaration.kind(),
        Kind::ImportEqualsDeclaration
            | Kind::ImportSpecifier
            | Kind::ImportClause
            | Kind::NamespaceImport
    )
}

fn is_non_variable_top_level_declaration(node: P<Node>) -> bool {
    matches!(
        node.kind(),
        Kind::FunctionDeclaration
            | Kind::ClassDeclaration
            | Kind::ModuleDeclaration
            | Kind::EnumDeclaration
            | Kind::TypeAliasDeclaration
            | Kind::InterfaceDeclaration
            | Kind::ImportEqualsDeclaration
    )
}

fn top_level_declaration_statement(declaration: P<Node>) -> Option<P<Node>> {
    if is_non_variable_top_level_declaration(declaration) {
        return Some(declaration);
    }
    if ast::is_variable_declaration(declaration) {
        return declaration.parent()?.parent().filter(|&s| ast::is_variable_statement(s));
    }
    None
}

fn is_top_level_declaration(declaration: P<Node>, in_file: Option<P<SourceFile>>) -> bool {
    let Some(parent) = top_level_declaration_statement(declaration).and_then(|s| s.parent()) else {
        return false;
    };
    ast::is_source_file(parent)
        && in_file.is_none_or(|file| ast::get_source_file_of_node(parent) == Some(file))
}

fn symbol_name_no_default(symbol: P<Symbol>) -> Option<String> {
    if symbol.name() != "default" {
        return Some(symbol.name().to_string());
    }
    symbol.declarations().iter().find_map(|&declaration| {
        let name = ast::get_name_of_declaration(declaration)?;
        ast::is_identifier(name).then(|| name.text().to_string())
    })
}

fn infer_new_file_name(usage: &UsageInfo) -> String {
    usage
        .old_file_imports_from_target_file
        .keys()
        .find_map(|&symbol| symbol_name_no_default(symbol))
        .or_else(|| usage.moved_symbols.iter().find_map(|&symbol| symbol_name_no_default(symbol)))
        .unwrap_or_else(|| "newFile".to_string())
}

fn make_unique_file_name(
    refactor_context: &RefactorContext,
    proposed: &str,
    extension: &str,
    directory: &str,
) -> String {
    let mut new_name = proposed.to_string();
    let mut index = 1;
    loop {
        let name = tspath::combine_paths(directory, &[&format!("{new_name}{extension}")]);
        if !refactor_context.ls.host.file_exists(&name)
            && refactor_context.program.get_source_file(&name).is_none()
        {
            return new_name;
        }
        new_name = format!("{proposed}.{index}");
        index += 1;
    }
}

fn import_aliases(statement: P<Node>) -> Vec<P<Node>> {
    let mut aliases = Vec::new();
    if ast::is_import_equals_declaration(statement) {
        aliases.push(statement);
    } else if let Some(clause) = statement.import_clause() {
        let clause_data = clause.as_import_clause();
        if clause_data.name.is_some() {
            aliases.push(clause);
        }
        match clause_data.named_bindings {
            Some(bindings) if ast::is_namespace_import(bindings) => aliases.push(bindings),
            Some(bindings) => aliases.extend_from_slice(bindings.elements()),
            None => {}
        }
    }
    aliases
}

fn delete_import_aliases(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    statement: P<Node>,
    should_delete: &dyn Fn(P<Node>) -> bool,
) -> bool {
    let aliases = import_aliases(statement);
    let deleted: Vec<P<Node>> = aliases.iter().copied().filter(|&a| should_delete(a)).collect();
    if deleted.is_empty() {
        return false;
    }
    if deleted.len() == aliases.len() {
        change_tracker.delete(source_file, statement);
        return true;
    }
    let clause = statement.import_clause().unwrap().as_import_clause();
    let all_named_deleted = clause.named_bindings.is_some_and(|bindings| {
        ast::is_named_imports(bindings) && bindings.elements().iter().all(|e| deleted.contains(e))
    });
    for &alias in &deleted {
        match alias.kind() {
            Kind::ImportClause => change_tracker.delete(source_file, clause.name.unwrap()),
            Kind::ImportSpecifier if all_named_deleted => {}
            _ => change_tracker.delete(source_file, alias),
        }
    }
    if all_named_deleted && let (Some(name), Some(bindings)) = (clause.name, clause.named_bindings)
    {
        change_tracker
            .delete_range(source_file, TextRange::new(node_end(name), node_end(bindings)));
    }
    false
}

fn filter_import(
    source_file: P<SourceFile>,
    statement: P<Node>,
    keep: &dyn Fn(P<Node>) -> bool,
    module_specifier: Option<&str>,
) -> Option<String> {
    let aliases = import_aliases(statement);
    let kept: Vec<P<Node>> = aliases.iter().copied().filter(|&a| keep(a)).collect();
    if kept.is_empty() {
        return None;
    }
    if kept.len() == aliases.len() && module_specifier.is_none() {
        return Some(node_text(source_file, statement).to_string());
    }
    let clause = statement.import_clause()?.as_import_clause();
    let mut text = String::from("import ");
    match clause.phase_modifier() {
        Kind::TypeKeyword => text.push_str("type "),
        Kind::DeferKeyword => text.push_str("defer "),
        _ => {}
    }
    let mut bindings = Vec::new();
    let mut specifiers = Vec::new();
    for &alias in &kept {
        match alias.kind() {
            Kind::ImportClause => {
                bindings.push(node_text(source_file, clause.name.unwrap()).to_string());
            }
            Kind::NamespaceImport => bindings.push(node_text(source_file, alias).to_string()),
            _ => specifiers.push(node_text(source_file, alias)),
        }
    }
    if !specifiers.is_empty() {
        bindings.push(format!("{{ {} }}", specifiers.join(", ")));
    }
    text.push_str(&bindings.join(", "));
    text.push_str(" from ");
    match module_specifier {
        Some(module_specifier) => text.push_str(module_specifier),
        None => text.push_str(node_text(source_file, statement.module_specifier()?)),
    }
    if let Some(attributes) = statement.as_import_declaration().attributes() {
        text.push(' ');
        text.push_str(node_text(source_file, attributes));
    }
    text.push(';');
    Some(text)
}

fn imported_names(
    symbols: &OrderedMap<P<Symbol>, bool>,
    checker: &mut Checker,
    verbatim_module_syntax: bool,
) -> Vec<ImportedName> {
    let mut names = Vec::new();
    for (&symbol, &is_valid_type_only_use_site) in symbols {
        let Some(name) = symbol_name_no_default(symbol) else {
            continue;
        };
        let type_only = verbatim_module_syntax
            && is_valid_type_only_use_site
            && !checker.get_symbol_flags_exported(symbol).intersects(SymbolFlags::Value);
        let is_default = symbol.name() == "default" && symbol.parent().is_some();
        names.push(ImportedName { name, is_default, type_only });
    }
    names
}

fn new_import_text(names: &[ImportedName], module_specifier: &str) -> String {
    let all_type_only = names.iter().all(|name| name.type_only);
    let mut bindings = Vec::new();
    if let Some(default) = names.iter().find(|name| name.is_default) {
        bindings.push(default.name.clone());
    }
    let specifiers: Vec<String> = names
        .iter()
        .filter(|name| !name.is_default)
        .map(|name| {
            if name.type_only && !all_type_only {
                format!("type {}", name.name)
            } else {
                name.name.clone()
            }
        })
        .collect();
    if !specifiers.is_empty() {
        bindings.push(format!("{{ {} }}", specifiers.join(", ")));
    }
    let type_keyword = if all_type_only && bindings.len() == 1 { "type " } else { "" };
    format!("import {type_keyword}{} from {module_specifier};", bindings.join(", "))
}

fn get_module_specifier(
    refactor_context: &RefactorContext,
    importing_source_file: P<SourceFile>,
    importing_file_name: &str,
    old_import_specifier: &str,
    to_file_name: &str,
    mode: ResolutionMode,
) -> String {
    let program = refactor_context.program;
    let specifier = modulespecifiers::update_module_specifier(
        &program.options(),
        program,
        importing_source_file,
        importing_file_name,
        old_import_specifier,
        to_file_name,
        &refactor_context.ls.user_preferences().module_specifier_preferences(),
        ModuleSpecifierOptions { override_import_mode: mode },
    );
    if !specifier.is_empty() {
        return specifier;
    }
    tspath::ensure_path_is_non_module_name(&tspath::get_relative_path_from_directory(
        &tspath::get_directory_path(importing_file_name),
        tspath::remove_file_extension(to_file_name),
        &ComparePathsOptions {
            use_case_sensitive_file_names: program.use_case_sensitive_file_names(),
            current_directory: program.get_current_directory().to_string(),
        },
    ))
}

fn needs_export(statement: P<Node>, need_export: &OrderedMap<P<Symbol>, bool>) -> bool {
    if !(is_non_variable_top_level_declaration(statement) || ast::is_variable_statement(statement))
        || ast::has_syntactic_modifier(statement, ModifierFlags::Export)
    {
        return false;
    }
    let mut found = false;
    for_each_top_level_declaration(statement, &mut |declaration| {
        found |= declaration.symbol().is_some_and(|symbol| need_export.contains_key(&symbol));
    });
    found
}

fn export_insert_position(source_file: P<SourceFile>, statement: P<Node>) -> u32 {
    let mut last_decorator = None;
    for &modifier in statement.modifier_nodes() {
        if !ast::is_decorator(modifier) {
            return astnav::get_start_of_node(modifier, source_file, false);
        }
        last_decorator = Some(modifier);
    }
    match last_decorator {
        Some(decorator) => scanner::skip_trivia(source_file.text(), node_end(decorator)),
        None => astnav::get_start_of_node(statement, source_file, false),
    }
}

fn collect_verbatim_ranges(node: P<Node>, ranges: &mut Vec<(u32, u32)>) {
    node.for_each_child(&mut |child| {
        if matches!(
            child.kind(),
            Kind::TemplateExpression
                | Kind::NoSubstitutionTemplateLiteral
                | Kind::StringLiteral
                | Kind::JsxText
        ) {
            ranges.push((
                child.pos().expect_source("parsed nodes have source positions"),
                node_end(child),
            ));
        } else {
            collect_verbatim_ranges(child, ranges);
        }
        false
    });
}

fn moved_statement_text(
    source_file: P<SourceFile>,
    statement: P<Node>,
    start: u32,
    end: u32,
    add_export: bool,
) -> String {
    let text = source_file.text();
    let statement_start = astnav::get_start_of_node(statement, source_file, false);
    let line_start = format::get_line_start_position_for_position(statement_start, source_file);
    let mut indentation = &text[line_start as usize..statement_start as usize];
    if !indentation.bytes().all(|b| b == b' ' || b == b'\t') {
        indentation = "";
    }
    let export_position =
        if add_export { Some(export_insert_position(source_file, statement)) } else { None };
    let mut verbatim_ranges = Vec::new();
    collect_verbatim_ranges(statement, &mut verbatim_ranges);

    let mut result = String::new();
    let mut pos = start as usize;
    let end = end as usize;
    while pos < end {
        let line_end = text[pos..end].find('\n').map_or(end, |i| pos + i + 1);
        let at_line_start = pos == 0 || text.as_bytes()[pos - 1] == b'\n';
        let verbatim = verbatim_ranges.iter().any(|&(s, e)| (s as usize) < pos && pos < e as usize);
        let mut from = pos;
        if at_line_start
            && !verbatim
            && !indentation.is_empty()
            && text[pos..line_end].starts_with(indentation)
        {
            from += indentation.len();
        }
        match export_position.map(|p| p as usize) {
            Some(export_position) if from <= export_position && export_position < line_end => {
                result.push_str(&text[from..export_position]);
                result.push_str("export ");
                result.push_str(&text[export_position..line_end]);
            }
            _ => result.push_str(&text[from..line_end]),
        }
        pos = line_end;
    }
    result.trim().to_string()
}

fn add_exports_in_old_file(
    change_tracker: &mut change::Tracker,
    old_file: P<SourceFile>,
    usage: &UsageInfo,
) {
    let mut seen: Vec<P<Node>> = Vec::new();
    for &symbol in usage.target_file_imports_from_old_file.keys() {
        for &declaration in symbol.declarations() {
            if !is_top_level_declaration(declaration, None) {
                continue;
            }
            let Some(name) = declaration.name().filter(|&name| ast::is_identifier(name)) else {
                continue;
            };
            let Some(statement) = top_level_declaration_statement(declaration) else {
                continue;
            };
            if seen.contains(&statement) {
                continue;
            }
            seen.push(statement);
            let exported = ast::has_syntactic_modifier(statement, ModifierFlags::Export)
                || old_file
                    .symbol()
                    .and_then(|symbol| symbol.exports())
                    .is_some_and(|exports| exports.has(name.text()));
            if !exported {
                let pos = astnav::get_start_of_node(statement, old_file, false);
                change_tracker.replace_text_range_with_text(
                    old_file,
                    TextRange::new(pos, pos),
                    "export ",
                );
            }
        }
    }
}

fn update_imports_in_other_files(
    refactor_context: &RefactorContext,
    change_tracker: &mut change::Tracker,
    old_file: P<SourceFile>,
    usage: &UsageInfo,
    new_file_name: &str,
) {
    let program = refactor_context.program;
    let mut moved_exports: Vec<&str> = Vec::new();
    for &symbol in &usage.moved_symbols {
        if symbol.declarations().iter().any(|&declaration| {
            ast::get_combined_modifier_flags(declaration).intersects(ModifierFlags::Export)
        }) {
            moved_exports.push(symbol.name());
        }
    }
    if moved_exports.is_empty() {
        return;
    }
    let new_line = change_tracker.new_line.clone();
    for &source_file in program.get_source_files() {
        if source_file == old_file || source_file.file_name() == old_file.file_name() {
            continue;
        }
        for &statement in source_file.statements.nodes() {
            if !ast::is_import_declaration(statement) {
                continue;
            }
            let Some(module_specifier) =
                statement.module_specifier().filter(|&s| ast::is_string_literal(s))
            else {
                continue;
            };
            let resolved =
                program.get_resolved_module_from_module_specifier(source_file, module_specifier);
            if resolved.is_none_or(|resolved| resolved.resolved_file_name != old_file.file_name()) {
                continue;
            }
            let should_move = |alias: P<Node>| match alias.kind() {
                Kind::ImportClause => moved_exports.contains(&"default"),
                Kind::ImportSpecifier => alias
                    .property_name_or_name()
                    .is_some_and(|name| moved_exports.contains(&name.text())),
                _ => false,
            };
            let aliases = import_aliases(statement);
            let moved = aliases.iter().filter(|&&alias| should_move(alias)).count();
            if moved == 0 {
                continue;
            }
            let specifier = get_module_specifier(
                refactor_context,
                source_file,
                source_file.file_name(),
                module_specifier.text(),
                new_file_name,
                program.get_mode_for_usage_location(source_file, module_specifier),
            );
            let literal = node_text(source_file, module_specifier);
            if moved == aliases.len() {
                let start = astnav::get_start_of_node(module_specifier, source_file, false) + 1;
                change_tracker.replace_text_range_with_text(
                    source_file,
                    TextRange::new(start, node_end(module_specifier) - 1),
                    &specifier,
                );
                continue;
            }
            let quote = &literal[..1];
            let Some(import) = filter_import(
                source_file,
                statement,
                &should_move,
                Some(&format!("{quote}{specifier}{quote}")),
            ) else {
                continue;
            };
            delete_import_aliases(change_tracker, source_file, statement, &should_move);
            let end = node_end(statement);
            change_tracker.replace_text_range_with_text(
                source_file,
                TextRange::new(end, end),
                &format!("{new_line}{import}"),
            );
        }
    }
}

fn add_new_file_to_tsconfig(
    refactor_context: &RefactorContext,
    change_tracker: &mut change::Tracker,
    new_file_name: &str,
) {
    let program = refactor_context.program;
    let Some(config_file) = program.command_line().config_file else {
        return;
    };
    let config_file = config_file.source_file;
    let Some(object) =
        config_file.statements.nodes().first().and_then(|statement| statement.expression())
    else {
        return;
    };
    if !ast::is_object_literal_expression(object) {
        return;
    }
    let files = object.properties().iter().find_map(|&property| {
        if !ast::is_property_assignment(property) {
            return None;
        }
        let name = property.name()?;
        if !ast::is_string_literal(name) || name.text() != "files" {
            return None;
        }
        property.initializer().filter(|&initializer| ast::is_array_literal_expression(initializer))
    });
    let Some(&last) = files.and_then(|files| files.elements().last()) else {
        return;
    };
    let path = tspath::get_relative_path_from_file(
        config_file.file_name(),
        new_file_name,
        &ComparePathsOptions {
            use_case_sensitive_file_names: program.use_case_sensitive_file_names(),
            current_directory: program.get_current_directory().to_string(),
        },
    );
    let literal =
        change_tracker.node_factory.new_string_literal(alloc_str(&path), ast::TokenFlags::None);
    change_tracker.insert_node_in_list_after(config_file, last, literal, None);
}
