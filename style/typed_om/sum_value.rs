/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Typed OM sum values. Both the style engine's NumericValue tree and
//! script-facing double-precision graphs use the same algebra.
use super::expression::{
    ConversionError as Error, MAX_WORK, MathOperator as Kind, NumericNode, NumericUnit,
};
use super::{MathSum, NumericType, NumericValue, UnitValue};
use std::collections::BTreeMap;

/// Absolute conversions for double-precision Typed OM values. Relative
/// dimensions are independent and do not require layout.
pub fn canonical_unit(unit: &str) -> (&str, f64) {
    match unit {
        "in" => ("px", 96.0),
        "cm" => ("px", 96.0 / 2.54),
        "mm" => ("px", 96.0 / 25.4),
        "q" => ("px", 96.0 / 101.6),
        "pt" => ("px", 96.0 / 72.0),
        "pc" => ("px", 16.0),
        "rad" => ("deg", 180.0 / std::f64::consts::PI),
        "grad" => ("deg", 0.9),
        "turn" => ("deg", 360.0),
        "ms" => ("s", 0.001),
        "khz" => ("hz", 1000.0),
        "dpi" => ("dppx", 1.0 / 96.0),
        "dpcm" => ("dppx", 2.54 / 96.0),
        "x" => ("dppx", 1.0),
        _ => (unit, 1.0),
    }
}

/// Minimum with CSS handling of NaN and signed zero.
pub fn minimum(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == b && a == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else {
        a.min(b)
    }
}

/// Maximum with CSS handling of NaN and signed zero.
pub fn maximum(a: f64, b: f64) -> f64 {
    -minimum(-a, -b)
}

type UnitMap = BTreeMap<String, i32>;

#[derive(Clone, Debug)]
struct Term {
    value: f64,
    units: UnitMap,
}

struct Budget(usize);

impl Budget {
    fn spend(&mut self, amount: usize) -> Option<()> {
        self.0 = self.0.checked_sub(amount)?;
        Some(())
    }
}

impl NumericUnit {
    fn canonical(&self) -> (&str, f64) {
        let (unit, factor) = canonical_unit(&self.unit);
        (unit, self.value * factor)
    }

    fn convert(&self, unit: &str) -> Option<f64> {
        if self.unit.as_str() == unit {
            return Some(self.value);
        }
        let (from, from_ratio) = canonical_unit(&self.unit);
        let (to, to_ratio) = canonical_unit(unit);
        (from == to).then_some(self.value * (from_ratio / to_ratio))
    }
}

impl Term {
    fn from_unit(unit: &NumericUnit) -> Self {
        let (name, value) = unit.canonical();
        Self {
            value,
            units: if name == "number" {
                BTreeMap::new()
            } else {
                [(name.to_owned(), 1)].into()
            },
        }
    }

    fn into_unit(self) -> Result<NumericUnit, Error> {
        let unit = match self.units.len() {
            0 => "number".to_owned(),
            1 => {
                let (unit, power) = self.units.into_iter().next().unwrap();
                if power != 1 {
                    return Err(Error::Incompatible);
                }
                unit
            },
            _ => return Err(Error::Incompatible),
        };
        Ok(NumericUnit {
            value: self.value,
            unit: unit.into(),
        })
    }

    fn numeric_type(&self) -> Result<NumericType, Error> {
        let mut result = NumericType::number();
        for (unit, &power) in &self.units {
            let ty = NumericType::try_from_unit(unit).map_err(|_| Error::Incompatible)?;
            let powers = ty.exponents().map(|exponent| exponent * power);
            let next = NumericType::from_exponents(powers, None).ok_or(Error::TooLarge)?;
            result =
                NumericType::multiply_two_types(&result, &next).map_err(|_| Error::TooLarge)?;
        }
        Ok(result)
    }

    fn cost(&self) -> usize {
        1 + self.units.len()
    }
}

// The sum algorithm compares terms with matching dimensions. Transform
// serialization can only fold a comparison when every operand is a constant.
fn comparison(kind: Kind, mut values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let first = values.next()??;
    let combine = match kind {
        Kind::Min => minimum,
        Kind::Max => maximum,
        // CSS clamp gives the lower bound priority when lower > upper.
        Kind::Clamp => return Some(maximum(first, minimum(values.next()??, values.next()??))),
        _ => return None,
    };
    values.try_fold(first, |acc, item| Some(combine(acc, item?)))
}

