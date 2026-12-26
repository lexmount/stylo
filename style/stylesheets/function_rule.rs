/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! No-argument, untyped CSS functions with optional container-dependent results.

use crate::Atom;
use crate::computed_value_flags::ComputedValueFlags;
use crate::custom_properties::VariableValue;
use crate::derives::*;
use crate::dom::TElement;
use crate::parser::ParserContext;
use crate::shared_lock::{SharedRwLockReadGuard, ToCssWithGuard};
use crate::stylesheets::container_rule::ContainerConditions;
use crate::stylist::Stylist;
use cssparser::{
    AtRuleParser, CowRcStr, DeclarationParser, Parser, ParserState, QualifiedRuleParser,
    RuleBodyItemParser, RuleBodyParser, SourceLocation,
};
use servo_arc::Arc;
use std::fmt::{self, Write};
use style_traits::{CssStringWriter, CssWriter, ParseError, StyleParseErrorKind, ToCss};

/// An immutable @function definition. Results stay in source order.
#[derive(Debug, ToShmem)]
pub struct FunctionRule {
    /// The decoded dashed identifier, including its leading dashes.
    pub name: Atom,
    /// Position of the at-keyword.
    pub source_location: SourceLocation,
    results: Vec<FunctionResult>,
}

#[derive(Debug, ToShmem)]
struct FunctionResult {
    conditions: Option<ContainerConditions>,
    value: Arc<VariableValue>,
}

impl FunctionRule {
    pub(crate) fn parse(
        context: &ParserContext,
        input: &mut Parser,
        name: Atom,
        source_location: SourceLocation,
    ) -> Self {
        let results = RuleBodyParser::new(
            input,
            &mut BodyParser {
                context,
                allow_container: true,
            },
        )
        .flatten()
        .collect();
        Self {
            name,
            source_location,
            results,
        }
    }

    pub(crate) fn evaluate<E: TElement>(
        &self,
        stylist: &Stylist,
        element: E,
        flags: &mut ComputedValueFlags,
    ) -> Option<Arc<VariableValue>> {
        for result in self.results.iter().rev() {
            if let Some(conditions) = &result.conditions {
                // A size dependency in a function needs the same layout pass as cqw.
                flags.insert(ComputedValueFlags::USES_CONTAINER_UNITS);
                if !conditions
                    .0
                    .iter()
                    .any(|c| c.matches(stylist, element, None, flags).to_bool(false))
                {
                    continue;
                }
            }
            return Some(result.value.clone());
        }
        None
    }
}

impl ToCssWithGuard for FunctionRule {
    fn to_css(&self, _: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        dest.write_str("@function ")?;
        cssparser::serialize_identifier(&self.name, dest)?;
        dest.write_str("() { ")?;
        for result in &self.results {
            if let Some(conditions) = &result.conditions {
                dest.write_str("@container ")?;
                conditions.to_css(&mut CssWriter::new(dest))?;
                dest.write_str(" { ")?;
            }
            dest.write_str("result: ")?;
            dest.write_str(&result.value.css)?;
            dest.write_str("; ")?;
            if result.conditions.is_some() {
                dest.write_str("} ")?;
            }
        }
        dest.write_char('}')
    }
}

struct BodyParser<'a, 'b> {
    context: &'a ParserContext<'b>,
    allow_container: bool,
}

impl<'i> DeclarationParser<'i> for BodyParser<'_, '_> {
    type Declaration = FunctionResult;
    type Error = StyleParseErrorKind;

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _: &ParserState,
    ) -> Result<FunctionResult, ParseError> {
        if !name.eq_ignore_ascii_case("result") {
            return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
        }
        input.skip_whitespace();
        let value = VariableValue::parse(
            input,
            Some(&self.context.namespaces.prefixes),
            self.context.url_data,
        )?;
        Ok(FunctionResult {
            conditions: None,
            value: Arc::new(value),
        })
    }
}

impl<'i> AtRuleParser<'i> for BodyParser<'_, '_> {
    type Prelude = ContainerConditions;
    type AtRule = FunctionResult;
    type Error = StyleParseErrorKind;

    fn parse_prelude(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
    ) -> Result<ContainerConditions, ParseError> {
        if !self.allow_container || !name.eq_ignore_ascii_case("container") {
            return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
        }
        ContainerConditions::parse(self.context, input)
    }

    fn parse_block(
        &mut self,
        conditions: ContainerConditions,
        _: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<FunctionResult, ParseError> {
        let mut body = BodyParser {
            context: self.context,
            allow_container: false,
        };
        let mut result = RuleBodyParser::new(input, &mut body)
            .flatten()
            .last()
            .ok_or_else(|| ParseError::custom(StyleParseErrorKind::UnspecifiedError))?;
        result.conditions = Some(conditions);
        Ok(result)
    }
}

impl<'i> QualifiedRuleParser<'i> for BodyParser<'_, '_> {
    type Prelude = ();
    type QualifiedRule = FunctionResult;
    type Error = StyleParseErrorKind;
}

impl<'i> RuleBodyItemParser<'i, FunctionResult, StyleParseErrorKind> for BodyParser<'_, '_> {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use crate::moli_rule_tree::tests::parse_sheet;
    use crate::shared_lock::ToCssWithGuard;
    use crate::stylesheets::{CssRuleType, StylesheetInDocument};

    #[test]
    fn function_rules_recover_and_serialize_in_source_order() {
        let sheet = parse_sheet(
            r#"
            @function color() { result: no; }
            @function --ignored(42) { result: no; }
            @FuNcTiOn --n\61 me(/**/) {
                result: "a;b";
                @container (width > 1px) {
                    result: old;
                    @container (width > 2px) { result: ignored; }
                    result: 5px;
                }
                @container ??? { result: ignored; }
                result: last;
            }
            @function --empty() { result:; }
            div { content: "@function --quoted() {}"; }
        "#,
        );
        let guard = sheet.shared_lock.read();
        let rules = sheet.contents(&guard).rules(&guard);
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].rule_type(), CssRuleType::Function);
        let serialized = rules[0].to_css_string(&guard);
        assert_eq!(
            serialized,
            r#"@function --name() { result: "a;b"; @container (width > 1px) { result: 5px; } result: last; }"#
        );
        assert_eq!(
            rules[1].to_css_string(&guard),
            "@function --empty() { result: ; }"
        );
        assert_eq!(rules[2].rule_type(), CssRuleType::Style);
        let reparsed = parse_sheet(&serialized);
        let guard = reparsed.shared_lock.read();
        let [rule] = reparsed.contents(&guard).rules(&guard) else {
            panic!("expected one function")
        };
        assert_eq!(rule.to_css_string(&guard), serialized);
    }
}
