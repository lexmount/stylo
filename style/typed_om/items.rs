/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Borrowed, independently reifiable items of a specified or computed property.

use super::{FirstValue, ToTyped, TypedValue, TypedValueList};
use crate::properties_and_values::value::{ComputedValue, ComputedValueComponent, ValueInner};
use std::ops::ControlFlow;
use style_traits::ToCss;
use thin_vec::ThinVec;

/// An item at a Typed OM list boundary. A consumer can defer serialization
/// until it knows it cannot expose a property-agnostic value.
pub trait StyleItem {
    /// Reify this item only if the complete item has one representation.
    fn reify(&self) -> Option<TypedValue>;

    /// Serialize the original item, including any internal separators.
    fn css_text(&self) -> String;
}

impl<T: ToTyped + ToCss> StyleItem for T {
    fn reify(&self) -> Option<TypedValue> {
        let mut value = FirstValue::default();
        self.to_typed(&mut value).ok()?;
        if value.count != 1 {
            return None;
        }
        value.first
    }

    fn css_text(&self) -> String {
        self.to_css_string()
    }
}

/// An item whose property grammar is compound even when its storage is
/// currently a single scalar. Keep the item's original CSSOM spelling.
pub(crate) struct OpaqueItem<'a>(pub &'a dyn StyleItem);

impl StyleItem for OpaqueItem<'_> {
    fn reify(&self) -> Option<TypedValue> {
        None
    }

    fn css_text(&self) -> String {
        self.0.css_text()
    }
}

/// Return `Break(())` to avoid visiting subsequent list items.
pub type StyleItemVisitor<'a> = dyn FnMut(&dyn StyleItem) -> ControlFlow<()> + 'a;

