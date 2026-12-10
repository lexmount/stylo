/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Custom function definitions and their descriptors.

use crate::Atom;
use crate::custom_properties::{VariableValue, parse_name};
use crate::derives::*;
use crate::media_queries::MediaList;
use crate::parser::ParserContext;
use crate::properties::CSSWideKeyword;
use crate::properties_and_values::syntax::Descriptor;
use crate::properties_and_values::value::{AllowComputationallyDependent, SpecifiedValue};
use crate::selector_map::PrecomputedHashSet;
use crate::shared_lock::{
    DeepCloneWithLock, Locked, SharedRwLock, SharedRwLockReadGuard, ToCssWithGuard,
};
use crate::stylesheets::container_rule::{ContainerCondition, ContainerConditions, ContainerRule};
use crate::stylesheets::media_rule::MediaRule;
use crate::stylesheets::supports_rule::{SupportsCondition, SupportsRule};
use crate::stylesheets::{CssRule, CssRuleType, CssRules};
use crate::values::DashedIdent;
use cssparser::{
    AtRuleParser, BasicParseErrorKind, CowRcStr, DeclarationParser, Delimiter, Parser, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, SourceLocation, Token,
    match_ignore_ascii_case,
};
use servo_arc::Arc;
use std::fmt::{self, Write};
use style_traits::arc_slice::ArcSlice;
use style_traits::{CssStringWriter, CssWriter, ParseError, StyleParseErrorKind, ToCss};

/// A custom function definition.
#[derive(Debug, ToShmem)]
pub struct FunctionRule {
    /// The function name, parameters, and return type.
    pub signature: FunctionSignature,
    /// The descriptors and conditional rules in the function body.
    pub rules: Arc<Locked<CssRules>>,
    /// The line and column of the definition.
    pub source_location: SourceLocation,
}

impl FunctionRule {
    pub(crate) fn parse_body(
        context: &mut ParserContext,
        lock: &SharedRwLock,
        return_type: &Descriptor,
        input: &mut Parser,
    ) -> Arc<Locked<CssRules>> {
        let mut parser = FunctionBodyParser {
            context,
            lock: Some(lock),
            return_type,
        };
        let mut rules = Vec::new();
        let mut declarations = FunctionDeclarations {
            descriptors: Vec::new(),
            return_type: return_type.clone(),
        };
        for item in RuleBodyParser::new(input, &mut parser).flatten() {
            match item {
                FunctionBodyItem::Descriptor(name, value) => declarations.set(name, value),
                FunctionBodyItem::Rule(rule) => {
                    declarations.flush(&mut rules, lock);
                    rules.push(rule);
                },
            }
        }
        declarations.flush(&mut rules, lock);
        CssRules::new(rules, lock)
    }

    /// Parse one conditional group for insertion into a function body.
    pub fn parse_conditional_rule(
        context: &mut ParserContext,
        lock: &SharedRwLock,
        return_type: &Descriptor,
        input: &mut Parser,
    ) -> Result<CssRule, ParseError> {
        let mut parser = FunctionBodyParser {
            context,
            lock: Some(lock),
            return_type,
        };
        match cssparser::parse_one_rule(input, &mut parser)? {
            FunctionBodyItem::Rule(rule) => Ok(rule),
            FunctionBodyItem::Descriptor(..) => unreachable!(),
        }
    }
}

impl DeepCloneWithLock for FunctionRule {
    fn deep_clone_with_lock(&self, lock: &SharedRwLock, guard: &SharedRwLockReadGuard) -> Self {
        let rules = self
            .rules
            .read_with(guard)
            .deep_clone_with_lock(lock, guard);
        Self {
            signature: self.signature.clone(),
            rules: Arc::new(lock.wrap(rules)),
            source_location: self.source_location,
        }
    }
}

impl ToCssWithGuard for FunctionRule {
    fn to_css(&self, guard: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        dest.write_str("@function ")?;
        self.signature.to_css(&mut CssWriter::new(dest))?;
        dest.write_str(" {")?;
        for rule in &self.rules.read_with(guard).0 {
            if rule.is_empty_declarations_rule(guard) {
                continue;
            }
            dest.write_char(' ')?;
            rule.to_css(guard, dest)?;
        }
        dest.write_str(" }")
    }
}

/// The prelude of an `@function` rule.
#[derive(Clone, Debug, ToShmem)]
pub struct FunctionSignature {
    /// The tree-scoped function name.
    pub name: DashedIdent,
    /// The parameters, in declaration order.
    pub parameters: Vec<FunctionParameter>,
    /// The grammar for the result, universal when omitted.
    pub return_type: Descriptor,
}

