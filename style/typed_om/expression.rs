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

// Moli keeps parsed expression graphs alive on wrappers. Servo atoms fit
// short unit names inline and can be cloned without copying a String.
#[cfg(feature = "moli")]
type UnitName = crate::Atom;
#[cfg(not(feature = "moli"))]
type UnitName = String;

/// A CSSUnitValue before narrowing for a style or layout representation.
#[derive(Clone, Debug, ToShmem)]
pub struct NumericUnit {
    /// Original double-precision magnitude.
    pub value: f64,
    /// Normalized CSSUnitValue unit name.
    pub unit: UnitName,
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

#[cfg(feature = "moli")]
impl NumericUnit {
    pub(crate) fn from_calc_leaf(leaf: &crate::values::specified::calc::Leaf) -> Option<Self> {
        use super::ToTyped;
        use crate::values::specified::calc::Leaf;
        let (value, unit) = match leaf {
            Leaf::Number(n) => (f64::from(n.value()), "number"),
            Leaf::Angle(a) => (f64::from(a.unitless_value()), a.angle_unit().as_str()),
            Leaf::Percentage(p) => {
                // Prefer the usual short percentage, but only if it maps back
                // to the same fraction. The product itself may overflow f32.
                let fraction = p.get();
                let short = f64::from(fraction * 100.);
                let percent = if (short / 100.) as f32 == fraction {
                    short
                } else {
                    f64::from(fraction) * 100.
                };
                (percent, "percent")
            },
            _ => {
                let NumericValue::Unit(v) = leaf.to_numeric_value()? else {
                    return None;
                };
                return Some(Self {
                    value: v.value.into(),
                    unit: v.css_unit_name().into(),
                });
            },
        };
        Some(Self {
            value,
            unit: unit.into(),
        })
    }
}

#[cfg(feature = "moli")]
impl NumericNode {
    /// Project a specified calculation into the script graph without an
    /// intermediate tree of f32 CSSUnitValues. Preserve subtraction nodes
    /// and the single-term sum exposed for a top-level calc().
    pub(crate) fn from_calc(root: &crate::values::specified::calc::CalcNode) -> Option<Vec<Self>> {
        use crate::values::generics::calc::{CalcNodeLeaf, MinMaxOp};
        use crate::values::specified::calc::CalcNode as C;
        use MathOperator as Op;
        #[derive(Clone, Copy)]
        enum Operand<'a> {
            Value(&'a C),
            Subtract(&'a Leaf),
            Magnitude(&'a Leaf),
        }
        use crate::values::specified::calc::Leaf;
        use Operand::*;
        let mut pending = vec![Value(root)];
        let mut nodes = Vec::new();
        while let Some(&part) = pending.get(nodes.len()) {
            let start = pending.len();
            let op = match part {
                Value(C::Leaf(_)) if nodes.is_empty() => {
                    pending.push(part);
                    Op::Sum
                },
                Subtract(leaf) => {
                    pending.push(Magnitude(leaf));
                    Op::Negate
                },
                Value(C::Leaf(leaf)) | Magnitude(leaf) => {
                    let mut unit = NumericUnit::from_calc_leaf(leaf)?;
                    if matches!(part, Magnitude(_)) {
                        unit.value = -unit.value;
                    }
                    nodes.push(Self::Unit(unit));
                    continue;
                },
                Value(C::Negate(child)) => {
                    pending.push(Value(child));
                    Op::Negate
                },
                Value(C::Invert(child)) => {
                    pending.push(Value(child));
                    Op::Invert
                },
                // Variable-arity operations can exceed the entire remaining
                // budget. Check before allocating storage for their operands.
                Value(C::Sum(children) | C::Product(children) | C::MinMax(children, _))
                    if children.len() > MAX_WORK - start =>
                {
                    return None;
                },
                Value(C::Sum(children)) => {
                    for (i, child) in children.iter().enumerate() {
                        if i > 0
                            && let C::Leaf(leaf) = child
                            && leaf.is_negative().ok()?
                        {
                            pending.push(Subtract(leaf));
                        } else {
                            pending.push(Value(child));
                        }
                    }
                    Op::Sum
                },
                Value(C::Product(children)) => {
                    pending.extend(children.iter().map(Value));
                    Op::Product
                },
                Value(C::MinMax(children, op)) => {
                    pending.extend(children.iter().map(Value));
                    match op {
                        MinMaxOp::Min => Op::Min,
                        MinMaxOp::Max => Op::Max,
                    }
                },
                Value(C::Clamp { min, center, max }) => {
                    pending.extend([Value(min), Value(center), Value(max)]);
                    Op::Clamp
                },
                _ => return None,
            };
            if pending.len() > MAX_WORK {
                return None;
            }
            nodes.push(Self::Math(op, (start..pending.len()).collect()));
        }
        Some(nodes)
    }
}

impl NumericNode {
    /// Flatten style-engine numeric values for consumers of the same graph.
    pub fn from_value(value: &NumericValue) -> Result<Vec<Self>, ConversionError> {
        let mut pending = vec![value];
        let mut nodes = Vec::new();
        while let Some(&value) = pending.get(nodes.len()) {
            nodes.push(match value {
                NumericValue::Unit(unit) => Self::Unit(NumericUnit {
                    value: f64::from(unit.value),
                    unit: unit.css_unit_name().to_ascii_lowercase().into(),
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
