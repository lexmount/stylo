/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Parsing and substitution of inline CSS conditionals.

use super::*;
use crate::queries::condition::{IfCondition, IfTest};
use crate::stylesheets::{CustomMediaEvaluator, Namespaces};
use selectors::kleene_value::KleeneValue;

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct IfFunction {
    pub(crate) branches: Box<[IfBranch]>,
    namespaces: Option<ThinVec<(Prefix, Namespace)>>,
}

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct IfBranch {
    pub(crate) condition: BranchArgument,
    pub(crate) result: BranchArgument,
}

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct BranchArgument {
    pub(crate) value: VariableValue,
    pub(super) offset: usize,
}

impl IfFunction {
    pub(super) fn parse(
        input: &mut Parser,
        function_start: SourcePosition,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        end_recovery: &mut ValueEndRecovery,
    ) -> Result<Self, ParseError> {
        let mut branches = Vec::new();
        loop {
            let condition = BranchArgument::parse_condition(
                input,
                function_start,
                namespaces,
                url_data,
                end_recovery,
            )?;
            if Parser::new(&condition.value.css).is_exhausted() {
                return Err(ParseError::unexpected_token());
            }
            let result = BranchArgument::parse_result(
                input,
                function_start,
                namespaces,
                url_data,
                end_recovery,
            )?;
            branches.push(IfBranch { condition, result });
            if input.is_exhausted() {
                break;
            }
            input.expect_semicolon()?;
            if input.is_exhausted() {
                break;
            }
        }
        let namespaces = namespaces.map(|map| {
            map.iter()
                .map(|(prefix, namespace)| (prefix.clone(), namespace.clone()))
                .collect()
        });
        Ok(Self {
            branches: branches.into_boxed_slice(),
            namespaces,
        })
    }

    pub(crate) fn arguments(&self) -> impl Iterator<Item = &BranchArgument> {
        self.branches
            .iter()
            .flat_map(|branch| [&branch.condition, &branch.result])
    }

    fn parser_context<'a>(
        &self,
        url_data: &'a UrlExtraData,
        computed_context: &computed::Context,
    ) -> ParserContext<'a> {
        let namespaces = Namespaces {
            prefixes: self
                .namespaces
                .as_ref()
                .map(|ns| ns.iter().cloned().collect())
                .unwrap_or_default(),
            ..Namespaces::default()
        };
        ParserContext::new(
            Origin::Author,
            url_data,
            Some(CssRuleType::Style),
            ParsingMode::DEFAULT,
            computed_context.quirks_mode,
            Cow::Owned(namespaces),
            None,
            None,
            Default::default(),
        )
    }

    pub(crate) fn resolve_condition(
        &self,
        branch: &IfBranch,
        substitution_functions: &ComputedSubstitutionFunctions,
        stylist: &Stylist,
        computed_context: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
        traversal: &mut SubstitutionTraversal,
    ) -> (Option<IfCondition>, bool) {
        let mut unresolved = 0;
        let Ok(value) = substitute_internal(
            &branch.condition.value,
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
            None,
            Some(&mut unresolved),
        ) else {
            return (None, false);
        };
        let mut context = self.parser_context(&branch.condition.value.url_data, computed_context);
        let condition = context
            .parse_with_random_scope(traversal.early_random.as_ref(), |context| {
                Parser::new(&value.css).parse_entirely(|input| IfCondition::parse(context, input))
            })
            .ok()
            .filter(|condition| {
                unresolved == 0 || condition.unresolved_style_values() == unresolved
            });
        (condition, value.attr_tainted)
    }

    pub(crate) fn evaluate_device_test(
        &self,
        test: &IfTest,
        url_data: &UrlExtraData,
        context: &computed::Context,
    ) -> KleeneValue {
        match test {
            IfTest::Supports(condition) => condition
                .eval(&self.parser_context(url_data, context))
                .into(),
            IfTest::Media(condition) => {
                // Inline media tests aren't listed in the stylesheet's conditional rules.
                context
                    .builder
                    .add_flags(ComputedValueFlags::USES_VIEWPORT_UNITS);
                computed::Context::for_media_query_evaluation(
                    context.device(),
                    context.quirks_mode,
                    |media_context| {
                        condition.matches(
                            media_context,
                            &mut CustomMediaEvaluator::none(),
                            &mut AttributeTracker::new_dummy(),
                        )
                    },
                )
            },
            IfTest::Style(_) => unreachable!("a style test needs the current substitution map"),
        }
    }

    pub(super) fn substitute<'a>(
        &'a self,
        substitution_functions: &'a ComputedSubstitutionFunctions,
        stylist: &Stylist,
        context: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
        traversal: &mut SubstitutionTraversal,
    ) -> Result<Substitution<'a>, ()> {
        context.rule_cache_conditions.borrow_mut().set_uncacheable();
        let mut attr_tainted = false;
        for branch in self.branches.iter() {
            let (condition, tainted) = self.resolve_condition(
                branch,
                substitution_functions,
                stylist,
                context,
                attribute_tracker,
                traversal,
            );
            attr_tainted |= tainted;
            let Some(condition) = condition else { continue };
            let matches = condition.matches(&mut |test| {
                if let IfTest::Style(query) = test {
                    query.matches_features(&mut |feature| {
                        feature.matches_inline(
                            context,
                            substitution_functions,
                            stylist,
                            attribute_tracker,
                            &mut attr_tainted,
                        )
                    })
                } else {
                    self.evaluate_device_test(test, &branch.condition.value.url_data, context)
                }
            });
            if matches != KleeneValue::True {
                continue;
            }
            let mut result = substitute_internal(
                &branch.result.value,
                substitution_functions,
                stylist,
                context,
                attribute_tracker,
                traversal,
                None,
                None,
            )?;
            result.attr_tainted |= attr_tainted;
            return Ok(result);
        }
        Ok(Substitution {
            attr_tainted,
            ..Substitution::default()
        })
    }
}

