/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Sparse, specified-only data for Typed OM writes. Cascading and CSSOM
//! serialization still use the ordinary parsed declaration.

use super::*;
use crate::moli_declaration_block::SpecifiedItem;
use crate::properties::LonghandId;

/// A CSSUnitValue provided to StylePropertyMap, before normalizing to f32.
#[derive(Clone, Debug, ToShmem)]
pub struct SpecifiedUnit {
    /// Original double-precision magnitude.
    pub value: f64,
    /// CSSUnitValue unit, including "number" and "percent".
    pub unit: String,
    pub(crate) calculation: bool,
}

impl PartialEq for SpecifiedUnit {
    fn eq(&self, other: &Self) -> bool {
        self.value.to_bits() == other.value.to_bits()
            && self.unit == other.unit
            && self.calculation == other.calculation
    }
}

impl SpecifiedUnit {
    /// An input before the target property's range check.
    pub fn new(value: f64, unit: String) -> Self {
        Self {
            value,
            unit,
            calculation: false,
        }
    }

    /// Whether the property required a calc wrapper to defer range checking.
    pub fn is_calculation(&self) -> bool {
        self.calculation
    }

    pub(crate) fn retained_for(&self, value: &crate::typed_om::NumericValue) -> Option<Self> {
        use crate::typed_om::{MathValue, NumericValue};
        let (parsed, calculation) = match value {
            NumericValue::Unit(unit) => (unit, false),
            NumericValue::Math(MathValue::Sum(sum)) => {
                let [NumericValue::Unit(unit)] = sum.values.as_slice() else {
                    return None;
                };
                (unit, true)
            },
            _ => return None,
        };
        let unit = parsed.css_unit_name();
        let normalized = unit == "number" && self.unit == "percent";
        if normalized
            || (unit == self.unit && f64::from(parsed.value).to_bits() != self.value.to_bits())
        {
            Some(Self {
                calculation,
                ..self.clone()
            })
        } else {
            None
        }
    }
}

#[derive(Clone, PartialEq, ToShmem)]
pub(super) struct PropertyItems {
    id: LonghandId,
    items: Vec<SpecifiedItem>,
}

impl PropertyDeclarationBlock {
    /// Inputs retained for a longhand, ordered by index within the list.
    pub(crate) fn specified_items(&self, id: LonghandId) -> &[SpecifiedItem] {
        self.specified_items
            .iter()
            .find(|entry| entry.id == id)
            .map_or(&[], |entry| &entry.items)
    }

    pub(crate) fn specified_items_differ(
        &self,
        property: &PropertyId,
        incoming: &[SpecifiedItem],
    ) -> bool {
        if self.specified_items.is_empty() {
            return !incoming.is_empty();
        }
        match property.as_shorthand() {
            Ok(id) => self
                .specified_items
                .iter()
                .any(|entry| PropertyDeclarationId::Longhand(entry.id).is_longhand_of(id)),
            Err(id) => id
                .as_longhand()
                .is_some_and(|id| self.specified_items(id) != incoming),
        }
    }

    pub(super) fn discard_items_for(&mut self, id: Option<LonghandId>) {
        if let Some(id) = id {
            self.specified_items.retain(|entry| entry.id != id);
        }
    }

    /// Preserve the original Typed OM values when selecting a declaration
    /// into a new block.
    pub fn copy_specified_items(&mut self, id: LonghandId, source: &Self) {
        let items = source.specified_items(id);
        if !items.is_empty() {
            self.save_specified_items(id, items.to_vec());
        }
    }

