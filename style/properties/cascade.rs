/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The main cascading algorithm of the style system.

use crate::applicable_declarations::{CascadePriority, RevertKind};
use crate::color::AbsoluteColor;
use crate::computed_value_flags::ComputedValueFlags;
use crate::context::TreeCountingCaches;
use crate::custom_properties::{
    self, ComputedCustomProperties, ComputedSubstitutionFunctions, Name, NonCustomReferenceMap,
    PropertyDependencyLookup, ReferenceFlags, References, SingleNonCustomReference,
    SubstitutionFunctionKind, VariableValue, compute_function_argument, compute_function_result,
    get_attr_value_for_cycle_resolution, handle_invalid_at_computed_value_time,
    inherited_custom_property_value, parse_custom_function_argument, parse_name,
    remove_and_insert_initial_value, substitute_references_if_needed_and_apply,
};
use crate::dom::{AttributeTracker, DummyElementContext, ElementContext, TElement, TShadowRoot};
#[cfg(feature = "gecko")]
use crate::font_metrics::FontMetricsOrientation;
use crate::properties::{
    CASCADE_PROPERTY, CSSWideKeyword, ComputedValues, DeclarationImportanceIterator, LonghandId,
    LonghandIdSet, PrioritaryPropertyId, PrioritaryPropertyIdSet, PropertyDeclaration,
    PropertyDeclarationId, PropertyFlags, ShorthandsWithPropertyReferencesCache, StyleBuilder,
    property_counts,
};
use crate::properties::{CustomDeclaration, CustomDeclarationValue, UnparsedValue};
use crate::properties_and_values::rule::Descriptors as PropertyDescriptors;
use crate::properties_and_values::value::ComputedValue as ComputedRegisteredValue;
use crate::queries::condition::IfTest;
use crate::rule_cache::{RuleCache, RuleCacheConditions};
use crate::rule_tree::{CascadeLevel, CascadeOrigin, RuleCascadeFlags, StrongRuleNode};
use crate::selector_map::{PrecomputedHashMap, PrecomputedHashSet};
use crate::selector_parser::PseudoElement;
use crate::shared_lock::StylesheetGuards;
use crate::style_adjuster::StyleAdjuster;
use crate::stylesheets::container_rule::ContainerSizeQuery;
use crate::stylesheets::function_rule::{
    FunctionDeclarations, FunctionDescriptorName, FunctionParameter,
};
use crate::stylesheets::layer_rule::LayerOrder;
use crate::stylesheets::{CssRule, EffectiveRules, Origin, RulesIterator, UrlExtraData};
use crate::stylist::Stylist;
use crate::values::computed::ToComputedValue;
#[cfg(feature = "gecko")]
use crate::values::specified::length::FontBaseSize;
use crate::values::specified::position::PositionTryFallbacksTryTactic;
use crate::values::{Parser, computed, specified};
use crate::{Atom, Namespace, Prefix};
use rustc_hash::FxHashMap;
use selectors::kleene_value::KleeneValue;
use selectors::matching::ElementSelectorFlags;
use servo_arc::Arc;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp;
use std::collections::hash_map::Entry;

/// Apply a computed animation sample for subsequent property resolution.
/// Returns whether the final style needs a cascade from the original rules.
/// That cascade restores authored values before running the style adjuster.
#[cfg(feature = "moli")]
pub fn apply_animation_declaration(
    declaration: &PropertyDeclaration,
    context: &mut computed::Context,
) -> bool {
    let Some(longhand) = declaration.id().as_longhand() else {
        return false;
    };
    debug_assert!(
        declaration.get_css_wide_keyword().is_none()
            && !matches!(declaration, PropertyDeclaration::WithVariables(_))
    );
    let was_transparent =
        longhand == LonghandId::Opacity && context.builder.get_effects().clone_opacity() == 0.0;
    // SAFETY: the declaration has been computed and selects its own cascade function.
    unsafe { CASCADE_PROPERTY[longhand as usize](declaration, context) };
    if let Some(id) = PrioritaryPropertyId::from_longhand(longhand) {
        update_prioritary_context(context, id);
    }
    match longhand {
        // These samples leave the adjusted style intact. Opacity needs the
        // adjuster when a sample crosses its zero-opacity subtree boundary.
        LonghandId::Rotate | LonghandId::Scale | LonghandId::Transform | LonghandId::Translate => {
            false
        },
        LonghandId::Opacity => {
            was_transparent != (context.builder.get_effects().clone_opacity() == 0.0)
        },
        _ => true,
    }
}

fn update_prioritary_context(context: &mut computed::Context, id: PrioritaryPropertyId) {
    use crate::properties::PrioritaryPropertyId::*;
    match id {
        WritingMode | Direction | TextOrientation => {
            context.builder.writing_mode =
                crate::logical_geometry::WritingMode::new(context.builder.get_inherited_box());
        },
        ColorScheme => {
            context.builder.color_scheme = context.builder.get_inherited_ui().color_scheme_bits();
        },
        _ => {},
    }
}

/// The cascade inputs whose values can depend on an animated property.
pub struct AnimationDependencyDeclarations<'a> {
    /// Winning local custom declarations which still need substitution or unit resolution.
    pub custom: PrecomputedHashMap<Name, Arc<VariableValue>>,
    prioritary: Declarations<'a>,
}

impl<'a> AnimationDependencyDeclarations<'a> {
    /// Collect the element's custom properties and declarations for priority properties.
    /// Keep the normal cascade's priority, revert and inheritance rules.
    pub fn new(
        context: &mut computed::Context,
        base: &'a ComputedValues,
        guards: &'a StylesheetGuards<'a>,
    ) -> Self {
        let stylist = context.builder.stylist.expect("animation stylist");
        let original = std::mem::take(&mut context.builder.substitution_functions);
        let flags = context.builder.flags();
        let mut cascade = Cascade::new_for_custom_properties_only(stylist);
        cascade.init_custom_properties(context);
        let mut prioritary = Declarations::default();
        for (declaration, priority) in
            DeclarationIterator::new(base.rules(), guards, base.pseudo().as_ref())
        {
            if let PropertyDeclaration::Custom(declaration) = declaration {
                cascade.cascade_custom_property(context, declaration, priority);
            } else if let Some(id) = declaration.id().as_longhand()
                && PrioritaryPropertyId::from_longhand(id).is_some()
            {
                prioritary.note_declaration(declaration, priority, id);
            }
        }
        let custom = cascade
            .seen
            .custom
            .var
            .iter()
            .filter_map(|(&name, &unresolved)| {
                if !unresolved {
                    return None;
                }
                let registration = stylist.get_custom_property_registration(name);
                let value = context
                    .builder
                    .substitution_functions
                    .get_var(registration, name)?;
                Some((name.clone(), value.as_universal()?.clone()))
            })
            .collect();
        context.builder.substitution_functions = original;
        context.builder.flags.set(flags);
        Self { custom, prioritary }
    }

    /// Whether the property has a declaration that may need re-cascading.
    pub fn has_prioritary(&self, id: PrioritaryPropertyId) -> bool {
        self.prioritary.prioritary_positions[id as usize].most_important != DeclarationIndex::MAX
    }

    /// Apply a property whose prioritary dependencies are available. A variable
    /// lookup can defer the cascade without applying a partial value.
    pub fn apply_prioritary(
        &self,
        id: PrioritaryPropertyId,
        context: &mut computed::Context,
        attributes: &mut AttributeTracker,
        lookup: PropertyDependencyLookup<'_>,
    ) {
        let stylist = context.builder.stylist.expect("animation stylist");
        let ignore_colors = context.builder.device.forced_colors().is_active();
        let mut cascade = Cascade::new(FirstLineReparenting::No, stylist, ignore_colors);
        cascade.apply_one_prioritary_property(
            context,
            &self.prioritary,
            &mut Default::default(),
            id,
            attributes,
            Some(lookup),
        );
    }
}

/// Whether we're resolving a style with the purposes of reparenting for ::first-line.
#[derive(Copy, Clone)]
#[allow(missing_docs)]
pub enum FirstLineReparenting<'a> {
    No,
    Yes {
        /// The style we're re-parenting for ::first-line. ::first-line only affects inherited
        /// properties so we use this to avoid some work and also ensure correctness by copying the
        /// reset structs from this style.
        style_to_reparent: &'a ComputedValues,
    },
}

/// Performs the CSS cascade, computing new styles for an element from its parent style.
///
/// The arguments are:
///
///   * `device`: Used to get the initial viewport and other external state.
///
///   * `rule_node`: The rule node in the tree that represent the CSS rules that
///   matched.
///
///   * `parent_style`: The parent style, if applicable; if `None`, this is the root node.
///
/// Returns the computed values.
///   * `flags`: Various flags.
///
pub fn cascade<E>(
    stylist: &Stylist,
    device: &crate::device::Device,
    pseudo: Option<&PseudoElement>,
    rule_node: &StrongRuleNode,
    guards: &StylesheetGuards,
    parent_style: Option<&ComputedValues>,
    layout_parent_style: Option<&ComputedValues>,
    first_line_reparenting: FirstLineReparenting,
    try_tactic: &PositionTryFallbacksTryTactic,
    visited_rules: Option<&StrongRuleNode>,
    cascade_input_flags: ComputedValueFlags,
    included_cascade_flags: RuleCascadeFlags,
    rule_cache: Option<&RuleCache>,
    rule_cache_conditions: &mut RuleCacheConditions,
    element: Option<E>,
    tree_counting_caches: &mut TreeCountingCaches,
) -> Arc<ComputedValues>
where
    E: TElement,
{
    cascade_rules(
        stylist,
        pseudo,
        rule_node,
        guards,
        parent_style,
        layout_parent_style,
        first_line_reparenting,
        try_tactic,
        CascadeMode::Unvisited {
            visited_rules,
            device,
        },
        cascade_input_flags,
        included_cascade_flags,
        rule_cache,
        rule_cache_conditions,
        element,
        tree_counting_caches,
    )
}

struct DeclarationIterator<'a> {
    // Global to the iteration.
    guards: &'a StylesheetGuards<'a>,
    restriction: Option<PropertyFlags>,
    // The rule we're iterating over.
    current_rule_node: Option<&'a StrongRuleNode>,
    // Per rule state.
    declarations: DeclarationImportanceIterator<'a>,
    priority: CascadePriority,
}

impl<'a> DeclarationIterator<'a> {
    #[inline]
    fn new(
        rule_node: &'a StrongRuleNode,
        guards: &'a StylesheetGuards,
        pseudo: Option<&PseudoElement>,
    ) -> Self {
        let restriction = pseudo.and_then(|p| p.property_restriction());
        let mut iter = Self {
            guards,
            current_rule_node: Some(rule_node),
            priority: CascadePriority::new(
                CascadeLevel::new(CascadeOrigin::UA),
                LayerOrder::root(),
                RuleCascadeFlags::empty(),
            ),
            declarations: DeclarationImportanceIterator::default(),
            restriction,
        };
        iter.update_for_node(rule_node);
        iter
    }

    fn update_for_node(&mut self, node: &'a StrongRuleNode) {
        self.priority = node.cascade_priority();
        let guard = self.priority.cascade_level().origin().guard(self.guards);
        self.declarations = match node.style_source() {
            Some(source) => source.read(guard).declaration_importance_iter(),
            None => DeclarationImportanceIterator::default(),
        };
    }
}

impl<'a> Iterator for DeclarationIterator<'a> {
    type Item = (&'a PropertyDeclaration, CascadePriority);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((decl, importance)) = self.declarations.next_back() {
                if self.priority.cascade_level().is_important() != importance.important() {
                    continue;
                }

                if let Some(restriction) = self.restriction {
                    // decl.id() is either a longhand or a custom
                    // property.  Custom properties are always allowed, but
                    // longhands are only allowed if they have our
                    // restriction flag set.
                    if let PropertyDeclarationId::Longhand(id) = decl.id() {
                        if !id.flags().contains(restriction)
                            && self.priority.cascade_level().origin() != CascadeOrigin::UA
                        {
                            continue;
                        }
                    }
                }

                return Some((decl, self.priority));
            }

            let next_node = self.current_rule_node.take()?.parent()?;
            self.current_rule_node = Some(next_node);
            self.update_for_node(next_node);
        }
    }
}

fn cascade_rules<E>(
    stylist: &Stylist,
    pseudo: Option<&PseudoElement>,
    rule_node: &StrongRuleNode,
    guards: &StylesheetGuards,
    parent_style: Option<&ComputedValues>,
    layout_parent_style: Option<&ComputedValues>,
    first_line_reparenting: FirstLineReparenting,
    try_tactic: &PositionTryFallbacksTryTactic,
    cascade_mode: CascadeMode,
    cascade_input_flags: ComputedValueFlags,
    included_cascade_flags: RuleCascadeFlags,
    rule_cache: Option<&RuleCache>,
    rule_cache_conditions: &mut RuleCacheConditions,
    element: Option<E>,
    tree_counting_caches: &mut TreeCountingCaches,
) -> Arc<ComputedValues>
where
    E: TElement,
{
    apply_declarations(
        stylist,
        pseudo,
        rule_node,
        guards,
        DeclarationIterator::new(rule_node, guards, pseudo),
        parent_style,
        layout_parent_style,
        first_line_reparenting,
        try_tactic,
        cascade_mode,
        cascade_input_flags,
        included_cascade_flags,
        rule_cache,
        rule_cache_conditions,
        element,
        tree_counting_caches,
    )
}

/// Whether we're cascading for visited or unvisited styles.
#[derive(Clone, Copy)]
pub enum CascadeMode<'a, 'b> {
    /// We're cascading for unvisited styles.
    Unvisited {
        /// The visited rules that should match the visited style.
        visited_rules: Option<&'a StrongRuleNode>,
        /// The device supplying computed-value inputs for this cascade.
        device: &'a crate::device::Device,
    },
    /// We're cascading for visited styles.
    Visited {
        /// The cascade for our unvisited style.
        unvisited_context: &'a computed::Context<'b>,
        /// The properties set on the unvisited style. These are useful if we can prove that the
        /// visited rules are the same as the unvisited declarations.
        unvisited_properties: &'a LonghandIdSet,
    },
}

fn iter_declarations<'c, 'cx, 'decls: 'c + 'cx>(
    iter: impl Iterator<Item = (&'decls PropertyDeclaration, CascadePriority)>,
    declarations: &mut Declarations<'decls>,
    mut custom: Option<(&mut Cascade<'c>, &mut computed::Context<'cx>)>,
    attribute_tracker: &mut AttributeTracker,
) {
    for (declaration, priority) in iter {
        if let PropertyDeclaration::Custom(ref declaration) = *declaration {
            if let Some((ref mut cascade, ref mut context)) = custom {
                if let CustomDeclarationValue::Unparsed(value) = &declaration.value
                    && let Some(registration) = value.references.local_registration.as_deref()
                {
                    context
                        .local_registrations
                        .get_or_insert_with(Default::default)
                        .entry(declaration.name.clone())
                        .or_insert(registration);
                }
                cascade.cascade_custom_property(context, declaration, priority);
            }
        } else {
            let id = declaration.id().as_longhand().unwrap();
            declarations.note_declaration(declaration, priority, id);
            if Cascade::might_have_non_custom_or_attr_dependency(id, declaration) {
                if let Some((ref mut cascade, ref mut context)) = custom {
                    cascade.maybe_note_non_custom_dependency(
                        context,
                        id,
                        declaration,
                        attribute_tracker,
                    );
                }
            }
        }
    }
}

