use std::cell::RefCell;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tsrs_ast::{self as ast, Kind, Node, SourceFile, Symbol, SymbolFlags, SymbolTable};
use tsrs_checker::{
    self as checker, Checker, Flags, IndexInfo, InternalFlags, ObjectFlags, Signature,
    SignatureKind, Type, TypeFlags,
};
use tsrs_core::P;
use tsrs_core::collections::OrderedMap;
use tsrs_core::context::Context;
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;

use crate::astnav;
use crate::autoimport::{self, IdToSymbol, ImportAdder};
use crate::change::{self, NodeOptions};
use crate::codeactions::{CodeAction, CodeFixContext, CodeFixProvider};
use crate::findallreferences::EntryKind;

// Port of TypeScript 6.0 src/services/codefixes/inferFromUsage.ts; the Go language service has no counterpart
// yet. Not ported: the JSDoc annotation path for JavaScript files (annotateJSDoc*, no fix is offered there), the
// fix-all action (Infer all types from usage), the symbol accessibility check of getTypeNodeIfAccessible, and
// annotating a declaration that lives in another file than the diagnostic.
const INFER_FROM_USAGE_FIX_ID: &str = "inferFromUsage";

fn infer_from_usage_error_codes() -> &'static [i32] {
    static CODES: std::sync::LazyLock<Vec<i32>> = std::sync::LazyLock::new(|| {
        vec![
            diagnostics::VARIABLE_0_IMPLICITLY_HAS_TYPE_1_IN_SOME_LOCATIONS_WHERE_ITS_TYPE_CANNOT_BE_DETERMINED.code(),
            diagnostics::VARIABLE_0_IMPLICITLY_HAS_AN_1_TYPE.code(),
            diagnostics::PARAMETER_0_IMPLICITLY_HAS_AN_1_TYPE.code(),
            diagnostics::REST_PARAMETER_0_IMPLICITLY_HAS_AN_ANY_TYPE.code(),
            diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_ITS_GET_ACCESSOR_LACKS_A_RETURN_TYPE_ANNOTATION.code(),
            diagnostics::X_0_WHICH_LACKS_RETURN_TYPE_ANNOTATION_IMPLICITLY_HAS_AN_1_RETURN_TYPE.code(),
            diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_ITS_SET_ACCESSOR_LACKS_A_PARAMETER_TYPE_ANNOTATION.code(),
            diagnostics::MEMBER_0_IMPLICITLY_HAS_AN_1_TYPE.code(),
            diagnostics::VARIABLE_0_IMPLICITLY_HAS_TYPE_1_IN_SOME_LOCATIONS_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::VARIABLE_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::PARAMETER_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::REST_PARAMETER_0_IMPLICITLY_HAS_AN_ANY_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BUT_A_BETTER_TYPE_FOR_ITS_GET_ACCESSOR_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::X_0_IMPLICITLY_HAS_AN_1_RETURN_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BUT_A_BETTER_TYPE_FOR_ITS_SET_ACCESSOR_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::MEMBER_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE.code(),
            diagnostics::X_THIS_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_IT_DOES_NOT_HAVE_A_TYPE_ANNOTATION.code(),
        ]
    });
    &CODES
}

pub static INFER_FROM_USAGE_PROVIDER: std::sync::LazyLock<CodeFixProvider> =
    std::sync::LazyLock::new(|| CodeFixProvider {
        error_codes: infer_from_usage_error_codes(),
        get_code_actions: get_code_actions_to_infer_from_usage,
        get_all_code_actions: None,
    });

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorKind {
    VariableDeclaration,
    VariableUse,
    Parameter,
    RestParameter,
    GetAccessor,
    SetAccessor,
    This,
}

enum Target {
    Variable(P<Node>),
    Parameters { function: P<Node>, parameter: P<Node> },
    GetAccessor(P<Node>),
    SetAccessor(P<Node>),
    This(P<Node>),
}

impl Target {
    fn declaration(&self) -> P<Node> {
        match *self {
            Target::Variable(declaration) => declaration,
            Target::Parameters { parameter, .. } => parameter,
            Target::GetAccessor(function)
            | Target::SetAccessor(function)
            | Target::This(function) => function,
        }
    }
}

type References = FxHashMap<P<Node>, Vec<P<Node>>>;

fn error_kind(error_code: i32) -> Option<ErrorKind> {
    let is = |messages: &[&diagnostics::Message]| messages.iter().any(|m| m.code() == error_code);
    if is(&[
        &diagnostics::MEMBER_0_IMPLICITLY_HAS_AN_1_TYPE,
        &diagnostics::MEMBER_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
        &diagnostics::VARIABLE_0_IMPLICITLY_HAS_TYPE_1_IN_SOME_LOCATIONS_WHERE_ITS_TYPE_CANNOT_BE_DETERMINED,
        &diagnostics::VARIABLE_0_IMPLICITLY_HAS_TYPE_1_IN_SOME_LOCATIONS_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::VariableDeclaration);
    }
    if is(&[
        &diagnostics::VARIABLE_0_IMPLICITLY_HAS_AN_1_TYPE,
        &diagnostics::VARIABLE_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::VariableUse);
    }
    if is(&[
        &diagnostics::PARAMETER_0_IMPLICITLY_HAS_AN_1_TYPE,
        &diagnostics::PARAMETER_0_IMPLICITLY_HAS_AN_1_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::Parameter);
    }
    if is(&[
        &diagnostics::REST_PARAMETER_0_IMPLICITLY_HAS_AN_ANY_TYPE,
        &diagnostics::REST_PARAMETER_0_IMPLICITLY_HAS_AN_ANY_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::RestParameter);
    }
    if is(&[
        &diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_ITS_GET_ACCESSOR_LACKS_A_RETURN_TYPE_ANNOTATION,
        &diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BUT_A_BETTER_TYPE_FOR_ITS_GET_ACCESSOR_MAY_BE_INFERRED_FROM_USAGE,
        &diagnostics::X_0_WHICH_LACKS_RETURN_TYPE_ANNOTATION_IMPLICITLY_HAS_AN_1_RETURN_TYPE,
        &diagnostics::X_0_IMPLICITLY_HAS_AN_1_RETURN_TYPE_BUT_A_BETTER_TYPE_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::GetAccessor);
    }
    if is(&[
        &diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_ITS_SET_ACCESSOR_LACKS_A_PARAMETER_TYPE_ANNOTATION,
        &diagnostics::PROPERTY_0_IMPLICITLY_HAS_TYPE_ANY_BUT_A_BETTER_TYPE_FOR_ITS_SET_ACCESSOR_MAY_BE_INFERRED_FROM_USAGE,
    ]) {
        return Some(ErrorKind::SetAccessor);
    }
    if is(&[
        &diagnostics::X_THIS_IMPLICITLY_HAS_TYPE_ANY_BECAUSE_IT_DOES_NOT_HAVE_A_TYPE_ANNOTATION,
    ]) {
        return Some(ErrorKind::This);
    }
    None
}

