/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The restyle damage is a hint that tells layout which kind of operations may
//! be needed in presence of incremental style changes.

use bitflags::Flags;

use crate::computed_values::isolation::T as Isolation;
use crate::computed_values::mix_blend_mode::T as MixBlendMode;
use crate::computed_values::transform_style::T as TransformStyle;
use crate::computed_values::visibility::T as Visibility;
use crate::dom::TElement;
use crate::matching::{StyleChange, StyleDifference};
use crate::properties::{
    ComputedValues, inherited_style_structs_differ, reset_style_structs_differ,
    restyle_damage_rebuild_box, restyle_damage_rebuild_stacking_context,
    restyle_damage_recalculate_overflow, restyle_damage_repaint, style_structs,
};
use crate::values::computed::Perspective;
use crate::values::computed::basic_shape::ClipPath;
use crate::values::generics::transform::{GenericRotate, GenericScale, GenericTranslate};
use std::fmt;

bitflags! {
    /// Major phases of layout that need to be run due to the damage to a node during restyling. In
    /// addition to the 4 bytes used for that, the rest of the `u16` is exposed as an extension point
    /// for users of the crate to add their own custom types of damage that correspond to the
    /// layout system they are implementing.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ServoRestyleDamage: u16 {
        /// Repaint the node itself.
        ///
        /// Propagates both up and down the flow tree.
        const REPAINT = 0b0001;

        /// Rebuilds the stacking contexts.
        ///
        /// Propagates both up and down the flow tree.
        const REBUILD_STACKING_CONTEXT = 0b0011;

        /// Recalculates the scrollable overflow.
        ///
        /// Propagates both up and down the flow tree.
        const RECALCULATE_OVERFLOW = 0b0111;

        /// Any other type of damage, which requires running layout again.
        ///
        /// Propagates both up and down the flow tree.
        const RELAYOUT = 0b1111;
    }
}

malloc_size_of::malloc_size_of_is_0!(ServoRestyleDamage);

impl ServoRestyleDamage {
    /// Compute the `StyleDifference` (including the appropriate restyle damage)
    /// for a given style change between `old` and `new`.
    pub fn compute_style_difference<E: TElement>(
        old: &ComputedValues,
        new: &ComputedValues,
    ) -> StyleDifference {
        if std::ptr::eq(old, new) {
            return StyleDifference {
                damage: ServoRestyleDamage::empty(),
                change: StyleChange::Unchanged,
            };
        }

        let mut damage = compute_damage(old, new);
        if damage.contains(ServoRestyleDamage::RELAYOUT) {
            damage |= E::compute_layout_damage(old, new);
        }

        let change = compute_style_change(old, new);
        if matches!(
            change,
            StyleChange::Changed {
                custom_properties_changed: true,
                ..
            }
        ) {
            // Paint worklets may depend on custom properties, so if they have changed we should repaint.
            damage.insert(ServoRestyleDamage::REPAINT);
        }

        StyleDifference { damage, change }
    }

    /// Returns a bitmask indicating that the frame needs to be reconstructed.
    pub fn reconstruct() -> ServoRestyleDamage {
        // There's no way of knowing what kind of damage system the embedder will use, but part of
        // this interface is that a fully saturated restyle damage means to rebuild everything.
        ServoRestyleDamage::from_bits_retain(<ServoRestyleDamage as Flags>::Bits::MAX)
    }
}

