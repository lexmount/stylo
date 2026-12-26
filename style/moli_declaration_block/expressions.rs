//! Native inputs to the destination property's specified grammar.
use super::*;
use crate::derives::ToShmem;
use crate::parser::Parse;
use crate::typed_om::expression::{ConversionError, NumericNode};
use crate::typed_om::{PerspectiveValue, TransformComponent};
use crate::values::generics::transform::{GenericPerspectiveFunction, Matrix, Matrix3D, Transform};
use crate::values::specified::calc::{CalcNode, CalcParseFlags, PercentageContext};
use crate::values::specified::{
    Angle, Length, LengthPercentage, NonNegativeLength, Number, transform::TransformOperation,
};
use style_traits::values::specified::AllowedNumericType;

pub type Expression = Vec<NumericNode>;

/// Plan the conversion to Stylo's owned CalcNode tree once per operand.
/// A property grammar can backtrack and retry with different percentage
/// hints. Charge the total expanded size across a set/append operation.
pub(crate) struct TypedCalculation<'a> {
    pub nodes: &'a [NumericNode],
    pub order: Vec<usize>,
    pub uses: Vec<usize>,
    /// SVG coordinates interpret a unitless result in user units.
    pub number_as_px: bool,
}

impl<'a> TypedCalculation<'a> {
    pub(super) fn new(
        nodes: &'a [NumericNode],
        remaining: &std::cell::Cell<usize>,
    ) -> Option<Self> {
        let order = NumericNode::postorder(nodes).ok()?;
        let mut sizes = vec![(0usize, 0usize); nodes.len()];
        let mut uses = vec![0usize; nodes.len()];
        for &i in &order {
            let (mut size, mut depth) = (1usize, 1usize);
            if let NumericNode::Math(_, children) = &nodes[i] {
                for &child in children {
                    uses[child] += 1;
                    size = size.checked_add(sizes[child].0)?;
                    depth = depth.max(1 + sizes[child].1);
                    // CalcNode simplification, serialization and Drop recurse.
                    if size > remaining.get() || depth > 128 {
                        return None;
                    }
                }
            }
            sizes[i] = (size, depth);
        }
        remaining.set(remaining.get().checked_sub(sizes[0].0)?);
        Some(Self {
            nodes,
            order,
            uses,
            number_as_px: false,
        })
    }

    pub(super) fn build(
        &self,
        context: &ParserContext,
        percentages: PercentageContext,
    ) -> Option<CalcNode> {
        CalcNode::from_typed_math(context, CalcParseFlags::new(percentages), self).ok()
    }
}

#[derive(Clone, Copy)]
enum Operand<'a> {
    Unit(f64, &'a str),
    Calculation(&'a TypedCalculation<'a>),
}

/// A literal or math expression supplied by CSS Typed OM. Grammars can try
/// different percentage hints without touching the CSS token stream.
#[derive(Clone, Copy)]
pub struct NumericInput<'a> {
    pub(crate) context: &'a ParserContext<'a>,
    source: Operand<'a>,
    pub(crate) range: AllowedNumericType,
}

impl<'a> NumericInput<'a> {
    pub(crate) fn unit(context: &'a ParserContext<'a>, value: f64, unit: &'a str) -> Option<Self> {
        // Clamp only the copy used by the cascade. Retained inputs keep the
        // original double, including its sign and subnormal values.
        value.is_finite().then(|| Self {
            context,
            source: Operand::Unit(value.clamp(f32::MIN as f64, f32::MAX as f64), unit),
            range: AllowedNumericType::All,
        })
    }

    pub(super) fn calculation(context: &'a ParserContext<'a>, calc: &'a TypedCalculation) -> Self {
        Self {
            context,
            source: Operand::Calculation(calc),
            range: AllowedNumericType::All,
        }
    }

    pub(crate) fn literal(self) -> Option<(f64, &'a str)> {
        match self.source {
            Operand::Unit(value, unit) => Some((value, unit)),
            _ => None,
        }
    }

    pub(crate) fn calc(self, percentages: PercentageContext) -> Option<CalcNode> {
        let Operand::Calculation(calc) = self.source else {
            return None;
        };
        calc.build(self.context, percentages)
    }

    // Literal restrictions apply before narrowing to f32, including tiny
    // negative values. Math defers clamping to computed-value time.
    pub(crate) fn non_negative(mut self) -> Option<Self> {
        if self.literal().is_some_and(|(value, _)| value < 0.) {
            return None;
        }
        self.range = AllowedNumericType::NonNegative;
        Some(self)
    }