fn get_code_actions_to_infer_from_usage(
    context: &Context,
    fix_context: &CodeFixContext,
) -> Result<Vec<CodeAction>, lsproto::Error> {
    let source_file = fix_context.source_file;
    if ast::is_source_file_js(source_file) {
        return Ok(Vec::new());
    }
    let Some(kind) = error_kind(fix_context.error_code) else {
        return Ok(Vec::new());
    };
    let start = fix_context.span.pos().expect_source("code-fix spans have source positions");
    let token = astnav::get_token_at_position(source_file, start);
    if !ast::is_parameter_property_modifier(token.kind())
        && !matches!(token.kind(), Kind::Identifier | Kind::DotDotDotToken | Kind::ThisKeyword)
    {
        return Ok(Vec::new());
    }
    let Some(target) = get_target(context, fix_context, token, kind) else {
        return Ok(Vec::new());
    };
    let Some(name) = ast::get_name_of_declaration(target.declaration()) else {
        return Ok(Vec::new());
    };
    let references = collect_references(context, fix_context, &target);

    let mut type_checker = fix_context.program.get_type_checker_for_file(context, source_file);
    let mut change_tracker = change::new_tracker(
        context,
        &fix_context.program.options(),
        fix_context.ls.format_options(),
        Arc::clone(&fix_context.ls.converters),
    );
    let mut fixer = Fixer {
        context,
        fix_context,
        source_file,
        change_tracker: &mut change_tracker,
        import_adder: None,
        inference: Inference::new(&mut type_checker, &references),
    };
    fixer.do_change(&target)?;
    let mut import_adder = fixer.import_adder.take();

    let (mut changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return Ok(Vec::new());
    }
    let mut file_changes = changes
        .shift_remove(crate::lsconv::Script::original_file_name(&source_file))
        .unwrap_or_default();
    if file_changes.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(import_adder) = import_adder.as_deref_mut()
        && import_adder.has_fixes()
    {
        file_changes.extend(import_adder.edits());
    }
    let name_text =
        tsrs_scanner::get_text_of_node_from_source_text(source_file.text(), name, false);
    Ok(vec![CodeAction {
        description: get_diagnostic(kind, token).localize(&[&name_text]),
        changes: file_changes,
        fix_id: INFER_FROM_USAGE_FIX_ID.to_string(),
    }])
}

fn get_diagnostic(kind: ErrorKind, token: P<Node>) -> &'static diagnostics::Message {
    match kind {
        ErrorKind::Parameter => {
            if ast::get_containing_function(token).is_some_and(ast::is_set_accessor_declaration) {
                &diagnostics::INFER_TYPE_OF_0_FROM_USAGE
            } else {
                &diagnostics::INFER_PARAMETER_TYPES_FROM_USAGE
            }
        }
        ErrorKind::RestParameter => &diagnostics::INFER_PARAMETER_TYPES_FROM_USAGE,
        ErrorKind::This => &diagnostics::INFER_THIS_TYPE_OF_0_FROM_USAGE,
        _ => &diagnostics::INFER_TYPE_OF_0_FROM_USAGE,
    }
}

fn get_target(
    context: &Context,
    fix_context: &CodeFixContext,
    token: P<Node>,
    kind: ErrorKind,
) -> Option<Target> {
    let source_file = fix_context.source_file;
    let parent = token.parent()?;
    match kind {
        ErrorKind::VariableDeclaration => {
            return (ast::is_variable_declaration(parent)
                || ast::is_property_declaration(parent)
                || ast::is_property_signature_declaration(parent))
            .then_some(Target::Variable(parent));
        }
        ErrorKind::VariableUse => {
            let declaration = {
                let mut type_checker =
                    fix_context.program.get_type_checker_for_file(context, source_file);
                type_checker.get_symbol_at_location_exported(token)?.value_declaration()?
            };
            return (ast::is_variable_declaration(declaration)
                && ast::get_source_file_of_node(declaration) == Some(source_file))
            .then_some(Target::Variable(declaration));
        }
        _ => {}
    }

    let function = ast::get_containing_function(token)?;
    match kind {
        ErrorKind::Parameter | ErrorKind::RestParameter => {
            if kind == ErrorKind::Parameter && ast::is_set_accessor_declaration(function) {
                return Some(Target::SetAccessor(function));
            }
            ast::is_parameter_declaration(parent)
                .then_some(Target::Parameters { function, parameter: parent })
        }
        ErrorKind::GetAccessor => (ast::is_get_accessor_declaration(function)
            && function.name().is_some_and(ast::is_identifier))
        .then_some(Target::GetAccessor(function)),
        ErrorKind::SetAccessor => {
            ast::is_set_accessor_declaration(function).then_some(Target::SetAccessor(function))
        }
        ErrorKind::This => (ast::is_function_declaration(function)
            || ast::is_function_expression(function))
        .then_some(Target::This(function)),
        ErrorKind::VariableDeclaration | ErrorKind::VariableUse => None,
    }
}

