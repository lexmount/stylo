/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The [`@import`][import] at-rule.
//!
//! [import]: https://drafts.csswg.org/css-cascade-3/#at-import

use crate::media_queries::MediaList;
use crate::parser::{Parse, ParserContext};
use crate::shared_lock::{DeepCloneWithLock, SharedRwLock, SharedRwLockReadGuard, ToCssWithGuard};
use crate::stylesheets::{
    CssRule, CssRuleType, StylesheetInDocument,
    layer_rule::LayerName,
    scope_rule::ScopeBounds,
    supports_rule::{SupportsCondition, parse_condition_or_declaration},
};
use crate::values::CssUrl;
use cssparser::{Parser, SourceLocation};
use std::fmt::{self, Write};
use style_traits::{CssStringWriter, CssWriter, ParseError, ToCss};
use to_shmem::{SharedMemoryBuilder, ToShmem};

#[cfg(feature = "gecko")]
type StyleSheet = crate::gecko::data::GeckoStyleSheet;
#[cfg(feature = "servo")]
type StyleSheet = ::servo_arc::Arc<crate::stylesheets::Stylesheet>;

/// A sheet that is held from an import rule.
#[derive(Debug)]
pub enum ImportSheet {
    /// A bonafide stylesheet.
    Sheet(StyleSheet),

    /// An @import created while parsing off-main-thread, whose Gecko sheet has
    /// yet to be created and attached.
    Pending,

    /// An @import created with a false <supports-condition>, so will never be fetched.
    Refused,
}

impl ImportSheet {
    /// Creates a new ImportSheet from a stylesheet.
    pub fn new(sheet: StyleSheet) -> Self {
        ImportSheet::Sheet(sheet)
    }

    /// Creates a pending ImportSheet for a load that has not started yet.
    pub fn new_pending() -> Self {
        ImportSheet::Pending
    }

    /// Creates a refused ImportSheet for a load that will not happen.
    pub fn new_refused() -> Self {
        ImportSheet::Refused
    }

    /// Returns a reference to the stylesheet in this ImportSheet, if it exists.
    pub fn as_sheet(&self) -> Option<&StyleSheet> {
        match *self {
            #[cfg(feature = "gecko")]
            ImportSheet::Sheet(ref s) => {
                debug_assert!(!s.hack_is_null());
                if s.hack_is_null() {
                    return None;
                }
                Some(s)
            },
            #[cfg(feature = "servo")]
            ImportSheet::Sheet(ref s) => Some(s),
            ImportSheet::Refused | ImportSheet::Pending => None,
        }
    }

    /// Returns the media list for this import rule.
    pub fn media<'a>(&'a self, guard: &'a SharedRwLockReadGuard) -> Option<&'a MediaList> {
        self.as_sheet().and_then(|s| s.media(guard))
    }

    /// Returns the rule list for this import rule.
    pub fn rules<'a>(&'a self, guard: &'a SharedRwLockReadGuard) -> &'a [CssRule] {
        match self.as_sheet() {
            Some(s) => s.contents(guard).rules(guard),
            None => &[],
        }
    }
}

impl DeepCloneWithLock for ImportSheet {
    fn deep_clone_with_lock(&self, _lock: &SharedRwLock, _guard: &SharedRwLockReadGuard) -> Self {
        match *self {
            #[cfg(feature = "gecko")]
            ImportSheet::Sheet(ref s) => {
                use crate::gecko_bindings::bindings;
                let clone = unsafe { bindings::Gecko_StyleSheet_Clone(s.raw() as *const _) };
                ImportSheet::Sheet(unsafe { StyleSheet::from_addrefed(clone) })
            },
            #[cfg(feature = "servo")]
            ImportSheet::Sheet(ref s) => {
                use servo_arc::Arc;
                ImportSheet::Sheet(Arc::new((&**s).clone()))
            },
            ImportSheet::Pending => ImportSheet::Pending,
            ImportSheet::Refused => ImportSheet::Refused,
        }
    }
}

/// The layer specified in an import rule (can be none, anonymous, or named).
#[derive(Debug, Clone, Default)]
pub enum ImportLayer {
    /// No layer specified
    #[default]
    None,

    /// Anonymous layer (`layer`)
    Anonymous,

    /// Named layer (`layer(name)`)
    Named(LayerName),
}

/// The supports condition in an import rule.
#[derive(Debug, Clone)]
pub struct ImportSupportsCondition {
    /// The supports condition.
    pub condition: SupportsCondition,

    /// If the import is enabled, from the result of the import condition.
    pub enabled: bool,
}

/// The modifiers between an import's URL and media query list.
#[derive(Debug, Default)]
pub struct ImportModifiers {
    /// The layer assigned to the imported stylesheet.
    pub layer: ImportLayer,
    /// The scope limiting the imported style rules.
    pub scope: Option<ScopeBounds>,
    /// A condition that enables the import when its feature is supported.
    pub supports: Option<ImportSupportsCondition>,
}

