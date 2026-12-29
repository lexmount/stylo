/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Resolve @apply and @contents while walking the cascade's native rules.

use super::{CascadeData, LayerOrderedMap, PrecomputedPseudoElementDeclarations};
use crate::AllocErr;
use crate::context::QuirksMode;
use crate::custom_properties::mixins::Bindings;
use crate::device::Device;
use crate::properties::PropertyDeclarationBlock;
use crate::shared_lock::Locked;
use crate::shared_lock::SharedRwLockReadGuard;
use crate::stylesheet_set::{SheetCollectionFlusher, SheetRebuildKind};
use crate::stylesheets::{CssRule, MixinPrelude, MixinRule, StylesheetInDocument};
use crate::values::DashedIdent;
use servo_arc::Arc;
use std::cell::Cell;

type Definitions = LayerOrderedMap<Arc<MixinRule>>;

/// The caller of an @apply owns the block used by @contents. Keep the chain
/// on the rule walk, never on a stylesheet shared by documents or tree scopes.
#[derive(Clone)]
pub(super) struct Expansion<'a> {
    pub(super) bindings: Option<Bindings>,
    pub(super) arguments: Option<Arc<Locked<PropertyDeclarationBlock>>>,
    // Nearest tree scope first. Layer order applies only within a scope.
    scopes: &'a [&'a Definitions],
    used_outer: &'a Cell<bool>,
    caller: Option<(&'a MixinRule, &'a Self)>,
    remaining: &'a Cell<usize>,
    depth: usize,
}