fn collect_references(
    context: &Context,
    fix_context: &CodeFixContext,
    target: &Target,
) -> References {
    let mut references = References::default();
    let mut add = |token: Option<P<Node>>| {
        if let Some(token) = token
            && !references.contains_key(&token)
        {
            references.insert(token, get_references(context, fix_context, token));
        }
    };
    let identifier = |node: Option<P<Node>>| node.filter(|name| ast::is_identifier(*name));
    match *target {
        Target::Variable(declaration) => add(identifier(declaration.name())),
        Target::Parameters { function, .. } => {
            add(get_function_search_token(function, fix_context.source_file));
            for parameter in function.parameters() {
                add(identifier(parameter.name()));
            }
        }
        Target::GetAccessor(function) => add(identifier(function.name())),
        Target::SetAccessor(function) => {
            add(identifier(function.name()));
            add(identifier(function.parameters().first().and_then(|parameter| parameter.name())));
        }
        Target::This(function) => add(get_function_search_token(function, fix_context.source_file)),
    }
    references
}

fn get_references(context: &Context, fix_context: &CodeFixContext, token: P<Node>) -> Vec<P<Node>> {
    let entries = fix_context.ls.get_referenced_symbols_for_node_exported(
        context,
        astnav::get_start_of_node(token, fix_context.source_file, false),
        token,
        fix_context.program.get_source_files(),
    );
    entries
        .iter()
        .flat_map(|entry| entry.references().iter())
        .filter(|reference| reference.kind != EntryKind::Range)
        .filter_map(|reference| reference.node())
        .filter(|node| ast::is_identifier(*node))
        .collect()
}

fn get_function_search_token(function: P<Node>, source_file: P<SourceFile>) -> Option<P<Node>> {
    match function.kind() {
        Kind::Constructor => {
            astnav::find_child_of_kind(function, Kind::ConstructorKeyword, source_file)
        }
        Kind::ArrowFunction | Kind::FunctionExpression => {
            let parent = function.parent()?;
            if (ast::is_variable_declaration(parent) || ast::is_property_declaration(parent))
                && parent.name().is_some_and(ast::is_identifier)
            {
                parent.name()
            } else {
                function.name()
            }
        }
        Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::MethodSignature => {
            function.name()
        }
        _ => None,
    }
}

struct Fixer<'a> {
    context: &'a Context,
    fix_context: &'a CodeFixContext<'a>,
    source_file: P<SourceFile>,
    change_tracker: &'a mut change::Tracker,
    import_adder: Option<Box<dyn ImportAdder>>,
    inference: Inference<'a>,
}

impl Fixer<'_> {
    fn do_change(&mut self, target: &Target) -> Result<(), lsproto::Error> {
        match *target {
            Target::Variable(declaration) => self.annotate_variable_declaration(declaration),
            Target::Parameters { function, parameter } => {
                self.annotate_parameters(function, parameter)
            }
            Target::GetAccessor(function) => {
                let Some(name) = function.name() else {
                    return Ok(());
                };
                let t = self.inference.infer_type_for_variable_from_usage(name);
                self.annotate(function, t).map(|_| ())
            }
            Target::SetAccessor(function) => self.annotate_set_accessor(function),
            Target::This(function) => self.annotate_this(function),
        }
    }

    fn annotate_variable_declaration(
        &mut self,
        declaration: P<Node>,
    ) -> Result<(), lsproto::Error> {
        let Some(name) = declaration.name().filter(|name| ast::is_identifier(*name)) else {
            return Ok(());
        };
        let t = self.inference.infer_type_for_variable_from_usage(name);
        self.annotate(declaration, t).map(|_| ())
    }

    fn annotate_parameters(
        &mut self,
        function: P<Node>,
        parameter: P<Node>,
    ) -> Result<(), lsproto::Error> {
        if !parameter.name().is_some_and(ast::is_identifier) {
            return Ok(());
        }
        let search_token = get_function_search_token(function, self.source_file);
        let parameter_inferences =
            self.inference.infer_type_for_parameters_from_usage(function, search_token);
        let mut annotated = false;
        for (declaration, t) in parameter_inferences {
            if declaration.type_node().is_none() && declaration.initializer().is_none() {
                annotated |= self.annotate(declaration, t)?;
            }
        }
        if annotated && ast::is_arrow_function(function) {
            self.change_tracker.parenthesize_arrow_parameters(self.source_file, function);
        }
        Ok(())
    }

    fn annotate_this(&mut self, function: P<Node>) -> Result<(), lsproto::Error> {
        let Some(search_token) = get_function_search_token(function, self.source_file) else {
            return Ok(());
        };
        let references = self.inference.references_of(search_token);
        if references.is_empty() {
            return Ok(());
        }
        let this_inference = self.inference.this_parameter(&references);
        let Some(type_node) = self.get_type_node(this_inference, function)? else {
            return Ok(());
        };
        let Some(open_paren) =
            astnav::find_child_of_kind(function, Kind::OpenParenToken, self.source_file)
        else {
            return Ok(());
        };
        let start = astnav::get_start_of_node(open_paren, self.source_file, false) + 1;
        let suffix = if function.parameters().is_empty() { "" } else { ", " };
        self.change_tracker.insert_node_at(
            self.source_file,
            start,
            type_node,
            NodeOptions {
                prefix: "this: ".to_string(),
                suffix: suffix.to_string(),
                ..Default::default()
            },
        );
        Ok(())
    }

    fn annotate_set_accessor(&mut self, set_accessor: P<Node>) -> Result<(), lsproto::Error> {
        let Some(&parameter) = set_accessor.parameters().first() else {
            return Ok(());
        };
        let (Some(accessor_name), Some(parameter_name)) = (
            set_accessor.name().filter(|name| ast::is_identifier(*name)),
            parameter.name().filter(|name| ast::is_identifier(*name)),
        ) else {
            return Ok(());
        };
        let mut t = self.inference.infer_type_for_variable_from_usage(accessor_name);
        if t == self.inference.checker.get_any_type() {
            t = self.inference.infer_type_for_variable_from_usage(parameter_name);
        }
        self.annotate(parameter, t)?;
        Ok(())
    }

    fn annotate(&mut self, declaration: P<Node>, t: P<Type>) -> Result<bool, lsproto::Error> {
        let Some(type_node) = self.get_type_node(t, declaration)? else {
            return Ok(false);
        };
        Ok(self.change_tracker.try_insert_type_annotation(self.source_file, declaration, type_node))
    }

    fn get_type_node(
        &mut self,
        t: P<Type>,
        enclosing_declaration: P<Node>,
    ) -> Result<Option<P<Node>>, lsproto::Error> {
        let id_to_symbol: IdToSymbol = P::new(RefCell::new(FxHashMap::default()));
        let node_builder = checker::new_node_builder_ex(
            self.inference.checker,
            self.change_tracker.emit_context,
            Some(id_to_symbol),
        );
        let type_node = node_builder.type_to_type_node(
            self.inference.checker,
            t,
            Some(enclosing_declaration),
            Flags::NoTruncation,
            InternalFlags::AllowUnresolvedNames,
            None,
        );
        let Some(type_node) = type_node else {
            return Ok(None);
        };
        let (importable_type_node, symbols) =
            autoimport::try_get_auto_importable_reference_from_type_node(
                Some(type_node),
                id_to_symbol,
            );
        let Some(importable_type_node) = importable_type_node.filter(|_| !symbols.is_empty())
        else {
            return Ok(Some(type_node));
        };
        if self.import_adder.is_none() {
            let view = self
                .fix_context
                .ls
                .get_prepared_auto_import_view(self.source_file, self.inference.checker)?;
            self.import_adder = Some(autoimport::new_import_adder(
                self.context,
                self.fix_context.program,
                self.inference.checker,
                self.source_file,
                view,
                self.fix_context.ls.format_options(),
                Arc::clone(&self.fix_context.ls.converters),
                self.fix_context.ls.user_preferences().clone(),
            ));
        }
        if let Some(import_adder) = self.import_adder.as_deref_mut() {
            for symbol in symbols {
                let symbol = self.inference.checker.get_export_symbol_of_symbol(symbol);
                if symbol.parent().is_some() {
                    import_adder.add_import_from_exported_symbol(
                        symbol, true, /*isValidTypeOnlyUseSite*/
                    );
                }
            }
        }
        Ok(Some(importable_type_node))
    }
}

