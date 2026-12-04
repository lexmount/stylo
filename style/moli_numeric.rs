//! Moli-facing numeric value parsing and used-value resolution.
//!
//! This module deliberately keeps the CSS grammar and value type interaction in
//! Stylo while accepting the small set of runtime facts that Moli can
//! provide without a full layout engine.

use std::borrow::Cow;
use std::sync::Once;

use cssparser::{Parser, Token};
use style_traits::ParsingMode;

use crate::{
    context::QuirksMode,
    custom_properties::AttrTaint,
    parser::ParserContext,
    stylesheets::{CssRuleType, Namespaces, Origin, UrlExtraData},
    typed_om::NumericBaseType,
    values::{
        computed::CSSPixelLength,
        generics::{Optional, calc::CalcUnits},
        specified::{
            NoCalcLength, NoCalcNumber, TreeCountingFunction as StyloTreeCountingFunction,
            calc::{CalcNode, CalcParseFlags, CalcPercentageLeaf, Leaf as CalcLeaf},
            length::LengthUnit,
        },
    },
};

#[derive(Clone, Copy)]
pub enum UnitlessLength {
    Any,
    ZeroOnly,
}

#[derive(Clone, Copy)]
pub enum UnitlessAngle {
    Degrees,
    ZeroOnly,
}

#[derive(Clone, Copy)]
pub struct ContainerQueryLengthContext {
    pub width_px: f64,
    pub height_px: f64,
    pub inline_size_px: f64,
    pub block_size_px: f64,
}

impl ContainerQueryLengthContext {
    pub fn from_inline_size(width_px: f64) -> Self {
        Self {
            width_px,
            height_px: width_px,
            inline_size_px: width_px,
            block_size_px: width_px,
        }
    }
}

#[derive(Clone, Copy)]
pub enum CssNumericKind {
    Number,
    Percentage,
    Time,
    PxLength(UnitlessLength),
    LengthPercentage {
        basis: f64,
        unitless: UnitlessLength,
    },
    Angle(UnitlessAngle),
}

#[derive(Clone, Copy, Default)]
pub struct CssNumericContext {
    pub container_lengths: Option<ContainerQueryLengthContext>,
    pub font_size_px: Option<f64>,
    pub root_font_size_px: Option<f64>,
    pub line_height_px: Option<f64>,
    pub viewport_width_px: Option<f64>,
    pub viewport_height_px: Option<f64>,
    pub sibling_index: Option<f64>,
    pub sibling_count: Option<f64>,
}

