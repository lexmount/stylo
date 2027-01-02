/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The context within which CSS code is parsed.

use crate::context::QuirksMode;
use crate::custom_properties::{AttrTaint, AttrTaintedRange};
use crate::error_reporting::{ContextualParseError, ParseErrorReporter};
use crate::stylesheets::{CssRuleType, CssRuleTypes, Namespaces, Origin, UrlExtraData};
use crate::use_counters::UseCounters;
use cssparser::{Parser, SourceLocation, UnicodeRange};
use selectors::parser::ParseRelative;
use std::borrow::Cow;
use style_traits::{OneOrMoreSeparated, ParseError, ParsingMode, Separator};

/// Nesting context for parsing rules.
#[derive(Clone, Copy)]
pub struct NestingContext {
    /// All rule types we've nested into, if any.
    pub rule_types: CssRuleTypes,
    /// Whether or not parsing relative selector syntax should be allowed.
    pub parse_relative: ParseRelative,
}

impl NestingContext {
    fn parse_relative_for(rule_type: CssRuleType) -> ParseRelative {
        match rule_type {
            CssRuleType::Scope => ParseRelative::ForScope,
            CssRuleType::Style => ParseRelative::ForNesting,
            _ => ParseRelative::No,
        }
    }

    /// Create a new nesting context.
    pub fn new(rule_types: CssRuleTypes, parse_nested_rule_type: Option<CssRuleType>) -> Self {
        Self {
            rule_types,
            parse_relative: parse_nested_rule_type
                .map_or(ParseRelative::No, Self::parse_relative_for),
        }
    }

    /// Create a new nesting context based on the given rule.
    pub fn new_from_rule(rule_type: Option<CssRuleType>) -> Self {
        Self {
            rule_types: rule_type.map(CssRuleTypes::from).unwrap_or_default(),
            parse_relative: rule_type
                .map(Self::parse_relative_for)
                .unwrap_or(ParseRelative::No),
        }
    }

    /// Save the current nesting context.
    pub fn save(&mut self, rule_type: CssRuleType) -> Self {
        let old = *self;
        self.rule_types.insert(rule_type);
        let new_parse_relative = Self::parse_relative_for(rule_type);
        if new_parse_relative != ParseRelative::No {
            self.parse_relative = new_parse_relative;
        }
        old
    }

    /// Load the saved nesting context.
    pub fn restore(&mut self, saved: Self) {
        *self = saved;
    }
}

/// Source of random() calls parsed separately from the main declaration.
#[derive(Clone, Copy, Hash)]
pub(crate) enum RandomProperty<'a> {
    Custom(&'a crate::Atom),
    Named(&'static str),
}

/// The counter is shared across typed substitutions within one declaration.
pub(crate) struct RandomScope<'a> {
    pub(crate) property: RandomProperty<'a>,
    function: Option<&'a crate::Atom>,
    early: bool,
    index: std::cell::Cell<u32>,
}

impl<'a> RandomScope<'a> {
    pub(crate) fn new<'c: 'a>(
        property: RandomProperty<'a>,
        context: &crate::values::computed::Context<'c>,
        early: bool,
    ) -> Self {
        Self {
            property,
            function: context.function_scope.map(|scope| scope.call.name),
            early,
            index: Default::default(),
        }
    }

    pub(crate) fn name(&self) -> String {
        // The first typed declaration to parse a value contributes the
        // property name. Function descriptors also include the function.
        let mut name = String::new();
        if self.early {
            name.push_str("early-");
        }
        if let Some(function) = self.function {
            name.push_str(function.as_ref());
            name.push('-');
        }
        match self.property {
            RandomProperty::Custom(property) => {
                name.push_str("--");
                name.push_str(property.as_ref());
            },
            RandomProperty::Named(property) => name.push_str(property),
        }
        name
    }
}

