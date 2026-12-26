//! Moli-facing font capabilities and `@font-face` parsing hooks.

use cssparser::Parser;

use crate::{
    context::QuirksMode,
    font_face::{
        FontFaceSourceFormat, FontFaceSourceFormatKeyword, FontFaceSourceTechFlags, SourceList,
        UrlSource,
    },
    moli_declaration_block::detached_rule_context,
    parser::{Parse, ParserContext},
    stylesheets::CssRuleType,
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
    use FontFaceSourceFormatKeyword::*;
    let keyword = cssparser::match_ignore_ascii_case! { format,
        "otf" | "opentype-variations" => Opentype,
        "ttf" | "truetype-variations" => Truetype,
        "woff-variations" => Woff,
        "woff2-variations" => Woff2,
        _ => return FontFaceSourceFormatKeyword::from_ident(format).is_ok_and(supports_font_format),
    };
    supports_font_format(keyword)
}

pub(crate) fn with_font_face_context<R>(f: impl FnOnce(&ParserContext) -> R) -> R {
    f(&detached_rule_context(
        CssRuleType::FontFace,
        QuirksMode::NoQuirks,
    ))
}

#[cfg(test)]
mod tests {
    use super::{parse_font_face_source_list, supports_legacy_format_hint};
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

    #[test]
    fn legacy_format_strings_are_decoded_keywords_not_css_source() {
        for hint in [
            "Woff2",
            "ttF",
            "OTF",
            "OpenType-Variations",
            "WOFF-variations",
        ] {
            assert!(supports_legacy_format_hint(hint), "{hint}");
        }
        for hint in [
            "",
            "woff ",
            " woff",
            "woff/**/",
            "svg",
            r"w\6f ff",
            "woff2 extra",
        ] {
            assert!(!supports_legacy_format_hint(hint), "{hint}");
        }
    }
}
