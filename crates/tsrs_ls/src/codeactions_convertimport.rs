use std::sync::Arc;

use tsrs_ast::{self as ast, Kind, Node, NodeFlags, SourceFile, Symbol, SymbolFlags};
use tsrs_checker::Checker;
use tsrs_core::collections::OrderedMap;
use tsrs_core::context::Context;
use tsrs_core::{P, alloc_str};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;

use crate::astnav;
use crate::change;
use crate::codeactions_refactor::{
    RefactorAction, RefactorContext, RefactorProvider, disabled_action,
    each_symbol_reference_in_file, get_parent_node_in_span, get_unique_name,
};
use crate::lsutil;

// Port of TypeScript 6.0 src/services/refactors/convertImport.ts; the Go language service has no counterpart
// yet. JSDoc `@import` tags are not ported: only import declarations are converted. As in the Go compiler,
// `allowSyntheticDefaultImports` counts as on unless it is set to false.
const NAMED_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.import.named");
const NAMESPACE_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.import.namespace");
const DEFAULT_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.rewrite.import.default");

pub static CONVERT_IMPORT_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[NAMED_KIND, DEFAULT_KIND, NAMESPACE_KIND],
        get_refactor_actions: get_refactor_actions_to_convert_import,
    });

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConvertTo {
    Named,
    Default,
    Namespace,
}

impl ConvertTo {
    fn description(self) -> String {
        match self {
            ConvertTo::Named => {
                diagnostics::CONVERT_NAMESPACE_IMPORT_TO_NAMED_IMPORTS.localize(&[])
            }
            ConvertTo::Default => {
                diagnostics::CONVERT_NAMED_IMPORTS_TO_DEFAULT_IMPORT.localize(&[])
            }
            ConvertTo::Namespace => {
                diagnostics::CONVERT_NAMED_IMPORTS_TO_NAMESPACE_IMPORT.localize(&[])
            }
        }
    }

    fn kind(self) -> lsproto::CodeActionKind {
        match self {
            ConvertTo::Named => NAMED_KIND,
            ConvertTo::Default => DEFAULT_KIND,
            ConvertTo::Namespace => NAMESPACE_KIND,
        }
    }
}

struct ImportConversionInfo {
    convert_to: ConvertTo,
    import: P<Node>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_refactor_actions_to_convert_import(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let source_file = refactor_context.source_file;
    let mut checker = refactor_context.program.get_type_checker_for_file(context, source_file);
    let invoked = refactor_context.trigger_kind == Some(lsproto::CodeActionTriggerKind::INVOKED);
    match get_import_conversion_info(refactor_context, &mut checker, invoked) {
        None => return Ok(Vec::new()),
        Some(Err(error)) => {
            return Ok([ConvertTo::Named, ConvertTo::Default, ConvertTo::Namespace]
                .into_iter()
                .map(|action| disabled_action(action.description(), action.kind(), &error))
                .collect());
        }
        Some(Ok(_)) => {}
    }
    let Some(Ok(info)) = get_import_conversion_info(refactor_context, &mut checker, true) else {
        return Ok(Vec::new());
    };

    let mut change_tracker = change::new_tracker(
        context,
        &refactor_context.program.options(),
        refactor_context.ls.format_options(),
        Arc::clone(&refactor_context.ls.converters),
    );
    if info.convert_to == ConvertTo::Named {
        do_change_namespace_to_named(
            source_file,
            &mut checker,
            &mut change_tracker,
            info.import,
            allow_synthetic_default_imports(refactor_context),
        );
    } else {
        do_change_named_to_namespace_or_default(
            source_file,
            &mut checker,
            &mut change_tracker,
            info.import,
            info.convert_to == ConvertTo::Default,
        );
    }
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
        description: info.convert_to.description(),
        kind: info.convert_to.kind(),
        edit: lsproto::WorkspaceEdit { changes: Some(lsp_changes), ..Default::default() },
        ..Default::default()
    }])
}

fn allow_synthetic_default_imports(refactor_context: &RefactorContext) -> bool {
    !refactor_context.program.options().allow_synthetic_default_imports.is_false()
}

