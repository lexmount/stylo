//! Project live Typed OM components through the same color functions as CSS.
use super::{Expression, OpaqueValue, StyleMapValue, TypedCalculation};
use crate::color::component::{ColorComponent, ColorComponentType};
use crate::color::parsing::{ChannelKeyword, NumberOrAngleComponent, NumberOrPercentageComponent};
use crate::color::{AbsoluteColor, ColorFunction, ColorSpace, LCH_CHROMA, OKLCH_CHROMA};
use crate::parser::Parse;
use crate::parser::ParserContext;
use crate::typed_om::NumericBaseType;
use crate::typed_om::expression::NumericUnit;
use crate::typed_om::{KeywordValue, TypedValue};
use crate::values::generics::Optional;
use crate::values::specified::{
    Color,
    angle::{AngleUnit, NoCalcAngle},
    calc::PercentageContext,
};
use cssparser::Parser;
use std::cell::Cell;
use style_traits::ToCss;

/// Channel values are snapshots. Expressions retain their unrounded numeric leaves.
#[derive(Debug, PartialEq)]
pub enum ColorChannel {
    None,
    Number(f64),
    Percent(f64),
    Angle(f64, AngleUnit),
    Math(Expression),
}

impl ColorChannel {
    pub fn from_unit(unit: NumericUnit) -> Option<Self> {
        Some(match unit.unit.as_str() {
            "number" => Self::Number(unit.value),
            "percent" => Self::Percent(unit.value),
            name => Self::Angle(unit.value, AngleUnit::from_str(name).ok()?),
        })
    }
}

type Channels = [ColorChannel; 4];

/// Parsed components and live JS snapshots have the same units and shape.
/// In particular, rgb() and color(srgb ...) remain distinct interfaces.
pub enum TypedColor {
    Rgb(Channels),
    Hsl(Channels),
    Hwb(Channels),
    Lab(Channels),
    Lch(Channels),
    OkLab(Channels),
    OkLch(Channels),
    Color(ColorSpace, Channels),
}

impl StyleMapValue {
    /// Only CSSColorValue.parse reifies a color into mutable components.
    /// Ordinary property reads retain their property-bound representation.
    pub fn parse_color(source: &str, context: &ParserContext) -> Option<Self> {
        let color = Parser::new(source)
            .parse_entirely(|p| Color::parse(context, p))
            .ok()?;
        Some(match color {
            Color::CurrentColor | Color::System(_) => Self::Typed(TypedValue::Keyword(
                KeywordValue(color.to_css_string().to_ascii_lowercase()),
            )),
            Color::Absolute(value) => Self::Color(TypedColor::from_absolute(&value.color, false)),
            _ => {
                // Relative rgb() resolves to modern sRGB, just like color(srgb ...).
                let rgb = matches!(&color, Color::ColorFunction(f) if matches!(**f, ColorFunction::Rgb(..)));
                if let Ok(value) = color.to_computed_color(None)
                    && let Some(absolute) = value.as_absolute()
                {
                    return Some(Self::Color(TypedColor::from_absolute(absolute, rgb)));
                }
                Self::Opaque(OpaqueValue::color(color))
            },
        })
    }
}

impl TypedColor {
    fn from_absolute(color: &AbsoluteColor, relative_rgb: bool) -> Self {
        use ColorChannel::{Angle, Number, Percent};
        use ColorSpace::*;
        let [x, y, z] = [color.c0(), color.c1(), color.c2()].map(|c| c.map(f64::from));
        let channel = |v: Option<f64>, f: fn(f64) -> ColorChannel| v.map_or(ColorChannel::None, f);
        let number = |v| channel(v, Number);
        let percent = |v| channel(v, Percent);
        let fraction = |v| channel(v, |x| Percent(x * 100.));
        let hue = |v| channel(v, |x| Angle(x, AngleUnit::Deg));
        let a = fraction(color.alpha().map(f64::from));
        let legacy = color.is_legacy_syntax();
        match color.color_space {
            Srgb if legacy || relative_rgb => {
                let rgb = |v: Option<f64>| {
                    number(v.map(|v| if legacy { (v * 255.).round() } else { v * 255. }))
                };
                Self::Rgb([rgb(x), rgb(y), rgb(z), a])
            },
            Hsl => Self::Hsl([hue(x), percent(y), percent(z), a]),
            Hwb => Self::Hwb([hue(x), percent(y), percent(z), a]),
            Lab => Self::Lab([percent(x), number(y), number(z), a]),
            Lch => Self::Lch([
                percent(x),
                percent(y.map(|v| v / (LCH_CHROMA / 100.))),
                hue(z),
                a,
            ]),
            Oklab => Self::OkLab([fraction(x), number(y), number(z), a]),
            Oklch => Self::OkLch([
                fraction(x),
                percent(y.map(|v| v * (100. / OKLCH_CHROMA))),
                hue(z),
                a,
            ]),
            space => Self::Color(space, [fraction(x), fraction(y), fraction(z), a]),
        }
    }
}

