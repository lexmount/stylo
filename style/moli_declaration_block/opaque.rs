//! A property-bound CSSStyleValue owns only its declarations. Keeping the
//! source block or computed style alive would retain every unrelated property.

use super::*;
use crate::properties::{ComputedValues, LonghandId};
use std::ops::ControlFlow;

mod resolved;
use resolved::Form;
mod urls;

/// Only Stylo can construct a snapshot of declarations valid for a property.
/// In particular, a single list member is never backed by its siblings.
pub struct OpaqueValue(Contents);

enum Contents {
    Longhand(PropertyDeclaration),
    Shorthand(ShorthandId, Box<[PropertyDeclaration]>, Form),
    Text(String),
}

impl OpaqueValue {
    pub(super) fn item(declaration: &PropertyDeclaration, index: usize) -> Self {
        Self(Contents::Longhand(declaration.typed_item_at(index)))
    }

    /// Keep an unresolved CSSColorValue.parse() result bound to the color
    /// property without serializing its context-dependent functions.
    pub fn color(color: crate::values::specified::Color) -> Self {
        use crate::values::specified::ColorPropertyValue;
        Self(Contents::Longhand(PropertyDeclaration::Color(
            ColorPropertyValue(color),
        )))
    }

    /// Registered custom properties and compatibility values without a
    /// declaration still need the destination grammar on write.
    pub fn text(text: String) -> Self {
        Self(Contents::Text(text))
    }

    pub fn css_text(&self) -> Option<String> {
        let mut text = CssString::new();
        match &self.0 {
            Contents::Longhand(decl) => decl.to_css(&mut text).ok()?,
            Contents::Shorthand(id, declarations, Form::Declarations) => {
                let refs = declarations.iter().collect::<SubpropertiesVec<_>>();
                append_declaration_value(&mut text, id.get_shorthand_appendable_value(&refs)?)
                    .ok()?;
            },
            Contents::Shorthand(id, declarations, form) => {
                form.serialize(*id, declarations, &mut text).ok()?;
            },
            Contents::Text(value) => return Some(value.clone()),
        }
        Some(text)
    }

    pub(super) fn prepare(
        &self,
        property: &PropertyId,
        context: &ParserContext,
    ) -> Option<ParsedCssomProperty> {
        let mut declarations = SourcePropertyDeclaration::default();
        let mut push = |mut decl: PropertyDeclaration| {
            urls::rebase(&mut decl, context)?;
            declarations.push(decl);
            Some(())
        };
        match &self.0 {
            Contents::Text(text) => {
                return ParsedCssomProperty::parse_typed_text(property.clone(), text, context);
            },
            Contents::Longhand(decl) => {
                // System font and pending shorthand components have no
                // standalone value. A variable authored directly on a
                // longhand is reified as CSSUnparsedValue instead.
                if matches!(
                    decl,
                    PropertyDeclaration::SystemFont(_) | PropertyDeclaration::WithVariables(_)
                ) || decl.id().as_longhand()? != property.longhand_id()?
                {
                    return None;
                }
                push(decl.clone())?;
            },
            Contents::Shorthand(id, items, _) => {
                // CSSOM addresses legacy single-property grammars by the
                // canonical longhand (for example -webkit-perspective).
                if property.as_shorthand().ok() != Some(*id) {
                    let [item] = items.as_ref() else { return None };
                    if !id.is_legacy_shorthand()
                        || item.id().as_longhand()? != property.longhand_id()?
                    {
                        return None;
                    }
                }
                for item in items {
                    push(shorthand_component(*id, item, items))?;
                }
            },
        }
        Some(ParsedCssomProperty {
            property: property.clone(),
            importance: Importance::Normal,
            declarations,
            specified_items: Vec::new(),
        })
    }
}

/// Recover the specified defaults implied by the shorthand grammar. In
/// particular, writing an omitted animation duration as 0s instead of auto
/// would change its behavior on a subsequently assigned scroll timeline.
fn shorthand_component(
    id: ShorthandId,
    item: &PropertyDeclaration,
    items: &[PropertyDeclaration],
) -> PropertyDeclaration {
    use crate::properties::PropertyDeclaration as Decl;
    use crate::values::specified::{AnimationDuration, FontWeight, FontWidth};

    let mut decl = item.clone();
    match (id, &mut decl) {
        (ShorthandId::Animation, Decl::AnimationDuration(durations)) => {
            if let Some(Decl::AnimationDelay(delays)) =
                items.iter().find(|d| matches!(d, Decl::AnimationDelay(_)))
            {
                for (duration, delay) in durations.0.iter_mut().zip(delays.0.iter()) {
                    if !duration.included_in_shorthand(delay) {
                        *duration = AnimationDuration::auto();
                    }
                }
            }
        },
        (ShorthandId::Font, Decl::FontWidth(width)) => {
            if let Some(kw) = width.shorthand_keyword() {
                *width = FontWidth::Keyword(kw);
            }
        },
        (ShorthandId::Font, Decl::FontWeight(weight)) if weight.is_shorthand_default() => {
            *weight = FontWeight::normal();
        },
        _ => {},
    }
    decl
}

