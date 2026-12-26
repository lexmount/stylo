/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The authored "all" declaration and its derived cascade expansion.

use super::*;
use crate::moli_declaration_block::CssomDeclaration;
use std::sync::OnceLock;
use to_shmem::{SharedMemoryBuilder, ToShmem};

#[derive(Debug)]
pub(super) struct CompactAll {
    pub(super) value: AllShorthand,
    pub(super) importance: Importance,
    pub(super) index: usize,
    expanded: OnceLock<PropertyDeclarationBlock>,
}

impl CompactAll {
    fn new(value: AllShorthand, importance: Importance, index: usize) -> Self {
        Self {
            value,
            importance,
            index,
            expanded: OnceLock::new(),
        }
    }

    fn css(&self) -> &str {
        match &self.value {
            AllShorthand::CSSWideKeyword(keyword) => keyword.to_str(),
            AllShorthand::WithVariables(value) => &value.variable_value.css,
            AllShorthand::NotSet => unreachable!("a stored all declaration has a value"),
        }
    }

    fn matches_declaration(&self, declaration: &PropertyDeclaration) -> bool {
        match &self.value {
            AllShorthand::CSSWideKeyword(keyword) => {
                declaration.get_css_wide_keyword() == Some(*keyword)
            },
            AllShorthand::WithVariables(value) => match declaration {
                PropertyDeclaration::WithVariables(declaration) => {
                    declaration.value.from_shorthand.is_none()
                        && declaration.value.variable_value == value.variable_value
                        && declaration.value.variable_value.url_data
                            == value.variable_value.url_data
                },
                _ => false,
            },
            AllShorthand::NotSet => false,
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.expanded.take();
    }
}

impl Clone for CompactAll {
    fn clone(&self) -> Self {
        Self::new(self.value.clone(), self.importance, self.index)
    }
}

impl PartialEq for CompactAll {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
            && self.importance == other.importance
            && self.index == other.index
    }
}

impl ToShmem for CompactAll {
    fn to_shmem(&self, _: &mut SharedMemoryBuilder) -> to_shmem::Result<Self> {
        // The serialized block lives in read-only memory. Moli publishes these
        // blocks through its read-only Stylo lock, with the cache still writable.
        Err("a compact all declaration cannot be stored in a shared-memory stylesheet".into())
    }
}

impl PropertyDeclarationBlock {
    pub(super) fn with_compact_all_for_cascade(&self) -> &Self {
        let Some(all) = &self.compact_all else {
            return self;
        };
        all.expanded.get_or_init(|| {
            let mut expanded = Self::new();
            for (declaration, importance) in self.explicit_declarations().take(all.index) {
                expanded.push(declaration.clone(), importance);
            }
            for declaration in all.value.declarations() {
                expanded.push(declaration, all.importance);
            }
            for (declaration, importance) in self.explicit_declarations().skip(all.index) {
                expanded.push(declaration.clone(), importance);
            }
            expanded
        })
    }

    pub(super) fn store_compact_all(&mut self, value: AllShorthand, importance: Importance) {
        self.compact_all = Some(Box::new(CompactAll::new(
            value,
            importance,
            self.declarations.len(),
        )));
    }

    pub(super) fn all_removal_start(&self) -> Option<usize> {
        let first = self
            .declarations
            .iter()
            .position(|declaration| declaration.id().is_longhand_of(ShorthandId::All));
        first.or_else(|| self.compact_all.as_ref().map(|all| all.index))
    }

    pub(super) fn remove_all(&mut self) {
        self.compact_all = None;
        self.remove_longhands_affected_by_all(self.declarations.len());
    }

    pub(super) fn replace_compact_all(&mut self, value: AllShorthand, importance: Importance) {
        self.remove_longhands_affected_by_all(self.declarations.len());
        if let Some(all) = &mut self.compact_all {
            all.value = value;
            all.importance = importance;
            all.invalidate();
        } else {
            self.store_compact_all(value, importance);
        }
    }

    fn remove_longhands_affected_by_all(&mut self, end: usize) {
        for index in (0..end).rev() {
            if self.declarations[index]
                .id()
                .is_longhand_of(ShorthandId::All)
            {
                self.remove_declaration_at(index);
            }
        }
    }

    /// Order surviving declarations as a CSSOM declaration list. A mutable
    /// cssText replacement applies `all` after ordering by importance.
    pub(super) fn order_cssom_declaration_list(
        &mut self,
        mode: QuirksMode,
        mutable: bool,
        parsed_declaration_count: usize,
    ) {
        if mutable || mode == QuirksMode::Quirks || parsed_declaration_count > 2 {
            let all = self.compact_all.as_ref();
            let mut saw_important = false;
            let needs_sort = (0..self.cssom_len()).any(|index| {
                let important = match all {
                    Some(all) if all.index == index => all.importance.important(),
                    Some(all) if all.index < index => self.declarations_importance[index - 1],
                    _ => self.declarations_importance[index],
                };
                saw_important |= important;
                saw_important && !important
            });
            if needs_sort {
                let mut ordered = Self::new();
                for important in [false, true] {
                    let mut declarations = self.explicit_declarations();
                    for i in 0..=self.declarations.len() {
                        if let Some(all) = all
                            .filter(|all| all.index == i && all.importance.important() == important)
                        {
                            ordered.store_compact_all(all.value.clone(), all.importance);
                        }
                        let Some((declaration, importance)) = declarations.next() else {
                            break;
                        };
                        if importance.important() == important {
                            ordered.push(declaration.clone(), importance);
                        }
                    }
                }
                *self = ordered;
            }
        }
        if mutable {
            if let Some(all) = &self.compact_all {
                self.remove_longhands_affected_by_all(all.index);
            }
        }
    }