impl FunctionSignature {
    pub(crate) fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let name = DashedIdent::from_ident(input.expect_function()?)?;
        let parameters = input.parse_nested_block(|input| {
            let mut parameters = Vec::new();
            let mut names = PrecomputedHashSet::default();
            while !input.is_exhausted() {
                let parameter = input.parse_until_before(Delimiter::Comma, |input| {
                    FunctionParameter::parse(context, input)
                })?;
                if !names.insert(parameter.name.0.clone()) {
                    return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
                }
                parameters.push(parameter);
                if !input.is_exhausted() {
                    input.expect_comma()?;
                }
            }
            Ok(parameters)
        })?;
        let return_type = if input
            .try_parse(|input| input.expect_ident_matching("returns"))
            .is_ok()
        {
            parse_css_type(input)?
        } else {
            Descriptor::universal()
        };
        Ok(Self {
            name,
            parameters,
            return_type,
        })
    }
}

impl ToCss for FunctionSignature {
    fn to_css<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        self.name.to_css(dest)?;
        dest.write_char('(')?;
        for (index, parameter) in self.parameters.iter().enumerate() {
            if index != 0 {
                dest.write_str(", ")?;
            }
            parameter.to_css(dest)?;
        }
        dest.write_char(')')?;
        if !self.return_type.is_universal() {
            dest.write_str(" returns ")?;
            write_css_type(&self.return_type, dest)?;
        }
        Ok(())
    }
}

/// An argument accepted by a custom function.
#[derive(Clone, Debug, ToShmem)]
pub struct FunctionParameter {
    /// The custom property name used to refer to the argument.
    pub name: DashedIdent,
    /// The syntax to apply to the supplied argument.
    pub syntax: Descriptor,
    /// The default value to use when the corresponding argument is invalid or absent.
    pub default_value: Option<Arc<VariableValue>>,
}

impl FunctionParameter {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let ident = input.expect_ident_cloned()?;
        let name = parse_function_variable_name(&ident)?;
        let mut syntax = Descriptor::universal();
        let mut default_value = None;
        if input.is_exhausted() {
            return Ok(Self {
                name,
                syntax,
                default_value,
            });
        }
        let mut has_default = input.try_parse(|input| input.expect_colon()).is_ok();
        if !has_default {
            syntax = parse_css_type(input)?;
            has_default = input.try_parse(|input| input.expect_colon()).is_ok();
        }
        if has_default {
            let value = parse_value(context, input)?;
            if !value_matches_function_syntax(context, &syntax, &value) {
                return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
            }
            default_value = Some(Arc::new(value));
        }
        Ok(Self {
            name,
            syntax,
            default_value,
        })
    }
}

impl ToCss for FunctionParameter {
    fn to_css<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        self.name.to_css(dest)?;
        if !self.syntax.is_universal() {
            dest.write_char(' ')?;
            write_css_type(&self.syntax, dest)?;
        }
        if let Some(value) = &self.default_value {
            dest.write_char(':')?;
            if !value.css_text().is_empty() {
                dest.write_char(' ')?;
                dest.write_str(value.css_text())?;
            }
        }
        Ok(())
    }
}

fn parse_function_variable_name(ident: &CowRcStr) -> Result<DashedIdent, ParseError> {
    parse_name(ident).map_err(|_| ParseError::custom(StyleParseErrorKind::UnexpectedIdent))?;
    DashedIdent::from_ident(ident)
}

fn parse_css_type(input: &mut Parser) -> Result<Descriptor, ParseError> {
    if input
        .try_parse(|input| input.expect_function_matching("type"))
        .is_ok()
    {
        return input.parse_nested_block(Descriptor::from_css_parser);
    }
    Descriptor::from_single_component(input)
}

fn write_css_type<W: Write>(syntax: &Descriptor, dest: &mut CssWriter<W>) -> fmt::Result {
    if syntax.components.len() == 1 && syntax.specified_string().is_none() {
        return syntax.to_css(dest);
    }
    dest.write_str("type(")?;
    syntax.to_css(dest)?;
    dest.write_char(')')
}

fn parse_value(context: &ParserContext, input: &mut Parser) -> Result<VariableValue, ParseError> {
    input.skip_whitespace();
    input.parse_entirely(|input| {
        VariableValue::parse(input, Some(&context.namespaces.prefixes), context.url_data)
    })
}

