//! Moli-facing font capabilities and `@font-face` parsing hooks.

use std::borrow::Cow;

use cssparser::Parser;
use style_traits::ParsingMode;

use crate::{
    context::QuirksMode,
    custom_properties::AttrTaint,
    font_face::{
        FontFaceSourceFormat, FontFaceSourceFormatKeyword, FontFaceSourceTechFlags, SourceList,
        UrlSource,
    },
    parser::{Parse, ParserContext},
    stylesheets::{CssRuleType, Namespaces, Origin, UrlExtraData},
};

/// Parse a source list for which the caller resolves relative URLs.
pub fn parse_font_face_source_list(value: &str) -> Option<SourceList> {
    with_font_face_context(|context| {
        Parser::new(value)
            .parse_entirely(|input| SourceList::parse(context, input))
            .ok()
    })
}

/// Font formats supported by Moli's font loader.
pub fn supports_font_format(format: FontFaceSourceFormatKeyword) -> bool {
    use FontFaceSourceFormatKeyword::*;
    matches!(format, Collection | Opentype | Truetype | Woff | Woff2)
}

/// Whether Moli can use a font requiring all the specified technologies.
pub fn supports_font_tech(tech: FontFaceSourceTechFlags) -> bool {
    use FontFaceSourceTechFlags as Tech;
    let supported = Tech::FEATURES_OPENTYPE
        | Tech::FEATURES_AAT
        | Tech::COLOR_COLRV0
        | Tech::COLOR_COLRV1
        | Tech::COLOR_SBIX
        | Tech::COLOR_CBDT
        | Tech::VARIATIONS;
    supported.contains(tech)
}

/// Whether Moli can try loading a URL with these format and technology hints.
pub fn supports_font_source(source: &UrlSource) -> bool {
    supports_font_tech(source.tech_flags)
        && source.format_hint.as_ref().is_none_or(|hint| match hint {
            FontFaceSourceFormat::Keyword(format) => supports_font_format(*format),
            FontFaceSourceFormat::String(format) => supports_legacy_format_hint(format),
        })
}

fn supports_legacy_format_hint(format: &str) -> bool {
    if !format
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return false;
    }
    let format = format.to_ascii_lowercase();
    let format = match format.as_str() {
        "otf" | "opentype-variations" => "opentype",
        "ttf" | "truetype-variations" => "truetype",
        "woff-variations" => "woff",
        "woff2-variations" => "woff2",
        format => format,
    };
    Parser::new(format)
        .parse_entirely(FontFaceSourceFormatKeyword::parse)
        .is_ok_and(supports_font_format)
}

pub(crate) fn with_font_face_context<R>(f: impl FnOnce(&ParserContext) -> R) -> R {
    let url_data = UrlExtraData::from(url::Url::parse("about:blank").expect("static URL"));
    let context = ParserContext::new(
        Origin::Author,
        &url_data,
        Some(CssRuleType::FontFace),
        ParsingMode::DEFAULT,
        QuirksMode::NoQuirks,
        Cow::Owned(Namespaces::default()),
        None,
        None,
        AttrTaint::default(),
    );
    f(&context)
}

#[cfg(test)]
mod tests {
    use super::parse_font_face_source_list;
    use style_traits::ToCss;

    #[test]
    fn font_face_src_serializes_parsed_urls() {
        assert_eq!(
            parse_font_face_source_list("local(STIXGeneral), url(/stixfonts/STIXGeneral.otf)")
                .unwrap()
                .to_css_string(),
            r#"local(STIXGeneral), url("/stixfonts/STIXGeneral.otf")"#
        );
        assert_eq!(
            parse_font_face_source_list("url(http://foo/bar/font.ttf)")
                .unwrap()
                .to_css_string(),
            r#"url("http://foo/bar/font.ttf")"#
        );
    }
}
