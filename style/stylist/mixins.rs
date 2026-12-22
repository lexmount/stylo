/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Resolve @apply and @contents while walking the cascade's native rules.

use super::{CascadeData, LayerOrderedMap, PrecomputedPseudoElementDeclarations};
use crate::AllocErr;
use crate::context::QuirksMode;
use crate::device::Device;
use crate::shared_lock::SharedRwLockReadGuard;
use crate::stylesheet_set::{SheetCollectionFlusher, SheetRebuildKind};
use crate::stylesheets::{CssRule, MixinPrelude, MixinRule, StylesheetInDocument};
use crate::values::DashedIdent;
use servo_arc::Arc;
use std::cell::Cell;

/// The caller of an @apply owns the block used by @contents. Keep the chain
/// on the rule walk, never on a stylesheet shared by documents or tree scopes.
#[derive(Clone, Copy)]
pub(super) struct Expansion<'a> {
    definitions: &'a LayerOrderedMap<Arc<MixinRule>>,
    caller: Option<(&'a MixinRule, &'a Self)>,
    remaining: &'a Cell<usize>,
    depth: usize,
}

impl<'a> Expansion<'a> {
    fn active(&self, name: &DashedIdent) -> bool {
        let mut frame = self;
        while let Some((invocation, caller)) = frame.caller {
            if matches!(&invocation.prelude, MixinPrelude::Apply(n, _) if n == name) {
                return true;
            }
            frame = caller;
        }
        false
    }

    pub(super) fn expand(
        &'a self,
        rule: &'a MixinRule,
        guard: &'a SharedRwLockReadGuard,
    ) -> Option<(&'a [CssRule], Self)> {
        // Also bound acyclic fan-out and deep chains of distinct names.
        if self.depth >= 32 {
            return None;
        }
        let (body, caller) = match &rule.prelude {
            MixinPrelude::Definition(..) => return None,
            MixinPrelude::Apply(name, arguments) => {
                let definition = self.definitions.get(&name.0)?;
                let MixinPrelude::Definition(_, parameters) = &definition.prelude else {
                    unreachable!()
                };
                // A parameterized body needs its own variable environment.
                // Never let its unbound variables resolve against the element.
                if !parameters.is_empty() || !arguments.is_empty() || self.active(name) {
                    return None;
                }
                (definition.rules.as_ref()?, Some((rule, self)))
            },
            MixinPrelude::Contents => {
                let (invocation, parent) = self.caller?;
                match &invocation.rules {
                    // Even an empty block suppresses the fallback. Nested
                    // @contents in the supplied block belongs to its caller.
                    Some(block) => (block, parent.caller),
                    None => (rule.rules.as_ref()?, self.caller),
                }
            },
        };
        let rules = body.read_with(guard).0.as_slice();
        self.remaining
            .set(self.remaining.get().checked_sub(rules.len())?);
        Some((
            rules,
            Self {
                caller,
                depth: self.depth + 1,
                ..*self
            },
        ))
    }
}

impl CascadeData {
    /// The ordinary sheet walk collects effective definitions in layer order.
    /// Only scopes containing both definitions and applications need replay.
    /// A later sheet can supply or replace a definition used by an earlier
    /// sheet, including a sheet committed during a previous incremental flush.
    pub(super) fn expand_mixins<S>(
        &mut self,
        sheets: &SheetCollectionFlusher<S>,
        device: &Device,
        quirks_mode: QuirksMode,
        guard: &SharedRwLockReadGuard,
        mut precomputed: Option<&mut PrecomputedPseudoElementDeclarations>,
    ) -> Result<(), AllocErr>
    where
        S: StylesheetInDocument + PartialEq + 'static,
    {
        if !self.extra_data.has_mixin_applications || self.extra_data.mixin_rules.is_empty() {
            return Ok(());
        }
        let definitions = std::mem::take(&mut self.extra_data.mixin_rules);
        self.clear_cascade_data();
        self.clear_invalidation_data();
        if let Some(decls) = precomputed.as_deref_mut() {
            *decls = Default::default();
        }
        let expansion = Expansion {
            definitions: &definitions,
            caller: None,
            remaining: &Cell::new(1 << 16),
            depth: 0,
        };
        for (index, sheet) in sheets.sheets().enumerate() {
            self.add_stylesheet(
                device,
                quirks_mode,
                sheet,
                index,
                guard,
                SheetRebuildKind::Full,
                precomputed.as_deref_mut(),
                None,
                Some(&expansion),
            )?;
        }
        self.did_finish_rebuild();
        Ok(())
    }
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::moli_rule_tree::parse_stylesheet_rule_tree;
    use crate::stylist::LayerId;

    #[test]
    fn contents_use_the_callers_block_and_cycles_stop_at_the_repeated_invocation() {
        let sheet = parse_stylesheet_rule_tree(
            "@mixin --outer { @apply --inner { @contents; } @apply --outer; }
             @mixin --inner { @contents { color: red; } }
             div { @apply --outer { color: green; } @apply --inner; @apply --inner {} }",
        );
        let guard = sheet.shared_lock.read();
        let rules = &sheet.contents.read_with(&guard).rules.read_with(&guard).0;
        let mut definitions = LayerOrderedMap::default();
        for rule in &rules[..2] {
            let CssRule::Mixin(definition) = rule else {
                panic!()
            };
            let MixinPrelude::Definition(name, _) = &definition.prelude else {
                panic!()
            };
            definitions
                .try_insert(name.0.clone(), definition.clone(), LayerId::root())
                .unwrap();
        }
        let root = Expansion {
            definitions: &definitions,
            caller: None,
            remaining: &Cell::new(32),
            depth: 0,
        };
        fn mixin(rule: &CssRule) -> &MixinRule {
            let CssRule::Mixin(rule) = rule else { panic!() };
            rule
        }
        let applications = rules[2].children(&guard);
        let outer = mixin(&applications[0]);
        let (body, first) = root.expand(outer, &guard).unwrap();
        assert!(first.expand(mixin(&body[1]), &guard).is_none());
        let (inner, second) = first.expand(mixin(&body[0]), &guard).unwrap();
        let (forwarded, third) = second.expand(mixin(&inner[0]), &guard).unwrap();
        let (supplied, _) = third.expand(mixin(&forwarded[0]), &guard).unwrap();
        assert!(std::ptr::eq(supplied, applications[0].children(&guard)));
        let (_, fallback) = root.expand(mixin(&applications[1]), &guard).unwrap();
        let (fallback_body, _) = fallback.expand(mixin(&inner[0]), &guard).unwrap();
        assert!(std::ptr::eq(fallback_body, inner[0].children(&guard)));
        let (_, empty) = root.expand(mixin(&applications[2]), &guard).unwrap();
        assert!(empty.expand(mixin(&inner[0]), &guard).unwrap().0.is_empty());
    }
}
