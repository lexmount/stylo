/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The shared <random-key> grammar for random() and random-item().
//! <https://drafts.csswg.org/css-values-5/#random-key>

use super::Number;
use crate::parser::{Parse, ParserContext};
use crate::values::computed::{Context, ToComputedValue};
use crate::{Atom, derives::*};
use cssparser::{Parser, serialize_identifier};
use std::fmt::{self, Write};
use style_traits::{CssWriter, ParseError, ToCss};

/// A specified random key. Only a fixed base can resolve without a target.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum RandomBase {
    /// An explicit value, possibly a calculation requiring a computed context.
    Fixed(Number),
    /// A base shared between functions with the same cache name.
    Cached(Box<RandomCacheKey>),
}

/// The parts of a random cache name known before style computation.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct RandomCacheKey {
    name: Option<Atom>,
    scope: Option<Atom>,
    element_scoped: bool,
    // random-item() is substituted before the numeric expression is parsed.
    // Its auto indices and the later random() indices are independent.
    automatic_item: bool,
}

impl RandomBase {
    pub(crate) fn automatic(property: &str, index: u32, item: bool) -> Self {
        Self::Cached(Box::new(RandomCacheKey {
            name: None,
            scope: Some(Self::property_scope(property, Some(index))),
            element_scoped: true,
            automatic_item: item,
        }))
    }

    fn property_scope(property: &str, index: Option<u32>) -> Atom {
        // Nested typed attr() values are validated before the property
        // consuming the cached attribute is known. Keep the key symbolic.
        match (property, index) {
            ("", Some(_)) => Atom::from("property-index-scoped"),
            ("", None) => Atom::from("property-scoped"),
            (_, Some(i)) => Atom::from(format!("ua-{property}-{i}")),
            (_, None) => Atom::from(format!("ua-{property}")),
        }
    }

    pub(crate) fn parse(
        context: &ParserContext,
        input: &mut Parser,
        property: &str,
        index: u32,
        item: bool,
    ) -> Result<Self, ParseError> {
        if input
            .try_parse(|p| p.expect_ident_matching("fixed"))
            .is_ok()
        {
            let number = Number::parse(context, input)?;
            if number
                .get()
                .is_some_and(|value| !(0.0..=1.0).contains(&value))
            {
                return Err(ParseError::unexpected_token());
            }
            return Ok(Self::Fixed(number));
        }
        if input.try_parse(|p| p.expect_ident_matching("auto")).is_ok() {
            return Ok(Self::automatic(property, index, item));
        }
        let mut name = None;
        let mut scope = None;
        let mut element_scoped = false;
        while !input.is_exhausted() {
            let ident = input.expect_ident()?;
            if name.is_none() && ident.starts_with("--") {
                name = Some(Atom::from(ident.as_ref()));
            } else if !element_scoped && ident.eq_ignore_ascii_case("element-scoped") {
                element_scoped = true;
            } else if scope.is_none() && ident.eq_ignore_ascii_case("property-scoped") {
                scope = Some(Self::property_scope(property, None));
            } else if scope.is_none() && ident.eq_ignore_ascii_case("property-index-scoped") {
                scope = Some(Self::property_scope(property, Some(index)));
            } else if scope.is_none() && ident.starts_with("ua-") {
                scope = Some(Atom::from(ident.as_ref()));
            } else {
                return Err(ParseError::unexpected_token());
            }
        }
        if !element_scoped && name.is_none() && scope.is_none() {
            return Err(ParseError::unexpected_token());
        }
        Ok(Self::Cached(Box::new(RandomCacheKey {
            name,
            scope,
            element_scoped,
            automatic_item: false,
        })))
    }

    pub(crate) fn fixed_value(&self) -> Option<f32> {
        match self {
            Self::Fixed(number) => number.get(),
            Self::Cached(_) => None,
        }
    }

    pub(crate) fn sample(&self, context: &Context) -> f32 {
        match self {
            Self::Fixed(number) => number
                .to_computed_value(context)
                .clamp(0., 1f32.next_down()),
            Self::Cached(key) => context.sample_random(
                (&key.name, &key.scope, key.automatic_item),
                key.element_scoped,
            ),
        }
    }
}

impl ToCss for RandomBase {
    fn to_css<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        match self {
            Self::Fixed(number) => {
                dest.write_str("fixed ")?;
                number.to_css(dest)
            },
            Self::Cached(key) => {
                if let Some(name) = &key.name {
                    serialize_identifier(name.as_ref(), dest)?;
                }
                if key.element_scoped {
                    if key.name.is_some() {
                        dest.write_char(' ')?;
                    }
                    dest.write_str("element-scoped")?;
                }
                if let Some(scope) = &key.scope {
                    if key.element_scoped || key.name.is_some() {
                        dest.write_char(' ')?;
                    }
                    serialize_identifier(scope.as_ref(), dest)?;
                }
                Ok(())
            },
        }
    }
}