/// NOTE: This function expects the declaration with more priority to appear
/// first.
pub fn apply_declarations<'decls, E, I>(
    stylist: &Stylist,
    pseudo: Option<&PseudoElement>,
    rules: &StrongRuleNode,
    guards: &StylesheetGuards,
    iter: I,
    parent_style: Option<&ComputedValues>,
    layout_parent_style: Option<&ComputedValues>,
    first_line_reparenting: FirstLineReparenting<'_>,
    try_tactic: &PositionTryFallbacksTryTactic,
    cascade_mode: CascadeMode,
    cascade_input_flags: ComputedValueFlags,
    included_cascade_flags: RuleCascadeFlags,
    rule_cache: Option<&RuleCache>,
    rule_cache_conditions: &mut RuleCacheConditions,
    element: Option<E>,
    tree_counting_caches: &mut TreeCountingCaches,
) -> Arc<ComputedValues>
where
    E: TElement,
    I: Iterator<Item = (&'decls PropertyDeclaration, CascadePriority)>,
{
    debug_assert!(layout_parent_style.is_none() || parent_style.is_some());
    let device = match cascade_mode {
        CascadeMode::Unvisited { device, .. } => device,
        CascadeMode::Visited {
            unvisited_context, ..
        } => unvisited_context.device(),
    };
    let inherited_style = parent_style.unwrap_or(device.default_computed_values());
    let is_root_element = pseudo.is_none() && element.is_some_and(|e| e.is_root());
    let container_size_query =
        ContainerSizeQuery::for_option_element(element, Some(inherited_style), pseudo.is_some());

    let originating_element = element.map(|e| e.ultimate_originating_element());
    let element_context = match originating_element {
        Some(ref e) => e as &dyn ElementContext,
        None => &DummyElementContext {},
    };

    let resolve_function = style_function_resolver(stylist, originating_element, guards);

    let mut context = computed::Context::new(
        // We'd really like to own the rules here to avoid refcount traffic, but
        // animation's usage of `apply_declarations` make this tricky. See bug
        // 1375525.
        StyleBuilder::new(
            device,
            Some(stylist),
            parent_style,
            pseudo,
            Some(rules.clone()),
            is_root_element,
        ),
        stylist.quirks_mode(),
        rule_cache_conditions,
        container_size_query,
        included_cascade_flags,
        element_context,
        tree_counting_caches,
    );
    if cfg!(feature = "moli") {
        context.resolve_style_function = Some(&resolve_function);
    }

    context.style().add_flags(cascade_input_flags);
    // Reuse flags from computing registered custom properties initial values, such as
    // whether they depend on viewport units.
    context
        .style()
        .add_flags(stylist.get_custom_property_initial_values_flags());

    let using_cached_reset_properties;
    let ignore_colors = context.builder.device.forced_colors().is_active();
    let mut cascade = Cascade::new(first_line_reparenting, stylist, ignore_colors);
    let mut declarations = Default::default();
    let mut shorthand_cache = ShorthandsWithPropertyReferencesCache::default();
    let mut attribute_tracker = AttributeTracker::new(element_context);

    let properties_to_apply = match cascade_mode {
        CascadeMode::Visited {
            unvisited_context,
            unvisited_properties,
        } => {
            context.builder.substitution_functions =
                unvisited_context.builder.substitution_functions.clone();
            context.builder.writing_mode = unvisited_context.builder.writing_mode;
            context.builder.color_scheme = unvisited_context.builder.color_scheme;
            // We never insert visited styles into the cache so we don't need to try looking it up.
            // It also wouldn't be super-profitable, only a handful :visited properties are
            // non-inherited.
            using_cached_reset_properties = false;
            let visited_dependent_props = LonghandIdSet::visited_dependent();
            // If we match the same rules when visited and unvisited, and we know there isn't any
            // visited-dependent properties, we can avoid gathering the declarations, we know none
            // would be relevant.
            if unvisited_context.builder.rules.as_ref() != Some(rules)
                || unvisited_properties.contains_any(visited_dependent_props)
            {
                iter_declarations(iter, &mut declarations, None, &mut attribute_tracker);
            }
            visited_dependent_props
        },
        CascadeMode::Unvisited { .. } => {
            cascade.init_custom_properties(&mut context);
            iter_declarations(
                iter,
                &mut declarations,
                Some((&mut cascade, &mut context)),
                &mut attribute_tracker,
            );
            // Detect cycles, remove properties participating in them, and resolve custom
            // properties, applying prioritary properties (font-size, color-scheme, line-height)
            // interleaved so that a custom property depending on `em`/`lh`/the used color-scheme is
            // substituted once the prioritary property it needs has been applied.
            cascade.apply_custom_and_prioritary_properties(
                &mut context,
                &declarations,
                &mut shorthand_cache,
                &mut attribute_tracker,
            );

            using_cached_reset_properties =
                cascade.try_to_use_cached_reset_properties(&mut context, rule_cache, guards);

            if using_cached_reset_properties {
                LonghandIdSet::late_group_only_inherited()
            } else {
                LonghandIdSet::late_group()
            }
        },
    };

    cascade.apply_non_prioritary_properties(
        &mut context,
        &declarations.longhand_declarations,
        &mut shorthand_cache,
        properties_to_apply,
        &mut attribute_tracker,
    );

    context.builder.attribute_references = attribute_tracker.finalize();

    cascade.finished_applying_properties(&mut context.builder);

    context.builder.clear_modified_reset();

    if let CascadeMode::Unvisited { visited_rules, .. } = cascade_mode {
        if let Some(visited_rules) = visited_rules {
            cascade.compute_visited_style_if_needed(
                &mut context,
                element,
                parent_style,
                layout_parent_style,
                try_tactic,
                visited_rules,
                guards,
            );
        }

        StyleAdjuster::new(&mut context.builder).adjust(
            layout_parent_style.unwrap_or(inherited_style),
            element,
            try_tactic,
            &cascade.author_specified,
        );
    }

    if context.builder.modified_reset() || using_cached_reset_properties {
        // If we adjusted any reset structs, we can't cache this ComputedValues.
        //
        // Also, if we re-used existing reset structs, don't bother caching it back again. (Aside
        // from being wasted effort, it will be wrong, since context.rule_cache_conditions won't be
        // set appropriately if we didn't compute those reset properties.)
        context.rule_cache_conditions.borrow_mut().set_uncacheable();
    }

    if context
        .builder
        .flags()
        .intersects(ComputedValueFlags::tree_counting_function_flags())
    {
        if let Some(el) = element {
            el.apply_selector_flags(ElementSelectorFlags::MAY_HAVE_TREE_COUNTING_FUNCTION);
        } else {
            debug_assert!(
                false,
                "Tree counting function flag applied without an element?"
            );
        }
    }

    context.builder.build()
}

/// For ignored colors mode, we sometimes want to do something equivalent to
/// "revert-or-initial", where we `revert` for a given origin, but then apply a
/// given initial value if nothing in other origins did override it.
///
/// This is a bit of a clunky way of achieving this.
type DeclarationsToApplyUnlessOverriden = SmallVec<[PropertyDeclaration; 2]>;

fn is_base_appearance(context: &computed::Context) -> bool {
    use computed::Appearance;
    let box_style = context.builder.get_box();
    match box_style.clone_appearance() {
        Appearance::BaseSelect => {
            matches!(
                box_style.clone__moz_default_appearance(),
                Appearance::Listbox | Appearance::Menulist
            )
        },
        Appearance::Base => box_style.clone__moz_default_appearance() != Appearance::None,
        _ => false,
    }
}

fn tweak_when_ignoring_colors(
    context: &computed::Context,
    longhand_id: LonghandId,
    origin: CascadeOrigin,
    declaration: &mut Cow<PropertyDeclaration>,
    declarations_to_apply_unless_overridden: &mut DeclarationsToApplyUnlessOverriden,
) {
    use crate::values::computed::ToComputedValue;
    use crate::values::specified::Color;

    if !longhand_id.ignored_when_document_colors_disabled() {
        return;
    }

    let is_ua_or_user_rule = matches!(origin, CascadeOrigin::User | CascadeOrigin::UA);
    if is_ua_or_user_rule {
        return;
    }

    // Always honor colors if forced-color-adjust is set to none.
    let forced = context
        .builder
        .get_inherited_text()
        .clone_forced_color_adjust();
    if forced == computed::ForcedColorAdjust::None {
        return;
    }

    fn alpha_channel(color: &Color, context: &computed::Context) -> f32 {
        // We assume here currentColor is opaque.
        color
            .to_computed_value(context)
            .resolve_to_absolute(&AbsoluteColor::BLACK)
            .alpha
    }

    // A few special-cases ahead.
    match **declaration {
        // Honor CSS-wide keywords like unset / revert / initial...
        PropertyDeclaration::CSSWideKeyword(..) => return,
        PropertyDeclaration::BackgroundColor(ref color) => {
            // We honor system colors and transparent colors unconditionally.
            //
            // NOTE(emilio): We honor transparent unconditionally, like we do
            // for color, even though it causes issues like bug 1625036. The
            // reasoning is that the conditions that trigger that (having
            // mismatched widget and default backgrounds) are both uncommon, and
            // broken in other applications as well, and not honoring
            // transparent makes stuff uglier or break unconditionally
            // (bug 1666059, bug 1755713).
            if color.honored_in_forced_colors_mode(context, /* allow_transparent = */ true) {
                return;
            }
            // For background-color, we revert or initial-with-preserved-alpha
            // otherwise, this is needed to preserve semi-transparent
            // backgrounds.
            let alpha = alpha_channel(color, context);
            if alpha == 0.0 {
                return;
            }
            let mut color = context.builder.device.default_background_color();
            color.alpha = alpha;
            declarations_to_apply_unless_overridden
                .push(PropertyDeclaration::BackgroundColor(color.into()))
        },
        PropertyDeclaration::Color(ref color) => {
            // We honor color: transparent and system colors.
            if color
                .0
                .honored_in_forced_colors_mode(context, /* allow_transparent = */ true)
            {
                return;
            }
            // If the inherited color would be transparent, but we would
            // override this with a non-transparent color, then override it with
            // the default color. Otherwise just let it inherit through.
            if context
                .builder
                .get_parent_inherited_text()
                .clone_color()
                .alpha
                == 0.0
            {
                let color = context.builder.device.default_color();
                declarations_to_apply_unless_overridden.push(PropertyDeclaration::Color(
                    specified::ColorPropertyValue(color.into()),
                ))
            }
        },
        // We honor url background-images if backplating.
        #[cfg(feature = "gecko")]
        PropertyDeclaration::BackgroundImage(ref bkg) => {
            use crate::values::generics::image::Image;
            if crate::pref!("browser.display.permit_backplate")
                && bkg
                    .0
                    .iter()
                    .all(|image| matches!(*image, Image::Url(..) | Image::None))
            {
                return;
            }
        },
        _ => {
            // We honor system colors more generally for all colors.
            //
            // We used to honor transparent but that causes accessibility
            // regressions like bug 1740924.
            //
            // NOTE(emilio): This doesn't handle caret-color and accent-color
            // because those use a slightly different syntax (<color> | auto for
            // example).
            //
            // That's probably fine though, as using a system color for
            // caret-color doesn't make sense (using currentColor is fine), and
            // we ignore accent-color in high-contrast-mode anyways.
            if let Some(color) = declaration.color_value() {
                if color
                    .honored_in_forced_colors_mode(context, /* allow_transparent = */ false)
                {
                    return;
                }
            }
        },
    }

    *declaration.to_mut() =
        PropertyDeclaration::css_wide_keyword(longhand_id, CSSWideKeyword::Revert);
}

/// We track the index only for prioritary properties. For other properties we can just iterate.
type DeclarationIndex = u16;

/// "Prioritary" properties are properties that other properties depend on in one way or another.
///
/// We keep track of their position in the declaration vector, in order to be able to cascade them
/// separately in precise order.
#[derive(Copy, Clone)]
struct PrioritaryDeclarationPosition {
    // DeclarationIndex::MAX signals no index.
    most_important: DeclarationIndex,
    least_important: DeclarationIndex,
}

impl Default for PrioritaryDeclarationPosition {
    fn default() -> Self {
        Self {
            most_important: DeclarationIndex::MAX,
            least_important: DeclarationIndex::MAX,
        }
    }
}

#[derive(Copy, Clone)]
struct Declaration<'a> {
    decl: &'a PropertyDeclaration,
    priority: CascadePriority,
    next_index: DeclarationIndex,
}

/// The set of property declarations from our rules.
#[derive(Default)]
pub(crate) struct Declarations<'a> {
    /// Whether we have any prioritary property. This is just a minor optimization.
    has_prioritary_properties: bool,
    /// A list of all the applicable longhand declarations.
    longhand_declarations: SmallVec<[Declaration<'a>; 64]>,
    /// The prioritary property position data.
    prioritary_positions: [PrioritaryDeclarationPosition; property_counts::PRIORITARY],
}

impl<'a> Declarations<'a> {
    fn note_prioritary_property(&mut self, id: PrioritaryPropertyId) {
        let new_index = self.longhand_declarations.len();
        if new_index >= DeclarationIndex::MAX as usize {
            // This prioritary property is past the amount of declarations we can track. Let's give
            // up applying it to prevent getting confused.
            return;
        }

        self.has_prioritary_properties = true;
        let new_index = new_index as DeclarationIndex;
        let position = &mut self.prioritary_positions[id as usize];
        if position.most_important == DeclarationIndex::MAX {
            // We still haven't seen this property, record the current position as the most
            // prioritary index.
            position.most_important = new_index;
        } else {
            // Let the previous item in the list know about us.
            self.longhand_declarations[position.least_important as usize].next_index = new_index;
        }
        position.least_important = new_index;
    }

    fn note_declaration(
        &mut self,
        decl: &'a PropertyDeclaration,
        priority: CascadePriority,
        id: LonghandId,
    ) {
        if let Some(id) = PrioritaryPropertyId::from_longhand(id) {
            self.note_prioritary_property(id);
        }
        self.longhand_declarations.push(Declaration {
            decl,
            priority,
            next_index: 0,
        });
    }
}

#[derive(Default)]
struct RevertedSet {
    // Just to avoid the hashmap lookup in the common case.
    longhands_set: LonghandIdSet,
    longhands: FxHashMap<LonghandId, (CascadePriority, RevertKind)>,
    custom: PrecomputedHashMap<Name, (CascadePriority, RevertKind)>,
}

/// Lower-priority declarations for a custom property whose winning value still needs substitution.
struct CustomPropertyCandidates<'a> {
    base_value: Option<ComputedRegisteredValue>,
    priority: CascadePriority,
    lower: SmallVec<[(&'a CustomDeclarationValue, CascadePriority); 1]>,
    next: usize,
}

impl<'a> CustomPropertyCandidates<'a> {
    fn revert(&mut self, kind: RevertKind) -> Option<&'a CustomDeclarationValue> {
        while let Some(&(value, priority)) = self.lower.get(self.next) {
            self.next += 1;
            if self.priority.allows_when_reverted(&priority, kind) {
                self.priority = priority;
                return Some(value);
            }
        }
        None
    }
}

#[derive(Default)]
struct SeenSubstitutionFunctions<'a> {
    /// The boolean means whether the value may have references. If false, we don't need to bother
    /// performing lookups for cycle detection.
    var: PrecomputedHashMap<&'a Name, bool>,
    attr: PrecomputedHashSet<Name>,
    /// Declaration roots whose attribute names depend on substitution.
    attr_values: Vec<&'a VariableValue>,
}

#[derive(Default)]
struct SeenSet<'a> {
    longhands: LonghandIdSet,
    custom: SeenSubstitutionFunctions<'a>,
}

/// Only registered (typed) properties emit a non-custom edge, from their own value.
pub(crate) fn find_non_custom_references(
    registration: &PropertyDescriptors,
    flags: ReferenceFlags,
    is_root_element: bool,
) -> ReferenceFlags {
    use crate::properties_and_values::syntax::data_type::DependentDataTypes;

    let mut result = ReferenceFlags::empty();
    let Some(syntax) = registration.syntax.as_ref() else {
        return result;
    };
    let dependent_types = syntax.dependent_types();
    let may_reference_length = dependent_types.intersects(DependentDataTypes::LENGTH);
    if may_reference_length {
        result |= flags.non_custom_references(is_root_element);
    }
    if dependent_types.intersects(DependentDataTypes::COLOR) {
        // The value depends on the used color-scheme (e.g. a `<color>` property referencing
        // `light-dark()` or a system color).
        result |= ReferenceFlags::COLOR_SCHEME;
    }
    result
}

/// Resolves the custom properties for a single `@keyframes` keyframe, layered on top of the base
/// style's already-computed custom properties.
///
/// `@keyframes` aren't part of the regular cascade (see bug 1883255), so this lets the caller seed
/// the substitution map with the element's computed custom properties, cascade the keyframe's
/// custom declarations on top, and resolve them (running cycle detection and substitution) into
/// `context.builder.substitution_functions`, which the subsequent animation-value computation reads
/// to substitute `var()` references.
pub struct KeyframeCustomPropertiesBuilder<'a> {
    cascade: Cascade<'a>,
    decls: Declarations<'a>,
    shorthand_cache: ShorthandsWithPropertyReferencesCache,
}

