/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Specified values of the dynamic-range-limit property.

use super::Percentage;
use crate::OwnedSlice;
use crate::derives::*;
use crate::parser::{Parse, ParserContext};
use crate::values::computed::{Context, DynamicRangeLimit as ComputedLimit, ToComputedValue};
use cssparser::{Parser, match_ignore_ascii_case};
use style_traits::ParseError;

/// A keyword or a weighted list of limits, with the original nesting intact.
/// <https://drafts.csswg.org/css-color-hdr/#the-dynamic-range-limit-property>
#[derive(Clone, Debug, MallocSizeOf, PartialEq, SpecifiedValueInfo, ToCss, ToShmem, ToTyped)]
#[typed(skip_derive_fields)]
pub enum DynamicRangeLimit {
    /// Restrict content to the standard dynamic range.
    Standard,
    /// Use a constrained amount of HDR headroom.
    Constrained,
    /// Allow the full available dynamic range.
    NoLimit,
    /// A mixture of one or more limits.
    #[css(comma, function = "dynamic-range-limit-mix")]
    Mix(#[css(iterable)] OwnedSlice<MixItem>),
}

/// An argument of dynamic-range-limit-mix().
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub struct MixItem {
    limit: DynamicRangeLimit,
    weight: Percentage,
}

impl Parse for DynamicRangeLimit {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        Self::parse_limit(context, input, 0)
    }
}

impl DynamicRangeLimit {
    fn parse_limit(
        context: &ParserContext,
        input: &mut Parser,
        depth: u8,
    ) -> Result<Self, ParseError> {
        if let Ok(ident) = input.try_parse(|i| i.expect_ident_cloned()) {
            return match_ignore_ascii_case! { &ident,
                "standard" => Ok(Self::Standard),
                "constrained" => Ok(Self::Constrained),
                "no-limit" => Ok(Self::NoLimit),
                _ => Err(ParseError::unexpected_token()),
            };
        }
        input.expect_function_matching("dynamic-range-limit-mix")?;
        // Bound both parsing and later walks of nested mixtures.
        if depth >= 64 {
            return Err(ParseError::unexpected_token());
        }
        input.parse_nested_block(|input| {
            let items = input.parse_comma_separated(|input| {
                let leading = input
                    .try_parse(|i| Percentage::parse_zero_to_a_hundred(context, i))
                    .ok();
                let limit = Self::parse_limit(context, input, depth + 1)?;
                let weight = match leading {
                    Some(p) => p,
                    None => Percentage::parse_zero_to_a_hundred(context, input)?,
                };
                Ok(MixItem { limit, weight })
            })?;
            // Calculations may depend on the element and resolve to zero later.
            if items.iter().all(|item| item.weight.get() == Some(0.0)) {
                return Err(ParseError::unexpected_token());
            }
            Ok(Self::Mix(items.into()))
        })
    }
}

impl ToComputedValue for DynamicRangeLimit {
    type ComputedValue = ComputedLimit;

    fn to_computed_value(&self, context: &Context) -> ComputedLimit {
        match self {
            Self::Standard => ComputedLimit::STANDARD,
            Self::Constrained => ComputedLimit::CONSTRAINED,
            Self::NoLimit => ComputedLimit::NO_LIMIT,
            Self::Mix(items) => ComputedLimit::mix(items.iter().map(|item| {
                (
                    item.limit.to_computed_value(context),
                    item.weight.to_computed_value(context).0,
                )
            })),
        }
    }

    fn from_computed_value(value: &ComputedLimit) -> Self {
        let terms = [
            (Self::Standard, value.standard),
            (Self::Constrained, value.constrained),
            (Self::NoLimit, value.no_limit),
        ];
        let mut items =
            terms
                .into_iter()
                .filter(|(_, weight)| *weight > 0.0)
                .map(|(limit, weight)| MixItem {
                    limit,
                    weight: Percentage::new(weight),
                });
        let Some(first) = items.next() else {
            return Self::NoLimit;
        };
        let Some(second) = items.next() else {
            return first.limit;
        };
        Self::Mix([first, second].into_iter().chain(items).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::with_detached_style_context;
    use style_traits::ToCss;

    fn parse(css: &str) -> Option<DynamicRangeLimit> {
        with_detached_style_context(|context| {
            Parser::new(css)
                .parse_entirely(|input| DynamicRangeLimit::parse(context, input))
                .ok()
        })
    }

    #[test]
    fn specified_values_preserve_nesting_and_order() {
        let css =
            "dynamic-range-limit-mix(20% NO-LIMIT, dynamic-range-limit-mix(standard 10%) 40%)";
        assert_eq!(
            parse(css).unwrap().to_css_string(),
            "dynamic-range-limit-mix(no-limit 20%, dynamic-range-limit-mix(standard 10%) 40%)"
        );
        let calc =
            "dynamic-range-limit-mix(standard calc(50% * sign(10em - 1px)), constrained 50%)";
        assert_eq!(parse(calc).unwrap().to_css_string(), calc);
    }

    #[test]
    fn reject_invalid_weights_and_empty_mixtures() {
        for args in [
            "",
            "standard 10%,",
            "standard, no-limit 10%",
            "constrained -1%, standard 50%",
            "no-limit 101%, standard 50%",
            "no-limit 0%, standard 0%",
            "standard 80%, dynamic-range-limit-mix(no-limit 0%) 20%",
        ] {
            assert!(
                parse(&format!("dynamic-range-limit-mix({args})")).is_none(),
                "{args}"
            );
        }
        assert!(parse("dynamic-range-limit-mix(standard calc(0%))").is_some());
    }

    #[test]
    fn computed_values_normalize_each_level_and_coalesce_keywords() {
        let mix = |items: [(_, _); 3]| ComputedLimit::mix(items.into_iter());
        let inner = mix([
            (ComputedLimit::NO_LIMIT, 0.3),
            (ComputedLimit::STANDARD, 0.1),
            (ComputedLimit::CONSTRAINED, 0.0),
        ]);
        let outer = mix([
            (inner, 0.2),
            (ComputedLimit::CONSTRAINED, 0.4),
            (ComputedLimit::STANDARD, 0.4),
        ]);
        assert_eq!(
            outer.to_css_string(),
            "dynamic-range-limit-mix(standard 45%, constrained 40%, no-limit 15%)"
        );
        let single = ComputedLimit::mix([(ComputedLimit::STANDARD, 0.1)].into_iter());
        assert_eq!(single.to_css_string(), "standard");
        let zero = ComputedLimit::mix([(ComputedLimit::CONSTRAINED, 0.0)].into_iter());
        assert_eq!(zero, ComputedLimit::NO_LIMIT);
    }
}
