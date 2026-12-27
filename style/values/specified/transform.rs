/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Specified types for CSS values that are related to transformations.

use crate::Zero;
use crate::derives::*;
use crate::parser::{Parse, ParserContext};
use crate::values::computed::{Context, LengthPercentage as ComputedLengthPercentage};
use crate::values::computed::{Percentage as ComputedPercentage, ToComputedValue};
use crate::values::generics::transform as generic;
use crate::values::generics::transform::{Matrix, Matrix3D, ToFloat};
use crate::values::specified::percentage::NoCalcPercentage;
use crate::values::specified::position::{
    HorizontalPositionKeyword, Side, VerticalPositionKeyword,
};
use crate::values::specified::{
    self, AllowQuirks, Angle, Integer, Length, LengthPercentage, Number, NumberOrPercentage,
};
use cssparser::{Parser, match_ignore_ascii_case};
use style_traits::{ParseError, StyleParseErrorKind};

pub use crate::values::generics::transform::TransformStyle;

/// A single operation in a specified CSS `transform`
pub type TransformOperation =
    generic::TransformOperation<Angle, Number, Length, Integer, LengthPercentage>;

/// A specified CSS `transform`
pub type Transform = generic::Transform<TransformOperation>;

/// The specified value of a CSS `<transform-origin>`.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, SpecifiedValueInfo, ToCss, ToShmem, ToTyped)]
// A position with an optional depth has no scalar representation.
#[typed(skip_derive_fields)]
pub struct TransformOrigin {
    /// The horizontal origin.
    pub horizontal: OriginComponent<HorizontalPositionKeyword>,
    /// The vertical origin.
    pub vertical: OriginComponent<VerticalPositionKeyword>,
    /// The depth, if specified.
    #[css(skip_if = "Option::is_none")]
    pub depth: Option<Length>,
}

#[cfg(feature = "gecko")]
fn all_transform_boxes_are_enabled(_context: &ParserContext) -> bool {
    true
}

#[cfg(feature = "servo")]
fn all_transform_boxes_are_enabled(_context: &ParserContext) -> bool {
    false
}

/// The specified value of `transform-box`.
/// https://drafts.csswg.org/css-transforms-1/#transform-box
// Note: Once we ship everything, we can drop this and just use single_keyword for tranform-box.
#[allow(missing_docs)]
#[derive(
    Animate,
    Clone,
    ComputeSquaredDistance,
    Copy,
    Debug,
    Deserialize,
    MallocSizeOf,
    Parse,
    PartialEq,
    Serialize,
    SpecifiedValueInfo,
    ToAnimatedValue,
    ToComputedValue,
    ToCss,
    ToResolvedValue,
    ToShmem,
    ToTyped,
)]
#[repr(u8)]
pub enum TransformBox {
    #[parse(condition = "all_transform_boxes_are_enabled")]
    ContentBox,
    BorderBox,
    FillBox,
    #[parse(condition = "all_transform_boxes_are_enabled")]
    StrokeBox,
    ViewBox,
}

impl TransformOrigin {
    /// Construct a specified transform origin.
    pub fn new(
        horizontal: OriginComponent<HorizontalPositionKeyword>,
        vertical: OriginComponent<VerticalPositionKeyword>,
        depth: Option<Length>,
    ) -> Self {
        Self {
            horizontal,
            vertical,
            depth,
        }
    }

    /// Returns the initial specified value for `transform-origin`.
    #[inline]
    pub fn initial_value() -> Self {
        Self::new(
            OriginComponent::Length(LengthPercentage::Percentage(NoCalcPercentage::new(0.5))),
            OriginComponent::Length(LengthPercentage::Percentage(NoCalcPercentage::new(0.5))),
            None,
        )
    }

    /// Returns the `0 0` value.
    pub fn zero_zero() -> Self {
        Self::new(
            OriginComponent::Length(LengthPercentage::zero()),
            OriginComponent::Length(LengthPercentage::zero()),
            None,
        )
    }
}

/// Whether to allow unitless values for perspective in prefixed transform properties.
///
/// See: https://github.com/whatwg/compat/issues/100
#[allow(missing_docs)]
pub enum AllowUnitlessPerspective {
    No,
    Yes,
}

// The CSS property retains specified numbers for the cascade. DOMMatrix
// resolves its numbers immediately and preserves double-precision literals.
type ParsedTransform<N> =
    generic::Transform<generic::TransformOperation<Angle, N, Length, Integer, LengthPercentage>>;