fn channel<T: ColorComponentType>(
    value: &ColorChannel,
    context: &ParserContext,
    remaining: &Cell<usize>,
    percentages: PercentageContext,
    unit: impl FnOnce(&ColorChannel) -> Option<T>,
) -> Option<ColorComponent<T>> {
    match value {
        ColorChannel::None => Some(ColorComponent::None),

        ColorChannel::Math(nodes) => {
            TypedCalculation::parse(nodes, context, remaining, |ctx, mut input| {
                ColorComponent::parse(ctx, &mut input, false, ChannelKeyword::empty(), percentages)
                    .ok()
            })
        },
        v => unit(v).map(ColorComponent::Value),
    }
}

impl TypedColor {
    pub(super) fn specified(
        &self,
        context: &ParserContext,
        remaining: &Cell<usize>,
    ) -> Option<Color> {
        use NumberOrPercentageComponent::{Number, Percentage};
        let numeric = |value| {
            let hint = PercentageContext::allowed_with_hint(NumericBaseType::Percent);
            channel(value, context, remaining, hint, |v| match *v {
                ColorChannel::Number(x) => Some(Number(x as f32)),
                ColorChannel::Percent(x) => Some(Percentage((x / 100.) as f32)),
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
                    let ColorChannel::Angle(value, unit) = *v else {
                        return None;
                    };
                    let value = NoCalcAngle::new(unit, value as f32);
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
        ColorChannel::from_unit(NumericUnit {
            value,
            unit: unit.into(),
        })
        .unwrap()
    }

    #[test]
    fn native_channels_follow_the_destination_color_grammar() {
        with_detached_style_context(|ctx| {
            let rgb = TypedInput::Color(Box::new(TypedColor::Rgb([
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
                    for keyword in ["GrayText", "canvas", "currentColor"] {
                        let value = write(name, &TypedInput::Keyword(keyword.into())).unwrap();
                        let css = write(name, &TypedInput::Text(keyword.into())).unwrap();
                        assert_eq!(
                            value.declarations.declarations, css.declarations.declarations,
                            "{name}: {keyword}"
                        );
                    }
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
                "text-decoration-fill",
                "caret-color",
            ] {
                assert!(accepted.contains(&name), "{name}");
            }
            assert!(write("--x", &rgb).is_none());
        });
    }

    #[test]
    fn component_units_follow_the_authored_notation() {
        use ColorChannel::{None as Missing, Number, Percent};
        let project = |space, relative| {
            let color = AbsoluteColor::new(space, Some(0.5), Some(0.25), None, Some(0.5));
            TypedColor::from_absolute(&color, relative)
        };
        let TypedColor::Rgb(rgb) = project(ColorSpace::Srgb, true) else {
            panic!()
        };
        assert_eq!(rgb, [Number(127.5), Number(63.75), Missing, Percent(50.)]);
        let TypedColor::Color(ColorSpace::Srgb, srgb) = project(ColorSpace::Srgb, false) else {
            panic!()
        };
        assert_eq!(srgb, [Percent(50.), Percent(25.), Missing, Percent(50.)]);
        let TypedColor::OkLch(oklch) = project(ColorSpace::Oklch, false) else {
            panic!()
        };
        assert_eq!(oklch, [Percent(50.), Percent(62.5), Missing, Percent(50.)]);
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
            let hsl = TypedInput::Color(Box::new(TypedColor::Hsl([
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