    pub(super) fn compact_all_value(
        &self,
        property: &PropertyId,
        dest: &mut CssStringWriter,
    ) -> Option<fmt::Result> {
        let all = self.compact_all.as_ref()?;
        match property.as_shorthand() {
            Ok(ShorthandId::All) => {
                let overridden = self.declarations[all.index..].iter().any(|declaration| {
                    declaration.id().is_longhand_of(ShorthandId::All)
                        && !all.matches_declaration(declaration)
                });
                Some(if overridden {
                    Ok(())
                } else {
                    dest.write_str(all.css())
                })
            },
            Err(PropertyDeclarationId::Longhand(id)) if id.is_longhand_of(ShorthandId::All) => {
                let explicit = self.declarations[all.index..]
                    .iter()
                    .find(|declaration| declaration.id() == PropertyDeclarationId::Longhand(id));
                Some(match explicit {
                    Some(value) => self.write_property_value(value, dest),
                    None => dest.write_str(all.css()),
                })
            },
            _ => None,
        }
    }

    pub(super) fn serialize_compact_all(&self, dest: &mut CssStringWriter) -> fmt::Result {
        let all = self.compact_all.as_ref().unwrap();
        let serialize_expanded =
            self.explicit_declarations()
                .skip(all.index)
                .any(|(declaration, importance)| {
                    declaration.id().is_longhand_of(ShorthandId::All)
                        && (!all.importance.important() || importance.important())
                        && (importance != all.importance || !all.matches_declaration(declaration))
                });
        if serialize_expanded {
            return self.serialize_declarations(self.with_compact_all_for_cascade(), dest);
        }

        let mut first = true;
        let mut declarations = self.explicit_declarations();
        let all_has_variables = matches!(&all.value, AllShorthand::WithVariables(_));
        for index in 0..=self.declarations.len() {
            if index == all.index {
                append_serialization(
                    dest,
                    &ShorthandId::All,
                    AppendableValue::Css(all.css()),
                    all.importance,
                    &mut first,
                )?;
            }
            let Some((declaration, importance)) = declarations.next() else {
                break;
            };
            let id = declaration.id();
            // Pending longhands retain their own grammar when substitution resolves.
            if !id.is_longhand_of(ShorthandId::All)
                || (all_has_variables
                    && index >= all.index
                    && (!all.importance.important() || importance.important()))
            {
                append_serialization(
                    dest,
                    &id,
                    AppendableValue::Declaration(declaration),
                    importance,
                    &mut first,
                )?;
            }
        }
        Ok(())
    }

    /// The number of entries exposed in the specified declaration list.
    pub fn cssom_len(&self) -> usize {
        self.declarations.len() + usize::from(self.compact_all.is_some())
    }

    /// The name at an index in the specified declaration list.
    pub fn cssom_item(&self, index: usize) -> Option<Cow<'static, str>> {
        Some(self.cssom_declaration_at(index)?.name())
    }

    /// Look up a declared property without expanding a compact `all`.
    /// Other shorthands are reconstructed with the CSSOM shorthand serializer.
    pub fn cssom_declaration(&self, property: &PropertyId) -> Option<CssomDeclaration<'_>> {
        match property.as_shorthand() {
            Ok(ShorthandId::All) => Some(CssomDeclaration::All(&self.compact_all.as_ref()?.value)),
            Ok(shorthand) => {
                let first = shorthand.longhands().next()?;
                let declaration = self.get_explicit(PropertyDeclarationId::Longhand(first))?.0;
                let value = declaration.with_variables_from_shorthand(shorthand)?;
                // Reuse CSSOM's checks for completeness, equal importance and
                // a single shared source after longhands have been edited.
                let declarations = self.shorthand_declarations(shorthand)?;
                shorthand.get_shorthand_appendable_value(&declarations)?;
                Some(CssomDeclaration::Pending(shorthand, &value.variable_value))
            },
            Err(id) => Some(CssomDeclaration::Property(self.get_explicit(id)?.0)),
        }
    }

    /// Reconstruct an opaque shorthand from authored declarations only.
    /// Longhands implied by `all` are not entries in a specified style map.
    pub fn cssom_shorthand_value(&self, shorthand: ShorthandId) -> Option<CssString> {
        let mut text = CssString::new();
        self.write_explicit_shorthand(shorthand, &mut text).ok()?;
        (!text.is_empty()).then_some(text)
    }

    /// The declaration at an index, in the same order as CSSStyleDeclaration.
    pub fn cssom_declaration_at(&self, index: usize) -> Option<CssomDeclaration<'_>> {
        let offset = match &self.compact_all {
            Some(all) if all.index == index => return Some(CssomDeclaration::All(&all.value)),
            Some(all) if all.index < index => 1,
            _ => 0,
        };
        Some(CssomDeclaration::Property(
            self.declarations.get(index - offset)?,
        ))
    }
}