trait TransformNumber: Clone + PartialEq {
    const ALLOW_SPACE: bool;

    fn component(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError>;
    fn scale(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError>;
}

impl TransformNumber for Number {
    const ALLOW_SPACE: bool = false;

    #[inline]
    fn component(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        Self::parse(context, input)
    }

    #[inline]
    fn scale(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        // TODO(Bug 2038213) - Preserve percentages in calcs until serialization.
        NumberOrPercentage::parse(context, input)?
            .to_number()
            .ok_or_else(|| ParseError::custom(StyleParseErrorKind::UnspecifiedError))
    }
}

#[cfg(feature = "servo")]
impl TransformNumber for f64 {
    const ALLOW_SPACE: bool = true;

    fn component(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        parse_dom_number(context, input, Number::component)
    }

    fn scale(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        parse_dom_number(context, input, Number::scale)
    }
}

#[cfg(feature = "servo")]
fn parse_dom_number(
    context: &ParserContext,
    input: &mut Parser,
    parse: impl FnOnce(&ParserContext, &mut Parser) -> Result<Number, ParseError>,
) -> Result<f64, ParseError> {
    input.skip_whitespace();
    let start = input.position();
    let value = parse(context, input)?;
    // cssparser's number token carries an f32. Only literal numbers have a
    // higher precision spelling. Resolve functions and percentages normally.
    crate::moli_numeric::parse_number(input.slice_from(start))
        .or_else(|| value.resolve().map(f64::from))
        .ok_or_else(|| ParseError::custom(StyleParseErrorKind::UnspecifiedError))
}

impl Transform {
    /// Parse the transform property value, allowing unitless perspective values.
    ///
    /// This is used for `-webkit-transform` which allows unitless values for perspective.
    #[inline]
    pub(crate) fn parse_legacy(
        context: &ParserContext,
        input: &mut Parser,
    ) -> Result<Self, ParseError> {
        Self::parse_internal(context, input, AllowUnitlessPerspective::Yes)
    }

    /// Parse DOMMatrix input using the transform grammar with double-precision
    /// numbers and support for whitespace-separated function arguments.
    #[cfg(feature = "servo")]
    pub fn parse_for_dom_matrix(
        context: &ParserContext,
        input: &mut Parser,
    ) -> Result<ParsedTransform<f64>, ParseError> {
        Self::parse_internal(context, input, AllowUnitlessPerspective::No)
    }

    /// Internal parse function for deciding if we wish to accept prefixed values or not
    ///
    /// `transform` allows unitless zero angles as an exception, see:
    /// https://github.com/w3c/csswg-drafts/issues/1162
    fn parse_internal<N: TransformNumber>(
        context: &ParserContext,
        input: &mut Parser,
        allow_unitless_perspective: AllowUnitlessPerspective,
    ) -> Result<ParsedTransform<N>, ParseError> {
        use style_traits::{Separator, Space};

        if input
            .try_parse(|input| input.expect_ident_matching("none"))
            .is_ok()
        {
            return Ok(generic::Transform::none());
        }

        Ok(generic::Transform(
            Space::parse(input, |input| {
                let function = input.expect_function()?.clone();
                input.parse_nested_block(|input| {
                    // Select one separator per function. CSS properties always
                    // require a comma. Never accept adjacent or mixed arguments.
                    let mut use_comma = None;
                    let mut separator = |input: &mut Parser| -> Result<(), ParseError> {
                        if !N::ALLOW_SPACE || use_comma == Some(true) {
                            return Ok(input.expect_comma()?);
                        }
                        if use_comma.is_none() && input.try_parse(|p| p.expect_comma()).is_ok() {
                            use_comma = Some(true);
                            return Ok(());
                        }
                        use_comma = Some(false);
                        match input.next_including_whitespace_and_comments()? {
                            cssparser::Token::WhiteSpace(_) | cssparser::Token::Comment(_) => Ok(()),
                            _ => Err(ParseError::unexpected_token()),
                        }
                    };
                    let result = match_ignore_ascii_case! { &function,
                        "matrix" => {
                            let a = N::component(context, input)?;
                            separator(input)?;
                            let b = N::component(context, input)?;
                            separator(input)?;
                            let c = N::component(context, input)?;
                            separator(input)?;
                            let d = N::component(context, input)?;
                            separator(input)?;
                            // Standard matrix parsing.
                            let e = N::component(context, input)?;
                            separator(input)?;
                            let f = N::component(context, input)?;
                            Ok(generic::TransformOperation::Matrix(Matrix { a, b, c, d, e, f }))
                        },
                        "matrix3d" => {
                            let m11 = N::component(context, input)?;
                            separator(input)?;
                            let m12 = N::component(context, input)?;
                            separator(input)?;
                            let m13 = N::component(context, input)?;
                            separator(input)?;
                            let m14 = N::component(context, input)?;
                            separator(input)?;
                            let m21 = N::component(context, input)?;
                            separator(input)?;
                            let m22 = N::component(context, input)?;
                            separator(input)?;
                            let m23 = N::component(context, input)?;
                            separator(input)?;
                            let m24 = N::component(context, input)?;
                            separator(input)?;
                            let m31 = N::component(context, input)?;
                            separator(input)?;
                            let m32 = N::component(context, input)?;
                            separator(input)?;
                            let m33 = N::component(context, input)?;
                            separator(input)?;
                            let m34 = N::component(context, input)?;
                            separator(input)?;
                            // Standard matrix3d parsing.
                            let m41 = N::component(context, input)?;
                            separator(input)?;
                            let m42 = N::component(context, input)?;
                            separator(input)?;
                            let m43 = N::component(context, input)?;
                            separator(input)?;
                            let m44 = N::component(context, input)?;
                            Ok(generic::TransformOperation::Matrix3D(Matrix3D {
                                m11, m12, m13, m14,
                                m21, m22, m23, m24,
                                m31, m32, m33, m34,
                                m41, m42, m43, m44,
                            }))
                        },
                        "translate" => {
                            let sx = specified::LengthPercentage::parse(context, input)?;
                            if !input.is_exhausted() {
                                separator(input)?;
                                let sy = specified::LengthPercentage::parse(context, input)?;
                                Ok(generic::TransformOperation::Translate(sx, sy))
                            } else {
                                Ok(generic::TransformOperation::Translate(sx, Zero::zero()))
                            }
                        },
                        "translatex" => {
                            let tx = specified::LengthPercentage::parse(context, input)?;
                            Ok(generic::TransformOperation::TranslateX(tx))
                        },
                        "translatey" => {
                            let ty = specified::LengthPercentage::parse(context, input)?;
                            Ok(generic::TransformOperation::TranslateY(ty))
                        },
                        "translatez" => {
                            let tz = specified::Length::parse(context, input)?;
                            Ok(generic::TransformOperation::TranslateZ(tz))
                        },
                        "translate3d" => {
                            let tx = specified::LengthPercentage::parse(context, input)?;
                            separator(input)?;
                            let ty = specified::LengthPercentage::parse(context, input)?;
                            separator(input)?;
                            let tz = specified::Length::parse(context, input)?;
                            Ok(generic::TransformOperation::Translate3D(tx, ty, tz))
                        },

                        "scale" => {
                            let sx = N::scale(context, input)?;
                            if !input.is_exhausted() {
                                separator(input)?;
                                let sy = N::scale(context, input)?;
                                Ok(generic::TransformOperation::Scale(sx, sy))
                            } else {
                                Ok(generic::TransformOperation::Scale(sx.clone(), sx))
                            }
                        },
                        "scalex" => {
                            let sx = N::scale(context, input)?;
                            Ok(generic::TransformOperation::ScaleX(sx))
                        },
                        "scaley" => {
                            let sy = N::scale(context, input)?;
                            Ok(generic::TransformOperation::ScaleY(sy))
                        },
                        "scalez" => {
                            let sz = N::scale(context, input)?;
                            Ok(generic::TransformOperation::ScaleZ(sz))
                        },
                        "scale3d" => {
                            let sx = N::scale(context, input)?;
                            separator(input)?;
                            let sy = N::scale(context, input)?;
                            separator(input)?;
                            let sz = N::scale(context, input)?;
                            Ok(generic::TransformOperation::Scale3D(sx, sy, sz))
                        },
                        "rotate" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::Rotate(theta))
                        },
                        "rotatex" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::RotateX(theta))
                        },
                        "rotatey" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::RotateY(theta))
                        },
                        "rotatez" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::RotateZ(theta))
                        },
                        "rotate3d" => {
                            let ax = N::component(context, input)?;
                            separator(input)?;
                            let ay = N::component(context, input)?;
                            separator(input)?;
                            let az = N::component(context, input)?;
                            separator(input)?;
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            // TODO(gw): Check that the axis can be normalized.
                            Ok(generic::TransformOperation::Rotate3D(ax, ay, az, theta))
                        },
                        "skew" => {
                            let ax = specified::Angle::parse_with_unitless(context, input)?;
                            if !input.is_exhausted() {
                                separator(input)?;
                                let ay = specified::Angle::parse_with_unitless(context, input)?;
                                Ok(generic::TransformOperation::Skew(ax, ay))
                            } else {
                                Ok(generic::TransformOperation::Skew(ax, Zero::zero()))
                            }
                        },
                        "skewx" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::SkewX(theta))
                        },
                        "skewy" => {
                            let theta = specified::Angle::parse_with_unitless(context, input)?;
                            Ok(generic::TransformOperation::SkewY(theta))
                        },
                        "perspective" => {
                            let p = match input.try_parse(|input| {
                                if matches!(allow_unitless_perspective, AllowUnitlessPerspective::Yes) {
                                    specified::Length::parse_non_negative_quirky(context, input, AllowQuirks::Always)
                                } else {
                                    specified::Length::parse_non_negative(context, input)
                                }
                            }) {
                                Ok(p) => generic::PerspectiveFunction::Length(p),
                                Err(..) => {
                                    input.expect_ident_matching("none")?;
                                    generic::PerspectiveFunction::None
                                }
                            };
                            Ok(generic::TransformOperation::Perspective(p))
                        },
                        _ => Err(()),
                    };
                    result.map_err(|()| {
                        ParseError::custom(StyleParseErrorKind::UnexpectedFunction)
                    })
                })
            })?
            .into(),
        ))
    }
}

