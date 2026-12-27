//! Coordinate the component lists on a temporary projection shared by
//! CSSOM serialization, Typed OM snapshots and presence checks.

use super::*;
use smallvec::SmallVec;

mod background;

#[derive(Clone, Copy)]
pub(super) enum Form {
    Declarations,
    Longhands,
    Border,
    Background,
    NoImage,
}

fn shorthand_form(style: &ComputedValues, shorthand: ShorthandId) -> Option<Form> {
    use crate::values::computed::Image;
    // Computed CSSOM includes initial values such as "none" and "nowrap".
    // The specified shorthand serializers are allowed to omit those values.
    Some(match shorthand {
        ShorthandId::All => return None,
        ShorthandId::Background => {
            if style.get_background().background_image.0.is_empty() {
                return None;
            }
            Form::Background
        },
        ShorthandId::BorderImage
            if matches!(style.get_border().border_image_source, Image::None) =>
        {
            Form::NoImage
        },
        ShorthandId::WebkitMaskBoxImage
            if matches!(style.get_svg()._webkit_mask_box_image_source, Image::None) =>
        {
            Form::NoImage
        },
        ShorthandId::Border | ShorthandId::BorderBlock | ShorthandId::BorderInline => {
            uniform_border(style, shorthand).then_some(Form::Border)?
        },
        ShorthandId::FlexFlow
        | ShorthandId::Flex
        | ShorthandId::ListStyle
        | ShorthandId::Outline
        | ShorthandId::BorderTop
        | ShorthandId::BorderRight
        | ShorthandId::BorderBottom
        | ShorthandId::BorderLeft
        | ShorthandId::BorderInlineStart
        | ShorthandId::BorderInlineEnd
        | ShorthandId::BorderBlockStart
        | ShorthandId::BorderBlockEnd
        | ShorthandId::ColumnRule => Form::Longhands,
        _ => Form::Declarations,
    })
}

impl Form {
    // Keep the complete declaration set for writes, including components
    // omitted from the computed serialization.
    pub(super) fn serialize(
        self,
        id: ShorthandId,
        items: &[PropertyDeclaration],
        out: &mut CssString,
    ) -> std::fmt::Result {
        match self {
            Self::Declarations => {
                id.longhands_to_css(&items.iter().collect::<SmallVec<[_; 10]>>(), out)
            },
            Self::NoImage => out.write_str("none"),
            Self::Background => background::serialize(items, out),
            Self::Border | Self::Longhands => {
                // Uniform borders show the first width, style and color.
                let shown = if matches!(self, Self::Border) {
                    &items[..3]
                } else {
                    items
                };
                for decl in shown {
                    if matches!(
                        decl,
                        PropertyDeclaration::ColumnRuleStyle(
                            crate::values::computed::BorderStyle::None
                        )
                    ) {
                        continue;
                    }
                    if !out.is_empty() {
                        out.write_char(' ')?;
                    }
                    decl.to_css(out)?;
                }
                Ok(())
            },
        }
    }
}

impl ComputedValues {
    pub fn resolved_shorthand_css(&self, id: ShorthandId) -> CssString {
        let Some(form) = shorthand_form(self, id) else {
            return CssString::new();
        };
        // A string read needs only the visible components. Typed writes
        // also need the reset declarations and the other sides.
        if matches!(form, Form::NoImage) {
            return "none".into();
        }
        let mut text = CssString::new();
        let items = if matches!(form, Form::Border) {
            let mut context = self.shorthand_context(id);
            id.longhands()
                .take(3)
                .map(|lh| self.computed_or_resolved_declaration(lh, Some(&mut context)))
                .collect()
        } else {
            self.resolved_shorthand_declarations(id, form)
        };
        if form.serialize(id, &items, &mut text).is_err() {
            text.clear();
        }
        text
    }

    pub fn has_computed_map_shorthand(&self, id: ShorthandId) -> bool {
        if id.has_computed_value() {
            return true;
        }
        match shorthand_form(self, id) {
            None => false,
            Some(Form::Declarations) => {
                let items = self.resolved_shorthand_declarations(id, Form::Declarations);
                id.has_longhands_value(&items.iter().collect::<SmallVec<[_; 10]>>())
            },
            Some(_) => true,
        }
    }

