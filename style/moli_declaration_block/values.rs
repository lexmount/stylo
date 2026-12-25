//! Owned snapshots for bindings. A declared value can carry a more precise
//! magnitude than the representation used by the cascade.

use super::typed::RetainedInput;
use super::*;
use crate::parser::Parse;
use crate::properties::{LonghandId, SpecifiedUnit};
use crate::typed_om::numeric_declaration::NumericDeclaration;
use crate::typed_om::{NumericValue, StyleItem, StyleItemVisitor, ToTyped, TypedValue, UnitValue};
use cssparser::{Delimiter, Token};
use std::ops::ControlFlow;

/// An independently bindable item, before allocating an object in a JS realm.
pub enum StyleMapValue {
    Typed(TypedValue),
    SpecifiedCalculation(NumericValue),
    Specified(SpecifiedInput),
    TransformComponent(Box<crate::typed_om::TransformComponent>),
    Opaque(OpaqueValue),
}

impl StyleMapValue {
    pub fn from_item(item: &dyn StyleItem) -> Self {
        match item.reify() {
            Some(value) => Self::Typed(value),
            None => Self::Opaque(OpaqueValue::text(item.css_text())),
        }
    }

    /// CSSNumericValue.parse retains an explicit root calc(), unlike a
    /// calculation simplified by a property grammar.
    pub fn parse_numeric(source: &str, context: &ParserContext) -> Option<Self> {
        let mut input = Parser::new(source);
        let initial = input.state();
        let calc =
            matches!(input.next(), Ok(Token::Function(name)) if name.eq_ignore_ascii_case("calc"));
        input.reset(&initial);
        let numeric = input
            .parse_entirely(|p| NumericDeclaration::parse(context, p))
            .ok()?
            .to_numeric_value()?;
        match &numeric {
            NumericValue::Unit(unit) => {
                input.reset(&initial);
                if let Some((exact, _)) = literal(&mut input, unit) {
                    return Some(Self::Specified(SpecifiedInput::Unit(exact)));
                }
            },
            NumericValue::Math(_) if calc => return Some(Self::SpecifiedCalculation(numeric)),
            _ => {},
        }
        Some(Self::Typed(TypedValue::Numeric(numeric)))
    }
}

impl CssomDeclaration<'_> {
    /// Read the sparse unit data in lockstep with the declaration's items.
    pub fn visit_style_values(
        self,
        block: &PropertyDeclarationBlock,
        visit: &mut dyn FnMut(StyleMapValue) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let (declaration, units) = if let Self::Property(decl) = self
            && let Some(id) = decl.id().as_longhand()
        {
            (Some(decl), block.specified_items(id))
        } else {
            (None, &[][..])
        };
        visit_values(declaration, units, |f| self.visit_specified_items(f), visit)
    }
}

impl ParsedCssomProperty {
    // Before an f32 underflow the original magnitude may have failed a
    // range check, or been rejected as a unitless nonzero length.
    fn accepts_nonzero(
        &self,
        source: &str,
        digits: std::ops::Range<usize>,
        value: f64,
        context: &ParserContext,
    ) -> bool {
        let mut probe = source.to_owned();
        probe.replace_range(digits, if value < 0. { "-1e-30" } else { "1e-30" });
        Self::parse_typed_value(self.property.clone(), &probe, context).is_some()
    }

    /// Parse text supplied through Typed OM. CSSOM setters keep using parse()
    /// so that they invalidate any precision from an earlier typed assignment.
    pub fn parse_typed(name: &str, source: &str, context: &ParserContext) -> Option<Self> {
        let id = PropertyId::parse(name, context).ok()?;
        Self::parse_typed_text(id, source, context)
    }

