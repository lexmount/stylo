//! Project live Typed OM components through the same color functions as CSS.
use super::{Expression, OpaqueValue, StyleMapValue, TypedCalculation};
use crate::color::component::{ColorComponent, ColorComponentType};
use crate::color::parsing::{ColorParser, NumberOrAngleComponent, NumberOrPercentageComponent};
use crate::color::{
    AbsoluteColor, ColorFunction, ColorSpace, LAB_AB, LCH_CHROMA, OKLAB_AB, OKLCH_CHROMA,
};
use crate::parser::ParserContext;
use crate::typed_om::NumericBaseType;
use crate::typed_om::expression::{MathOperator, NumericNode, NumericUnit};
use crate::typed_om::{KeywordValue, NumericType, TypedValue};
use crate::values::generics::Optional;
use crate::values::specified::{
    Color,
    angle::{AngleUnit, NoCalcAngle},
    calc::{CalcNode, PercentageContext},
};
use arrayvec::ArrayVec;
use cssparser::{Parser, Token};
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
    /// The CSS component uses a different reference range from the JS IDL.
    /// Keep the CSS unit until the wrapper is actually observed.
    Projected(ChannelProjection, Box<ColorChannel>),
}

/// A color unit conversion needed only by the JS view. The specified
/// color keeps its original unit, so a percentage projection cannot cause
/// premature rounding, overflow (OKLCH) or underflow (LCH).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelProjection {
    /// A number in the range 0..1 exposed as a percentage.
    Fraction,
    Hundred,
    Lab,
    OkLab,
    Lch,
    OkLch,
}

impl ChannelProjection {
    /// The reference range used when exposing or restoring this channel.
    /// Hue, alpha and channels without a reversible projection have no range.
    #[inline]
    pub fn for_channel(space: ColorSpace, index: usize) -> Option<Self> {
        use ColorSpace::*;
        match (space, index) {
            (Hsl | Hwb, 1 | 2) | (Lab | Lch, 0) => Some(Self::Hundred),
            (Lab, 1 | 2) => Some(Self::Lab),
            (Oklab, 1 | 2) => Some(Self::OkLab),
            (Lch, 1) => Some(Self::Lch),
            (Oklch, 1) => Some(Self::OkLch),
            _ => None,
        }
    }

    /// A percentage operand multiplying the source, or dividing it for Lab.
    pub fn scale(self) -> (f64, bool) {
        match self {
            Self::Fraction => (100., false),
            Self::Hundred => (1., false),
            Self::Lab => (100. / LAB_AB, true),
            Self::OkLab => (100. / OKLAB_AB, true),
            Self::Lch => (100. / LCH_CHROMA, false),
            Self::OkLch => (100. / OKLCH_CHROMA, false),
        }
    }

    fn project(self, component: Component) -> ColorChannel {
        let (_, divide) = self.scale();
        let convert = match &component {
            Component::Literal(ColorChannel::Number(_)) => !divide,
            Component::Literal(ColorChannel::Percent(_)) => divide,
            Component::Calculation(ty, _) if divide => ty.matches_percentage(),
            Component::Calculation(ty, _) => ty.matches_number(),
            _ => false,
        };
        let source = component.channel();
        if convert {
            ColorChannel::Projected(self, Box::new(source))
        } else {
            source
        }
    }

    /// Convert a scalar at JS precision. Return both the source and its view.
    pub fn scalar(self, x: f64) -> (ColorChannel, ColorChannel) {
        let (scale, divide) = self.scale();
        if divide {
            (
                ColorChannel::Percent(x),
                ColorChannel::Number(x * scale.recip()),
            )
        } else {
            (ColorChannel::Number(x), ColorChannel::Percent(x * scale))
        }
    }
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

// Keep Stylo's numeric type until the color space determines the IDL unit.
enum Component {
    Literal(ColorChannel),
    Calculation(NumericType, Expression),
}

// A color function has at most four components. Only the outer function
// participates, so nested colors cannot add entries or shift the alpha slot.
struct Components<'a, 'b> {
    context: &'a ParserContext<'b>,
    values: ArrayVec<Option<Component>, 4>,
}

impl ColorParser for &mut Components<'_, '_> {
    const PRESERVE_COMPONENTS: bool = true;
    fn context(&self) -> &ParserContext<'_> {
        self.context
    }