impl<'a> KeyframeCustomPropertiesBuilder<'a> {
    /// Creates a new builder, seeding the substitution map with `base` (typically the element's
    /// computed custom properties).
    pub fn new(
        stylist: &'a Stylist,
        context: &mut computed::Context,
        base: ComputedCustomProperties,
    ) -> Self {
        context.builder.substitution_functions =
            ComputedSubstitutionFunctions::new(Some(base), None);
        Self {
            cascade: Cascade::new_for_custom_properties_only(stylist),
            decls: Declarations::default(),
            shorthand_cache: ShorthandsWithPropertyReferencesCache::default(),
        }
    }

    /// Cascades a single custom-property declaration from the keyframe.
    pub fn cascade(
        &mut self,
        context: &mut computed::Context,
        declaration: &'a CustomDeclaration,
        priority: CascadePriority,
    ) {
        self.cascade
            .cascade_custom_property(context, declaration, priority);
    }

    // A value substituted after the cascade can itself reference attributes
    // whose contents depend on the bindings in this scope.
    fn note_attributes(
        &mut self,
        context: &mut computed::Context,
        value: &'a VariableValue,
        attributes: &mut AttributeTracker,
    ) {
        self.cascade
            .update_attributes_map(context, value, attributes);
    }

    /// Resolves the cascaded custom properties into `context.builder.substitution_functions`.
    pub fn build(
        mut self,
        context: &mut computed::Context,
        attribute_tracker: &mut AttributeTracker,
    ) {
        self.cascade.apply_custom_and_prioritary_properties(
            context,
            &self.decls,
            &mut self.shorthand_cache,
            attribute_tracker,
        );
    }
}

/// A custom function definition selected for evaluation at a particular call site.
#[derive(Clone)]
pub struct CustomFunctionDefinition {
    /// Tree scope where the definition was found.
    pub scope: usize,
    /// Declared parameters in positional order.
    pub parameters: Vec<FunctionParameter>,
    /// Applicable descriptors in source order.
    pub body: FunctionDeclarations,
}

/// Look up a definition from an invocation or definition's tree scope.
pub type CustomFunctionLookup<'a> =
    dyn Fn(usize, &Atom) -> Option<&'a CustomFunctionDefinition> + 'a;

type FunctionLookup<'a> = dyn Fn(usize, &Atom) -> Option<Cow<'a, CustomFunctionDefinition>> + 'a;

/// A custom function call and the definitions available to it.
pub struct CustomFunctionInvocation<'a> {
    /// The name of the called function.
    pub name: &'a Atom,
    /// Zero-based call position in the declaration, before substitution.
    pub index: usize,
    /// The CSS between the parentheses of the call.
    pub arguments: &'a str,
    /// The tree scope of the call site.
    pub scope: usize,
    /// Look up the winning definition, including for calls from a function body.
    pub lookup: &'a CustomFunctionLookup<'a>,
}

fn parse_function_arguments(
    css: &str,
    url_data: &UrlExtraData,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    limit: usize,
) -> Result<Vec<Option<VariableValue>>, ()> {
    let mut input = Parser::new(css);
    let mut arguments = Vec::new();
    while !input.is_exhausted() {
        if arguments.len() == limit {
            return Err(());
        }
        let value = parse_custom_function_argument(&mut input, |input| {
            VariableValue::parse_function_value(input, namespaces, url_data)
        })
        .map_err(|_| ())?;
        arguments.push(value);
        if !input.is_exhausted() {
            input.expect_comma().map_err(|_| ())?;
        }
    }
    Ok(arguments)
}

/// Evaluate the function's arguments and body against the caller's computed style.
pub fn compute_custom_function_body<E: TElement>(
    stylist: &Stylist,
    element: E,
    caller_style: &ComputedValues,
    caller_property: &Name,
    invocation: CustomFunctionInvocation<'_>,
) -> Result<String, ()> {
    let caller_variables = caller_style.custom_properties();
    let caller_value = caller_variables.get_for_cssom(caller_property);
    let argument_url = caller_value
        .and_then(ComputedRegisteredValue::as_universal)
        .map(|value| &value.url_data);
    let mut parent = caller_variables.clone();
    parent.remove(
        stylist.get_custom_property_registration(caller_property),
        caller_property,
    );
    let evaluator = CustomFunctionEvaluator {
        stylist,
        element,
        caller_style: FunctionCallerStyle::Computed(caller_style),
        caller_bindings: None,
        lookup: &|scope, name| (invocation.lookup)(scope, name).map(Cow::Borrowed),
        active: RefCell::new(Vec::new()),
        depth: Cell::new(0),
        attributes: RefCell::new(AttributeTracker::new_dummy()),
        flags: Cell::new(ComputedValueFlags::empty()),
    };
    evaluator
        .invoke(
            invocation.scope,
            computed::FunctionCall::new(
                None,
                Some(crate::parser::RandomProperty::Custom(caller_property)),
                invocation.name,
                invocation.index,
            ),
            invocation.arguments,
            argument_url,
            None,
            caller_value.is_some_and(|value| value.attr_tainted),
            &parent,
            None,
        )
        .map(|(css, _)| css)
}

/// Resolve functions using the originating element's tree and the active cascade.
/// Both declared values and sampled property values need these same bindings.
pub fn style_function_resolver<'a, E: TElement + 'a>(
    stylist: &'a Stylist,
    element: Option<E>,
    guards: &'a StylesheetGuards<'_>,
) -> impl Fn(
    &computed::Context<'_>,
    computed::FunctionCall<'_>,
    &VariableValue,
    Option<&FxHashMap<Prefix, Namespace>>,
    &ComputedCustomProperties,
    &mut AttributeTracker<'_>,
) -> Result<(String, bool), ()>
+ 'a {
    move |caller: &computed::Context<'_>,
          call: computed::FunctionCall<'_>,
          arguments: &VariableValue,
          namespaces: Option<&FxHashMap<Prefix, Namespace>>,
          bindings: &ComputedCustomProperties,
          attributes: &mut AttributeTracker<'_>| {
        compute_cascaded_custom_function(
            stylist,
            element.ok_or(())?,
            guards,
            caller,
            call,
            arguments,
            namespaces,
            bindings,
            attributes,
        )
    }
}

fn compute_cascaded_custom_function<E: TElement>(
    stylist: &Stylist,
    element: E,
    guards: &StylesheetGuards<'_>,
    caller: &computed::Context<'_>,
    call: computed::FunctionCall<'_>,
    arguments: &VariableValue,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    bindings: &ComputedCustomProperties,
    attributes: &mut AttributeTracker<'_>,
) -> Result<(String, bool), ()> {
    let origin = caller.scope.origin().origin();
    let mut scopes = SmallVec::<[_; 4]>::new();
    if origin == Origin::Author {
        let mut root = caller.scope.get_shadow_root_for_scoped(element);
        while let Some(shadow) = root {
            if let Some(data) = shadow.style_data() {
                scopes.push((Origin::Author, data));
            }
            root = shadow.host().containing_shadow();
        }
    }
    scopes.extend(
        origin
            .following_including()
            .map(|origin| (origin, stylist.cascade_data().borrow_for_origin(origin))),
    );
    let lookup = |scope: usize, name: &Atom| {
        let (scope, origin, data, definition) =
            scopes
                .iter()
                .enumerate()
                .skip(scope)
                .find_map(|(index, (origin, data))| {
                    data.function_rule(name)
                        .map(|rule| (index, *origin, *data, rule))
                })?;
        let guard = guards.for_origin(origin);
        let mut body = FunctionDeclarations {
            descriptors: Vec::new(),
            return_type: definition.signature.return_type.clone(),
        };
        let rules = definition.rules.read_with(guard);
        if rules
            .0
            .iter()
            .any(|rule| !matches!(rule, CssRule::FunctionDeclarations(_)))
        {
            caller
                .builder
                .add_flags(ComputedValueFlags::USES_VIEWPORT_UNITS);
        }
        let mut rules = RulesIterator::<EffectiveRules, _>::new(
            stylist.device(),
            stylist.quirks_mode(),
            data.custom_media_map(),
            guard,
            rules.0.iter(),
        );
        while let Some(rule) = rules.next() {
            match rule {
                CssRule::FunctionDeclarations(block) => {
                    body.descriptors
                        .extend(block.read_with(guard).descriptors.iter().cloned());
                },
                CssRule::Container(rule) => {
                    let mut flags = ComputedValueFlags::empty();
                    let originating_element_style = caller
                        .builder
                        .is_pseudo_element()
                        .then_some(caller.builder.inherited_style);
                    let matches = rule.conditions.0.iter().any(|condition| {
                        condition.matches(stylist, element, originating_element_style, &mut flags)
                            == KleeneValue::True
                    });
                    caller.builder.add_flags(flags);
                    if !matches {
                        rules.skip_children();
                    }
                },
                _ => {},
            }
        }
        Some(Cow::Owned(CustomFunctionDefinition {
            scope,
            parameters: definition.signature.parameters.clone(),
            body,
        }))
    };
    let evaluator = CustomFunctionEvaluator {
        stylist,
        element,
        caller_style: FunctionCallerStyle::Cascading(&caller.builder),
        caller_bindings: caller.function_dependency_probe.as_ref().map(|probe| {
            computed::FunctionCallerBindings {
                values: bindings,
                probe,
            }
        }),
        lookup: &lookup,
        active: RefCell::new(Vec::new()),
        depth: Cell::new(0),
        attributes: RefCell::new(AttributeTracker::new(&element)),
        flags: Cell::new(ComputedValueFlags::empty()),
    };
    let result = evaluator.invoke(
        0,
        call,
        arguments.css_text(),
        Some(&arguments.url_data),
        namespaces,
        arguments.explicitly_attr_tainted,
        bindings,
        None,
    );
    caller.builder.add_flags(evaluator.flags.get());
    attributes.extend(evaluator.attributes.into_inner().finalize());
    result
}

struct ActiveCustomFunction {
    scope: usize,
    name: Atom,
    cyclic: bool,
}

#[derive(Clone, Copy)]
enum FunctionCallerStyle<'a> {
    Computed(&'a ComputedValues),
    Cascading(&'a StyleBuilder<'a>),
}

struct CustomFunctionEvaluator<'style, 'definition, E> {
    stylist: &'style Stylist,
    element: E,
    caller_style: FunctionCallerStyle<'style>,
    caller_bindings: Option<computed::FunctionCallerBindings<'style>>,
    lookup: &'definition FunctionLookup<'definition>,
    active: RefCell<Vec<ActiveCustomFunction>>,
    depth: Cell<usize>,
    attributes: RefCell<AttributeTracker<'style>>,
    flags: Cell<ComputedValueFlags>,
}

impl<E: TElement> CustomFunctionEvaluator<'_, '_, E> {
    fn invoke(
        &self,
        scope: usize,
        call: computed::FunctionCall<'_>,
        arguments: &str,
        argument_url: Option<&UrlExtraData>,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        argument_tainted: bool,
        parent: &ComputedCustomProperties,
        caller: Option<&computed::FunctionScope<'_>>,
    ) -> Result<(String, bool), ()> {
        let name = call.name;
        let depth = self.depth.get();
        if depth >= 64 {
            return Err(());
        }
        let definition = (self.lookup)(scope, name).ok_or(())?;
        {
            let mut active = self.active.borrow_mut();
            if let Some(start) = active
                .iter()
                .position(|call| call.scope == definition.scope && call.name == *name)
            {
                for call in &mut active[start..] {
                    call.cyclic = true;
                }
                return Err(());
            }
        }
        self.depth.set(depth + 1);
        let result = self.evaluate(
            scope,
            call,
            arguments,
            argument_url,
            namespaces,
            argument_tainted,
            parent,
            caller,
            &definition,
        );
        self.depth.set(depth);
        result
    }

    fn evaluate(
        &self,
        scope: usize,
        call: computed::FunctionCall<'_>,
        arguments: &str,
        argument_url: Option<&UrlExtraData>,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        argument_tainted: bool,
        parent: &ComputedCustomProperties,
        caller: Option<&computed::FunctionScope<'_>>,
        definition: &CustomFunctionDefinition,
    ) -> Result<(String, bool), ()> {
        let name = call.name;
        let Self {
            stylist,
            element,
            caller_style,
            ..
        } = *self;
        let CustomFunctionDefinition {
            parameters, body, ..
        } = definition;
        let mut locals = PrecomputedHashMap::default();
        let mut result = None;
        for (name, value) in &body.descriptors {
            match name {
                FunctionDescriptorName::Result => result = Some(value),
                FunctionDescriptorName::Variable(name) => {
                    let name =
                        Name::from(parse_name(name.0.as_ref()).expect("parsed function local"));
                    let value = CustomDeclarationValue::Unparsed(value.clone());
                    locals.insert(name.clone(), CustomDeclaration { name, value });
                },
            }
        }
        let result = result.ok_or(())?;
        let return_type = &body.return_type;
        let argument_url = argument_url.unwrap_or(&result.url_data);
        let mut arguments =
            parse_function_arguments(arguments, argument_url, namespaces, parameters.len())?;
        if parameters
            .iter()
            .skip(arguments.len())
            .any(|parameter| parameter.default_value.is_none())
        {
            return Err(());
        }
        if argument_tainted {
            for argument in arguments.iter_mut().flatten() {
                argument.explicitly_attr_tainted = true;
            }
        }
        if parameters.is_empty()
            && locals.is_empty()
            && !result.has_references()
            && return_type.is_universal()
        {
            return Ok((result.css_text().to_owned(), result.explicitly_attr_tainted));
        }

        let parameter_names = parameters
            .iter()
            .map(|parameter| {
                Name::from(
                    parse_name(parameter.name.0.as_ref()).expect("parsed function parameter"),
                )
            })
            .collect::<Vec<_>>();
        let registrations = parameter_names
            .iter()
            .zip(parameters)
            .map(|(name, parameter)| {
                (
                    name.clone(),
                    PropertyDescriptors {
                        syntax: Some(parameter.syntax.clone()),
                        inherits: None,
                        initial_value: None,
                    },
                )
            })
            .collect::<PrecomputedHashMap<_, _>>();
        let mut inherited = Cow::Borrowed(parent);
        if self.depth.get() == 1
            && let Some(caller) = self.caller_bindings
        {
            // The property containing the call is guaranteed-invalid in the function body.
            let name = &caller.probe.property;
            inherited
                .to_mut()
                .remove(stylist.get_custom_property_registration(name), name);
        }
        let mut parameter_values = ComputedCustomProperties::default();
        let mut conditions = RuleCacheConditions::default();
        let mut tree_counting = TreeCountingCaches::default();
        let resolver = |scope| {
            move |caller: &computed::FunctionScope<'_>,
                  call: computed::FunctionCall<'_>,
                  value: &VariableValue,
                  namespaces: Option<&FxHashMap<Prefix, Namespace>>,
                  bindings: &ComputedCustomProperties| {
                self.invoke(
                    scope,
                    call,
                    value.css_text(),
                    Some(&value.url_data),
                    namespaces,
                    value.explicitly_attr_tainted,
                    bindings,
                    Some(caller),
                )
            }
        };
        let resolve_in_arguments = resolver(scope);
        let resolve_in_body = resolver(definition.scope);
        let builder = match caller_style {
            FunctionCallerStyle::Computed(style) => {
                StyleBuilder::for_inheritance(stylist.device(), Some(stylist), Some(style), None)
            },
            FunctionCallerStyle::Cascading(builder) => builder.for_custom_function(),
        };
        let empty = PrecomputedHashMap::default();
        let mut context = computed::Context::new(
            builder,
            stylist.quirks_mode(),
            &mut conditions,
            ContainerSizeQuery::for_element(element, None, false),
            RuleCascadeFlags::empty(),
            &element,
            &mut tree_counting,
        );
        // Resolve argument references in the caller's environment, but
        // parse typed values in the invoked function's random scope.
        context.function_scope = Some(match caller {
            Some(caller) => computed::FunctionScope { call, ..*caller },
            None => computed::FunctionScope {
                call,
                caller: None,
                locals: None,
                caller_bindings: self.caller_bindings,
                parent_variables: parent,
                registrations: &empty,
                initial_values: None,
                resolve: &resolve_in_arguments,
            },
        });
        let priority = CascadePriority::new(
            CascadeLevel::same_tree_author_normal(),
            LayerOrder::root(),
            RuleCascadeFlags::empty(),
        );
        let mut attributes = AttributeTracker::new(&element);
        let mut bindings = inherited.as_ref().clone();
        let mut defaults = Vec::new();
        if !parameters.is_empty() {
            // Arguments are evaluated in the caller's scope. Parameter defaults are
            // cascaded separately so they see the other parameters before any locals.
            if arguments
                .iter()
                .flatten()
                .any(|argument| argument.references.flags.intersects(ReferenceFlags::ATTR))
            {
                let mut inputs =
                    KeyframeCustomPropertiesBuilder::new(stylist, &mut context, parent.clone());
                for argument in arguments.iter().flatten() {
                    inputs.note_attributes(&mut context, argument, &mut attributes);
                }
                inputs.build(&mut context, &mut attributes);
            } else {
                context.builder.substitution_functions =
                    ComputedSubstitutionFunctions::new(Some(parent.clone()), None);
            }
            for (index, (name, parameter)) in parameter_names.iter().zip(parameters).enumerate() {
                bindings.inherited.remove(name);
                let argument = arguments.get(index).and_then(Option::as_ref);
                let computed = argument.and_then(|argument| {
                    compute_function_argument(
                        name,
                        argument,
                        &registrations[name],
                        stylist,
                        &context,
                        &mut attributes,
                    )
                });
                if let Some(value) = computed {
                    bindings.inherited.insert(name, value);
                } else if let Some(ref default) = parameter.default_value {
                    defaults.push(CustomDeclaration {
                        name: name.clone(),
                        value: CustomDeclarationValue::Unparsed(default.clone()),
                    });
                }
            }
        }
        context.function_scope = Some(computed::FunctionScope {
            call,
            caller,
            locals: None,
            caller_bindings: self.caller_bindings,
            parent_variables: &inherited,
            registrations: &registrations,
            initial_values: None,
            resolve: &resolve_in_body,
        });
        self.active.borrow_mut().push(ActiveCustomFunction {
            scope: definition.scope,
            name: name.clone(),
            cyclic: false,
        });
        let computed = {
            if !defaults.is_empty() {
                let mut cascade =
                    KeyframeCustomPropertiesBuilder::new(stylist, &mut context, bindings);
                for default in &defaults {
                    cascade.cascade(&mut context, default, priority);
                }
                cascade.build(&mut context, &mut attributes);
                bindings = context
                    .builder
                    .substitution_functions
                    .custom_properties
                    .clone();
            }
            for name in &parameter_names {
                if let Some(value) = bindings.inherited.get(name) {
                    parameter_values.inherited.insert(name, value.clone());
                }
            }
            let scope = context.function_scope.as_mut().unwrap();
            scope.initial_values = Some(&parameter_values);
            scope.locals = Some(&locals);
            let mut cascade = KeyframeCustomPropertiesBuilder::new(stylist, &mut context, bindings);
            for local in locals.values() {
                cascade.cascade(&mut context, local, priority);
            }
            cascade.note_attributes(&mut context, result, &mut attributes);
            cascade.build(&mut context, &mut attributes);

            compute_function_result(result, return_type, stylist, &context, &mut attributes)
        };
        self.flags.set(self.flags.get() | context.builder.flags());
        self.attributes.borrow_mut().extend(attributes.finalize());
        let active = self.active.borrow_mut().pop().unwrap();
        if active.cyclic {
            return Err(());
        }
        computed
    }
}

