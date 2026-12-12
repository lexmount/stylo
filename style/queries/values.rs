/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Common feature values between media and container features.

use crate::derives::*;
use crate::media_queries::MediaType;
use crate::values::computed::Context;
use app_units::Au;
use euclid::default::Size2D;

/// The orientation media / container feature.
/// https://drafts.csswg.org/mediaqueries-5/#orientation
/// https://drafts.csswg.org/css-contain-3/#orientation
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Orientation {
    Portrait,
    Landscape,
}

impl Orientation {
    /// A helper to evaluate a orientation query given a generic size getter.
    pub fn eval(size: Size2D<Au>, value: Option<Self>) -> bool {
        let query_orientation = match value {
            Some(v) => v,
            None => return true,
        };

        // Per spec, square viewports should be 'portrait'
        let is_landscape = size.width > size.height;
        match query_orientation {
            Self::Landscape => is_landscape,
            Self::Portrait => !is_landscape,
        }
    }
}

/// Values for the prefers-color-scheme media feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, PartialEq, ToCss)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum PrefersColorScheme {
    Light,
    Dark,
}

/// Values for the inverted-colors media feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
pub(crate) enum InvertedColors {
    None,
    Inverted,
}

impl InvertedColors {
    pub(crate) fn eval(inverted: bool, value: Option<Self>) -> bool {
        match value {
            Some(Self::None) => !inverted,
            Some(Self::Inverted) | None => inverted,
        }
    }
}

/// Values for the block-axis overflow media feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, PartialEq, ToCss)]
#[repr(u8)]
pub(crate) enum OverflowBlock {
    None,
    Scroll,
    Paged,
}

/// https://drafts.csswg.org/mediaqueries-4/#overflow-block
pub(crate) fn eval_overflow_block(context: &Context, value: Option<OverflowBlock>) -> bool {
    let overflow = if context.device().media_type() == MediaType::print() {
        OverflowBlock::Paged
    } else {
        OverflowBlock::Scroll
    };
    value.is_none_or(|value| value == overflow)
}

/// Values for the inline-axis overflow media feature.
#[derive(Clone, Copy, Debug, FromPrimitive, Parse, ToCss)]
#[repr(u8)]
pub(crate) enum OverflowInline {
    None,
    Scroll,
}

/// https://drafts.csswg.org/mediaqueries-4/#overflow-inline
pub(crate) fn eval_overflow_inline(context: &Context, value: Option<OverflowInline>) -> bool {
    let scrolling = context.device().media_type() != MediaType::print();
    match value {
        Some(OverflowInline::None) => !scrolling,
        Some(OverflowInline::Scroll) | None => scrolling,
    }
}
