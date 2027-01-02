/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Lexical bindings for @apply and @private. The enclosing rule cascades the
//! values and the body reads them through normal var() dependency tracking.
//! Only the references in a private copy are rebound, never the CSSOM or CSS text.

use super::{
    Name, PropertyDescriptors, References, SubstitutionFunctionKind, SubstitutionFunctionName,
    VariableValue, parse_name,
};
use crate::derives::ToShmem;
use crate::properties::declaration_block::Importance;
use crate::properties::{
    CSSWideKeyword, CustomDeclaration, CustomDeclarationValue, PropertyDeclaration,
    PropertyDeclarationBlock,
};
use crate::shared_lock::{Locked, SharedRwLock, SharedRwLockReadGuard};
use crate::stylesheets::function_rule::FunctionParameter;
use crate::stylesheets::{CssRule, UrlExtraData};
use servo_arc::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The CSS tokenizer converts U+0000 to U+FFFD, including in escapes.
/// A slot cannot be named by a stylesheet. Distinguish even applications of
/// the same definition in different sheets or independently rebuilt scopes.
fn slot() -> Name {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    Name::from(format!("\0{}", NEXT.fetch_add(1, Ordering::Relaxed)).as_str())
}

pub(super) fn is_slot(name: &Name) -> bool {
    let text: &str = name.as_ref();
    text.starts_with('\0')
}

#[derive(Debug, PartialEq, ToShmem)]
struct Scope {
    names: Vec<(Name, Name)>,
    // Ordinary declarations may override a visible private name, but a
    // parameter only redirects references in values.
    private: bool,
    caller: Option<Bindings>,
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
pub(crate) struct Bindings(Arc<Scope>);

type Block = Arc<Locked<PropertyDeclarationBlock>>;

impl Bindings {
    fn resolve(&self, name: &Name) -> Option<(&Name, bool)> {
        let mut scope = self;
        loop {
            let names = &scope.0.names;
            if let Ok(index) =
                names.binary_search_by(|(key, _)| str::cmp(key.as_ref(), name.as_ref()))
            {
                return Some((&names[index].1, scope.0.private));
            }
            scope = scope.0.caller.as_ref()?;
        }
    }

    fn lookup(&self, name: &Name) -> Option<&Name> {
        self.resolve(name).map(|(slot, _)| slot)
    }

    /// Collect all lexical names before cascading even the first declaration.
    /// Group rules share their source block's names even when they don't match.
    /// A nested selector or mixin body opens its own scope when it is visited.
    pub(crate) fn private_scope(
        caller: Option<&Self>,
        rules: &[CssRule],
        guard: &SharedRwLockReadGuard,
    ) -> Option<Self> {
        fn collect(names: &mut Vec<Name>, rules: &[CssRule], guard: &SharedRwLockReadGuard) {
            for rule in rules {
                match rule {
                    CssRule::Private(lock) => {
                        let block = lock.read_with(guard).block.read_with(guard);
                        for declaration in block.declarations() {
                            if let PropertyDeclaration::Custom(custom) = declaration {
                                names.push(custom.name.clone());
                            }
                        }
                    },
                    CssRule::Media(_)
                    | CssRule::Supports(_)
                    | CssRule::Container(_)
                    | CssRule::LayerBlock(_)
                    | CssRule::StartingStyle(_)
                    | CssRule::Scope(_) => {
                        collect(names, rule.children(guard), guard);
                    },
                    _ => {},
                }
            }
        }
        let mut names = Vec::new();
        collect(&mut names, rules, guard);
        if names.is_empty() {
            return None;
        }
        names.sort_unstable_by(|a, b| str::cmp(a.as_ref(), b.as_ref()));
        names.dedup();
        Some(Self(Arc::new(Scope {
            names: names.into_iter().map(|name| (name, slot())).collect(),
            private: true,
            caller: caller.cloned(),
        })))
    }

    /// Attribute text is parsed later, on the element. Keep a distinct dependency
    /// node per scope, including for repeated or cyclic references to the same attr().
    pub(super) fn attribute_key(&self, name: &Name) -> Name {
        Name::from(format!("{}:{}", self.0.names[0].1, name).as_str())
    }

