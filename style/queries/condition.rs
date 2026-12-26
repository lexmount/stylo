/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A query condition:
//!
//! https://drafts.csswg.org/mediaqueries-4/#typedef-media-condition
//! https://drafts.csswg.org/css-contain-3/#typedef-container-condition

use super::feature_expression::QueryExpressionValue;
use super::scroll_state::ScrollStateFeature;
use super::{FeatureFlags, FeatureType, QueryFeatureExpression, QueryStyleRange};
use crate::computed_value_flags::ComputedValueFlags;
use crate::context::QuirksMode;
use crate::custom_properties;
use crate::derives::*;
use crate::dom::AttributeTracker;
use crate::properties::CSSWideKeyword;
use crate::properties_and_values::rule::Descriptors as PropertyDescriptors;
use crate::properties_and_values::value::{
    AllowComputationallyDependent, ComputedValue as ComputedRegisteredValue,
    SpecifiedValue as SpecifiedRegisteredValue,
};
use crate::stylesheets::container_rule::AttrReferenceSet;
use crate::stylesheets::supports_rule::{SupportsCondition, parse_condition_or_declaration};
use crate::stylesheets::{CssRuleType, CustomMediaEvaluator, Origin, UrlExtraData};
use crate::stylist::Stylist;
use crate::values::{AtomString, DashedIdent, computed};
use crate::{error_reporting::ContextualParseError, parser::Parse, parser::ParserContext};
use cssparser::{
    Parser, SourceLocation, SourcePosition, Token, match_ignore_ascii_case, parse_important,
};
use selectors::kleene_value::KleeneValue;
use servo_arc::Arc;
use std::fmt::{self, Write};
use style_traits::{CssWriter, ParseError, ParsingMode, StyleParseErrorKind, ToCss};

/// A binary `and` or `or` operator.
#[derive(Clone, Copy, Debug, Eq, MallocSizeOf, Parse, PartialEq, ToCss, ToShmem)]
#[allow(missing_docs)]
pub enum Operator {
    And,
    Or,
}

/// Whether to allow an `or` condition or not during parsing.
#[derive(Clone, Copy, Debug, Eq, MallocSizeOf, PartialEq, ToCss)]
enum AllowOr {
    Yes,
    No,
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
enum StyleFeatureValue {
    Value(Option<Arc<custom_properties::SpecifiedValue>>),
    Keyword(CSSWideKeyword),
}

/// Trait for query elements that parse a series of conditions separated by
/// AND or OR operators, or prefixed with NOT.
///
/// This is used by both QueryCondition and FeatureQuery as they support similar
/// syntax for combining multiple conditions with a boolean operator.
trait OperationParser: Sized {
    /// https://drafts.csswg.org/mediaqueries-5/#typedef-media-condition or
    /// https://drafts.csswg.org/mediaqueries-5/#typedef-media-condition-without-or
    /// (depending on `allow_or`).
    fn parse_internal(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
        allow_or: AllowOr,
    ) -> Result<Self, ParseError> {
        if input.try_parse(|i| i.expect_ident_matching("not")).is_ok() {
            let inner_condition = Self::parse_in_parens(context, input, feature_type)?;
            return Ok(Self::new_not(Box::new(inner_condition)));
        }

        let first_condition = Self::parse_in_parens(context, input, feature_type)?;
        let operator = match input.try_parse(Operator::parse) {
            Ok(op) => op,
            Err(..) => return Ok(first_condition),
        };

        if allow_or == AllowOr::No && operator == Operator::Or {
            return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
        }

        let mut conditions = vec![];
        conditions.push(first_condition);
        conditions.push(Self::parse_in_parens(context, input, feature_type)?);

        let delim = match operator {
            Operator::And => "and",
            Operator::Or => "or",
        };

        loop {
            if input.try_parse(|i| i.expect_ident_matching(delim)).is_err() {
                return Ok(Self::new_operation(conditions.into_boxed_slice(), operator));
            }

            conditions.push(Self::parse_in_parens(context, input, feature_type)?);
        }
    }

    // Parse a condition in parentheses, or `<general-enclosed>`.
    fn parse_in_parens(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError>;

    // Helpers to create the appropriate enum variant of the implementing type:
    // Create a Not result that encapsulates the `inner` condition.
    fn new_not(inner: Box<Self>) -> Self;

    // Create an Operation result with the given list of `conditions` using `operator`.
    fn new_operation(conditions: Box<[Self]>, operator: Operator) -> Self;
}

pub(crate) enum IfTest {
    Supports(SupportsCondition),
    Media(QueryCondition),
    Style(StyleQuery),
}

pub(crate) enum IfCondition {
    Else,
    Test(Box<IfTest>),
    Not(Box<Self>),
    Operation(Box<[Self]>, Operator),
    Unknown,
}

impl IfCondition {
    pub(crate) fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if input
            .try_parse(|input| input.expect_ident_matching("else"))
            .is_ok()
        {
            return Ok(Self::Else);
        }
        Self::parse_internal(context, input, FeatureType::Media, AllowOr::Yes)
    }

