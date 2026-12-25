/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Sparse, specified-only data for Typed OM writes. The cascade uses the
//! ordinary parsed declaration even when a double underflows to zero.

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

    pub(crate) fn for_cascade(value: f64, unit: &str) -> Option<Self> {
        value.is_finite().then(|| {
            Self::new(
                value.clamp(f32::MIN as f64, f32::MAX as f64),
                unit.to_owned(),
            )
        })
    }

    pub(crate) fn calculation(value: f64, unit: String) -> Self {
        Self {
            value,
            unit,
            calculation: true,
        }
    }

    pub(crate) fn suffix(&self) -> Option<&str> {
        match self.unit.as_str() {
            "number" => Some(""),
            "percent" => Some("%"),
            s if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic()) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn underflows(&self) -> bool {
        let value = if self.unit == "percent" {
            self.value / 100.
        } else {
            self.value
        };
        self.value != 0. && value as f32 == 0.
    }

    // Equal f32 declarations can be reused across writes. Distinguish a
    // negative zero even when the new declaration happens to preserve it.
    pub(crate) fn needs_precision(value: f64, parsed: f32) -> bool {
        value.to_bits() == (-0.0f64).to_bits() || value.to_bits() != f64::from(parsed).to_bits()
    }

    pub(crate) fn retained_for(self, value: &crate::typed_om::NumericValue) -> Option<Self> {
        use crate::typed_om::{MathValue, NumericValue};
        let parsed = match value {
            NumericValue::Unit(unit) => unit,
            NumericValue::Math(MathValue::Sum(sum)) => {
                let [NumericValue::Unit(unit)] = sum.values.as_slice() else {
                    return None;
                };
                unit
            },
            _ => return None,
        };
        // A text calculation with a single leaf reifies as a CSSUnitValue.
        // A range-deferred CSSUnitValue needs a root sum even for exact f32s.
        (self.calculation
            || self.unit != parsed.css_unit_name()
            || Self::needs_precision(self.value, parsed.value))
        .then_some(self)
    }
}

#[derive(Clone, PartialEq, ToShmem)]
pub(super) struct PropertyItems {
    id: LonghandId,
    items: Vec<SpecifiedItem>,
}

impl PropertyId {
    /// The longhand that owns a retained Typed OM input. The numeric form of
    /// vertical-align has one shift even though the shorthand resets three properties.
    pub(crate) fn specified_item_longhand(&self) -> Option<LonghandId> {
        match self.as_shorthand() {
            Ok(ShorthandId::VerticalAlign) => Some(LonghandId::BaselineShift),
            Ok(_) => None,
            Err(id) => id.as_longhand(),
        }
    }
}

impl PropertyDeclarationBlock {
    pub(super) fn underflow_css(&self, decl: &PropertyDeclaration) -> Option<String> {
        if self.specified_items.is_empty() {
            return None;
        }
        let id = decl.id().as_longhand()?;
        SpecifiedItem::underflow_css(decl, self.specified_items(id))
    }