    pub(crate) fn parameters(
        caller: Option<&Self>,
        parameters: &[FunctionParameter],
        arguments: &[Option<Arc<VariableValue>>],
    ) -> (Self, Block) {
        debug_assert!(!parameters.is_empty());
        let mut block = PropertyDeclarationBlock::new();
        // Allocate all names before binding defaults, including forward references.
        let names = parameters
            .iter()
            .map(|parameter| {
                let name = Name::from(
                    parse_name(parameter.name.0.as_ref()).expect("parsed mixin parameter"),
                );
                (name, slot())
            })
            .collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort_unstable_by(|a, b| str::cmp(a.0.as_ref(), b.0.as_ref()));
        let scope = Self(Arc::new(Scope {
            names: sorted,
            private: false,
            caller: caller.cloned(),
        }));
        for (index, (parameter, (name, target))) in parameters.iter().zip(&names).enumerate() {
            let registration = parameter.local_registration();
            let argument = arguments.get(index).and_then(Option::as_ref).map(|value| {
                caller.map_or_else(|| value.clone(), |outer| Arc::new(outer.bind(value)))
            });
            let default = parameter.default_value.as_deref().map(|value| {
                let mut input = crate::values::Parser::new(value.css_text());
                if input.try_parse(CSSWideKeyword::parse) == Ok(CSSWideKeyword::Inherit)
                    && input.is_exhausted()
                {
                    let source = caller.and_then(|outer| outer.lookup(name)).unwrap_or(name);
                    Arc::new(Self::reference(&value.url_data, source, None))
                } else {
                    Arc::new(scope.bind(value))
                }
            });
            match (argument, default) {
                (Some(argument), Some(default)) => {
                    // Validate the supplied value before deciding whether to use the
                    // default. Each input retains its own stylesheet URL base.
                    let (supplied, fallback) = (slot(), slot());
                    let result = Self::reference(&argument.url_data, &supplied, Some(&fallback));
                    Self::declare(&mut block, &supplied, Some(argument), registration.clone());
                    Self::declare(&mut block, &fallback, Some(default), registration);
                    Self::declare(&mut block, target, Some(Arc::new(result)), None);
                },
                (argument, default) => {
                    Self::declare(&mut block, target, argument.or(default), registration)
                },
            }
        }
        (scope, Arc::new(SharedRwLock::read_only().wrap(block)))
    }

    pub(crate) fn declare(
        block: &mut PropertyDeclarationBlock,
        name: &Name,
        value: Option<Arc<VariableValue>>,
        registration: Option<Arc<PropertyDescriptors>>,
    ) {
        let value = match value {
            Some(mut value) => {
                if registration.is_some() {
                    Arc::make_mut(&mut value).references.local_registration = registration;
                }
                CustomDeclarationValue::Unparsed(value)
            },
            None => CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Initial),
        };
        block.push(
            PropertyDeclaration::Custom(CustomDeclaration {
                name: name.clone(),
                value,
            }),
            Importance::Normal,
        );
    }

    // Create native var() edges. The internal names never enter CSS source.
    fn reference(url: &UrlExtraData, source: &Name, fallback: Option<&Name>) -> VariableValue {
        let css = if fallback.is_some() {
            "var(--arg,var(--default))"
        } else {
            "var(--arg)"
        };
        let mut value =
            VariableValue::parse(&mut crate::values::Parser::new(css), None, url).unwrap();
        let reference = &mut value.references.refs[0];
        reference.name = SubstitutionFunctionName::Static(source.clone());
        if let Some(name) = fallback {
            reference.fallback.as_mut().unwrap().references.refs[0].name =
                SubstitutionFunctionName::Static(name.clone());
        }
        value
    }

    pub(crate) fn bind(&self, value: &VariableValue) -> VariableValue {
        let mut value = value.clone();
        self.bind_references(&mut value.references);
        value
    }

    pub(super) fn bind_references(&self, references: &mut References) {
        for reference in &mut references.refs {
            if reference.substitution_kind == SubstitutionFunctionKind::Attr {
                reference.attribute_data.bindings = Some(self.clone());
            }
            match &mut reference.name {
                SubstitutionFunctionName::Static(name)
                    if reference.substitution_kind == SubstitutionFunctionKind::Var =>
                {
                    if let Some(bound) = self.lookup(name) {
                        *name = bound.clone();
                    }
                },
                SubstitutionFunctionName::RandomItem(function) => {
                    for argument in &mut function.arguments {
                        self.bind_references(&mut argument.value.references);
                    }
                },
                SubstitutionFunctionName::Conditional(conditional) => {
                    for branch in &mut conditional.branches {
                        self.bind_references(&mut branch.condition.value.references);
                        self.bind_references(&mut branch.result.value.references);
                    }
                },
                SubstitutionFunctionName::Unparsed(arg)
                | SubstitutionFunctionName::Function(_, arg) => {
                    self.bind_references(&mut arg.value.references);
                },
                _ => {},
            }
            if let Some(fallback) = &mut reference.fallback {
                self.bind_references(&mut fallback.references);
            }
        }
    }