    pub(crate) fn unresolved_style_values(&self) -> usize {
        let mut count = 0;
        // Unknown keeps the boolean walk from short-circuiting before a style test.
        self.matches(&mut |test| {
            if let IfTest::Style(query) = test {
                query.matches_features(&mut |feature| {
                    count += feature.unresolved_values();
                    KleeneValue::Unknown
                });
            }
            KleeneValue::Unknown
        });
        count
    }

    pub(crate) fn matches(&self, evaluate: &mut impl FnMut(&IfTest) -> KleeneValue) -> KleeneValue {
        match self {
            Self::Else => KleeneValue::True,
            Self::Unknown => KleeneValue::Unknown,
            Self::Test(test) => evaluate(test),
            Self::Not(condition) => !condition.matches(evaluate),
            Self::Operation(conditions, Operator::And) => {
                KleeneValue::any_false(conditions.iter(), |condition| condition.matches(evaluate))
            },
            Self::Operation(conditions, Operator::Or) => {
                KleeneValue::any(conditions.iter(), |condition| condition.matches(evaluate))
            },
        }
    }
}

impl OperationParser for IfCondition {
    fn parse_in_parens(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        let name = match *input.next()? {
            Token::ParenthesisBlock => {
                if let Ok(condition) = input.try_parse(|input| {
                    input.parse_nested_block(|input| {
                        Self::parse_internal(context, input, feature_type, AllowOr::Yes)
                    })
                }) {
                    return Ok(condition);
                }
                input.parse_nested_block(consume_any_value)?;
                return Ok(Self::Unknown);
            },
            Token::Function(ref name) => name.clone(),
            _ => return Err(ParseError::unexpected_token()),
        };
        if let Ok(parsed) = input.try_parse(|input| {
            input.parse_nested_block(|input| {
                match_ignore_ascii_case! { &name,
                    "supports" => parse_condition_or_declaration(input).map(IfTest::Supports),
                    "media" => QueryCondition::parse_in_parenthesis_block(context, input, FeatureType::Media)
                        .map(IfTest::Media),
                    "style" => StyleQuery::parse(context, input, FeatureType::Container).map(IfTest::Style),
                    _ => Err(ParseError::unexpected_token()),
                }
            })
        }) {
            return Ok(Self::Test(Box::new(parsed)));
        }
        input.parse_nested_block(consume_any_value)?;
        Ok(Self::Unknown)
    }

    fn new_not(inner: Box<Self>) -> Self {
        Self::Not(inner)
    }

    fn new_operation(conditions: Box<[Self]>, operator: Operator) -> Self {
        Self::Operation(conditions, operator)
    }
}

fn try_parse_block<'i, T, F>(
    context: &ParserContext,
    input: &mut Parser<'i>,
    start: SourcePosition,
    start_location: SourceLocation,
    parse: F,
) -> Option<T>
where
    F: FnOnce(&mut Parser<'i>) -> Result<T, ParseError>,
{
    input
        .try_parse(|input| {
            let result = input.parse_nested_block(parse);
            if let Err(ref e) = result {
                if context.error_reporting_enabled() {
                    // We're about to swallow the error in a `<general-enclosed>` condition, so report
                    // it while we can.
                    let error =
                        ContextualParseError::InvalidMediaRule(input.slice_from(start), e.clone());
                    context.log_css_error(start_location, error);
                }
            }
            result
        })
        .ok()
}

/// A boolean query over container style features.
pub type StyleQuery = FeatureQuery<StyleFeature>;

/// A boolean query inside a style() or scroll-state() function.
/// https://drafts.csswg.org/css-conditional-5/#typedef-style-query
/// https://drafts.csswg.org/css-conditional-5/#typedef-scroll-state-query
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum FeatureQuery<F> {
    /// A negation of a condition.
    Not(Box<Self>),
    /// A set of joint operations.
    Operation(Box<[Self]>, Operator),
    /// A condition wrapped in parenthesis.
    InParens(Box<Self>),
    /// A feature with an optional value.
    Feature(F),
    /// An unknown "general-enclosed" term.
    GeneralEnclosed(String),
}

impl<F: ToCss> ToCss for FeatureQuery<F> {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        match *self {
            Self::Not(ref c) => {
                dest.write_str("not ")?;
                c.maybe_parenthesized(dest)
            },
            Self::Operation(ref list, op) => {
                let mut iter = list.iter();
                let item = iter.next().unwrap();
                item.maybe_parenthesized(dest)?;
                for item in iter {
                    dest.write_char(' ')?;
                    op.to_css(dest)?;
                    dest.write_char(' ')?;
                    item.maybe_parenthesized(dest)?;
                }
                Ok(())
            },
            Self::InParens(ref c) => match &**c {
                Self::Feature(_) | Self::InParens(_) => {
                    dest.write_char('(')?;
                    c.to_css(dest)?;
                    dest.write_char(')')
                },
                _ => c.to_css(dest),
            },
            Self::Feature(ref f) => f.to_css(dest),
            Self::GeneralEnclosed(ref s) => dest.write_str(s),
        }
    }
}