impl NumericNode {
    /// Canonicalize a private snapshot for CSS transform serialization.
    /// Preserve term order, shared operands and relative-unit comparisons.
    pub fn normalize_transform(nodes: &mut [Self]) -> Result<(), Error> {
        for index in Self::postorder(nodes)? {
            match &nodes[index] {
                Self::Unit(unit) => {
                    let (name, value) = unit.canonical();
                    if name != unit.unit.as_str() {
                        nodes[index] = Self::Unit(NumericUnit {
                            value,
                            unit: name.into(),
                        });
                    }
                },
                Self::Math(kind, children) => {
                    let Self::Unit(first) = &nodes[children[0]] else {
                        continue;
                    };
                    let value = match kind {
                        Kind::Negate => -first.value,
                        Kind::Invert if first.unit.as_str() == "number" && first.value != 0.0 => {
                            first.value.recip()
                        },
                        Kind::Min | Kind::Max | Kind::Clamp
                            if matches!(first.unit.as_str(), "px" | "deg" | "number") =>
                        {
                            let operands = children.iter().map(|&i| match &nodes[i] {
                                Self::Unit(unit) if unit.unit == first.unit => Some(unit.value),
                                _ => None,
                            });
                            let Some(value) = comparison(*kind, operands) else {
                                continue;
                            };
                            value
                        },
                        _ => continue,
                    };
                    nodes[index] = Self::Unit(NumericUnit {
                        value,
                        unit: first.unit.clone(),
                    });
                },
            }
        }
        Ok(())
    }
}

fn combine(kind: Kind, args: &[&[Term]], budget: &mut Budget) -> Result<Vec<Term>, Error> {
    match kind {
        Kind::Sum => {
            let mut values: Vec<Term> = Vec::new();
            let mut indices: BTreeMap<UnitMap, usize> = BTreeMap::new();
            for term in args.iter().flat_map(|arg| arg.iter()) {
                budget.spend(term.cost()).ok_or(Error::TooLarge)?;
                if let Some(&index) = indices.get(&term.units) {
                    values[index].value += term.value;
                } else {
                    indices.insert(term.units.clone(), values.len());
                    values.push(term.clone());
                }
            }
            let mut numeric_type = values[0].numeric_type()?;
            for term in &values[1..] {
                numeric_type = NumericType::add_two_types(&numeric_type, &term.numeric_type()?)
                    .map_err(|_| Error::Incompatible)?;
            }
            Ok(values)
        },
        Kind::Product => {
            let mut values = vec![Term {
                value: 1.0,
                units: BTreeMap::new(),
            }];
            for arg in args {
                let count = values.len().checked_mul(arg.len()).ok_or(Error::TooLarge)?;
                budget.spend(count).ok_or(Error::TooLarge)?;
                let mut next = Vec::with_capacity(count);
                for a in &values {
                    for b in *arg {
                        budget
                            .spend(a.units.len() + b.units.len())
                            .ok_or(Error::TooLarge)?;
                        let mut units = a.units.clone();
                        for (unit, power) in &b.units {
                            let result = units.entry(unit.clone()).or_insert(0);
                            *result = result.checked_add(*power).ok_or(Error::TooLarge)?;
                        }
                        units.retain(|_, power| *power != 0);
                        next.push(Term {
                            value: a.value * b.value,
                            units,
                        });
                    }
                }
                values = next;
            }
            Ok(values)
        },
        Kind::Negate | Kind::Invert => {
            if kind == Kind::Invert && args[0].len() != 1 {
                return Err(Error::Incompatible);
            }
            for term in args[0] {
                budget.spend(term.cost()).ok_or(Error::TooLarge)?;
            }
            let mut values = args[0].to_vec();
            for term in &mut values {
                if kind == Kind::Negate {
                    term.value = -term.value;
                } else {
                    term.value = 1.0 / term.value;
                    for power in term.units.values_mut() {
                        *power = power.checked_neg().ok_or(Error::TooLarge)?;
                    }
                }
            }
            Ok(values)
        },
        Kind::Min | Kind::Max | Kind::Clamp => {
            let first = &args[0][0];
            if args
                .iter()
                .any(|arg| arg.len() != 1 || arg[0].units != first.units)
            {
                return Err(Error::Incompatible);
            }
            budget
                .spend(first.cost() + args.len())
                .ok_or(Error::TooLarge)?;
            let mut result = first.clone();
            result.value = comparison(kind, args.iter().map(|arg| Some(arg[0].value)))
                .ok_or(Error::Incompatible)?;
            Ok(vec![result])
        },
    }
}