fn value_matches_function_syntax(
    context: &ParserContext,
    syntax: &Descriptor,
    value: &VariableValue,
) -> bool {
    if syntax.is_universal() || value.has_references() {
        return true;
    }
    let mut input = crate::values::Parser::new(value.css_text());
    if input.try_parse(CSSWideKeyword::parse).is_ok() {
        return true;
    }
    let state = input.state();
    if contains_custom_function(&mut input) {
        return true;
    }
    input.reset(&state);
    input
        .parse_entirely(|input| {
            SpecifiedValue::parse(
                input,
                syntax,
                context.url_data,
                Some(&context.namespaces.prefixes),
                AllowComputationallyDependent::Yes,
                Default::default(),
            )
        })
        .is_ok()
}

fn contains_custom_function(input: &mut Parser) -> bool {
    while let Ok(token) = input.next() {
        match *token {
            Token::Function(ref name) if name.starts_with("--") => return true,
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                if input
                    .parse_nested_block(|input| {
                        let found = contains_custom_function(input);
                        exhaust(input);
                        Ok::<_, ParseError>(found)
                    })
                    .unwrap_or(false)
                {
                    return true;
                }
            },
            _ => {},
        }
    }
    false
}

fn exhaust(input: &mut Parser) {
    while input.next_including_whitespace_and_comments().is_ok() {}
}

/// A valid descriptor in a custom function body.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum FunctionDescriptorName {
    /// The destination of the computed result.
    Result,
    /// A local custom property.
    Variable(DashedIdent),
}

impl FunctionDescriptorName {
    fn parse(name: &str) -> Result<Self, ParseError> {
        if name.eq_ignore_ascii_case("result") {
            return Ok(Self::Result);
        }
        parse_name(name).map_err(|_| ParseError::custom(StyleParseErrorKind::UnexpectedIdent))?;
        Ok(Self::Variable(DashedIdent(Atom::from(name))))
    }

    /// The unescaped CSSOM name of this descriptor.
    pub fn name(&self) -> String {
        match self {
            Self::Result => String::from("result"),
            Self::Variable(name) => name.0.to_string(),
        }
    }
}

/// A contiguous block of descriptors in an `@function` body.
#[derive(Clone, Debug, Default, ToShmem)]
pub struct FunctionDeclarations {
    /// The surviving declarations, in CSSOM declaration order.
    pub descriptors: Vec<(FunctionDescriptorName, Arc<VariableValue>)>,
    /// The grammar for `result`, retained even if the group is detached.
    pub return_type: Descriptor,
}

impl FunctionDeclarations {
    fn set(&mut self, name: FunctionDescriptorName, value: Arc<VariableValue>) {
        if let Some((_, previous)) = self.descriptors.iter_mut().find(|(key, _)| *key == name) {
            *previous = value;
        } else {
            self.descriptors.push((name, value));
        }
    }

    fn flush(&mut self, rules: &mut Vec<CssRule>, lock: &SharedRwLock) {
        if !self.descriptors.is_empty() {
            let block = Self {
                descriptors: std::mem::take(&mut self.descriptors),
                return_type: self.return_type.clone(),
            };
            rules.push(CssRule::FunctionDeclarations(Arc::new(lock.wrap(block))));
        }
    }

    /// Parse a descriptor block, ignoring rules and invalid declarations.
    pub fn parse_descriptors(
        context: &mut ParserContext,
        return_type: &Descriptor,
        input: &mut Parser,
    ) -> Self {
        let mut parser = FunctionBodyParser {
            context,
            lock: None,
            return_type,
        };
        let mut declarations = Self {
            descriptors: Vec::new(),
            return_type: return_type.clone(),
        };
        for item in RuleBodyParser::new(input, &mut parser).flatten() {
            let FunctionBodyItem::Descriptor(name, value) = item else {
                unreachable!()
            };
            declarations.set(name, value);
        }
        declarations
    }

    /// Set a single descriptor after validating its complete value.
    pub fn set_descriptor(
        &mut self,
        context: &ParserContext,
        name: &str,
        input: &mut Parser,
    ) -> Result<(), ParseError> {
        let (name, value) = parse_descriptor(context, &self.return_type, name, input)?;
        self.set(name, value);
        Ok(())
    }

    /// Remove one descriptor, returning its previous value.
    pub fn remove_descriptor(&mut self, name: &str) -> Option<Arc<VariableValue>> {
        let name = FunctionDescriptorName::parse(name).ok()?;
        let index = self.descriptors.iter().position(|(key, _)| *key == name)?;
        Some(self.descriptors.remove(index).1)
    }

    /// Read a descriptor's specified value.
    pub fn descriptor_value(&self, name: &str) -> Option<&str> {
        let name = FunctionDescriptorName::parse(name).ok()?;
        self.descriptors
            .iter()
            .find_map(|(key, value)| (*key == name).then(|| value.css_text()))
    }
}