    pub(crate) fn at_least_one(mut self) -> Option<Self> {
        if self.literal().is_some_and(|(value, _)| value < 1.) {
            return None;
        }
        self.range = AllowedNumericType::AtLeastOne;
        Some(self)
    }

    pub(crate) fn get<T: Parse>(self) -> Option<T> {
        T::from_typed_numeric(self)
    }

    pub(crate) fn number(self, percentages: PercentageContext) -> Option<Number> {
        if let Some((value, unit)) = self.literal() {
            return (unit == "number").then(|| Number::new(value as f32));
        }
        let calc = self.calc(percentages)?.into_number(self.range).ok()?;
        Some(Number::new_calc(Box::new(calc)))
    }
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum TransformInput {
    Translate(Expression, Expression, Option<Expression>),
    Scale(Expression, Expression, Option<Expression>),
    Rotate(Option<crate::OwnedArray<Expression, 3>>, Expression),
    Skew(Expression, Expression),
    SkewX(Expression),
    SkewY(Expression),
    Perspective(Option<Expression>),
    Matrix(crate::OwnedArray<f64, 16>, bool),
}

fn operand<T: Parse>(
    context: &ParserContext,
    remaining: &std::cell::Cell<usize>,
    nodes: &[NumericNode],
) -> Option<T> {
    if let [NumericNode::Unit(v)] = nodes
        && let Some(value) =
            NumericInput::unit(context, v.value, &v.unit).and_then(NumericInput::get)
    {
        return Some(value);
    }
    let calculation = TypedCalculation::new(nodes, remaining)?;
    NumericInput::calculation(context, &calculation).get()
}

impl TransformInput {
    /// Project the style engine representation into the same operand shape
    /// as specified inputs. 2D components omit their implicit axes.
    pub fn from_component(value: &TransformComponent) -> Result<Self, ConversionError> {
        let number = NumericNode::from_value;
        Ok(match value {
            TransformComponent::Translate(v) => Self::Translate(
                number(&v.x)?,
                number(&v.y)?,
                (!v.is_2d).then(|| number(&v.z)).transpose()?,
            ),
            TransformComponent::Scale(v) => Self::Scale(
                number(&v.x)?,
                number(&v.y)?,
                (!v.is_2d).then(|| number(&v.z)).transpose()?,
            ),
            TransformComponent::Rotate(v) => Self::Rotate(
                if v.is_2d {
                    None
                } else {
                    Some([number(&v.x)?, number(&v.y)?, number(&v.z)?].into())
                },
                number(&v.angle)?,
            ),
            TransformComponent::Skew(v) => Self::Skew(number(&v.ax)?, number(&v.ay)?),
            TransformComponent::SkewX(v) => Self::SkewX(number(v)?),
            TransformComponent::SkewY(v) => Self::SkewY(number(v)?),
            TransformComponent::Perspective(v) => Self::Perspective(match &v.length {
                PerspectiveValue::Numeric(n) => Some(number(n)?),
                PerspectiveValue::Keyword(_) => None,
            }),
            TransformComponent::Matrix(v) => {
                let m = &v.matrix;
                Self::Matrix(
                    [
                        m.m11, m.m12, m.m13, m.m14, m.m21, m.m22, m.m23, m.m24, m.m31, m.m32,
                        m.m33, m.m34, m.m41, m.m42, m.m43, m.m44,
                    ]
                    .map(f64::from)
                    .into(),
                    v.is_2d,
                )
            },
        })
    }