impl BranchArgument {
    fn parse_condition(
        input: &mut Parser,
        function_start: SourcePosition,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        end_recovery: &mut ValueEndRecovery,
    ) -> Result<Self, ParseError> {
        input.skip_whitespace();
        if input
            .try_parse(|input| input.expect_curly_bracket_block())
            .is_ok()
        {
            let argument = input.parse_nested_block(|input| {
                input.skip_whitespace();
                let offset = input.position().byte_index() - function_start.byte_index();
                let value = Self::parse_value(input, namespaces, url_data, end_recovery)?;
                Ok(Self { value, offset })
            })?;
            input.expect_colon()?;
            return Ok(argument);
        }

        // cssparser doesn't have a colon delimiter. Its token iterator skips
        // nested blocks, so a colon here is always a branch separator.
        let start = input.position();
        let css = loop {
            match *input.next_including_whitespace_and_comments()? {
                Token::Colon => break input.slice_from(start).strip_suffix(':').unwrap(),
                Token::Comma | Token::Semicolon | Token::CurlyBracketBlock => {
                    return Err(ParseError::unexpected_token());
                },
                _ => {},
            }
        };
        let value = Self::parse_value(&mut Parser::new(css), namespaces, url_data, end_recovery)?;
        Ok(Self {
            value,
            offset: start.byte_index() - function_start.byte_index(),
        })
    }

    pub(super) fn parse_result(
        input: &mut Parser,
        function_start: SourcePosition,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        end_recovery: &mut ValueEndRecovery,
    ) -> Result<Self, ParseError> {
        let (argument, unclosed) = parse_free_form_argument(
            input,
            Delimiter::Semicolon | Delimiter::Comma | Delimiter::CurlyBracketBlock,
            |input| {
                input.skip_whitespace();
                let offset = input.position().byte_index() - function_start.byte_index();
                let value = Self::parse_value(input, namespaces, url_data, end_recovery)?;
                Ok(Self { value, offset })
            },
        )?;
        if unclosed {
            end_recovery.suffix.push('}');
        }
        Ok(argument)
    }

    fn parse_value(
        input: &mut Parser,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        end_recovery: &mut ValueEndRecovery,
    ) -> Result<VariableValue, ParseError> {
        let mut references = References::default();
        let mut recovery = end_recovery.for_nested_value();
        let start = input.position();
        let tokens = parse_declaration_value(
            input,
            start,
            namespaces,
            url_data,
            &mut references,
            &mut recovery,
        )?;
        input.expect_exhausted()?;
        let css = recovery.apply(input.slice_from(start)).into_owned();
        end_recovery.suffix.push_str(&recovery.suffix);
        end_recovery.drop_trailing_backslash |= recovery.drop_trailing_backslash;
        Ok(VariableValue {
            css,
            url_data: url_data.clone(),
            references,
            first_token_type: tokens.first,
            last_token_type: tokens.last,
            explicitly_attr_tainted: false,
        })
    }
}