#[derive(Clone)]
struct CallUsage {
    argument_types: Vec<P<Type>>,
    return_: Usage,
}

#[derive(Clone, Default)]
struct Usage {
    is_number: bool,
    is_string: bool,
    is_number_or_string: bool,
    candidate_types: Vec<P<Type>>,
    properties: OrderedMap<&'static str, Usage>,
    calls: Option<Vec<CallUsage>>,
    constructs: Option<Vec<CallUsage>>,
    number_index: Option<Box<Usage>>,
    string_index: Option<Box<Usage>>,
    candidate_this_types: Vec<P<Type>>,
}

struct Priority {
    high: fn(&Inference, P<Type>) -> bool,
    low: fn(&Inference, P<Type>) -> bool,
}

struct Inference<'a> {
    checker: &'a mut Checker,
    references: &'a References,
    string_number: P<Type>,
    builtins: [P<Type>; 4],
}

impl<'a> Inference<'a> {
    fn new(checker: &'a mut Checker, references: &'a References) -> Inference<'a> {
        let string_type = checker.get_string_type();
        let number_type = checker.get_number_type();
        let any_type = checker.get_any_type();
        let string_number = checker.get_union_type_exported(&[string_type, number_type]);
        let builtins = [
            string_type,
            number_type,
            checker.create_array_type_exported(any_type),
            checker.create_promise_type_exported(any_type),
        ];
        Inference { checker, references, string_number, builtins }
    }

    fn references_of(&self, token: P<Node>) -> Vec<P<Node>> {
        self.references.get(&token).cloned().unwrap_or_default()
    }

    fn infer_type_for_variable_from_usage(&mut self, token: P<Node>) -> P<Type> {
        let references = self.references_of(token);
        let types = self.infer_types_from_references_single(&references);
        self.combine_types(&types)
    }

    fn infer_type_for_parameters_from_usage(
        &mut self,
        function: P<Node>,
        search_token: Option<P<Node>>,
    ) -> Vec<(P<Node>, P<Type>)> {
        if let Some(search_token) = search_token {
            let references = self.references_of(search_token);
            if !references.is_empty() {
                return self.parameters(function, &references);
            }
        }
        function
            .parameters()
            .iter()
            .map(|&parameter| {
                let t = match parameter.name().filter(|name| ast::is_identifier(*name)) {
                    Some(name) => self.infer_type_for_variable_from_usage(name),
                    None => self.checker.get_any_type(),
                };
                (parameter, t)
            })
            .collect()
    }

    fn parameters(
        &mut self,
        declaration: P<Node>,
        references: &[P<Node>],
    ) -> Vec<(P<Node>, P<Type>)> {
        let mut usage = Usage::default();
        for &reference in references {
            self.calculate_usage_of_node(reference, &mut usage);
        }
        let calls: Vec<&CallUsage> =
            usage.constructs.iter().flatten().chain(usage.calls.iter().flatten()).collect();
        let mut result = Vec::new();
        for (parameter_index, &parameter) in declaration.parameters().iter().enumerate() {
            let mut types = Vec::new();
            let is_rest = is_rest_parameter(parameter);
            for call in &calls {
                if call.argument_types.len() <= parameter_index {
                    types.push(self.checker.get_undefined_type());
                } else if is_rest {
                    for &argument_type in &call.argument_types[parameter_index..] {
                        types.push(
                            self.checker.get_base_type_of_literal_type_exported(argument_type),
                        );
                    }
                } else {
                    types.push(self.checker.get_base_type_of_literal_type_exported(
                        call.argument_types[parameter_index],
                    ));
                }
            }
            if let Some(name) = parameter.name().filter(|name| ast::is_identifier(*name)) {
                let name_references = self.references_of(name);
                let inferred = self.infer_types_from_references_single(&name_references);
                if is_rest {
                    for t in inferred {
                        if let Some(element_type) =
                            self.checker.get_element_type_of_array_type_exported(t)
                        {
                            types.push(element_type);
                        }
                    }
                } else {
                    types.extend(inferred);
                }
            }
            let t = self.combine_types(&types);
            let t = if is_rest { self.checker.create_array_type_exported(t) } else { t };
            result.push((parameter, t));
        }
        result
    }

    fn this_parameter(&mut self, references: &[P<Node>]) -> P<Type> {
        let mut usage = Usage::default();
        for &reference in references {
            self.calculate_usage_of_node(reference, &mut usage);
        }
        self.combine_types(&usage.candidate_this_types)
    }

    fn infer_types_from_references_single(&mut self, references: &[P<Node>]) -> Vec<P<Type>> {
        let mut usage = Usage::default();
        for &reference in references {
            self.calculate_usage_of_node(reference, &mut usage);
        }
        self.infer_types(&usage)
    }

    fn calculate_usage_of_node(&mut self, node: P<Node>, usage: &mut Usage) {
        let mut node = node;
        while ast::is_right_side_of_qualified_name_or_property_access(node) {
            let Some(parent) = node.parent() else {
                return;
            };
            node = parent;
        }
        let Some(parent) = node.parent() else {
            return;
        };
        match parent.kind() {
            Kind::ExpressionStatement => {
                let t = if ast::is_call_expression(node) {
                    self.checker.get_void_type()
                } else {
                    self.checker.get_any_type()
                };
                add_candidate_type(usage, Some(t));
            }
            Kind::PostfixUnaryExpression => usage.is_number = true,
            Kind::PrefixUnaryExpression => match parent.as_prefix_unary_expression().operator() {
                Kind::PlusPlusToken
                | Kind::MinusMinusToken
                | Kind::MinusToken
                | Kind::TildeToken => usage.is_number = true,
                Kind::PlusToken => usage.is_number_or_string = true,
                _ => {}
            },
            Kind::BinaryExpression => self.infer_type_from_binary_expression(node, parent, usage),
            Kind::CaseClause | Kind::DefaultClause => {
                let switch_statement = parent.parent().and_then(|case_block| case_block.parent());
                if let Some(expression) = switch_statement.and_then(|node| node.expression()) {
                    let t = self.checker.get_type_at_location(expression);
                    add_candidate_type(usage, Some(t));
                }
            }
            Kind::CallExpression | Kind::NewExpression => {
                if parent.expression() == Some(node) {
                    self.infer_type_from_call_expression(parent, usage);
                } else {
                    self.infer_type_from_contextual_type(node, usage);
                }
            }
            Kind::PropertyAccessExpression => {
                let Some(name) = parent.name() else {
                    return;
                };
                let mut property_usage =
                    usage.properties.shift_remove(name.text()).unwrap_or_default();
                self.calculate_usage_of_node(parent, &mut property_usage);
                usage.properties.insert(name.text(), property_usage);
            }
            Kind::ElementAccessExpression => {
                let argument_expression = parent.as_element_access_expression().argument_expression;
                if node == argument_expression {
                    usage.is_number_or_string = true;
                    return;
                }
                let index_type = self.checker.get_type_at_location(argument_expression);
                let mut index_usage = Usage::default();
                self.calculate_usage_of_node(parent, &mut index_usage);
                if index_type.flags().intersects(TypeFlags::NumberLike) {
                    usage.number_index = Some(Box::new(index_usage));
                } else {
                    usage.string_index = Some(Box::new(index_usage));
                }
            }
            Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment => {
                let Some(object_literal) = parent.parent() else {
                    return;
                };
                let node_with_real_type = object_literal
                    .parent()
                    .filter(|declaration| ast::is_variable_declaration(*declaration))
                    .unwrap_or(object_literal);
                let t = self.checker.get_type_at_location(node_with_real_type);
                add_candidate_this_type(usage, t);
            }
            Kind::PropertyDeclaration => {
                if let Some(class) = parent.parent() {
                    let t = self.checker.get_type_at_location(class);
                    add_candidate_this_type(usage, t);
                }
            }
            Kind::VariableDeclaration if parent.name() == Some(node) => {
                if let Some(initializer) = parent.initializer() {
                    let t = self.checker.get_type_at_location(initializer);
                    add_candidate_type(usage, Some(t));
                }
            }
            _ => self.infer_type_from_contextual_type(node, usage),
        }
    }

    fn infer_type_from_contextual_type(&mut self, node: P<Node>, usage: &mut Usage) {
        if ast::is_expression_node(node) {
            let t =
                self.checker.get_contextual_type_exported(node, tsrs_checker::ContextFlags::None);
            add_candidate_type(usage, t);
        }
    }

    fn infer_type_from_binary_expression(
        &mut self,
        node: P<Node>,
        parent: P<Node>,
        usage: &mut Usage,
    ) {
        let binary = parent.as_binary_expression();
        let (left, right) = (binary.left(), binary.right());
        let other = if left == node { right } else { left };
        match binary.operator_token().kind() {
            Kind::AsteriskAsteriskToken
            | Kind::AsteriskToken
            | Kind::SlashToken
            | Kind::PercentToken
            | Kind::LessThanLessThanToken
            | Kind::GreaterThanGreaterThanToken
            | Kind::GreaterThanGreaterThanGreaterThanToken
            | Kind::AmpersandToken
            | Kind::BarToken
            | Kind::CaretToken
            | Kind::MinusEqualsToken
            | Kind::AsteriskAsteriskEqualsToken
            | Kind::AsteriskEqualsToken
            | Kind::SlashEqualsToken
            | Kind::PercentEqualsToken
            | Kind::AmpersandEqualsToken
            | Kind::BarEqualsToken
            | Kind::CaretEqualsToken
            | Kind::LessThanLessThanEqualsToken
            | Kind::GreaterThanGreaterThanGreaterThanEqualsToken
            | Kind::GreaterThanGreaterThanEqualsToken
            | Kind::MinusToken
            | Kind::LessThanToken
            | Kind::LessThanEqualsToken
            | Kind::GreaterThanToken
            | Kind::GreaterThanEqualsToken => {
                let operand_type = self.checker.get_type_at_location(other);
                if operand_type.flags().intersects(TypeFlags::EnumLike) {
                    add_candidate_type(usage, Some(operand_type));
                } else {
                    usage.is_number = true;
                }
            }
            Kind::PlusEqualsToken | Kind::PlusToken => {
                let other_operand_type = self.checker.get_type_at_location(other);
                let flags = other_operand_type.flags();
                if flags.intersects(TypeFlags::EnumLike) {
                    add_candidate_type(usage, Some(other_operand_type));
                } else if flags.intersects(TypeFlags::NumberLike) {
                    usage.is_number = true;
                } else if flags.intersects(TypeFlags::StringLike) {
                    usage.is_string = true;
                } else if !flags.intersects(TypeFlags::Any) {
                    usage.is_number_or_string = true;
                }
            }
            Kind::EqualsToken
            | Kind::EqualsEqualsToken
            | Kind::EqualsEqualsEqualsToken
            | Kind::ExclamationEqualsEqualsToken
            | Kind::ExclamationEqualsToken
            | Kind::AmpersandAmpersandEqualsToken
            | Kind::QuestionQuestionEqualsToken
            | Kind::BarBarEqualsToken => {
                let t = self.checker.get_type_at_location(other);
                add_candidate_type(usage, Some(t));
            }
            Kind::InKeyword if node == left => usage.is_string = true,
            Kind::BarBarToken | Kind::QuestionQuestionToken
                if node == left
                    && parent.parent().is_some_and(|grandparent| {
                        ast::is_variable_declaration(grandparent)
                            || ast::is_assignment_expression(grandparent, true)
                    }) =>
            {
                let t = self.checker.get_type_at_location(right);
                add_candidate_type(usage, Some(t));
            }
            _ => {}
        }
    }

    fn infer_type_from_call_expression(&mut self, parent: P<Node>, usage: &mut Usage) {
        let mut call = CallUsage { argument_types: Vec::new(), return_: Usage::default() };
        for &argument in parent.arguments() {
            call.argument_types.push(self.checker.get_type_at_location(argument));
        }
        self.calculate_usage_of_node(parent, &mut call.return_);
        if parent.kind() == Kind::CallExpression {
            usage.calls.get_or_insert_default().push(call);
        } else {
            usage.constructs.get_or_insert_default().push(call);
        }
    }

    fn remove_low_priority_inferences(
        &self,
        inferences: &[P<Type>],
        priorities: &[Priority],
    ) -> Vec<P<Type>> {
        let mut to_remove: Vec<fn(&Inference, P<Type>) -> bool> = Vec::new();
        for &inference in inferences {
            for priority in priorities {
                if (priority.high)(self, inference) {
                    to_remove.push(priority.low);
                }
            }
        }
        inferences
            .iter()
            .copied()
            .filter(|&inference| to_remove.iter().all(|low| !low(self, inference)))
            .collect()
    }

    fn combine_from_usage(&mut self, usage: &Usage) -> P<Type> {
        let types = self.infer_types(usage);
        self.combine_types(&types)
    }

    fn combine_types(&mut self, inferences: &[P<Type>]) -> P<Type> {
        if inferences.is_empty() {
            return self.checker.get_any_type();
        }
        let priorities = [
            Priority {
                high: |inference, t| {
                    t == inference.checker.get_string_type()
                        || t == inference.checker.get_number_type()
                },
                low: |inference, t| t == inference.string_number,
            },
            Priority {
                high: |_, t| !t.flags().intersects(TypeFlags::Any | TypeFlags::Void),
                low: |_, t| t.flags().intersects(TypeFlags::Any | TypeFlags::Void),
            },
            Priority {
                high: |_, t| {
                    !t.flags().intersects(TypeFlags::Nullable | TypeFlags::Any | TypeFlags::Void)
                        && !is_anonymous(t)
                },
                low: |_, t| is_anonymous(t),
            },
        ];
        let mut good = self.remove_low_priority_inferences(inferences, &priorities);
        let anons: Vec<P<Type>> = good.iter().copied().filter(|&t| is_anonymous(t)).collect();
        if !anons.is_empty() {
            good.retain(|&t| !is_anonymous(t));
            good.push(self.combine_anonymous_types(&anons));
        }
        let base_types: Vec<P<Type>> =
            good.iter().map(|&t| self.checker.get_base_type_of_literal_type_exported(t)).collect();
        let union = self.checker.get_subtype_reduced_union_type_exported(&base_types);
        self.checker.get_widened_type_exported(union)
    }

    fn combine_anonymous_types(&mut self, anons: &[P<Type>]) -> P<Type> {
        if anons.len() == 1 {
            return anons[0];
        }
        let mut calls: Vec<P<Signature>> = Vec::new();
        let mut constructs: Vec<P<Signature>> = Vec::new();
        let mut string_indices: Vec<P<Type>> = Vec::new();
        let mut number_indices: Vec<P<Type>> = Vec::new();
        let mut string_index_readonly = false;
        let mut number_index_readonly = false;
        let mut props: OrderedMap<&'static str, Vec<P<Type>>> = OrderedMap::default();
        let string_type = self.checker.get_string_type();
        let number_type = self.checker.get_number_type();
        for &anon in anons {
            for &property in self.checker.get_properties_of_type_exported(anon) {
                let t = match property.value_declaration() {
                    Some(value_declaration) => self
                        .checker
                        .get_type_of_symbol_at_location(property, Some(value_declaration)),
                    None => None,
                };
                let t = t.unwrap_or_else(|| self.checker.get_any_type());
                props.entry(property.name()).or_default().push(t);
            }
            calls.extend(self.checker.get_signatures_of_type_exported(anon, SignatureKind::Call));
            constructs.extend(
                self.checker.get_signatures_of_type_exported(anon, SignatureKind::Construct),
            );
            if let Some(info) = self.checker.get_index_info_of_type_exported(anon, string_type) {
                string_indices.push(info.value_type());
                string_index_readonly = string_index_readonly || info.is_readonly();
            }
            if let Some(info) = self.checker.get_index_info_of_type_exported(anon, number_type) {
                number_indices.push(info.value_type());
                number_index_readonly = number_index_readonly || info.is_readonly();
            }
        }
        let members = SymbolTable::new();
        for (name, types) in props {
            let mut flags = SymbolFlags::Property;
            if types.len() < anons.len() {
                flags |= SymbolFlags::Optional;
            }
            let t = self.checker.get_union_type_exported(&types);
            let symbol = self.checker.new_transient_symbol_with_type_exported(flags, name, t);
            members.set(name, symbol);
        }
        let mut index_infos: Vec<P<IndexInfo>> = Vec::new();
        if !string_indices.is_empty() {
            let t = self.checker.get_union_type_exported(&string_indices);
            index_infos.push(Checker::new_index_info_exported(
                string_type,
                t,
                string_index_readonly,
            ));
        }
        if !number_indices.is_empty() {
            let t = self.checker.get_union_type_exported(&number_indices);
            index_infos.push(Checker::new_index_info_exported(
                number_type,
                t,
                number_index_readonly,
            ));
        }
        self.checker.new_anonymous_type_exported(
            anons[0].symbol(),
            members,
            &calls,
            &constructs,
            &index_infos,
        )
    }

    fn infer_types(&mut self, usage: &Usage) -> Vec<P<Type>> {
        let mut types = Vec::new();
        if usage.is_number {
            types.push(self.checker.get_number_type());
        }
        if usage.is_string {
            types.push(self.checker.get_string_type());
        }
        if usage.is_number_or_string {
            types.push(self.string_number);
        }
        if let Some(number_index) = &usage.number_index {
            let element_type = self.combine_from_usage(number_index);
            types.push(self.checker.create_array_type_exported(element_type));
        }
        if !usage.properties.is_empty()
            || usage.constructs.as_ref().is_some_and(|constructs| !constructs.is_empty())
            || usage.string_index.is_some()
        {
            types.push(self.infer_structural_type(usage));
        }

        let candidate_types: Vec<P<Type>> = usage
            .candidate_types
            .iter()
            .map(|&t| self.checker.get_base_type_of_literal_type_exported(t))
            .collect();
        if usage.calls.as_ref().is_some_and(|calls| !calls.is_empty()) {
            let mut union_types = vec![self.infer_structural_type(usage)];
            union_types.extend(candidate_types);
            types.push(self.checker.get_subtype_reduced_union_type_exported(&union_types));
        } else {
            types.extend(candidate_types);
        }

        types.extend(self.infer_named_types_from_properties(usage));
        types
    }

    fn infer_structural_type(&mut self, usage: &Usage) -> P<Type> {
        let members = SymbolTable::new();
        for (&name, property_usage) in &usage.properties {
            let t = self.combine_from_usage(property_usage);
            let symbol = self.checker.new_transient_symbol_with_type_exported(
                SymbolFlags::Property,
                name,
                t,
            );
            members.set(name, symbol);
        }
        let call_signatures: Vec<P<Signature>> =
            usage.calls.iter().map(|calls| self.get_signature_from_calls(calls)).collect();
        let construct_signatures: Vec<P<Signature>> =
            usage.constructs.iter().map(|calls| self.get_signature_from_calls(calls)).collect();
        let mut index_infos: Vec<P<IndexInfo>> = Vec::new();
        if let Some(string_index) = &usage.string_index {
            let t = self.combine_from_usage(string_index);
            index_infos.push(Checker::new_index_info_exported(
                self.checker.get_string_type(),
                t,
                false,
            ));
        }
        self.checker.new_anonymous_type_exported(
            None,
            members,
            &call_signatures,
            &construct_signatures,
            &index_infos,
        )
    }

    fn infer_named_types_from_properties(&mut self, usage: &Usage) -> Vec<P<Type>> {
        if usage.properties.is_empty() {
            return Vec::new();
        }
        let builtins = self.builtins;
        let types: Vec<P<Type>> = builtins
            .into_iter()
            .filter(|&t| self.all_properties_are_assignable_to_usage(t, usage))
            .collect();
        if !types.is_empty() && types.len() < 3 {
            return types
                .into_iter()
                .map(|t| self.infer_instantiation_from_usage(t, usage))
                .collect();
        }
        Vec::new()
    }

    fn all_properties_are_assignable_to_usage(&mut self, t: P<Type>, usage: &Usage) -> bool {
        for (&name, property_usage) in &usage.properties {
            let Some(source) = self.checker.get_type_of_property_of_type_exported(t, name) else {
                return false;
            };
            if let Some(calls) = &property_usage.calls {
                let signatures =
                    self.checker.get_signatures_of_type_exported(source, SignatureKind::Call);
                if signatures.is_empty() {
                    return false;
                }
                let target = self.get_function_from_calls(calls);
                if !self.checker.is_type_assignable_to_exported(source, target) {
                    return false;
                }
            } else {
                let target = self.combine_from_usage(property_usage);
                if !self.checker.is_type_assignable_to_exported(source, target) {
                    return false;
                }
            }
        }
        true
    }

    fn infer_instantiation_from_usage(&mut self, t: P<Type>, usage: &Usage) -> P<Type> {
        if !t.object_flags().intersects(ObjectFlags::Reference) || usage.properties.is_empty() {
            return t;
        }
        let Some(generic) = t.target() else {
            return t;
        };
        let &[single_type_parameter] = generic.as_interface_type().type_parameters() else {
            return t;
        };
        let mut types: Vec<P<Type>> = Vec::new();
        for (&name, property_usage) in &usage.properties {
            let Some(generic_property_type) =
                self.checker.get_type_of_property_of_type_exported(generic, name)
            else {
                continue;
            };
            let usage_type = self.combine_from_usage(property_usage);
            self.infer_type_parameters(
                generic_property_type,
                usage_type,
                single_type_parameter,
                &mut types,
            );
        }
        let type_argument = self.combine_types(&types);
        match t.symbol().map(|symbol| symbol.name()) {
            Some("Array") => self.checker.create_array_type_exported(type_argument),
            Some("Promise") => self.checker.create_promise_type_exported(type_argument),
            _ => t,
        }
    }

    fn infer_type_parameters(
        &mut self,
        generic_type: P<Type>,
        usage_type: P<Type>,
        type_parameter: P<Type>,
        types: &mut Vec<P<Type>>,
    ) {
        if generic_type == type_parameter {
            types.push(usage_type);
            return;
        }
        if generic_type.flags().intersects(TypeFlags::UnionOrIntersection) {
            for &t in generic_type.types() {
                self.infer_type_parameters(t, usage_type, type_parameter, types);
            }
            return;
        }
        if generic_type.object_flags().intersects(ObjectFlags::Reference)
            && usage_type.object_flags().intersects(ObjectFlags::Reference)
        {
            let generic_args = self.checker.get_type_arguments_exported(generic_type);
            let usage_args = self.checker.get_type_arguments_exported(usage_type);
            for (&generic_arg, &usage_arg) in generic_args.iter().zip(usage_args) {
                self.infer_type_parameters(generic_arg, usage_arg, type_parameter, types);
            }
            return;
        }
        let generic_signatures =
            self.checker.get_signatures_of_type_exported(generic_type, SignatureKind::Call);
        let usage_signatures =
            self.checker.get_signatures_of_type_exported(usage_type, SignatureKind::Call);
        if let (&[generic_signature], &[usage_signature]) = (generic_signatures, usage_signatures) {
            self.infer_from_signatures(generic_signature, usage_signature, type_parameter, types);
        }
    }

    fn infer_from_signatures(
        &mut self,
        generic_signature: P<Signature>,
        usage_signature: P<Signature>,
        type_parameter: P<Type>,
        types: &mut Vec<P<Type>>,
    ) {
        let usage_parameters = usage_signature.parameters();
        for (i, &generic_parameter) in generic_signature.parameters().iter().enumerate() {
            let Some(&usage_parameter) = usage_parameters.get(i) else {
                break;
            };
            let is_rest = generic_signature
                .declaration()
                .and_then(|declaration| declaration.parameters().get(i).copied())
                .is_some_and(is_rest_parameter);
            let mut generic_parameter_type = self.get_type_of_parameter_symbol(generic_parameter);
            if is_rest
                && let Some(element_type) =
                    self.checker.get_element_type_of_array_type_exported(generic_parameter_type)
            {
                generic_parameter_type = element_type;
            }
            let target_type = self.get_type_of_parameter_symbol(usage_parameter);
            self.infer_type_parameters(generic_parameter_type, target_type, type_parameter, types);
        }
        let generic_return = self.checker.get_return_type_of_signature_exported(generic_signature);
        let usage_return = self.checker.get_return_type_of_signature_exported(usage_signature);
        self.infer_type_parameters(generic_return, usage_return, type_parameter, types);
    }

    fn get_type_of_parameter_symbol(&mut self, symbol: P<Symbol>) -> P<Type> {
        if symbol.flags().intersects(SymbolFlags::Transient) {
            return self.checker.get_type_of_symbol_exported(symbol);
        }
        let t = match symbol.value_declaration() {
            Some(value_declaration) => {
                self.checker.get_type_of_symbol_at_location(symbol, Some(value_declaration))
            }
            None => None,
        };
        t.unwrap_or_else(|| self.checker.get_any_type())
    }

    fn get_function_from_calls(&mut self, calls: &[CallUsage]) -> P<Type> {
        let signature = self.get_signature_from_calls(calls);
        self.checker.new_anonymous_type_exported(None, SymbolTable::new(), &[signature], &[], &[])
    }

    fn get_signature_from_calls(&mut self, calls: &[CallUsage]) -> P<Signature> {
        let length = calls.iter().map(|call| call.argument_types.len()).max().unwrap_or(0);
        let undefined_type = self.checker.get_undefined_type();
        let mut parameters: Vec<P<Symbol>> = Vec::new();
        for i in 0..length {
            let argument_types: Vec<P<Type>> = calls
                .iter()
                .map(|call| call.argument_types.get(i).copied().unwrap_or(undefined_type))
                .collect();
            let t = self.combine_types(&argument_types);
            let mut flags = SymbolFlags::FunctionScopedVariable;
            if calls.iter().any(|call| call.argument_types.len() <= i) {
                flags |= SymbolFlags::Optional;
            }
            let symbol =
                self.checker.new_transient_symbol_with_type_exported(flags, argument_name(i), t);
            parameters.push(symbol);
        }
        let return_usages: Vec<&Usage> = calls.iter().map(|call| &call.return_).collect();
        let return_usage = combine_usages(&return_usages);
        let return_type = self.combine_from_usage(&return_usage);
        self.checker.new_signature_exported(&parameters, return_type, length)
    }
}