impl<F: ToCss> FeatureQuery<F> {
    // Helper for to_css when handling values within boolean operators:
    // GeneralEnclosed includes its parens in the string, so we don't need to
    // wrap the value with an additional set here.
    fn maybe_parenthesized<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        if let Self::GeneralEnclosed(s) = self {
            dest.write_str(s)
        } else {
            dest.write_char('(')?;
            self.to_css(dest)?;
            dest.write_char(')')
        }
    }
}

impl StyleQuery {
    fn parse(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        if !crate::pref!("layout.css.style-queries.enabled")
            || feature_type != FeatureType::Container
        {
            return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
        }

        Self::parse_query(context, input)
    }

    fn matches(
        &self,
        ctx: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        ctx.builder
            .add_flags(ComputedValueFlags::DEPENDS_ON_CONTAINER_STYLE_QUERY);
        self.matches_features(&mut |feature| feature.matches(ctx, attribute_tracker))
    }

    fn collect_attribute_references(&self, references: &mut AttrReferenceSet) -> bool {
        match self {
            Self::Feature(c) => c.collect_attribute_references(references),
            Self::GeneralEnclosed(_) => false,
            Self::InParens(c) => c.collect_attribute_references(references),
            Self::Not(c) => c.collect_attribute_references(references),
            Self::Operation(c, _) => c.iter().fold(false, |dynamic, c| {
                c.collect_attribute_references(references) | dynamic
            }),
        }
    }
}

impl<F> FeatureQuery<F> {
    pub(crate) fn matches_features(
        &self,
        evaluate: &mut impl FnMut(&F) -> KleeneValue,
    ) -> KleeneValue {
        match *self {
            Self::Feature(ref f) => evaluate(f),
            Self::Not(ref c) => !c.matches_features(evaluate),
            Self::InParens(ref c) => c.matches_features(evaluate),
            Self::Operation(ref conditions, op) => {
                debug_assert!(!conditions.is_empty(), "We never create an empty op");
                match op {
                    Operator::And => {
                        KleeneValue::any_false(conditions.iter(), |c| c.matches_features(evaluate))
                    },
                    Operator::Or => {
                        KleeneValue::any(conditions.iter(), |c| c.matches_features(evaluate))
                    },
                }
            },
            Self::GeneralEnclosed(_) => KleeneValue::Unknown,
        }
    }
}

/// The fallback grammar for an unrecognized operand depends on the query function.
pub(super) trait QueryFeature: Parse {
    fn parse_unknown(input: &mut Parser) -> Result<(), ParseError>;
}

impl QueryFeature for StyleFeature {
    fn parse_unknown(input: &mut Parser) -> Result<(), ParseError> {
        // Preserve the existing style() fallback for unknown declarations.
        // A bare non-custom identifier must not become an operand of "or".
        input.expect_parenthesis_block()?;
        input.parse_nested_block(|i| {
            i.expect_ident()?;
            i.expect_colon()?;
            consume_any_value(i)
        })
    }
}

impl QueryFeature for ScrollStateFeature {
    fn parse_unknown(input: &mut Parser) -> Result<(), ParseError> {
        match input.next()? {
            Token::ParenthesisBlock | Token::Function(_) => {
                input.parse_nested_block(consume_any_value)
            },
            _ => Err(ParseError::unexpected_token()),
        }
    }
}

impl<F> FeatureQuery<F> {
    pub(super) fn parse_query(
        context: &ParserContext,
        input: &mut Parser,
    ) -> Result<Self, ParseError>
    where
        F: QueryFeature,
    {
        let feature_error = match input.try_parse(|input| F::parse(context, input)) {
            Ok(feature) => return Ok(Self::Feature(feature)),
            Err(e) => e,
        };

        // Preserve the more specific feature diagnostic if both alternatives fail.
        let inner = Self::parse_internal(context, input, FeatureType::Container, AllowOr::Yes)
            .map_err(|_| feature_error)?;
        Ok(Self::InParens(Box::new(inner)))
    }
}

impl<F: QueryFeature> OperationParser for FeatureQuery<F> {
    fn parse_in_parens(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        assert!(feature_type == FeatureType::Container);
        input.skip_whitespace();
        let state = input.state();
        let start = input.position();
        let start_location = input.current_source_location();
        if input.expect_parenthesis_block().is_ok()
            && let Some(nested) = try_parse_block(context, input, start, start_location, |i| {
                Self::parse_query(context, i)
            })
        {
            return Ok(nested);
        }
        input.reset(&state);
        F::parse_unknown(input)?;
        Ok(Self::GeneralEnclosed(input.slice_from(start).to_owned()))
    }

    fn new_not(inner: Box<Self>) -> Self {
        Self::Not(inner)
    }

    fn new_operation(conditions: Box<[Self]>, operator: Operator) -> Self {
        Self::Operation(conditions, operator)
    }
}

