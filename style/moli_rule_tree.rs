//! CSSOM operations on native stylesheet rules.

use crate::{
    font_face::{DescriptorId, FontFaceRule},
    parser::ParserContext,
    stylesheets::{CssRule, Namespaces, Stylesheet},
};
use cssparser::{
    CowRcStr, DeclarationParser, Parser, ParserState, RuleBodyItemParser, RuleBodyParser,
    SourceLocation,
};
use std::sync::OnceLock;
use style_traits::{ParseError, StyleParseErrorKind};

pub fn font_face_descriptor_names() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        DescriptorId::names()
            .iter()
            .copied()
            .chain(["font-stretch"])
            .collect()
    })
}

pub fn page_descriptor_names() -> &'static [&'static str] {
    &[
        "margin",
        "margin-left",
        "margin-right",
        "margin-top",
        "margin-bottom",
        "page-orientation",
        "size",
        "marks",
        "bleed",
    ]
}

/// The cssText setter drops malformed descriptors independently.
pub fn parse_font_face_cssom_style(context: &ParserContext, text: &str) -> FontFaceRule {
    let mut rule = FontFaceRule::empty(SourceLocation { line: 0, column: 0 });
    let mut input = Parser::new(text);
    let mut parser = CssomFontFaceDescriptorParser {
        context,
        rule: &mut rule,
    };
    for _ in RuleBodyParser::new(&mut input, &mut parser) {}
    rule
}

struct CssomFontFaceDescriptorParser<'a, 'b: 'a> {
    context: &'a ParserContext<'b>,
    rule: &'a mut FontFaceRule,
}

impl<'a, 'b, 'i> cssparser::AtRuleParser<'i> for CssomFontFaceDescriptorParser<'a, 'b> {
    type Prelude = ();
    type AtRule = ();
    type Error = StyleParseErrorKind;
}

impl<'a, 'b, 'i> cssparser::QualifiedRuleParser<'i> for CssomFontFaceDescriptorParser<'a, 'b> {
    type Prelude = ();
    type QualifiedRule = ();
    type Error = StyleParseErrorKind;
}

impl<'a, 'b, 'i> RuleBodyItemParser<'i, (), StyleParseErrorKind>
    for CssomFontFaceDescriptorParser<'a, 'b>
{
    fn parse_qualified(&self) -> bool {
        false
    }

    fn parse_declarations(&self) -> bool {
        true
    }
}

impl<'a, 'b, 'i> DeclarationParser<'i> for CssomFontFaceDescriptorParser<'a, 'b> {
    type Declaration = ();
    type Error = StyleParseErrorKind;

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser,
        _declaration_start: &ParserState,
    ) -> Result<(), ParseError> {
        let Ok(id) = DescriptorId::from_ident(name.as_ref()) else {
            return Err(cssparser::ParseError::custom(
                StyleParseErrorKind::UnexpectedIdent,
            ));
        };
        self.rule
            .set_cssom_descriptor_declaration(id, self.context, input)?;
        Ok(())
    }
}

/// Rebuild the parser namespace map after a CSSOM mutation changes a top-level
/// `@namespace` rule.
///
/// The rule objects and their lock remain unchanged. This avoids serializing
/// and reparsing the stylesheet solely to update parser context for subsequent
/// `insertRule()` calls.
pub fn refresh_stylesheet_namespaces_after_cssom_mutation(stylesheet: &Stylesheet) {
    let replacement = {
        let guard = stylesheet.shared_lock.read();
        let contents = stylesheet.contents.read_with(&guard);
        let rules = contents.rules.read_with(&guard);
        let mut namespaces = Namespaces::default();
        for rule in &rules.0 {
            let CssRule::Namespace(rule) = rule else {
                continue;
            };
            let rule = rule.as_ref();
            if let Some(prefix) = &rule.prefix {
                namespaces.prefixes.insert(prefix.clone(), rule.url.clone());
            } else {
                namespaces.default = Some(rule.url.clone());
            }
        }
        contents.clone_with_namespaces(namespaces)
    };
    let mut guard = stylesheet.shared_lock.write();
    *stylesheet.contents.write_with(&mut guard) = replacement;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CssContainerConditionView {
    pub name: String,
    pub query: String,
}

/// Serialize the parsed conditions without splitting commas inside names or queries.
pub fn container_rule_cssom_conditions(
    conditions: &crate::stylesheets::container_rule::ContainerConditions,
) -> Vec<CssContainerConditionView> {
    use style_traits::ToCss;
    conditions
        .0
        .iter()
        .map(|condition| CssContainerConditionView {
            name: if condition.name().is_none() {
                String::new()
            } else {
                condition.name().to_css_string()
            },
            query: condition
                .query_condition()
                .map(ToCss::to_css_string)
                .unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
