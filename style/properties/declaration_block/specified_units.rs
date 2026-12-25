/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Sparse, specified-only data for Typed OM writes. Cascading and CSSOM
//! serialization still use the ordinary parsed declaration.

use super::*;
use crate::properties::LonghandId;

/// A CSSUnitValue provided to StylePropertyMap, before normalizing to f32.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub struct SpecifiedUnit {
    /// Zero-based item in the property's Typed OM list.
    pub index: usize,
    /// Original double-precision magnitude.
    pub value: f64,
    /// CSSUnitValue unit, including "number" and "percent".
    pub unit: String,
    calculation: bool,
}

impl SpecifiedUnit {
    /// An input before the target property's range check.
    pub fn new(index: usize, value: f64, unit: String) -> Self {
        Self {
            index,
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
        let unit = if parsed.unit == "%" {
            "percent"
        } else {
            parsed.unit.as_str()
        };
        let normalized = unit == "number" && self.unit == "percent";
        if normalized || (unit == self.unit && f64::from(parsed.value) != self.value) {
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
pub(super) struct PropertyUnits {
    id: LonghandId,
    units: Vec<SpecifiedUnit>,
}

impl PropertyDeclarationBlock {
    /// Units retained for a longhand, ordered by index within the list.
    pub fn specified_units(&self, id: LonghandId) -> &[SpecifiedUnit] {
        self.specified_units
            .iter()
            .find(|entry| entry.id == id)
            .map_or(&[], |entry| &entry.units)
    }

    pub(crate) fn specified_units_differ(
        &self,
        property: &PropertyId,
        incoming: &[SpecifiedUnit],
    ) -> bool {
        if self.specified_units.is_empty() {
            return !incoming.is_empty();
        }
        match property.as_shorthand() {
            Ok(id) => self
                .specified_units
                .iter()
                .any(|entry| PropertyDeclarationId::Longhand(entry.id).is_longhand_of(id)),
            Err(id) => id
                .as_longhand()
                .is_some_and(|id| self.specified_units(id) != incoming),
        }
    }

    pub(super) fn discard_units_for(&mut self, id: Option<LonghandId>) {
        if let Some(id) = id {
            self.specified_units.retain(|entry| entry.id != id);
        }
    }

    pub(crate) fn save_specified_units(&mut self, id: LonghandId, units: Vec<SpecifiedUnit>) {
        debug_assert!(self.specified_units(id).is_empty());
        // Keep equality independent of the order of same-value assignments.
        let pos = self
            .specified_units
            .partition_point(|entry| (entry.id as usize) < id as usize);
        self.specified_units
            .insert(pos, PropertyUnits { id, units });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};

    fn set(
        block: &mut PropertyDeclarationBlock,
        property: &str,
        text: &str,
        units: &[SpecifiedUnit],
    ) -> bool {
        with_detached_style_context(|context| {
            let mut parsed = ParsedCssomProperty::parse(property, text, false, context).unwrap();
            parsed.retain_specified_units(units);
            let mut updates = SourcePropertyDeclarationUpdate::default();
            let changed = parsed.prepare_cssom_update(block, &mut updates);
            if changed {
                parsed.apply_update(block, &mut updates);
            }
            changed
        })
    }

    fn unit(index: usize, value: f64, unit: &str) -> SpecifiedUnit {
        SpecifiedUnit::new(index, value, unit.into())
    }

    #[test]
    fn range_restricted_units_keep_their_root_calculation() {
        let mut block = PropertyDeclarationBlock::new();
        let n = -1.1234567891234567;
        assert!(set(
            &mut block,
            "width",
            &format!("calc({n}px)"),
            &[unit(0, n, "px")]
        ));
        let saved = &block.specified_units(LonghandId::Width)[0];
        assert_eq!(saved.value, n);
        assert!(saved.is_calculation());
    }

    #[test]
    fn equal_parsed_values_can_have_distinct_specified_inputs() {
        let mut block = PropertyDeclarationBlock::new();
        let id = LonghandId::Width;
        assert!(set(&mut block, "width", "5px", &[unit(0, 5., "px")]));
        assert!(block.specified_units(id).is_empty());
        for value in [1.1234567891234567, 1.1234567891234569] {
            let units = [unit(0, value, "px")];
            let css = format!("{value}px");
            assert!(set(&mut block, "width", &css, &units));
            assert!(!set(&mut block, "width", &css, &units));
            assert_eq!(block.specified_units(id), &units);
        }
        let snapshot = block.clone();
        assert!(set(&mut block, "width", "1.1234567891234569px", &[]));
        assert!(block.specified_units(id).is_empty());
        assert_eq!(snapshot.specified_units(id).len(), 1);
        assert_ne!(snapshot, block);
    }

    #[test]
    fn list_indices_and_percentages_follow_declaration_lifetimes() {
        let mut block = PropertyDeclarationBlock::new();
        let opacity = [unit(0, 25., "percent")];
        let duration = [unit(1, 1.1, "s")];
        assert!(set(&mut block, "opacity", "25%", &opacity));
        assert!(set(
            &mut block,
            "transition-duration",
            "1s, 1.1s",
            &duration
        ));
        assert_eq!(
            block.specified_units(LonghandId::TransitionDuration),
            &duration
        );
        assert_eq!(block.specified_units(LonghandId::Opacity), &opacity);
        assert!(set(&mut block, "transition", "opacity 1s", &[]));
        assert!(
            block
                .specified_units(LonghandId::TransitionDuration)
                .is_empty()
        );
        assert_eq!(block.specified_units(LonghandId::Opacity), &opacity);
        let id = PropertyId::parse_enabled_for_all_content("opacity").unwrap();
        let pos = block.first_declaration_to_remove(&id).unwrap();
        block.remove_property(&id, pos);
        assert!(block.specified_units.is_empty());
        assert!(set(&mut block, "opacity", "25%", &opacity));
        assert!(set(&mut block, "all", "initial", &[]));
        assert!(block.specified_units.is_empty());
        assert!(set(&mut block, "opacity", "25%", &opacity));
        block.clear();
        assert!(block.specified_units.is_empty());
    }
}
