/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Typed OM Numeric Declaration.

use crate::parser::{Parse, ParserContext};
use crate::typed_om::numeric::NoCalcNumeric;
use crate::typed_om::{NumericType, NumericValue, ToTyped, TypedValue, UnitValue};
use crate::values::specified::calc::{CalcNode, CalcParseFlags, PercentageContext};
use crate::values::specified::{
    NoCalcAngle, NoCalcLength, NoCalcNumber, NoCalcPercentage, NoCalcTime,
};
use cssparser::{Parser, Token};
use style_traits::{ParseError, StyleParseErrorKind};
use thin_vec::ThinVec;

/// A numeric declaration, with or without a `calc()` expression.
#[derive(Clone, ToTyped)]
pub enum NumericDeclaration {
    /// A numeric value without a `calc()` expression.
    NoCalc(NoCalcNumeric),

    /// A dimension with no corresponding NoCalcNumeric variant.
    Dimension(UnitValue),

    /// A numeric value represented by a `calc()` expression.
    ///
    /// <https://drafts.csswg.org/css-values/#calc-notation>
    Calc(CalcNode),
}

impl ToTyped for UnitValue {
    fn to_typed(&self, dest: &mut ThinVec<TypedValue>) -> Result<(), ()> {
        dest.push(TypedValue::Numeric(NumericValue::Unit(self.clone())));
        Ok(())
    }
}

impl Parse for NumericDeclaration {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-parse>
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        // Step 1.
        let token = input.next()?;

        // Step 2.
        match *token {
            Token::Number { value, .. } => Ok(Self::NoCalc(NoCalcNumeric::Number(
                NoCalcNumber::new(value),
            ))),

            Token::Percentage { unit_value, .. } => Ok(Self::NoCalc(NoCalcNumeric::Percentage(
                NoCalcPercentage::new(unit_value),
            ))),

            Token::Dimension {
                value, ref unit, ..
            } => {
                if let Ok(length) = NoCalcLength::parse_dimension_with_context(context, value, unit)
                {
                    return Ok(Self::NoCalc(NoCalcNumeric::Length(length)));
                }

                if let Ok(angle) = NoCalcAngle::parse_dimension(value, unit) {
                    return Ok(Self::NoCalc(NoCalcNumeric::Angle(angle)));
                }

                if let Ok(time) = NoCalcTime::parse_dimension(value, unit) {
                    return Ok(Self::NoCalc(NoCalcNumeric::Time(time)));
                }

                let numeric_type = NumericType::try_from_unit(unit)
                    .map_err(|()| ParseError::unexpected_token())?;
                if numeric_type.matches_number() || numeric_type.matches_percentage() {
                    return Err(ParseError::unexpected_token());
                }
                Ok(Self::Dimension(UnitValue {
                    numeric_type,
                    value,
                    unit: unit.to_ascii_lowercase().as_str().into(),
                }))
            },

            Token::Function(ref name) => {
                let function = CalcNode::math_function(context, name)?;
                let mut node = CalcNode::parse(
                    context,
                    input,
                    function,
                    CalcParseFlags {
                        typed_om_dimensions: true,
                        ..CalcParseFlags::new(PercentageContext::allowed())
                    },
                )?;

                // CSSNumericValue.parse accepts any consistent numeric type,
                // including products that do not fit a property grammar.
                node.numeric_type()
                    .map_err(|()| ParseError::custom(StyleParseErrorKind::UnspecifiedError))?;
                node.simplify_and_sort();
                Ok(Self::Calc(node))
            },

            _ => Err(ParseError::unexpected_token()),
        }
    }
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::typed_om::ToTyped;

    #[test]
    fn typed_dimensions_stay_in_the_numeric_parser() {
        use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};
        use crate::typed_om::MathValue;
        with_detached_style_context(|context| {
            for (css, unit, value) in [
                ("calc(1kHz + 2Hz)", "hz", 1002.),
                ("calc(2fr * 3)", "fr", 6.),
            ] {
                let parsed = Parser::new(css)
                    .parse_entirely(|p| NumericDeclaration::parse(context, p))
                    .unwrap();
                let Some(NumericValue::Math(MathValue::Sum(sum))) = parsed.to_numeric_value()
                else {
                    panic!("expected a root calculation");
                };
                assert!(
                    matches!(sum.values.as_slice(), [NumericValue::Unit(v)] if v.value == value && v.unit == unit)
                );
            }
            for css in ["calc(2fr / 2fr)", "calc(1kHz / 2Hz)"] {
                assert!(ParsedCssomProperty::parse("opacity", css, false, context).is_none());
            }
        });
    }

    #[test]
    fn numeric_calculations_do_not_require_a_length_context() {
        crate::moli_declaration_block::with_detached_style_context(|context| {
            let parse = |css| {
                Parser::new(css)
                    .parse_entirely(|input| NumericDeclaration::parse(context, input))
                    .ok()?
                    .to_numeric_value()
            };
            for css in [
                "3Hz",
                "2fr",
                "1dpi",
                "calc(96dpi + 1dppx)",
                "calc(1kHz + 2Hz)",
                "calc(2fr * 3)",
                "min(2fr, 1fr)",
                "max(1kHz, 2Hz)",
                "clamp(1Hz, 2Hz, 3Hz)",
                "min(2px * 3px, 4px * 2px)",
                "calc(1 + 2)",
                "calc(1s + 2ms)",
                "calc(1deg + 2rad)",
                "calc(25% + 2px)",
            ] {
                assert!(parse(css).is_some(), "{css}");
            }
            for css in [
                "calc(1fr + 2Hz)",
                "min(2fr, 1Hz)",
                "clamp(1Hz, 2s, 3Hz)",
                "max(1px, 1px * 1px)",
                "1number",
                "1percent",
                "1unknown",
                "calc(1s + 2deg)",
                "calc(2px * 3s + 1%)",
            ] {
                assert!(parse(css).is_none(), "{css}");
            }
        });
    }
}