/// A style query feature:
/// https://drafts.csswg.org/css-conditional-5/#typedef-style-feature
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub enum StyleFeature {
    /// A property name and optional value to match.
    Plain(StyleFeaturePlain),
    /// A style query range expression.
    Range(QueryStyleRange),
}

impl Parse for StyleFeature {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if let Ok(range) = input.try_parse(|i| QueryStyleRange::parse(context, i)) {
            return Ok(Self::Range(range));
        }

        Ok(Self::Plain(StyleFeaturePlain::parse(context, input)?))
    }
}

impl StyleFeature {
    fn matches(
        &self,
        ctx: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        match self {
            Self::Plain(plain) => plain.matches(ctx, attribute_tracker),
            Self::Range(range) => range.evaluate(ctx, attribute_tracker),
        }
    }

    pub(crate) fn for_each_inline_property(
        &self,
        mut visit: impl FnMut(&custom_properties::Name) -> bool,
    ) -> bool {
        match self {
            Self::Plain(plain) => visit(&plain.name),
            Self::Range(range) => range.values().all(|value| match value {
                QueryExpressionValue::Custom(ident) => visit(&ident.undashed()),
                _ => true,
            }),
        }
    }

    fn unresolved_values(&self) -> usize {
        match self {
            Self::Plain(plain) => match &plain.value {
                StyleFeatureValue::Value(Some(value)) => value.references.refs.len(),
                _ => 0,
            },
            Self::Range(range) => range
                .values()
                .map(|value| match value {
                    QueryExpressionValue::Function(value) => value.references.refs.len(),
                    _ => 0,
                })
                .sum(),
        }
    }

    pub(crate) fn computes_inline_values(
        &self,
        ctx: &computed::Context,
        stylist: &Stylist,
    ) -> bool {
        if self.unresolved_values() != 0 {
            return false;
        }
        match self {
            Self::Range(_) => true,
            Self::Plain(plain) => {
                matches!(plain.value, StyleFeatureValue::Value(Some(_)))
                    && !ctx
                        .custom_property_registration(stylist, &plain.name)
                        .is_universal()
            },
        }
    }

    pub(crate) fn matches_inline(
        &self,
        ctx: &computed::Context,
        substitutions: &custom_properties::ComputedSubstitutionFunctions,
        stylist: &Stylist,
        attribute_tracker: &mut AttributeTracker,
        attr_tainted: &mut bool,
    ) -> KleeneValue {
        // An unresolved value can belong to a declaration currently being
        // computed, including the declaration containing this condition.
        if !self.for_each_inline_property(|name| {
            let registration = ctx.custom_property_registration(stylist, name);
            let Some(current) = substitutions.get_var(registration, name) else {
                return true;
            };
            if ctx
                .function_scope
                .as_ref()
                .is_some_and(|scope| scope.awaits_caller_binding(name, registration, current))
            {
                return false;
            }
            *attr_tainted |= current.attr_tainted;
            !current
                .as_universal()
                .is_some_and(|value| value.has_references())
        }) || self.unresolved_values() != 0
        {
            return KleeneValue::False;
        }
        match self {
            Self::Plain(plain) => plain.matches_inline(ctx, substitutions, stylist, attr_tainted),
            Self::Range(range) => range.evaluate_inline(ctx, attribute_tracker, substitutions),
        }
    }

    fn collect_attribute_references(&self, references: &mut AttrReferenceSet) -> bool {
        match self {
            Self::Plain(plain) => plain.collect_attribute_references(references),
            Self::Range(range) => range.collect_attribute_references(references),
        }
    }
}

/// A style feature consisting of a custom property name and (optionally) value.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct StyleFeaturePlain {
    name: custom_properties::Name,
    #[ignore_malloc_size_of = "StyleFeatureValue has an Arc variant"]
    value: StyleFeatureValue,
}

impl ToCss for StyleFeaturePlain {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        dest.write_str("--")?;
        crate::values::serialize_atom_identifier(&self.name, dest)?;
        match self.value {
            StyleFeatureValue::Keyword(k) => {
                dest.write_str(": ")?;
                k.to_css(dest)?;
            },
            StyleFeatureValue::Value(Some(ref v)) => {
                dest.write_str(": ")?;
                v.to_css(dest)?;
            },
            StyleFeatureValue::Value(None) => (),
        }
        Ok(())
    }
}

