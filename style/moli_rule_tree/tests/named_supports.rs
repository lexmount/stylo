//! Exercise the named conditions in the cascade built from parsed sheets.

use super::*;
use crate::author_styles::AuthorStyles;
use crate::device::{Device, servo::FontMetricsProvider};
use crate::font_metrics::FontMetrics;
use crate::media_queries::MediaType;
use crate::properties::{ComputedValues, style_structs::Font};
use crate::queries::values::PrefersColorScheme;
use crate::stylist::{CascadeData, Stylist};
use crate::values::DashedIdent;
use crate::values::computed::{CSSPixelLength, Length, font::GenericFontFamily};
use crate::values::specified::font::QueryFontMetricsFlags;
use std::fmt::Write;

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

fn stylist() -> Stylist {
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
    Stylist::new(device, QuirksMode::NoQuirks)
}

fn cascade(sheets: &[&str]) -> Arc<CascadeData> {
    let mut stylist = stylist();
    let mut author = AuthorStyles::new();
    let lock = SharedRwLock::new();
    for css in sheets {
        let sheet = Stylesheet::from_str(
            css,
            url_data(),
            Origin::Author,
            Arc::new(lock.wrap(MediaList::empty())),
            lock.clone(),
            Some(&TestLoader),
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::Yes,
        );
        let guard = lock.read();
        author.stylesheets.append_stylesheet(
            None,
            author.data.custom_media_map(),
            DocumentStyleSheet::new(Arc::new(sheet)),
            &guard,
        );
        author.flush(&mut stylist, &guard);
    }
    author.data
}

fn matches(data: &CascadeData, name: &str) -> bool {
    data.custom_media_map().supports(&DashedIdent(name.into()))
}

#[test]
fn long_chain_in_either_source_order() {
    for reverse in [false, true] {
        let mut css = String::new();
        for i in 0..128 {
            let n = if reverse { 127 - i } else { i };
            if n == 0 {
                css.push_str("@supports-condition --n0 {}");
            } else {
                write!(
                    css,
                    "@supports (--n{}) {{ @supports-condition --n{n} {{}} }}",
                    n - 1
                )
                .unwrap();
            }
        }
        let map = cascade(&[&css]);
        assert!(matches(&map, "--n127"), "reverse = {reverse}");
    }
}

