//! Project live Typed OM components through the same color functions as CSS.
use super::{Expression, TypedCalculation};
use crate::color::component::{ColorComponent, ColorComponentType};
use crate::color::parsing::{ChannelKeyword, NumberOrAngleComponent, NumberOrPercentageComponent};
use crate::color::{ColorFunction, ColorSpace};
use crate::parser::ParserContext;
use crate::typed_om::NumericBaseType;
use crate::typed_om::expression::NumericUnit;
use crate::values::generics::Optional;
use crate::values::specified::{Color, angle::NoCalcAngle, calc::PercentageContext};
use std::cell::Cell;

/// Channel values are snapshots. Expressions retain their unrounded numeric leaves.
pub enum ColorChannel {
    None,
    Unit(NumericUnit),
    Math(Expression),
}

type Channels = [ColorChannel; 4];

/// The function is distinct from the color space, e.g. rgb() vs. color(srgb …).
pub enum ColorInput {
    Rgb(Channels),
    Hsl(Channels),
    Hwb(Channels),
    Lab(Channels),
    Lch(Channels),
    OkLab(Channels),
    OkLch(Channels),
    Color(ColorSpace, Channels),
}

fn channel<T: ColorComponentType>(
    value: &ColorChannel,
    context: &ParserContext,
    remaining: &Cell<usize>,
    percentages: PercentageContext,
    unit: impl FnOnce(&NumericUnit) -> Option<T>,
) -> Option<ColorComponent<T>> {
    match value {
        ColorChannel::None => Some(ColorComponent::None),
        ColorChannel::Unit(v) => unit(v).map(ColorComponent::Value),
        ColorChannel::Math(nodes) => {
            TypedCalculation::parse(nodes, context, remaining, |ctx, mut input| {
                ColorComponent::parse(ctx, &mut input, false, ChannelKeyword::empty(), percentages)
                    .ok()
            })
        },
    }
}

impl ColorInput {
    pub(super) fn specified(
        &self,
        context: &ParserContext,
        remaining: &Cell<usize>,
    ) -> Option<Color> {
        use NumberOrPercentageComponent::{Number, Percentage};
        let numeric = |value| {
            let hint = PercentageContext::allowed_with_hint(NumericBaseType::Percent);
            channel(value, context, remaining, hint, |v| match v.unit.as_str() {
                "number" => Some(Number(v.value as f32)),
                "percent" => Some(Percentage((v.value / 100.) as f32)),
                _ => None,
            })
        };
        let hue = |value| {
            channel(
                value,
                context,
                remaining,
                PercentageContext::not_allowed(),
                |v| {
                    let value = NoCalcAngle::parse_dimension(v.value as f32, &v.unit).ok()?;
                    Some(NumberOrAngleComponent::Angle(value.degrees()))
                },
            )
        };
        use ColorFunction as F;
        let origin = Optional::None;
        let function = match self {
            Self::Rgb([r, g, b, a]) => {
                F::Rgb(origin, numeric(r)?, numeric(g)?, numeric(b)?, numeric(a)?)
            },
            Self::Hsl([h, s, l, a]) => {
                F::Hsl(origin, hue(h)?, numeric(s)?, numeric(l)?, numeric(a)?)
            },
            Self::Hwb([h, w, b, a]) => {
                F::Hwb(origin, hue(h)?, numeric(w)?, numeric(b)?, numeric(a)?)
            },
            Self::Lab([l, a, b, t]) => {
                F::Lab(origin, numeric(l)?, numeric(a)?, numeric(b)?, numeric(t)?)
            },
            Self::Lch([l, c, h, a]) => {
                F::Lch(origin, numeric(l)?, numeric(c)?, hue(h)?, numeric(a)?)
            },
            Self::OkLab([l, a, b, t]) => {
                F::Oklab(origin, numeric(l)?, numeric(a)?, numeric(b)?, numeric(t)?)
            },
            Self::OkLch([l, c, h, a]) => {
                F::Oklch(origin, numeric(l)?, numeric(c)?, hue(h)?, numeric(a)?)
            },
            Self::Color(space, [x, y, z, a]) if space.is_rgb_or_xyz_like() => F::Color(
                origin,
                numeric(x)?,
                numeric(y)?,
                numeric(z)?,
                numeric(a)?,
                *space,
            ),
            Self::Color(..) => return None,
        };
        Some(function.into_specified_color())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::{
        ParsedCssomProperty, TypedInput, with_detached_style_context,
    };
    use crate::typed_om::expression::{MathOperator, NumericNode};

    fn unit(value: f64, unit: &str) -> ColorChannel {
        ColorChannel::Unit(NumericUnit {
            value,
            unit: unit.into(),
        })
    }

    #[test]
    fn native_channels_follow_the_destination_color_grammar() {
        with_detached_style_context(|ctx| {
            let rgb = TypedInput::Color(Box::new(ColorInput::Rgb([
                unit(127.49999, "number"),
                unit(50., "percent"),
                ColorChannel::None,
                unit(100., "percent"),
            ])));
            let write = |name: &str, value: &TypedInput| {
                ParsedCssomProperty::from_typed(name, std::slice::from_ref(value), false, None, ctx)
            };
            let mut accepted = Vec::new();
            for id in crate::properties::NonCustomPropertyId::iter() {
                let name = id.name();
                let typed = write(name, &rgb);
                let text = write(name, &TypedInput::Text("rgb(127.49999 50% none)".into()));
                assert_eq!(typed.is_some(), text.is_some(), "{name}");
                if let Some(typed) = typed {
                    accepted.push(name);
                    assert_eq!(
                        typed.declarations.declarations,
                        text.unwrap().declarations.declarations,
                        "{name}"
                    );
                    assert!(ParsedCssomProperty::parse(name, "rgb()", false, ctx).is_none());
                }
            }
            for name in [
                "color",
                "background-color",
                "border-color",
                "border",
                "background",
                "fill",
            ] {
                assert!(accepted.contains(&name), "{name}");
            }
            assert!(write("--x", &rgb).is_none());
        });
    }

    #[test]
    fn native_color_math_uses_channel_dimensions() {
        with_detached_style_context(|ctx| {
            let sum = ColorChannel::Math(vec![
                NumericNode::Math(MathOperator::Sum, vec![1, 2]),
                NumericNode::Unit(NumericUnit {
                    value: 50.,
                    unit: "percent".into(),
                }),
                NumericNode::Unit(NumericUnit {
                    value: 25.,
                    unit: "percent".into(),
                }),
            ]);
            let hsl = TypedInput::Color(Box::new(ColorInput::Hsl([
                unit(0.2, "turn"),
                sum,
                unit(40., "percent"),
                ColorChannel::None,
            ])));
            let text =
                ParsedCssomProperty::parse("color", "hsl(0.2turn 75% 40% / none)", false, ctx)
                    .unwrap();
            assert_eq!(
                ParsedCssomProperty::from_typed("color", &[hsl], false, None, ctx)
                    .unwrap()
                    .declarations
                    .declarations,
                text.declarations.declarations
            );
        });
    }
}