    pub(super) fn parse_typed_text(
        id: PropertyId,
        source: &str,
        context: &ParserContext,
    ) -> Option<Self> {
        if let Some(longhand) = id.longhand_id().filter(|id| is_stroke_coordinate(*id))
            && let Some(unit) = stroke_number(longhand, source, context)
        {
            let mut parsed = if unit.is_calculation() {
                Self::parse_typed_value(id, &format!("calc({source} * 1px)"), context)?
            } else {
                Self::parse_typed_value(id, source, context)?
            };
            parsed.specified_items.push(SpecifiedItem::unit(0, unit));
            return Some(parsed);
        }
        let mut parsed = Self::parse_typed_value(id, source, context)?;
        if parsed.property.specified_item_longhand().is_none()
            || !source.bytes().any(|b| b.is_ascii_digit())
        {
            return Some(parsed);
        }
        let mut input = Parser::new(source);
        let mut units = Vec::new();
        let mut index = 0;
        let status = parsed.visit_specified_items(&mut |item| {
            // Stylo determines the item boundaries and whether the grammar
            // reduces to one literal. Never lift a leaf out of a math tree.
            let result: Result<(), cssparser::ParseError<()>> =
                input.parse_until_after(Delimiter::Comma, |p| {
                    let start = p.state();
                    let scalar = matches!(
                        p.next(),
                        Ok(Token::Number { .. }
                            | Token::Dimension { .. }
                            | Token::Percentage { .. })
                    );
                    p.reset(&start);
                    if scalar
                        && let Some(TypedValue::Numeric(NumericValue::Unit(unit))) = item.reify()
                        && let Some((exact, digits)) = literal(p, &unit)
                    {
                        if unit.value == 0.
                            && exact.value != 0.
                            && !parsed.accepts_nonzero(source, digits, exact.value, context)
                        {
                            return Err(cssparser::ParseError::custom(()));
                        }
                        units.push(SpecifiedItem::unit(index, exact));
                    }
                    while p.next().is_ok() {}
                    Ok(())
                });
            if result.is_err() {
                return ControlFlow::Break(());
            }
            index += 1;
            ControlFlow::Continue(())
        });
        status.continue_value()?;
        parsed.specified_items = units;
        Some(parsed)
    }

    pub fn visit_style_values(
        &self,
        visit: &mut dyn FnMut(StyleMapValue) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        visit_values(
            self.property
                .longhand_id()
                .and_then(|_| self.declarations.declarations.first()),
            &self.specified_items,
            |f| self.visit_specified_items(f),
            visit,
        )
    }
}