    fn specified(
        &self,
        context: &ParserContext,
        remaining: &std::cell::Cell<usize>,
    ) -> Option<TransformOperation> {
        use TransformOperation as Op;
        let number = |v: &Expression| operand::<Number>(context, remaining, v);
        let angle = |v: &Expression| operand::<Angle>(context, remaining, v);
        let offset = |v: &Expression| operand::<LengthPercentage>(context, remaining, v);
        Some(match self {
            Self::Translate(x, y, None) => Op::Translate(offset(x)?, offset(y)?),
            Self::Translate(x, y, Some(z)) => Op::Translate3D(
                offset(x)?,
                offset(y)?,
                operand::<Length>(context, remaining, z)?,
            ),
            Self::Scale(x, y, None) => Op::Scale(number(x)?, number(y)?),
            Self::Scale(x, y, Some(z)) => Op::Scale3D(number(x)?, number(y)?, number(z)?),
            Self::Rotate(None, a) => Op::Rotate(angle(a)?),
            Self::Rotate(Some(axis), a) => Op::Rotate3D(
                number(&axis[0])?,
                number(&axis[1])?,
                number(&axis[2])?,
                angle(a)?,
            ),
            Self::Skew(x, y) => Op::Skew(angle(x)?, angle(y)?),
            Self::SkewX(x) => Op::SkewX(angle(x)?),
            Self::SkewY(y) => Op::SkewY(angle(y)?),
            Self::Perspective(None) => Op::Perspective(GenericPerspectiveFunction::None),
            Self::Perspective(Some(length)) => Op::Perspective(GenericPerspectiveFunction::Length(
                operand::<NonNegativeLength>(context, remaining, length)?.0,
            )),
            Self::Matrix(data, is_2d) => {
                if !data.iter().all(|v| v.is_finite()) {
                    return None;
                }
                let n =
                    |i: usize| Number::new(data[i].clamp(f32::MIN as f64, f32::MAX as f64) as f32);
                if *is_2d {
                    Op::Matrix(Matrix {
                        a: n(0),
                        b: n(1),
                        c: n(4),
                        d: n(5),
                        e: n(12),
                        f: n(13),
                    })
                } else {
                    Op::Matrix3D(Matrix3D {
                        m11: n(0),
                        m12: n(1),
                        m13: n(2),
                        m14: n(3),
                        m21: n(4),
                        m22: n(5),
                        m23: n(6),
                        m24: n(7),
                        m31: n(8),
                        m32: n(9),
                        m33: n(10),
                        m34: n(11),
                        m41: n(12),
                        m42: n(13),
                        m43: n(14),
                        m44: n(15),
                    })
                }
            },
        })
    }

