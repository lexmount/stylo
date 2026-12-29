//! Exercise the same native rules and locked mutation APIs as CSSOM.

use super::*;
use crate::{
    context::QuirksMode,
    media_queries::MediaList,
    moli_font_face::with_font_face_context,
    shared_lock::{Locked, SharedRwLock, ToCssWithGuard},
    stylesheets::{
        AllowImportRules, CssRuleType, CssRuleTypes, DocumentStyleSheet, Origin, RulesMutateError,
        StylesheetInDocument, StylesheetLoader, UrlExtraData,
        import_rule::{ImportLayer, ImportModifiers, ImportRule, ImportSheet},
        keyframes_rule::{Keyframe, KeyframeSelectors},
    },
    values::CssUrl,
};
use servo_arc::Arc;
use std::sync::Once;
use style_traits::{CssStringWriter, ToCss};

fn url_data() -> UrlExtraData {
    UrlExtraData::from(url::Url::parse("about:blank").unwrap())
}

pub(crate) fn parse_sheet(css: &str) -> Arc<Stylesheet> {
    static ENABLE: Once = Once::new();
    ENABLE.call_once(|| {
        static_prefs::set_pref!("layout.container-queries.enabled", true);
        static_prefs::set_pref!("layout.css.margin-rules.enabled", true);
        static_prefs::set_pref!("layout.css.at-scope.enabled", true);
        static_prefs::set_pref!("layout.grid.enabled", true);
    });
    let lock = SharedRwLock::new();
    Arc::new(Stylesheet::from_str(
        css,
        url_data(),
        Origin::Author,
        Arc::new(lock.wrap(MediaList::empty())),
        lock,
        Some(&TestLoader),
        None,
        QuirksMode::NoQuirks,
        AllowImportRules::Yes,
    ))
}

struct TestLoader;

impl StylesheetLoader for TestLoader {
    fn request_stylesheet(
        &self,
        url: CssUrl,
        source_location: SourceLocation,
        lock: &SharedRwLock,
        media: Arc<Locked<MediaList>>,
        modifiers: ImportModifiers,
    ) -> Arc<Locked<ImportRule>> {
        let sheet = Stylesheet::from_str(
            "",
            url_data(),
            Origin::Author,
            media,
            lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::No,
        );
        Arc::new(lock.wrap(ImportRule {
            url,
            stylesheet: ImportSheet::new(Arc::new(sheet)),
            supports: modifiers.supports,
            layer: modifiers.layer,
            scope: modifiers.scope,
            source_location,
        }))
    }
}
#[test]
fn cssom_namespace_refresh_preserves_the_installed_stylesheet_arc() {
    let stylesheet = parse_sheet("");
    let installed = DocumentStyleSheet::new(stylesheet.clone());
    let parsed_namespace = parse_sheet("@namespace svg url(\"http://www.w3.org/2000/svg\");");
    let namespace_rule = {
        let guard = parsed_namespace.shared_lock.read();
        parsed_namespace.contents(&guard).rules(&guard)[0].clone()
    };
    {
        let contents = stylesheet
            .contents
            .read_with(&stylesheet.shared_lock.read())
            .clone();
        let mut guard = stylesheet.shared_lock.write();
        contents.rules.write_with(&mut guard).0.push(namespace_rule);
    }
    refresh_stylesheet_namespaces_after_cssom_mutation(&stylesheet);

    assert!(Arc::ptr_eq(&stylesheet, &installed.0));
    let contents = stylesheet
        .contents
        .read_with(&stylesheet.shared_lock.read())
        .clone();
    let guard = stylesheet.shared_lock.read();
    assert!(
        contents
            .rules
            .read_with(&guard)
            .parse_rule_for_insert(
                &stylesheet.shared_lock,
                "svg|a { color: white; }",
                &contents,
                1,
                CssRuleTypes::default(),
                None,
                None,
                AllowImportRules::Yes,
            )
            .is_ok()
    );
    drop(guard);

    {
        let mut guard = stylesheet.shared_lock.write();
        assert!(contents.rules.write_with(&mut guard).remove_rule(0).is_ok());
    }
    refresh_stylesheet_namespaces_after_cssom_mutation(&stylesheet);
    let contents = stylesheet
        .contents
        .read_with(&stylesheet.shared_lock.read())
        .clone();
    let guard = stylesheet.shared_lock.read();
    assert!(
        contents
            .rules
            .read_with(&guard)
            .parse_rule_for_insert(
                &stylesheet.shared_lock,
                "svg|a { color: blue; }",
                &contents,
                0,
                CssRuleTypes::default(),
                None,
                None,
                AllowImportRules::Yes,
            )
            .is_err()
    );
}

