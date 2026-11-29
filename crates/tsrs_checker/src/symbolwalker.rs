use crate::*;
use tsrs_ast as ast;

// Port of the type walk of TypeScript 6.0 src/compiler/symbolWalker.ts (getSymbolWalker().walkType), which the Go
// checker does not have. Only the visited type parameters are kept; walkSymbol and the accept callback are not
// ported. The walk uses a work list instead of recursion.
#[derive(Default)]
pub struct SymbolWalker {
    visited_types: FxHashSet<P<Type>>,
    visited_symbols: FxHashSet<P<Symbol>>,
    visited_type_parameters: Vec<P<Type>>,
}

impl SymbolWalker {
    pub fn visited_type_parameters(&self) -> &[P<Type>] {
        &self.visited_type_parameters
    }
}

enum WalkItem {
    Type(Option<P<Type>>),
    Symbol(Option<P<Symbol>>),
    Signature(P<Signature>),
}

impl Checker {
    pub fn walk_type_exported(&mut self, walker: &mut SymbolWalker, t: P<Type>) {
        let mut pending = vec![WalkItem::Type(Some(t))];
        while let Some(item) = pending.pop() {
            match item {
                WalkItem::Type(Some(t)) => self.walk_type(walker, &mut pending, t),
                WalkItem::Symbol(Some(symbol)) => self.walk_symbol(walker, &mut pending, symbol),
                WalkItem::Signature(signature) => self.walk_signature(&mut pending, signature),
                WalkItem::Type(None) | WalkItem::Symbol(None) => {}
            }
        }
    }

    fn walk_type(&mut self, walker: &mut SymbolWalker, pending: &mut Vec<WalkItem>, t: P<Type>) {
        if !walker.visited_types.insert(t) {
            return;
        }
        pending.push(WalkItem::Symbol(t.symbol()));
        let flags = t.flags();
        if flags.intersects(TypeFlags::Object) {
            let object_flags = t.object_flags();
            if object_flags.intersects(ObjectFlags::Reference) {
                pending.push(WalkItem::Type(t.target()));
                pending.extend(self.get_type_arguments(t).iter().map(|&t| WalkItem::Type(Some(t))));
            }
            if object_flags.intersects(ObjectFlags::Mapped) {
                pending.push(WalkItem::Type(Some(self.get_type_parameter_from_mapped_type(t))));
                pending.push(WalkItem::Type(Some(self.get_constraint_type_from_mapped_type(t))));
                pending.push(WalkItem::Type(Some(self.get_template_type_from_mapped_type(t))));
                pending.push(WalkItem::Type(Some(self.get_modifiers_type_from_mapped_type(t))));
            }
            if object_flags.intersects(ObjectFlags::ClassOrInterface) {
                self.walk_object_type(pending, t);
                let interface_type = t.as_interface_type();
                pending.extend(
                    interface_type.type_parameters().iter().map(|&t| WalkItem::Type(Some(t))),
                );
                pending.extend(self.get_base_types(t).iter().map(|&t| WalkItem::Type(Some(t))));
                pending.push(WalkItem::Type(interface_type.this_type()));
            }
            if object_flags.intersects(ObjectFlags::Tuple | ObjectFlags::Anonymous) {
                self.walk_object_type(pending, t);
            }
        }
        if flags.intersects(TypeFlags::TypeParameter) {
            walker.visited_type_parameters.push(t);
            pending.push(WalkItem::Type(self.get_constraint_of_type_parameter(t)));
        }
        if flags.intersects(TypeFlags::UnionOrIntersection) {
            pending.extend(t.types().iter().map(|&t| WalkItem::Type(Some(t))));
        }
        if flags.intersects(TypeFlags::Index) {
            pending.push(WalkItem::Type(t.as_index_type().target()));
        }
        if flags.intersects(TypeFlags::IndexedAccess) {
            let indexed_access = t.as_indexed_access_type();
            pending.push(WalkItem::Type(indexed_access.object_type()));
            pending.push(WalkItem::Type(indexed_access.index_type()));
            pending.push(WalkItem::Type(self.get_constraint_of_indexed_access(t)));
        }
    }

    fn walk_object_type(&mut self, pending: &mut Vec<WalkItem>, t: P<Type>) {
        for &info in self.get_index_infos_of_type(t) {
            pending.push(WalkItem::Type(Some(info.key_type())));
            pending.push(WalkItem::Type(Some(info.value_type())));
        }
        for kind in [SignatureKind::Call, SignatureKind::Construct] {
            pending.extend(
                self.get_signatures_of_type(t, kind).iter().map(|&s| WalkItem::Signature(s)),
            );
        }
        pending.extend(
            self.get_properties_of_type(t).iter().map(|&symbol| WalkItem::Symbol(Some(symbol))),
        );
    }

    fn walk_signature(&mut self, pending: &mut Vec<WalkItem>, signature: P<Signature>) {
        if let Some(type_predicate) = self.get_type_predicate_of_signature(signature) {
            pending.push(WalkItem::Type(type_predicate.type_()));
        }
        pending.extend(signature.type_parameters().iter().map(|&t| WalkItem::Type(Some(t))));
        pending.extend(signature.parameters().iter().map(|&symbol| WalkItem::Symbol(Some(symbol))));
        pending.push(WalkItem::Type(Some(self.get_rest_type_of_signature(signature))));
        pending.push(WalkItem::Type(Some(self.get_return_type_of_signature(signature))));
    }

    fn walk_symbol(
        &mut self,
        walker: &mut SymbolWalker,
        pending: &mut Vec<WalkItem>,
        symbol: P<Symbol>,
    ) {
        if !walker.visited_symbols.insert(symbol) {
            return;
        }
        pending.push(WalkItem::Type(Some(self.get_type_of_symbol(symbol))));
        if let Some(exports) = symbol.exports() {
            pending
                .extend(exports.values().into_iter().map(|symbol| WalkItem::Symbol(Some(symbol))));
        }
        for &declaration in symbol.declarations() {
            if let Some(query) = declaration.type_node()
                && query.kind() == ast::Kind::TypeQuery
            {
                let entity = ast::get_first_identifier(query.as_type_query_node().expr_name);
                pending.push(WalkItem::Symbol(Some(self.get_resolved_symbol(entity))));
            }
        }
    }
}