impl Parse for Transform {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        Transform::parse_internal(context, input, AllowUnitlessPerspective::No)
    }
}

/// The specified value of a component of a CSS `<transform-origin>`.
#[derive(Clone, Debug, MallocSizeOf, Parse, PartialEq, SpecifiedValueInfo, ToCss, ToShmem)]
pub enum OriginComponent<S> {
    /// `center`
    Center,
    /// `<length-percentage>`
    Length(LengthPercentage),
    /// `<side>`
    Side(S),
}

impl Parse for TransformOrigin {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let parse_depth = |input: &mut Parser| input.try_parse(|i| Length::parse(context, i)).ok();
        match input.try_parse(|i| OriginComponent::parse(context, i)) {
            Ok(x_origin @ OriginComponent::Center) => {
                if let Ok(y_origin) = input.try_parse(|i| OriginComponent::parse(context, i)) {
                    let depth = parse_depth(input);
                    return Ok(Self::new(x_origin, y_origin, depth));
                }
                let y_origin = OriginComponent::Center;
                if let Ok(x_keyword) = input.try_parse(HorizontalPositionKeyword::parse) {
                    let x_origin = OriginComponent::Side(x_keyword);
                    let depth = parse_depth(input);
                    return Ok(Self::new(x_origin, y_origin, depth));
                }
                return Ok(Self::new(x_origin, y_origin, None));
            },
            Ok(x_origin) => {
                if let Ok(y_origin) = input.try_parse(|i| OriginComponent::parse(context, i)) {
                    let depth = parse_depth(input);
                    return Ok(Self::new(x_origin, y_origin, depth));
                }
                let y_origin = OriginComponent::Center;
                return Ok(Self::new(x_origin, y_origin, None));
            },
            Err(_) => {},
        }
        let y_keyword = VerticalPositionKeyword::parse(input)?;
        let y_origin = OriginComponent::Side(y_keyword);
        if let Ok(x_keyword) = input.try_parse(HorizontalPositionKeyword::parse) {
            let x_origin = OriginComponent::Side(x_keyword);
            let depth = parse_depth(input);
            return Ok(Self::new(x_origin, y_origin, depth));
        }
        if input
            .try_parse(|i| i.expect_ident_matching("center"))
            .is_ok()
        {
            let x_origin = OriginComponent::Center;
            let depth = parse_depth(input);
            return Ok(Self::new(x_origin, y_origin, depth));
        }
        let x_origin = OriginComponent::Center;
        Ok(Self::new(x_origin, y_origin, None))
    }
}