    pub(super) fn declaration(
        items: &[Self],
        context: &ParserContext,
        remaining: &std::cell::Cell<usize>,
    ) -> Option<PropertyDeclaration> {
        if items.is_empty() {
            return None;
        }
        let ops = items
            .iter()
            .map(|v| v.specified(context, remaining))
            .collect::<Option<Vec<_>>>()?;
        Some(PropertyDeclaration::Transform(Transform(ops.into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::typed::RetainedInput;
    use crate::typed_om::expression::{MathOperator as Op, NumericUnit};

    fn unit(n: f64, u: &str) -> NumericNode {
        NumericNode::Unit(NumericUnit {
            value: n,
            unit: u.into(),
        })
    }
    fn sum(a: NumericNode, b: NumericNode) -> Expression {
        vec![NumericNode::Math(Op::Sum, vec![1, 2]), a, b]
    }

    #[test]
    fn math_objects_keep_their_operands_when_the_declaration_folds_to_one_unit() {
        with_detached_style_context(|context| {
            for (name, nodes, text) in [
                (
                    "width",
                    sum(unit(1., "px"), unit(2., "px")),
                    "calc(1px + 2px)",
                ),
                (
                    "z-index",
                    sum(unit(2., "number"), unit(1., "number")),
                    "calc(2 + 1)",
                ),
                (
                    "width",
                    vec![NumericNode::Math(Op::Sum, vec![1, 1]), unit(2., "px")],
                    "calc(2px + 2px)",
                ),
            ] {
                let write = |input| {
                    ParsedCssomProperty::from_typed(name, &[input], false, None, context).unwrap()
                };
                let object = write(TypedInput::math(nodes.clone()));
                let authored = write(TypedInput::Text(text.into()));
                assert_eq!(object.value(), authored.value());
                assert_eq!(
                    object.specified_items,
                    [SpecifiedItem {
                        index: 0,
                        input: RetainedInput::Specified(SpecifiedInput::Math(nodes.into()))
                    }]
                );
                assert!(authored.specified_items.is_empty());
            }
        });
    }

    #[test]
    fn math_uses_the_destination_grammar_and_does_not_leak_into_text() {
        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            for (name, a, b, text) in [
                (
                    "width",
                    unit(123456.25, "px"),
                    unit(25., "percent"),
                    "calc(123456.25px + 25%)",
                ),
                (
                    "height",
                    unit(-2., "px"),
                    unit(1., "px"),
                    "calc(-2px + 1px)",
                ),
                (
                    "order",
                    unit(1., "number"),
                    unit(0.5, "number"),
                    "calc(1 + 0.5)",
                ),
                (
                    "opacity",
                    unit(25., "percent"),
                    unit(5., "percent"),
                    "calc(25% + 5%)",
                ),
                (
                    "animation-duration",
                    unit(1., "s"),
                    unit(2., "ms"),
                    "calc(1s + 2ms)",
                ),
                (
                    "padding-left",
                    unit(1., "em"),
                    unit(3., "px"),
                    "calc(1em + 3px)",
                ),
            ] {
                let input = TypedInput::math(sum(a, b));
                let typed = ParsedCssomProperty::from_typed(name, &[input], false, None, context)
                    .unwrap_or_else(|| panic!("{name}"));
                let plain = ParsedCssomProperty::parse(name, text, false, context).unwrap();
                assert_eq!(
                    typed.declarations.declarations, plain.declarations.declarations,
                    "{name}"
                );
                assert!(ParsedCssomProperty::parse(name, "calc()", false, context).is_none());
            }
            for (property, values) in [
                ("width", sum(unit(3., "s"), unit(1., "s"))),
                ("display", sum(unit(1., "number"), unit(2., "number"))),
                ("border-top-width", sum(unit(3., "percent"), unit(1., "px"))),
                ("opacity", vec![NumericNode::Math(Op::Negate, vec![0])]),
            ] {
                assert!(
                    ParsedCssomProperty::from_typed(
                        property,
                        &[TypedInput::math(values)],
                        false,
                        None,
                        context
                    )
                    .is_none(),
                    "{property}"
                );
            }
        });
    }

    #[test]
    fn declared_sum_preserves_operands_after_exact_folding() {
        static_prefs::set_pref!("layout.columns.enabled", true);
        with_detached_style_context(|context| {
            let nodes = Arc::new(sum(unit(2., "number"), unit(3., "number")));
            let parsed = ParsedCssomProperty::from_typed(
                "column-count",
                &[TypedInput::Math(nodes.clone())],
                false,
                None,
                context,
            )
            .unwrap();
            let RetainedInput::Specified(SpecifiedInput::Math(saved)) =
                &parsed.specified_items[0].input
            else {
                panic!("expected an authored expression");
            };
            assert!(Arc::ptr_eq(saved, &nodes));
        });
    }

    #[test]
    fn shared_budget_and_nested_numeric_grammar() {
        let nodes = sum(unit(1., "px"), unit(2., "percent"));
        let remaining = std::cell::Cell::new(5);
        assert!(TypedCalculation::new(&nodes, &remaining).is_some());
        assert!(TypedCalculation::new(&nodes, &remaining).is_none());
        with_detached_style_context(|context| {
            let neg = vec![
                NumericNode::Math(Op::Negate, vec![1]),
                NumericNode::Math(Op::Sum, vec![2, 3]),
                unit(1., "px"),
                unit(2., "percent"),
            ];
            let parsed = ParsedCssomProperty::from_typed(
                "width",
                &[TypedInput::math(neg)],
                false,
                None,
                context,
            )
            .unwrap();
            assert!(parsed.value().unwrap().contains("calc("));
            let squared = vec![
                NumericNode::Math(Op::Product, vec![1, 2]),
                NumericNode::Math(Op::Min, vec![3, 3]),
                NumericNode::Math(Op::Invert, vec![4]),
                NumericNode::Math(Op::Product, vec![4, 4]),
                unit(1., "px"),
            ];
            assert!(
                ParsedCssomProperty::from_typed(
                    "width",
                    &[TypedInput::math(squared)],
                    false,
                    None,
                    context
                )
                .is_none()
            );
        });
    }

    #[test]
    fn transforms_keep_original_units_and_use_the_same_specified_types() {
        with_detached_style_context(|context| {
            let ops = vec![
                TransformInput::Translate(
                    vec![unit(123456.25, "px")],
                    vec![unit(50., "percent")],
                    None,
                ),
                TransformInput::Rotate(None, vec![unit(3., "deg")]),
                TransformInput::Scale(vec![unit(2., "number")], vec![unit(1., "number")], None),
                TransformInput::Perspective(Some(vec![unit(-2., "px")])),
            ];
            let typed = ParsedCssomProperty::from_typed(
                "transform",
                &[TypedInput::Transform(ops)],
                false,
                None,
                context,
            )
            .unwrap();
            let plain = ParsedCssomProperty::parse(
                "transform",
                "translate(123456.25px,50%) rotate(3deg) scale(2,1) perspective(calc(-2px))",
                false,
                context,
            )
            .unwrap();
            assert_eq!(
                typed.declarations.declarations,
                plain.declarations.declarations
            );
            for items in [
                vec![],
                vec![TransformInput::SkewX(vec![unit(3., "px")])],
                vec![TransformInput::Matrix([f64::NAN; 16].into(), true)],
            ] {
                assert!(
                    TransformInput::declaration(&items, context, &std::cell::Cell::new(100))
                        .is_none()
                );
            }
        });
    }
}
