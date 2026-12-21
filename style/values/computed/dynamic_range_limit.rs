/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Computed values of the dynamic-range-limit property.

use crate::derives::*;
use crate::typed_om::{ToTyped, TypedValue};
use crate::values::computed::ToComputedValue;
use crate::values::specified::DynamicRangeLimit as SpecifiedLimit;
use std::fmt;
use style_traits::{CssWriter, ToCss};
use thin_vec::ThinVec;

/// Normalized contributions in CSS serialization order, independent of the display.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToResolvedValue, ToShmem)]
pub struct DynamicRangeLimit {
    pub(crate) standard: f32,
    pub(crate) constrained: f32,
    pub(crate) no_limit: f32,
}

impl DynamicRangeLimit {
    pub(crate) const STANDARD: Self = Self {
        standard: 1.0,
        constrained: 0.0,
        no_limit: 0.0,
    };
    pub(crate) const CONSTRAINED: Self = Self {
        standard: 0.0,
        constrained: 1.0,
        no_limit: 0.0,
    };
    pub(crate) const NO_LIMIT: Self = Self {
        standard: 0.0,
        constrained: 0.0,
        no_limit: 1.0,
    };

    /// Normalize each nested mixture before applying its weight in the outer one.
    pub(crate) fn mix(items: impl Iterator<Item = (Self, f32)>) -> Self {
        let (mut standard, mut constrained, mut no_limit, mut total) = (0., 0., 0., 0.);
        for (limit, weight) in items {
            let weight = f64::from(weight);
            standard += f64::from(limit.standard) * weight;
            constrained += f64::from(limit.constrained) * weight;
            no_limit += f64::from(limit.no_limit) * weight;
            total += weight;
        }
        if total == 0.0 {
            return Self::NO_LIMIT;
        }
        Self {
            standard: (standard / total) as f32,
            constrained: (constrained / total) as f32,
            no_limit: (no_limit / total) as f32,
        }
    }
}

impl ToCss for DynamicRangeLimit {
    fn to_css<W: fmt::Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        SpecifiedLimit::from_computed_value(self).to_css(dest)
    }
}

impl ToTyped for DynamicRangeLimit {
    fn to_typed(&self, dest: &mut ThinVec<TypedValue>) -> Result<(), ()> {
        SpecifiedLimit::from_computed_value(self).to_typed(dest)
    }
}
