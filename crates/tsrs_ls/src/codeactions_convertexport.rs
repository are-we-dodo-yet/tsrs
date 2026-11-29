use std::sync::Arc;

use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags, SourceFile, Symbol};
use tsrs_checker::Checker;
use tsrs_core::collections::{Set, new_set_with_size_hint};
use tsrs_core::context::Context;
use tsrs_core::{P, TextRange};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;
use tsrs_scanner as scanner;

use crate::astnav;
use crate::change::{self, LeadingTriviaOption, NodeOptions, TrailingTriviaOption};
use crate::codeactions_refactor::{
    RefactorAction, RefactorContext, RefactorProvider, disabled_action,
    each_symbol_reference_in_file, get_parent_node_in_span,
};
use crate::findallreferences::get_possible_symbol_reference_nodes;
use crate::import_tracker::{ExportInfo, ExportKind, create_import_tracker};
use crate::lsconv;

// Port of TypeScript 6.0 src/services/refactors/convertExport.ts; the Go language service has no counterpart
// yet. `export const x = init` to `export default init` and the qualifier of an import type are rewritten in
// the source text instead of printing a new node, so a missing semicolon is not added there.
const DEFAULT_TO_NAMED_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.export.named");
const NAMED_TO_DEFAULT_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.export.default");

pub static CONVERT_EXPORT_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[DEFAULT_TO_NAMED_KIND, NAMED_TO_DEFAULT_KIND],
        get_refactor_actions: get_refactor_actions_to_convert_export,
    });

