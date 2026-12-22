/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native rule nodes for CSS mixin definitions, applications and contents.
//! <https://drafts.csswg.org/css-mixins-1/#defining-mixins>

use super::function_rule::{FunctionParameter, parse_parameters, parse_value, write_parameters};
use super::{CssRule, CssRuleType, CssRules};
use crate::custom_properties::{VariableValue, parse_custom_function_argument};
use crate::derives::*;
use crate::parser::ParserContext;
use crate::shared_lock::{
    DeepCloneWithLock, Locked, SharedRwLock, SharedRwLockReadGuard, ToCssWithGuard,
};
use crate::values::DashedIdent;
use cssparser::{Parser, SourceLocation, Token};
use servo_arc::Arc;
use std::fmt::{self, Write};
use style_traits::{CssStringWriter, CssWriter, ParseError, ToCss};

/// The prelude is shared by the statement and block forms of a rule.
#[derive(Clone, Debug, ToShmem)]
pub enum MixinPrelude {
    /// A named definition with optional typed parameters.
    Definition(DashedIdent, Vec<FunctionParameter>),
    /// An invocation. An omitted argument is distinct from a missing list.
    Apply(DashedIdent, Vec<Option<Arc<VariableValue>>>),
    /// The insertion point for a caller-supplied block.
    Contents,
}

impl MixinPrelude {
    pub(crate) fn definition(
        context: &ParserContext,
        input: &mut Parser,
    ) -> Result<Self, ParseError> {
        if let Ok(ident) = input.try_parse(|p| p.expect_ident_cloned()) {
            return Ok(Self::Definition(DashedIdent::from_ident(&ident)?, vec![]));
        }
        let name = DashedIdent::from_ident(input.expect_function()?)?;
        Ok(Self::Definition(name, parse_parameters(context, input)?))
    }

    pub(crate) fn application(
        context: &ParserContext,
        input: &mut Parser,
    ) -> Result<Self, ParseError> {
        if let Ok(ident) = input.try_parse(|p| p.expect_ident_cloned()) {
            return Ok(Self::Apply(DashedIdent::from_ident(&ident)?, vec![]));
        }
        let name = DashedIdent::from_ident(input.expect_function()?)?;
        let arguments = input.parse_nested_block(|input| {
            let mut args = vec![];
            while !input.is_exhausted() {
                let value =
                    parse_custom_function_argument(input, |input| parse_argument(context, input))?;
                args.push(value.map(Arc::new));
                if !input.is_exhausted() {
                    input.expect_comma()?;
                }
            }
            Ok(args)
        })?;
        Ok(Self::Apply(name, arguments))
    }
}

/// Keep the author's spelling for complete tokens. If EOF split a token,
/// serialize its decoded contents before appending the implicit delimiters.
/// This applies only to the argument boundary, not comments inside a block.
fn parse_argument(
    context: &ParserContext,
    input: &mut Parser,
) -> Result<VariableValue, ParseError> {
    input.skip_whitespace();
    let start = input.position();
    let value = parse_value(context, input)?;
    let raw = input.slice_from(start);
    if value.css_text() == raw.trim_ascii_end() {
        return Ok(value);
    }

    let mut tokens = crate::values::Parser::new(raw);
    loop {
        let start = tokens.position();
        let Ok(token) = tokens.next_including_whitespace_and_comments() else {
            return Ok(value);
        };
        let mut fixed = match token {
            Token::QuotedString(text) => {
                let mut fixed = String::new();
                cssparser::serialize_string(text, &mut fixed).unwrap();
                fixed
            },
            Token::UnquotedUrl(url) => {
                let mut fixed = String::from("url(");
                cssparser::serialize_identifier(url, &mut fixed).unwrap();
                fixed.push(')');
                fixed
            },
            Token::Comment(_) => String::new(),
            _ => continue,
        };
        if tokens.position().byte_index() != raw.len() {
            continue;
        }
        fixed.insert_str(0, &raw[..start.byte_index()]);
        return parse_value(context, &mut crate::values::Parser::new(&fixed));
    }
}