impl StyleFeaturePlain {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let ident = input.expect_ident()?;
        // TODO(emilio): Maybe support non-custom properties?
        let name = match custom_properties::parse_name(ident.as_ref()) {
            Ok(name) => custom_properties::Name::from(name),
            Err(()) => return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError)),
        };
        let value = if input.try_parse(|i| i.expect_colon()).is_ok() {
            input.skip_whitespace();
            if let Ok(keyword) = input.try_parse(|i| CSSWideKeyword::parse(i)) {
                StyleFeatureValue::Keyword(keyword)
            } else {
                let value = custom_properties::SpecifiedValue::parse(
                    input,
                    Some(&context.namespaces.prefixes),
                    context.url_data,
                )?;
                // `!important` is allowed (but ignored) after the value.
                let _ = input.try_parse(parse_important);
                StyleFeatureValue::Value(Some(Arc::new(value)))
            }
        } else {
            StyleFeatureValue::Value(None)
        };
        Ok(Self { name, value })
    }

    // Substitute custom-property references in `value`, then re-parse and compute it,
    // and compare against `current_value`.
    fn substitute_and_compare(
        value: &Arc<custom_properties::SpecifiedValue>,
        registration: &PropertyDescriptors,
        stylist: &Stylist,
        ctx: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
        current_value: Option<&ComputedRegisteredValue>,
    ) -> bool {
        let substitution_functions = custom_properties::ComputedSubstitutionFunctions::new(
            Some(ctx.inherited_custom_properties().clone()),
            None,
        );
        let custom_properties::SubstitutionResult { css, attr_taint } =
            match custom_properties::substitute(
                value,
                &substitution_functions,
                stylist,
                ctx,
                attribute_tracker,
            ) {
                Ok(sub) => sub,
                Err(_) => return current_value.is_none(),
            };
        if registration.is_universal() {
            return match current_value {
                Some(v) => v.as_universal().is_some_and(|v| v.css == css),
                None => css.is_empty(),
            };
        }
        let mut parser = Parser::new(&css);
        let computed = SpecifiedRegisteredValue::compute(
            &mut parser,
            registration,
            None,
            &value.url_data,
            ctx,
            AllowComputationallyDependent::Yes,
            attr_taint,
        )
        .ok();
        computed.as_ref() == current_value
    }

    fn matches(
        &self,
        ctx: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        // FIXME(emilio): Confirm this is the right style to query.
        let stylist = ctx
            .builder
            .stylist
            .expect("container queries should have a stylist around");
        let registration = stylist.get_custom_property_registration(&self.name);
        let current_value = ctx
            .inherited_custom_properties()
            .get(registration, &self.name);
        KleeneValue::from(match self.value {
            StyleFeatureValue::Value(Some(ref v)) => {
                if ctx.container_info.is_none() {
                    // If no container, custom props are guaranteed-unknown.
                    false
                } else if v.has_references() {
                    // If there are --var() references in the query value,
                    // try to substitute them before comparing to current.
                    Self::substitute_and_compare(
                        v,
                        registration,
                        stylist,
                        ctx,
                        attribute_tracker,
                        current_value,
                    )
                } else {
                    custom_properties::compute_variable_value(v, registration, ctx).as_ref()
                        == current_value
                }
            },
            StyleFeatureValue::Value(None) => current_value.is_some(),
            StyleFeatureValue::Keyword(kw) => {
                match kw {
                    CSSWideKeyword::Unset => current_value.is_none(),
                    CSSWideKeyword::Initial => {
                        if let Some(initial) = &registration.initial_value {
                            let v = custom_properties::compute_variable_value(
                                initial,
                                registration,
                                ctx,
                            );
                            v.as_ref() == current_value
                        } else {
                            current_value.is_none()
                        }
                    },
                    CSSWideKeyword::Inherit => {
                        if let Some(inherited) = ctx
                            .container_info
                            .as_ref()
                            .expect("queries should provide container info")
                            .inherited_style()
                        {
                            inherited.custom_properties().get(registration, &self.name)
                                == current_value
                        } else {
                            false
                        }
                    },
                    // Cascade-dependent keywords, such as revert and revert-layer,
                    // are invalid as values in a style feature, and cause the
                    // container style query to be false.
                    // https://drafts.csswg.org/css-conditional-5/#evaluate-a-style-range
                    CSSWideKeyword::Revert
                    | CSSWideKeyword::RevertLayer
                    | CSSWideKeyword::RevertRule => false,
                }
            },
        })
    }

    fn matches_inline(
        &self,
        ctx: &computed::Context,
        substitutions: &custom_properties::ComputedSubstitutionFunctions,
        stylist: &Stylist,
        attr_tainted: &mut bool,
    ) -> KleeneValue {
        let registration = ctx.custom_property_registration(stylist, &self.name);
        let current = substitutions
            .get_var(registration, &self.name)
            .map(ComputedRegisteredValue::inner);
        // Compare CSS values here. The selected branch retains the taint of
        // values read by the test independently of equality.
        let equals = |expected: Option<&ComputedRegisteredValue>| {
            current == expected.map(ComputedRegisteredValue::inner)
        };
        let initial = || {
            registration.initial_value.as_ref().and_then(|value| {
                custom_properties::compute_variable_value(value, registration, ctx)
            })
        };
        let mut inherited = || {
            let value =
                custom_properties::inherited_custom_property_value(&self.name, stylist, ctx);
            *attr_tainted |= value.is_some_and(|value| value.attr_tainted);
            value
        };
        match &self.value {
            StyleFeatureValue::Value(None) => !equals(initial().as_ref()),
            StyleFeatureValue::Value(Some(value)) => {
                custom_properties::compute_variable_value(value, registration, ctx)
                    .as_ref()
                    .is_some_and(|expected| equals(Some(expected)))
            },
            StyleFeatureValue::Keyword(CSSWideKeyword::Inherit) => equals(inherited()),
            StyleFeatureValue::Keyword(CSSWideKeyword::Unset) if registration.inherits() => {
                equals(inherited())
            },
            StyleFeatureValue::Keyword(CSSWideKeyword::Initial | CSSWideKeyword::Unset) => {
                if let Some(ref scope) = ctx.function_scope {
                    let value = scope.initial_value(&self.name);
                    *attr_tainted |= value.is_some_and(|value| value.attr_tainted);
                    equals(value)
                } else {
                    equals(initial().as_ref())
                }
            },
            StyleFeatureValue::Keyword(_) => false,
        }
        .into()
    }

    fn collect_attribute_references(&self, references: &mut AttrReferenceSet) -> bool {
        if let StyleFeatureValue::Value(Some(v)) = &self.value {
            v.collect_attribute_references(references)
        } else {
            false
        }
    }
}