    fn literal(&mut self, token: &Token, raw: &str) {
        let value =
            |unit| crate::values::specified::number::literal_value(token, raw, unit).map(|v| v.0);
        self.values.push(
            match token {
                Token::Number { .. } => value("number").map(ColorChannel::Number),
                Token::Percentage { .. } => value("percent").map(ColorChannel::Percent),
                Token::Dimension { unit, .. } => AngleUnit::from_str(unit)
                    .ok()
                    .and_then(|angle| value(unit).map(|v| ColorChannel::Angle(v, angle))),
                Token::Ident(..) => Some(ColorChannel::None),
                _ => None,
            }
            .map(Component::Literal),
        );
    }

    fn calculation(&mut self, node: &CalcNode) {
        // Keep the expression when it has a CSSMathValue counterpart. For a
        // function such as sin(), resolve only this component if possible.
        let value = NumericNode::from_calc(node)
            .zip(node.numeric_type().ok())
            .map(|(nodes, ty)| Component::Calculation(ty, nodes))
            .or_else(|| {
                let unit = NumericUnit::from_calc_leaf(&node.resolve_captured()?)?;
                ColorChannel::from_unit(unit).map(Component::Literal)
            });
        self.values.push(value);
    }
}

impl Components<'_, '_> {
    fn finish(self, function: &ColorFunction<Color>) -> Option<TypedColor> {
        use ColorFunction as F;
        if function.has_origin_color() {
            return None;
        }
        let (space, rgb) = match function {
            F::Rgb(..) => (ColorSpace::Srgb, true),
            F::Hsl(..) => (ColorSpace::Hsl, false),
            F::Hwb(..) => (ColorSpace::Hwb, false),
            F::Lab(..) => (ColorSpace::Lab, false),
            F::Lch(..) => (ColorSpace::Lch, false),
            F::Oklab(..) => (ColorSpace::Oklab, false),
            F::Oklch(..) => (ColorSpace::Oklch, false),
            F::Color(_, _, _, _, _, space) => (*space, false),
            F::Alpha(..) => return None,
        };
        let mut values = self.values;
        if values.len() == 3 {
            values.push(Some(Component::Literal(ColorChannel::Percent(100.))));
        }
        let [x, y, z, alpha] = values.into_inner().ok()?;
        Some(TypedColor::project(space, rgb, [x?, y?, z?, alpha?]))
    }
}

/// Only CSSColorValue.parse reifies mutable components. Keep the four
/// channels out of the storage for every ordinary style map entry.
pub enum ParsedColor {
    Components(TypedColor),
    /// Keywords and unresolved colors use the normal property bindings.
    Value(StyleMapValue),
}

impl ParsedColor {
    pub fn parse(source: &str, context: &ParserContext) -> Option<Self> {
        let mut input = Parser::new(source);
        let mut components = Components {
            context,
            values: ArrayVec::new(),
        };
        let color = input
            .parse_entirely(|p| Color::parse_with_components(&mut components, p))
            .ok()?;
        if let Color::ColorFunction(function) = &color
            && let Some(value) = components.finish(function)
        {
            return Some(Self::Components(value));
        }
        Some(match color {
            Color::CurrentColor | Color::System(_) => Self::Value(StyleMapValue::Typed(
                TypedValue::Keyword(KeywordValue(color.to_css_string().to_ascii_lowercase())),
            )),
            Color::Absolute(value) => {
                Self::Components(TypedColor::from_absolute(&value.color, false))
            },
            _ => {
                // Relative rgb() resolves to modern sRGB, just like color(srgb ...).
                let rgb = matches!(&color, Color::ColorFunction(f) if matches!(**f, ColorFunction::Rgb(..)));
                if let Ok(value) = color.to_computed_color(None)
                    && let Some(absolute) = value.as_absolute()
                {
                    return Some(Self::Components(TypedColor::from_absolute(absolute, rgb)));
                }
                Self::Value(StyleMapValue::Opaque(OpaqueValue::color(color)))
            },
        })
    }
}