#[test]
fn descriptor_name_metadata_exposes_cssom_accessor_surface() {
    let font_face = font_face_descriptor_names();
    assert!(font_face.contains(&"font-display"));
    assert!(font_face.contains(&"ascent-override"));
    assert!(font_face.contains(&"size-adjust"));

    let page = page_descriptor_names();
    assert!(page.contains(&"margin-top"));
    assert!(page.contains(&"page-orientation"));
    assert!(page.contains(&"marks"));
    assert!(page.contains(&"bleed"));
}

#[test]
fn import_conditions_and_namespace_urls_survive_serialization() {
    let sheet = parse_sheet(
        r#"
        @import url("support/c.css") layer(A.B) supports((display: flex) or (foo: bar)) print and (WiDtH);
        @import "theme.css" layer;
        @import url("bad.css") supports();
        @namespace svg url(http://servo);
        @namespace "http://www.w3.org/1999/xhtml";
        @namespace svg;
        .one { color: red; }
    "#,
    );
    let guard = sheet.shared_lock.read();
    let [
        CssRule::Import(first),
        CssRule::Import(second),
        CssRule::Namespace(svg),
        CssRule::Namespace(default),
        CssRule::Style(_),
    ] = sheet.contents(&guard).rules(&guard)
    else {
        panic!("expected two imports and two namespace declarations before the style rule")
    };
    let first = first.read_with(&guard);
    assert_eq!(first.url.as_specified_str(), "support/c.css");
    assert_eq!(first.layer.to_css_string(), "layer(A.B)");
    assert_eq!(
        first.supports.as_ref().unwrap().condition.to_css_string(),
        "(display: flex) or (foo: bar)"
    );
    assert_eq!(
        first.stylesheet.media(&guard).unwrap().to_css_string(),
        "print and (width)"
    );
    assert_eq!(
        first.to_css_string(&guard),
        r#"@import url("support/c.css") layer(A.B) supports((display: flex) or (foo: bar)) print and (width);"#
    );
    let second = second.read_with(&guard);
    assert_eq!(second.url.as_specified_str(), "theme.css");
    assert!(matches!(second.layer, ImportLayer::Anonymous));
    assert_eq!(svg.prefix.as_ref().unwrap().to_string(), "svg");
    assert_eq!(svg.url.to_string(), "http://servo");
    assert!(default.prefix.is_none());
    assert_eq!(
        default.to_css_string(&guard),
        r#"@namespace url("http://www.w3.org/1999/xhtml");"#
    );
}

#[test]
fn grouping_rules_expose_native_conditions_and_nested_rules() {
    let sheet = parse_sheet(
        r#"
        @media SCREEN and (WiDtH) {
            .two { margin: 0; }
            @supports ((display: grid) or (foo: bar)) { .three { display: grid; } }
        }
        @container card (inline-size > 10px) {}
        @container (width > 10px) {}
        @scope (.a) to (> .b) {}
        @layer abc\;oops\! {}
        @layer A, B.C.D;
    "#,
    );
    let guard = sheet.shared_lock.read();
    let [
        CssRule::Media(media),
        CssRule::Container(named),
        CssRule::Container(anonymous),
        CssRule::Scope(scope),
        CssRule::LayerBlock(layer),
        CssRule::LayerStatement(names),
    ] = sheet.contents(&guard).rules(&guard)
    else {
        panic!("expected grouping rules")
    };
    assert_eq!(
        media.media_queries.read_with(&guard).to_css_string(),
        "screen and (width)"
    );
    let [first, CssRule::Supports(supports)] = media.rules.read_with(&guard).0.as_slice() else {
        panic!("expected both child rules")
    };
    assert_eq!(first.to_css_string(&guard), ".two { margin: 0px; }");
    assert_eq!(
        supports.condition.to_css_string(),
        "((display: grid) or (foo: bar))"
    );
    assert_eq!(
        supports.rules.read_with(&guard).0[0].to_css_string(&guard),
        ".three { display: grid; }"
    );
    assert_eq!(named.conditions.0[0].name().to_css_string(), "card");
    assert_eq!(
        named.conditions.0[0]
            .query_condition()
            .unwrap()
            .to_css_string(),
        "(inline-size > 10px)"
    );
    assert!(anonymous.conditions.0[0].name().is_none());
    assert_eq!(anonymous.conditions.to_css_string(), "(width > 10px)");
    assert_eq!(
        cssparser::ToCss::to_css_string(scope.bounds.start.as_ref().unwrap()),
        ".a"
    );
    assert_eq!(
        cssparser::ToCss::to_css_string(scope.bounds.end.as_ref().unwrap()),
        "> .b"
    );
    assert_eq!(layer.name.as_ref().unwrap().to_css_string(), r"abc\;oops\!");
    assert_eq!(
        names
            .names
            .iter()
            .map(ToCss::to_css_string)
            .collect::<Vec<_>>(),
        ["A", "B.C.D"]
    );
}

#[test]
fn nested_styles_keep_namespace_bindings_and_mixed_declaration_order() {
    let sheet = parse_sheet(
        r#"
        @namespace svg url("http://www.w3.org/2000/svg");
        .host {
            color: red;
            & svg|path { color: blue; }
            --after: 1;
            @media screen { color: red; & .child { color: blue; } }
        }
    "#,
    );
    let guard = sheet.shared_lock.read();
    let [_, CssRule::Style(style)] = sheet.contents(&guard).rules(&guard) else {
        panic!()
    };
    let style = style.read_with(&guard);
    let children = &style.rules.as_ref().unwrap().read_with(&guard).0;
    let [relative, declaration, CssRule::Media(media)] = children.as_slice() else {
        panic!()
    };
    assert_eq!(
        relative.to_css_string(&guard),
        "& svg|path { color: blue; }"
    );
    assert_eq!(declaration.rule_type(), CssRuleType::NestedDeclarations);
    assert_eq!(declaration.to_css_string(&guard), "--after: 1;");
    let [direct, child] = media.rules.read_with(&guard).0.as_slice() else {
        panic!()
    };
    assert_eq!(direct.rule_type(), CssRuleType::NestedDeclarations);
    assert_eq!(direct.to_css_string(&guard), "color: red;");
    assert_eq!(child.to_css_string(&guard), "& .child { color: blue; }");
}

#[test]
fn loading_and_insertion_preserve_ninety_nested_scopes() {
    let mut css = "span { color: green; }".to_owned();
    for index in (0..90).rev() {
        css = format!("@scope (.s{index}) {{ {css} }}");
    }
    let sheet = parse_sheet(&css);
    let guard = sheet.shared_lock.read();
    let contents = sheet.contents(&guard);
    let rules = contents.rules.read_with(&guard);
    let inserted = rules
        .parse_rule_for_insert(
            &sheet.shared_lock,
            &css,
            contents,
            1,
            CssRuleTypes::default(),
            None,
            None,
            AllowImportRules::No,
        )
        .unwrap();
    for mut rule in [&rules.0[0], &inserted] {
        for _ in 0..90 {
            let CssRule::Scope(scope) = rule else {
                panic!()
            };
            let [child] = scope.rules.read_with(&guard).0.as_slice() else {
                panic!()
            };
            rule = child;
        }
        assert_eq!(rule.to_css_string(&guard), "span { color: green; }");
    }
}

#[test]
fn insert_uses_parent_namespaces_and_rejects_imports_in_constructed_sheets() {
    let sheet = parse_sheet(r#"@namespace ns\:odd url("ns");"#);
    let guard = sheet.shared_lock.read();
    let contents = sheet.contents(&guard);
    let rules = contents.rules.read_with(&guard);
    let parse = |index, css| {
        rules.parse_rule_for_insert(
            &sheet.shared_lock,
            css,
            contents,
            index,
            CssRuleTypes::default(),
            None,
            None,
            AllowImportRules::No,
        )
    };
    let css = r#"[ns\:odd|odd\:name] { color: red; }"#;
    assert_eq!(parse(1, css).unwrap().to_css_string(&guard), css);
    assert_eq!(
        parse(0, "@import url('ignored.css');").unwrap_err(),
        RulesMutateError::Syntax
    );
    assert_eq!(parse(2, css).unwrap_err(), RulesMutateError::IndexSize);
}

#[test]
fn nested_mutation_parses_relative_selectors_and_declarations_in_place() {
    let sheet = parse_sheet(
        r#"@namespace svg url("http://www.w3.org/2000/svg"); .host { & .one { color: red; } }"#,
    );
    let guard = sheet.shared_lock.read();
    let contents = sheet.contents(&guard);
    let CssRule::Style(parent) = &contents.rules(&guard)[1] else {
        panic!()
    };
    let children = parent.read_with(&guard).rules.clone().unwrap();
    let parse = |index, css| {
        children
            .read_with(&guard)
            .parse_rule_for_insert(
                &sheet.shared_lock,
                css,
                contents,
                index,
                CssRuleType::Style.into(),
                Some(CssRuleType::Style),
                None,
                AllowImportRules::No,
            )
            .unwrap()
    };
    let relative = parse(1, "> svg|path { color: blue; }");
    let declarations = parse(0, "margin: 0; padding: 1px;");
    assert_eq!(
        relative.to_css_string(&guard),
        "& > svg|path { color: blue; }"
    );
    assert_eq!(declarations.rule_type(), CssRuleType::NestedDeclarations);
    assert_eq!(
        declarations.to_css_string(&guard),
        "margin: 0px; padding: 1px;"
    );
    drop(guard);
    let mut guard = sheet.shared_lock.write();
    let rules = children.write_with(&mut guard);
    rules.0.push(relative);
    rules.0.insert(0, declarations);
    rules.remove_rule(1).unwrap();
    assert_eq!(rules.0.len(), 2);
    assert_eq!(rules.remove_rule(2), Err(RulesMutateError::IndexSize));
}

#[test]
fn keyframe_lookup_and_mutation_use_native_selectors() {
    let sheet = parse_sheet(
        r#"@keyframes none { from { opacity: 0; } } @keyframes "slide show" { from { opacity: 0; } to { opacity: 1; } }"#,
    );
    let guard = sheet.shared_lock.read();
    let contents = sheet.contents(&guard);
    let [CssRule::Keyframes(rule)] = contents.rules(&guard) else {
        panic!()
    };
    let rule = rule.clone();
    let frames = rule.read_with(&guard);
    assert_eq!(
        frames.to_css_string(&guard),
        "@keyframes slide\\ show {\n0% { opacity: 0; }\n100% { opacity: 1; }\n}"
    );
    assert_eq!(frames.find_rule(&guard, "from"), Some(0));
    assert_eq!(frames.find_rule(&guard, "0%"), Some(0));
    assert_eq!(frames.find_rule(&guard, "100%"), Some(1));
    for invalid in ["body", "-1%"] {
        assert!(
            Parser::new(invalid)
                .parse_entirely(KeyframeSelectors::parse)
                .is_err()
        );
    }
    assert!(
        Keyframe::parse(
            ".not-a-keyframe { opacity: 1; }",
            contents,
            &sheet.shared_lock
        )
        .is_err()
    );
    let new = Keyframe::parse(
        "50%, to { opacity: 1; transform: translateX(10px); }",
        contents,
        &sheet.shared_lock,
    )
    .unwrap();
    assert_eq!(
        new.read_with(&guard).to_css_string(&guard),
        "50%, 100% { opacity: 1; transform: translateX(10px); }"
    );
    drop(guard);
    {
        let mut guard = sheet.shared_lock.write();
        let frames = &mut rule.write_with(&mut guard).keyframes;
        frames.remove(0);
        frames.push(new);
    }
    let guard = sheet.shared_lock.read();
    let frames = rule.read_with(&guard);
    assert_eq!(frames.find_rule(&guard, "from"), None);
    assert_eq!(frames.find_rule(&guard, "50%, to"), Some(1));
    assert_eq!(frames.find_rule(&guard, "50%, 100%"), Some(1));
    assert_eq!(frames.find_rule(&guard, "50%"), None);
}

#[test]
fn counter_styles_require_symbols_and_serialize_in_descriptor_order() {
    let sheet = parse_sheet(
        r#"@counter-style invalid { system: cyclic; suffix: " "; }
        @counter-style thumbs { system: cyclic; symbols: "*"; suffix: " "; }"#,
    );
    let guard = sheet.shared_lock.read();
    let [CssRule::CounterStyle(rule)] = sheet.contents(&guard).rules(&guard) else {
        panic!()
    };
    let rule = rule.read_with(&guard);
    assert_eq!(rule.name().to_css_string(), "thumbs");
    assert_eq!(
        rule.to_css_string(&guard),
        r#"@counter-style thumbs { system: cyclic; suffix: " "; symbols: "*"; }"#
    );
}

#[test]
fn property_registrations_validate_initial_values_and_keep_decoded_names() {
    let escaped = r#"@property --tab\9 tab { syntax: "*"; inherits: true; }"#;
    let sheet = parse_sheet(&format!(
        r#"
        @property --bad {{ syntax: "<color>"; inherits: false; initial-value: 10px; }}
        @property --accent {{ syntax: "<color>"; inherits: false; initial-value: red; }}
        {escaped}"#
    ));
    let guard = sheet.shared_lock.read();
    let [CssRule::Property(accent), CssRule::Property(tab)] = sheet.contents(&guard).rules(&guard)
    else {
        panic!()
    };
    assert_eq!(accent.name.0.to_string(), "accent");
    assert_eq!(
        accent
            .descriptors
            .syntax
            .as_ref()
            .unwrap()
            .specified_string(),
        Some("<color>")
    );
    assert!(!accent.descriptors.inherits());
    assert_eq!(
        accent
            .descriptors
            .initial_value
            .as_ref()
            .unwrap()
            .css_text()
            .trim(),
        "red"
    );
    assert_eq!(tab.name.0.to_string(), "tab\ttab");
    assert_eq!(tab.to_css_string(&guard), escaped);
}

#[test]
fn font_feature_values_retain_name_and_value_lists() {
    let sheet = parse_sheet("@font-feature-values serif { @annotation { invalid: 6; } }
        @font-feature-values test_family { @annotation { the_first: 6; } @character-variant { cv: 2 3; } @styleset { yo: 7; di: 10 9 4 5; } }");
    let guard = sheet.shared_lock.read();
    let [CssRule::FontFeatureValues(rule)] = sheet.contents(&guard).rules(&guard) else {
        panic!()
    };
    assert_eq!(rule.family_names.to_css_string(), "test_family");
    assert_eq!(rule.annotation[0].name.to_string(), "the_first");
    assert_eq!(rule.annotation[0].value.0, 6);
    assert_eq!(rule.character_variant[0].name.to_string(), "cv");
    let pair = &rule.character_variant[0].value;
    assert_eq!((pair.0, pair.1), (2, Some(3)));
    assert_eq!(rule.styleset[0].value.0, [7]);
    assert_eq!(rule.styleset[1].value.0, [10, 9, 4, 5]);
}

#[test]
fn font_face_source_rules_keep_descriptor_boundaries_and_reject_priorities() {
    let sheet = parse_sheet(
        r#"
        .ignored { content: "@font-face { font-family: Bad; src: url(bad.woff2); }"; }
        @font-face { font-family: "A; B"; src: url("data:font/woff2;base64;a;b"); }
        @FONT-FACE { font-family: CaseFace; src: local("Case Face"); }
        @font-face { font-family: Foo !important; src: local(Foo); }
        @font-face { font-family: serif; src: url(generic.woff2); }
        @font-face { font-family: MissingSource; }
        @font-face { src: url(missing-family.woff2); }
    "#,
    );
    let guard = sheet.shared_lock.read();
    let rules = sheet.contents(&guard).rules(&guard);
    let [
        CssRule::Style(_),
        CssRule::FontFace(first),
        CssRule::FontFace(second),
        CssRule::FontFace(priority),
        CssRule::FontFace(generic),
        CssRule::FontFace(no_src),
        CssRule::FontFace(no_family),
    ] = rules
    else {
        panic!()
    };
    let first = &first.read_with(&guard).descriptors;
    assert_eq!(first.font_family.as_ref().unwrap().name.to_string(), "A; B");
    assert_eq!(
        first.src.as_ref().unwrap().to_css_string(),
        r#"url("data:font/woff2;base64;a;b")"#
    );
    assert_eq!(
        second.read_with(&guard).style_css_text(),
        r#"font-family: CaseFace; src: local("Case Face");"#
    );
    assert_eq!(
        priority.read_with(&guard).style_css_text(),
        "src: local(Foo);"
    );
    assert!(generic.read_with(&guard).descriptors.font_family.is_none());
    assert!(no_src.read_with(&guard).descriptors.src.is_none());
    assert!(
        no_family
            .read_with(&guard)
            .descriptors
            .font_family
            .is_none()
    );
}

#[test]
fn font_face_cssom_style_preserves_priority_and_recovers_per_declaration() {
    with_font_face_context(|context| {
        let css = "font-family: Bar !important; src: local(Bar); font-display: swap !important;";
        assert_eq!(
            parse_font_face_cssom_style(context, css).style_css_text(),
            css
        );
        let mut rule = parse_font_face_cssom_style(
            context,
            "font-family: A !important; font-family: B !bad; font-family: C !important extra; color: red; unicode-range: u/**/+0/**/-1; font-weight: 400;",
        );
        let id = DescriptorId::FontFamily;
        assert!(rule.descriptor_is_important(id));
        assert!(rule.style_css_text().contains("font-family: A !important;"));
        assert!(rule.style_css_text().contains("unicode-range: U+0-1;"));
        assert!(rule.style_css_text().contains("font-weight: 400;"));
        assert!(rule.remove_descriptor(id));
        assert!(!rule.descriptor_is_important(id));
    });
}

#[test]
fn font_face_descriptor_values_stop_at_eof_without_accepting_injection() {
    with_font_face_context(|context| {
        let mut descriptors = crate::font_face::Descriptors::default();
        for (name, input, expected) in [
            ("src", "local(Bar", "local(Bar)"),
            ("font-family", "Bar", "Bar"),
        ] {
            let id = DescriptorId::from_ident(name).unwrap();
            descriptors
                .set(id, context, &mut Parser::new(input))
                .unwrap();
            let mut text = CssStringWriter::new();
            descriptors.get(id, &mut text).unwrap();
            assert_eq!(text, expected);
        }
        for (name, input) in [
            ("src", r#"url("a.woff2"); font-family: injected"#),
            ("font-weight", "400 !important"),
            ("unicode-range", "u/**/+a/**/b"),
            ("unicode-range", "u/**/+0000000"),
            ("unicode-range", "u/**/+/**/0"),
        ] {
            let id = DescriptorId::from_ident(name).unwrap();
            assert!(
                descriptors
                    .set(id, context, &mut Parser::new(input))
                    .is_err()
            );
        }
        assert!(DescriptorId::from_ident("font").is_err());
    });
}

#[test]
fn page_selectors_and_margin_boxes_use_their_own_grammar() {
    let sheet = parse_sheet(
        r#"
        @page :notapagepseudo {}
        @page named @bad {}
        @page :first { margin-top: 1px; @top-left { content: "x"; color: red; } }
        @page named:First:left, :RIGHT {
            @not-a-margin { content: "discarded"; }
            @bottom-right { content: "x"; color: red; margin-top: 4px; bad-descriptor: 1; }
        }
    "#,
    );
    let guard = sheet.shared_lock.read();
    let [CssRule::Page(first), CssRule::Page(second)] = sheet.contents(&guard).rules(&guard) else {
        panic!()
    };
    let first = first.read_with(&guard);
    assert_eq!(first.selectors.to_css_string(), ":first");
    assert_eq!(
        first.to_css_string(&guard),
        "@page :first {\n  margin-top: 1px;\n  @top-left { content: \"x\"; color: red; }\n}"
    );
    let second = second.read_with(&guard);
    assert_eq!(second.selectors.to_css_string(), "named:first:left, :right");
    let [CssRule::Margin(margin)] = second.rules.read_with(&guard).0.as_slice() else {
        panic!()
    };
    assert_eq!(margin.name(), "bottom-right");
    assert_eq!(
        margin.to_css_string(&guard),
        r#"@bottom-right { content: "x"; color: red; margin-top: 4px; }"#
    );
}

#[test]
fn page_descriptor_fragments_expand_only_valid_page_declarations() {
    use crate::properties::{PropertyId, SourcePropertyDeclaration, parse_one_declaration_into};
    let parse = |name, value| {
        let mut declarations = SourcePropertyDeclaration::default();
        parse_one_declaration_into(
            &mut declarations,
            PropertyId::parse_enabled_for_all_content(name).ok()?,
            value,
            Origin::Author,
            &url_data(),
            None,
            style_traits::ParsingMode::DEFAULT,
            QuirksMode::NoQuirks,
            CssRuleType::Page,
        )
        .ok()?;
        Some(declarations)
    };
    let mut declarations = parse("margin", "1px 2px 3px 4px").unwrap();
    let mut block = crate::properties::PropertyDeclarationBlock::default();
    block.extend(declarations.drain(), crate::properties::Importance::Normal);
    let values = block
        .declaration_importance_iter()
        .map(|(decl, importance)| {
            crate::moli_declaration_block::declaration_entry(decl, importance).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        values
            .iter()
            .map(|entry| (entry.name.as_str(), entry.value.as_str()))
            .collect::<Vec<_>>(),
        [
            ("margin-top", "1px"),
            ("margin-right", "2px"),
            ("margin-bottom", "3px"),
            ("margin-left", "4px")
        ]
    );
    assert!(parse("margin-top", "5px").is_some());
    assert!(parse("size", "portrait").is_some());
    assert!(parse("page-orientation", "rotate-left").is_some());
    assert!(parse("marks", "crop").is_none());
    assert!(parse("bleed", "1mm").is_none());
    for invalid in [
        "1px; margin-bottom: 2px",
        "1px !important",
        "1px } @page { size: a4",
    ] {
        assert!(parse("margin-top", invalid).is_none());
    }
}

#[cfg(feature = "moli")]
fn first_rule_text(css: &str) -> Option<String> {
    let sheet = parse_sheet(css);
    let guard = sheet.shared_lock.read();
    let rule = sheet.contents(&guard).rules(&guard).first()?;
    Some(rule.to_css_string(&guard))
}

#[cfg(feature = "moli")]
#[test]
fn counter_style_descriptors_accept_images_as_single_symbols() {
    let view = first_rule_text(
        r#"@counter-style steps {
            system: numeric;
            symbols: zero "one" url(two.svg);
            prefix: url(start.svg);
            suffix: linear-gradient(yellow, blue);
            negative: url(minus.svg) ")";
            pad: 3 url(space.svg);
        }"#,
    )
    .expect("an image can be one of the symbols of a numeric counter");
    for descriptor in [
        r#"symbols: zero "one" url("two.svg");"#,
        r#"prefix: url("start.svg");"#,
        "suffix: linear-gradient(yellow, blue);",
        r#"negative: url("minus.svg") ")";"#,
        r#"pad: 3 url("space.svg");"#,
    ] {
        assert!(view.contains(descriptor), "{}", view);
    }

    let view = first_rule_text(
        r#"@counter-style ranks {
            system: additive;
            additive-symbols: 2 url(pair.svg), 1 "I";
            prefix: url(bad.svg) extra;
            suffix: linear-gradient(red, );
        }"#,
    )
    .expect("additive symbols can use images");
    assert!(view.contains(r#"additive-symbols: 2 url("pair.svg"), 1 "I";"#));
    assert!(!view.contains("prefix:"));
    assert!(!view.contains("suffix:"));
    assert!(
        first_rule_text(
            "@counter-style bad { system: numeric; symbols: linear-gradient(red, blue); }"
        )
        .is_none()
    );
}

#[cfg(feature = "moli")]
#[test]
fn named_supports_condition_preserves_declarations_and_tests_invalid_content() {
    let sheet = parse_sheet(
        "@supports-condition invalid-name {} \
         @supports-condition --Good { color: red; & { width: 10px } display: block } \
         @supports-condition --unknown { color: red; not-a-real-property: nope } \
         @supports-condition --nested { & { display: unknown-value } } \
         @supports-condition --Bad extra {} \
         @supports-condition --empty {}",
    );
    let guard = sheet.shared_lock.read();
    let rules = sheet.contents.read_with(&guard).rules.read_with(&guard);
    let definitions: Vec<_> = rules
        .0
        .iter()
        .map(|rule| match rule {
            CssRule::SupportsCondition(test) => (test.name.0.to_string(), test.supported),
            _ => panic!("unexpected rule"),
        })
        .collect();
    assert_eq!(
        definitions,
        [
            ("--Good".into(), true),
            ("--unknown".into(), false),
            ("--nested".into(), false),
            ("--empty".into(), true),
        ]
    );
    let children = rules.0[0].children(&guard);
    assert!(matches!(
        children,
        [
            CssRule::NestedDeclarations(_),
            CssRule::Style(_),
            CssRule::NestedDeclarations(_)
        ]
    ));
}

#[test]
fn named_supports_long_chain_in_either_source_order() {
    use crate::device::{Device, servo::FontMetricsProvider};
    use crate::font_metrics::FontMetrics;
    use crate::media_queries::MediaType;
    use crate::properties::{ComputedValues, style_structs::Font};
    use crate::queries::values::PrefersColorScheme;
    use crate::stylesheet_set::AuthorStylesheetSet;
    use crate::values::DashedIdent;
    use crate::values::computed::{CSSPixelLength, Length, font::GenericFontFamily};
    use crate::values::specified::font::QueryFontMetricsFlags;

    #[derive(Debug)]
    struct Metrics;

    impl FontMetricsProvider for Metrics {
        fn query_font_metrics(
            &self,
            _: bool,
            _: &Font,
            _: CSSPixelLength,
            _: QueryFontMetricsFlags,
        ) -> FontMetrics {
            FontMetrics::default()
        }

        fn base_size_for_generic(&self, _: GenericFontFamily) -> Length {
            Length::new(16.0)
        }
    }

    let device = Device::new(
        MediaType::screen(),
        QuirksMode::NoQuirks,
        euclid::Size2D::zero(),
        euclid::Size2D::zero(),
        euclid::Scale::new(1.0),
        Box::new(Metrics),
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        PrefersColorScheme::Light,
        Default::default(),
        Default::default(),
    );
    for reverse in [false, true] {
        let mut rules = vec!["@supports-condition --n0 {}".to_owned()];
        for n in 1..128 {
            rules.push(format!(
                "@supports (--n{}) {{ @supports-condition --n{n} {{}} }}",
                n - 1
            ));
        }
        if reverse {
            rules.reverse();
        }

        let sheet = parse_sheet(&rules.concat());
        let guard = sheet.shared_lock.read();
        let mut sheets = AuthorStylesheetSet::new();
        sheets.append_stylesheet(
            None,
            &Default::default(),
            DocumentStyleSheet::new(sheet.clone()),
            &guard,
        );
        let conditions = sheets
            .flush()
            .0
            .sheets
            .named_supports_conditions(&device, &guard);
        assert!(
            conditions.supports(&DashedIdent("--n127".into())),
            "reverse = {reverse}"
        );
    }
}

#[cfg(feature = "moli")]
#[test]
fn named_supports_conditions_gate_imports_in_source_order() {
    let sheet = parse_sheet(
        r#"@supports-condition --Feature { display: block }
           @import "one.css" supports(--Feature);
           @import "two.css" supports(--feature);
           @supports-condition --Feature { color: unknown-color }
           @import "three.css" supports(--Feature);
           @namespace svg "http://www.w3.org/2000/svg";"#,
    );
    let guard = sheet.shared_lock.read();
    let rules = sheet.contents.read_with(&guard).rules.read_with(&guard);
    let imports: Vec<_> = rules
        .0
        .iter()
        .filter_map(|rule| match rule {
            CssRule::Import(rule) => {
                Some(rule.read_with(&guard).supports.as_ref().unwrap().enabled)
            },
            _ => None,
        })
        .collect();
    assert_eq!(imports, [true, false, false]);
    assert!(matches!(rules.0.last(), Some(CssRule::Namespace(_))));
}

#[cfg(feature = "moli")]
#[test]
fn font_face_width_alias_uses_one_descriptor() {
    with_font_face_context(|context| {
        for name in ["font-width", "font-stretch"] {
            let id = DescriptorId::from_ident(name).unwrap();
            assert_eq!(id, DescriptorId::FontWidth);
            let mut descriptors = crate::font_face::Descriptors::default();
            descriptors
                .set(id, context, &mut Parser::new("75% 125%"))
                .unwrap();
            let mut text = CssStringWriter::new();
            descriptors.get(id, &mut text).unwrap();
            assert_eq!(text, "75% 125%");
        }
        assert_eq!(
            parse_font_face_cssom_style(context, "font-width: 90%; font-stretch: 110% !important;")
                .style_css_text(),
            "font-width: 110% !important;"
        );
    });
}

#[cfg(feature = "moli")]
#[test]
fn mixin_bodies_preserve_nested_declarations_and_argument_blocks() {
    use crate::shared_lock::ToCssWithGuard;
    let sheet = parse_sheet(
        "@apply --theme; @contents; @mixin invalid {} \
         @mixin --bad(--x, --x) {} @mixin --bad(--x <color>: 1em) {} \
         @mixin --bad() returns <color> {} \
         @mixin --theme(--x type(<color>): red, --y,) { \
           color: green; @layer reject {} > strong { color: red } \
           @media screen { @layer reject; @contents { display: block } } \
           @apply --other({red, blue}, var(--accent, red)); color: blue; \
         } \
         .target { @mixin --bad {} @contents; @apply --theme {} }",
    );
    let guard = sheet.shared_lock.read();
    let rules = sheet.contents.read_with(&guard).rules.read_with(&guard);
    assert_eq!(rules.0.len(), 2);
    let CssRule::Mixin(definition) = &rules.0[0] else {
        panic!("expected mixin")
    };
    assert_eq!(definition.rule_type(), CssRuleType::Mixin);
    assert!(definition.has_contents(&guard));
    let body = rules.0[0].children(&guard);
    assert!(matches!(
        body,
        [
            CssRule::NestedDeclarations(_),
            CssRule::Style(_),
            CssRule::Media(_),
            CssRule::Mixin(_),
            CssRule::NestedDeclarations(_)
        ]
    ));
    assert_eq!(body[2].children(&guard).len(), 1);
    assert_eq!(
        body[2].children(&guard)[0].rule_type(),
        CssRuleType::ContentsBlock
    );
    assert_eq!(body[3].rule_type(), CssRuleType::ApplyStatement);
    assert_eq!(
        body[3].to_css_string(&guard),
        "@apply --other({ red, blue }, var(--accent, red));"
    );
    let applied = rules.0[1].children(&guard);
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].rule_type(), CssRuleType::ApplyBlock);
    assert_eq!(applied[0].to_css_string(&guard), "@apply --theme { }");
}

#[cfg(feature = "moli")]
#[test]
fn mixin_arguments_keep_token_boundaries_at_eof() {
    let cases = [
        ("{--x: red}", "{ --x: red }"),
        ("{{color: red", "{ {color: red} }"),
        ("var(--shade, [red", "var(--shade, [red])"),
        ("'red", "\"red\""),
        ("'red\\", "\"red\""),
        ("\"red\\\"", "\"red\\\"\""),
        (
            "url(https://example.test/a",
            "url(https\\:\\/\\/example\\.test\\/a)",
        ),
        ("red/* trailing", "red"),
        ("var(--a, red/* open", "var(--a, red/* open*/)"),
        ("red\\", "red\u{fffd}"),
    ];
    let mut errors = Vec::new();
    for (input, expected) in cases {
        let rule = first_rule_text(&format!("a {{ @apply --m({input}")).unwrap();
        let text = format!("a {{\n  @apply --m({expected});\n}}");
        if rule != text {
            errors.push((input, rule, text));
        } else {
            assert_eq!(first_rule_text(&text).unwrap(), text);
        }
    }
    assert!(errors.is_empty(), "{errors:#?}");
}
