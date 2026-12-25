/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Specified frequency values.

use crate::derives::*;
use crate::typed_om::{NumericType, ToTyped, TypedValue, UnitValue};
use cssparser::match_ignore_ascii_case;
use std::fmt::{self, Write};
use style_traits::{CssWriter, ToCss};
use thin_vec::ThinVec;

/// The unit of a `<frequency>` value.
#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq, PartialOrd, ToShmem)]
#[repr(u8)]
pub enum FrequencyUnit {
    /// `Hz`
    Hz,
    /// `kHz`
    Khz,
}

impl FrequencyUnit {
    /// Returns the frequency unit for the given string.
    #[inline]
    pub fn from_str(unit: &str) -> Result<Self, ()> {
        Ok(match_ignore_ascii_case! { unit,
            "hz" => Self::Hz,
            "khz" => Self::Khz,
             _ => return Err(())
        })
    }

    /// Returns this unit as a string.
    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hz => "hz",
            Self::Khz => "khz",
        }
    }
}

/// A frequency inside a calculation, in the canonical unit Hz.
#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq, ToShmem)]
#[repr(transparent)]
pub struct Hertz(pub f32);

impl Hertz {
    pub(crate) fn from_dimension(value: f32, unit: FrequencyUnit) -> Self {
        Self(match unit {
            FrequencyUnit::Hz => value,
            FrequencyUnit::Khz => value * 1000.,
        })
    }
}

impl ToCss for Hertz {
    fn to_css<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        self.0.to_css(dest)?;
        dest.write_str(FrequencyUnit::Hz.as_str())
    }
}

impl ToTyped for Hertz {
    fn to_typed(&self, dest: &mut ThinVec<TypedValue>) -> Result<(), ()> {
        UnitValue {
            numeric_type: NumericType::frequency(),
            value: self.0,
            unit: FrequencyUnit::Hz.as_str().into(),
        }
        .to_typed(dest)
    }
}