    pub(crate) fn save_specified_items(&mut self, id: LonghandId, items: Vec<SpecifiedItem>) {
        debug_assert!(self.specified_items(id).is_empty());
        // Keep equality independent of the order of same-value assignments.
        let pos = self
            .specified_items
            .partition_point(|entry| (entry.id as usize) < id as usize);
        self.specified_items
            .insert(pos, PropertyItems { id, items });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::{
        ParsedCssomProperty, TypedInput, with_detached_style_context,
    };

    fn set(block: &mut PropertyDeclarationBlock, property: &str, inputs: &[TypedInput]) -> bool {
        with_detached_style_context(|context| {
            let parsed =
                ParsedCssomProperty::from_typed(property, inputs, false, None, context).unwrap();
            apply(block, parsed)
        })
    }

    fn set_css(block: &mut PropertyDeclarationBlock, property: &str, text: &str) -> bool {
        with_detached_style_context(|context| {
            apply(
                block,
                ParsedCssomProperty::parse(property, text, false, context).unwrap(),
            )
        })
    }

    fn apply(block: &mut PropertyDeclarationBlock, mut parsed: ParsedCssomProperty) -> bool {
        let mut updates = SourcePropertyDeclarationUpdate::default();
        let changed = parsed.prepare_cssom_update(block, &mut updates);
        if changed {
            parsed.apply_update(block, &mut updates);
        }
        changed
    }

    fn scalar(value: f64, unit: &str) -> TypedInput {
        TypedInput::Unit {
            value,
            unit: unit.into(),
        }
    }

    fn unit(index: usize, value: f64, unit: &str) -> SpecifiedItem {
        SpecifiedItem::unit(index, SpecifiedUnit::new(value, unit.into()))
    }

    #[test]
    fn range_restricted_units_keep_their_root_calculation() {
        let mut block = PropertyDeclarationBlock::new();
        let n = -1.1234567891234567;
        assert!(set(&mut block, "width", &[scalar(n, "px")]));
        let saved = block.specified_items(LonghandId::Width)[0].as_unit();
        assert_eq!(saved.value, n);
        assert!(saved.is_calculation());
    }

    #[test]
    fn copied_declaration_preserves_only_its_own_typed_items() {
        let mut block = PropertyDeclarationBlock::new();
        let width = 1.1234567891234567;
        assert!(set(&mut block, "width", &[scalar(width, "px")]));
        assert!(set(&mut block, "height", &[scalar(width, "px")]));
        let mut selected = PropertyDeclarationBlock::new();
        let id = LonghandId::Width;
        let (value, importance) = block.get(PropertyDeclarationId::Longhand(id)).unwrap();
        assert!(selected.push(value.clone(), importance));
        selected.copy_specified_items(id, &block);
        assert_eq!(selected.specified_items(id), &[unit(0, width, "px")]);
        assert!(selected.specified_items(LonghandId::Height).is_empty());
    }

    #[test]
    fn equal_parsed_values_can_have_distinct_specified_inputs() {
        let mut block = PropertyDeclarationBlock::new();
        let id = LonghandId::Width;
        assert!(set(&mut block, "width", &[scalar(5., "px")]));
        assert!(block.specified_items(id).is_empty());
        for value in [1.1234567891234567, 1.1234567891234569] {
            let units = [unit(0, value, "px")];
            let input = [scalar(value, "px")];
            assert!(set(&mut block, "width", &input));
            assert!(!set(&mut block, "width", &input));
            assert_eq!(block.specified_items(id), &units);
        }
        let snapshot = block.clone();
        assert!(set_css(&mut block, "width", "1.1234567891234569px"));
        assert!(block.specified_items(id).is_empty());
        assert_eq!(snapshot.specified_items(id).len(), 1);
        assert_ne!(snapshot, block);
    }

    #[test]
    fn list_indices_and_percentages_follow_declaration_lifetimes() {
        let mut block = PropertyDeclarationBlock::new();
        let opacity = [unit(0, 25., "percent")];
        let duration = [unit(1, 1.1, "s")];
        assert!(set(&mut block, "opacity", &[scalar(25., "percent")]));
        assert!(set(
            &mut block,
            "transition-duration",
            &[scalar(1., "s"), scalar(1.1, "s")]
        ));
        assert_eq!(
            block.specified_items(LonghandId::TransitionDuration),
            &duration
        );
        assert_eq!(block.specified_items(LonghandId::Opacity), &opacity);
        assert!(set_css(&mut block, "transition", "opacity 1s"));
        assert!(
            block
                .specified_items(LonghandId::TransitionDuration)
                .is_empty()
        );
        assert_eq!(block.specified_items(LonghandId::Opacity), &opacity);
        let id = PropertyId::parse_enabled_for_all_content("opacity").unwrap();
        let pos = block.first_declaration_to_remove(&id).unwrap();
        block.remove_property(&id, pos);
        assert!(block.specified_items.is_empty());
        assert!(set(&mut block, "opacity", &[scalar(25., "percent")]));
        assert!(set_css(&mut block, "all", "initial"));
        assert!(block.specified_items.is_empty());
        assert!(set(&mut block, "opacity", &[scalar(25., "percent")]));
        block.clear();
        assert!(block.specified_items.is_empty());
    }
}