pub(crate) struct Cascade<'a> {
    first_line_reparenting: FirstLineReparenting<'a>,
    stylist: &'a Stylist,
    ignore_colors: bool,
    seen: SeenSet<'a>,
    reverted: RevertedSet,
    custom_property_candidates: PrecomputedHashMap<&'a Name, CustomPropertyCandidates<'a>>,
    author_specified: LonghandIdSet,
    declarations_to_apply_unless_overridden: DeclarationsToApplyUnlessOverriden,
    may_have_custom_property_cycles: bool,
    references_from_non_custom_properties: NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
    /// Set of prioritary properties that have already been applied.
    ensured_prioritary: PrioritaryPropertyIdSet,
}

impl<'a> Cascade<'a> {
    fn new(
        first_line_reparenting: FirstLineReparenting<'a>,
        stylist: &'a Stylist,
        ignore_colors: bool,
    ) -> Self {
        Self {
            first_line_reparenting,
            stylist,
            ignore_colors,
            seen: Default::default(),
            author_specified: Default::default(),
            reverted: Default::default(),
            custom_property_candidates: Default::default(),
            declarations_to_apply_unless_overridden: Default::default(),
            may_have_custom_property_cycles: false,
            ensured_prioritary: PrioritaryPropertyIdSet::default(),
            references_from_non_custom_properties: Default::default(),
        }
    }

    /// Creates a `Cascade` for resolving custom properties outside of a full cascade (e.g. for
    /// keyframes). The visited-style and position-try paths aren't reachable in this mode.
    fn new_for_custom_properties_only(stylist: &'a Stylist) -> Self {
        Self::new(FirstLineReparenting::No, stylist, false)
    }

    fn substitute_variables_if_needed<'cache, 'decl>(
        &self,
        context: &mut computed::Context,
        shorthand_cache: &'cache mut ShorthandsWithPropertyReferencesCache,
        declaration: &'decl PropertyDeclaration,
        attribute_tracker: &mut AttributeTracker,
        lookup: Option<PropertyDependencyLookup<'_>>,
    ) -> Cow<'decl, PropertyDeclaration>
    where
        'cache: 'decl,
    {
        let declaration = match *declaration {
            PropertyDeclaration::WithVariables(ref declaration) => declaration,
            ref d => return Cow::Borrowed(d),
        };

        if !declaration.id.inherited() {
            context.rule_cache_conditions.borrow_mut().set_uncacheable();

            // NOTE(emilio): We only really need to add the `display` /
            // `content` flag if the CSS variable has not been specified on our
            // declarations, but we don't have that information at this point,
            // and it doesn't seem like an important enough optimization to
            // warrant it.
            if matches!(declaration.id, LonghandId::Display | LonghandId::Content) {
                context
                    .builder
                    .add_flags(ComputedValueFlags::DISPLAY_OR_CONTENT_DEPEND_ON_INHERITED_STYLE);
            }
        }

        debug_assert!(
            context.builder.stylist.is_some(),
            "Need a Stylist to substitute variables!"
        );
        declaration.value.substitute_variables(
            declaration.id,
            context.builder.substitution_functions(),
            context.builder.stylist.unwrap(),
            context,
            shorthand_cache,
            attribute_tracker,
            lookup,
        )
    }