impl TypedValueList {
    /// Adapter for callers of the original all-or-nothing list API. Consume
    /// the same logical boundaries as the streaming visitors.
    pub(crate) fn collect_items(
        walk: impl FnOnce(&mut StyleItemVisitor<'_>) -> ControlFlow<()>,
    ) -> Option<Self> {
        let mut values = ThinVec::new();
        walk(&mut |item| {
            let Some(value) = item.reify() else {
                return ControlFlow::Break(());
            };
            values.push(value);
            ControlFlow::Continue(())
        })
        .continue_value()?;
        Some(Self { values })
    }
}

/// A list without explicit members can represent a keyword such as none.
pub(crate) fn visit_list<T: StyleItem>(
    list: &dyn StyleItem,
    members: &[T],
    visit: &mut StyleItemVisitor<'_>,
) -> ControlFlow<()> {
    if members.is_empty() {
        return visit(list);
    }
    members.iter().try_for_each(|item| visit(item))
}

impl ComputedValue {
    /// Visit the computed components selected by the registration syntax.
    /// Universal syntax has a single unparsed value, even for an empty token stream.
    pub fn visit_computed_items(&self, visit: &mut StyleItemVisitor<'_>) -> ControlFlow<()> {
        match &self.v {
            ValueInner::Universal(tokens) => visit(&**tokens),
            ValueInner::Component(value) => visit(value),
            ValueInner::List(list) => list.components.iter().try_for_each(|value| visit(value)),
        }
    }
}

impl ToTyped for ComputedValueComponent {
    fn to_typed(&self, dest: &mut dyn crate::typed_om::TypedValueSink) -> Result<(), ()> {
        match self {
            Self::Length(value) => value.to_typed(dest),
            Self::Number(value) => value.to_typed(dest),
            Self::Percentage(value) => value.to_typed(dest),
            Self::LengthPercentage(value) => value.to_typed(dest),
            Self::Integer(value) => value.to_typed(dest),
            Self::Angle(value) => value.to_typed(dest),
            Self::Time(value) => value.to_typed(dest),
            Self::Resolution(value) => value.to_typed(dest),
            Self::Image(value) => value.to_typed(dest),
            Self::CustomIdent(value) => value.to_typed(dest),
            Self::TransformFunction(value) => value.to_typed(dest),
            Self::TransformList(list) => {
                use crate::values::generics::transform::ToTransformComponent;
                // A <transform-list> is one CSSTransformValue even when the
                // registered syntax stores several <transform-function>s.
                let mut components = ThinVec::new();
                for item in list.components.iter() {
                    let Self::TransformFunction(transform) = item else {
                        return Err(());
                    };
                    for op in transform.0.iter() {
                        op.to_transform_component(&mut components)?;
                    }
                }
                if components.is_empty() {
                    return Err(());
                }
                dest.push(TypedValue::Transform(components));
                Ok(())
            },
            Self::Color(_) | Self::String(_) | Self::Url(_) => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::properties::{ComputedValues, LonghandId, style_structs};
    use crate::typed_om::NumericValue;
    use crate::values::computed::background::BackgroundSize;
    use crate::values::computed::{Length, LengthPercentage};
    use crate::values::generics::NonNegative;
    use crate::values::generics::length::LengthPercentageOrAuto::{Auto, LengthPercentage as Size};
    use servo_arc::Arc;

    fn initial_style() -> Arc<ComputedValues> {
        ComputedValues::initial_values_with_font_override(style_structs::Font::initial_values())
    }

    #[test]
    fn first_value_and_list_sinks_preserve_rollback_and_cardinality() {
        use super::super::{KeywordValue, TypedValueSink};
        let keyword = |s: &str| TypedValue::Keyword(KeywordValue(s.into()));
        let mut first = FirstValue::default();
        let mut list = ThinVec::new();
        for sink in [&mut first as &mut dyn TypedValueSink, &mut list] {
            let start = sink.checkpoint();
            sink.push(keyword("one"));
            let previous = sink.checkpoint();
            sink.push(keyword("two"));
            sink.truncate(previous);
            assert_eq!(sink.checkpoint(), 1);
            sink.truncate(start);
            assert_eq!(sink.checkpoint(), 0);
            sink.push(keyword("three"));
        }
        assert!(matches!(first.first, Some(TypedValue::Keyword(k)) if k.0 == "three"));
        assert!(matches!(&list[..], [TypedValue::Keyword(k)] if k.0 == "three"));
    }

    #[test]
    fn property_lists_use_the_same_item_boundaries_as_visitors() {
        use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};
        let style = initial_style();
        let list = style
            .property_value_to_typed_value_list(LonghandId::Width)
            .unwrap();
        assert!(matches!(&list.values[..], [TypedValue::Keyword(k)] if k.0 == "auto"));
        with_detached_style_context(|context| {
            for (text, expected) in [("10px, cover", Some(2)), ("10px 5px, cover", None)] {
                let property =
                    ParsedCssomProperty::parse("background-size", text, false, context).unwrap();
                let mut block = crate::properties::PropertyDeclarationBlock::new();
                let id = property.property().clone();
                property.append_to_declaration_list(&mut block);
                let list = block.property_value_to_typed_value_list(&id).unwrap();
                assert_eq!(list.map(|l| l.values.len()), expected);
            }
        });
    }

    #[test]
    fn computed_colors_are_snapshots_of_the_foreground() {
        let style = initial_style();
        for id in [
            LonghandId::BorderLeftColor,
            LonghandId::BorderInlineStartColor,
            LonghandId::CaretColor,
            LonghandId::OutlineColor,
        ] {
            let _ = style.visit_computed_items(id, &mut |item| {
                assert!(item.reify().is_none(), "{id:?}");
                assert_eq!(item.css_text(), "rgb(0, 0, 0)", "{id:?}");
                ControlFlow::Continue(())
            });
        }
        assert!(style.clone_border_left_color().is_currentcolor());
        let _ = style.visit_computed_items(LonghandId::AccentColor, &mut |item| {
            assert!(matches!(item.reify(), Some(TypedValue::Keyword(k)) if k.0 == "auto"));
            ControlFlow::Continue(())
        });
    }

    #[test]
    fn single_stored_components_keep_their_property_grammar() {
        use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};
        static_prefs::set_pref!("layout.columns.enabled", true);
        static_prefs::set_pref!("layout.css.zoom.enabled", true);
        let style = initial_style();
        with_detached_style_context(|context| {
            for (name, css, specified, computed) in [
                ("zoom", "50%", false, false),
                ("column-rule-width", "2px", true, false),
                ("column-rule-style", "solid", true, false),
                ("transition-property", "all", false, true),
                ("transition-property", "width", false, true),
                ("transition-property", "none", true, true),
                ("transition-property", "--custom", true, true),
            ] {
                let parsed = ParsedCssomProperty::parse(name, css, false, context).unwrap();
                let _ = parsed.visit_specified_items(&mut |item| {
                    assert_eq!(item.reify().is_some(), specified, "{name}: {css}");
                    assert_eq!(item.css_text(), css);
                    ControlFlow::Continue(())
                });
                let id = parsed.property().longhand_id().unwrap();
                let _ = style.visit_computed_items(id, &mut |item| {
                    assert_eq!(item.reify().is_some(), computed, "{name}");
                    ControlFlow::Continue(())
                });
            }
        });
    }