fn visit_values(
    declaration: Option<&PropertyDeclaration>,
    units: &[SpecifiedItem],
    walk: impl FnOnce(&mut StyleItemVisitor<'_>) -> ControlFlow<()>,
    visit: &mut dyn FnMut(StyleMapValue) -> ControlFlow<()>,
) -> ControlFlow<()> {
    visit_items(units, walk, |index, item, input| {
        visit(match input {
            Some(input) => input.style_value(),
            None => match declaration {
                Some(
                    decl @ (PropertyDeclaration::ColumnRuleStyle(_)
                    | PropertyDeclaration::ColumnRuleWidth(_)),
                ) => StyleMapValue::Opaque(OpaqueValue::item(decl, index)),
                Some(decl) => item
                    .reify()
                    .map(StyleMapValue::Typed)
                    .unwrap_or_else(|| StyleMapValue::Opaque(OpaqueValue::item(decl, index))),
                None => StyleMapValue::from_item(item),
            },
        })
    })
}

fn visit_items(
    units: &[SpecifiedItem],
    walk: impl FnOnce(&mut StyleItemVisitor<'_>) -> ControlFlow<()>,
    mut visit: impl FnMut(usize, &dyn StyleItem, Option<&RetainedInput>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut units = units.iter().peekable();
    let mut index = 0;
    walk(&mut |item| {
        let input = units.next_if(|unit| unit.index == index);
        visit(index, item, input.map(|it| &it.input))?;
        index += 1;
        ControlFlow::Continue(())
    })
}

impl RetainedInput {
    pub(super) fn style_value(&self) -> StyleMapValue {
        match self {
            Self::Specified(input) => StyleMapValue::Specified(input.clone()),
            Self::BorderImageRepeat(keyword) => StyleMapValue::from_item(keyword),
        }
    }

    fn underflow(&self) -> Option<&SpecifiedUnit> {
        match self {
            Self::Specified(SpecifiedInput::Unit(unit)) if unit.underflows() => Some(unit),
            _ => None,
        }
    }
}

impl SpecifiedItem {
    pub(crate) fn has_underflow(&self) -> bool {
        self.input.underflow().is_some()
    }

    // Only Typed OM's comma-separated list boundaries can split a declaration.
    // Keep Stylo's own CSSOM spelling for every unaffected item.
    pub(crate) fn underflow_css(decl: &PropertyDeclaration, inputs: &[Self]) -> Option<String> {
        if !inputs.iter().any(Self::has_underflow) {
            return None;
        }
        let mut text = String::new();
        visit_items(
            inputs,
            |f| decl.visit_specified_items(f),
            |_, item, input| {
                if !text.is_empty() {
                    text.push_str(", ");
                }
                if let Some(unit) = input.and_then(RetainedInput::underflow)
                    && let Some(suffix) = unit.suffix()
                {
                    let calc = unit.is_calculation()
                        || matches!(
                            item.reify(),
                            Some(TypedValue::Numeric(NumericValue::Math(_)))
                        );
                    if calc {
                        text.push_str("calc(");
                    }
                    cssparser::ToCss::to_css(&unit.value, &mut text).unwrap();
                    text.push_str(suffix);
                    if calc {
                        text.push(')');
                    }
                } else {
                    text.push_str(&item.css_text());
                }
                ControlFlow::Continue(())
            },
        )
        .continue_value()?;
        Some(text)
    }
}

fn stroke_number(id: LonghandId, source: &str, context: &ParserContext) -> Option<SpecifiedUnit> {
    use crate::values::specified::Number;
    let number = Parser::new(source)
        .parse_entirely(|input| {
            if id == LonghandId::StrokeDashoffset {
                Number::parse(context, input)
            } else {
                Number::parse_non_negative(context, input)
            }
        })
        .ok()?;
    let value = if let Some(calc) = number.as_calc() {
        f64::from(calc.as_number()?.get())
    } else {
        let mut input = Parser::new(source);
        input.skip_whitespace();
        let start = input.position();
        input.next().ok()?;
        input.slice_from(start).parse::<f64>().ok()?
    };
    Some(SpecifiedUnit {
        value,
        unit: "number".into(),
        calculation: number.as_calc().is_some(),
    })
}

// cssparser retains a single-precision magnitude. Recover the validated token's
// original spelling only if the target grammar preserved its dimension.
fn literal(
    input: &mut Parser<'_>,
    parsed: &UnitValue,
) -> Option<(SpecifiedUnit, std::ops::Range<usize>)> {
    input.skip_whitespace();
    let start = input.position();
    let token = input.next().ok()?.clone();
    let raw = input.slice_from(start);
    let unit = parsed.css_unit_name();
    let (value, len) = literal_value(&token, raw, unit)?;
    let value = value.clamp(f32::MIN as f64, f32::MAX as f64);
    let start = start.byte_index();
    SpecifiedUnit::needs_precision(value, parsed.value)
        .then(|| (SpecifiedUnit::new(value, unit.into()), start..start + len))
}

/// Recover the double from a validated cssparser token, including escaped units.
pub(super) fn literal_value(token: &Token, raw: &str, unit: &str) -> Option<(f64, usize)> {
    let (number, divisor, integer) = match token {
        Token::Number {
            value, int_value, ..
        } if unit == "number" || *value == 0. => (raw, 1., int_value),
        Token::Percentage { int_value, .. } if matches!(unit, "percent" | "number") => (
            raw.strip_suffix('%')?,
            if unit == "number" { 100. } else { 1. },
            int_value,
        ),
        Token::Dimension {
            unit: suffix,
            int_value,
            ..
        } if suffix.eq_ignore_ascii_case(unit) => {
            // CSS escapes in the dimension can start in the middle of its
            // alphabetic unit. Exponents are part of the numeric token.
            let number = match raw.split_once('\\') {
                Some((prefix, _)) => prefix.trim_end_matches(|c: char| c.is_ascii_alphabetic()),
                None => raw.strip_suffix(suffix.as_ref())?,
            };
            (number, 1., int_value)
        },
        _ => return None,
    };
    // cssparser saturates int_value and loses the sign of zero. All other
    // integers are already exact, even when the token's f32 was rounded.
    let value = match *integer {
        Some(0) if number.starts_with('-') => -0.,
        Some(n) if !matches!(n, i32::MIN | i32::MAX) => f64::from(n),
        _ => number.parse::<f64>().ok()?,
    } / divisor;
    Some((value, number.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_tokens_retain_precision_and_sign() {
        for (raw, unit, expected, len) in [
            ("16777217", "number", 16777217_f64, 8),
            ("-0", "number", -0., 2),
            ("-0%", "percent", -0., 2),
            ("+25%", "number", 0.25, 3),
            ("16777217%", "percent", 16777217., 8),
            (r"16777217p\78", "px", 16777217., 8),
            (r"16777217\px", "px", 16777217., 8),
            (r"2147483648\px", "px", 2147483648., 10),
            (r"1.2345678901\px", "px", 1.2345678901, 12),
            ("-2147483649deg", "deg", -2147483649., 11),
            ("2147483648", "number", 2147483648., 10),
            ("1.2345678901e1", "number", 12.345678901, 14),
        ] {
            let mut input = Parser::new(raw);
            let (value, digits) = literal_value(input.next().unwrap(), raw, unit).unwrap();
            assert_eq!(
                (value.to_bits(), digits),
                (expected.to_bits(), len),
                "{raw}"
            );
        }
    }

    #[test]
    fn exact_tokens_belong_only_to_reified_scalar_items() {
        with_detached_style_context(|context| {
            let text = r"auto, 2.111111111111111px auto, 2.3px 5px, max(1px, 1%), .354e1p\78, 2.2%";
            let parsed =
                ParsedCssomProperty::parse_typed("background-size", text, context).unwrap();
            let exact = |i, n, u: &str| SpecifiedItem::unit(i, SpecifiedUnit::new(n, u.into()));
            let expected = [
                exact(1, 2.111111111111111, "px"),
                exact(4, 3.54, "px"),
                exact(5, 2.2, "percent"),
            ];
            assert_eq!(parsed.specified_items, expected);
            let written = ParsedCssomProperty::from_typed(
                "background-size",
                &[TypedInput::Text(text.into())],
                false,
                None,
                context,
            )
            .unwrap();
            assert_eq!(written.specified_items, expected);
            let plain =
                ParsedCssomProperty::parse("background-size", text, false, context).unwrap();
            assert!(plain.specified_items.is_empty());
            let opacity = ParsedCssomProperty::parse_typed("opacity", "0.025%", context).unwrap();
            assert_eq!(opacity.specified_items, [exact(0, 0.00025, "number")]);
        });
    }

    #[test]
    fn preserving_doubles_respects_ranges_and_the_sign_of_zero() {
        with_detached_style_context(|context| {
            let parse =
                |property, value| ParsedCssomProperty::parse_typed(property, value, context);
            let opacity = parse("opacity", "3.1%").unwrap();
            assert_eq!(opacity.specified_items[0].as_unit().value, 0.031);
            let order = parse("order", "-0").unwrap();
            assert!(order.specified_items[0].as_unit().value.is_sign_negative());
            assert!(parse("width", "1e-50").is_none());
            assert!(parse("width", "-1e-50px").is_none());
            assert!(parse("background-size", "10px, -1e-50px").is_none());
            let margin = parse("margin-left", "-1e-50px").unwrap();
            assert_eq!(margin.specified_items[0].as_unit().value, -1e-50);
        });
    }

    #[test]
    fn numeric_parsing_uses_the_native_grammar_with_the_original_precision() {
        with_detached_style_context(|context| {
            for (text, expected, unit) in [
                ("1.23456789012345em", 1.23456789012345, "em"),
                (r".354e1p\78", 3.54, "px"),
                (r"1.234e-1\65 m", 0.1234, "em"),
                ("  /* comment */ 1.00000001% ", 1.00000001, "percent"),
                ("-0.0000023456789", -0.0000023456789, "number"),
            ] {
                let Some(StyleMapValue::Specified(SpecifiedInput::Unit(actual))) =
                    StyleMapValue::parse_numeric(text, context)
                else {
                    panic!("missing retained unit for {text}");
                };
                assert_eq!(actual.value, expected);
                assert_eq!(actual.unit, unit);
            }
            assert!(matches!(
                StyleMapValue::parse_numeric("calc(3px)", context),
                Some(StyleMapValue::SpecifiedCalculation(_))
            ));
            assert!(StyleMapValue::parse_numeric("1.23px 2px", context).is_none());
        });
    }
}