    pub(super) fn underflow_longhands(&self) -> impl Iterator<Item = LonghandId> {
        self.specified_items.iter().filter_map(|entry| {
            entry
                .items
                .iter()
                .any(SpecifiedItem::has_underflow)
                .then_some(entry.id)
        })
    }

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
        if let Some(id) = property.specified_item_longhand() {
            return self.specified_items(id) != incoming;
        }
        property.as_shorthand().is_ok_and(|id| {
            self.specified_items
                .iter()
                .any(|entry| PropertyDeclarationId::Longhand(entry.id).is_longhand_of(id))
        })
    }

    pub(super) fn discard_items_for(&mut self, id: Option<LonghandId>) -> bool {
        let Some(index) = self
            .specified_items
            .iter()
            .position(|entry| Some(entry.id) == id)
        else {
            return false;
        };
        self.specified_items.remove(index);
        true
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
    fn repeat_keyword_objects_do_not_change_css_text_or_opaque_pairs() {
        use crate::moli_declaration_block::{StyleMapValue, property_value_by_id};
        use crate::typed_om::TypedValue;
        use std::ops::ControlFlow;

        let name = "border-image-repeat";
        let id = PropertyId::parse_enabled_for_all_content(name).unwrap();
        let read = |block: &PropertyDeclarationBlock| {
            let mut values = Vec::new();
            let _ = block
                .cssom_declaration(&id)
                .unwrap()
                .visit_style_values(block, &mut |value| {
                    values.push(value);
                    ControlFlow::Continue(())
                });
            assert_eq!(values.len(), 1);
            values.pop().unwrap()
        };
        let mut block = PropertyDeclarationBlock::new();
        for keyword in ["stretch", "repeat", "round", "space"] {
            let input = TypedInput::Keyword(keyword.into());
            assert!(set(&mut block, name, &[input]));
            assert_eq!(property_value_by_id(&block, &id), keyword);
            assert!(
                matches!(read(&block), StyleMapValue::Typed(TypedValue::Keyword(k)) if k.0 == keyword)
            );

            // Even an identical CSSOM assignment drops the object origin.
            assert!(set_css(&mut block, name, keyword));
            assert!(matches!(read(&block), StyleMapValue::Opaque(_)));
        }
        for text in ["space round", "round round"] {
            assert!(set(&mut block, name, &[TypedInput::Text(text.into())]));
            assert!(matches!(read(&block), StyleMapValue::Opaque(_)));
        }
        with_detached_style_context(|context| {
            for text in ["space round", "auto", "repeat()"] {
                assert!(
                    ParsedCssomProperty::from_typed(
                        name,
                        &[TypedInput::Keyword(text.into())],
                        false,
                        None,
                        context
                    )
                    .is_none()
                );
            }
        });
    }

    #[test]
    fn vertical_align_preserves_the_shift_until_a_component_changes() {
        use crate::moli_declaration_block::{SpecifiedInput, StyleMapValue};
        use crate::typed_om::TypedValue;
        let mut block = PropertyDeclarationBlock::new();
        let read = |b: &PropertyDeclarationBlock| {
            b.shorthand_style_value(ShorthandId::VerticalAlign).unwrap()
        };
        for n in [1.123456789123, 0.] {
            assert!(set(&mut block, "vertical-align", &[scalar(n, "px")]));
            assert!(
                matches!(read(&block), StyleMapValue::Specified(SpecifiedInput::Unit(u)) if u.value == n && u.unit == "px")
            );
            assert!(!set(&mut block, "vertical-align", &[scalar(n, "px")]));
        }
        assert!(set(
            &mut block,
            "vertical-align",
            &[TypedInput::Keyword("baseline".into())]
        ));
        assert!(
            matches!(read(&block), StyleMapValue::Typed(TypedValue::Keyword(k)) if k.0 == "baseline")
        );
        assert!(set_css(&mut block, "vertical-align", "inherit"));
        assert!(
            matches!(read(&block), StyleMapValue::Typed(TypedValue::Keyword(k)) if k.0 == "inherit")
        );
        assert!(set_css(&mut block, "vertical-align", "middle 3px"));
        assert!(matches!(read(&block), StyleMapValue::Opaque(_)));
        assert!(set(&mut block, "vertical-align", &[scalar(25., "percent")]));
        assert!(matches!(
            read(&block),
            StyleMapValue::Typed(TypedValue::Numeric(_))
        ));
        assert!(set_css(&mut block, "baseline-shift", "super"));
        assert!(
            matches!(read(&block), StyleMapValue::Typed(TypedValue::Keyword(k)) if k.0 == "super")
        );
    }

    #[test]
    fn range_restricted_units_keep_their_root_calculation() {
        let mut block = PropertyDeclarationBlock::new();
        for n in [-1., -1.1234567891234567] {
            assert!(set(&mut block, "width", &[scalar(n, "px")]));
            let saved = block.specified_items(LonghandId::Width)[0].as_unit();
            assert_eq!(saved.value, n);
            assert!(saved.is_calculation());
            let text = TypedInput::Text(format!("calc({n}px)"));
            assert!(set(&mut block, "width", &[text]));
            assert!(block.specified_items(LonghandId::Width).is_empty());
        }
    }

    #[test]
    fn replacing_equal_declarations_does_not_reuse_the_sign_of_zero() {
        let mut block = PropertyDeclarationBlock::new();
        for negative in [scalar(-0., "px"), TypedInput::Text("-0px".into())] {
            assert!(set(&mut block, "width", &[negative]));
            assert_eq!(
                block.specified_items(LonghandId::Width),
                [unit(0, -0., "px")]
            );
            assert!(set(&mut block, "width", &[scalar(0., "px")]));
            assert!(block.specified_items(LonghandId::Width).is_empty());
            let value = block
                .get(PropertyDeclarationId::Longhand(LonghandId::Width))
                .unwrap()
                .0;
            let _ = value.visit_specified_items(&mut |item| {
                use crate::typed_om::{NumericValue, TypedValue};
                let Some(TypedValue::Numeric(NumericValue::Unit(value))) = item.reify() else {
                    panic!("expected a length")
                };
                assert!(value.value.is_sign_positive());
                std::ops::ControlFlow::Continue(())
            });
        }
    }

    #[test]
    fn specified_nonzero_units_survive_f32_underflow() {
        use crate::moli_declaration_block::{declaration_block_css_text, property_value_by_id};
        let mut block = PropertyDeclarationBlock::new();
        let width = PropertyId::parse_enabled_for_all_content("width").unwrap();
        for (input, css) in [
            (scalar(1e-60, "px"), "1e-60px"),
            (scalar(-1e-60, "px"), "calc(-1e-60px)"),
            (TypedInput::Text("1e-60px".into()), "1e-60px"),
        ] {
            assert!(set(&mut block, "width", &[input]));
            assert_eq!(property_value_by_id(&block, &width), css);
            assert_eq!(declaration_block_css_text(&block), format!("width: {css};"));
        }
        assert!(set_css(&mut block, "width", "0px"));
        assert_eq!(property_value_by_id(&block, &width), "0px");
        let inputs = [
            TypedInput::Text("1s, calc(1s + 1s)".into()),
            scalar(1e-60, "s"),
        ];
        assert!(set(&mut block, "transition-duration", &inputs));
        assert_eq!(
            declaration_block_css_text(&block),
            "width: 0px; transition-duration: 1s, calc(2s), 1e-60s;"
        );
        assert!(set_css(&mut block, "all", "initial"));
        assert!(set(&mut block, "width", &[scalar(1e-60, "px")]));
        assert_eq!(property_value_by_id(&block, &width), "1e-60px");
        assert!(declaration_block_css_text(&block).contains("width: 1e-60px;"));
        block.clear();
        assert!(set_css(&mut block, "margin", "0px"));
        assert!(set(&mut block, "margin-left", &[scalar(-1e-60, "px")]));
        assert!(declaration_block_css_text(&block).contains("margin-left: -1e-60px;"));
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