    #[test]
    fn shadow_lists_resolve_only_the_color_and_remain_one_item() {
        use crate::values::computed::Color;
        use crate::values::computed::effects::{BoxShadow, SimpleShadow};
        let mut style = initial_style();
        let shadow = SimpleShadow {
            color: Color::currentcolor(),
            horizontal: Length::new(3.),
            vertical: Length::new(4.),
            blur: NonNegative(Length::new(5.)),
        };
        let mut boxes = style.clone_box_shadow();
        boxes.0 = vec![BoxShadow {
            base: shadow.clone(),
            spread: Length::new(6.),
            inset: true,
        }]
        .into_iter()
        .collect();
        let mut text = style.clone_text_shadow();
        text.0 = crate::ArcSlice::from_iter([shadow.clone(), shadow].into_iter());
        Arc::make_mut(&mut style)
            .mutate_effects()
            .set_box_shadow(boxes);
        Arc::make_mut(&mut style)
            .mutate_inherited_text()
            .set_text_shadow(text);

        let layer = "rgb(0, 0, 0) 3px 4px 5px";
        for (id, expected) in [
            (LonghandId::BoxShadow, format!("{layer} 6px inset")),
            (LonghandId::TextShadow, format!("{layer}, {layer}")),
        ] {
            let mut seen = Vec::new();
            let _ = style.visit_computed_items(id, &mut |item| {
                assert!(item.reify().is_none());
                seen.push(item.css_text());
                ControlFlow::Continue(())
            });
            assert_eq!(seen, [expected]);
        }
        assert!(style.clone_text_shadow().0[0].color.is_currentcolor());
    }

    #[test]
    fn mixed_layers_are_independent_and_can_stop_early() {
        let mut style = initial_style();
        let px = |x| Size(NonNegative(LengthPercentage::new_length(Length::new(x))));
        let mut sizes = style.clone_background_size();
        sizes.0.clear();
        sizes.0.push(BackgroundSize::ExplicitSize {
            width: px(12.5),
            height: Auto,
        });
        sizes.0.push(BackgroundSize::ExplicitSize {
            width: px(1.),
            height: px(2.),
        });
        sizes.0.push(BackgroundSize::Cover);
        Arc::make_mut(&mut style)
            .mutate_background()
            .set_background_size(sizes);

        let mut seen = Vec::new();
        let status = style.visit_computed_items(LonghandId::BackgroundSize, &mut |item| {
            seen.push(match item.reify() {
                Some(TypedValue::Numeric(NumericValue::Unit(unit))) => unit.value.to_string(),
                Some(TypedValue::Keyword(keyword)) => keyword.0,
                None => item.css_text(),
                _ => panic!("unexpected typed item"),
            });
            ControlFlow::Continue(())
        });
        assert!(status.is_continue());
        assert_eq!(seen, ["12.5", "1px 2px", "cover"]);
        let mut count = 0;
        let status = style.visit_computed_items(LonghandId::BackgroundSize, &mut |_| {
            count += 1;
            ControlFlow::Break(())
        });
        assert!(status.is_break());
        assert_eq!(count, 1);
    }

    #[test]
    fn compound_values_are_not_truncated_to_the_first_component() {
        let mut style = initial_style();
        let mut properties = style.clone_transition_property();
        properties.0.push(properties.0[0].clone());
        Arc::make_mut(&mut style)
            .mutate_ui()
            .set_transition_property(properties);
        let mut texts = Vec::new();
        let status = style.visit_computed_items(LonghandId::TransitionProperty, &mut |item| {
            assert!(item.reify().is_none());
            texts.push(item.css_text());
            ControlFlow::Continue(())
        });
        assert!(status.is_continue());
        assert_eq!(texts, ["all, all"]);
    }