/// The data that the parser needs from outside in order to parse a stylesheet.
#[derive(Clone)]
pub struct ParserContext<'a> {
    /// Source property and next random() occurrence, before shorthand expansion.
    pub(crate) random_index: std::cell::Cell<(&'static str, u32)>,
    /// Typed substitutions have an independent sequence of random() indices.
    pub(crate) random_scope: Option<&'a RandomScope<'a>>,
    /// The `Origin` of the stylesheet, whether it's a user, author or
    /// user-agent stylesheet.
    pub stylesheet_origin: Origin,
    /// The extra data we need for resolving url values.
    pub url_data: &'a UrlExtraData,
    /// The mode to use when parsing.
    pub parsing_mode: ParsingMode,
    /// The quirks mode of this stylesheet.
    pub quirks_mode: QuirksMode,
    /// The active error reporter, or none if error reporting is disabled.
    error_reporter: Option<&'a dyn ParseErrorReporter>,
    /// The currently active namespaces.
    pub namespaces: Cow<'a, Namespaces>,
    /// The use counters we want to record while parsing style rules, if any.
    pub use_counters: Option<&'a UseCounters>,
    /// Current nesting context.
    pub nesting_context: NestingContext,
    /// The relevant regions in the input that have been tainted by attr() if relevant.
    pub attr_tainted_regions: AttrTaint,
    /// Whether this declaration uses the extended prefixed mask-composite syntax.
    pub(crate) legacy_mask_composite: bool,
}

impl<'a> ParserContext<'a> {
    /// Parse a substitution in its declaration's own sequence. Failed
    /// alternatives leave the next random() index unchanged.
    pub(crate) fn parse_with_random_scope<T, E>(
        &mut self,
        scope: Option<&'a RandomScope<'a>>,
        parse: impl FnOnce(&Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.random_scope = scope;
        self.random_index
            .set(("", scope.map_or(0, |s| s.index.get())));
        let result = parse(self)?;
        if let Some(scope) = scope {
            scope.index.set(self.random_index.get().1);
        }
        Ok(result)
    }

    /// Create a parser context.
    #[inline]
    pub fn new(
        stylesheet_origin: Origin,
        url_data: &'a UrlExtraData,
        rule_type: Option<CssRuleType>,
        parsing_mode: ParsingMode,
        quirks_mode: QuirksMode,
        namespaces: Cow<'a, Namespaces>,
        error_reporter: Option<&'a dyn ParseErrorReporter>,
        use_counters: Option<&'a UseCounters>,
        attr_tainted_regions: AttrTaint,
    ) -> Self {
        Self {
            random_index: Default::default(),
            random_scope: None,
            stylesheet_origin,
            url_data,
            parsing_mode,
            quirks_mode,
            error_reporter,
            namespaces,
            use_counters,
            nesting_context: NestingContext::new_from_rule(rule_type),
            attr_tainted_regions,
            legacy_mask_composite: false,
        }
    }

    pub(crate) fn with_legacy_mask_composite(&self, legacy: bool) -> Self {
        let mut context = self.clone();
        context.legacy_mask_composite = legacy;
        context
    }

    /// Temporarily sets the rule_type and executes the callback function, returning its result.
    pub fn nest_for_rule<R>(
        &mut self,
        rule_type: CssRuleType,
        cb: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let old = self.nesting_context.save(rule_type);
        let r = cb(self);
        self.nesting_context.restore(old);
        r
    }

    /// Temporarily adds a parsing mode flag and executes the callback, returning its result.
    pub fn with_parsing_mode<R>(&mut self, mode: ParsingMode, cb: impl FnOnce(&Self) -> R) -> R {
        let old = self.parsing_mode;
        self.parsing_mode |= mode;
        let r = cb(self);
        self.parsing_mode = old;
        r
    }

    /// Whether we're in a @page rule.
    #[inline]
    pub fn in_page_rule(&self) -> bool {
        self.nesting_context.rule_types.contains(CssRuleType::Page)
    }

    /// Returns whether !important declarations are forbidden.
    #[inline]
    pub fn allows_important_declarations(&self) -> bool {
        !self
            .nesting_context
            .rule_types
            .intersects(CssRuleTypes::IMPORTANT_FORBIDDEN)
    }

    /// Returns whether we can parse element-dependent values.
    #[inline]
    pub fn has_element_context(&self) -> bool {
        if self
            .nesting_context
            .rule_types
            .intersects(CssRuleTypes::WITHOUT_ELEMENT_CONTEXT)
        {
            return false;
        }

        if self
            .parsing_mode
            .intersects(ParsingMode::MEDIA_QUERY_CONDITION)
        {
            return false;
        }

        true
    }

    /// Get the rule type, which assumes that one is available.
    pub fn rule_types(&self) -> CssRuleTypes {
        self.nesting_context.rule_types
    }

    /// Returns whether CSS error reporting is enabled.
    #[inline]
    pub fn error_reporting_enabled(&self) -> bool {
        self.error_reporter.is_some()
    }

    /// Record a CSS parse error with this context’s error reporting.
    pub fn log_css_error(&self, location: SourceLocation, error: ContextualParseError) {
        let error_reporter = match self.error_reporter {
            Some(r) => r,
            None => return,
        };

        error_reporter.report_error(self.url_data, location, error)
    }

    /// Whether we're in a user-agent stylesheet.
    #[inline]
    pub fn in_ua_sheet(&self) -> bool {
        self.stylesheet_origin == Origin::UserAgent
    }

    /// Returns whether chrome-only rules should be parsed.
    #[inline]
    pub fn chrome_rules_enabled(&self) -> bool {
        self.url_data.chrome_rules_enabled() || self.stylesheet_origin != Origin::Author
    }

    /// Whether the parsing mode allows units or functions that are not computationally independent.
    #[inline]
    pub fn allows_computational_dependence(&self) -> bool {
        self.parsing_mode.allows_computational_dependence()
    }

    /// Whether any `<url>` over this `range` is disallowed due to attr()-tainting.
    pub fn disallow_urls_in_range(&self, range: &AttrTaintedRange) -> bool {
        self.attr_tainted_regions
            .should_disallow_urls_in_range(range)
    }
}

/// A trait to abstract parsing of a specified value given a `ParserContext` and
/// CSS input.
///
/// This can be derived on keywords with `#[derive(Parse)]`.
///
/// The derive code understands the following attributes on each of the variants:
///
///  * `#[parse(aliases = "foo,bar")]` can be used to alias a value with another
///    at parse-time.
///
///  * `#[parse(condition = "function")]` can be used to make the parsing of the
///    value conditional on `function`, which needs to fulfill
///    `fn(&ParserContext) -> bool`.
///
///  * `#[parse(parse_fn = "function")]` can be used to specify a function other than Parser::parse
///    for a particular variant.
pub trait Parse: Sized {
    /// Construct a single numeric production with the same range and
    /// percentage rules as the text grammar.
    #[cfg(feature = "moli")]
    fn from_typed_numeric(_input: crate::moli_declaration_block::NumericInput) -> Option<Self> {
        None
    }