fn get_import_conversion_info(
    refactor_context: &RefactorContext,
    checker: &mut Checker,
    consider_partial_spans: bool,
) -> Option<Result<ImportConversionInfo, String>> {
    let source_file = refactor_context.source_file;
    let span = refactor_context.span;
    let start = span.pos().expect_source("refactor spans have source positions");
    let end = span.end().expect_source("refactor spans have source positions");
    let token = astnav::get_token_at_position(source_file, start);
    let import_declaration = if consider_partial_spans {
        ast::find_ancestor(token, ast::is_import_declaration)
    } else {
        get_parent_node_in_span(token, source_file, span)
    };
    let Some(import_declaration) = import_declaration.filter(|&n| ast::is_import_declaration(n))
    else {
        return Some(Err("Selection is not an import declaration.".to_string()));
    };

    let next_token = import_declaration
        .parent()
        .and_then(|parent| astnav::find_next_token(import_declaration, parent, source_file));
    if let Some(next_token) = next_token
        && end > astnav::get_start_of_node(next_token, source_file, false)
    {
        return None;
    }

    let Some(import_clause) = import_declaration.import_clause() else {
        return Some(Err(diagnostics::COULD_NOT_FIND_IMPORT_CLAUSE.localize(&[])));
    };
    let Some(named_bindings) = import_clause.as_import_clause().named_bindings else {
        return Some(Err(
            diagnostics::COULD_NOT_FIND_NAMESPACE_IMPORT_OR_NAMED_IMPORTS.localize(&[])
        ));
    };
    if named_bindings.kind() == Kind::NamespaceImport {
        return Some(Ok(ImportConversionInfo {
            convert_to: ConvertTo::Named,
            import: named_bindings,
        }));
    }
    let should_use_default = allow_synthetic_default_imports(refactor_context)
        && import_declaration
            .module_specifier()
            .is_some_and(|specifier| is_export_equals_module(specifier, checker));
    Some(Ok(ImportConversionInfo {
        convert_to: if should_use_default { ConvertTo::Default } else { ConvertTo::Namespace },
        import: named_bindings,
    }))
}

fn is_export_equals_module(module_specifier: P<Node>, checker: &mut Checker) -> bool {
    let Some(external_module) =
        checker.resolve_external_module_name_exported(module_specifier, None)
    else {
        return false;
    };
    checker.resolve_external_module_symbol_exported(external_module) != external_module
}

fn right_of_access(node: P<Node>) -> Option<P<Node>> {
    if node.kind() == Kind::QualifiedName {
        Some(node.as_qualified_name().right())
    } else {
        node.name()
    }
}

fn left_of_access(node: P<Node>) -> Option<P<Node>> {
    if node.kind() == Kind::QualifiedName {
        Some(node.as_qualified_name().left())
    } else {
        node.expression()
    }
}