    fn apply_one_prioritary_property(
        &mut self,
        context: &mut computed::Context,
        decls: &Declarations,
        cache: &mut ShorthandsWithPropertyReferencesCache,
        id: PrioritaryPropertyId,
        attr_provider: &mut AttributeTracker,
        mut lookup: Option<PropertyDependencyLookup<'_>>,
    ) {
        let mut index = decls.prioritary_positions[id as usize].most_important;
        if index == DeclarationIndex::MAX {
            return;
        }

        let longhand_id = id.to_longhand();
        debug_assert!(
            !longhand_id.is_logical(),
            "That could require more book-keeping"
        );
        loop {
            let decl = decls.longhand_declarations[index as usize];
            if !self.apply_one_longhand(
                context,
                longhand_id,
                decl.decl,
                decl.priority,
                cache,
                attr_provider,
                lookup
                    .as_mut()
                    .map(|lookup| &mut **lookup as PropertyDependencyLookup<'_>),
            ) {
                return;
            }
            if self.seen.longhands.contains(longhand_id) {
                // Found it!
                self.did_apply_prioritary_property(context, id);
                return;
            }
            debug_assert!(
                decl.next_index == 0 || decl.next_index > index,
                "should make progress! {} -> {}",
                index,
                decl.next_index,
            );
            index = decl.next_index;
            if index == 0 {
                return;
            }
        }
    }

    /// Some prioritary properties need book-keeping, which this takes care of.
    fn did_apply_prioritary_property(
        &mut self,
        context: &mut computed::Context,
        id: PrioritaryPropertyId,
    ) {
        use crate::properties::PrioritaryPropertyId::*;
        match id {
            Appearance => {
                if is_base_appearance(context) {
                    context
                        .style()
                        .add_flags(ComputedValueFlags::IS_IN_APPEARANCE_BASE_SUBTREE);
                    context
                        .included_cascade_flags
                        .insert(RuleCascadeFlags::APPEARANCE_BASE);
                }
            },
            WritingMode | Direction | TextOrientation | ColorScheme => {
                update_prioritary_context(context, id);
            },
            Zoom => {
                context.builder.recompute_effective_zooms();
                if !context.builder.effective_zoom_for_inheritance.is_one() {
                    // NOTE(emilio): This is a bit of a hack, but matches the shipped WebKit and Blink
                    // behavior for now. Ideally, in the future, we have a pass over all
                    // implicitly-or-explicitly-inherited properties that can contain lengths and
                    // re-compute them properly, see https://github.com/w3c/csswg-drafts/issues/9397.
                    // TODO(emilio): we need to eagerly do this for line-height as well, probably.
                    self.recompute_font_size_for_zoom_change(&mut context.builder);
                }
            },
            XLang => {
                #[cfg(feature = "gecko")]
                self.recompute_initial_font_family_if_needed(&mut context.builder);
                self.recompute_keyword_font_size_if_needed(context);
            },
            FontFamily => {
                #[cfg(feature = "gecko")]
                self.prioritize_user_fonts_if_needed(&mut context.builder);
                self.recompute_keyword_font_size_if_needed(context);
            },
            FontSize => {
                if self.seen.longhands.contains(LonghandId::MathDepth) {
                    #[cfg(feature = "gecko")]
                    Self::recompute_math_font_size_if_needed(context);
                }
                if self.seen.longhands.contains(LonghandId::XLang)
                    || self.seen.longhands.contains(LonghandId::FontFamily)
                {
                    self.recompute_keyword_font_size_if_needed(context);
                }
                #[cfg(feature = "gecko")]
                self.constrain_font_size_if_needed(&mut context.builder);
            },
            XTextScale => {
                #[cfg(feature = "gecko")]
                self.unzoom_fonts_if_needed(&mut context.builder);
            },
            MozMinFontSizeRatio => {
                #[cfg(feature = "gecko")]
                self.constrain_font_size_if_needed(&mut context.builder);
            },
            MozDefaultAppearance | MathDepth | FontWeight | FontWidth | FontStyle
            | FontSizeAdjust | ForcedColorAdjust | LineHeight => {},
        }
    }

    fn apply_non_prioritary_properties(
        &mut self,
        context: &mut computed::Context,
        longhand_declarations: &[Declaration],
        shorthand_cache: &mut ShorthandsWithPropertyReferencesCache,
        properties_to_apply: &LonghandIdSet,
        attribute_tracker: &mut AttributeTracker,
    ) {
        debug_assert!(!properties_to_apply.contains_any(LonghandIdSet::prioritary_properties()));
        debug_assert!(self.declarations_to_apply_unless_overridden.is_empty());
        for declaration in longhand_declarations {
            let mut longhand_id = declaration.decl.id().as_longhand().unwrap();
            if !properties_to_apply.contains(longhand_id) {
                continue;
            }
            debug_assert!(PrioritaryPropertyId::from_longhand(longhand_id).is_none());
            let is_logical = longhand_id.is_logical();
            if is_logical {
                let wm = context.builder.writing_mode;
                context
                    .rule_cache_conditions
                    .borrow_mut()
                    .set_writing_mode_dependency(wm);
                longhand_id = longhand_id.to_physical(wm);
            }
            self.apply_one_longhand(
                context,
                longhand_id,
                declaration.decl,
                declaration.priority,
                shorthand_cache,
                attribute_tracker,
                None,
            );
        }
        if !self.declarations_to_apply_unless_overridden.is_empty() {
            debug_assert!(self.ignore_colors);
            for declaration in std::mem::take(&mut self.declarations_to_apply_unless_overridden) {
                let longhand_id = declaration.id().as_longhand().unwrap();
                debug_assert!(!longhand_id.is_logical());
                if !self.seen.longhands.contains(longhand_id) {
                    unsafe {
                        self.do_apply_declaration(context, longhand_id, &declaration);
                    }
                }
            }
        }

        if !context.builder.effective_zoom_for_inheritance.is_one() {
            self.recompute_zoom_dependent_inherited_lengths(context);
        }
    }

    // In Moli the early zoom pass already scaled the inherited font size.
    // Inheriting it again as px would discard the family adjustment.
    fn zoom_handled_early(prop: LonghandId) -> bool {
        cfg!(feature = "moli") && prop == LonghandId::FontSize
    }

    #[cold]
    fn recompute_zoom_dependent_inherited_lengths(&self, context: &mut computed::Context) {
        debug_assert!(self.seen.longhands.contains(LonghandId::Zoom));
        for prop in LonghandIdSet::zoom_dependent_inherited_properties().iter() {
            if self.seen.longhands.contains(prop) || Self::zoom_handled_early(prop) {
                continue;
            }
            let declaration = PropertyDeclaration::css_wide_keyword(prop, CSSWideKeyword::Inherit);
            unsafe {
                self.do_apply_declaration(context, prop, &declaration);
            }
        }
    }

    fn apply_one_longhand(
        &mut self,
        context: &mut computed::Context,
        longhand_id: LonghandId,
        declaration: &PropertyDeclaration,
        priority: CascadePriority,
        cache: &mut ShorthandsWithPropertyReferencesCache,
        attribute_tracker: &mut AttributeTracker,
        mut lookup: Option<PropertyDependencyLookup<'_>>,
    ) -> bool {
        debug_assert!(!longhand_id.is_logical());
        if self.seen.longhands.contains(longhand_id) {
            return true;
        }

        if !(priority.flags() - context.included_cascade_flags).is_empty() {
            return true;
        }

        if self.reverted.longhands_set.contains(longhand_id) {
            if let Some(&(reverted_priority, revert_kind)) =
                self.reverted.longhands.get(&longhand_id)
            {
                if !reverted_priority.allows_when_reverted(&priority, revert_kind) {
                    return true;
                }
            }
        }

        let previous_scope = std::mem::replace(&mut context.scope, priority.cascade_level());
        let mut ready = true;
        let sampling = lookup.is_some();
        let mut lookup = |id: PropertyDeclarationId<'_>| {
            ready = lookup.as_mut().is_none_or(|lookup| lookup(id));
            ready
        };
        let lookup = if sampling {
            Some(&mut lookup as PropertyDependencyLookup<'_>)
        } else {
            None
        };
        let mut declaration = self.substitute_variables_if_needed(
            context,
            cache,
            declaration,
            attribute_tracker,
            lookup,
        );
        context.scope = previous_scope;
        if !ready {
            return false;
        }

        #[cfg(feature = "moli")]
        if let PropertyDeclaration::SystemFont(value) = &*declaration {
            declaration = Cow::Owned(value.for_cascade());
        }

        // When document colors are disabled, do special handling of
        // properties that are marked as ignored in that mode.
        let origin = priority.cascade_level().origin();
        if self.ignore_colors {
            tweak_when_ignoring_colors(
                context,
                longhand_id,
                origin,
                &mut declaration,
                &mut self.declarations_to_apply_unless_overridden,
            );
        }
        let can_skip_apply = match declaration.get_css_wide_keyword() {
            Some(keyword) => {
                if let Some(revert_kind) = keyword.revert_kind() {
                    // We intentionally don't want to insert it into
                    // `self.seen.longhands`, `reverted` takes care of rejecting
                    // other declarations as needed.
                    self.reverted.longhands_set.insert(longhand_id);
                    self.reverted
                        .longhands
                        .insert(longhand_id, (priority, revert_kind));
                    return true;
                }

                let inherited = longhand_id.inherited();
                let zoomed = !context.builder.effective_zoom_for_inheritance.is_one()
                    && longhand_id.zoom_dependent()
                    && !Self::zoom_handled_early(longhand_id);
                match keyword {
                    CSSWideKeyword::Revert
                    | CSSWideKeyword::RevertLayer
                    | CSSWideKeyword::RevertRule => unreachable!(),
                    CSSWideKeyword::Unset => !zoomed || !inherited,
                    CSSWideKeyword::Inherit => inherited && !zoomed,
                    CSSWideKeyword::Initial => !inherited,
                }
            },
            None => false,
        };

        self.seen.longhands.insert(longhand_id);
        if longhand_id == LonghandId::Visibility && !can_skip_apply {
            context
                .builder
                .add_flags(ComputedValueFlags::HAS_OWN_VISIBILITY);
        }
        if origin.is_author_origin() {
            self.author_specified.insert(longhand_id);
        }

        // A derived animation style may still contain the old value even
        // when the cascade's new winner computes to inherit or initial.
        if sampling || !can_skip_apply {
            // Set context.scope to this declaration's cascade level so that
            // tree-scoped properties (anchor-name, position-anchor, anchor-scope)
            // get the correct scope when converted to computed values.
            let old_scope = context.scope;
            let cascade_level = priority.cascade_level();
            context.scope = cascade_level;
            unsafe { self.do_apply_declaration(context, longhand_id, &declaration) }
            context.scope = old_scope;
        }
        true
    }

    #[inline]
    unsafe fn do_apply_declaration(
        &self,
        context: &mut computed::Context,
        longhand_id: LonghandId,
        declaration: &PropertyDeclaration,
    ) {
        debug_assert!(!longhand_id.is_logical());
        unsafe {
            // We could (and used to) use a pattern match here, but that bloats this
            // function to over 100K of compiled code!
            //
            // To improve i-cache behavior, we outline the individual functions and
            // use virtual dispatch instead.
            (CASCADE_PROPERTY[longhand_id as usize])(declaration, context);
        }
    }

    fn compute_visited_style_if_needed<E>(
        &self,
        context: &mut computed::Context,
        element: Option<E>,
        parent_style: Option<&ComputedValues>,
        layout_parent_style: Option<&ComputedValues>,
        try_tactic: &PositionTryFallbacksTryTactic,
        visited_rules: &StrongRuleNode,
        guards: &StylesheetGuards,
    ) where
        E: TElement,
    {
        let is_link = context.builder.pseudo.is_none() && element.unwrap().is_link();

        macro_rules! visited_parent {
            ($parent:expr) => {
                if is_link {
                    $parent
                } else {
                    $parent.map(|p| p.visited_style().unwrap_or(p))
                }
            };
        }

        // We could call apply_declarations directly, but that'd cause
        // another instantiation of this function which is not great.
        let style = cascade_rules(
            context.builder.stylist.unwrap(),
            context.builder.pseudo,
            visited_rules,
            guards,
            visited_parent!(parent_style),
            visited_parent!(layout_parent_style),
            self.first_line_reparenting,
            try_tactic,
            CascadeMode::Visited {
                unvisited_context: &*context,
                unvisited_properties: &self.seen.longhands,
            },
            // Cascade input flags don't matter for the visited style, they are
            // in the main (unvisited) style.
            Default::default(),
            context.included_cascade_flags,
            // The rule cache doesn't care about caching :visited
            // styles, we cache the unvisited style instead. We still do
            // need to set the caching dependencies properly if present
            // though, so the cache conditions need to match.
            None, // rule_cache
            &mut *context.rule_cache_conditions.borrow_mut(),
            element,
            &mut *context.tree_counting_caches.borrow_mut(),
        );
        context.builder.visited_style = Some(style);
    }

    fn finished_applying_properties(&self, builder: &mut StyleBuilder) {
        #[cfg(feature = "gecko")]
        {
            if let Some(bg) = builder.get_background_if_mutated() {
                bg.fill_arrays();
            }

            if let Some(svg) = builder.get_svg_if_mutated() {
                svg.fill_arrays();
            }
        }

        if self
            .author_specified
            .contains_any(LonghandIdSet::border_background_properties())
        {
            builder.add_flags(ComputedValueFlags::HAS_AUTHOR_SPECIFIED_BORDER_BACKGROUND);
        }

        if self.author_specified.contains(LonghandId::Color) {
            builder.add_flags(ComputedValueFlags::HAS_AUTHOR_SPECIFIED_TEXT_COLOR);
        }

        if self.author_specified.contains(LonghandId::TextShadow) {
            builder.add_flags(ComputedValueFlags::HAS_AUTHOR_SPECIFIED_TEXT_SHADOW);
        }

        if self.author_specified.contains(LonghandId::GridAutoFlow) {
            builder.add_flags(ComputedValueFlags::HAS_AUTHOR_SPECIFIED_GRID_AUTO_FLOW);
        }
        #[cfg(feature = "servo")]
        {
            if let Some(font) = builder.get_font_if_mutated() {
                font.compute_font_hash();
            }
        }
    }

    fn try_to_use_cached_reset_properties(
        &self,
        context: &mut computed::Context<'a>,
        cache: Option<&'a RuleCache>,
        guards: &StylesheetGuards,
    ) -> bool {
        let style = match self.first_line_reparenting {
            FirstLineReparenting::Yes { style_to_reparent } => style_to_reparent,
            FirstLineReparenting::No => {
                let Some(cache) = cache else { return false };
                let Some(style) = cache.find(guards, context) else {
                    return false;
                };
                style
            },
        };

        context.builder.copy_reset_from(style);

        // We're using the same reset style as another element, and we'll skip
        // applying the relevant properties. So we need to do the relevant
        // bookkeeping here to keep these bits correct.
        //
        // Note that the border/background properties are non-inherited, so we
        // don't need to do anything else other than just copying the bits over.
        //
        // When using this optimization, we also need to copy whether the old
        // style specified viewport units / used font-relative lengths, this one
        // would as well.  It matches the same rules, so it is the right thing
        // to do anyways, even if it's only used on inherited properties.
        let bits_to_copy = ComputedValueFlags::HAS_AUTHOR_SPECIFIED_BORDER_BACKGROUND
            | ComputedValueFlags::HAS_AUTHOR_SPECIFIED_GRID_AUTO_FLOW
            | ComputedValueFlags::DEPENDS_ON_SELF_FONT_METRICS
            | ComputedValueFlags::DEPENDS_ON_INHERITED_FONT_METRICS
            | ComputedValueFlags::IS_IN_APPEARANCE_BASE_SUBTREE
            | ComputedValueFlags::USES_CONTAINER_UNITS
            | ComputedValueFlags::USES_VIEWPORT_UNITS
            | ComputedValueFlags::USES_FONT_OR_WM_RELATIVE_UNITS
            | ComputedValueFlags::DEPENDS_ON_CONTAINER_STYLE_QUERY
            | ComputedValueFlags::USES_SIBLING_COUNT
            | ComputedValueFlags::USES_SIBLING_INDEX;
        context.builder.add_flags(style.flags & bits_to_copy);

        true
    }

    /// The initial font depends on the current lang group so we may need to
    /// recompute it if the language changed.
    #[inline]
    #[cfg(feature = "gecko")]
    fn recompute_initial_font_family_if_needed(&self, builder: &mut StyleBuilder) {
        use crate::gecko_bindings::bindings;
        use crate::values::computed::font::FontFamily;

        let default_font_type = {
            let font = builder.get_font();

            if !font.mFont.family.is_initial {
                return;
            }

            let default_font_type = unsafe {
                bindings::Gecko_nsStyleFont_ComputeFallbackFontTypeForLanguage(
                    builder.device.document(),
                    font.mLanguage.mRawPtr,
                )
            };

            let initial_generic = font.mFont.family.families.single_generic();
            debug_assert!(
                initial_generic.is_some(),
                "Initial font should be just one generic font"
            );
            if initial_generic == Some(default_font_type) {
                return;
            }

            default_font_type
        };

        // NOTE: Leaves is_initial untouched.
        builder.mutate_font().mFont.family.families =
            FontFamily::generic(default_font_type).families.clone();
    }

    /// Prioritize user fonts if needed by pref.
    #[inline]
    #[cfg(feature = "gecko")]
    fn prioritize_user_fonts_if_needed(&self, builder: &mut StyleBuilder) {
        use crate::gecko_bindings::bindings;

        // Check the use_document_fonts setting for content, but for chrome
        // documents they're treated as always enabled.
        if crate::pref!("browser.display.use_document_fonts") != 0
            || builder.device.chrome_rules_enabled_for_document()
        {
            return;
        }

        let default_font_type = {
            let font = builder.get_font();

            if font.mFont.family.is_system_font {
                return;
            }

            if !font.mFont.family.families.needs_user_font_prioritization() {
                return;
            }

            unsafe {
                bindings::Gecko_nsStyleFont_ComputeFallbackFontTypeForLanguage(
                    builder.device.document(),
                    font.mLanguage.mRawPtr,
                )
            }
        };

        let font = builder.mutate_font();
        font.mFont
            .family
            .families
            .prioritize_first_generic_or_prepend(default_font_type);
    }

    /// Some keyword sizes depend on the font family and language.
    fn recompute_keyword_font_size_if_needed(&self, context: &mut computed::Context) {
        use crate::values::computed::ToComputedValue;

        if !self.seen.longhands.contains(LonghandId::XLang)
            && !self.seen.longhands.contains(LonghandId::FontFamily)
        {
            return;
        }

        let new_size = {
            let font = context.builder.get_font();
            let info = font.clone_font_size().keyword_info;
            let new_size = match info.kw {
                specified::FontSizeKeyword::None => return,
                _ => {
                    context.for_non_inherited_property = false;
                    specified::FontSize::Keyword(info).to_computed_value(context)
                },
            };

            #[cfg(feature = "gecko")]
            if font.mScriptUnconstrainedSize == new_size.computed_size {
                return;
            }

            new_size
        };

        context.builder.mutate_font().set_font_size(new_size);
    }

    /// Some properties, plus setting font-size itself, may make us go out of
    /// our minimum font-size range.
    #[cfg(feature = "gecko")]
    fn constrain_font_size_if_needed(&self, builder: &mut StyleBuilder) {
        use crate::gecko_bindings::bindings;
        use crate::values::generics::NonNegative;

        let min_font_size = {
            let font = builder.get_font();
            let min_font_size = unsafe {
                bindings::Gecko_nsStyleFont_ComputeMinSize(&**font, builder.device.document())
            };

            if font.mFont.size.0 >= min_font_size {
                return;
            }

            NonNegative(min_font_size)
        };

        builder.mutate_font().mFont.size = min_font_size;
    }

    /// <svg:text> is not affected by text zoom, and it uses a preshint to disable it. We fix up
    /// the struct when this happens by unzooming its contained font values, which will have been
    /// zoomed in the parent.
    #[cfg(feature = "gecko")]
    fn unzoom_fonts_if_needed(&self, builder: &mut StyleBuilder) {
        debug_assert!(self.seen.longhands.contains(LonghandId::XTextScale));

        let parent_text_scale = builder.get_parent_font().clone__x_text_scale();
        let text_scale = builder.get_font().clone__x_text_scale();
        if parent_text_scale == text_scale {
            return;
        }
        debug_assert_ne!(
            parent_text_scale.text_zoom_enabled(),
            text_scale.text_zoom_enabled(),
            "There's only one value that disables it"
        );
        debug_assert!(
            !text_scale.text_zoom_enabled(),
            "We only ever disable text zoom never enable it"
        );
        let device = builder.device;
        builder.mutate_font().unzoom_fonts(device);
    }

    fn recompute_font_size_for_zoom_change(&self, builder: &mut StyleBuilder) {
        debug_assert!(self.seen.longhands.contains(LonghandId::Zoom));
        // NOTE(emilio): Intentionally not using the effective zoom here, since all the inherited
        // zooms are already applied.
        let old_size = builder.get_font().clone_font_size();
        let new_size = old_size.zoom(builder.effective_zoom_for_inheritance);
        if old_size == new_size {
            return;
        }
        builder.mutate_font().set_font_size(new_size);
    }

    /// Special handling of font-size: math (used for MathML).
    /// https://w3c.github.io/mathml-core/#the-math-script-level-property
    /// TODO: Bug: 1548471: MathML Core also does not specify a script min size
    /// should we unship that feature or standardize it?
    #[cfg(feature = "gecko")]
    fn recompute_math_font_size_if_needed(context: &mut computed::Context) {
        use crate::values::generics::NonNegative;

        // Do not do anything if font-size: math or math-depth is not set.
        if context.builder.get_font().clone_font_size().keyword_info.kw
            != specified::FontSizeKeyword::Math
        {
            return;
        }

        const SCALE_FACTOR_WHEN_INCREMENTING_MATH_DEPTH_BY_ONE: f32 = 0.71;

        // Helper function that calculates the scale factor applied to font-size
        // when math-depth goes from parent_math_depth to computed_math_depth.
        // This function is essentially a modification of the MathML3's formula
        // 0.71^(parent_math_depth - computed_math_depth) so that a scale factor
        // of parent_script_percent_scale_down is applied when math-depth goes
        // from 0 to 1 and parent_script_script_percent_scale_down is applied
        // when math-depth goes from 0 to 2. This is also a straightforward
        // implementation of the specification's algorithm:
        // https://w3c.github.io/mathml-core/#the-math-script-level-property
        fn scale_factor_for_math_depth_change(
            parent_math_depth: i32,
            computed_math_depth: i32,
            parent_script_percent_scale_down: Option<f32>,
            parent_script_script_percent_scale_down: Option<f32>,
        ) -> f32 {
            let mut a = parent_math_depth;
            let mut b = computed_math_depth;
            let c = SCALE_FACTOR_WHEN_INCREMENTING_MATH_DEPTH_BY_ONE;
            let scale_between_0_and_1 = parent_script_percent_scale_down.unwrap_or(c);
            let scale_between_0_and_2 = parent_script_script_percent_scale_down.unwrap_or(c * c);
            let mut s = 1.0;
            let mut invert_scale_factor = false;
            if a == b {
                return s;
            }
            if b < a {
                std::mem::swap(&mut a, &mut b);
                invert_scale_factor = true;
            }
            let mut e = b - a;
            if a <= 0 && b >= 2 {
                s *= scale_between_0_and_2;
                e -= 2;
            } else if a == 1 {
                s *= scale_between_0_and_2 / scale_between_0_and_1;
                e -= 1;
            } else if b == 1 {
                s *= scale_between_0_and_1;
                e -= 1;
            }
            s *= c.powi(e);
            if invert_scale_factor {
                1.0 / s.max(f32::MIN_POSITIVE)
            } else {
                s
            }
        }

        let (new_size, new_unconstrained_size) = {
            use crate::values::specified::font::QueryFontMetricsFlags;

            let builder = &context.builder;
            let font = builder.get_font();
            let parent_font = builder.get_parent_font();

            let delta = font.mMathDepth.saturating_sub(parent_font.mMathDepth);

            if delta == 0 {
                return;
            }

            let mut min = parent_font.mScriptMinSize;
            if font.mXTextScale.text_zoom_enabled() {
                min = builder.device.zoom_text(min);
            }

            // Calculate scale factor following MathML Core's algorithm.
            let scale = {
                // Script scale factors are independent of orientation.
                let font_metrics = context.query_font_metrics(
                    FontBaseSize::InheritedStyle,
                    FontMetricsOrientation::Horizontal,
                    QueryFontMetricsFlags::NEEDS_MATH_SCALES,
                );
                scale_factor_for_math_depth_change(
                    parent_font.mMathDepth as i32,
                    font.mMathDepth as i32,
                    font_metrics.script_percent_scale_down,
                    font_metrics.script_script_percent_scale_down,
                )
            };

            let parent_size = parent_font.mSize.0;
            let parent_unconstrained_size = parent_font.mScriptUnconstrainedSize.0;
            let new_size = parent_size.scale_by(scale);
            let new_unconstrained_size = parent_unconstrained_size.scale_by(scale);

            if scale <= 1. {
                // The parent size can be smaller than scriptminsize, e.g. if it
                // was specified explicitly. Don't scale in this case, but we
                // don't want to set it to scriptminsize either since that will
                // make it larger.
                if parent_size <= min {
                    (parent_size, new_unconstrained_size)
                } else {
                    (min.max(new_size), new_unconstrained_size)
                }
            } else {
                // If the new unconstrained size is larger than the min size,
                // this means we have escaped the grasp of scriptminsize and can
                // revert to using the unconstrained size.
                // However, if the new size is even larger (perhaps due to usage
                // of em units), use that instead.
                (
                    new_size.min(new_unconstrained_size.max(min)),
                    new_unconstrained_size,
                )
            }
        };
        let font = context.builder.mutate_font();
        font.mFont.size = NonNegative(new_size);
        font.mSize = NonNegative(new_size);
        font.mScriptUnconstrainedSize = NonNegative(new_unconstrained_size);
    }

    /// Seeds `context.builder.substitution_functions` with the inherited custom properties and the
    /// registered initial values, before custom-property declarations are cascaded into it.
    fn init_custom_properties(&mut self, context: &mut computed::Context) {
        let is_root_element = context.is_root_element();
        let initial_values = self.stylist.get_custom_property_initial_values();
        let inherited = if is_root_element {
            debug_assert!(context.inherited_custom_properties().is_empty());
            initial_values.inherited.clone()
        } else {
            context.inherited_custom_properties().inherited.clone()
        };
        let properties = ComputedCustomProperties {
            inherited,
            non_inherited: initial_values.non_inherited.clone(),
        };
        context.builder.substitution_functions =
            ComputedSubstitutionFunctions::new(Some(properties), None);
    }

    /// Resolves the custom properties and applies the prioritary properties in a single
    /// cycle-tracked walk: as a custom property depending on `em`/`lh`/the used color-scheme
    /// becomes resolvable, `substitute_all` applies the prioritary property it needs (via
    /// `ensure_prioritary_property`) so it computes against the right value. Any prioritary
    /// property not triggered that way is applied at the end.
    fn apply_custom_and_prioritary_properties(
        &mut self,
        context: &mut computed::Context,
        decls: &Declarations,
        shorthand_cache: &mut ShorthandsWithPropertyReferencesCache,
        attribute_tracker: &mut AttributeTracker,
    ) {
        if self.may_have_custom_property_cycles {
            let stylist = self.stylist;
            let seen = std::mem::take(&mut self.seen.custom);
            let references = std::mem::take(&mut self.references_from_non_custom_properties);
            substitute_all(
                &seen,
                &references,
                stylist,
                context,
                self,
                decls,
                shorthand_cache,
                attribute_tracker,
            );
        }
        // Apply any prioritary property that wasn't applied while resolving custom properties.
        if decls.has_prioritary_properties {
            for id in PrioritaryPropertyId::each() {
                self.ensure_prioritary_property(
                    context,
                    decls,
                    shorthand_cache,
                    attribute_tracker,
                    id,
                );
            }
        }
        self.finish_cascade_custom_properties(context);
    }

    /// Applies a prioritary property and the prioritary properties it depends on.
    fn ensure_prioritary_property(
        &mut self,
        context: &mut computed::Context,
        decls: &Declarations,
        cache: &mut ShorthandsWithPropertyReferencesCache,
        attribute_tracker: &mut AttributeTracker,
        id: PrioritaryPropertyId,
    ) {
        if self.ensured_prioritary.contains(id) {
            return;
        }
        self.ensured_prioritary.insert(id);
        let deps = id.dependencies();
        if !self.ensured_prioritary.contains_all(deps) {
            for dep in deps.iter() {
                self.ensure_prioritary_property(context, decls, cache, attribute_tracker, dep);
            }
        }
        self.apply_one_prioritary_property(context, decls, cache, id, attribute_tracker, None);
    }

    /// Cascade a given custom property declaration.
    fn cascade_custom_property(
        &mut self,
        context: &mut computed::Context,
        declaration: &'a CustomDeclaration,
        priority: CascadePriority,
    ) {
        let CustomDeclaration {
            ref name,
            ref value,
        } = *declaration;

        if let Some(&(reverted_priority, revert_kind)) = self.reverted.custom.get(name) {
            if !reverted_priority.allows_when_reverted(&priority, revert_kind) {
                return;
            }
        }

        if !(priority.flags() - context.included_cascade_flags).is_empty() {
            return;
        }

        let entry = match self.seen.custom.var.entry(name) {
            Entry::Occupied(entry) => {
                if *entry.get()
                    && let Some(candidates) = self.custom_property_candidates.get_mut(name)
                {
                    candidates.lower.push((value, priority));
                }
                return;
            },
            Entry::Vacant(v) => v,
        };

        let registration = context.custom_property_registration(self.stylist, name);
        let initial_values = self.stylist.get_custom_property_initial_values();
        if !Self::value_may_affect_style(context, name, registration, initial_values, value) {
            entry.insert(false);
            return;
        }

        let deferred = Self::custom_property_has_dependencies(context, registration, value);
        self.may_have_custom_property_cycles |= deferred;
        entry.insert(deferred);

        if deferred
            && let CustomDeclarationValue::Unparsed(value) = value
            && value.has_references()
        {
            let base_value = context
                .builder
                .substitution_functions
                .get_var(registration, name)
                .cloned();
            self.custom_property_candidates.insert(
                name,
                CustomPropertyCandidates {
                    base_value,
                    priority,
                    lower: SmallVec::new(),
                    next: 0,
                },
            );
        }

        if let Some(kind) = Self::apply_custom_property_value(
            self.stylist,
            context,
            name,
            registration,
            value,
            deferred,
        ) {
            self.seen.custom.var.remove(name);
            self.reverted.custom.insert(name.clone(), (priority, kind));
        }
    }

    fn custom_property_has_dependencies(
        context: &computed::Context,
        registration: &PropertyDescriptors,
        declaration: &CustomDeclarationValue,
    ) -> bool {
        let CustomDeclarationValue::Unparsed(value) = declaration else {
            return false;
        };
        value
            .references
            .flags
            .intersects(ReferenceFlags::CASCADE_DEPENDENCIES)
            || !find_non_custom_references(registration, value.references.flags, context.is_root_element())
                .is_empty()
    }

    fn apply_custom_property_value(
        stylist: &Stylist,
        context: &mut computed::Context,
        name: &Name,
        registration: &PropertyDescriptors,
        value: &CustomDeclarationValue,
        deferred: bool,
    ) -> Option<RevertKind> {
        match value {
            CustomDeclarationValue::Unparsed(unparsed_value) => {
                if !deferred {
                    // If the variable value has no references to other properties, perform
                    // substitution here instead of forcing a full traversal in `substitute_all`
                    // afterwards.
                    return substitute_references_if_needed_and_apply(
                        name,
                        SubstitutionFunctionKind::Var,
                        unparsed_value,
                        stylist,
                        context,
                        // We just checked there are no attr dependencies.
                        &mut AttributeTracker::new_dummy(),
                    );
                }
                let value = ComputedRegisteredValue::universal(Arc::clone(unparsed_value));
                context
                    .builder
                    .substitution_functions
                    .insert_var(registration, name, value);
            },
            CustomDeclarationValue::Parsed(parsed_value) => {
                let value = parsed_value.to_computed_value(context);
                context
                    .builder
                    .substitution_functions
                    .insert_var(registration, name, value);
            },
            CustomDeclarationValue::CSSWideKeyword(keyword) => match keyword.revert_kind() {
                Some(revert_kind) => return Some(revert_kind),
                None => match keyword {
                    CSSWideKeyword::Initial => {
                        // For non-inherited custom properties, 'initial' was handled in value_may_affect_style.
                        debug_assert!(registration.inherits(), "Should've been handled earlier");
                        remove_and_insert_initial_value(
                            name,
                            registration,
                            &mut context.builder.substitution_functions,
                        );
                    },
                    CSSWideKeyword::Inherit => {
                        // For inherited custom properties, 'inherit' was handled in value_may_affect_style.
                        debug_assert!(!registration.inherits(), "Should've been handled earlier");
                        context
                            .style()
                            .add_flags(ComputedValueFlags::INHERITS_RESET_STYLE);
                        let inherited_value = context
                            .inherited_custom_properties()
                            .non_inherited
                            .get(name)
                            .cloned();
                        if let Some(inherited_value) = inherited_value {
                            context.builder.substitution_functions.insert_var(
                                registration,
                                name,
                                inherited_value,
                            );
                        }
                    },
                    // handled in value_may_affect_style or in the revert_kind branch above.
                    CSSWideKeyword::Revert
                    | CSSWideKeyword::RevertLayer
                    | CSSWideKeyword::RevertRule
                    | CSSWideKeyword::Unset => unreachable!(),
                },
            },
        }
        None
    }

    /// Apply the next declaration allowed by the rollback, starting from the base value used
    /// before the cascade. If the replacement needs dependency traversal, return it to the caller.
    fn revert_custom_property(
        &mut self,
        context: &mut computed::Context,
        name: &Name,
        mut kind: RevertKind,
    ) -> Option<Arc<VariableValue>> {
        let registration = context.custom_property_registration(self.stylist, name);
        let initial_values = self.stylist.get_custom_property_initial_values();
        let map = &mut context.builder.substitution_functions;
        let candidates = self
            .custom_property_candidates
            .get_mut(name)
            .expect("substituted custom property must retain its cascade candidates");
        if let Some(base_value) = &candidates.base_value {
            map.insert_var(registration, name, base_value.clone());
        } else {
            map.remove_var(registration, name);
        }

        loop {
            let value = candidates.revert(kind)?;
            if !Self::value_may_affect_style(context, name, registration, initial_values, value) {
                return None;
            }
            let deferred = Self::custom_property_has_dependencies(context, registration, value);
            if let Some(revert_kind) = Self::apply_custom_property_value(
                self.stylist,
                context,
                name,
                registration,
                value,
                deferred,
            ) {
                kind = revert_kind;
                continue;
            }
            return match value {
                CustomDeclarationValue::Unparsed(value) if deferred => Some(value.clone()),
                _ => None,
            };
        }
    }

    /// Fast check to avoid calling maybe_note_non_custom_dependency in ~all cases.
    #[inline]
    pub fn might_have_non_custom_or_attr_dependency(
        id: LonghandId,
        decl: &PropertyDeclaration,
    ) -> bool {
        if let PropertyDeclaration::WithVariables(v) = decl {
            return matches!(id, LonghandId::LineHeight | LonghandId::FontSize)
                || v.value
                    .variable_value
                    .references
                    .flags
                    .intersects(ReferenceFlags::ATTR);
        }
        false
    }

    /// Note a non-custom property with variable reference that may in turn depend on that property.
    /// e.g. `font-size` depending on a custom property that may be a registered property using `em`.
    pub fn maybe_note_non_custom_dependency(
        &mut self,
        context: &mut computed::Context,
        id: LonghandId,
        decl: &'a PropertyDeclaration,
        attribute_tracker: &mut AttributeTracker,
    ) {
        debug_assert!(Self::might_have_non_custom_or_attr_dependency(id, decl));
        let PropertyDeclaration::WithVariables(v) = decl else {
            return;
        };
        let value = &v.value.variable_value;
        let refs = &value.references;

        if !refs
            .flags
            .intersects(ReferenceFlags::VAR | ReferenceFlags::ATTR | ReferenceFlags::INHERIT)
        {
            return;
        }

        // Attributes in non-custom properties may reference `var()` or `attr()` in their
        // values, which we need to track to support chained references and detect cycles.
        if refs.flags.intersects(ReferenceFlags::ATTR) {
            self.update_attributes_map(context, value, attribute_tracker);
        }

        // The non-custom node(s) this property feeds. We don't try to figure out here which
        // referenced custom properties can actually cycle back to it: instead we record the whole
        // declaration value, and let `substitute_all` traverse its references (following fallbacks
        // only when the primary is invalid). This way, references that only appear in an unused
        // fallback (e.g. `var(--exists, var(--font-size-em))`) don't create a spurious cycle, while
        // references in a used fallback (e.g. `var(--noexist, var(--font-size-em))`) do.
        //
        // With unit algebra in `calc()`, references aren't limited to `font-size`. For example,
        // `--foo: 100ex; font-weight: calc(var(--foo) / 1ex);`, or
        // `--foo: 1em; zoom: calc(var(--foo) * 30px / 2em);`
        let references = match id {
            LonghandId::FontSize => ReferenceFlags::FONT_UNITS,
            LonghandId::LineHeight => ReferenceFlags::LH_UNITS | ReferenceFlags::FONT_UNITS,
            LonghandId::ColorScheme => ReferenceFlags::COLOR_SCHEME,
            _ => return,
        };

        references.for_each_non_custom(context.is_root_element(), |idx| {
            self.references_from_non_custom_properties[idx]
                .get_or_insert_with(Vec::new)
                .push(v.value.clone());
        });
    }

    fn value_may_affect_style(
        context: &computed::Context,
        name: &Name,
        registration: &PropertyDescriptors,
        initial_values: &ComputedCustomProperties,
        value: &CustomDeclarationValue,
    ) -> bool {
        match *value {
            CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Inherit) => {
                // For inherited custom properties, explicit 'inherit' means we
                // can just use any existing value in the inherited
                // CustomPropertiesMap.
                if registration.inherits() {
                    return false;
                }
            },
            CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Initial) => {
                // For non-inherited custom properties, explicit 'initial' means
                // we can just use any initial value in the registration.
                if !registration.inherits() {
                    return false;
                }
            },
            CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Unset) => {
                // Explicit 'unset' means we can either just use any existing
                // value in the inherited CustomPropertiesMap or the initial
                // value in the registration.
                return false;
            },
            _ => {},
        }

        let existing_value = context
            .builder
            .substitution_functions
            .get_var(registration, name);
        let Some(existing_value) = existing_value else {
            if matches!(
                value,
                CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Initial)
            ) {
                debug_assert!(registration.inherits(), "Should've been handled earlier");
                // The initial value of a custom property without a
                // guaranteed-invalid initial value is the same as it
                // not existing in the map.
                if registration.initial_value.is_none() {
                    return false;
                }
            }
            return true;
        };
        match value {
            CustomDeclarationValue::Unparsed(value) => {
                // Don't bother overwriting an existing value with the same
                // specified value.
                if let Some(existing_value) = existing_value.as_universal() {
                    return existing_value != value;
                }
            },
            CustomDeclarationValue::Parsed(..) => {
                // If the value has dependencies, context might not yield the same
                // result as the eventual value.
            },
            CustomDeclarationValue::CSSWideKeyword(kw) => {
                match kw {
                    CSSWideKeyword::Inherit => {
                        debug_assert!(!registration.inherits(), "Should've been handled earlier");
                        // existing_value is the registered initial value.
                        // Don't bother adding it to self.custom_properties.non_inherited
                        // if the key is also absent from self.inherited.non_inherited.
                        if context
                            .inherited_custom_properties()
                            .non_inherited
                            .get(name)
                            .is_none()
                        {
                            return false;
                        }
                    },
                    CSSWideKeyword::Initial => {
                        debug_assert!(registration.inherits(), "Should've been handled earlier");
                        // Don't bother overwriting an existing value with the initial value
                        // specified in the registration.
                        if context.function_scope.is_none()
                            && let Some(initial_value) = initial_values.get(registration, name)
                        {
                            return existing_value != initial_value;
                        }
                    },
                    CSSWideKeyword::Unset => {
                        debug_assert!(false, "Should've been handled earlier");
                    },
                    CSSWideKeyword::Revert
                    | CSSWideKeyword::RevertLayer
                    | CSSWideKeyword::RevertRule => {},
                }
            },
        };

        true
    }

    /// For a given unparsed variable, update the attributes map with its attr references.
    pub fn update_attributes_map(
        &mut self,
        context: &mut computed::Context,
        value: &'a VariableValue,
        attribute_tracker: &mut AttributeTracker,
    ) {
        let refs = &value.references;
        if !refs.flags.intersects(ReferenceFlags::ATTR) {
            return;
        }
        self.may_have_custom_property_cycles = true;

        // Preparing an attribute value does not create a dependency edge.
        // Cycle traversal below still follows only fallbacks that are used.
        let mut refs_stack = SmallVec::<[&References; 5]>::new();
        refs_stack.push(refs);
        let mut has_dynamic_attr = false;
        while let Some(refs) = refs_stack.pop() {
            for next in &refs.refs {
                if let Some(ref fallback) = next.fallback {
                    refs_stack.push(&fallback.references);
                }
                if let Some(argument) = next.argument_value() {
                    has_dynamic_attr |= next.substitution_kind == SubstitutionFunctionKind::Attr;
                    refs_stack.push(&argument.references);
                    continue;
                }
                if let Some(arguments) = next.name.branch_arguments() {
                    refs_stack.extend(arguments.map(|arg| &arg.value.references));
                    continue;
                }
                let Some(name) = next.name.as_static_name() else {
                    continue;
                };
                if !next.is_attr_with_type() {
                    // Only type() can have nested references, so we don't need to eagerly look at
                    // others.
                    continue;
                }
                let key = next.attribute_data.cache_key(name);
                if !self.seen.custom.attr.insert(key.as_ref().clone()) {
                    continue;
                }
                if let Ok(v) = get_attr_value_for_cycle_resolution(
                    name,
                    &next.attribute_data,
                    &value.url_data,
                    attribute_tracker,
                ) {
                    context.builder.substitution_functions.insert_attr(&key, v);
                }
            }
        }
        if has_dynamic_attr {
            self.seen.custom.attr_values.push(value);
        }
    }

    /// Computes the map of applicable custom properties, saving the result into the computed
    /// context, and applies the prioritary properties interleaved with custom-property resolution.
    pub fn finish_cascade_custom_properties(&mut self, context: &mut computed::Context) {
        context
            .builder
            .substitution_functions
            .custom_properties
            .shrink_to_fit();

        // Some pages apply a lot of redundant custom properties, see e.g.
        // bug 1758974 comment 5. Try to detect the case where the values
        // haven't really changed, and save some memory by reusing the inherited
        // map in that case.
        let initial_values = self.stylist.get_custom_property_initial_values();
        let reuse_inherited = context.inherited_custom_properties().inherited
            == context
                .builder
                .substitution_functions
                .custom_properties
                .inherited;
        if reuse_inherited {
            let inherited = context.inherited_custom_properties().inherited.clone();
            context
                .builder
                .substitution_functions
                .custom_properties
                .inherited = inherited;
        }
        if initial_values.non_inherited
            == context
                .builder
                .substitution_functions
                .custom_properties
                .non_inherited
        {
            let non_inherited = initial_values.non_inherited.clone();
            context
                .builder
                .substitution_functions
                .custom_properties
                .non_inherited = non_inherited;
        }
    }
}