impl ToCssWithGuard for FunctionDeclarations {
    fn to_css(&self, _: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        for (index, (name, value)) in self.descriptors.iter().enumerate() {
            if index != 0 {
                dest.write_char(' ')?;
            }
            match name {
                FunctionDescriptorName::Result => dest.write_str("result")?,
                FunctionDescriptorName::Variable(name) => name.to_css(&mut CssWriter::new(dest))?,
            }
            dest.write_str(": ")?;
            dest.write_str(value.css_text())?;
            dest.write_char(';')?;
        }
        Ok(())
    }
}

enum FunctionBodyItem {
    Descriptor(FunctionDescriptorName, Arc<VariableValue>),
    Rule(CssRule),
}

enum FunctionCondition {
    Media(MediaList),
    Supports(SupportsCondition),
    Container(ContainerConditions),
}

struct FunctionBodyParser<'a, 'context> {
    context: &'a mut ParserContext<'context>,
    lock: Option<&'a SharedRwLock>,
    return_type: &'a Descriptor,
}

fn parse_descriptor(
    context: &ParserContext,
    return_type: &Descriptor,
    name: &str,
    input: &mut Parser,
) -> Result<(FunctionDescriptorName, Arc<VariableValue>), ParseError> {
    let name = FunctionDescriptorName::parse(name)?;
    let value = parse_value(context, input)?;
    if name == FunctionDescriptorName::Result
        && !value_matches_function_syntax(context, return_type, &value)
    {
        return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
    }
    Ok((name, Arc::new(value)))
}

impl<'i> DeclarationParser<'i> for FunctionBodyParser<'_, '_> {
    type Declaration = FunctionBodyItem;
    type Error = StyleParseErrorKind;

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _: &ParserState,
    ) -> Result<Self::Declaration, ParseError> {
        let (name, value) = parse_descriptor(self.context, self.return_type, &name, input)?;
        Ok(FunctionBodyItem::Descriptor(name, value))
    }
}

impl<'i> AtRuleParser<'i> for FunctionBodyParser<'_, '_> {
    type Prelude = FunctionCondition;
    type AtRule = FunctionBodyItem;
    type Error = StyleParseErrorKind;

    fn parse_prelude(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
    ) -> Result<Self::Prelude, ParseError> {
        if self.lock.is_none() {
            return Err(ParseError::from_basic_kind(
                BasicParseErrorKind::AtRuleInvalid,
            ));
        }
        Ok(match_ignore_ascii_case! { &name,
            "media" => FunctionCondition::Media(MediaList::parse(self.context, input)),
            "supports" => FunctionCondition::Supports(SupportsCondition::parse(input)?),
            "container" if static_prefs::pref!("layout.container-queries.enabled") => {
                let conditions = input.parse_comma_separated(|input| {
                    ContainerCondition::parse(self.context, input)
                })?;
                FunctionCondition::Container(ContainerConditions(ArcSlice::from_iter(conditions.into_iter())))
            },
            _ => return Err(ParseError::from_basic_kind(BasicParseErrorKind::AtRuleInvalid)),
        })
    }

    fn parse_block(
        &mut self,
        condition: FunctionCondition,
        start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Self::AtRule, ParseError> {
        let lock = self
            .lock
            .expect("conditional rule parsed with a stylesheet lock");
        let source_location = start.source_location();
        let rules = FunctionRule::parse_body(self.context, lock, self.return_type, input);
        let rule = match condition {
            FunctionCondition::Media(media) => CssRule::Media(Arc::new(MediaRule {
                media_queries: Arc::new(lock.wrap(media)),
                rules,
                source_location,
            })),
            FunctionCondition::Supports(condition) => {
                let enabled = self
                    .context
                    .nest_for_rule(CssRuleType::Style, |context| condition.eval(context));
                CssRule::Supports(Arc::new(SupportsRule {
                    condition,
                    rules,
                    enabled,
                    source_location,
                }))
            },
            FunctionCondition::Container(conditions) => {
                CssRule::Container(Arc::new(ContainerRule {
                    conditions,
                    rules,
                    source_location,
                }))
            },
        };
        Ok(FunctionBodyItem::Rule(rule))
    }
}

impl<'i> QualifiedRuleParser<'i> for FunctionBodyParser<'_, '_> {
    type Prelude = ();
    type QualifiedRule = FunctionBodyItem;
    type Error = StyleParseErrorKind;
}

impl<'i> RuleBodyItemParser<'i, FunctionBodyItem, StyleParseErrorKind>
    for FunctionBodyParser<'_, '_>
{
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        false
    }
}

#[cfg(all(test, feature = "moli"))]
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
            r#"@function --name() { result: "a;b"; @container (width > 1px) {
  result: old;
  @container (width > 2px) {
  result: ignored;
}
  result: 5px;
} result: last; }"#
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
