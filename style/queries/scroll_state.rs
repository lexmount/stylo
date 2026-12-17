/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Scroll-state container query features.
//! https://drafts.csswg.org/css-conditional-5/#scroll-state-query

use crate::derives::*;
use crate::parser::{Parse, ParserContext};
use cssparser::Parser;
use std::fmt::{self, Write};
use style_traits::{CssWriter, ParseError, ToCss};

#[derive(Clone, Copy, Debug, MallocSizeOf, Parse, PartialEq, ToCss, ToShmem)]
enum FeatureName {
    Stuck,
    Snapped,
    Scrollable,
    Scrolled,
}

#[derive(Clone, Copy, Debug, MallocSizeOf, Parse, PartialEq, ToCss, ToShmem)]
enum FeatureValue {
    None,
    Top,
    Right,
    Bottom,
    Left,
    BlockStart,
    BlockEnd,
    InlineStart,
    InlineEnd,
    X,
    Y,
    Block,
    Inline,
    Both,
}

impl FeatureName {
    fn accepts(self, value: FeatureValue) -> bool {
        use FeatureValue::*;
        match value {
            None => true,
            Top | Right | Bottom | Left | BlockStart | BlockEnd | InlineStart | InlineEnd => {
                self != Self::Snapped
            },
            X | Y | Block | Inline => self != Self::Stuck,
            Both => self == Self::Snapped,
        }
    }
}

/// A scroll-state feature in boolean or plain form.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct ScrollStateFeature {
    name: FeatureName,
    value: Option<FeatureValue>,
}

impl Parse for ScrollStateFeature {
    fn parse(_: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let name = FeatureName::parse(input)?;
        let value = if input.try_parse(|i| i.expect_colon()).is_ok() {
            let value = FeatureValue::parse(input)?;
            if !name.accepts(value) {
                return Err(ParseError::unexpected_token());
            }
            Some(value)
        } else {
            None
        };
        Ok(Self { name, value })
    }
}

impl ToCss for ScrollStateFeature {
    fn to_css<W: fmt::Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        self.name.to_css(dest)?;
        if let Some(value) = self.value {
            dest.write_str(": ")?;
            value.to_css(dest)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moli_declaration_block::with_detached_style_context;
    use crate::queries::condition::FeatureQuery;

    fn parse(value: &str) -> Option<String> {
        with_detached_style_context(|context| {
            Parser::new(value)
                .parse_entirely(|input| {
                    FeatureQuery::<ScrollStateFeature>::parse_query(context, input)
                })
                .ok()
                .map(|query| query.to_css_string())
        })
    }

    #[test]
    fn scroll_state_features_and_boolean_conditions() {
        for (input, expected) in [
            ("STUCK", "stuck"),
            ("(FUTURE) OR (stuck: TOP)", "(FUTURE) or (stuck: top)"),
            ("NOT Future( AbC )", "not Future( AbC )"),
            ("(Stuck:INLINE-start)", "(stuck: inline-start)"),
            ("snaPPed: BOTH", "snapped: both"),
            (
                "(scrolled: X) OR (scrollable: block-END)",
                "(scrolled: x) or (scrollable: block-end)",
            ),
            (
                "NOT ((stuck:top) AND (snapped:inline))",
                "not ((stuck: top) and (snapped: inline))",
            ),
            (
                "(OTHER:ZZ) and (SCROLLED:NONE)",
                "(OTHER:ZZ) and (scrolled: none)",
            ),
        ] {
            assert_eq!(parse(input).as_deref(), Some(expected), "{input}");
            assert_eq!(parse(expected).as_deref(), Some(expected), "{expected}");
        }
    }

    #[test]
    fn scroll_state_features_reject_incompatible_values() {
        for invalid in [
            "stuck: x",
            "stuck: both",
            "snapped: left",
            "snapped: block-start",
            "scrollable: both",
            "scrolled: both",
            "stuck:",
            "scrolled: right bottom",
            "other: none",
            "not stuck",
            "(stuck) and (snapped) or (scrollable)",
        ] {
            assert!(parse(invalid).is_none(), "{invalid}");
        }
    }
}
