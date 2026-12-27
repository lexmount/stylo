//! Rebind the specified URLs of property-bound Typed OM values when moving
//! declarations between stylesheets. Computed URLs remain absolute.

use crate::parser::ParserContext;
use crate::properties::PropertyDeclaration as Decl;
use crate::stylesheets::CorsMode;
use crate::values::generics::svg::SVGPaintKind;
use crate::values::specified::{
    Filter, Image, SVGPaint, TextDecorationPaint,
    basic_shape::{ClipPath, ShapeOutside},
    counters::{Content, ContentItem},
    motion::{OffsetPath, OffsetPathFunction},
    url::{SpecifiedUrl, UrlOrNone},
};

pub(super) fn rebase(decl: &mut Decl, context: &ParserContext) -> Option<()> {
    let url = |value: &mut SpecifiedUrl| {
        *value = value.for_typed_write(context, CorsMode::None)?;
        Some(())
    };
    let filters = |list: &mut [Filter]| {
        for filter in list {
            if let Filter::Url(value) = filter {
                url(value)?;
            }
        }
        Some(())
    };
    let paint = |value: &mut SVGPaint| {
        if let SVGPaintKind::PaintServer(server) = &mut value.kind {
            url(server)?;
        }
        Some(())
    };
    let image = |value: &mut Image| value.rebase_for_typed_write(context, CorsMode::None);
    match decl {
        Decl::Filter(list) => filters(&mut list.0)?,
        Decl::BackdropFilter(list) => filters(&mut list.0)?,
        Decl::BackgroundImage(list) => list.0.iter_mut().try_for_each(image)?,
        Decl::MaskImage(list) => list
            .0
            .iter_mut()
            .try_for_each(|value| value.rebase_for_typed_write(context, CorsMode::Anonymous))?,
        Decl::BorderImageSource(value)
        | Decl::WebkitMaskBoxImageSource(value)
        | Decl::ListStyleImage(value) => image(value)?,
        Decl::ShapeOutside(ShapeOutside::Image(value)) => {
            value.rebase_for_typed_write(context, CorsMode::Anonymous)?;
        },
        Decl::Cursor(cursor) => {
            for item in cursor.images.iter_mut() {
                image(&mut item.image)?;
            }
        },
        Decl::Content(Content::Items(items)) => {
            for item in items.items.iter_mut() {
                if let ContentItem::Image(value) = item {
                    image(value)?;
                }
            }
        },
        Decl::Fill(value) | Decl::Stroke(value) => paint(value)?,
        Decl::TextDecorationFill(value) | Decl::TextDecorationStroke(value) => {
            if let TextDecorationPaint::Paint(value) = value.as_mut() {
                paint(value)?;
            }
        },
        Decl::MarkerStart(UrlOrNone::Url(value))
        | Decl::MarkerMid(UrlOrNone::Url(value))
        | Decl::MarkerEnd(UrlOrNone::Url(value))
        | Decl::ClipPath(ClipPath::Url(value)) => url(value)?,
        Decl::OffsetPath(OffsetPath::OffsetPath { path, .. }) => {
            if let OffsetPathFunction::Url(value) = path.as_mut() {
                if !crate::pref!("layout.css.motion-path-url.enabled") {
                    return None;
                }
                url(value)?;
            }
        },
        _ => {},
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use crate::context::QuirksMode;
    use crate::moli_declaration_block::{
        ParsedCssomProperty, StyleMapValue, TypedInput, style_context, with_detached_style_context,
    };
    use crate::stylesheets::UrlExtraData;
    use servo_arc::Arc;
    use std::ops::ControlFlow;

    #[test]
    fn filter_urls_obey_the_filter_list_grammar() {
        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            for name in ["filter", "backdrop-filter"] {
                let parse = |css| ParsedCssomProperty::parse_typed(name, css, context);
                let value = parse(r#"url(#local) blur(4px) url("filters.svg#fx")"#).unwrap();
                assert_eq!(
                    value.value().as_deref(),
                    Some(r##"url("#local") blur(4px) url("filters.svg#fx")"##)
                );
                for invalid in [
                    "url(a), blur(1px)",
                    "none url(a)",
                    "url(a) none",
                    r#"url("a" "b")"#,
                ] {
                    assert!(parse(invalid).is_none(), "{name}: {invalid}");
                }
            }
        });
    }

    #[test]
    fn opaque_writes_resolve_embedded_urls_against_the_destination() {
        static_prefs::set_pref!("layout.unimplemented", true);
        static_prefs::set_pref!("layout.css.motion-path-url.enabled", true);
        let base = |url: &str| UrlExtraData::from(url::Url::parse(url).unwrap());
        let source = base("https://source.test/css/");
        let destination = base("https://destination.test/assets/");
        let source = style_context(&source, QuirksMode::NoQuirks);
        let destination = style_context(&destination, QuirksMode::NoQuirks);
        for (name, css) in [
            ("background", "url(a), image-set(url(b) 1x, url(c) 2x)"),
            ("mask", "url(a), url(b)"),
            ("border-image", "url(a) 20"),
            ("-webkit-mask-box-image", "url(a) 20 / 1 / 0 stretch"),
            ("list-style", "url(a)"),
            ("cursor", "url(a) 1 2, url(b), auto"),
            ("content", r#"url(a) "label" url(b)"#),
            ("filter", "url(filters.svg) blur(4px) saturate(150%)"),
            (
                "backdrop-filter",
                "blur(1px) url(a.svg#first) url(b.svg#second)",
            ),
            ("clip-path", "url(a.svg#clip)"),
            ("offset-path", "url(a.svg#path)"),
            ("marker", "url(a.svg#marker)"),
            ("fill", "url(a.svg#paint) red"),
            ("stroke", "url(a.svg#paint) none"),
            ("text-decoration-fill", "url(a.svg#paint)"),
            ("text-decoration-stroke", "url(a.svg#paint)"),
        ] {
            let original = ParsedCssomProperty::parse_typed(name, css, &source)
                .unwrap_or_else(|| panic!("{name}: {css}"));
            let mut value = None;
            let _ = original.visit_style_values(&mut |item| {
                value = Some(item);
                ControlFlow::Break(())
            });
            let Some(StyleMapValue::Opaque(value)) =
                value.or_else(|| original.shorthand_style_value())
            else {
                panic!("expected opaque {name}");
            };
            let input = [TypedInput::Opaque(Arc::new(value))];
            let written = ParsedCssomProperty::from_typed(name, &input, false, None, &destination)
                .unwrap_or_else(|| panic!("write {name}"));
            let reparsed = ParsedCssomProperty::parse(name, css, false, &destination).unwrap();
            // The CSS spelling alone cannot detect a stale resolved URL.
            let mut moved = false;
            for decl in reparsed.declarations.declarations.iter() {
                moved |= original.find_declaration(decl.id()) != Some(decl);
                assert_eq!(written.find_declaration(decl.id()), Some(decl), "{name}");
            }
            assert!(moved, "fixture must change a resolved URL for {name}");
        }
    }
}