impl StyleMapValue {
    /// Store the same enabled longhands, in CSSOM order, whether the value
    /// came from parse(), from a declaration block, or from a computed style.
    pub(crate) fn shorthand(
        id: ShorthandId,
        declarations: impl Iterator<Item = PropertyDeclaration>,
        specified: &[SpecifiedItem],
    ) -> Self {
        let items = declarations.collect::<Box<[_]>>();
        if id == ShorthandId::VerticalAlign
            && let Some(component) = crate::properties::shorthands::vertical_align::typed_component(
                &items,
                !specified.is_empty(),
            )
        {
            if let [item] = specified {
                return item.input.style_value();
            }
            if let Some(value) = component.reify() {
                return Self::Typed(value);
            }
        }
        Self::Opaque(OpaqueValue(Contents::Shorthand(
            id,
            items,
            Form::Declarations,
        )))
    }
}

impl ParsedCssomProperty {
    pub fn shorthand_style_value(&self) -> Option<StyleMapValue> {
        let id = self.property.as_shorthand().ok()?;
        if id == ShorthandId::All {
            return None;
        }
        let items = id
            .longhands()
            .map(|lh| self.find_declaration(PropertyDeclarationId::Longhand(lh)))
            .collect::<Option<SubpropertiesVec<_>>>()?;
        // Some legacy shorthands expand omitted components to CSS-wide
        // keywords. They parse successfully but have no standalone value.
        if id.get_shorthand_appendable_value(&items).is_none() {
            return Some(StyleMapValue::Opaque(OpaqueValue::text(String::new())));
        }
        Some(StyleMapValue::shorthand(
            id,
            items.iter().copied().cloned(),
            &self.specified_items,
        ))
    }
}