    pub fn computed_map_shorthand(&self, id: ShorthandId) -> Option<StyleMapValue> {
        if id.has_computed_value() || id == ShorthandId::VerticalAlign {
            return Some(StyleMapValue::shorthand(
                id,
                id.longhands()
                    .map(|lh| self.computed_or_resolved_declaration(lh, None)),
                &[],
            ));
        }
        let form = shorthand_form(self, id)?;
        let items = self.resolved_shorthand_declarations(id, form);
        if matches!(form, Form::Declarations)
            && !id.has_longhands_value(&items.iter().collect::<SmallVec<[_; 10]>>())
        {
            return None;
        }
        Some(StyleMapValue::Opaque(OpaqueValue(Contents::Shorthand(
            id,
            items.into_boxed_slice(),
            form,
        ))))
    }

    fn shorthand_context(&self, shorthand: ShorthandId) -> crate::values::resolved::Context<'_> {
        crate::values::resolved::Context {
            style: self,
            for_property: PropertyId::NonCustom(shorthand.into()),
            current_longhand: None,
        }
    }

    fn resolved_shorthand_declarations(
        &self,
        shorthand: ShorthandId,
        form: Form,
    ) -> SmallVec<[PropertyDeclaration; 10]> {
        use crate::properties::shorthands::{_webkit_mask_box_image, border_image};
        if matches!(form, Form::NoImage) {
            let reset = match shorthand {
                ShorthandId::WebkitMaskBoxImage => _webkit_mask_box_image::none_declarations(),
                _ => border_image::reset_declarations(),
            };
            return reset.declarations.into_iter().collect();
        }
        let mut context = self.shorthand_context(shorthand);
        let mut declarations = shorthand
            .longhands()
            .filter(|&id| {
                shorthand != ShorthandId::Border || !id.is_longhand_of(ShorthandId::BorderImage)
            })
            .map(|id| self.computed_or_resolved_declaration(id, Some(&mut context)))
            .collect::<SmallVec<[_; 10]>>();
        if shorthand == ShorthandId::Border {
            declarations.extend(border_image::reset_declarations().declarations);
        }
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
        ShorthandId::Background | ShorthandId::BackgroundPosition => {
            style.get_background().background_image.0.len()
        },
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
            BackgroundRepeat(v) => cycle(&mut v.0, count),
            BackgroundAttachment(v) => cycle(&mut v.0, count),
            BackgroundSize(v) => cycle(&mut v.0, count),
            BackgroundOrigin(v) => cycle(&mut v.0, count),
            BackgroundClip(v) => cycle(&mut v.0, count),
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

/// Equal resolved sides can be represented by a single border shorthand.
/// In particular, currentcolor can match an explicit side color, and
/// none/hidden widths resolve to zero irrespective of their specified length.
fn uniform_border(style: &ComputedValues, shorthand: ShorthandId) -> bool {
    use crate::properties::LonghandId::*;
    use crate::values::resolved::ToResolvedValue;
    let b = style.get_border();
    let [top, right, bottom, left] = [
        (
            BorderTopWidth,
            &b.border_top_width,
            b.border_top_style,
            &b.border_top_color,
        ),
        (
            BorderRightWidth,
            &b.border_right_width,
            b.border_right_style,
            &b.border_right_color,
        ),
        (
            BorderBottomWidth,
            &b.border_bottom_width,
            b.border_bottom_style,
            &b.border_bottom_color,
        ),
        (
            BorderLeftWidth,
            &b.border_left_width,
            b.border_left_style,
            &b.border_left_color,
        ),
    ]
    .map(|(id, width, line, color)| {
        let mut context = style.shorthand_context(shorthand);
        context.current_longhand = Some(id);
        (
            width.clone().to_resolved_value(&context),
            line,
            style.resolve_color(color),
        )
    });
    if shorthand == ShorthandId::Border {
        return top == right && top == bottom && top == left;
    }
    // Either side represents the axis once the two resolved triples match.
    let horizontal = (shorthand == ShorthandId::BorderInline) != style.writing_mode.is_vertical();
    if horizontal {
        left == right
    } else {
        top == bottom
    }
}