/// Preserve grouping of free-form argument values. A delimiter in a
/// nested function, string or block does not separate arguments.
fn write_argument<W: Write>(css: &str, dest: &mut CssWriter<W>) -> fmt::Result {
    let mut input = crate::values::Parser::new(css);
    while let Ok(token) = input.next() {
        if matches!(
            token,
            Token::Comma | Token::CurlyBracketBlock | Token::Colon
        ) {
            return write!(dest, "{{ {css} }}");
        }
    }
    dest.write_str(css)
}

impl ToCss for MixinPrelude {
    fn to_css<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        match self {
            Self::Definition(name, parameters) => {
                dest.write_str("@mixin ")?;
                name.to_css(dest)?;
                if !parameters.is_empty() {
                    write_parameters(parameters, dest)?;
                }
            },
            Self::Apply(name, args) => {
                dest.write_str("@apply ")?;
                name.to_css(dest)?;
                if !args.is_empty() {
                    dest.write_char('(')?;
                    for (i, arg) in args.iter().enumerate() {
                        if i != 0 {
                            dest.write_str(", ")?;
                        }
                        if let Some(value) = arg {
                            write_argument(value.css_text(), dest)?;
                        }
                    }
                    if matches!(args.last(), Some(None)) {
                        dest.write_char(',')?;
                    }
                    dest.write_char(')')?;
                }
            },
            Self::Contents => dest.write_str("@contents")?,
        }
        Ok(())
    }
}

/// A missing block denotes a statement, distinct from an empty block.
#[derive(Debug, ToShmem)]
pub struct MixinRule {
    /// The definition, invocation, or contents placeholder.
    pub prelude: MixinPrelude,
    /// The definition body, supplied contents, or fallback.
    pub rules: Option<Arc<Locked<CssRules>>>,
    /// The line and column of the rule.
    pub source_location: SourceLocation,
}

impl MixinRule {
    /// The CSSOM interface depends on whether a block was supplied.
    pub fn rule_type(&self) -> CssRuleType {
        match self.prelude {
            MixinPrelude::Definition(..) => CssRuleType::Mixin,
            MixinPrelude::Apply(..) if self.rules.is_some() => CssRuleType::ApplyBlock,
            MixinPrelude::Apply(..) => CssRuleType::ApplyStatement,
            MixinPrelude::Contents if self.rules.is_some() => CssRuleType::ContentsBlock,
            MixinPrelude::Contents => CssRuleType::ContentsStatement,
        }
    }

    /// Check the live rule tree, including placeholders nested in conditionals.
    pub fn has_contents(&self, guard: &SharedRwLockReadGuard) -> bool {
        fn contains(rules: &[CssRule], guard: &SharedRwLockReadGuard) -> bool {
            rules.iter().any(|rule| {
                matches!(rule, CssRule::Mixin(r) if matches!(r.prelude, MixinPrelude::Contents))
                    || contains(rule.children(guard), guard)
            })
        }
        self.rules
            .as_ref()
            .is_some_and(|rules| contains(&rules.read_with(guard).0, guard))
    }
}

impl DeepCloneWithLock for MixinRule {
    fn deep_clone_with_lock(&self, lock: &SharedRwLock, guard: &SharedRwLockReadGuard) -> Self {
        Self {
            prelude: self.prelude.clone(),
            rules: self.rules.as_ref().map(|rules| {
                Arc::new(lock.wrap(rules.read_with(guard).deep_clone_with_lock(lock, guard)))
            }),
            source_location: self.source_location,
        }
    }
}

impl ToCssWithGuard for MixinRule {
    fn to_css(&self, guard: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        self.prelude.to_css(&mut CssWriter::new(dest))?;
        let Some(rules) = &self.rules else {
            return dest.write_char(';');
        };
        let rules = rules.read_with(guard);
        if matches!(self.prelude, MixinPrelude::Definition(..)) {
            return rules.to_css_block(guard, dest);
        }
        dest.write_str(" {")?;
        for rule in &rules.0 {
            if !rule.is_empty_declarations_rule(guard) {
                dest.write_char(' ')?;
                rule.to_css(guard, dest)?;
            }
        }
        dest.write_str(" }")
    }
}