/// <https://drafts.css-houdini.org/css-typed-om-1/#cssnumericvalue-sum-value>
#[derive(Clone, Debug)]
pub struct SumValue(Vec<Term>);

impl SumValue {
    /// Evaluate one type-checked numeric expression, keeping shared operands and full precision.
    pub fn from_nodes(nodes: &[NumericNode]) -> Result<Self, Error> {
        let mut budget = Budget(MAX_WORK);
        let order = NumericNode::postorder(nodes)?;
        let mut results: Vec<Vec<Term>> = vec![Vec::new(); nodes.len()];
        for index in order {
            budget.spend(1).ok_or(Error::TooLarge)?;
            results[index] = match &nodes[index] {
                NumericNode::Unit(unit) => {
                    NumericType::try_from_unit(&unit.unit).map_err(|_| Error::Incompatible)?;
                    vec![Term::from_unit(unit)]
                },
                NumericNode::Math(kind, children) => {
                    let args = children
                        .iter()
                        .map(|&child| results[child].as_slice())
                        .collect::<Vec<_>>();
                    combine(*kind, &args, &mut budget)?
                },
            };
        }
        Ok(Self(std::mem::take(&mut results[0])))
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#create-a-sum-value>
    pub fn try_from_numeric_value(value: &NumericValue) -> Result<Self, ()> {
        NumericNode::from_value(value)
            .and_then(|nodes| Self::from_nodes(&nodes))
            .map_err(|_| ())
    }

    /// Convert one term without narrowing its magnitude.
    pub fn to_double(&self, unit: &str) -> Result<f64, Error> {
        let [term] = &self.0[..] else {
            return Err(Error::Incompatible);
        };
        term.clone()
            .into_unit()?
            .convert(&unit.to_ascii_lowercase())
            .ok_or(Error::Incompatible)
    }

    /// Match terms in the requested order. Repeated target units keep an
    /// explicit zero after the first target consumes all compatible terms.
    pub fn to_doubles(&self, names: &[&str]) -> Result<Vec<NumericUnit>, Error> {
        let mut values = self
            .0
            .iter()
            .cloned()
            .map(Term::into_unit)
            .collect::<Result<Vec<_>, _>>()?;
        if names.is_empty() {
            values.sort_by(|a, b| a.unit.cmp(&b.unit));
            return Ok(values);
        }
        let mut result = Vec::with_capacity(names.len());
        let mut sum_type = None;
        for name in names {
            let name = name.to_ascii_lowercase();
            let ty = NumericType::try_from_unit(&name).map_err(|_| Error::Incompatible)?;
            sum_type = Some(match sum_type {
                None => ty,
                Some(acc) => {
                    NumericType::add_two_types(&acc, &ty).map_err(|_| Error::Incompatible)?
                },
            });
            let mut value = 0.;
            values.retain(|term| {
                if let Some(converted) = term.convert(&name) {
                    value += converted;
                    false
                } else {
                    true
                }
            });
            result.push(NumericUnit {
                value,
                unit: name.into(),
            });
        }
        if values.is_empty() {
            Ok(result)
        } else {
            Err(Error::Incompatible)
        }
    }

    /// Convert to the style engine's single-precision UnitValue.
    pub fn to_unit(&self, unit: &str) -> Result<UnitValue, ()> {
        let unit = unit.to_ascii_lowercase();
        let value = self.to_double(&unit).map_err(|_| ())?;
        Ok(NumericUnit {
            unit: unit.into(),
            value,
        }
        .into_style_unit())
    }

    /// Convert to a style-engine sum after matching all requested units.
    pub fn to_units(&self, units: &[&str]) -> Result<MathSum, ()> {
        let values = self.to_doubles(units).map_err(|_| ())?;
        MathSum::try_from_numeric_values(
            values
                .into_iter()
                .map(|v| NumericValue::Unit(v.into_style_unit()))
                .collect(),
        )
    }
}

impl NumericUnit {
    fn into_style_unit(self) -> UnitValue {
        UnitValue {
            numeric_type: NumericType::from_unit_unchecked(&self.unit),
            value: self.value as f32,
            unit: self.unit.as_str().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NumericNode::{Math, Unit};
    use super::*;
    use crate::typed_om::{MathClamp, MathValue};

    fn unit(value: f64, unit: &str) -> NumericNode {
        Unit(NumericUnit {
            value,
            unit: unit.into(),
        })
    }

    #[test]
    fn transform_comparisons_use_the_same_canonical_values_as_sums() {
        let mut nodes = [
            Math(Kind::Clamp, vec![1, 2, 3]),
            unit(1., "in"),
            Math(Kind::Min, vec![1, 3]),
            unit(30., "px"),
        ];
        let expected = SumValue::from_nodes(&nodes)
            .unwrap()
            .to_double("px")
            .unwrap();
        NumericNode::normalize_transform(&mut nodes).unwrap();
        assert_eq!(nodes[0], unit(expected, "px"));
        assert_eq!(nodes[2], unit(30., "px"));
        let mut mixed = [Math(Kind::Max, vec![1, 2]), unit(1., "em"), unit(1., "in")];
        NumericNode::normalize_transform(&mut mixed).unwrap();
        assert!(matches!(mixed[0], Math(Kind::Max, _)));
        assert_eq!(mixed[2], unit(96., "px"));
    }

    #[test]
    fn double_operands_and_shared_dimensions() {
        let sum = SumValue::from_nodes(&[
            Math(Kind::Sum, vec![1, 2, 2]),
            unit(16777216., "px"),
            unit(0.5, "px"),
        ])
        .unwrap();
        assert_eq!(sum.to_double("PX"), Ok(16777217.));
        assert_eq!(sum.to_doubles(&["PX"]).unwrap()[0].unit.as_str(), "px");
        assert!(sum.to_doubles(&["px", "s"]).is_err());
        let sum = SumValue::from_nodes(&[
            Math(Kind::Product, vec![1, 2]),
            unit(1., "in"),
            Math(Kind::Invert, vec![3]),
            unit(2., "px"),
        ])
        .unwrap();
        assert_eq!(sum.to_double("number"), Ok(48.));
        let sum =
            SumValue::from_nodes(&[Math(Kind::Sum, vec![1, 2]), unit(2., "em"), unit(1., "in")])
                .unwrap();
        let result = sum.to_doubles(&["px", "em", "in"]).unwrap();
        assert_eq!(
            result.iter().map(|v| v.value).collect::<Vec<_>>(),
            [96., 2., 0.]
        );
        assert!(sum.to_unit("px").is_err());
    }

    #[test]
    fn style_tree_and_graph_agree_on_clamp() {
        let number = |value| {
            NumericValue::Unit(
                NumericUnit {
                    value,
                    unit: "number".into(),
                }
                .into_style_unit(),
            )
        };
        let clamp =
            MathClamp::try_from_numeric_values([number(20.), number(0.), number(10.)].into())
                .unwrap();
        let value = NumericValue::Math(MathValue::Clamp(clamp));
        let sum = SumValue::try_from_numeric_value(&value).unwrap();
        assert_eq!(sum.to_unit("number").unwrap().value, 20.);
        assert_eq!(sum.to_doubles(&[]).unwrap()[0].value, 20.);
        assert!(minimum(1., f64::NAN).is_nan());
        assert!(minimum(0., -0.).is_sign_negative());
        assert!(maximum(-0., 0.).is_sign_positive());
    }

    #[test]
    fn invalid_and_excessively_large_expressions_are_rejected() {
        for graph in [
            vec![],
            vec![Math(Kind::Sum, vec![0])],
            vec![Math(Kind::Sum, vec![1])],
            vec![Math(Kind::Product, vec![])],
            vec![Math(Kind::Clamp, vec![1]), unit(1., "px")],
            vec![Math(Kind::Sum, vec![1, 2]), unit(1., "px"), unit(1., "s")],
        ] {
            assert!(matches!(
                SumValue::from_nodes(&graph),
                Err(Error::Incompatible)
            ));
        }
        let mut nodes: Vec<_> = (0..50)
            .map(|i| Math(Kind::Product, vec![i + 1, i + 1]))
            .collect();
        nodes.push(unit(1., "em"));
        assert!(matches!(SumValue::from_nodes(&nodes), Err(Error::TooLarge)));
    }
}