impl<'a> Expansion<'a> {
    pub(super) fn new(
        scopes: &'a [&'a Definitions],
        used_outer: &'a Cell<bool>,
        remaining: &'a Cell<usize>,
    ) -> Self {
        Self {
            scopes,
            used_outer,
            remaining,
            caller: None,
            bindings: None,
            arguments: None,
            depth: 0,
        }
    }

    pub(super) fn enter_style(
        &self,
        rules: &[CssRule],
        guard: &SharedRwLockReadGuard,
    ) -> Option<Self> {
        let bindings = Bindings::private_scope(self.bindings.as_ref(), rules, guard)?;
        Some(Self {
            bindings: Some(bindings),
            arguments: None,
            ..self.clone()
        })
    }

    fn active(&self, name: &DashedIdent, scope: &Definitions) -> bool {
        let mut frame = self;
        while let Some((invocation, caller)) = frame.caller {
            if std::ptr::eq(frame.scopes[0], scope)
                && matches!(&invocation.prelude, MixinPrelude::Apply(n, _) if n == name)
            {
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
        let mut bindings = self.bindings.clone();
        let mut argument_block = None;
        let (body, caller, scopes) = match &rule.prelude {
            MixinPrelude::Definition(..) => return None,
            MixinPrelude::Apply(name, arguments) => {
                let (index, definition) = self
                    .scopes
                    .iter()
                    .enumerate()
                    .find_map(|(i, scope)| Some((i, scope.get(&name.0)?)))?;
                let MixinPrelude::Definition(_, parameters) = &definition.prelude else {
                    unreachable!()
                };
                if arguments.len() > parameters.len() || self.active(name, self.scopes[index]) {
                    return None;
                }
                if !parameters.is_empty() {
                    self.remaining
                        .set(self.remaining.get().checked_sub(parameters.len())?);
                    let (scope, block) =
                        Bindings::parameters(self.bindings.as_ref(), parameters, arguments);
                    bindings = Some(scope);
                    argument_block = Some(block);
                }
                if index != 0 {
                    self.used_outer.set(true);
                }
                // References in the body start in the definition's tree.
                (
                    definition.rules.as_ref()?,
                    Some((rule, self)),
                    &self.scopes[index..],
                )
            },
            MixinPrelude::Contents => {
                let (invocation, parent) = self.caller?;
                match &invocation.rules {
                    // Even an empty block suppresses the fallback. Nested
                    // @contents in the supplied block belongs to its caller.
                    Some(block) => {
                        bindings = parent.bindings.clone();
                        (block, parent.caller, parent.scopes)
                    },
                    None => (rule.rules.as_ref()?, self.caller, self.scopes),
                }
            },
        };
        let rules = body.read_with(guard).0.as_slice();
        self.remaining
            .set(self.remaining.get().checked_sub(rules.len())?);
        // Defaults and arguments are bound before private names in the body
        // become visible. An explicit @contents starts in its caller's scope.
        bindings = Bindings::private_scope(bindings.as_ref(), rules, guard).or(bindings);
        Some((
            rules,
            Self {
                caller,
                scopes,
                depth: self.depth + 1,
                bindings,
                arguments: argument_block,
                remaining: self.remaining,
                used_outer: self.used_outer,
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
        let supports = std::mem::take(&mut self.custom_media.supports);
        self.clear_cascade_data();
        self.custom_media.supports = supports;
        self.clear_invalidation_data();
        if let Some(decls) = precomputed.as_deref_mut() {
            *decls = Default::default();
        }
        self.replay_mixins(
            sheets.sheets(),
            &[&definitions],
            device,
            quirks_mode,
            guard,
            precomputed,
        )?;
        Ok(())
    }

    fn replay_mixins<'s, S: StylesheetInDocument + 'static>(
        &mut self,
        sheets: impl Iterator<Item = &'s S>,
        scopes: &[&Definitions],
        device: &Device,
        quirks_mode: QuirksMode,
        guard: &SharedRwLockReadGuard,
        mut precomputed: Option<&mut PrecomputedPseudoElementDeclarations>,
    ) -> Result<bool, AllocErr> {
        let used_outer = Cell::new(false);
        let remaining = Cell::new(1 << 16);
        let expansion = Expansion::new(scopes, &used_outer, &remaining);
        for (index, sheet) in sheets.enumerate() {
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
        Ok(used_outer.get())
    }
}

#[cfg(feature = "moli")]
impl<S: StylesheetInDocument + PartialEq + 'static> crate::author_styles::AuthorStyles<S> {
    /// Resolve shadow @apply rules against the enclosing trees, nearest first.
    /// The author cache is keyed by local stylesheets. Keep its entry local and
    /// return separate cascade data only for roots that used an outer mixin.
    pub fn cascade_with_outer_mixins<'a>(
        &self,
        stylist: &super::Stylist,
        guard: &SharedRwLockReadGuard,
        ancestors: impl Iterator<Item = &'a CascadeData>,
    ) -> Result<Option<Arc<CascadeData>>, AllocErr> {
        if !self.data.extra_data.has_mixin_applications {
            return Ok(None);
        }
        let mut scopes: smallvec::SmallVec<[&Definitions; 4]> =
            smallvec::smallvec![&self.data.extra_data.mixin_rules];
        scopes.extend(
            ancestors
                .map(|data| &data.extra_data.mixin_rules)
                .filter(|map| !map.is_empty()),
        );
        if scopes.len() == 1 {
            return Ok(None);
        }
        let mut data = CascadeData::new();
        data.custom_media
            .supports
            .clone_from(&self.data.custom_media.supports);
        let used_outer = data.replay_mixins(
            self.stylesheets.iter(),
            &scopes,
            stylist.device(),
            stylist.quirks_mode(),
            guard,
            None,
        )?;
        Ok(used_outer.then(|| Arc::new(data)))
    }
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::moli_rule_tree::tests::parse_sheet;
    use crate::stylist::LayerId;

    #[test]
    fn outer_bodies_and_supplied_contents_keep_their_own_tree_scope() {
        let sheet = parse_sheet(
            "@mixin --frame { @apply --tone; @contents; }
             @mixin --tone { color: red; }
             @mixin --tone { color: green; }
             div { @apply --frame { @apply --tone; } }",
        );
        let guard = sheet.shared_lock.read();
        let rules = &sheet.contents.read_with(&guard).rules.read_with(&guard).0;
        let mut local = Definitions::default();
        let mut outer = Definitions::default();
        for (i, rule) in rules[..3].iter().enumerate() {
            let rule = mixin(rule);
            let MixinPrelude::Definition(name, _) = &rule.prelude else {
                panic!()
            };
            let scope = if i == 2 { &mut local } else { &mut outer };
            scope
                .try_insert(name.0.clone(), rule.clone(), LayerId::root())
                .unwrap();
        }
        let root = Expansion {
            scopes: &[&local, &outer],
            used_outer: &Cell::new(false),
            caller: None,
            bindings: None,
            arguments: None,
            remaining: &Cell::new(32),
            depth: 0,
        };
        let apply = mixin(&rules[3].children(&guard)[0]);
        let (body, frame) = root.expand(apply, &guard).unwrap();
        assert!(root.used_outer.get());
        let (inside, _) = frame.expand(mixin(&body[0]), &guard).unwrap();
        assert!(std::ptr::eq(inside, rules[1].children(&guard)));
        let (block, caller) = frame.expand(mixin(&body[1]), &guard).unwrap();
        let (outside, _) = caller.expand(mixin(&block[0]), &guard).unwrap();
        assert!(std::ptr::eq(outside, rules[2].children(&guard)));
    }

    fn mixin(rule: &CssRule) -> &Arc<MixinRule> {
        let CssRule::Mixin(rule) = rule else { panic!() };
        rule
    }

    #[test]
    fn contents_use_the_callers_block_and_cycles_stop_at_the_repeated_invocation() {
        let sheet = parse_sheet(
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
            scopes: &[&definitions],
            used_outer: &Cell::new(false),
            caller: None,
            bindings: None,
            arguments: None,
            remaining: &Cell::new(32),
            depth: 0,
        };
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