#[test]
fn cycles_do_not_leak_into_their_dependents() {
    let map = cascade(&["@supports not (--b) { @supports-condition --a {} }
         @supports (--a) and (not (--b)) { @supports-condition --b {} }
         @supports not (--self) { @supports-condition --self {} }
         @supports not (--a) { @supports-condition --fallback {} }
         @supports (--a) { @supports-condition --dependent {} }
         @supports-condition --stable {}"]);
    for name in ["--a", "--b", "--self", "--dependent"] {
        assert!(!matches(&map, name), "{name}");
    }
    assert!(matches(&map, "--fallback"));
    assert!(matches(&map, "--stable"));
}

#[test]
fn late_overrides_reselect_nested_definitions_across_flushes() {
    let first = "@supports-condition --enabled {}
                 @supports-condition --choice { not-a-property: invalid }
                 @supports (--enabled) { @supports-condition --choice {} }";
    let second = "@supports-condition --enabled { not-a-property: invalid }
                  @media not all { @supports-condition --enabled {} }";
    assert!(matches(&cascade(&[first]), "--choice"));
    assert!(!matches(&cascade(&[first, second]), "--choice"));
    assert!(matches(
        &cascade(&[first, second, "@supports-condition --enabled {}"]),
        "--choice"
    ));
}

#[test]
fn guarded_custom_media_observes_prior_definitions_only() {
    static_prefs::set_pref!("layout.css.custom-media.enabled", true);
    let rules = "@custom-media --flag false;
        @supports (--enabled) { @custom-media --flag true; }
        @media (--flag) { @supports-condition --result {} }
        @custom-media --flag true;";
    assert!(!matches(&cascade(&[rules]), "--result"));
    // The media query has to wait for an indirectly defined name.
    let guarded = "@supports (--root) { @supports-condition --enabled {} }
        @supports-condition --root {}";
    assert!(matches(&cascade(&[rules, guarded]), "--result"));
    assert!(matches(
        &cascade(&[rules, "@supports-condition --enabled {}"]),
        "--result"
    ));
}

#[test]
fn a_decisive_operand_can_resolve_an_apparent_cycle() {
    let map = cascade(&["@supports (--root) { @supports-condition --later {} }
        @supports (--cycle) or (--later) { @supports-condition --cycle {} }
        @supports-condition --root {}
        @supports not (--never) { @supports-condition --never {} }
        @supports (--never) and (--missing) { @supports-condition --no {} }"]);
    assert!(matches(&map, "--cycle"));
    assert!(!matches(&map, "--no"));
}

#[test]
fn a_cycle_does_not_discard_an_earlier_live_candidate() {
    let map = cascade(&["@supports (--root) { @supports-condition --a {} }
        @supports not (--a) { @supports-condition --a { unknown-property: no } }
        @supports-condition --root {}
        @supports (--a) { @supports-condition --b {} }"]);
    assert!(matches(&map, "--a"));
    assert!(matches(&map, "--b"));
}

#[test]
fn a_closed_cycle_can_settle_another_condition() {
    let map = cascade(&["@supports not (--loop) { @supports-condition --loop {} }
        @supports (--other) or (not (--loop)) { @supports-condition --other {} }
        @supports (--other) { @supports-condition --consumer {} }"]);
    assert!(!matches(&map, "--loop"));
    assert!(matches(&map, "--other"));
    assert!(matches(&map, "--consumer"));
}

#[test]
fn inserting_and_removing_an_imported_definition_reindexes_the_query() {
    let root = parse_sheet(
        r#"@layer base; @import "child.css";
        @supports (--live) { .hit { color: red } }"#,
    );
    let lock = &root.shared_lock;
    let mut stylist = stylist();
    let mut author = AuthorStyles::new();
    let child = {
        let guard = lock.read();
        let CssRule::Import(import) = &root.contents(&guard).rules(&guard)[1] else {
            panic!()
        };
        author.stylesheets.append_stylesheet(
            None,
            author.data.custom_media_map(),
            DocumentStyleSheet::new(root.clone()),
            &guard,
        );
        let sheet = import.read_with(&guard).stylesheet.as_sheet().unwrap();
        sheet.contents.read_with(&guard).clone()
    };

    let mut check = |expected| {
        let guard = lock.read();
        author.stylesheets.force_dirty();
        author.flush(&mut stylist, &guard);
        assert_eq!(matches(&author.data, "--live"), expected);
        let count = author.data.normal_rules(&[]).map_or(0, |map| map.len());
        assert_eq!(count, usize::from(expected));
    };
    check(false);
    let rule = child
        .rules
        .read_with(&lock.read())
        .parse_rule_for_insert(
            lock,
            "@supports-condition --live {}",
            &child,
            0,
            CssRuleTypes::default(),
            None,
            None,
            AllowImportRules::Yes,
        )
        .unwrap();
    child.rules.write_with(&mut lock.write()).0.push(rule);
    check(true);
    child
        .rules
        .write_with(&mut lock.write())
        .remove_rule(0)
        .unwrap();
    check(false);
}

#[test]
fn a_decided_subexpression_cannot_add_a_cycle_edge() {
    let map = cascade(&[
        "@supports ((--b) and (--missing)) or (not (--a)) { @supports-condition --a {} }
         @supports not (--a) { @supports-condition --b {} }",
    ]);
    assert!(!matches(&map, "--a"));
    assert!(matches(&map, "--b"));
}

#[test]
fn appended_definitions_update_previously_indexed_selectors() {
    let query = "@supports (--live) { .hit { color: red } }";
    let on = "@supports-condition --live {}";
    let off = "@supports-condition --live { unknown-property: no }";
    for (sheets, expected) in [
        (vec![query], 0),
        (vec![query, on], 1),
        (vec![query, on, on], 1),
        (vec![query, on, off], 0),
    ] {
        let data = cascade(&sheets);
        assert_eq!(
            data.normal_rules(&[]).map_or(0, |rules| rules.len()),
            expected
        );
    }
}
