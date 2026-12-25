/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A flat Typed OM numeric expression. The root is node zero. Child indices
//! can refer to shared subexpressions without expanding a tree or using the
//! native stack for traversal and destruction.
use super::{MathValue, NumericValue};
use crate::derives::ToShmem;

/// Work limit for conversion, including expansion of products of sums.
pub const MAX_WORK: usize = 1_000_000;

/// Operators of the numeric object model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ToShmem)]
pub enum MathOperator {
    /// CSSMathSum.
    Sum,
    /// CSSMathProduct.
    Product,
    /// CSSMathNegate.
    Negate,
    /// CSSMathInvert.
    Invert,
    /// CSSMathMin.
    Min,
    /// CSSMathMax.
    Max,
    /// CSSMathClamp.
    Clamp,
}

impl MathOperator {
    /// The CSSMathValue operator name.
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

    /// Fixed number of operands, or None for a nonempty sequence.
    pub fn arity(self) -> Option<usize> {
        match self {
            Self::Negate | Self::Invert => Some(1),
            Self::Clamp => Some(3),
            _ => None,
        }
    }
}

impl MathValue {
    /// Return the operation and its children in argument order.
    pub fn operands(&self) -> (MathOperator, &[NumericValue]) {
        match self {
            MathValue::Sum(sum) => (MathOperator::Sum, &sum.values),
            MathValue::Product(children) => (MathOperator::Product, &children.values),
            MathValue::Min(children) => (MathOperator::Min, &children.values),
            MathValue::Max(children) => (MathOperator::Max, &children.values),
            MathValue::Clamp(children) => (MathOperator::Clamp, &children.values[..]),
            MathValue::Negate(child) => (
                MathOperator::Negate,
                std::slice::from_ref(child.value.as_ref()),
            ),
            MathValue::Invert(child) => (
                MathOperator::Invert,
                std::slice::from_ref(child.value.as_ref()),
            ),
        }
    }
}

/// A CSSUnitValue before narrowing for a style or layout representation.
#[derive(Clone, Debug, ToShmem)]
pub struct NumericUnit {
    /// Original double-precision magnitude.
    pub value: f64,
    /// Normalized CSSUnitValue unit name.
    pub unit: String,
}

impl PartialEq for NumericUnit {
    fn eq(&self, other: &Self) -> bool {
        self.unit == other.unit && self.value.to_bits() == other.value.to_bits()
    }
}

/// An independently owned operand, with no references to a script realm.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum NumericNode {
    /// Leaf value.
    Unit(NumericUnit),
    /// Operation and indices of its children.
    Math(MathOperator, Vec<usize>),
}

/// Conversion errors which require distinct binding exceptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// Invalid expression or incompatible units.
    Incompatible,
    /// Work or exponent limit exceeded.
    TooLarge,
}

use ConversionError::{Incompatible, TooLarge};

impl NumericNode {
    /// Flatten style-engine numeric values for consumers of the same graph.
    pub fn from_value(value: &NumericValue) -> Result<Vec<Self>, ConversionError> {
        let mut pending = vec![value];
        let mut nodes = Vec::new();
        while let Some(&value) = pending.get(nodes.len()) {
            nodes.push(match value {
                NumericValue::Unit(unit) => Self::Unit(NumericUnit {
                    value: f64::from(unit.value),
                    unit: unit.css_unit_name().to_ascii_lowercase(),
                }),
                NumericValue::Math(math) => {
                    let (op, children) = math.operands();
                    let start = pending.len();
                    if children.len() > MAX_WORK - start {
                        return Err(TooLarge);
                    }
                    pending.extend(children);
                    Self::Math(op, (start..pending.len()).collect())
                },
            });
        }
        Ok(nodes)
    }

    /// Validate the graph and return children before parents. Count repeated
    /// edges even when their targets have already been evaluated.
    pub fn postorder(nodes: &[Self]) -> Result<Vec<usize>, ConversionError> {
        if nodes.len() > MAX_WORK {
            return Err(TooLarge);
        }
        let mut state = vec![0u8; nodes.len()];
        let mut order = Vec::with_capacity(nodes.len());
        let mut work = vec![(0, false)];
        let mut remaining = MAX_WORK;
        while let Some((index, ready)) = work.pop() {
            let mark = state.get_mut(index).ok_or(Incompatible)?;
            if *mark == 2 {
                continue;
            }
            if !ready && let Self::Math(kind, children) = &nodes[index] {
                if *mark == 1
                    || children.is_empty()
                    || kind.arity().is_some_and(|n| n != children.len())
                {
                    return Err(Incompatible);
                }
                remaining = remaining.checked_sub(children.len()).ok_or(TooLarge)?;
                *mark = 1;
                work.push((index, true));
                work.extend(children.iter().rev().map(|&child| (child, false)));
                continue;
            }
            *mark = 2;
            order.push(index);
        }
        Ok(order)
    }
}