fn do_change_namespace_to_named(
    source_file: P<SourceFile>,
    checker: &mut Checker,
    change_tracker: &mut change::Tracker,
    to_convert: P<Node>,
    allow_synthetic_default_imports: bool,
) {
    let Some(namespace_name) = to_convert.name() else {
        return;
    };
    let Some(import_clause) = to_convert.parent() else {
        return;
    };
    let mut used_as_namespace_or_default = false;
    let mut nodes_to_replace: Vec<(P<Node>, &'static str)> = Vec::new();
    let mut conflicting_names: Vec<&'static str> = Vec::new();

    for id in each_symbol_reference_in_file(namespace_name, checker, source_file) {
        let access = id.parent().filter(|&parent| {
            (ast::is_property_access_expression(parent) || parent.kind() == Kind::QualifiedName)
                && left_of_access(parent) == Some(id)
        });
        let Some((access, right)) =
            access.and_then(|access| right_of_access(access).map(|right| (access, right)))
        else {
            used_as_namespace_or_default = true;
            continue;
        };
        let export_name = right.text();
        if checker.resolve_name_exported(export_name, id, SymbolFlags::All, true).is_some()
            && !conflicting_names.contains(&export_name)
        {
            conflicting_names.push(export_name);
        }
        nodes_to_replace.push((access, export_name));
    }

    let mut export_name_to_import_name: OrderedMap<&'static str, &'static str> =
        OrderedMap::default();
    for &(access, export_name) in &nodes_to_replace {
        let import_name = *export_name_to_import_name.entry(export_name).or_insert_with(|| {
            if conflicting_names.contains(&export_name) {
                alloc_str(&get_unique_name(export_name, source_file))
            } else {
                export_name
            }
        });
        let identifier = change_tracker.new_identifier(import_name);
        change_tracker.replace_node(source_file, access, identifier, None);
    }

    let import_specifiers = export_name_to_import_name
        .iter()
        .map(|(&property_name, &name)| {
            let property_name =
                (name != property_name).then(|| change_tracker.new_identifier(property_name));
            change_tracker.new_import_specifier(
                false,
                property_name,
                change_tracker.new_identifier(name),
            )
        })
        .collect::<Vec<_>>();

    let import_declaration = import_clause.parent().filter(|&n| ast::is_import_declaration(n));
    if used_as_namespace_or_default
        && !allow_synthetic_default_imports
        && let Some(import_declaration) = import_declaration
    {
        let new_import = create_import(change_tracker, import_declaration, import_specifiers);
        change_tracker.insert_node_after(source_file, import_declaration, new_import);
    } else {
        let default_import_name = used_as_namespace_or_default
            .then(|| change_tracker.new_identifier(namespace_name.text()));
        let new_clause =
            create_import_clause(change_tracker, default_import_name, import_specifiers);
        change_tracker.replace_node(source_file, import_clause, new_clause, None);
    }
}

fn do_change_named_to_namespace_or_default(
    source_file: P<SourceFile>,
    checker: &mut Checker,
    change_tracker: &mut change::Tracker,
    to_convert: P<Node>,
    should_use_default: bool,
) {
    let Some(import_declaration) = to_convert.parent().and_then(|clause| clause.parent()) else {
        return;
    };
    let elements = to_convert.elements();

    let mut to_convert_symbols: Vec<P<Symbol>> = Vec::new();
    for &named_import in elements {
        if let Some(symbol) =
            named_import.name().and_then(|name| checker.get_symbol_at_location_exported(name))
        {
            to_convert_symbols.push(symbol);
        }
    }
    let preferred_name = match import_declaration.module_specifier() {
        Some(specifier) if ast::is_string_literal(specifier) => {
            lsutil::module_specifier_to_valid_identifier(specifier.text(), false)
        }
        _ => "module".to_string(),
    };
    let references = elements
        .iter()
        .map(|&element| match element.name() {
            Some(name) => each_symbol_reference_in_file(name, checker, source_file),
            None => Vec::new(),
        })
        .collect::<Vec<_>>();
    let namespace_name_conflicts = references.iter().flatten().any(|&id| {
        match checker.resolve_name_exported(&preferred_name, id, SymbolFlags::All, true) {
            Some(symbol) if to_convert_symbols.contains(&symbol) => {
                id.parent().is_some_and(ast::is_export_specifier)
            }
            Some(_) => true,
            None => false,
        }
    });
    let namespace_import_name: &'static str = alloc_str(&if namespace_name_conflicts {
        get_unique_name(&preferred_name, source_file)
    } else {
        preferred_name
    });

    let mut needed_named_imports: Vec<P<Node>> = Vec::new();
    for (&element, element_references) in elements.iter().zip(&references) {
        let Some(property_name) = element.property_name_or_name() else {
            continue;
        };
        for &id in element_references {
            let Some(parent) = id.parent() else {
                continue;
            };
            if ast::is_export_specifier(parent) {
                if !needed_named_imports.contains(&element) {
                    needed_named_imports.push(element);
                }
                continue;
            }
            let namespace = change_tracker.new_identifier(namespace_import_name);
            let property = clone_name(change_tracker, property_name);
            let access = if property_name.kind() == Kind::StringLiteral {
                change_tracker.new_element_access_expression(
                    namespace,
                    None,
                    property,
                    NodeFlags::None,
                )
            } else {
                change_tracker.new_property_access_expression(
                    namespace,
                    None,
                    property,
                    NodeFlags::None,
                )
            };
            if ast::is_shorthand_property_assignment(parent) {
                let assignment = change_tracker.new_property_assignment(
                    None,
                    change_tracker.new_identifier(id.text()),
                    None,
                    None,
                    access,
                );
                change_tracker.replace_node(source_file, parent, assignment, None);
            } else {
                change_tracker.replace_node(source_file, id, access, None);
            }
        }
    }

    let namespace = change_tracker.new_identifier(namespace_import_name);
    let replacement =
        if should_use_default { namespace } else { change_tracker.new_namespace_import(namespace) };
    change_tracker.replace_node(source_file, to_convert, replacement, None);

    if !needed_named_imports.is_empty() && ast::is_import_declaration(import_declaration) {
        let new_named_imports = needed_named_imports
            .iter()
            .filter_map(|&element| {
                let name = clone_name(change_tracker, element.name()?);
                let property_name = element
                    .property_name()
                    .map(|property_name| clone_name(change_tracker, property_name));
                Some(change_tracker.new_import_specifier(
                    element.is_type_only(),
                    property_name,
                    name,
                ))
            })
            .collect::<Vec<_>>();
        let new_import = create_import(change_tracker, import_declaration, new_named_imports);
        change_tracker.insert_node_after(source_file, import_declaration, new_import);
    }
}

fn clone_name(change_tracker: &change::Tracker, name: P<Node>) -> P<Node> {
    change_tracker.deep_clone_node(Some(name)).expect("cloning a node yields a node")
}

fn create_import(
    change_tracker: &change::Tracker,
    node: P<Node>,
    elements: Vec<P<Node>>,
) -> P<Node> {
    let import_clause = create_import_clause(change_tracker, None, elements);
    change_tracker.new_import_declaration(
        None,
        Some(import_clause),
        node.as_import_declaration().module_specifier,
        None,
    )
}

fn create_import_clause(
    change_tracker: &change::Tracker,
    default_import_name: Option<P<Node>>,
    elements: Vec<P<Node>>,
) -> P<Node> {
    let named_imports = (!elements.is_empty())
        .then(|| change_tracker.new_named_imports(change_tracker.new_node_list(elements)));
    change_tracker.new_import_clause(Kind::Unknown, default_import_name, named_imports)
}