    pub(crate) fn block(&self, original: &Block, guard: &SharedRwLockReadGuard) -> Block {
        let source = original.read_with(guard);
        if !source.declarations().iter().any(|decl| match decl {
            PropertyDeclaration::WithVariables(_) => true,
            PropertyDeclaration::Custom(custom) => matches!(self.resolve(&custom.name), Some((_, true)))
                || matches!(&custom.value, CustomDeclarationValue::Unparsed(value) if value.has_references()),
            _ => false,
        }) {
            return original.clone();
        }
        let mut block = PropertyDeclarationBlock::new();
        for (declaration, importance) in source.declaration_importance_iter() {
            let mut declaration = declaration.clone();
            match &mut declaration {
                PropertyDeclaration::WithVariables(variable) => {
                    variable.value = Arc::new(variable.value.with_mixin_bindings(self));
                },
                PropertyDeclaration::Custom(custom) => {
                    if let Some((bound, true)) = self.resolve(&custom.name) {
                        custom.name = bound.clone();
                    }
                    if let CustomDeclarationValue::Unparsed(value) = &mut custom.value {
                        if value.has_references() {
                            *value = Arc::new(self.bind(value));
                        } else if is_slot(&custom.name)
                            && let Ok(keyword) = {
                                let mut input = crate::values::Parser::new(value.css_text());
                                CSSWideKeyword::parse(&mut input)
                            }
                        {
                            custom.value = CustomDeclarationValue::CSSWideKeyword(keyword);
                        }
                    }
                },
                _ => {},
            }
            block.push(declaration, importance);
        }
        Arc::new(SharedRwLock::read_only().wrap(block))
    }
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::custom_properties::{ComputedCustomProperties, ComputedRegisteredValue};
    use crate::moli_rule_tree::tests::parse_sheet;
    use crate::stylesheets::{CssRule, MixinPrelude};

    fn value(css: &str) -> VariableValue {
        let url = UrlExtraData::from(url::Url::parse("https://example.test/").unwrap());
        VariableValue::parse(&mut crate::values::Parser::new(css), None, &url).unwrap()
    }

    #[test]
    fn rebinding_changes_only_the_parsed_edges_of_each_application() {
        let sheet = parse_sheet("@mixin --m(--x) { color: var(--x); }");
        let guard = sheet.shared_lock.read();
        let rules = &sheet.contents.read_with(&guard).rules.read_with(&guard).0;
        let CssRule::Mixin(definition) = &rules[0] else {
            panic!()
        };
        let MixinPrelude::Definition(_, params) = &definition.prelude else {
            panic!()
        };
        let (outer, _) = Bindings::parameters(None, params, &[]);
        let (inner, _) = Bindings::parameters(Some(&outer), params, &[]);
        let original = value("var(--x) 'var(--x)'");
        let first = outer.bind(&original);
        let second = inner.bind(&original);
        let name = Name::from("x");
        assert_eq!(
            original.references.refs[0].name.as_static_name(),
            Some(&name)
        );
        assert_eq!(
            first.references.refs[0].name.as_static_name(),
            outer.lookup(&name)
        );
        assert_eq!(
            second.references.refs[0].name.as_static_name(),
            inner.lookup(&name)
        );
        assert_ne!(outer.lookup(&name), inner.lookup(&name));
        assert_eq!(original.css_text(), first.css_text());
        assert_eq!(original.css_text(), second.css_text());
    }

    #[test]
    fn inherited_slots_are_copy_on_write_and_hidden_from_cssom() {
        let mut properties = ComputedCustomProperties::default();
        let registration = PropertyDescriptors::unregistered();
        let key = slot();
        let red = ComputedRegisteredValue::universal(Arc::new(value("red")));
        properties.insert(registration, &key, red.clone());
        assert!(!properties.is_empty());
        assert!(properties.property_at(0).is_none());
        assert!(properties.get_for_cssom(&key).is_none());
        let mut child = properties.clone();
        child.remove(registration, &key);
        assert!(child.get(registration, &key).is_none());
        assert_eq!(properties.get(registration, &key), Some(&red));
        assert_ne!(properties, child);
    }
}