impl CssNumericContext {
    pub fn supports_probe() -> Self {
        Self {
            container_lengths: Some(ContainerQueryLengthContext::from_inline_size(100.0)),
            font_size_px: Some(16.0),
            root_font_size_px: Some(16.0),
            line_height_px: Some(16.0),
            viewport_width_px: Some(100.0),
            viewport_height_px: Some(100.0),
            sibling_index: Some(1.0),
            sibling_count: Some(1.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssNumericValue {
    Number(f64),
    Percentage(f64),
    TimeSeconds(f64),
    PxLength(f64),
    AngleDegrees(f64),
}

impl CssNumericValue {
    pub fn number(self) -> Option<f64> {
        match self {
            Self::Number(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }

    pub fn time_seconds(self) -> Option<f64> {
        match self {
            Self::TimeSeconds(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }

    pub fn percentage(self) -> Option<f64> {
        match self {
            Self::Percentage(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }

    pub fn px_length(self) -> Option<f64> {
        match self {
            Self::PxLength(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }

    pub fn angle_degrees(self) -> Option<f64> {
        match self {
            Self::AngleDegrees(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
}

pub fn parse_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let value = trimmed.parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

pub fn parse_px_length(raw: &str, unitless: UnitlessLength) -> Option<f64> {
    resolve_css_numeric(
        raw,
        CssNumericKind::PxLength(unitless),
        CssNumericContext::default(),
    )?
    .px_length()
}

pub fn resolve_length_percentage(raw: &str, basis: f64, unitless: UnitlessLength) -> Option<f64> {
    resolve_css_numeric(
        raw,
        CssNumericKind::LengthPercentage { basis, unitless },
        CssNumericContext::default(),
    )?
    .px_length()
}

pub fn parse_angle_degrees(raw: &str, unitless: UnitlessAngle) -> Option<f64> {
    resolve_css_numeric(
        raw,
        CssNumericKind::Angle(unitless),
        CssNumericContext::default(),
    )?
    .angle_degrees()
}

pub fn resolve_time_seconds(
    raw: &str,
    container_lengths: Option<ContainerQueryLengthContext>,
) -> Option<f64> {
    resolve_css_numeric(
        raw,
        CssNumericKind::Time,
        CssNumericContext {
            container_lengths,
            ..CssNumericContext::default()
        },
    )?
    .time_seconds()
}

pub fn resolve_css_number(
    raw: &str,
    container_lengths: Option<ContainerQueryLengthContext>,
) -> Option<f64> {
    resolve_css_numeric(
        raw,
        CssNumericKind::Number,
        CssNumericContext {
            container_lengths,
            ..CssNumericContext::default()
        },
    )?
    .number()
}

pub fn resolve_css_numeric(
    raw: &str,
    kind: CssNumericKind,
    context: CssNumericContext,
) -> Option<CssNumericValue> {
    let units = match kind {
        CssNumericKind::Number => CalcUnits::ALL,
        CssNumericKind::Percentage => CalcUnits::PERCENTAGE,
        CssNumericKind::Time => CalcUnits::TIME,
        CssNumericKind::PxLength(_) => CalcUnits::LENGTH,
        CssNumericKind::LengthPercentage { .. } => CalcUnits::LENGTH_PERCENTAGE,
        CssNumericKind::Angle(_) => CalcUnits::ANGLE,
    };
    let value = parse_stylo_numeric_node(raw, units).and_then(|node| {
        node.resolve_map(|leaf| resolve_calc_leaf(leaf, kind, context))
            .ok()
    });
    let value = match (kind, value) {
        (CssNumericKind::Number, Some(CalcLeaf::Number(value))) => {
            Some(CssNumericValue::Number(f64::from(value.get())))
        },
        (CssNumericKind::Percentage, Some(CalcLeaf::Percentage(value))) => {
            Some(CssNumericValue::Percentage(f64::from(value.get()) * 100.0))
        },
        (CssNumericKind::Time, Some(CalcLeaf::Time(value))) => {
            Some(CssNumericValue::TimeSeconds(f64::from(value.seconds())))
        },
        (CssNumericKind::PxLength(_), Some(CalcLeaf::Length(value))) => Some(
            CssNumericValue::PxLength(f64::from(value.to_px_if_absolute()?)),
        ),
        (CssNumericKind::LengthPercentage { .. }, Some(CalcLeaf::Length(value))) => {
            // Contextual lengths are used CSS pixels. A large percentage
            // basis can overflow Stylo's float range during evaluation.
            let length = CSSPixelLength::new(value.to_px_if_absolute()?).finite();
            Some(CssNumericValue::PxLength(f64::from(length.px())))
        },
        (
            CssNumericKind::PxLength(unitless) | CssNumericKind::LengthPercentage { unitless, .. },
            _,
        ) => resolve_unitless_length(raw, unitless).map(CssNumericValue::PxLength),
        (CssNumericKind::Angle(_), Some(CalcLeaf::Angle(value))) => {
            Some(CssNumericValue::AngleDegrees(f64::from(value.degrees())))
        },
        (CssNumericKind::Angle(unitless), _) => {
            let value = parse_number(raw)?;
            match unitless {
                UnitlessAngle::Degrees => Some(CssNumericValue::AngleDegrees(value)),
                UnitlessAngle::ZeroOnly if value == 0.0 => {
                    Some(CssNumericValue::AngleDegrees(value))
                },
                UnitlessAngle::ZeroOnly => None,
            }
        },
        _ => None,
    }?;
    let finite = match value {
        CssNumericValue::Number(value)
        | CssNumericValue::Percentage(value)
        | CssNumericValue::TimeSeconds(value)
        | CssNumericValue::PxLength(value)
        | CssNumericValue::AngleDegrees(value) => value.is_finite(),
    };
    finite.then_some(value)
}

pub fn css_time_value_is_supported(raw: &str) -> bool {
    css_numeric_value_is_supported(raw, CssNumericKind::Time)
}

pub fn css_number_value_is_supported(raw: &str) -> bool {
    css_numeric_value_is_supported(raw, CssNumericKind::Number)
}

pub fn css_numeric_value_is_supported(raw: &str, kind: CssNumericKind) -> bool {
    resolve_css_numeric(raw, kind, CssNumericContext::supports_probe()).is_some()
}

fn resolve_unitless_length(raw: &str, unitless: UnitlessLength) -> Option<f64> {
    let value = parse_number(raw)?;
    match unitless {
        UnitlessLength::Any => Some(value),
        UnitlessLength::ZeroOnly if value == 0.0 => Some(value),
        UnitlessLength::ZeroOnly => None,
    }
}

fn parse_stylo_numeric_node(raw: &str, units: CalcUnits) -> Option<CalcNode> {
    ensure_moli_numeric_prefs();
    // CalcNode::parse is Stylo's public numeric AST boundary. Wrapping plain
    // dimensions and percentages in calc() lets this adapter use that same
    // boundary without unpacking NumericUnion's private storage variants.
    let wrapped = format!("calc({})", raw.trim());
    with_stylo_numeric_context(ParsingMode::DEFAULT, |context| {
        let input = &wrapped;
        let mut parser = Parser::new(input);
        let _location = parser.current_source_location();
        let token = parser.next().ok()?.clone();
        let Token::Function(name) = token else {
            return None;
        };
        let function = CalcNode::math_function(context, &name).ok()?;
        let node =
            CalcNode::parse(context, &mut parser, function, CalcParseFlags::new(units)).ok()?;
        parser.expect_exhausted().ok()?;
        if !units.contains(node.unit().ok()?) {
            return None;
        }
        Some(node)
    })?
}

fn ensure_moli_numeric_prefs() {
    static ENABLE: Once = Once::new();
    ENABLE.call_once(|| {
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);
    });
}

fn with_stylo_numeric_context<R>(
    parsing_mode: ParsingMode,
    f: impl FnOnce(&ParserContext) -> R,
) -> Option<R> {
    let url_data = UrlExtraData::from(url::Url::parse("about:blank").ok()?);
    let context = ParserContext::new(
        Origin::Author,
        &url_data,
        Some(CssRuleType::Style),
        parsing_mode,
        QuirksMode::NoQuirks,
        Cow::Owned(Namespaces::default()),
        None,
        None,
        AttrTaint::default(),
    );
    Some(f(&context))
}

// Only resolve the leaves that need facts from the embedder. Stylo's
// calculation tree handles arithmetic and checks the resulting numeric type.
fn resolve_calc_leaf(
    leaf: &CalcLeaf,
    kind: CssNumericKind,
    context: CssNumericContext,
) -> Result<CalcLeaf, ()> {
    Ok(match leaf {
        CalcLeaf::Random(_) => return Err(()),
        CalcLeaf::Length(length) => {
            let px = resolve_no_calc_length(length, context).ok_or(())?;
            CalcLeaf::Length(NoCalcLength::from_px(px as f32))
        },
        CalcLeaf::Percentage(value) => match kind {
            CssNumericKind::Percentage => CalcLeaf::Percentage(CalcPercentageLeaf::new(
                value.get(),
                Optional::Some(NumericBaseType::Percent),
            )),
            CssNumericKind::LengthPercentage { basis, .. } => {
                let px = basis * f64::from(value.get());
                CalcLeaf::Length(NoCalcLength::from_px(px as f32))
            },
            _ => return Err(()),
        },
        CalcLeaf::TreeCountingFunction(function) => {
            let value = match function {
                StyloTreeCountingFunction::SiblingIndex => context.sibling_index,
                StyloTreeCountingFunction::SiblingCount => context.sibling_count,
            }
            .ok_or(())?;
            CalcLeaf::Number(NoCalcNumber::new(value as f32))
        },
        _ => leaf.clone(),
    })
}

fn resolve_no_calc_length(length: &NoCalcLength, context: CssNumericContext) -> Option<f64> {
    let value = f64::from(length.unitless_value());
    match length.length_unit() {
        LengthUnit::Px
        | LengthUnit::In
        | LengthUnit::Cm
        | LengthUnit::Mm
        | LengthUnit::Q
        | LengthUnit::Pt
        | LengthUnit::Pc => length.to_px_if_absolute().map(f64::from),
        LengthUnit::Em => context.font_size_px.map(|basis| basis * value),
        LengthUnit::Rem => context.root_font_size_px.map(|basis| basis * value),
        LengthUnit::Lh | LengthUnit::Rlh => context.line_height_px.map(|basis| basis * value),
        LengthUnit::Ex | LengthUnit::Ch => context.font_size_px.map(|basis| basis * 0.5 * value),
        LengthUnit::Rex | LengthUnit::Rch => {
            context.root_font_size_px.map(|basis| basis * 0.5 * value)
        },
        LengthUnit::Ic => context.font_size_px.map(|basis| basis * value),
        LengthUnit::Ric => context.root_font_size_px.map(|basis| basis * value),
        LengthUnit::Cap => context.font_size_px.map(|basis| basis * 0.7 * value),
        LengthUnit::Rcap => context.root_font_size_px.map(|basis| basis * 0.7 * value),
        LengthUnit::Vw
        | LengthUnit::Svw
        | LengthUnit::Lvw
        | LengthUnit::Dvw
        | LengthUnit::Vi
        | LengthUnit::Svi
        | LengthUnit::Lvi
        | LengthUnit::Dvi => context.viewport_width_px.map(|basis| basis * value / 100.0),
        LengthUnit::Vh
        | LengthUnit::Svh
        | LengthUnit::Lvh
        | LengthUnit::Dvh
        | LengthUnit::Vb
        | LengthUnit::Svb
        | LengthUnit::Lvb
        | LengthUnit::Dvb => context
            .viewport_height_px
            .map(|basis| basis * value / 100.0),
        LengthUnit::Vmin | LengthUnit::Svmin | LengthUnit::Lvmin | LengthUnit::Dvmin => {
            Some(context.viewport_width_px?.min(context.viewport_height_px?) * value / 100.0)
        },
        LengthUnit::Vmax | LengthUnit::Svmax | LengthUnit::Lvmax | LengthUnit::Dvmax => {
            Some(context.viewport_width_px?.max(context.viewport_height_px?) * value / 100.0)
        },
        LengthUnit::Cqw => context
            .container_lengths
            .map(|lengths| lengths.width_px * value / 100.0),
        LengthUnit::Cqh => context
            .container_lengths
            .map(|lengths| lengths.height_px * value / 100.0),
        LengthUnit::Cqi => context
            .container_lengths
            .map(|lengths| lengths.inline_size_px * value / 100.0),
        LengthUnit::Cqb => context
            .container_lengths
            .map(|lengths| lengths.block_size_px * value / 100.0),
        LengthUnit::Cqmin => context
            .container_lengths
            .map(|lengths| lengths.inline_size_px.min(lengths.block_size_px) * value / 100.0),
        LengthUnit::Cqmax => context
            .container_lengths
            .map(|lengths| lengths.inline_size_px.max(lengths.block_size_px) * value / 100.0),
        LengthUnit::ServoCharacterWidth => None,
    }
}

pub fn starts_with_supported_math_function(raw: &str) -> bool {
    let input = raw.trim();
    let mut parser = Parser::new(input);
    with_stylo_numeric_context(ParsingMode::DEFAULT, |context| {
        let _location = parser.current_source_location();
        matches!(
            parser.next(),
            Ok(Token::Function(name))
                if CalcNode::math_function(context, name).is_ok()
        )
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{
        ContainerQueryLengthContext, CssNumericContext, CssNumericKind, CssNumericValue,
        UnitlessAngle, UnitlessLength, css_number_value_is_supported, css_time_value_is_supported,
        parse_angle_degrees, parse_number, parse_px_length, resolve_css_number,
        resolve_css_numeric, resolve_length_percentage, resolve_time_seconds,
        starts_with_supported_math_function,
    };

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-5,
            "expected {actual} to be close to {expected}"
        );
    }

    #[test]
    fn percentage_math_keeps_specified_css_and_resolves_its_value() {
        use crate::parser::Parse;
        use crate::values::specified::Percentage;
        use cssparser::Parser;
        use style_traits::{ParsingMode, ToCss};

        super::with_stylo_numeric_context(ParsingMode::DEFAULT, |context| {
            let mut input = Parser::new("clamp(50%, 80%, 70%)");
            let value = Percentage::parse(context, &mut input).unwrap();
            input.expect_exhausted().unwrap();
            assert_eq!(value.to_css_string(), "clamp(50%, 80%, 70%)");
            assert_eq!(value.resolve(), Some(0.7));
            assert_eq!(value.to_css_string(), "clamp(50%, 80%, 70%)");
        })
        .unwrap();
    }

    #[test]
    fn web_exposed_calc_division_checks_the_result_type() {
        use crate::parser::Parse;
        use crate::values::specified::LengthPercentage;
        use cssparser::Parser;
        use style_traits::ParsingMode;

        super::with_stylo_numeric_context(ParsingMode::DEFAULT, |context| {
            for (css, valid) in [
                ("calc(5px / 2)", true),
                ("calc((10% + 1em) * 0.5)", true),
                ("calc(5px / 1px)", false),
                ("calc(5px * 10lh / 1px)", true),
                ("calc(1em / 1rem * 1px)", true),
                ("calc(5px * 1px / 1s)", false),
            ] {
                let mut input = Parser::new(css);
                let parsed = LengthPercentage::parse(context, &mut input)
                    .and_then(|value| input.expect_exhausted().map(|_| value).map_err(Into::into));
                assert_eq!(parsed.is_ok(), valid, "{css}");
            }
        })
        .unwrap();
    }

    #[test]
    fn random_ranges_keep_their_type_until_computed() {
        use super::{CalcUnits, parse_stylo_numeric_node};

        for value in [
            "random(2px, 200px)",
            "random(fixed .5, 1em, 2rem)",
            "random(1px, 2px) + random(3px, 4px)",
        ] {
            let mut range = parse_stylo_numeric_node(value, CalcUnits::LENGTH).unwrap();
            range.simplify_and_sort();
            assert!(range.resolve().is_err(), "{value}");
        }
        for value in ["random(1px)", "random(1s, 2px)", "random(1px, 2px, 3px)"] {
            assert!(parse_stylo_numeric_node(value, CalcUnits::LENGTH).is_none());
        }
    }

    #[test]
    fn css_math_lengths_and_angles_parse_absolute_values() {
        assert_eq!(parse_number(" 12.5 "), Some(12.5));
        assert_eq!(parse_number("Infinity"), None);
        assert_close(parse_px_length("10px", UnitlessLength::Any).unwrap(), 10.0);
        assert_close(parse_px_length("10", UnitlessLength::Any).unwrap(), 10.0);
        assert_eq!(parse_px_length("10", UnitlessLength::ZeroOnly), None);
        assert_close(
            parse_px_length("calc(10px + 2px)", UnitlessLength::Any).unwrap(),
            12.0,
        );
        assert_close(
            parse_px_length("calc(2px * 3)", UnitlessLength::Any).unwrap(),
            6.0,
        );
        assert_close(
            parse_px_length("clamp(1px, max(2px, 3px), 4px)", UnitlessLength::Any).unwrap(),
            3.0,
        );
        assert_close(
            parse_angle_degrees("0.5turn", UnitlessAngle::Degrees).unwrap(),
            180.0,
        );
        assert_close(
            parse_angle_degrees("calc(90deg + 1rad)", UnitlessAngle::Degrees).unwrap(),
            90.0 + 180.0 / std::f64::consts::PI,
        );
    }

    #[test]
    fn css_math_uses_stylo_parser_for_extended_functions_and_unit_algebra() {
        assert!(starts_with_supported_math_function("calc(1px + 2px)"));
        assert!(starts_with_supported_math_function("round(up, 2.2px, 1px)"));
        assert_close(
            parse_px_length("abs(-2px)", UnitlessLength::ZeroOnly).unwrap(),
            2.0,
        );
        assert_close(
            parse_px_length("round(up, 2.2px, 1px)", UnitlessLength::ZeroOnly).unwrap(),
            3.0,
        );
        assert_eq!(resolve_css_number("calc(5px / 1px)", None), Some(5.0));
        assert_eq!(
            parse_px_length("calc(5px / 1px)", UnitlessLength::ZeroOnly),
            None
        );
    }

    #[test]
    fn css_math_resolves_length_percentages_against_basis() {
        assert_close(
            resolve_length_percentage("25%", 200.0, UnitlessLength::ZeroOnly).unwrap(),
            50.0,
        );
        assert_close(
            resolve_length_percentage("calc(25% - 2px)", 200.0, UnitlessLength::ZeroOnly).unwrap(),
            48.0,
        );
        assert_close(
            resolve_length_percentage("max(10%, 3px)", 20.0, UnitlessLength::ZeroOnly).unwrap(),
            3.0,
        );
        assert_close(
            resolve_length_percentage(
                "max(10px + (2 * (10px + min(10%, 30px))), 5% + 80px)",
                100.0,
                UnitlessLength::ZeroOnly,
            )
            .unwrap(),
            85.0,
        );
    }

    #[test]
    fn css_math_contextual_lengths_clamp_after_arithmetic() {
        assert_eq!(
            resolve_length_percentage("min(1px, -3.40282e38%)", 520.0, UnitlessLength::ZeroOnly,),
            Some(f64::from(f32::MIN)),
        );
        assert_eq!(
            resolve_length_percentage("min(1px, 3.40282e38%)", 520.0, UnitlessLength::ZeroOnly,),
            Some(1.0),
        );
    }

    #[test]
    fn css_math_resolves_percentages_without_accepting_lengths() {
        assert_close(
            resolve_css_numeric(
                "calc(min(50%, 60%))",
                CssNumericKind::Percentage,
                CssNumericContext::supports_probe(),
            )
            .unwrap()
            .percentage()
            .unwrap(),
            50.0,
        );
        assert!(
            resolve_css_numeric(
                "calc(50px - 50%)",
                CssNumericKind::Percentage,
                CssNumericContext::supports_probe(),
            )
            .is_none()
        );
    }

    #[test]
    fn css_math_resolves_sign_with_container_units_for_animation_values() {
        let container = ContainerQueryLengthContext::from_inline_size(100.0);
        assert!(css_time_value_is_supported(
            "calc(10s + (sign(2cqw - 10px) * 5s))"
        ));
        assert!(css_number_value_is_supported(
            "calc(10 + (sign(2cqw - 10px) * 5))"
        ));
        assert_close(
            resolve_time_seconds("calc(10s + (sign(2cqw - 10px) * 5s))", Some(container)).unwrap(),
            5.0,
        );
        assert_close(
            resolve_css_number("calc(10 + (sign(2cqw - 10px) * 5))", Some(container)).unwrap(),
            5.0,
        );
    }

    #[test]
    fn css_math_resolves_shared_numeric_context_units() {
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);

        let context = CssNumericContext {
            container_lengths: Some(ContainerQueryLengthContext::from_inline_size(200.0)),
            font_size_px: Some(16.0),
            root_font_size_px: Some(30.0),
            line_height_px: Some(20.0),
            viewport_width_px: Some(1920.0),
            viewport_height_px: Some(1080.0),
            ..CssNumericContext::default()
        };
        assert_close(
            resolve_css_numeric(
                "10%",
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .unwrap()
            .px_length()
            .unwrap(),
            52.0,
        );
        assert_close(
            resolve_css_numeric(
                "2em",
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .unwrap()
            .px_length()
            .unwrap(),
            32.0,
        );
        assert!(
            resolve_css_numeric(
                "calc(10% + 2px)",
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .is_some(),
            "percentage plus px should resolve"
        );
        assert!(
            resolve_css_numeric(
                "calc(10px + 2em)",
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .is_some(),
            "px plus em should resolve"
        );
        assert_close(
            resolve_css_numeric(
                "calc(10% + 2em)",
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .unwrap()
            .px_length()
            .unwrap(),
            84.0,
        );
        assert_close(
            resolve_css_numeric(
                "calc(8lh + 7px)",
                CssNumericKind::LengthPercentage {
                    basis: 100.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .unwrap()
            .px_length()
            .unwrap(),
            167.0,
        );
        let resolve_width = |value| {
            resolve_css_numeric(
                value,
                CssNumericKind::LengthPercentage {
                    basis: 520.0,
                    unitless: UnitlessLength::ZeroOnly,
                },
                context,
            )
            .and_then(CssNumericValue::px_length)
        };
        assert_close(resolve_width("calc(5px * 10)").unwrap(), 50.0);
        assert_close(resolve_width("calc(20% * 0.5)").unwrap(), 52.0);
        assert_close(resolve_width("calc(4px * 4)").unwrap(), 16.0);
        assert_close(resolve_width("calc(400px / 4)").unwrap(), 100.0);
        assert_close(resolve_width("calc((20% + 1em) * 0.5)").unwrap(), 60.0);
        assert_close(resolve_width("calc(100px / 1 / 1)").unwrap(), 100.0);
        assert_close(resolve_width("calc(5px * 10lh / 1px)").unwrap(), 1000.0);
        assert_close(resolve_width("calc(20% * 0.5em / 1px)").unwrap(), 832.0);
        assert_close(resolve_width("calc(400px / 4lh * 1px)").unwrap(), 5.0);
        assert_close(resolve_width("calc(20% / 0.5em * 1px)").unwrap(), 13.0);
        assert_close(resolve_width("calc(52px * 1px / 10%)").unwrap(), 1.0);
        assert_close(resolve_width("calc(100px * 1px / 1px / 1)").unwrap(), 100.0);
        assert_close(
            resolve_css_numeric(
                "calc(10 + sign(1em - 1000px))",
                CssNumericKind::Number,
                context,
            )
            .unwrap()
            .number()
            .unwrap(),
            9.0,
        );
        assert_close(
            resolve_css_numeric("calc(10 + sign(1 - 2))", CssNumericKind::Number, context)
                .unwrap()
                .number()
                .unwrap(),
            9.0,
        );
        assert_close(
            resolve_css_numeric(
                "calc(10 + sign(30deg - 40deg))",
                CssNumericKind::Number,
                context,
            )
            .unwrap()
            .number()
            .unwrap(),
            9.0,
        );
        assert_close(
            resolve_css_numeric(
                "calc(2 * sibling-index())",
                CssNumericKind::Number,
                CssNumericContext {
                    sibling_index: Some(3.0),
                    ..context
                },
            )
            .unwrap()
            .number()
            .unwrap(),
            6.0,
        );
    }
}