impl Component {
    fn channel(self) -> ColorChannel {
        match self {
            Self::Literal(value) => value,
            Self::Calculation(_, nodes) => ColorChannel::Math(nodes),
        }
    }

    // The extra factor is an ordinary editable CSSUnitValue. Keep every
    // source operand and its index intact by moving the root to the end.
    fn scale(mut nodes: Expression, value: f64, unit: &str) -> ColorChannel {
        nodes.push(NumericNode::Unit(NumericUnit {
            value,
            unit: unit.into(),
        }));
        let product = NumericNode::Math(MathOperator::Product, vec![nodes.len(), nodes.len() - 1]);
        let root = std::mem::replace(&mut nodes[0], product);
        nodes.push(root);
        ColorChannel::Math(nodes)
    }

    fn fraction(self) -> ColorChannel {
        match self {
            Self::Literal(ColorChannel::Number(x)) => ColorChannel::Percent(x * 100.),
            v => ChannelProjection::Fraction.project(v),
        }
    }

    fn hue(self) -> ColorChannel {
        match self {
            Self::Literal(ColorChannel::Number(x)) => ColorChannel::Angle(x, AngleUnit::Deg),
            Self::Calculation(ty, v) if ty.matches_number() => Self::scale(v, 1., "deg"),
            v => v.channel(),
        }
    }
}

impl TypedColor {
    fn from_absolute(color: &AbsoluteColor, relative_rgb: bool) -> Self {
        let legacy = color.is_legacy_syntax();
        let rgb = color.color_space == ColorSpace::Srgb && (legacy || relative_rgb);
        let mut values = [color.c0(), color.c1(), color.c2(), color.alpha()]
            .map(|v| v.map_or(ColorChannel::None, |n| ColorChannel::Number(n as f64)));
        if rgb {
            for value in &mut values[..3] {
                if let ColorChannel::Number(x) = value {
                    *x *= 255.;
                    if legacy {
                        *x = x.round()
                    }
                }
            }
        }
        Self::project(color.color_space, rgb, values.map(Component::Literal))
    }