struct ExportToConvert {
    export_node: P<Node>,
    export_name: P<Node>,
    was_default: bool,
    exporting_module_symbol: P<Symbol>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_refactor_actions_to_convert_export(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let source_file = refactor_context.source_file;
    let program = refactor_context.program;
    let mut checker = program.get_type_checker_for_file(context, source_file);
    let invoked = refactor_context.trigger_kind == Some(lsproto::CodeActionTriggerKind::INVOKED);
    match get_info(refactor_context, &mut checker, invoked) {
        None => return Ok(Vec::new()),
        Some(Err(error)) => {
            return Ok(vec![
                disabled_action(
                    diagnostics::CONVERT_DEFAULT_EXPORT_TO_NAMED_EXPORT.localize(&[]),
                    DEFAULT_TO_NAMED_KIND,
                    &error,
                ),
                disabled_action(
                    diagnostics::CONVERT_NAMED_EXPORT_TO_DEFAULT_EXPORT.localize(&[]),
                    NAMED_TO_DEFAULT_KIND,
                    &error,
                ),
            ]);
        }
        Some(Ok(_)) => {}
    }
    let Some(Ok(info)) = get_info(refactor_context, &mut checker, true) else {
        return Ok(Vec::new());
    };

    let mut change_tracker = change::new_tracker(
        context,
        &program.options(),
        refactor_context.ls.format_options(),
        Arc::clone(&refactor_context.ls.converters),
    );
    change_export(source_file, &info, &mut change_tracker, &mut checker);
    change_imports(context, refactor_context, &info, &mut change_tracker, &mut checker);

    let (changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() || changes.is_empty() {
        return Ok(Vec::new());
    }
    let old_file_name = lsconv::Script::original_file_name(&source_file).to_string();
    let mut document_changes = Vec::new();
    for (file_name, edits) in changes {
        let uri = if file_name == old_file_name {
            refactor_context.uri.clone()
        } else {
            lsconv::file_name_to_document_uri(&file_name)
        };
        document_changes.push(lsproto::TextDocumentEditOrCreateFileOrRenameFileOrDeleteFile {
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
        });
    }
    let (description, kind) = if info.was_default {
        (diagnostics::CONVERT_DEFAULT_EXPORT_TO_NAMED_EXPORT.localize(&[]), DEFAULT_TO_NAMED_KIND)
    } else {
        (diagnostics::CONVERT_NAMED_EXPORT_TO_DEFAULT_EXPORT.localize(&[]), NAMED_TO_DEFAULT_KIND)
    };
    Ok(vec![RefactorAction {
        description,
        kind,
        edit: lsproto::WorkspaceEdit {
            document_changes: Some(document_changes),
            ..Default::default()
        },
        ..Default::default()
    }])
}

fn node_end(node: P<Node>) -> u32 {
    node.end().expect_source("parsed nodes have source positions")
}

fn syntactic_modifier_flags(node: P<Node>) -> ModifierFlags {
    node.modifier_nodes()
        .iter()
        .fold(ModifierFlags::None, |flags, modifier| flags | ast::modifier_to_flag(modifier.kind()))
}

fn find_modifier(node: P<Node>, kind: Kind) -> Option<P<Node>> {
    node.modifier_nodes().iter().copied().find(|modifier| modifier.kind() == kind)
}

fn get_info(
    refactor_context: &RefactorContext,
    checker: &mut Checker,
    consider_partial_spans: bool,
) -> Option<Result<ExportToConvert, String>> {
    let source_file = refactor_context.source_file;
    let span = refactor_context.span;
    let token = astnav::get_token_at_position(
        source_file,
        span.pos().expect_source("refactor spans have source positions"),
    );
    let export_node = match token.parent() {
        Some(parent)
            if consider_partial_spans
                && syntactic_modifier_flags(parent).intersects(ModifierFlags::Export) =>
        {
            Some(parent)
        }
        _ => get_parent_node_in_span(token, source_file, span),
    };
    let container = export_node.and_then(|export_node| {
        let parent = export_node.parent()?;
        let is_container = ast::is_source_file(parent)
            || ast::is_module_block(parent) && parent.parent().is_some_and(ast::is_ambient_module);
        is_container.then_some((export_node, parent))
    });
    let Some((export_node, parent)) = container else {
        return Some(Err(diagnostics::COULD_NOT_FIND_EXPORT_STATEMENT.localize(&[])));
    };

    let exporting_module_symbol = get_exporting_module_symbol(parent, checker);
    let mut flags = syntactic_modifier_flags(export_node);
    if flags.is_empty()
        && ast::is_export_assignment(export_node)
        && !export_node.as_export_assignment().is_export_equals
    {
        flags = ModifierFlags::Export | ModifierFlags::Default;
    }

    let was_default = flags.intersects(ModifierFlags::Default);
    if !flags.intersects(ModifierFlags::Export)
        || !was_default
            && exporting_module_symbol.is_some_and(|symbol| {
                symbol.exports().is_some_and(|exports| {
                    exports.lookup(ast::INTERNAL_SYMBOL_NAME_DEFAULT).is_some()
                })
            })
    {
        return Some(Err(diagnostics::THIS_FILE_ALREADY_HAS_A_DEFAULT_EXPORT.localize(&[])));
    }
    let exporting_module_symbol = exporting_module_symbol?;

    let export_name = match export_node.kind() {
        Kind::FunctionDeclaration
        | Kind::ClassDeclaration
        | Kind::InterfaceDeclaration
        | Kind::EnumDeclaration
        | Kind::TypeAliasDeclaration
        | Kind::ModuleDeclaration => export_node.name()?,
        Kind::VariableStatement => {
            let declaration_list = export_node.as_variable_statement().declaration_list;
            let declarations = declaration_list.as_variable_declaration_list().declarations.nodes();
            if !declaration_list.flags().intersects(NodeFlags::Const) || declarations.len() != 1 {
                return None;
            }
            declarations[0].initializer()?;
            declarations[0].name()?
        }
        Kind::ExportAssignment => {
            if export_node.as_export_assignment().is_export_equals {
                return None;
            }
            export_node.expression()?
        }
        _ => return None,
    };
    if !ast::is_identifier(export_name)
        || checker.get_symbol_at_location_exported(export_name).is_none()
    {
        return Some(Err(diagnostics::CAN_ONLY_CONVERT_NAMED_EXPORT.localize(&[])));
    }
    Some(Ok(ExportToConvert { export_node, export_name, was_default, exporting_module_symbol }))
}

fn get_exporting_module_symbol(parent: P<Node>, checker: &mut Checker) -> Option<P<Symbol>> {
    if ast::is_source_file(parent) {
        return parent.symbol();
    }
    let symbol = parent.parent()?.symbol()?;
    if symbol.value_declaration().is_some_and(ast::is_external_module_augmentation) {
        return Some(checker.get_merged_symbol_exported(symbol));
    }
    Some(symbol)
}

fn change_export(
    source_file: P<SourceFile>,
    info: &ExportToConvert,
    change_tracker: &mut change::Tracker,
    checker: &mut Checker,
) {
    let export_node = info.export_node;
    let export_name = info.export_name;
    if info.was_default {
        if ast::is_export_assignment(export_node) {
            let specifier =
                make_export_specifier(change_tracker, export_name.text(), export_name.text());
            let named_exports =
                change_tracker.new_named_exports(change_tracker.new_node_list(vec![specifier]));
            let declaration =
                change_tracker.new_export_declaration(None, false, Some(named_exports), None, None);
            change_tracker.replace_node(source_file, export_node, declaration, None);
        } else if let Some(default_keyword) = find_modifier(export_node, Kind::DefaultKeyword) {
            let start = change_tracker.get_adjusted_start_position(
                source_file,
                default_keyword,
                LeadingTriviaOption::IncludeAll,
                false,
            );
            let end = node_end(default_keyword);
            let same_line = !source_file.text()[start as usize..end as usize].contains('\n');
            change_tracker.delete_node_range(
                source_file,
                default_keyword,
                default_keyword,
                LeadingTriviaOption::IncludeAll,
                if same_line {
                    TrailingTriviaOption::ExcludeWhitespace
                } else {
                    TrailingTriviaOption::Include
                },
            );
        }
        return;
    }
    let Some(export_keyword) = find_modifier(export_node, Kind::ExportKeyword) else {
        return;
    };
    match export_node.kind() {
        Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::InterfaceDeclaration => {
            let default_keyword = change_tracker.new_token(Kind::DefaultKeyword);
            change_tracker.insert_node_after(source_file, export_keyword, default_keyword);
            return;
        }
        Kind::VariableStatement => {
            let declaration_list = export_node.as_variable_statement().declaration_list;
            let declaration =
                declaration_list.as_variable_declaration_list().declarations.nodes()[0];
            if let Some(initializer) = declaration.initializer()
                && declaration.type_node().is_none()
                && each_symbol_reference_in_file(export_name, checker, source_file).is_empty()
            {
                change_tracker.replace_text_range_with_text(
                    source_file,
                    TextRange::new(
                        astnav::get_start_of_node(export_node, source_file, false),
                        astnav::get_start_of_node(initializer, source_file, false),
                    ),
                    "export default ",
                );
                return;
            }
        }
        Kind::EnumDeclaration | Kind::TypeAliasDeclaration | Kind::ModuleDeclaration => {}
        _ => return,
    }
    let options = scanner::SkipTriviaOptions { stop_after_line_break: true, ..Default::default() };
    change_tracker.delete_range(
        source_file,
        TextRange::new(
            astnav::get_start_of_node(export_keyword, source_file, false),
            scanner::skip_trivia_ex(source_file.text(), node_end(export_keyword), Some(&options)),
        ),
    );
    let export_default = change_tracker.new_export_assignment(
        None,
        false,
        None,
        change_tracker.new_identifier(export_name.text()),
    );
    change_tracker.insert_node_after(source_file, export_node, export_default);
}

fn change_imports(
    context: &Context,
    refactor_context: &RefactorContext,
    info: &ExportToConvert,
    change_tracker: &mut change::Tracker,
    checker: &mut Checker,
) {
    let export_name = info.export_name;
    let Some(export_symbol) = checker.get_symbol_at_location_exported(export_name) else {
        return;
    };
    for reference in each_export_reference(context, refactor_context, info, export_symbol, checker)
    {
        if reference == export_name {
            continue;
        }
        let Some(importing_source_file) = ast::get_source_file_of_node(reference) else {
            continue;
        };
        if info.was_default {
            change_default_to_named_import(
                importing_source_file,
                reference,
                change_tracker,
                export_name.text(),
            );
        } else {
            change_named_to_default_import(importing_source_file, reference, change_tracker);
        }
    }
}

fn each_export_reference(
    context: &Context,
    refactor_context: &RefactorContext,
    info: &ExportToConvert,
    export_symbol: P<Symbol>,
    checker: &mut Checker,
) -> Vec<P<Node>> {
    let program = refactor_context.program;
    let source_files = program.get_source_files();
    let mut source_files_set: Set<String> = new_set_with_size_hint(source_files.len());
    source_files_set.m.extend(source_files.iter().map(|file| file.file_name().to_string()));
    let import_tracker =
        create_import_tracker(context, program, source_files, &source_files_set, checker);
    let imports = import_tracker.call(
        checker,
        export_symbol,
        ExportInfo {
            exporting_module_symbol: info.exporting_module_symbol,
            export_kind: if info.was_default { ExportKind::Default } else { ExportKind::Named },
        },
        false,
    );
    let mut references = Vec::new();
    for search in &imports.import_searches {
        references.push(search.import_location);
    }
    for &single_reference in &imports.single_references {
        if ast::is_identifier(single_reference)
            && single_reference.parent().is_some_and(|parent| parent.kind() == Kind::ImportType)
        {
            references.push(single_reference);
        }
    }
    let name = if info.was_default { "default" } else { info.export_name.text() };
    for &indirect_user in &imports.indirect_users {
        for node in get_possible_symbol_reference_nodes(indirect_user, name, None) {
            let symbol = checker.get_symbol_at_location_exported(node);
            let has_export_assignment_declaration = symbol.is_some_and(|symbol| {
                symbol.declarations().iter().any(|&d| ast::is_export_assignment(d))
            });
            if ast::is_identifier(node)
                && node.parent().is_some_and(|parent| !ast::is_import_or_export_specifier(parent))
                && (symbol == Some(export_symbol) || has_export_assignment_declaration)
            {
                references.push(node);
            }
        }
    }
    references
}

fn change_default_to_named_import(
    importing_source_file: P<SourceFile>,
    reference: P<Node>,
    change_tracker: &mut change::Tracker,
    export_name: &'static str,
) {
    let Some(parent) = reference.parent() else {
        return;
    };
    match parent.kind() {
        Kind::PropertyAccessExpression | Kind::ImportType => {
            let identifier = change_tracker.new_identifier(export_name);
            change_tracker.replace_node(importing_source_file, reference, identifier, None);
        }
        Kind::ImportSpecifier | Kind::ExportSpecifier => {
            let Some(name) = parent.name() else {
                return;
            };
            let specifier = make_import_specifier(change_tracker, export_name, name.text());
            change_tracker.replace_node(importing_source_file, parent, specifier, None);
        }
        Kind::ImportClause => {
            let specifier = make_import_specifier(change_tracker, export_name, reference.text());
            match parent.as_import_clause().named_bindings {
                None => {
                    let named_imports = change_tracker
                        .new_named_imports(change_tracker.new_node_list(vec![specifier]));
                    change_tracker.replace_node(
                        importing_source_file,
                        reference,
                        named_imports,
                        None,
                    );
                }
                Some(named_bindings) if named_bindings.kind() == Kind::NamespaceImport => {
                    let Some(import_declaration) =
                        parent.parent().filter(|&n| ast::is_import_declaration(n))
                    else {
                        return;
                    };
                    change_tracker.delete_range(
                        importing_source_file,
                        TextRange::new(
                            astnav::get_start_of_node(reference, importing_source_file, false),
                            astnav::get_start_of_node(named_bindings, importing_source_file, false),
                        ),
                    );
                    let named_imports = change_tracker
                        .new_named_imports(change_tracker.new_node_list(vec![specifier]));
                    let import_clause =
                        change_tracker.new_import_clause(Kind::Unknown, None, Some(named_imports));
                    let new_import = change_tracker.new_import_declaration(
                        None,
                        Some(import_clause),
                        import_declaration.as_import_declaration().module_specifier,
                        None,
                    );
                    change_tracker.insert_node_after(
                        importing_source_file,
                        import_declaration,
                        new_import,
                    );
                }
                Some(named_bindings) => {
                    change_tracker.delete(importing_source_file, reference);
                    let end = named_bindings
                        .element_list()
                        .end()
                        .expect_source("parsed lists have source positions");
                    change_tracker.insert_node_at(
                        importing_source_file,
                        end,
                        specifier,
                        NodeOptions { prefix: ", ".to_string(), ..Default::default() },
                    );
                }
            }
        }
        _ => {}
    }
}

fn change_named_to_default_import(
    importing_source_file: P<SourceFile>,
    reference: P<Node>,
    change_tracker: &mut change::Tracker,
) {
    let Some(parent) = reference.parent() else {
        return;
    };
    match parent.kind() {
        Kind::PropertyAccessExpression => {
            let identifier = change_tracker.new_identifier("default");
            change_tracker.replace_node(importing_source_file, reference, identifier, None);
        }
        Kind::ImportSpecifier => {
            let (Some(name), Some(named_imports)) = (parent.name(), parent.parent()) else {
                return;
            };
            let default_import = change_tracker.new_identifier(name.text());
            if named_imports.elements().len() == 1 {
                change_tracker.replace_node(
                    importing_source_file,
                    named_imports,
                    default_import,
                    None,
                );
            } else {
                change_tracker.delete(importing_source_file, parent);
                change_tracker.insert_node_before(
                    importing_source_file,
                    named_imports,
                    default_import,
                    false,
                    LeadingTriviaOption::default(),
                );
            }
        }
        Kind::ExportSpecifier => {
            let Some(name) = parent.name() else {
                return;
            };
            let specifier = make_export_specifier(change_tracker, "default", name.text());
            change_tracker.replace_node(importing_source_file, parent, specifier, None);
        }
        _ => {}
    }
}

fn make_import_specifier(
    change_tracker: &change::Tracker,
    property_name: &'static str,
    name: &'static str,
) -> P<Node> {
    let property_name =
        (property_name != name).then(|| change_tracker.new_identifier(property_name));
    change_tracker.new_import_specifier(false, property_name, change_tracker.new_identifier(name))
}

fn make_export_specifier(
    change_tracker: &change::Tracker,
    property_name: &'static str,
    name: &'static str,
) -> P<Node> {
    let property_name =
        (property_name != name).then(|| change_tracker.new_identifier(property_name));
    change_tracker.new_export_specifier(false, property_name, change_tracker.new_identifier(name))
}