fn substitute_all(
    seen: &SeenSubstitutionFunctions,
    references_from_non_custom_properties: &NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
    stylist: &Stylist,
    computed_context: &mut computed::Context,
    cascade: &mut Cascade,
    decls: &Declarations,
    shorthand_cache: &mut ShorthandsWithPropertyReferencesCache,
    attr_tracker: &mut AttributeTracker,
) {
    // The cycle dependencies removal in this function is a variant
    // of Tarjan's algorithm. It is mostly based on the pseudo-code
    // listed in
    // https://en.wikipedia.org/w/index.php?
    // title=Tarjan%27s_strongly_connected_components_algorithm&oldid=801728495

    #[derive(Clone, Eq, PartialEq, Debug)]
    enum VarType {
        Attr(Name),
        Custom(Name),
        NonCustom(SingleNonCustomReference),
        Value(usize),
    }

    /// Struct recording necessary information for each variable.
    #[derive(Debug)]
    struct VarInfo {
        /// The name of the variable. It will be taken when the corresponding variable is popped
        /// from the stack, which serves as a mark for whether the variable is currently in the
        /// stack below.
        var: Option<VarType>,
        /// If the variable is in a dependency cycle, lowlink represents a smaller index which
        /// corresponds to a variable in the same strong connected component, which is known to be
        /// accessible from this variable. It is not necessarily the root, though.
        lowlink: usize,
    }

    #[derive(Debug, Default)]
    struct OrderIndexMap {
        /// The map from the custom property name to its order index.
        var: PrecomputedHashMap<Name, usize>,
        /// The map from the attribute name to its order index.
        attr: PrecomputedHashMap<Name, usize>,
    }

    impl OrderIndexMap {
        fn clear(&mut self) {
            self.var.clear();
            self.attr.clear();
        }
    }

    /// Context struct for traversing the variable graph, so that we can
    /// avoid referencing all the fields multiple times.
    struct Context<'a, 'b: 'a, 'c, 'd> {
        /// Number of variables visited. This is used as the order index
        /// when we visit a new unresolved variable.
        count: usize,
        /// The map from a substitution function name to its order index.
        index_map: OrderIndexMap,
        /// Mapping from a non-custom dependency to its order index.
        non_custom_index_map: NonCustomReferenceMap<usize>,
        /// Information of each variable indexed by the order index.
        var_info: SmallVec<[VarInfo; 5]>,
        /// The stack of order index of visited variables. It contains
        /// all unfinished strong connected components.
        stack: SmallVec<[usize; 5]>,
        /// The stylist is used to get registered properties, and to resolve the environment to
        /// substitute `env()` variables.
        stylist: &'a Stylist,
        /// The computed context is used to get inherited custom properties, compute registered
        /// custom properties, and apply prioritary properties.
        computed_context: &'a mut computed::Context<'b>,
        /// The cascade owns prioritary-property application; when a `NonCustom` node (or a
        /// color-scheme-dependent custom property) becomes resolvable, we apply the corresponding
        /// prioritary property directly through it.
        cascade: &'a mut Cascade<'c>,
        /// The declarations, needed to apply prioritary properties.
        decls: &'a Declarations<'d>,
        /// Shorthand cache, needed to apply prioritary properties.
        cache: &'a mut ShorthandsWithPropertyReferencesCache,
        /// Values with dynamic attribute names, including non-custom declarations.
        attr_values: &'a [&'a VariableValue],
    }

    impl<'a, 'b: 'a, 'c, 'd> Context<'a, 'b, 'c, 'd> {
        fn reset(&mut self) {
            self.count = 0;
            self.index_map.clear();
            self.non_custom_index_map = Default::default();
            self.var_info.clear();
            self.stack.clear();
        }

        fn map(&self) -> &ComputedSubstitutionFunctions {
            &self.computed_context.builder.substitution_functions
        }

        fn map_mut(&mut self) -> &mut ComputedSubstitutionFunctions {
            &mut self.computed_context.builder.substitution_functions
        }

        /// Marks a given `name` as being in a loop.
        fn handle_loop(&mut self, name: &VarType) {
            match name {
                VarType::Attr(name) => {
                    self.computed_context
                        .builder
                        .substitution_functions
                        .remove_attr(name);
                },
                VarType::Custom(name) => {
                    // This variable is in a loop. Resolve to invalid.
                    handle_invalid_at_computed_value_time(
                        name,
                        self.computed_context
                            .custom_property_registration(self.stylist, name),
                        self.computed_context,
                    );
                },
                VarType::NonCustom(non_custom) => {
                    self.computed_context
                        .builder
                        .invalid_non_custom_properties
                        .insert(non_custom.to_prioritary_id().to_longhand());
                },
                VarType::Value(_) => {},
            }
        }

        /// Applies a prioritary property (and its dependencies) while resolving custom properties.
        ///
        /// The in-progress map lives outside `computed_context` during traversal; we move it into
        /// `computed_context.builder.substitution_functions` so the prioritary declaration's `var()`
        /// references resolve against the custom properties resolved so far, then take it back out.
        fn apply_prioritary_property(
            &mut self,
            id: PrioritaryPropertyId,
            attr_tracker: &mut AttributeTracker,
        ) {
            self.cascade.ensure_prioritary_property(
                self.computed_context,
                self.decls,
                self.cache,
                attr_tracker,
                id,
            );
        }
    }

    /// Traverse the references in `root` (the value of a custom property or of a non-custom
    /// property feeding a `NonCustom` node), creating graph edges to the referenced substitution
    /// functions and updating `lowlink`/`self_ref` accordingly.
    ///
    /// We follow substitution fallbacks only when the primary substitution function is
    /// guaranteed-invalid (i.e. when the fallback is actually used). This matches the substitution
    /// order and the resolution of https://github.com/w3c/csswg-drafts/issues/11500: cycles (or
    /// dependencies) that only exist through an unused fallback don't count.
    ///
    /// Visit selected fallbacks in source order. Once the current value is cyclic, keep
    /// following direct references to detect overlapping cycles, and skip subsequent fallbacks.
    ///
    /// We need to bubble up non custom references from unregistered properties.
    fn visit_value_references<'a, 'b, 'c, 'd>(
        var: &VarType,
        root: &References,
        url_data: &UrlExtraData,
        index: usize,
        references_from_non_custom_properties: &NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
        context: &mut Context<'a, 'b, 'c, 'd>,
        lowlink: &mut usize,
        self_ref: &mut bool,
        attribute_tracker: &mut AttributeTracker,
        non_custom_references: &mut ReferenceFlags,
        mut in_cycle: bool,
    ) -> bool {
        // FIXME: Maybe avoid visiting the same var twice if not needed?
        let mut refs_stack = SmallVec::<[_; 5]>::new();
        refs_stack.push(root.refs.iter());
        *non_custom_references |= root.flags;
        while let Some(refs) = refs_stack.last_mut() {
            let Some(next) = refs.next() else {
                let _ = refs_stack.pop();
                continue;
            };
            let needs_fallback = 'primary: {
                if let custom_properties::SubstitutionFunctionName::Conditional(function) =
                    &next.name
                {
                    if !in_cycle {
                        in_cycle = visit_conditional_references(
                            function,
                            var,
                            index,
                            references_from_non_custom_properties,
                            context,
                            lowlink,
                            self_ref,
                            attribute_tracker,
                            non_custom_references,
                        );
                    }
                    break 'primary false;
                }
                let first_argument = match &next.name {
                    custom_properties::SubstitutionFunctionName::RandomItem(function) => {
                        Some(function.key())
                    },
                    _ => next.argument_value(),
                };
                if let Some(argument) = first_argument {
                    // The first argument is evaluated before looking up the name.
                    // Its dependencies belong to the current node, so they can cycle
                    // back through the referenced value.
                    let mut argument_references = ReferenceFlags::empty();
                    if visit_value_references(
                        var,
                        &argument.references,
                        &argument.url_data,
                        index,
                        references_from_non_custom_properties,
                        context,
                        lowlink,
                        self_ref,
                        attribute_tracker,
                        &mut argument_references,
                        in_cycle,
                    ) {
                        in_cycle = true;
                        break 'primary false;
                    }
                    *non_custom_references |= argument_references;
                    if matches!(
                        next.substitution_kind,
                        SubstitutionFunctionKind::Ident | SubstitutionFunctionKind::RandomItem
                    ) {
                        // ident() and random-item() evaluate math in their first argument even in
                        // untyped properties whose font-relative units would remain tokens.
                        argument_references.for_each_non_custom(
                            context.computed_context.is_root_element(),
                            |reference| {
                                in_cycle |= visit_link(
                                    VarType::NonCustom(reference),
                                    index,
                                    references_from_non_custom_properties,
                                    context,
                                    lowlink,
                                    self_ref,
                                    attribute_tracker,
                                );
                            },
                        );
                        if !in_cycle
                            && let custom_properties::SubstitutionFunctionName::RandomItem(function) =
                                &next.name
                            && let Ok((item, _)) = function.select(
                                context.map(),
                                context.stylist,
                                context.computed_context,
                                attribute_tracker,
                                &mut custom_properties::SubstitutionTraversal::default(),
                            )
                        {
                            *non_custom_references |= item.references.flags;
                            refs_stack.push(item.references.refs.iter());
                        }
                        break 'primary false;
                    }
                }
                if next.substitution_kind == SubstitutionFunctionKind::Function {
                    // Its arguments belong to this frame. Its body does not.
                    break 'primary false;
                }
                let (resolved, _) = next.resolve_argument(
                    context.map(),
                    context.stylist,
                    context.computed_context,
                    attribute_tracker,
                    &mut custom_properties::SubstitutionTraversal::default(),
                );
                let Some((resolved_name, attribute_data)) = resolved else {
                    break 'primary true;
                };
                if next.substitution_kind == SubstitutionFunctionKind::Env {
                    let device = context.stylist.device();
                    let present = device
                        .environment()
                        .get(&resolved_name, device, url_data)
                        .is_some();
                    break 'primary !present;
                }
                if next.substitution_kind == SubstitutionFunctionKind::Inherit {
                    // The lookup itself cannot create an edge to this element's properties.
                    let value = inherited_custom_property_value(
                        &resolved_name,
                        context.stylist,
                        context.computed_context,
                    );
                    if let Some(value) = value.and_then(|value| value.as_universal()) {
                        *non_custom_references |= value.references.flags;
                    }
                    break 'primary value.is_none();
                }

                let next_var = if next.substitution_kind == SubstitutionFunctionKind::Attr {
                    // A type()-less attr() within attr(... type()) can still have nested
                    // references.
                    let can_chain = attribute_data.is_typed() || matches!(var, VarType::Attr(..));
                    if !can_chain {
                        break 'primary !attribute_data
                            .untyped_value_is_valid(&resolved_name, attribute_tracker);
                    }
                    let key = attribute_data.cache_key(&resolved_name);
                    if context.map().get_attr(&key).is_none() {
                        if let Ok(val) = get_attr_value_for_cycle_resolution(
                            &resolved_name,
                            &attribute_data,
                            url_data,
                            attribute_tracker,
                        ) {
                            context.map_mut().insert_attr(&key, val);
                        }
                    }
                    VarType::Attr(key.into_owned())
                } else {
                    VarType::Custom(resolved_name.clone())
                };

                in_cycle |= visit_link(
                    next_var,
                    index,
                    references_from_non_custom_properties,
                    context,
                    lowlink,
                    self_ref,
                    attribute_tracker,
                );
                if in_cycle {
                    break 'primary false;
                }

                // Now that the primary reference has been resolved, classify it to
                // decide whether its fallback is used.
                let kind = next.substitution_kind;
                let resolved = match kind {
                    SubstitutionFunctionKind::Var => {
                        let registration = context
                            .computed_context
                            .custom_property_registration(context.stylist, &resolved_name);
                        context.map().get_var(registration, &resolved_name)
                    },
                    SubstitutionFunctionKind::Attr => context
                        .map()
                        .get_attr(&attribute_data.cache_key(&resolved_name)),
                    SubstitutionFunctionKind::Env
                    | SubstitutionFunctionKind::Inherit
                    | SubstitutionFunctionKind::Ident
                    | SubstitutionFunctionKind::If
                    | SubstitutionFunctionKind::RandomItem
                    | SubstitutionFunctionKind::Function => {
                        unreachable!("Handled above")
                    },
                };
                // The primary is guaranteed-invalid if it's absent from the map, or still
                // present but unresolved (i.e. part of a cycle currently being resolved).
                let mut primary_valid = false;
                if let Some(resolved) = resolved {
                    if let Some(v) = resolved.as_universal() {
                        primary_valid = !v.has_references();
                        *non_custom_references |= v.references.flags;
                    } else {
                        // Resolved and computed value, no other custom references left.
                        primary_valid = true;
                    }
                    if primary_valid && kind == SubstitutionFunctionKind::Attr {
                        // Existing attribute tokens can still fail their declared type.
                        // Such a failure activates the fallback and its cycle edges.
                        primary_valid = attribute_data
                            .value_matches_type(&resolved.to_variable_value().css, url_data);
                    }
                }

                !primary_valid
            };
            if !in_cycle
                && needs_fallback
                && let Some(ref fallback) = next.fallback
            {
                *non_custom_references |= fallback.references.flags;
                refs_stack.push(fallback.references.refs.iter());
            }
        }
        in_cycle
    }

    fn visit_conditional_references<'a, 'b, 'c, 'd>(
        function: &custom_properties::conditional::IfFunction,
        var: &VarType,
        index: usize,
        non_custom_references: &NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
        context: &mut Context<'a, 'b, 'c, 'd>,
        lowlink: &mut usize,
        self_ref: &mut bool,
        attribute_tracker: &mut AttributeTracker,
        value_non_custom_refs: &mut ReferenceFlags,
    ) -> bool {
        for branch in function.branches.iter() {
            let mut condition_refs = ReferenceFlags::empty();
            if visit_value_references(
                var,
                &branch.condition.value.references,
                &branch.condition.value.url_data,
                index,
                non_custom_references,
                context,
                lowlink,
                self_ref,
                attribute_tracker,
                &mut condition_refs,
                false,
            ) {
                return true;
            }
            let (condition, _) = function.resolve_condition(
                branch,
                context.map(),
                context.stylist,
                context.computed_context,
                attribute_tracker,
                &mut custom_properties::SubstitutionTraversal::default(),
            );
            let Some(condition) = condition else { continue };
            let mut in_cycle = false;
            let matches = condition.matches(&mut |test| {
                let IfTest::Style(query) = test else {
                    return function.evaluate_device_test(
                        test,
                        &branch.condition.value.url_data,
                        context.computed_context,
                    );
                };
                query.matches_features(&mut |feature| {
                    let mut inputs = condition_refs;
                    let resolved = feature.for_each_inline_property(|name| {
                        in_cycle |= visit_link(
                            VarType::Custom(name.clone()),
                            index,
                            non_custom_references,
                            context,
                            lowlink,
                            self_ref,
                            attribute_tracker,
                        );
                        let registration = context
                            .computed_context
                            .custom_property_registration(context.stylist, name);
                        if let Some(value) = context
                            .map()
                            .get_var(registration, name)
                            .and_then(|v| v.as_universal())
                        {
                            inputs |= value.references.flags;
                        }
                        !in_cycle
                    });
                    if !resolved {
                        return KleeneValue::False;
                    }
                    if feature.computes_inline_values(context.computed_context, context.stylist) {
                        inputs.for_each_non_custom(
                            context.computed_context.is_root_element(),
                            |r| {
                                in_cycle |= visit_link(
                                    VarType::NonCustom(r),
                                    index,
                                    non_custom_references,
                                    context,
                                    lowlink,
                                    self_ref,
                                    attribute_tracker,
                                );
                            },
                        );
                    }
                    feature.matches_inline(
                        context.computed_context,
                        context.map(),
                        context.stylist,
                        attribute_tracker,
                        &mut false,
                    )
                })
            });
            if in_cycle {
                return true;
            }
            if matches == KleeneValue::True {
                let result = &branch.result.value;
                return visit_value_references(
                    var,
                    &result.references,
                    &result.url_data,
                    index,
                    non_custom_references,
                    context,
                    lowlink,
                    self_ref,
                    attribute_tracker,
                    value_non_custom_refs,
                    false,
                );
            }
        }
        false
    }

    /// Traverse a single dependency `var` of the variable at order index `index`, updating its
    /// `lowlink`/`self_ref` from the result.
    fn visit_link<'a, 'b, 'c, 'd>(
        var: VarType,
        index: usize,
        non_custom_references: &NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
        context: &mut Context<'a, 'b, 'c, 'd>,
        lowlink: &mut usize,
        self_ref: &mut bool,
        attr_tracker: &mut AttributeTracker,
    ) -> bool {
        let next_index = match traverse(var, non_custom_references, context, attr_tracker) {
            Some(index) => index,
            // There is nothing to do if the next variable has been
            // fully resolved at this point.
            None => return false,
        };
        let next_info = &context.var_info[next_index];
        if next_index > index {
            // The next variable has a larger index than us, so it
            // must be inserted in the recursive call above. We want
            // to get its lowlink.
            *lowlink = cmp::min(*lowlink, next_info.lowlink);
            return next_info.lowlink <= index;
        } else if next_index == index {
            *self_ref = true;
            return true;
        } else if next_info.var.is_some() {
            // The next variable has a smaller order index and it is
            // in the stack, so we are at the same component.
            *lowlink = cmp::min(*lowlink, next_index);
            return true;
        }
        false
    }

    /// This function combines the traversal for cycle removal and value
    /// substitution. It returns either a signal None if this variable
    /// has been fully resolved (to either having no reference or being
    /// marked invalid), or the order index for the given name.
    ///
    /// When it returns, the variable corresponds to the name would be
    /// in one of the following states:
    /// * It is still in context.stack, which means it is part of an
    ///   potentially incomplete dependency circle.
    /// * It has been removed from the map.  It can be either that the
    ///   substitution failed, or it is inside a dependency circle.
    ///   When this function removes a variable from the map because
    ///   of dependency circle, it would put all variables in the same
    ///   strong connected component to the set together.
    /// * It doesn't have any reference, because either this variable
    ///   doesn't have reference at all in specified value, or it has
    ///   been completely resolved.
    /// * There is no such variable at all.
    fn traverse<'a, 'b, 'c, 'd>(
        var: VarType,
        references_from_non_custom_properties: &NonCustomReferenceMap<Vec<Arc<UnparsedValue>>>,
        context: &mut Context<'a, 'b, 'c, 'd>,
        attribute_tracker: &mut AttributeTracker,
    ) -> Option<usize> {
        // Some shortcut checks.
        // The non-custom (font/line-height/color-scheme) dependencies of this value, carried out
        // of the match so we can create the corresponding nodes once we've pushed this variable.
        let mut value_non_custom_refs = ReferenceFlags::empty();
        let mut registered = false;
        let value = match var {
            VarType::Custom(ref name) | VarType::Attr(ref name) => {
                let map = &context.computed_context.builder.substitution_functions;
                let (registration, value, kind) = if matches!(var, VarType::Custom(..)) {
                    let registration = context
                        .computed_context
                        .custom_property_registration(context.stylist, name);
                    let value = map.get_var(registration, name)?;
                    if context
                        .computed_context
                        .function_scope
                        .as_ref()
                        .is_some_and(|scope| scope.awaits_caller_binding(name, registration, value))
                    {
                        return None;
                    }
                    (
                        registration,
                        value.as_universal()?,
                        SubstitutionFunctionKind::Var,
                    )
                } else {
                    // `attr()` is always treated as unregistered.
                    (
                        PropertyDescriptors::unregistered(),
                        map.get_attr(name)?.as_universal()?,
                        SubstitutionFunctionKind::Attr,
                    )
                };
                let is_root = context.computed_context.is_root_element();
                value_non_custom_refs =
                    find_non_custom_references(registration, value.references.flags, is_root);
                registered = !registration.is_universal();
                let has_dependency = value
                    .references
                    .flags
                    .intersects(ReferenceFlags::CASCADE_DEPENDENCIES)
                    || !value_non_custom_refs.is_empty();
                // Nothing to resolve.
                if !has_dependency {
                    debug_assert!(
                        !value.references.flags.intersects(ReferenceFlags::ENV),
                        "Should've been handled earlier"
                    );
                    if kind == SubstitutionFunctionKind::Attr || registered {
                        // We might still need to compute the value if this is not an universal
                        // registration but we thought it had a dependency during the cascade and it
                        // turned out not to. Note that if this was already computed we would've
                        // bailed out in the as_universal() check.
                        let value = value.clone();
                        let revert = substitute_references_if_needed_and_apply(
                            name,
                            kind,
                            &value,
                            context.stylist,
                            context.computed_context,
                            attribute_tracker,
                        );
                        debug_assert!(revert.is_none());
                    }
                    return None;
                }

                // Has this variable been visited?
                let index_map = if kind == SubstitutionFunctionKind::Var {
                    &mut context.index_map.var
                } else {
                    &mut context.index_map.attr
                };
                match index_map.entry(name.clone()) {
                    Entry::Occupied(entry) => {
                        return Some(*entry.get());
                    },
                    Entry::Vacant(entry) => {
                        entry.insert(context.count);
                    },
                }
                // Hold a strong reference to the value so that we don't
                // need to keep reference to context.map.
                Some(value.clone())
            },
            VarType::NonCustom(ref non_custom) => {
                let entry = &mut context.non_custom_index_map[*non_custom];
                if let Some(v) = entry {
                    return Some(*v);
                }
                *entry = Some(context.count);
                None
            },
            VarType::Value(index) => Some(Arc::new(context.attr_values[index].clone())),
        };

        // Add new entry to the information table.
        let index = context.count;
        context.count += 1;
        debug_assert_eq!(index, context.var_info.len());
        context.var_info.push(VarInfo {
            var: Some(var.clone()),
            lowlink: index,
        });
        context.stack.push(index);

        let mut self_ref = false;
        let mut lowlink = index;
        if let Some(mut value) = value {
            debug_assert!(
                matches!(
                    var,
                    VarType::Custom(_) | VarType::Attr(_) | VarType::Value(_)
                ),
                "Non-custom property has references?"
            );

            loop {
                let value_is_in_cycle = visit_value_references(
                    &var,
                    &value.references,
                    &value.url_data,
                    index,
                    references_from_non_custom_properties,
                    context,
                    &mut lowlink,
                    &mut self_ref,
                    attribute_tracker,
                    &mut value_non_custom_refs,
                    /* in_cycle */ false,
                );

                // A registered value can also depend on font-size, line-height, or color-scheme.
                let is_root = context.computed_context.is_root_element();
                if !value_is_in_cycle && registered && !value_non_custom_refs.is_empty() {
                    value_non_custom_refs.for_each_non_custom(is_root, |r| {
                        let _ = visit_link(
                            VarType::NonCustom(r),
                            index,
                            references_from_non_custom_properties,
                            context,
                            &mut lowlink,
                            &mut self_ref,
                            attribute_tracker,
                        );
                    });
                }

                if self_ref || lowlink != index || context.stack.last() != Some(&index) {
                    break;
                }
                let (name, kind) = match &var {
                    VarType::Custom(name) => (name, SubstitutionFunctionKind::Var),
                    VarType::Attr(name) => (name, SubstitutionFunctionKind::Attr),
                    _ => break,
                };
                let previous_scope = context.computed_context.scope;
                if kind == SubstitutionFunctionKind::Var
                    && value.references.flags.contains(ReferenceFlags::FUNCTION)
                    && let Some(candidate) = context.cascade.custom_property_candidates.get(name)
                {
                    context.computed_context.scope = candidate.priority.cascade_level();
                }
                let track_function_dependencies = kind == SubstitutionFunctionKind::Var
                    && value.references.flags.contains(ReferenceFlags::FUNCTION)
                    && context.computed_context.function_scope.is_none();
                let revert_kind = loop {
                    if track_function_dependencies {
                        context.computed_context.function_dependency_probe =
                            Some(computed::FunctionDependencyProbe {
                                property: name.clone(),
                                resolved: context.cascade.ensured_prioritary,
                                is_root,
                                pending: RefCell::new(None),
                            });
                    }
                    let revert = substitute_references_if_needed_and_apply(
                        name,
                        kind,
                        &value,
                        context.stylist,
                        context.computed_context,
                        attribute_tracker,
                    );
                    let pending = context
                        .computed_context
                        .function_dependency_probe
                        .take()
                        .and_then(|probe| probe.pending.into_inner());
                    let Some(pending) = pending else {
                        break revert;
                    };
                    context.computed_context.scope = previous_scope;
                    let dependency = match pending {
                        computed::FunctionDependency::Binding(name) => VarType::Custom(name),
                        computed::FunctionDependency::NonCustom(reference) => {
                            VarType::NonCustom(reference)
                        },
                    };
                    if visit_link(
                        dependency,
                        index,
                        references_from_non_custom_properties,
                        context,
                        &mut lowlink,
                        &mut self_ref,
                        attribute_tracker,
                    ) {
                        break None;
                    }
                    if let Some(candidate) = context.cascade.custom_property_candidates.get(name) {
                        context.computed_context.scope = candidate.priority.cascade_level();
                    }
                };
                context.computed_context.scope = previous_scope;
                let Some(revert_kind) = revert_kind else {
                    break;
                };
                // Keep this node active while resolving the exposed declaration. Its references
                // can still introduce a cycle with this property or one of its dependents.
                let Some(replacement) = context.cascade.revert_custom_property(
                    context.computed_context,
                    name,
                    revert_kind,
                ) else {
                    break;
                };
                value = replacement;
                value_non_custom_refs = find_non_custom_references(
                    context
                        .computed_context
                        .custom_property_registration(context.stylist, name),
                    value.references.flags,
                    is_root,
                );
            }
        } else if let VarType::NonCustom(non_custom) = var {
            // line-height's resolution depends on font-size's, so its node has a graph edge to the
            // font-size node. This is needed for cycle detection (not just application order, which
            // `prioritary_property_dependencies(LineHeight)` handles): it puts the line-height node
            // in the same strongly-connected component as a font-size<->custom cycle, so the node
            // doesn't apply line-height (and, transitively, font-size) before that cycle is
            // removed.
            //
            // TODO(emilio): I think the right fix for this is
            // s/SingleNonCustomReference/PrioritaryPropertyId in VarType::NonCustom.
            if non_custom == SingleNonCustomReference::LhUnits {
                let _ = visit_link(
                    VarType::NonCustom(SingleNonCustomReference::FontUnits),
                    index,
                    references_from_non_custom_properties,
                    context,
                    &mut lowlink,
                    &mut self_ref,
                    attribute_tracker,
                );
            }
            let entry = &references_from_non_custom_properties[non_custom];
            if let Some(values) = entry.as_ref() {
                for value in values {
                    // Traverse the non-custom property's declaration value(s), creating edges to
                    // the custom properties they reference (directly or through a used fallback)
                    // that might cycle back to this node. Note we traverse unregistered/universal
                    // references too: while their own font-relative units are textual (resolved
                    // against the parent, see `find_non_custom_references`), they may chain to a
                    // registered property that does cycle back.
                    let value = &value.variable_value;
                    if visit_value_references(
                        &var,
                        &value.references,
                        &value.url_data,
                        index,
                        references_from_non_custom_properties,
                        context,
                        &mut lowlink,
                        &mut self_ref,
                        attribute_tracker,
                        &mut Default::default(),
                        /* in_cycle */ false,
                    ) {
                        break;
                    }
                }
            }
        }

        context.var_info[index].lowlink = lowlink;
        if lowlink != index {
            // This variable is in a loop, but it is not the root of this strong connected
            // component. We simply return for now, and the root would remove it from the map.
            //
            // This cannot be removed from the map here, because otherwise the shortcut check at the
            // beginning of this function would return the wrong value.
            return Some(index);
        }

        // This is the root of a strong-connected component.
        let mut in_loop = self_ref;
        loop {
            let var_index = context
                .stack
                .pop()
                .expect("The current variable should still be in stack");
            let var_info = &mut context.var_info[var_index];
            // We should never visit the variable again, so it's safe to take the name away.
            let var_name = var_info
                .var
                .take()
                .expect("Variable should not be popped from stack twice");
            if var_index != index {
                // Anything here is in a loop which can traverse to the node we are handling, so
                // it's invalid at computed-value time.
                in_loop = true;
            }
            if in_loop {
                context.handle_loop(&var_name);
            }
            if var_index == index {
                debug_assert_eq!(var_name, var);
                break;
            }
        }

        if in_loop {
            return None;
        }

        if let VarType::NonCustom(non_custom) = var {
            context.apply_prioritary_property(non_custom.to_prioritary_id(), attribute_tracker);
        }
        // All resolved, so return the signal value.
        None
    }

    let mut context = Context {
        count: 0,
        index_map: OrderIndexMap::default(),
        non_custom_index_map: NonCustomReferenceMap::default(),
        stack: SmallVec::new(),
        var_info: SmallVec::new(),
        stylist,
        computed_context: &mut *computed_context,
        cascade: &mut *cascade,
        decls,
        cache: &mut *shorthand_cache,
        attr_values: &seen.attr_values,
    };
    let mut first = true;
    let mut run_one = |var: VarType| {
        if !first {
            context.reset();
        }
        first = false;
        traverse(
            var,
            references_from_non_custom_properties,
            &mut context,
            attr_tracker,
        );
    };
    // Note that `seen` doesn't contain names inherited from our parent, but
    // those can't have variable references (since we inherit the computed
    // variables) so we don't want to spend cycles traversing them anyway.
    for (var, has_refs) in &seen.var {
        if !has_refs {
            continue;
        }
        run_one(VarType::Custom((*var).clone()));
    }
    // Traverse potentially untraversed chained references from `attr(type())` in non-custom
    // properties.
    for attr in &seen.attr {
        run_one(VarType::Attr(attr.clone()));
    }
    for index in 0..seen.attr_values.len() {
        run_one(VarType::Value(index));
    }
}