/// A boolean value for a pref query.
#[derive(
    Clone,
    Debug,
    MallocSizeOf,
    PartialEq,
    Eq,
    Parse,
    SpecifiedValueInfo,
    ToComputedValue,
    ToCss,
    ToShmem,
)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum BoolValue {
    False,
    True,
}

/// Simple values we support for -moz-pref(). We don't want to deal with calc() and other
/// shenanigans for now.
#[derive(
    Clone,
    Debug,
    Eq,
    MallocSizeOf,
    Parse,
    PartialEq,
    SpecifiedValueInfo,
    ToComputedValue,
    ToCss,
    ToShmem,
)]
#[repr(u8)]
pub enum MozPrefFeatureValue<I> {
    /// No pref value, implicitly bool, but also used to represent missing prefs.
    #[css(skip)]
    None,
    /// A bool value.
    Boolean(BoolValue),
    /// An integer value, useful for int prefs.
    Integer(I),
    /// A string pref value.
    String(crate::values::AtomString),
}

type SpecifiedMozPrefFeatureValue = MozPrefFeatureValue<crate::values::specified::Integer>;
/// The computed -moz-pref() value.
pub type ComputedMozPrefFeatureValue = MozPrefFeatureValue<crate::values::computed::Integer>;

/// A custom -moz-pref(<name>, <value>) query feature.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct MozPrefFeature {
    name: crate::values::AtomString,
    value: SpecifiedMozPrefFeatureValue,
}

impl MozPrefFeature {
    fn parse(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        use crate::parser::Parse;
        if !context.chrome_rules_enabled() || feature_type != FeatureType::Media {
            return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
        }
        let name = AtomString::parse(context, input)?;
        let value = if input.try_parse(|i| i.expect_comma()).is_ok() {
            SpecifiedMozPrefFeatureValue::parse(context, input)?
        } else {
            SpecifiedMozPrefFeatureValue::None
        };
        Ok(Self { name, value })
    }

    #[cfg(feature = "gecko")]
    fn matches(&self, ctx: &computed::Context) -> KleeneValue {
        use crate::values::computed::ToComputedValue;
        let value = self.value.to_computed_value(ctx);
        KleeneValue::from(unsafe {
            crate::gecko_bindings::bindings::Gecko_EvalMozPrefFeature(self.name.as_ptr(), &value)
        })
    }

    #[cfg(feature = "servo")]
    fn matches(&self, _: &computed::Context) -> KleeneValue {
        KleeneValue::Unknown
    }
}

impl ToCss for MozPrefFeature {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        self.name.to_css(dest)?;
        if !matches!(self.value, MozPrefFeatureValue::None) {
            dest.write_str(", ")?;
            self.value.to_css(dest)?;
        }
        Ok(())
    }
}

/// Represents a condition.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum QueryCondition {
    /// A simple feature expression, implicitly parenthesized.
    Feature(QueryFeatureExpression),
    /// A custom media query reference in a boolean context, implicitly parenthesized.
    Custom(DashedIdent),
    /// A negation of a condition.
    Not(Box<QueryCondition>),
    /// A set of joint operations.
    Operation(Box<[QueryCondition]>, Operator),
    /// A condition wrapped in parenthesis.
    InParens(Box<QueryCondition>),
    /// A <style> query.
    Style(StyleQuery),
    /// A scroll-state() container query.
    ScrollState(FeatureQuery<ScrollStateFeature>),
    /// A -moz-pref() query.
    MozPref(MozPrefFeature),
    /// [ <function-token> <any-value>? ) ] | [ ( <any-value>? ) ]
    GeneralEnclosed(String, UrlExtraData),
}

