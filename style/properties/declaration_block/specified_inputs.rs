/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Sparse, specified-only data for Typed OM writes. Cascading and CSSOM
//! serialization still use the ordinary parsed declaration.

use super::*;
use crate::properties::LonghandId;

/// One object supplied to StylePropertyMap at a particular list position.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub struct SpecifiedInput {
    /// Zero-based item in the property's Typed OM list.
    pub index: usize,
    /// Only keep information that cannot be recovered from the declaration.
    pub value: SpecifiedInputValue,
}

impl SpecifiedInput {
    pub(crate) fn unit(index: usize, unit: SpecifiedUnit) -> Self {
        Self {
            index,
            value: SpecifiedInputValue::Unit(unit),
        }
    }

    #[cfg(test)]
    pub(crate) fn expect_unit(&self) -> &SpecifiedUnit {
        let SpecifiedInputValue::Unit(unit) = &self.value else {
            panic!("expected a unit input");
        };
        unit
    }
}

/// An immutable snapshot. This never retains an object from a script realm.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum SpecifiedInputValue {
    /// A number whose type, range or precision changed during parsing.
    Unit(SpecifiedUnit),
    /// A typed keyword accepted by a property whose parsed grammar is opaque.
    Keyword(String),
    /// The unsimplified expression, with the root at index zero.
    Math(Vec<SpecifiedMathNode>),
}

/// Children are indices to avoid recursive clones and drops of long expressions.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum SpecifiedMathNode {
    /// A numeric leaf in canonical units.
    Unit(f64, String),
    /// A Typed OM operator and its operands, in the original order.
    Math(SpecifiedMathOperator, Vec<usize>),
}

/// Operators used by the CSSMathValue interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ToShmem)]
#[allow(missing_docs)]
pub enum SpecifiedMathOperator {
    Sum,
    Product,
    Negate,
    Invert,
    Min,
    Max,
    Clamp,
}

impl SpecifiedMathOperator {
    /// Web IDL spelling of the operator.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Product => "product",
            Self::Negate => "negate",
            Self::Invert => "invert",
            Self::Min => "min",
            Self::Max => "max",
            Self::Clamp => "clamp",
        }
    }

    /// Fixed number of operands, or None for a variadic operator.
    pub fn arity(self) -> Option<usize> {
        match self {
            Self::Negate | Self::Invert => Some(1),
            Self::Clamp => Some(3),
            _ => None,
        }
    }
}

/// A CSSUnitValue provided to StylePropertyMap, before normalizing to f32.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub struct SpecifiedUnit {
    /// Original double-precision magnitude.
    pub value: f64,
    /// CSSUnitValue unit, including "number" and "percent".
    pub unit: String,
    /// Whether the range check had to be deferred to computed-value time.
    pub calculation: bool,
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
pub(super) struct PropertyInputs {
    id: LonghandId,
    inputs: Vec<SpecifiedInput>,
}

impl PropertyDeclarationBlock {
    /// Inputs retained for a longhand, ordered by index within the list.
    pub fn specified_inputs(&self, id: LonghandId) -> &[SpecifiedInput] {
        self.specified_inputs
            .iter()
            .find(|entry| entry.id == id)
            .map_or(&[], |entry| &entry.inputs)
    }

    pub(crate) fn specified_inputs_differ(
        &self,
        property: &PropertyId,
        incoming: &[SpecifiedInput],
    ) -> bool {
        if self.specified_inputs.is_empty() {
            return !incoming.is_empty();
        }
        match property.as_shorthand() {
            Ok(id) => self
                .specified_inputs
                .iter()
                .any(|entry| PropertyDeclarationId::Longhand(entry.id).is_longhand_of(id)),
            Err(id) => id
                .as_longhand()
                .is_some_and(|id| self.specified_inputs(id) != incoming),
        }
    }

    pub(super) fn discard_inputs_for(&mut self, id: Option<LonghandId>) {
        if let Some(id) = id {
            self.specified_inputs.retain(|entry| entry.id != id);
        }
    }

    /// Copy the metadata of a declaration selected into a different block.
    pub fn copy_specified_inputs(&mut self, id: LonghandId, source: &Self) {
        let inputs = source.specified_inputs(id);
        if !inputs.is_empty() {
            self.save_specified_inputs(id, inputs.to_vec());
        }
    }

    pub(crate) fn save_specified_inputs(&mut self, id: LonghandId, inputs: Vec<SpecifiedInput>) {
        debug_assert!(self.specified_inputs(id).is_empty());
        // Keep equality independent of the order of same-value assignments.
        let pos = self
            .specified_inputs
            .partition_point(|entry| (entry.id as usize) < id as usize);
        self.specified_inputs
            .insert(pos, PropertyInputs { id, inputs });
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

    fn unit(index: usize, value: f64, unit: &str) -> SpecifiedInput {
        SpecifiedInput::unit(index, SpecifiedUnit::new(value, unit.into()))
    }

    #[test]
    fn range_restricted_units_keep_their_root_calculation() {
        let mut block = PropertyDeclarationBlock::new();
        let n = -1.1234567891234567;
        assert!(set(&mut block, "width", &[scalar(n, "px")]));
        let saved = block.specified_inputs(LonghandId::Width)[0].expect_unit();
        assert_eq!(saved.value, n);
        assert!(saved.is_calculation());
    }

    #[test]
    fn equal_parsed_values_can_have_distinct_specified_inputs() {
        let mut block = PropertyDeclarationBlock::new();
        let id = LonghandId::Width;
        assert!(set(&mut block, "width", &[scalar(5., "px")]));
        assert!(block.specified_inputs(id).is_empty());
        for value in [1.1234567891234567, 1.1234567891234569] {
            let units = [unit(0, value, "px")];
            let input = [scalar(value, "px")];
            assert!(set(&mut block, "width", &input));
            assert!(!set(&mut block, "width", &input));
            assert_eq!(block.specified_inputs(id), &units);
        }
        let snapshot = block.clone();
        assert!(set_css(&mut block, "width", "1.1234567891234569px"));
        assert!(block.specified_inputs(id).is_empty());
        assert_eq!(snapshot.specified_inputs(id).len(), 1);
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
            block.specified_inputs(LonghandId::TransitionDuration),
            &duration
        );
        assert_eq!(block.specified_inputs(LonghandId::Opacity), &opacity);
        assert!(set_css(&mut block, "transition", "opacity 1s"));
        assert!(
            block
                .specified_inputs(LonghandId::TransitionDuration)
                .is_empty()
        );
        assert_eq!(block.specified_inputs(LonghandId::Opacity), &opacity);
        let id = PropertyId::parse_enabled_for_all_content("opacity").unwrap();
        let pos = block.first_declaration_to_remove(&id).unwrap();
        block.remove_property(&id, pos);
        assert!(block.specified_inputs.is_empty());
        assert!(set(&mut block, "opacity", &[scalar(25., "percent")]));
        assert!(set_css(&mut block, "all", "initial"));
        assert!(block.specified_inputs.is_empty());
        assert!(set(&mut block, "opacity", &[scalar(25., "percent")]));
        block.clear();
        assert!(block.specified_inputs.is_empty());
    }
}
