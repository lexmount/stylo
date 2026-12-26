//! Coordinate the component lists on a temporary projection shared by
//! CSSOM serialization, Typed OM snapshots and presence checks.

use super::*;
use smallvec::SmallVec;

impl ComputedValues {
    pub fn with_resolved_shorthand<T>(
        &self,
        shorthand: ShorthandId,
        read: impl FnOnce(&[&PropertyDeclaration]) -> T,
    ) -> T {
        let declarations = self.resolved_shorthand_declarations(shorthand);
        read(&declarations.iter().collect::<SmallVec<[_; 10]>>())
    }

    pub fn resolved_shorthand_style_value(&self, id: ShorthandId) -> Option<StyleMapValue> {
        let declarations = self.resolved_shorthand_declarations(id);
        if !id.has_longhands_value(&declarations.iter().collect::<SmallVec<[_; 10]>>()) {
            return None;
        }
        Some(StyleMapValue::shorthand(id, declarations.into_iter()))
    }

    fn resolved_shorthand_declarations(
        &self,
        shorthand: ShorthandId,
    ) -> SmallVec<[PropertyDeclaration; 10]> {
        let mut context = crate::values::resolved::Context {
            style: self,
            for_property: PropertyId::NonCustom(shorthand.into()),
            current_longhand: None,
        };
        let mut declarations = shorthand
            .longhands()
            .map(|id| self.computed_or_resolved_declaration(id, Some(&mut context)))
            .collect::<SmallVec<[_; 10]>>();
        coordinate_lists(self, shorthand, &mut declarations);
        declarations
    }
}

/// CSSOM matches each list to its coordinating property. The declaration
/// serializer expects equal lengths, but the original longhands must keep
/// their independent lengths. Reset-only properties retain their own values.
fn coordinate_lists(
    style: &ComputedValues,
    shorthand: ShorthandId,
    declarations: &mut [crate::properties::PropertyDeclaration],
) {
    use crate::properties::PropertyDeclaration::*;

    fn cycle<T: Clone>(items: &mut crate::OwnedSlice<T>, count: usize) {
        if items.len() != count {
            *items = items.iter().cycle().take(count).cloned().collect();
        }
    }

    let count = match shorthand {
        ShorthandId::Animation => style.get_ui().animation_name_count(),
        ShorthandId::Transition => style.get_ui().transition_property_count(),
        ShorthandId::BackgroundPosition => style.get_background().background_image.0.len(),
        ShorthandId::Mask | ShorthandId::MaskPosition => style.get_svg().mask_image.0.len(),
        _ => return,
    };

    for declaration in declarations {
        match declaration {
            AnimationDuration(v) => cycle(&mut v.0, count),
            AnimationDelay(v) => cycle(&mut v.0, count),
            AnimationTimingFunction(v) => cycle(&mut v.0, count),
            AnimationIterationCount(v) => cycle(&mut v.0, count),
            AnimationDirection(v) => cycle(&mut v.0, count),
            AnimationPlayState(v) => cycle(&mut v.0, count),
            AnimationFillMode(v) => cycle(&mut v.0, count),
            TransitionDuration(v) => cycle(&mut v.0, count),
            TransitionDelay(v) => cycle(&mut v.0, count),
            TransitionTimingFunction(v) => cycle(&mut v.0, count),
            TransitionBehavior(v) => cycle(&mut v.0, count),
            BackgroundPositionX(v) => cycle(&mut v.0, count),
            BackgroundPositionY(v) => cycle(&mut v.0, count),
            MaskPositionX(v) => cycle(&mut v.0, count),
            MaskPositionY(v) => cycle(&mut v.0, count),
            MaskRepeat(v) => cycle(&mut v.0, count),
            MaskSize(v) => cycle(&mut v.0, count),
            MaskOrigin(v) => cycle(&mut v.0, count),
            MaskClip(v) => cycle(&mut v.0, count),
            MaskComposite(v) => cycle(&mut v.0, count),
            MaskMode(v) => cycle(&mut v.0, count),
            _ => {},
        }
    }
}