impl ToComputedValue for TransformOrigin {
    type ComputedValue = crate::values::computed::TransformOrigin;

    fn to_computed_value(&self, context: &Context) -> Self::ComputedValue {
        Self::ComputedValue::new(
            self.horizontal.to_computed_value(context),
            self.vertical.to_computed_value(context),
            self.depth
                .as_ref()
                .map_or_else(crate::values::computed::Length::zero, |depth| {
                    depth.to_computed_value(context)
                }),
        )
    }

    fn from_computed_value(computed: &Self::ComputedValue) -> Self {
        Self::new(
            OriginComponent::from_computed_value(&computed.horizontal),
            OriginComponent::from_computed_value(&computed.vertical),
            (!computed.depth.is_zero()).then(|| Length::from_computed_value(&computed.depth)),
        )
    }
}

impl<S> ToComputedValue for OriginComponent<S>
where
    S: Side,
{
    type ComputedValue = ComputedLengthPercentage;

    fn to_computed_value(&self, context: &Context) -> Self::ComputedValue {
        match *self {
            OriginComponent::Center => {
                ComputedLengthPercentage::new_percent(ComputedPercentage(0.5))
            },
            OriginComponent::Length(ref length) => length.to_computed_value(context),
            OriginComponent::Side(ref keyword) => {
                let p = ComputedPercentage(if keyword.is_start() { 0. } else { 1. });
                ComputedLengthPercentage::new_percent(p)
            },
        }
    }

    fn from_computed_value(computed: &Self::ComputedValue) -> Self {
        OriginComponent::Length(ToComputedValue::from_computed_value(computed))
    }
}