impl ToCss for QueryCondition {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        match *self {
            // NOTE(emilio): QueryFeatureExpression already includes the
            // parenthesis.
            QueryCondition::Feature(ref f) => f.to_css(dest),
            QueryCondition::Custom(ref name) => {
                dest.write_char('(')?;
                name.to_css(dest)?;
                dest.write_char(')')
            },
            QueryCondition::Not(ref c) => {
                dest.write_str("not ")?;
                c.to_css(dest)
            },
            QueryCondition::InParens(ref c) => {
                dest.write_char('(')?;
                c.to_css(dest)?;
                dest.write_char(')')
            },
            QueryCondition::Style(ref c) => {
                dest.write_str("style(")?;
                c.to_css(dest)?;
                dest.write_char(')')
            },
            QueryCondition::ScrollState(ref c) => {
                dest.write_str("scroll-state(")?;
                c.to_css(dest)?;
                dest.write_char(')')
            },
            QueryCondition::MozPref(ref c) => {
                dest.write_str("-moz-pref(")?;
                c.to_css(dest)?;
                dest.write_char(')')
            },
            QueryCondition::Operation(ref list, op) => {
                let mut iter = list.iter();
                iter.next().unwrap().to_css(dest)?;
                for item in iter {
                    dest.write_char(' ')?;
                    op.to_css(dest)?;
                    dest.write_char(' ')?;
                    item.to_css(dest)?;
                }
                Ok(())
            },
            QueryCondition::GeneralEnclosed(ref s, _) => dest.write_str(s),
        }
    }
}

/// <https://drafts.csswg.org/css-syntax-3/#typedef-any-value>
fn consume_any_value(input: &mut Parser) -> Result<(), ParseError> {
    input.expect_no_error_token().map_err(Into::into)
}

impl QueryCondition {
    /// Parse a single condition.
    pub fn parse(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        Self::parse_internal(context, input, feature_type, AllowOr::Yes)
    }

    fn visit<F>(&self, visitor: &mut F)
    where
        F: FnMut(&Self),
    {
        visitor(self);
        match *self {
            Self::Custom(..)
            | Self::Feature(..)
            | Self::GeneralEnclosed(..)
            | Self::Style(..)
            | Self::ScrollState(..)
            | Self::MozPref(..) => {},
            Self::Not(ref cond) => cond.visit(visitor),
            Self::Operation(ref conds, _op) => {
                for cond in conds.iter() {
                    cond.visit(visitor);
                }
            },
            Self::InParens(ref cond) => cond.visit(visitor),
        }
    }

    /// Returns the union of all flags in the expression. This is useful for
    /// container queries.
    pub fn cumulative_flags(&self) -> FeatureFlags {
        let mut result = FeatureFlags::empty();
        self.visit(&mut |condition| {
            if let Self::Style(..) = condition {
                result.insert(FeatureFlags::STYLE);
            }
            if let Self::Feature(f) = condition {
                result.insert(f.feature_flags())
            }
        });
        result
    }

    /// Parse a single condition, disallowing `or` expressions.
    ///
    /// To be used from the legacy query syntax.
    pub fn parse_disallow_or(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        Self::parse_internal(context, input, feature_type, AllowOr::No)
    }

    fn parse_in_parenthesis_block(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        // Base case. Make sure to preserve this error as it's more generally
        // relevant.
        let feature_error = match input.try_parse(|input| {
            QueryFeatureExpression::parse_in_parenthesis_block(context, input, feature_type)
        }) {
            Ok(expr) => return Ok(Self::Feature(expr)),
            Err(e) => e,
        };
        if crate::pref!("layout.css.custom-media.enabled") {
            if let Ok(custom) = input.try_parse(|input| DashedIdent::parse(context, input)) {
                return Ok(Self::Custom(custom));
            }
        }
        if let Ok(inner) = Self::parse(context, input, feature_type) {
            return Ok(Self::InParens(Box::new(inner)));
        }
        Err(feature_error)
    }

    /// Whether this condition matches the device and quirks mode.
    /// https://drafts.csswg.org/mediaqueries/#evaluating
    /// https://drafts.csswg.org/mediaqueries/#typedef-general-enclosed
    /// Kleene 3-valued logic is adopted here due to the introduction of
    /// <general-enclosed>.
    pub fn matches(
        &self,
        context: &computed::Context,
        custom: &mut CustomMediaEvaluator,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        match *self {
            Self::Custom(ref f) => custom.matches(f, context),
            Self::Feature(ref f) => f.matches(context),
            Self::GeneralEnclosed(ref str, ref url_data) => {
                self.matches_general(str, url_data, context, custom, attribute_tracker)
            },
            Self::InParens(ref c) => c.matches(context, custom, attribute_tracker),
            Self::Not(ref c) => !c.matches(context, custom, attribute_tracker),
            Self::Style(ref c) => c.matches(context, attribute_tracker),
            // Without a post-layout scroll-state snapshot, neither a feature
            // nor its negation can be resolved.
            Self::ScrollState(_) => KleeneValue::Unknown,
            Self::MozPref(ref c) => c.matches(context),
            Self::Operation(ref conditions, op) => {
                debug_assert!(!conditions.is_empty(), "We never create an empty op");
                match op {
                    Operator::And => KleeneValue::any_false(conditions.iter(), |c| {
                        c.matches(context, custom, attribute_tracker)
                    }),
                    Operator::Or => KleeneValue::any(conditions.iter(), |c| {
                        c.matches(context, custom, attribute_tracker)
                    }),
                }
            },
        }
    }

