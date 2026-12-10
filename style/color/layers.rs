/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The CSS Color 6 color-layers() function.

use super::{AbsoluteColor, ColorSpace};
use crate::derives::*;
use crate::values::computed::Color;
use std::fmt::{self, Write};
use style_traits::{owned_slice::OwnedSlice, CssWriter, ToCss};

/// The blend modes shared with the background-blend-mode property.
pub use crate::properties::longhands::background_blend_mode::single_value::SpecifiedValue as BlendMode;

/// Ordered colors, with the top layer first.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToAnimatedValue, ToComputedValue, ToShmem)]
pub struct ColorLayers<C> {
    /// Blend mode applied at each source-over step.
    pub blend_mode: BlendMode,
    /// Colors in their specified order.
    pub colors: OwnedSlice<C>,
}

impl<C: ToCss> ColorLayers<C> {
    pub(crate) fn write_css<W: Write>(
        &self,
        dest: &mut CssWriter<W>,
        explicit_normal: bool,
    ) -> fmt::Result {
        dest.write_str("color-layers(")?;
        if explicit_normal || self.blend_mode != BlendMode::Normal {
            self.blend_mode.to_css(dest)?;
            dest.write_str(", ")?;
        }
        for (index, color) in self.colors.iter().enumerate() {
            if index != 0 {
                dest.write_str(", ")?;
            }
            color.to_css(dest)?;
        }
        dest.write_char(')')
    }
}

impl ColorLayers<Color> {
    pub(crate) fn composite(
        &self,
        mut resolve: impl FnMut(&Color) -> Option<AbsoluteColor>,
    ) -> Option<AbsoluteColor> {
        let mut bottom_up = self.colors.iter().rev();
        let backdrop = resolve(bottom_up.next()?)?;
        bottom_up.try_fold(backdrop, |backdrop, layer| {
            Some(source_over(self.blend_mode, backdrop, resolve(layer)?))
        })
    }
}

fn source_over(mode: BlendMode, backdrop: AbsoluteColor, source: AbsoluteColor) -> AbsoluteColor {
    let sa = source.alpha().unwrap_or(0.0);
    let ba = backdrop.alpha().unwrap_or(0.0);
    if sa == 0.0 {
        return if ba == 0.0 {
            AbsoluteColor::TRANSPARENT_BLACK
        } else {
            backdrop
        };
    }
    if ba == 0.0 || (mode == BlendMode::Normal && sa == 1.0) {
        return source;
    }

    // Use gamut-clipped sRGB, matching source-over paint onto an sRGB surface.
    // The blend-mode formulas operate on normalized inputs.
    let srgb_channels = |color: AbsoluteColor| {
        let color = color.to_color_space(ColorSpace::Srgb);
        [color.c0(), color.c1(), color.c2()].map(|channel| {
            channel
                .filter(|value| value.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
        })
    };
    let foreground = srgb_channels(source);
    let background = srgb_channels(backdrop);
    let alpha = sa + ba * (1.0 - sa);
    let blend = blend_rgb(mode, background, foreground);
    let channels = std::array::from_fn(|i| {
        (foreground[i] * (sa * (1.0 - ba))
            + background[i] * (ba * (1.0 - sa))
            + blend[i] * (sa * ba))
            / alpha
    });
    let [red, green, blue] = channels;
    AbsoluteColor::new(ColorSpace::Srgb, red, green, blue, alpha)
}

fn blend_rgb(mode: BlendMode, backdrop: [f32; 3], source: [f32; 3]) -> [f32; 3] {
    match mode {
        BlendMode::Hue => set_luminosity(
            set_saturation(source, saturation(backdrop)),
            luminosity(backdrop),
        ),
        BlendMode::Saturation => set_luminosity(
            set_saturation(backdrop, saturation(source)),
            luminosity(backdrop),
        ),
        BlendMode::Color => set_luminosity(source, luminosity(backdrop)),
        BlendMode::Luminosity => set_luminosity(backdrop, luminosity(source)),
        _ => std::array::from_fn(|i| blend_channel(mode, backdrop[i], source[i])),
    }
}

fn blend_channel(mode: BlendMode, b: f32, s: f32) -> f32 {
    match mode {
        BlendMode::Normal => s,
        BlendMode::Multiply => b * s,
        BlendMode::Screen => b + s - b * s,
        BlendMode::Overlay => hard_light(s, b),
        BlendMode::Darken => b.min(s),
        BlendMode::Lighten => b.max(s),
        BlendMode::ColorDodge if b == 0.0 => 0.0,
        BlendMode::ColorDodge if s == 1.0 => 1.0,
        BlendMode::ColorDodge => (b / (1.0 - s)).min(1.0),
        BlendMode::ColorBurn if b == 1.0 => 1.0,
        BlendMode::ColorBurn if s == 0.0 => 0.0,
        BlendMode::ColorBurn => 1.0 - ((1.0 - b) / s).min(1.0),
        BlendMode::HardLight => hard_light(b, s),
        BlendMode::SoftLight if s <= 0.5 => b - (1.0 - 2.0 * s) * b * (1.0 - b),
        BlendMode::SoftLight => {
            let d = if b <= 0.25 {
                ((16.0 * b - 12.0) * b + 4.0) * b
            } else {
                b.sqrt()
            };
            b + (2.0 * s - 1.0) * (d - b)
        },
        BlendMode::Difference => (b - s).abs(),
        BlendMode::Exclusion => b + s - 2.0 * b * s,
        _ => unreachable!("only separable blend modes use a single channel"),
    }
}

fn hard_light(backdrop: f32, source: f32) -> f32 {
    if source <= 0.5 {
        2.0 * backdrop * source
    } else {
        1.0 - 2.0 * (1.0 - backdrop) * (1.0 - source)
    }
}

fn luminosity([r, g, b]: [f32; 3]) -> f32 {
    0.30 * r + 0.59 * g + 0.11 * b
}

fn saturation([r, g, b]: [f32; 3]) -> f32 {
    r.max(g).max(b) - r.min(g).min(b)
}

fn set_luminosity(color: [f32; 3], target: f32) -> [f32; 3] {
    let difference = target - luminosity(color);
    let mut adjusted = color.map(|channel| channel + difference);
    let [r, g, b] = adjusted;
    let luminance = luminosity(adjusted);
    let minimum = r.min(g).min(b);
    let maximum = r.max(g).max(b);
    if minimum < 0.0 {
        adjusted = adjusted
            .map(|channel| luminance + (channel - luminance) * luminance / (luminance - minimum));
    }
    if maximum > 1.0 {
        adjusted = adjusted.map(|channel| {
            luminance + (channel - luminance) * (1.0 - luminance) / (maximum - luminance)
        });
    }
    adjusted
}

fn set_saturation(color: [f32; 3], target: f32) -> [f32; 3] {
    let mut order = [0, 1, 2];
    order.sort_by(|&a, &b| color[a].total_cmp(&color[b]));
    let [min, mid, max] = order;
    let mut adjusted = [0.0; 3];
    if color[max] > color[min] {
        adjusted[mid] = (color[mid] - color[min]) * target / (color[max] - color[min]);
        adjusted[max] = target;
    }
    adjusted
}