impl<S> OriginComponent<S> {
    /// `0%`
    pub fn zero() -> Self {
        OriginComponent::Length(LengthPercentage::Percentage(NoCalcPercentage::new(0.)))
    }
}

/// A specified CSS `rotate`
pub type Rotate = generic::Rotate<Number, Angle>;

impl Parse for Rotate {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
            return Ok(generic::Rotate::None);
        }

        // Parse <angle> or [ x | y | z | <number>{3} ] && <angle>.
        //
        // The rotate axis and angle could be in any order, so we parse angle twice to cover
        // two cases. i.e. `<number>{3} <angle>` or `<angle> <number>{3}`
        let angle = input
            .try_parse(|i| specified::Angle::parse(context, i))
            .ok();
        let axis = input
            .try_parse(|i| {
                Ok(try_match_ident_ignore_ascii_case! { i,
                    "x" => (Number::new(1.), Number::new(0.), Number::new(0.)),
                    "y" => (Number::new(0.), Number::new(1.), Number::new(0.)),
                    "z" => (Number::new(0.), Number::new(0.), Number::new(1.)),
                })
            })
            .or_else(|_: ParseError| -> Result<_, ParseError> {
                input.try_parse(|i| {
                    Ok((
                        Number::parse(context, i)?,
                        Number::parse(context, i)?,
                        Number::parse(context, i)?,
                    ))
                })
            })
            .ok();
        let angle = match angle {
            Some(a) => a,
            None => specified::Angle::parse(context, input)?,
        };

        Ok(match axis {
            Some((x, y, z)) => generic::Rotate::Rotate3D(x, y, z, angle),
            None => generic::Rotate::Rotate(angle),
        })
    }
}

/// A specified CSS `translate`
pub type Translate = generic::Translate<LengthPercentage, Length>;

impl Parse for Translate {
    #[cfg(feature = "moli")]
    fn from_typed_numeric(input: crate::moli_declaration_block::NumericInput) -> Option<Self> {
        Some(Self::Translate(
            input.get()?,
            crate::Zero::zero(),
            crate::Zero::zero(),
        ))
    }

    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
            return Ok(generic::Translate::None);
        }

        let tx = specified::LengthPercentage::parse(context, input)?;
        if let Ok(ty) = input.try_parse(|i| specified::LengthPercentage::parse(context, i)) {
            if let Ok(tz) = input.try_parse(|i| specified::Length::parse(context, i)) {
                // 'translate: <length-percentage> <length-percentage> <length>'
                return Ok(generic::Translate::Translate(tx, ty, tz));
            }

            // translate: <length-percentage> <length-percentage>'
            return Ok(generic::Translate::Translate(
                tx,
                ty,
                specified::Length::zero(),
            ));
        }

        // 'translate: <length-percentage> '
        Ok(generic::Translate::Translate(
            tx,
            specified::LengthPercentage::zero(),
            specified::Length::zero(),
        ))
    }
}