impl ImportModifiers {
    pub(crate) fn parse(
        input: &mut Parser,
        context: &mut ParserContext,
        prior_rules: &[super::CssRule],
    ) -> Result<Self, ParseError> {
        let mut modifiers = Self::default();
        loop {
            if matches!(modifiers.layer, ImportLayer::None) {
                if input
                    .try_parse(|input| input.expect_ident_matching("layer"))
                    .is_ok()
                {
                    modifiers.layer = ImportLayer::Anonymous;
                    continue;
                }
                if let Ok(name) = input.try_parse(|input| {
                    input.expect_function_matching("layer")?;
                    input.parse_nested_block(|input| LayerName::parse(context, input))
                }) {
                    modifiers.layer = ImportLayer::Named(name);
                    continue;
                }
            }
            if modifiers.scope.is_none() {
                if input
                    .try_parse(|input| input.expect_ident_matching("scope"))
                    .is_ok()
                {
                    modifiers.scope = Some(ScopeBounds::default());
                    continue;
                }
                if let Ok(bounds) = input.try_parse(|input| {
                    input.expect_function_matching("scope")?;
                    input.parse_nested_block(|input| ScopeBounds::parse_import(context, input))
                }) {
                    modifiers.scope = Some(bounds);
                    continue;
                }
            }
            if modifiers.supports.is_none()
                && input
                    .try_parse(|input| input.expect_function_matching("supports"))
                    .is_ok()
            {
                let condition = input.parse_nested_block(parse_condition_or_declaration)?;
                let result = context.nest_for_rule(CssRuleType::Style, |cx| condition.resolve(cx));
                let enabled = result.matches(&|name| {
                    prior_rules
                        .iter()
                        .rev()
                        .find_map(|rule| match rule {
                            super::CssRule::SupportsCondition(definition)
                                if definition.name == *name =>
                            {
                                Some(definition.supported)
                            },
                            _ => None,
                        })
                        .unwrap_or(false)
                });
                modifiers.supports = Some(ImportSupportsCondition { condition, enabled });
                continue;
            }
            return Ok(modifiers);
        }
    }
}

impl ToCss for ImportLayer {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        match *self {
            ImportLayer::None => Ok(()),
            ImportLayer::Anonymous => dest.write_str("layer"),
            ImportLayer::Named(ref name) => {
                dest.write_str("layer(")?;
                name.to_css(dest)?;
                dest.write_char(')')
            },
        }
    }
}

/// The [`@import`][import] at-rule.
///
/// [import]: https://drafts.csswg.org/css-cascade-3/#at-import
#[derive(Debug)]
pub struct ImportRule {
    /// The `<url>` this `@import` rule is loading.
    pub url: CssUrl,

    /// The stylesheet is always present. However, in the case of gecko async
    /// parsing, we don't actually have a Gecko sheet at first, and so the
    /// ImportSheet just has stub behavior until it appears.
    pub stylesheet: ImportSheet,

    /// A <supports-condition> for the rule.
    pub supports: Option<ImportSupportsCondition>,

    /// A `layer()` function name.
    pub layer: ImportLayer,

    /// A `scope` or `scope()` modifier for the imported style rules.
    pub scope: Option<ScopeBounds>,

    /// The line and column of the rule's source code.
    pub source_location: SourceLocation,
}

impl ImportRule {
    pub(crate) fn write_modifiers<W: Write>(&self, dest: &mut CssWriter<W>) -> fmt::Result {
        if !matches!(self.layer, ImportLayer::None) {
            dest.write_char(' ')?;
            self.layer.to_css(dest)?;
        }
        if let Some(bounds) = &self.scope {
            dest.write_str(" scope")?;
            if !bounds.is_empty() {
                dest.write_char('(')?;
                bounds.write_prelude(dest)?;
                dest.write_char(')')?;
            }
        }
        if let Some(supports) = &self.supports {
            dest.write_str(" supports(")?;
            supports.condition.to_css(dest)?;
            dest.write_char(')')?;
        }
        Ok(())
    }
}

impl ToShmem for ImportRule {
    fn to_shmem(&self, _builder: &mut SharedMemoryBuilder) -> to_shmem::Result<Self> {
        Err(String::from(
            "ToShmem failed for ImportRule: cannot handle imported style sheets",
        ))
    }
}

impl DeepCloneWithLock for ImportRule {
    fn deep_clone_with_lock(&self, lock: &SharedRwLock, guard: &SharedRwLockReadGuard) -> Self {
        ImportRule {
            url: self.url.clone(),
            stylesheet: self.stylesheet.deep_clone_with_lock(lock, guard),
            supports: self.supports.clone(),
            layer: self.layer.clone(),
            scope: self.scope.clone(),
            source_location: self.source_location,
        }
    }
}

impl ToCssWithGuard for ImportRule {
    fn to_css(&self, guard: &SharedRwLockReadGuard, dest: &mut CssStringWriter) -> fmt::Result {
        dest.write_str("@import ")?;
        self.url.to_css(&mut CssWriter::new(dest))?;
        self.write_modifiers(&mut CssWriter::new(dest))?;

        if let Some(media) = self.stylesheet.media(guard) {
            if !media.is_empty() {
                dest.write_char(' ')?;
                media.to_css(&mut CssWriter::new(dest))?;
            }
        }

        dest.write_char(';')
    }
}