    /// Parse a value of this type.
    ///
    /// Returns an error on failure.
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError>;
}

impl<T> Parse for Vec<T>
where
    T: Parse + OneOrMoreSeparated,
    <T as OneOrMoreSeparated>::S: Separator,
{
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        <T as OneOrMoreSeparated>::S::parse(input, |i| T::parse(context, i))
    }
}

impl<T> Parse for Box<T>
where
    T: Parse,
{
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        T::parse(context, input).map(Box::new)
    }
}

impl Parse for crate::OwnedStr {
    fn parse(_: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        Ok(input.expect_string()?.as_ref().to_owned().into())
    }
}

impl Parse for UnicodeRange {
    fn parse(_: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        let start = input.position();
        let err = match UnicodeRange::parse(input) {
            Ok(range) => return Ok(range),
            Err(err) => err,
        };
        // cssparser checks the tokens but then parses their original source
        // slice, which includes intervening comments. Retry just this range
        // and require identical token boundaries after removing comments.
        let raw = input.slice_from(start);
        if !raw.contains("/*") {
            return Err(err.into());
        }
        let mut tokens = Parser::new(raw);
        let mut compact = String::new();
        let mut ends = Vec::new();
        loop {
            let pos = tokens.position();
            match tokens.next_including_whitespace_and_comments() {
                Ok(cssparser::Token::Comment(_)) => continue,
                Ok(_) => {
                    compact.push_str(tokens.slice_from(pos));
                    ends.push(compact.len());
                },
                Err(_) => break,
            }
        }
        let mut check = Parser::new(&compact);
        for end in ends {
            check.next_including_whitespace()?;
            if check.position().byte_index() != end {
                return Err(err.into());
            }
        }
        let mut retry = Parser::new(&compact);
        let range = UnicodeRange::parse(&mut retry)?;
        retry.expect_exhausted()?;
        Ok(range)
    }
}