/// An individual value that can appear in a CSS `scale`.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, SpecifiedValueInfo, ToCss, ToShmem, ToTyped)]
pub struct ScaleFactor(NumberOrPercentage);

impl ScaleFactor {
    fn one() -> Self {
        ScaleFactor(NumberOrPercentage::Number(Number::new(1.0)))
    }
}

impl Parse for ScaleFactor {
    /// Scale accepts <number> | <percentage>, so we parse it as NumberOrPercentage,
    /// and then convert into an Number if it's a non-calc Percentage.
    /// https://github.com/w3c/csswg-drafts/pull/4396
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        Ok(ScaleFactor(
            NumberOrPercentage::parse(context, input)?.into_simplified_number(),
        ))
    }
}

impl ToComputedValue for ScaleFactor {
    type ComputedValue = <Number as ToComputedValue>::ComputedValue;

    fn to_computed_value(&self, context: &Context) -> Self::ComputedValue {
        self.0.to_computed_value(context).value()
    }

    fn from_computed_value(computed: &Self::ComputedValue) -> Self {
        ScaleFactor(NumberOrPercentage::Number(Number::from_computed_value(
            computed,
        )))
    }
}

impl ToFloat for ScaleFactor {
    fn to_f32(&self) -> Result<f32, ()> {
        match &self.0 {
            NumberOrPercentage::Number(n) => n.resolve().ok_or(()),
            NumberOrPercentage::Percentage(p) => p.resolve().ok_or(()),
        }
    }

    fn to_f64(&self) -> Result<f64, ()> {
        self.to_f32().map(|v| v as f64)
    }
}

/// A specified CSS `scale`
pub type Scale = generic::Scale<ScaleFactor>;

impl Parse for Scale {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
            return Ok(generic::Scale::None);
        }

        let sx = ScaleFactor::parse(context, input)?;
        if let Ok(sy) = input.try_parse(|i| ScaleFactor::parse(context, i)) {
            if let Ok(sz) = input.try_parse(|i| ScaleFactor::parse(context, i)) {
                return Ok(generic::Scale::Scale(sx, sy, sz));
            }
            return Ok(generic::Scale::Scale(sx, sy, ScaleFactor::one()));
        }
        Ok(generic::Scale::Scale(sx.clone(), sx, ScaleFactor::one()))
    }
}

#[cfg(all(test, feature = "servo"))]
mod dom_matrix_tests {
    use super::*;
    use crate::moli_declaration_block::with_detached_style_context;
    use crate::values::generics::transform::ToMatrix;

    #[test]
    fn dom_numbers_and_separators_are_local_to_the_matrix_parser() {
        with_detached_style_context(|context| {
            let parse = |css: &str| {
                Parser::new(css).parse_entirely(|p| Transform::parse_for_dom_matrix(context, p))
            };
            for css in [
                "matrix(1.0000000001 0 0 1 0 0)",
                "scale(1.0000000001 50%)",
                "scale(1.0000000001/**/calc(1 + 1))",
            ] {
                let transform = parse(css).unwrap();
                assert_eq!(transform.0[0].to_3d_matrix(None).unwrap().m11, 1.0000000001);
                assert!(
                    Parser::new(css)
                        .parse_entirely(|p| Transform::parse(context, p))
                        .is_err()
                );
            }
            let rotation = parse("rotate3d(1e39, 0, 0, 90deg)").unwrap();
            // Normalizing the axis and evaluating the rotation can round a
            // quarter turn one ULP above 1.0 on Windows.
            let m23 = rotation.0[0].to_3d_matrix(None).unwrap().m23;
            assert!((m23 - 1.0).abs() <= f64::EPSILON, "m23 = {m23}");
            let clamped = parse("scale(1e999)").unwrap();
            assert_eq!(
                clamped.0[0].to_3d_matrix(None).unwrap().m11,
                f64::from(f32::MAX)
            );
            for css in [
                "scale(1,)",
                "scale(1+2)",
                "matrix(1 0 0,1 0 0)",
                "translate3d(1px, 2px 3px)",
                "rotate3d(1 0 0, 1deg)",
            ] {
                assert!(parse(css).is_err(), "{css}");
            }
        });
    }
}