    /// For a condition that was parsed as GeneralEnclosed, try applying custom-property
    /// substitution and re-parse the result.
    fn matches_general(
        &self,
        css_text: &str,
        url_data: &UrlExtraData,
        context: &computed::Context,
        custom: &mut CustomMediaEvaluator,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        // This only applies (currently, at least) to container queries.
        if !context.in_container_query {
            return KleeneValue::Unknown;
        }

        let stylist = context
            .builder
            .stylist
            .expect("container query should provide a Stylist");

        // Parse the text as a custom-property value to identify references.
        let value = match custom_properties::SpecifiedValue::parse(
            &mut Parser::new(css_text),
            None, // TODO: what Namespaces should we pass here?
            url_data,
        ) {
            Ok(val) => val,
            Err(_) => return KleeneValue::Unknown,
        };

        // If no references, we're not going to end up with a new result, just bail out.
        if !value.has_references() {
            return KleeneValue::Unknown;
        }

        // Substitute var() functions if possible.
        let substitution_functions = custom_properties::ComputedSubstitutionFunctions::new(
            Some(context.inherited_custom_properties().clone()),
            None,
        );
        let custom_properties::SubstitutionResult { css, attr_taint } =
            match custom_properties::substitute(
                &value,
                &substitution_functions,
                stylist,
                context,
                attribute_tracker,
            ) {
                Ok(sub) => sub,
                Err(_) => return KleeneValue::Unknown,
            };

        // Re-parse the result as a query-condition, and evaluate it.
        let parser_context = ParserContext::new(
            Origin::Author,
            url_data,
            Some(CssRuleType::Container),
            ParsingMode::DEFAULT,
            QuirksMode::NoQuirks,
            /* namespaces = */ Default::default(),
            /* error_reporter = */ None,
            /* use_counters = */ None,
            attr_taint,
        );
        let result = match Self::parse(
            &parser_context,
            &mut Parser::new(&css),
            FeatureType::Container,
        ) {
            Ok(Self::GeneralEnclosed(..)) => {
                // If the result is still GeneralEnclosed, the query is unknown.
                KleeneValue::Unknown
            },
            Ok(query) => query.matches(context, custom, attribute_tracker),
            Err(_) => KleeneValue::Unknown,
        };

        result
    }

    /// Collect the attribute references in this query condition, if any.
    pub fn collect_attribute_references(&self, references: &mut AttrReferenceSet) -> bool {
        match self {
            Self::Style(c) => c.collect_attribute_references(references),
            Self::Not(c) | Self::InParens(c) => c.collect_attribute_references(references),
            Self::Operation(c, _) => c.iter().fold(false, |dynamic, c| {
                c.collect_attribute_references(references) | dynamic
            }),
            _ => false,
        }
    }
}

impl OperationParser for QueryCondition {
    /// Parse a condition in parentheses, or `<general-enclosed>`.
    ///
    /// https://drafts.csswg.org/mediaqueries/#typedef-media-in-parens
    fn parse_in_parens(
        context: &ParserContext,
        input: &mut Parser,
        feature_type: FeatureType,
    ) -> Result<Self, ParseError> {
        input.skip_whitespace();
        let start = input.position();
        let start_location = input.current_source_location();
        match *input.next()? {
            Token::ParenthesisBlock => {
                let nested = try_parse_block(context, input, start, start_location, |input| {
                    Self::parse_in_parenthesis_block(context, input, feature_type)
                });
                if let Some(nested) = nested {
                    return Ok(nested);
                }
            },
            Token::Function(ref name) => {
                match_ignore_ascii_case! { name,
                    "style" => {
                        let query = try_parse_block(context, input, start, start_location, |input| {
                            StyleQuery::parse(context, input, feature_type)
                        });
                        if let Some(query) = query {
                            return Ok(Self::Style(query));
                        }
                    },
                    "scroll-state" if feature_type == FeatureType::Container
                        && crate::pref!("layout.css.scroll-state.enabled") => {
                        let query = try_parse_block(context, input, start, start_location, |input| {
                            FeatureQuery::parse_query(context, input)
                        });
                        if let Some(query) = query {
                            return Ok(Self::ScrollState(query));
                        }
                    },
                    "-moz-pref" => {
                        let feature = try_parse_block(context, input, start, start_location, |input| {
                            MozPrefFeature::parse(context, input, feature_type)
                        });
                        if let Some(feature) = feature {
                            return Ok(Self::MozPref(feature));
                        }
                    },
                    _ => {},
                }
            },
            _ => return Err(ParseError::unexpected_token()),
        }
        input.parse_nested_block(consume_any_value)?;
        Ok(Self::GeneralEnclosed(
            input.slice_from(start).to_owned(),
            context.url_data.clone(),
        ))
    }

    fn new_not(inner: Box<Self>) -> Self {
        Self::Not(inner)
    }

    fn new_operation(conditions: Box<[Self]>, operator: Operator) -> Self {
        Self::Operation(conditions, operator)
    }
}