    #[test]
    fn scalar_variants_keep_their_type_without_exposing_compound_fields() {
        use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};
        static_prefs::set_pref!("layout.css.scroll-driven-animations.enabled", true);
        static_prefs::set_pref!("layout.grid.enabled", true);
        with_detached_style_context(|context| {
            let items = |name: &str, text: &str| {
                let parsed = ParsedCssomProperty::parse(name, text, false, context)
                    .unwrap_or_else(|| panic!("invalid {name} {text}"));
                let mut result = Vec::new();
                let _ = parsed.visit_specified_items(&mut |item| {
                    result.push(item.reify());
                    ControlFlow::Continue(())
                });
                result
            };
            let timelines = items("animation-timeline", "--track, scroll(), none, auto");
            assert!(matches!(timelines.as_slice(), [
                Some(TypedValue::Keyword(name)), None, Some(TypedValue::Keyword(none)),
                Some(TypedValue::Keyword(auto))
            ] if name.0 == "--track" && none.0 == "none" && auto.0 == "auto"));
            let anchor = items("position-anchor", r"--anchor\ name");
            assert!(
                matches!(anchor.as_slice(), [Some(TypedValue::Keyword(k))] if k.0 == "--anchor name")
            );
            let adjustment = items("text-size-adjust", "25%");
            assert!(
                matches!(adjustment.as_slice(), [Some(TypedValue::Numeric(NumericValue::Unit(u)))] if u.value == 25. && u.css_unit_name() == "percent")
            );
            for (name, css) in [
                ("animation-range-start", "entry 20%"),
                ("border-spacing", "3px 7px"),
                ("font-family", "serif, sans-serif"),
                ("transform-origin", "10px 20px"),
                ("filter", "brightness(0.5)"),
                ("border-image-repeat", "round repeat"),
                ("line-clamp", "3"),
                ("grid-template-areas", "\"a b\""),
            ] {
                assert!(matches!(items(name, css).as_slice(), [None]), "{name}");
            }
        });
    }

    #[test]
    fn empty_dash_array_is_a_keyword_but_one_dash_is_still_a_list() {
        use crate::values::computed::svg::SVGStrokeDashArray;
        let none = SVGStrokeDashArray::Values(Default::default());
        assert!(matches!(none.reify(), Some(TypedValue::Keyword(keyword)) if keyword.0 == "none"));
        let dash = NonNegative(LengthPercentage::new_length(Length::new(10.)));
        let single = SVGStrokeDashArray::Values(vec![dash].into());
        assert!(single.reify().is_none());
        assert_eq!(single.css_text(), "10px");
    }

    #[cfg(feature = "moli")]
    #[test]
    fn generated_images_are_independent_of_their_property() {
        use crate::moli_declaration_block::{ParsedCssomProperty, with_detached_style_context};
        use crate::typed_om::ImageValue;
        with_detached_style_context(|context| {
            let layers = ParsedCssomProperty::parse(
                "background-image",
                "url(a.png), linear-gradient(red, orange), none",
                false,
                context,
            )
            .unwrap();
            let mut count = 0;
            let _ = layers.visit_specified_items(&mut |item| {
                match item.reify().unwrap() {
                    TypedValue::Image(ImageValue::Specified(image)) => {
                        assert_eq!(image.to_css_string(), item.css_text());
                        count += 1;
                    },
                    TypedValue::Keyword(keyword) => assert_eq!(keyword.0, "none"),
                    _ => unreachable!(),
                }
                ControlFlow::Continue(())
            });
            assert_eq!(count, 2);
        });
    }

    #[test]
    fn registered_transforms_are_a_single_item_in_source_order() {
        use crate::properties_and_values::syntax::Multiplier;
        use crate::properties_and_values::value::ComponentList;
        use crate::typed_om::TransformComponent;
        use crate::values::generics::transform::{Transform, TransformOperation};

        let translate =
            TransformOperation::TranslateX(LengthPercentage::new_length(Length::new(2.)));
        let scale = TransformOperation::ScaleX(3.);
        let value = ComputedValueComponent::TransformList(ComponentList {
            multiplier: Multiplier::Space,
            components: vec![
                ComputedValueComponent::TransformFunction(Transform(vec![translate].into())),
                ComputedValueComponent::TransformFunction(Transform(vec![scale].into())),
            ]
            .into(),
        });
        let Some(TypedValue::Transform(components)) = value.reify() else {
            panic!("expected a single transform list");
        };
        assert!(matches!(
            components.as_slice(),
            [
                TransformComponent::Translate(_),
                TransformComponent::Scale(_)
            ]
        ));
    }

    #[test]
    fn registered_components_preserve_types_and_list_boundaries() {
        use crate::properties_and_values::syntax::Multiplier;
        use crate::properties_and_values::value::ComponentList;
        let components = vec![
            ComputedValueComponent::Number(123.45678),
            ComputedValueComponent::Number(2.5),
        ];
        let value = ComputedValue::new(
            ValueInner::List(ComponentList {
                multiplier: Multiplier::Comma,
                components: components.into(),
            }),
            url::Url::parse("about:blank").unwrap().into(),
        );
        let mut numbers = Vec::new();
        let status = value.visit_computed_items(&mut |item| {
            let Some(TypedValue::Numeric(NumericValue::Unit(unit))) = item.reify() else {
                panic!("expected a unit");
            };
            numbers.push(unit.value);
            ControlFlow::Continue(())
        });
        assert!(status.is_continue());
        assert_eq!(numbers, [123.45678, 2.5]);
    }
}