fn combine_usages(usages: &[&Usage]) -> Usage {
    let mut combined = Usage::default();
    let mut names: Vec<&'static str> = Vec::new();
    for usage in usages {
        for &name in usage.properties.keys() {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    for name in names {
        let properties: Vec<&Usage> =
            usages.iter().filter_map(|usage| usage.properties.get(name)).collect();
        combined.properties.insert(name, combine_usages(&properties));
    }
    let mut calls = Vec::new();
    let mut constructs = Vec::new();
    for usage in usages {
        combined.is_number |= usage.is_number;
        combined.is_string |= usage.is_string;
        combined.is_number_or_string |= usage.is_number_or_string;
        combined.candidate_types.extend(usage.candidate_types.iter().copied());
        combined.candidate_this_types.extend(usage.candidate_this_types.iter().copied());
        calls.extend(usage.calls.iter().flatten().cloned());
        constructs.extend(usage.constructs.iter().flatten().cloned());
        if combined.number_index.is_none() {
            combined.number_index.clone_from(&usage.number_index);
        }
        if combined.string_index.is_none() {
            combined.string_index.clone_from(&usage.string_index);
        }
    }
    combined.calls = Some(calls);
    combined.constructs = Some(constructs);
    combined
}

fn add_candidate_type(usage: &mut Usage, t: Option<P<Type>>) {
    if let Some(t) = t
        && !t.flags().intersects(TypeFlags::Any | TypeFlags::Never)
    {
        usage.candidate_types.push(t);
    }
}

fn add_candidate_this_type(usage: &mut Usage, t: P<Type>) {
    if !t.flags().intersects(TypeFlags::Any | TypeFlags::Never) {
        usage.candidate_this_types.push(t);
    }
}

fn argument_name(index: usize) -> &'static str {
    const NAMES: [&str; 8] = ["arg0", "arg1", "arg2", "arg3", "arg4", "arg5", "arg6", "arg7"];
    match NAMES.get(index) {
        Some(name) => name,
        None => tsrs_core::alloc_str(&format!("arg{index}")),
    }
}

fn is_anonymous(t: P<Type>) -> bool {
    t.object_flags().intersects(ObjectFlags::Anonymous)
}

fn is_rest_parameter(parameter: P<Node>) -> bool {
    ast::is_parameter_declaration(parameter)
        && parameter.as_parameter_declaration().dot_dot_dot_token().is_some()
}