fn compute_style_change(old: &ComputedValues, new: &ComputedValues) -> StyleChange {
    let old_custom_props = old.custom_properties();
    let new_custom_props = new.custom_properties();
    let inherited_custom_properties_changed =
        old_custom_props.inherited != new_custom_props.inherited;
    let custom_properties_changed = inherited_custom_properties_changed
        || old_custom_props.non_inherited != new_custom_props.non_inherited;
    let inherited_changed =
        inherited_custom_properties_changed || inherited_style_structs_differ(old, new);

    if inherited_changed || custom_properties_changed || reset_style_structs_differ(old, new) {
        StyleChange::Changed {
            reset_only: !inherited_changed,
            custom_properties_changed,
        }
    } else {
        StyleChange::Unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invalidation::element::restyle_hints::RestyleHint;
    use crate::properties::longhands::transition_duration;
    use crate::values::computed::{TextDecorationLine, Time};
    use servo_arc::Arc;

    fn initial_style() -> Arc<ComputedValues> {
        ComputedValues::initial_values_with_font_override(style_structs::Font::initial_values())
    }

    #[test]
    fn reset_change_only_recascades_explicit_inheritance() {
        let old = initial_style();
        let mut new = old.clone();
        let mut durations = transition_duration::get_initial_value();
        durations.0[0] = Time::from_seconds(2.);
        Arc::make_mut(&mut new)
            .mutate_ui()
            .set_transition_duration(durations);

        let difference = StyleDifference {
            damage: compute_damage(&old, &new),
            change: compute_style_change(&old, &new),
        };
        let expected = if cfg!(feature = "moli") {
            ServoRestyleDamage::REPAINT
        } else {
            ServoRestyleDamage::RELAYOUT
        };
        assert_eq!(difference.damage, expected);
        assert!(matches!(
            difference.change,
            StyleChange::Changed {
                reset_only: true,
                ..
            }
        ));
        let hint = difference.child_restyle_hint(&old, &new, false);
        assert!(hint.contains(RestyleHint::RECASCADE_SELF_IF_INHERIT_RESET_STYLE));
        assert!(!hint.contains(RestyleHint::RECASCADE_SELF));
    }

    #[test]
    fn text_decoration_preserves_stronger_damage() {
        let old = initial_style();
        let mut new = old.clone();
        let new = Arc::make_mut(&mut new);
        new.mutate_text()
            .set_text_decoration_line(TextDecorationLine::UNDERLINE);
        let expected = if cfg!(feature = "moli") {
            ServoRestyleDamage::REPAINT
        } else {
            ServoRestyleDamage::RECALCULATE_OVERFLOW
        };
        assert_eq!(compute_damage(&old, new), expected);

        new.mutate_effects().set_opacity(0.5);
        assert_eq!(
            compute_damage(&old, new),
            expected | ServoRestyleDamage::REBUILD_STACKING_CONTEXT
        );

        new.mutate_border()
            .set_border_top_style(crate::computed_values::border_top_style::T::Solid);
        assert_eq!(compute_damage(&old, new), ServoRestyleDamage::RELAYOUT);
    }

    #[test]
    fn moli_border_color_only_repaints() {
        let old = initial_style();
        let mut new = old.clone();
        Arc::make_mut(&mut new)
            .mutate_border()
            .set_border_top_color(crate::values::computed::Color::WHITE);
        let expected = if cfg!(feature = "moli") {
            ServoRestyleDamage::REPAINT
        } else {
            ServoRestyleDamage::RELAYOUT
        };
        assert_eq!(compute_damage(&old, &new), expected);

        Arc::make_mut(&mut new)
            .mutate_border()
            .set_border_top_style(crate::computed_values::border_top_style::T::Solid);
        assert_eq!(compute_damage(&old, &new), ServoRestyleDamage::RELAYOUT);
    }

    #[test]
    fn transform_boundary_keeps_simultaneous_layout_damage() {
        let old = initial_style();
        let mut new = old.clone();
        let new = Arc::make_mut(&mut new);
        new.mutate_box().set_scale(GenericScale::Scale(2., 2., 1.));
        let expected = if cfg!(feature = "moli") {
            ServoRestyleDamage::RECALCULATE_OVERFLOW
        } else {
            ServoRestyleDamage::RELAYOUT
        };
        assert_eq!(compute_damage(&old, new), expected);
        assert_eq!(compute_damage(new, &old), expected);

        new.mutate_border()
            .set_border_top_style(crate::computed_values::border_top_style::T::Solid);
        assert_eq!(compute_damage(&old, new), ServoRestyleDamage::RELAYOUT);
    }

    #[test]
    fn filter_boundaries_preserve_containing_block_and_layout_checks() {
        use crate::values::computed::Filter;
        use crate::values::generics::NonNegative;

        // Opacity already establishes stacking. Adding a filter can still
        // change the containing block for positioned children.
        let mut old = initial_style();
        Arc::make_mut(&mut old).mutate_effects().set_opacity(0.5);
        for backdrop in [false, true] {
            let set_filter = |style: &mut Arc<ComputedValues>, value| {
                let effects = Arc::make_mut(style).mutate_effects();
                let filters = vec![Filter::Brightness(NonNegative(value))];
                if backdrop {
                    effects.backdrop_filter.0 = filters.into();
                } else {
                    effects.filter.0 = filters.into();
                }
            };
            let mut new = old.clone();
            set_filter(&mut new, 0.6);
            let expected = if cfg!(feature = "moli") {
                ServoRestyleDamage::REBUILD_STACKING_CONTEXT
            } else {
                ServoRestyleDamage::RELAYOUT
            };
            assert_eq!(compute_damage(&old, &new), expected);
            assert_eq!(compute_damage(&new, &old), expected);

            let previous = new.clone();
            set_filter(&mut new, 0.8);
            let expected = if backdrop && !cfg!(feature = "moli") {
                ServoRestyleDamage::RELAYOUT
            } else {
                ServoRestyleDamage::REPAINT
            };
            assert_eq!(compute_damage(&previous, &new), expected);
            Arc::make_mut(&mut new)
                .mutate_border()
                .set_border_top_style(crate::computed_values::border_top_style::T::Solid);
            assert_eq!(compute_damage(&old, &new), ServoRestyleDamage::RELAYOUT);
        }
    }

    #[test]
    fn inherited_change_recascades_children() {
        let old = initial_style();
        let mut new = old.clone();
        Arc::make_mut(&mut new)
            .mutate_inherited_box()
            .set_visibility(Visibility::Hidden);

        let difference = StyleDifference {
            damage: compute_damage(&old, &new),
            change: compute_style_change(&old, &new),
        };
        let expected = if cfg!(feature = "moli") {
            ServoRestyleDamage::REPAINT
        } else {
            ServoRestyleDamage::RELAYOUT
        };
        assert_eq!(difference.damage, expected);
        assert_eq!(compute_damage(&new, &old), expected);
        let mut collapsed = new.clone();
        Arc::make_mut(&mut collapsed)
            .mutate_inherited_box()
            .set_visibility(Visibility::Collapse);
        assert_eq!(
            compute_damage(&new, &collapsed),
            ServoRestyleDamage::RELAYOUT
        );
        assert_eq!(
            compute_damage(&collapsed, &old),
            ServoRestyleDamage::RELAYOUT
        );
        assert!(matches!(
            difference.change,
            StyleChange::Changed {
                reset_only: false,
                ..
            }
        ));
        assert!(
            difference
                .child_restyle_hint(&old, &new, false)
                .contains(RestyleHint::RECASCADE_SELF)
        );
    }
}

impl Default for ServoRestyleDamage {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Display for ServoRestyleDamage {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        let mut first_elem = true;

        let to_iter = [
            (ServoRestyleDamage::REPAINT, "Repaint"),
            (
                ServoRestyleDamage::REBUILD_STACKING_CONTEXT,
                "Rebuild stacking context",
            ),
            (
                ServoRestyleDamage::RECALCULATE_OVERFLOW,
                "Recalculate overflow",
            ),
            (ServoRestyleDamage::RELAYOUT, "Relayout"),
        ];

        for &(damage, damage_str) in &to_iter {
            if self.contains(damage) {
                if !first_elem {
                    write!(f, " | ")?;
                }
                write!(f, "{}", damage_str)?;
                first_elem = false;
            }
        }

        if first_elem {
            write!(f, "NoDamage")?;
        }

        Ok(())
    }
}

fn augmented_restyle_damage_rebuild_box(old: &ComputedValues, new: &ComputedValues) -> bool {
    let old_box = old.get_box();
    let new_box = new.get_box();
    restyle_damage_rebuild_box(old, new)
        || old_box.original_display != new_box.original_display
        || if cfg!(feature = "moli") {
            // Ordinary visibility changes preserve geometry. Collapsing a
            // table track or flex item can change the sizes of other boxes.
            (old.clone_visibility() == Visibility::Collapse)
                != (new.clone_visibility() == Visibility::Collapse)
        } else {
            old_box.has_transform_or_perspective() != new_box.has_transform_or_perspective()
                || old.get_effects().filter.0.is_empty() != new.get_effects().filter.0.is_empty()
        }
}

fn augmented_restyle_damage_rebuild_stacking_context(
    old: &ComputedValues,
    new: &ComputedValues,
) -> bool {
    // Moli checks actual positioned descendants in the retained box tree.
    // That check is needed even when another effect already forces stacking.
    let has_filter = |style: &ComputedValues| {
        let effects = style.get_effects();
        !effects.filter.0.is_empty() || !effects.backdrop_filter.0.is_empty()
    };
    restyle_damage_rebuild_stacking_context(old, new)
        || old.guarantees_stacking_context() != new.guarantees_stacking_context()
        || (cfg!(feature = "moli") && has_filter(old) != has_filter(new))
}

fn compute_damage(old: &ComputedValues, new: &ComputedValues) -> ServoRestyleDamage {
    // Damage flags higher up the if-else chain imply damage flags lower down the if-else chain,
    // so we can skip the diffing process for later flags if an earlier flag is true
    if augmented_restyle_damage_rebuild_box(old, new) {
        ServoRestyleDamage::RELAYOUT
    } else if restyle_damage_recalculate_overflow(old, new) {
        ServoRestyleDamage::RECALCULATE_OVERFLOW
    } else if augmented_restyle_damage_rebuild_stacking_context(old, new) {
        ServoRestyleDamage::REBUILD_STACKING_CONTEXT
    } else if restyle_damage_repaint(old, new) {
        ServoRestyleDamage::REPAINT
    } else {
        ServoRestyleDamage::empty()
    }
}

impl ComputedValues {
    /// Some properties establish a stacking context when they are set to a non-initial value.
    /// In that case, the damage is only set to `ServoRestyleDamage::REPAINT` because we don't
    /// need to rebuild stacking contexts when the style changes between different non-initial
    /// values. This function checks whether any of these properties is set to a value that
    /// guarantees a stacking context, so that we only do the work when this changes.
    /// Note that it's still possible to establish a stacking context when this returns false.
    pub fn guarantees_stacking_context(&self) -> bool {
        self.get_effects().opacity != 1.0
            || self.get_effects().mix_blend_mode != MixBlendMode::Normal
            || self.get_svg().clip_path != ClipPath::None
            || self.get_box().isolation == Isolation::Isolate
    }
}

impl style_structs::Box {
    /// Whether there is a non-default transform or perspective style set
    pub fn has_transform_or_perspective(&self) -> bool {
        !self.transform.0.is_empty()
            || self.scale != GenericScale::None
            || self.rotate != GenericRotate::None
            || self.translate != GenericTranslate::None
            || self.perspective != Perspective::None
            || self.transform_style == TransformStyle::Preserve3d
    }
}