impl ComputedValues {
    pub fn visit_computed_style_values(
        &self,
        id: LonghandId,
        visit: &mut dyn FnMut(StyleMapValue) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.visit_computed_items_with_snapshot(id, &mut |item, snapshot| {
            visit(match item.reify() {
                Some(value) => StyleMapValue::Typed(value),
                None => {
                    let mut decl = snapshot();
                    // The computed origin exposes all three axes, even when
                    // the specified serializer would omit a zero depth.
                    if let PropertyDeclaration::TransformOrigin(origin) = &mut decl {
                        use crate::values::computed::ToComputedValue;
                        origin.depth = Some(ToComputedValue::from_computed_value(
                            &self.clone_transform_origin().depth,
                        ));
                    }
                    StyleMapValue::Opaque(OpaqueValue(Contents::Longhand(decl)))
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::properties::{NonCustomPropertyId, style_structs};
    use servo_arc::Arc;

    #[test]
    fn opaque_initial_values_preserve_the_css_of_each_computed_item() {
        let style = ComputedValues::initial_values_with_font_override(
            style_structs::Font::initial_values(),
        );
        for id in NonCustomPropertyId::iter()
            .filter(|id| PropertyId::parse_enabled_for_all_content(id.name()).is_ok())
        {
            let mut expected = Vec::new();
            let mut actual = Vec::new();
            if let Some(lh) = id.as_longhand() {
                let _ = style.visit_computed_items(lh, &mut |item| {
                    if item.reify().is_none() {
                        expected.push(item.css_text());
                    }
                    ControlFlow::Continue(())
                });
                let _ = style.visit_computed_style_values(lh, &mut |item| {
                    if let StyleMapValue::Opaque(value) = item {
                        actual.push(value.css_text().unwrap());
                    }
                    ControlFlow::Continue(())
                });
            } else if let Some(sh) = id.as_shorthand()
                && sh.has_computed_value()
                && let Some(StyleMapValue::Opaque(value)) = style.computed_map_shorthand(sh)
            {
                let mut text = String::new();
                style
                    .computed_or_resolved_property_value(id.to_property_id(), None, &mut text)
                    .unwrap();
                expected.push(text);
                actual.push(value.css_text().unwrap());
            }
            assert_eq!(actual, expected, "{}", id.name());
        }
    }

    #[test]
    fn computed_shorthand_snapshots_write_the_displayed_defaults() {
        static_prefs::set_pref!("layout.unimplemented", true);
        let style = ComputedValues::initial_values_with_font_override(
            style_structs::Font::initial_values(),
        );
        with_detached_style_context(|context| {
            for id in [
                ShorthandId::Background,
                ShorthandId::Border,
                ShorthandId::BorderBlock,
                ShorthandId::BorderInline,
                ShorthandId::BorderImage,
                ShorthandId::WebkitMaskBoxImage,
                ShorthandId::FlexFlow,
                ShorthandId::ListStyle,
                ShorthandId::Outline,
            ] {
                let name = id.name();
                let text = style.resolved_shorthand_css(id);
                assert!(!text.is_empty(), "{name}");
                assert!(style.has_computed_map_shorthand(id));
                let Some(StyleMapValue::Opaque(value)) = style.computed_map_shorthand(id) else {
                    panic!("{name}")
                };
                assert_eq!(value.css_text(), Some(text.clone()), "{name}");
                let input = [TypedInput::Opaque(Arc::new(value))];
                let written =
                    ParsedCssomProperty::from_typed(name, &input, false, None, context).unwrap();
                let expected = ParsedCssomProperty::parse_typed(name, &text, context)
                    .unwrap_or_else(|| panic!("{name}: {text}"));
                for item in &expected.declarations.declarations {
                    assert_eq!(
                        written.find_declaration(item.id()),
                        Some(item),
                        "{name}: {text}"
                    );
                }
            }
        });
    }

    #[test]
    fn shorthand_writes_preserve_defaults_and_every_mask_layer() {
        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            for (name, css, expected) in [
                ("animation", "0s move", "move"),
                ("animation", "0s 1s move", "0s 1s move"),
                ("font", "400 condensed 16px serif", "condensed 16px serif"),
                ("mask", "none, url(b)", r#"none, url("b")"#),
                ("-webkit-mask-box-image", "url(a) 20", ""),
            ] {
                let parsed = ParsedCssomProperty::parse_typed(name, css, context)
                    .unwrap_or_else(|| panic!("{name}: {css}"));
                let Some(StyleMapValue::Opaque(value)) = parsed.shorthand_style_value() else {
                    panic!("{name}")
                };
                assert_eq!(value.css_text().as_deref(), Some(expected), "{name}");
                let input = [TypedInput::Opaque(Arc::new(value))];
                let written = ParsedCssomProperty::from_typed(name, &input, false, None, context);
                if expected.is_empty() {
                    assert!(written.is_none());
                    continue;
                }
                let written = written.unwrap();
                let canonical = ParsedCssomProperty::parse_typed(name, expected, context).unwrap();
                for decl in &canonical.declarations.declarations {
                    assert_eq!(written.find_declaration(decl.id()), Some(decl), "{name}");
                }
            }
        });
    }

    #[test]
    fn grid_auto_flow_preserves_repeats_only_on_the_template_axis() {
        static_prefs::set_pref!("layout.grid.enabled", true);
        with_detached_style_context(|context| {
            let id = ShorthandId::Grid;
            for (css, conflict) in [
                ("repeat(3, 80px) / auto-flow", "grid-template-columns: 1px"),
                (
                    "auto-flow dense / repeat(auto-fit, 20px)",
                    "grid-template-rows: 1px",
                ),
            ] {
                let block = parse_declarations(&format!("grid: {css}"));
                assert!(block.has_cssom_shorthand(id), "{css}");
                let Some(StyleMapValue::Opaque(value)) = block.shorthand_style_value(id) else {
                    panic!("{css}")
                };
                assert_eq!(value.css_text().as_deref(), Some(css));
                let input = [TypedInput::Opaque(Arc::new(value))];
                let written =
                    ParsedCssomProperty::from_typed("grid", &input, false, None, context).unwrap();
                assert_eq!(written.value().as_deref(), Some(css));
                let invalid = parse_declarations(&format!("grid: {css}; {conflict}"));
                assert!(!invalid.has_cssom_shorthand(id), "{css}");
            }
        });
    }

    #[test]
    fn pending_shorthand_components_have_no_standalone_value() {
        with_detached_style_context(|context| {
            let parsed = ParsedCssomProperty::parse_typed("margin", "var(--gap)", context).unwrap();
            let id = PropertyDeclarationId::Longhand(LonghandId::MarginLeft);
            let value = OpaqueValue::item(parsed.find_declaration(id).unwrap(), 0);
            assert_eq!(value.css_text().as_deref(), Some(""));
            let input = [TypedInput::Opaque(Arc::new(value))];
            assert!(
                ParsedCssomProperty::from_typed("margin-left", &input, false, None, context)
                    .is_none()
            );
        });
    }

    #[test]
    fn native_snapshots_cannot_be_written_to_an_unrelated_property() {
        with_detached_style_context(|context| {
            for (name, css, other) in [
                ("margin", "10px 5%", "padding"),
                ("color", "red", "background-color"),
                ("background-size", "4px 5px, 7px 8px", "mask-size"),
            ] {
                let parsed = ParsedCssomProperty::parse_typed(name, css, context).unwrap();
                let mut values = Vec::new();
                let _ = parsed.visit_style_values(&mut |item| {
                    values.push(item);
                    ControlFlow::Continue(())
                });
                values.extend(parsed.shorthand_style_value());
                assert!(!values.is_empty());
                let inputs: Vec<_> = values
                    .into_iter()
                    .map(|item| {
                        let StyleMapValue::Opaque(value) = item else {
                            panic!("{name}")
                        };
                        TypedInput::Opaque(Arc::new(value))
                    })
                    .collect();
                let write =
                    |prop| ParsedCssomProperty::from_typed(prop, &inputs, false, None, context);
                assert!(write(other).is_none(), "{other}");
                assert_eq!(write(name).unwrap().value().as_deref(), Some(css));
            }
        });
    }
}