    // CSS accepts alternative spellings for channels whose IDL has one
    // dimension. RGB alone accepts both numbers and percentages directly.
    fn project(space: ColorSpace, rgb: bool, [x, y, z, a]: [Component; 4]) -> Self {
        use ColorSpace::*;
        let a = a.fraction();
        if space == Srgb && rgb {
            return Self::Rgb([x.channel(), y.channel(), z.channel(), a]);
        }
        let project =
            |index, component: Component| match ChannelProjection::for_channel(space, index) {
                Some(range) => range.project(component),
                None if space.hue_index() == Some(index) => component.hue(),
                None => component.fraction(),
            };
        let channels = [project(0, x), project(1, y), project(2, z), a];
        match space {
            Hsl => Self::Hsl(channels),
            Hwb => Self::Hwb(channels),
            Lab => Self::Lab(channels),
            Lch => Self::Lch(channels),
            Oklab => Self::OkLab(channels),
            Oklch => Self::OkLch(channels),
            _ => Self::Color(space, channels),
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
    let value = match value {
        ColorChannel::Projected(_, source) => source.as_ref(),
        other => other,
    };
    match value {
        ColorChannel::None => Some(ColorComponent::None),
        ColorChannel::Math(nodes) => {
            let calculation = TypedCalculation::new(nodes, remaining)?;
            ColorComponent::from_calc(calculation.build(context, percentages)?).ok()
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
            let rgb = TypedInput::Color(servo_arc::Arc::new(TypedColor::Rgb([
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
        let [l, ColorChannel::Projected(p, c), h, a] = oklch else {
            panic!()
        };
        assert_eq!(*c, Number(0.25));
        assert_eq!(ChannelProjection::Lab.scalar(0.7).1, Number(0.875));
        assert_eq!(
            [l, p.scalar(0.25).1, h, a],
            [Percent(50.), Percent(62.5), Missing, Percent(50.)]
        );
    }

    #[test]
    fn parsed_components_precede_color_resolution() {
        use ColorChannel::{Angle, Math, Number, Percent};
        with_detached_style_context(|ctx| {
            let parse = |text| ParsedColor::parse(text, ctx);
            let Some(ParsedColor::Components(TypedColor::Rgb([r, g, b, a]))) =
                parse("rgb(10% /**/ 127.49999 calc(20 + 10) / .3)")
            else {
                panic!()
            };
            assert_eq!(r, Percent(10.));
            assert_eq!(g, Number(127.49999));
            assert_eq!(a, Percent(30.));
            let Math(nodes) = b else { panic!() };
            assert_eq!(nodes[0], NumericNode::Math(MathOperator::Sum, vec![1, 2]));
            assert!(matches!(&nodes[1], NumericNode::Unit(x) if x.value == 20.));
            assert!(matches!(&nodes[2], NumericNode::Unit(y) if y.value == 10.));
            let Some(ParsedColor::Components(TypedColor::Rgb([r, _, b, _]))) =
                parse("rgb(10% sin(1) 127.49999)")
            else {
                panic!()
            };
            assert_eq!(r, Percent(10.));
            assert_eq!(b, Number(127.49999));
            let Some(ParsedColor::Components(TypedColor::Hsl(hsl))) =
                parse(r"hsl(.123456789t\75 rn 55 none)")
            else {
                panic!()
            };
            let [h, ColorChannel::Projected(p, s), l, a] = hsl else {
                panic!()
            };
            assert_eq!(*s, Number(55.));
            assert_eq!(
                [h, p.scalar(55.).1, l, a],
                [
                    Angle(0.123456789, AngleUnit::Turn),
                    Percent(55.),
                    ColorChannel::None,
                    Percent(100.)
                ]
            );
            assert!(parse("rgb(1%, 2, 3)").is_none());
            assert!(parse("rgb(1 2 3) #aaa").is_none());
            assert!(matches!(
                parse("rgb(from currentColor r g b)"),
                Some(ParsedColor::Value(StyleMapValue::Opaque(_)))
            ));
        });
    }

    #[test]
    fn projection_ranges_depend_on_the_destination_axis() {
        use ChannelProjection::*;
        let axes =
            |space| std::array::from_fn::<_, 4, _>(|i| ChannelProjection::for_channel(space, i));
        let percent = Some(Hundred);
        for space in [ColorSpace::Hsl, ColorSpace::Hwb] {
            assert_eq!(axes(space), [None, percent, percent, None]);
        }
        assert_eq!(axes(ColorSpace::Lab), [percent, Some(Lab), Some(Lab), None]);
        assert_eq!(
            axes(ColorSpace::Oklab),
            [None, Some(OkLab), Some(OkLab), None]
        );
        assert_eq!(axes(ColorSpace::Lch), [percent, Some(Lch), None, None]);
        assert_eq!(axes(ColorSpace::Oklch), [None, Some(OkLch), None, None]);
        assert_eq!(axes(ColorSpace::Srgb), [None; 4]);
        assert_eq!(axes(ColorSpace::DisplayP3), [None; 4]);
    }

    #[test]
    fn parsed_calculations_keep_the_source_dimension_until_projection() {
        with_detached_style_context(|ctx| {
            for (source, unit) in [
                ("hsl(calc(10 + 20) 50% 40% / calc(.1 + .2))", "deg"),
                ("lab(50% calc(5% + 5%) 0)", "percent"),
                ("color(display-p3 calc(.1 + .2) 0 0)", "number"),
                ("color(display-p3 calc(10% + 20%) 0 0)", "percent"),
                ("lch(15 calc(11 + 4) 90)", "number"),
                ("oklab(.5 calc(5% + 5%) 0)", "percent"),
            ] {
                let Some(ParsedColor::Components(color)) = ParsedColor::parse(source, ctx) else {
                    panic!("{source}");
                };
                let channel = match &color {
                    TypedColor::Hsl([h, _, _, _]) => h,
                    TypedColor::Lab([_, a, _, _]) | TypedColor::OkLab([_, a, _, _]) => a,
                    TypedColor::Color(_, [r, _, _, _]) => {
                        assert_eq!(
                            matches!(r, ColorChannel::Projected(ChannelProjection::Fraction, _)),
                            unit == "number"
                        );
                        r
                    },
                    TypedColor::Lch([_, c, _, _]) => c,
                    _ => panic!("{source}"),
                };
                let channel = match channel {
                    ColorChannel::Projected(_, source) => source.as_ref(),
                    other => other,
                };
                let ColorChannel::Math(nodes) = channel else {
                    panic!("{source}")
                };
                let sum = crate::typed_om::sum_value::SumValue::from_nodes(nodes).unwrap();
                assert!(sum.to_double(unit).is_ok(), "{source}");
                let specified = color
                    .specified(ctx, &Cell::new(100))
                    .unwrap_or_else(|| panic!("{source}"));
                let css = Parser::new(source)
                    .parse_entirely(|p| <Color as crate::parser::Parse>::parse(ctx, p))
                    .unwrap();
                assert_eq!(specified.to_css_string(), css.to_css_string(), "{source}");
            }
        });
    }

    #[test]
    fn reified_color_math_matches_css_arithmetic() {
        with_detached_style_context(|ctx| {
            for text in [
                "oklch(.5 calc(2e38) 90)",
                "lch(50 calc(1e-42 / 180 * 255) 90)",
                "lab(50 1e-42% 0)",
                "rgb(calc(100% * 10 / 100) 0 0)",
                "rgb(calc(90% / 3) 0 0)",
                "rgb(calc(5 / 100 * 10) 0 0)",
                "rgb(calc(1e-40 / 1e-40 * 100) 0 0)",
                "rgb(calc(1e8 - 1 + 3 + 3 - 1e8) 0 0)",
                "rgb(calc(1e-40 / 1e-40 + sin(0)) 0 0)",
                "rgb(calc(8.82353% + 0%) 0 0)",
                "rgb(calc(76.2745% + 0%) 0 0)",
                "rgb(calc(1e39% / 1e38) 0 0)",
                "hwb(60 calc(10) 0%)",
                "hwb(60 min(10, 20) 0%)",
                "hsl(90 calc(30 * 2) 50%)",
                "lab(50 calc(90% - 0.25%) 40)",
                "color(srgb 1e40% 0 0)",
                "color(srgb calc(1e40% / 1e38 / 2) 0 0)",
            ] {
                let Some(ParsedColor::Components(parsed)) = ParsedColor::parse(text, ctx) else {
                    panic!("{text}");
                };
                let typed = parsed.specified(ctx, &Cell::new(100)).unwrap();
                let direct = Parser::new(text)
                    .parse_entirely(|p| <Color as crate::parser::Parse>::parse(ctx, p))
                    .unwrap();
                assert_eq!(typed.to_css_string(), direct.to_css_string(), "{text}");
            }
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
            let hsl = TypedInput::Color(servo_arc::Arc::new(TypedColor::Hsl([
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
