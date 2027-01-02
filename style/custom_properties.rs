/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Support for [custom properties for cascading variables][custom].
//!
//! [custom]: https://drafts.csswg.org/css-variables/

use crate::applicable_declarations::RevertKind;
use crate::computed_value_flags::ComputedValueFlags;
use crate::custom_properties_map::{CustomPropertiesMap, OwnMap};
use crate::device::Device;
use crate::dom::AttributeTracker;
use crate::parser::{ParserContext, RandomProperty, RandomScope};
use crate::properties::{CSSWideKeyword, PrioritaryPropertyId, PropertyDeclarationId};
use crate::properties_and_values::{
    rule::Descriptors as PropertyDescriptors,
    syntax::{ComponentName, Descriptor as SyntaxDescriptor, data_type::DataType},
    value::{
        AllowComputationallyDependent, ComputedValue as ComputedRegisteredValue,
        SpecifiedIdentFunction, SpecifiedValue as SpecifiedRegisteredValue,
    },
};
use crate::stylesheets::container_rule::AttrReferenceSet;
use crate::stylesheets::UrlExtraData;
use crate::stylesheets::{CssRuleType, Origin};
use crate::stylist::Stylist;
use crate::typed_om::{
    ToTyped, TypedValue, UnparsedSegment, UnparsedValue, VariableReferenceValue,
};
use crate::values::computed;
use crate::values::generics::calc::SortKey as AttrUnit;
use crate::values::specified::{NoCalcLength, ParsedNamespace};
use crate::{Atom, LocalName, Namespace, Prefix, derives::*};
use cssparser::{
    CowRcStr, Delimiter, Delimiters, Parser, SourcePosition, Token, TokenSerializationType,
};
use rustc_hash::FxHashMap;
use selectors::matching::QuirksMode;
use selectors::parser::SelectorParseErrorKind;
use servo_arc::Arc;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::fmt::{self, Write};
use std::num;
use std::ops::{Index, IndexMut};
use style_traits::{CssString, CssWriter, ParseError, ParsingMode, StyleParseErrorKind, ToCss};
use thin_vec::ThinVec;

pub(crate) mod conditional;
pub(crate) mod mixins;
mod random_item;

use self::conditional::{BranchArgument, IfFunction};
use self::random_item::RandomItem;

/// The environment from which to get `env` function values.
///
/// TODO(emilio): If this becomes a bit more complex we should probably move it
/// to the `media_queries` module, or something.
#[derive(Debug, MallocSizeOf)]
pub struct CssEnvironment;

type EnvironmentEvaluator = fn(device: &Device, url_data: &UrlExtraData) -> VariableValue;

struct EnvironmentVariable {
    name: Atom,
    evaluator: EnvironmentEvaluator,
}

macro_rules! make_variable {
    ($name:expr, $evaluator:expr) => {{
        EnvironmentVariable {
            name: $name,
            evaluator: $evaluator,
        }
    }};
}

fn get_safearea_inset_top(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(device.safe_area_insets().top, url_data)
}

fn get_safearea_inset_bottom(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(device.safe_area_insets().bottom, url_data)
}

fn get_safearea_inset_left(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(device.safe_area_insets().left, url_data)
}

fn get_safearea_inset_right(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(device.safe_area_insets().right, url_data)
}

#[cfg(feature = "gecko")]
fn get_content_preferred_color_scheme(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    use crate::queries::values::PrefersColorScheme;
    let prefers_color_scheme = unsafe {
        crate::gecko_bindings::bindings::Gecko_MediaFeatures_PrefersColorScheme(
            device.document(),
            /* use_content = */ true,
        )
    };
    VariableValue::ident(
        match prefers_color_scheme {
            PrefersColorScheme::Light => "light",
            PrefersColorScheme::Dark => "dark",
        },
        url_data,
    )
}

#[cfg(feature = "servo")]
fn get_content_preferred_color_scheme(_device: &Device, url_data: &UrlExtraData) -> VariableValue {
    // TODO: Add an implementation for Servo.
    VariableValue::ident("light", url_data)
}

fn get_scrollbar_inline_size(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(device.scrollbar_inline_size().px(), url_data)
}

fn get_hairline(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    VariableValue::pixels(
        app_units::Au(device.app_units_per_device_pixel()).to_f32_px(),
        url_data,
    )
}

static ENVIRONMENT_VARIABLES: [EnvironmentVariable; 4] = [
    make_variable!(atom!("safe-area-inset-top"), get_safearea_inset_top),
    make_variable!(atom!("safe-area-inset-bottom"), get_safearea_inset_bottom),
    make_variable!(atom!("safe-area-inset-left"), get_safearea_inset_left),
    make_variable!(atom!("safe-area-inset-right"), get_safearea_inset_right),
];

#[cfg(feature = "gecko")]
macro_rules! lnf_int {
    ($id:ident) => {
        unsafe {
            crate::gecko_bindings::bindings::Gecko_GetLookAndFeelInt(
                crate::gecko_bindings::bindings::LookAndFeel_IntID::$id as i32,
            )
        }
    };
}

#[cfg(feature = "servo")]
macro_rules! lnf_int {
    ($id:ident) => {
        // TODO: Add an implementation for Servo.
        0
    };
}

macro_rules! lnf_int_variable {
    ($atom:expr, $id:ident, $ctor:ident) => {{
        fn __eval(_: &Device, url_data: &UrlExtraData) -> VariableValue {
            VariableValue::$ctor(lnf_int!($id), url_data)
        }
        make_variable!($atom, __eval)
    }};
}

fn eval_gtk_csd_titlebar_radius(device: &Device, url_data: &UrlExtraData) -> VariableValue {
    let int_pixels = lnf_int!(TitlebarRadius);
    let unzoomed_scale =
        device.device_pixel_ratio_ignoring_full_zoom().get() / device.device_pixel_ratio().get();
    VariableValue::pixels(int_pixels as f32 * unzoomed_scale, url_data)
}

static CHROME_ENVIRONMENT_VARIABLES: [EnvironmentVariable; 9] = [
    make_variable!(
        atom!("-moz-gtk-csd-titlebar-radius"),
        eval_gtk_csd_titlebar_radius
    ),
    lnf_int_variable!(
        atom!("-moz-gtk-csd-tooltip-radius"),
        TooltipRadius,
        int_pixels
    ),
    lnf_int_variable!(
        atom!("-moz-gtk-csd-close-button-position"),
        GTKCSDCloseButtonPosition,
        integer
    ),
    lnf_int_variable!(
        atom!("-moz-gtk-csd-minimize-button-position"),
        GTKCSDMinimizeButtonPosition,
        integer
    ),
    lnf_int_variable!(
        atom!("-moz-gtk-csd-maximize-button-position"),
        GTKCSDMaximizeButtonPosition,
        integer
    ),
    lnf_int_variable!(
        atom!("-moz-overlay-scrollbar-fade-duration"),
        ScrollbarFadeDuration,
        int_ms
    ),
    make_variable!(
        atom!("-moz-content-preferred-color-scheme"),
        get_content_preferred_color_scheme
    ),
    make_variable!(atom!("scrollbar-inline-size"), get_scrollbar_inline_size),
    make_variable!(atom!("hairline"), get_hairline),
];

impl CssEnvironment {
    /// Get an env() variable, either custom or not.
    #[inline]
    pub fn get(
        &self,
        name: &Atom,
        device: &Device,
        url_data: &UrlExtraData,
    ) -> Option<VariableValue> {
        #[cfg(feature = "servo")]
        if AsRef::<str>::as_ref(name) == "preferred-text-scale" {
            return device.preferred_text_scale().map(|scale| {
                VariableValue::from_token(
                    Token::Number {
                        has_sign: false,
                        value: scale,
                        int_value: None,
                    },
                    url_data,
                )
            });
        }
        #[cfg(feature = "gecko")]
        let is_link_parameter = name.as_slice().starts_with(&[b'-' as u16, b'-' as u16]);
        #[cfg(feature = "servo")]
        let is_link_parameter = name.starts_with("--");
        if is_link_parameter {
            let param = device
                .link_parameters()?
                .0
                .iter()
                .find(|p| p.name.0 == *name)?;
            let crate::values::specified::param::LinkParamValueOrNone::Specified(value) =
                &param.value
            else {
                return None;
            };
            let mut parser = cssparser::Parser::new(value.as_ref());
            // need to carry around full variable value https://bugzilla.mozilla.org/show_bug.cgi?id=2028998
            return VariableValue::parse(&mut parser, None, url_data).ok();
        }

        if let Some(var) = ENVIRONMENT_VARIABLES.iter().find(|var| var.name == *name) {
            return Some((var.evaluator)(device, url_data));
        }
        if !url_data.chrome_rules_enabled() {
            return None;
        }
        let var = CHROME_ENVIRONMENT_VARIABLES
            .iter()
            .find(|var| var.name == *name)?;
        Some((var.evaluator)(device, url_data))
    }
}

/// A custom property name is just an `Atom`.
///
/// Note that this does not include the `--` prefix
pub type Name = Atom;

impl LocalName {
    #[cfg(feature = "gecko")]
    fn with_name<R>(name: &Name, callback: impl FnOnce(&Self) -> R) -> R {
        callback(Self::cast(name))
    }

    #[cfg(feature = "servo")]
    fn with_name<'a, R>(name: &'a Name, callback: impl FnOnce(&Self) -> R) -> R {
        callback(&name.as_str().into())
    }
}

impl From<Name> for LocalName {
    #[cfg(feature = "gecko")]
    fn from(name: Name) -> Self {
        Self::new(name)
    }

    #[cfg(feature = "servo")]
    fn from(name: Name) -> Self {
        name.as_str().into()
    }
}

/// Parse a custom property name.
///
/// <https://drafts.csswg.org/css-variables/#typedef-custom-property-name>
pub fn parse_name(s: &str) -> Result<&str, ()> {
    if s.starts_with("--") && s.len() > 2 {
        Ok(&s[2..])
    } else {
        Err(())
    }
}

fn custom_property_name_from_ident(ident: &str) -> Option<Name> {
    parse_name(ident).ok().map(Atom::from)
}

fn ident_function_parser_context(url_data: &UrlExtraData) -> ParserContext<'_> {
    ParserContext::new(
        Origin::Author,
        url_data,
        Some(CssRuleType::Style),
        ParsingMode::DEFAULT,
        QuirksMode::NoQuirks,
        Default::default(),
        None,
        None,
        Default::default(),
    )
}

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) enum SubstitutionFunctionName {
    Static(Name),
    DynamicIdent(SpecifiedIdentFunction),
    Unparsed(Box<UnparsedSubstitutionArgument>),
    Function(Atom, Box<UnparsedSubstitutionArgument>),
    Conditional(Box<IfFunction>),
    RandomItem(Box<RandomItem>),
    Invalid,
}

/// The first argument is substituted before parsing its name and, for attr(), its type.
/// Keep it separate from the fallback so a substituted comma cannot split it.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct UnparsedSubstitutionArgument {
    value: VariableValue,
    namespaces: Option<ThinVec<(Prefix, Namespace)>>,
    // The start of the argument inside the function's original, serialized text.
    offset: usize,
}

impl SubstitutionFunctionName {
    fn parse_custom_property(
        input: &mut Parser,
        url_data: &UrlExtraData,
    ) -> Result<Self, ParseError> {
        if let Ok(name) = input.try_parse(|input| input.expect_ident_cloned()) {
            return match custom_property_name_from_ident(&name) {
                Some(name) => Ok(Self::Static(name)),
                None => Err(cssparser::ParseError::custom(
                    SelectorParseErrorKind::UnexpectedIdent,
                )),
            };
        }

        input.expect_function_matching("ident")?;
        let context = ident_function_parser_context(url_data);
        Ok(Self::DynamicIdent(SpecifiedIdentFunction::parse(
            &context, input,
        )?))
    }

    pub(crate) fn as_static_name(&self) -> Option<&Name> {
        match *self {
            Self::Static(ref name) => Some(name),
            _ => None,
        }
    }

    fn computed_name(&self, context: &computed::Context) -> Option<Name> {
        match *self {
            Self::Static(ref name) => Some(name.clone()),
            Self::DynamicIdent(ref function) => {
                let ident = function.to_computed_ident(context);
                custom_property_name_from_ident(ident.0.as_ref())
            },
            Self::Unparsed(_)
            | Self::Function(..)
            | Self::Conditional(_)
            | Self::RandomItem(_)
            | Self::Invalid => None,
        }
    }

    fn has_font_relative_length(&self) -> bool {
        matches!(*self, Self::DynamicIdent(ref function) if function.has_font_relative_length())
    }

    fn to_css_string_for_reification(&self) -> Result<String, ()> {
        match *self {
            Self::Static(ref name) => Ok(format!("--{}", name)),
            Self::DynamicIdent(ref function) => Ok(function.to_css_string()),
            Self::Unparsed(ref argument) => Parser::new(&argument.value.css)
                .parse_entirely(|input| {
                    Self::parse_custom_property(input, &argument.value.url_data)
                })
                .map_err(|_| ())?
                .to_css_string_for_reification(),
            Self::Function(..) | Self::Conditional(_) | Self::RandomItem(_) | Self::Invalid => {
                Err(())
            },
        }
    }

    // Parsing, invalidation and Typed OM need every branch in source order.
    // Cycle detection and substitution only evaluate the selected branch.
    pub(crate) fn branch_arguments(&self) -> Option<impl Iterator<Item = &BranchArgument>> {
        match self {
            Self::Conditional(function) => Some(itertools::Either::Left(function.arguments())),
            Self::RandomItem(function) => Some(itertools::Either::Right(function.arguments.iter())),
            _ => None,
        }
    }

    fn argument_value(&self) -> Option<&VariableValue> {
        match self {
            Self::Unparsed(argument) | Self::Function(_, argument) => Some(&argument.value),
            _ => None,
        }
    }
}

/// A value for a custom property is just a set of tokens.
///
/// We preserve the original CSS for serialization, and also the variable
/// references to other custom property names.
#[derive(Clone, Debug, MallocSizeOf, ToShmem)]
pub struct VariableValue {
    /// The raw CSS string.
    pub css: String,

    /// The url data of the stylesheet where this value came from.
    pub url_data: UrlExtraData,

    first_token_type: TokenSerializationType,
    last_token_type: TokenSerializationType,

    /// Substitution function or non-custom property (e.g. through `em`) references.
    pub references: References,

    /// Was this variable value attr tainted before. Used to keep attr tainting
    /// information when uncomputing a style that needs to be put back into the
    /// cascade.
    pub explicitly_attr_tainted: bool,
}

trivial_to_computed_value!(VariableValue);

/// Given a potentially registered variable value turn it into a computed custom property value.
pub(crate) fn compute_variable_value(
    value: &Arc<VariableValue>,
    registration: &PropertyDescriptors,
    computed_context: &computed::Context,
) -> Option<ComputedRegisteredValue> {
    if registration.is_universal() {
        return Some(ComputedRegisteredValue::universal(Arc::clone(value)));
    }
    compute_value(
        None,
        &value.css,
        &value.url_data,
        registration,
        computed_context,
        AttrTaint::default(),
    )
    .ok()
}

// Committing an animation or setting a literal can change whether the value
// may be used in a URL even when its serialized text stays the same.
impl PartialEq for VariableValue {
    fn eq(&self, other: &Self) -> bool {
        self.css == other.css && self.explicitly_attr_tainted == other.explicitly_attr_tainted
    }
}

impl Eq for VariableValue {}

impl ToCss for SpecifiedValue {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        dest.write_str(&self.css)
    }
}

impl ToTyped for SpecifiedValue {
    fn to_typed(&self, dest: &mut dyn crate::typed_om::TypedValueSink) -> Result<(), ()> {
        let unparsed_value = reify_variable_value(self)?;
        dest.push(TypedValue::Unparsed(unparsed_value));
        Ok(())
    }
}

fn reify_variable_value(value: &VariableValue) -> Result<UnparsedValue, ()> {
    reify_variable_value_range(&value.css, &value.references, 0, 0, value.css.len())
}

fn reify_variable_value_range(
    css: &str,
    references: &References,
    offset: usize,
    start: usize,
    end: usize,
) -> Result<UnparsedValue, ()> {
    let mut values = ThinVec::new();
    let mut cur_pos = start;
    reify_variable_references(css, references, offset, &mut cur_pos, &mut values)?;
    if cur_pos < end {
        values.push(UnparsedSegment::String(CssString::from(&css[cur_pos..end])));
    }
    Ok(values)
}

fn reify_variable_references(
    css: &str,
    references: &References,
    offset: usize,
    cur_pos: &mut usize,
    values: &mut UnparsedValue,
) -> Result<(), ()> {
    for reference in &references.refs {
        let start = offset + reference.start;
        if let Some(arguments) = reference.name.branch_arguments() {
            for argument in arguments {
                reify_variable_references(
                    css,
                    &argument.value.references,
                    start + argument.offset,
                    cur_pos,
                    values,
                )?;
            }
            continue;
        }
        if reference.substitution_kind == SubstitutionFunctionKind::Ident {
            // Typed OM keeps ident() as text while reifying var() calls in its argument.
            let SubstitutionFunctionName::Unparsed(argument) = &reference.name else {
                unreachable!("ident() always retains its argument");
            };
            reify_variable_references(
                css,
                &argument.value.references,
                start + argument.offset,
                cur_pos,
                values,
            )?;
            continue;
        }
        if reference.substitution_kind != SubstitutionFunctionKind::Var {
            // Only var() is a CSSVariableReferenceValue. Keep other function
            // tokens verbatim around any nested references in their fallback.
            if let Some(fallback) = &reference.fallback {
                reify_variable_references(css, &fallback.references, offset, cur_pos, values)?;
            }
            continue;
        }
        let Ok(variable) = reference.name.to_css_string_for_reification() else {
            // A deferred name cannot form a CSSVariableReferenceValue yet.
            // Preserve the original var() tokens in the surrounding text.
            continue;
        };
        if *cur_pos < start {
            values.push(UnparsedSegment::String(CssString::from(
                &css[*cur_pos..start],
            )));
        }

        let (fallback, has_fallback) = if let Some(fallback) = &reference.fallback {
            (
                reify_variable_value_range(
                    css,
                    &fallback.references,
                    offset,
                    offset + fallback.raw_start,
                    offset + fallback.end,
                )?,
                true,
            )
        } else {
            (ThinVec::new(), false)
        };

        values.push(UnparsedSegment::VariableReference(VariableReferenceValue {
            variable: CssString::from(variable),
            fallback,
            has_fallback,
        }));

        *cur_pos = offset + reference.end;
    }
    Ok(())
}

/// A pair of separate CustomPropertiesMaps, split between custom properties
/// that have the inherit flag set and those with the flag unset.
#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComputedCustomProperties {
    /// Map for custom properties with inherit flag set, including non-registered
    /// ones.
    pub inherited: CustomPropertiesMap,
    /// Map for custom properties with inherit flag unset.
    pub non_inherited: CustomPropertiesMap,
}

impl ComputedCustomProperties {
    /// Return whether the inherited and non_inherited maps are none.
    pub fn is_empty(&self) -> bool {
        self.inherited.is_empty()
            && self.non_inherited.is_empty()
            && self
                .inherited
                .mixin_values()
                .is_none_or(CustomPropertiesMap::is_empty)
    }

    /// Return the name and value of the property at specified index, if any.
    pub fn property_at(&self, index: usize) -> Option<(&Name, &Option<ComputedRegisteredValue>)> {
        // Just expose the custom property items from custom_properties.inherited, followed
        // by custom property items from custom_properties.non_inherited.
        self.inherited
            .get_index(index)
            .or_else(|| self.non_inherited.get_index(index - self.inherited.len()))
    }

    /// Insert a custom property in the corresponding inherited/non_inherited
    /// map, depending on whether the inherit flag is set or unset.
    pub fn insert(
        &mut self,
        registration: &PropertyDescriptors,
        name: &Name,
        value: ComputedRegisteredValue,
    ) {
        self.map_mut(registration, name).insert(name, value)
    }

    /// Remove a custom property from the corresponding inherited/non_inherited
    /// map, depending on whether the inherit flag is set or unset.
    pub fn remove(&mut self, registration: &PropertyDescriptors, name: &Name) {
        self.map_mut(registration, name).remove(name);
    }

    /// Shrink the capacity of the inherited maps as much as possible.
    pub fn shrink_to_fit(&mut self) {
        self.inherited.shrink_to_fit();
        self.non_inherited.shrink_to_fit();
    }

    fn map_mut(
        &mut self,
        registration: &PropertyDescriptors,
        name: &Name,
    ) -> &mut CustomPropertiesMap {
        if mixins::is_slot(name) {
            self.inherited.mixin_values_mut()
        } else if registration.inherits() {
            &mut self.inherited
        } else {
            &mut self.non_inherited
        }
    }

    /// Returns the relevant custom property value given a registration.
    pub fn get(
        &self,
        registration: &PropertyDescriptors,
        name: &Name,
    ) -> Option<&ComputedRegisteredValue> {
        if let Some(values) = self.inherited.mixin_values()
            && mixins::is_slot(name)
        {
            values.get(name)
        } else if registration.inherits() {
            self.inherited.get(name)
        } else {
            self.non_inherited.get(name)
        }
    }

    /// Returns a property just by the name. Slightly less efficient than get(), if you already have
    /// a custom registration handy, thus the longer name.
    pub fn get_for_cssom(&self, name: &Name) -> Option<&ComputedRegisteredValue> {
        self.inherited
            .get(name)
            .or_else(|| self.non_inherited.get(name))
    }
}

/// Look up the inherited value even when the property's registration disables inheritance.
pub(crate) fn inherited_custom_property_value<'a>(
    name: &Name,
    stylist: &'a Stylist,
    context: &'a computed::Context<'_>,
) -> Option<&'a ComputedRegisteredValue> {
    let registration = stylist.get_custom_property_registration(name);
    if let Some(ref scope) = context.function_scope {
        return scope
            .parent_variables
            .get_for_cssom(name)
            .filter(|value| !scope.awaits_caller_binding(name, registration, value));
    }
    let properties = if let Some(info) = &context.container_info {
        info.inherited_style()
            .map(|style| style.custom_properties())
    } else if context.is_root_element() {
        None
    } else {
        if !registration.inherits() {
            context
                .style()
                .add_flags(ComputedValueFlags::INHERITS_RESET_STYLE);
        }
        Some(context.inherited_custom_properties())
    };
    let value = properties
        .unwrap_or_else(|| stylist.get_custom_property_initial_values())
        .get(registration, name)?;
    // The inherited value comes from an already-cascaded style.
    debug_assert!(
        !value
            .as_universal()
            .is_some_and(|value| value.has_references())
    );
    Some(value)
}

/// Both specified and computed values are VariableValues, the difference is
/// whether var() functions are expanded.
pub type SpecifiedValue = VariableValue;
/// Both specified and computed values are VariableValues, the difference is
/// whether var() functions are expanded.
pub type ComputedValue = VariableValue;

/// Set of flags to references this custom property makes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, MallocSizeOf, ToShmem)]
pub struct ReferenceFlags(u16);

bitflags! {
    impl ReferenceFlags : u16 {
        /// At least one custom property depends on font-relative units.
        const FONT_UNITS = 1 << 0;
        /// At least one custom property depends on root element's font-relative units.
        const ROOT_FONT_UNITS = 1 << 1;
        /// At least one custom property depends on line height units.
        const LH_UNITS = 1 << 2;
        /// At least one custom property depends on root element's line height units.
        const ROOT_LH_UNITS = 1 << 3;
        /// The value depends on the used color-scheme (e.g. a registered `<color>` property).
        const COLOR_SCHEME = 1 << 4;
        /// All dependencies not depending on the root element.
        const NON_ROOT_DEPENDENCIES = Self::FONT_UNITS.0 | Self::LH_UNITS.0;
        /// All dependencies depending on the root element.
        const ROOT_DEPENDENCIES = Self::ROOT_FONT_UNITS.0 | Self::ROOT_LH_UNITS.0;
        /// All non-custom dependencies
        const NON_CUSTOM = Self::NON_ROOT_DEPENDENCIES.0 | Self::ROOT_DEPENDENCIES.0;
        /// At least one attr() reference.
        const ATTR = 1 << 5;
        /// At least one env() reference.
        const ENV = 1 << 6;
        /// At least one var() reference.
        const VAR = 1 << 7;
        /// At least one inherit() reference.
        const INHERIT = 1 << 8;
        /// At least one custom function call, which can read bindings in the caller's frame.
        const FUNCTION = 1 << 9;
        /// At least one ident() reference.
        const IDENT = 1 << 10;
        /// At least one inline conditional can read styles or select a branch.
        const IF = 1 << 11;
        /// At least one random-item() reference.
        const RANDOM_ITEM = 1 << 12;
        /// References whose values may depend on the element's attributes or custom properties.
        const CASCADE_DEPENDENCIES =
            Self::ATTR.0 | Self::VAR.0 | Self::INHERIT.0 | Self::FUNCTION.0 | Self::IDENT.0 | Self::IF.0 | Self::RANDOM_ITEM.0;
    }
}

impl ReferenceFlags {
    /// Iterate for each non custom
    pub fn for_each_non_custom<F>(mut self, is_root_element: bool, mut f: F)
    where
        F: FnMut(SingleNonCustomReference),
    {
        // On the root element, rem etc refer to the root's own dependencies.
        if is_root_element {
            if self.intersects(Self::ROOT_FONT_UNITS) {
                self |= Self::FONT_UNITS;
            }
            if self.intersects(Self::ROOT_LH_UNITS) {
                self |= Self::LH_UNITS;
            }
        }

        for (flag, reference) in [
            (Self::FONT_UNITS, SingleNonCustomReference::FontUnits),
            (Self::LH_UNITS, SingleNonCustomReference::LhUnits),
            (Self::COLOR_SCHEME, SingleNonCustomReference::ColorScheme),
        ] {
            if self.intersects(flag) {
                f(reference);
            }
        }
    }

    pub(crate) fn from_unit(value: &str) -> Self {
        // For registered properties, any reference to font-relative dimensions
        // make it dependent on font-related properties.
        // TODO(dshin): When we unit algebra gets implemented and handled -
        // Is it valid to say that `calc(1em / 2em * 3px)` triggers this?
        if value.eq_ignore_ascii_case(NoCalcLength::LH) {
            return Self::FONT_UNITS | Self::LH_UNITS;
        }
        if value.eq_ignore_ascii_case(NoCalcLength::EM)
            || value.eq_ignore_ascii_case(NoCalcLength::EX)
            || value.eq_ignore_ascii_case(NoCalcLength::CAP)
            || value.eq_ignore_ascii_case(NoCalcLength::CH)
            || value.eq_ignore_ascii_case(NoCalcLength::IC)
        {
            return Self::FONT_UNITS;
        }
        if value.eq_ignore_ascii_case(NoCalcLength::RLH) {
            return Self::ROOT_FONT_UNITS | Self::ROOT_LH_UNITS;
        }
        if value.eq_ignore_ascii_case(NoCalcLength::REM)
            || value.eq_ignore_ascii_case(NoCalcLength::REX)
            || value.eq_ignore_ascii_case(NoCalcLength::RCH)
            || value.eq_ignore_ascii_case(NoCalcLength::RCAP)
            || value.eq_ignore_ascii_case(NoCalcLength::RIC)
        {
            return Self::ROOT_FONT_UNITS;
        }
        Self::empty()
    }
}

/// A non-custom reference that participates in cycle resolution.
/// TODO(emilio): This should probably eventually become just PrioritaryPropertyId.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum SingleNonCustomReference {
    FontUnits = 0,
    LhUnits,
    ColorScheme,
}

impl SingleNonCustomReference {
    /// Returns a prioritary id for this reference.
    pub fn to_prioritary_id(self) -> PrioritaryPropertyId {
        match self {
            Self::FontUnits => PrioritaryPropertyId::FontSize,
            Self::LhUnits => PrioritaryPropertyId::LineHeight,
            Self::ColorScheme => PrioritaryPropertyId::ColorScheme,
        }
    }
}

/// A map from NonCustomReferenceMap to a T.
pub struct NonCustomReferenceMap<T>([Option<T>; 3]);

impl<T> Default for NonCustomReferenceMap<T> {
    fn default() -> Self {
        NonCustomReferenceMap(Default::default())
    }
}

impl<T> Index<SingleNonCustomReference> for NonCustomReferenceMap<T> {
    type Output = Option<T>;

    fn index(&self, reference: SingleNonCustomReference) -> &Self::Output {
        &self.0[reference as usize]
    }
}

impl<T> IndexMut<SingleNonCustomReference> for NonCustomReferenceMap<T> {
    fn index_mut(&mut self, reference: SingleNonCustomReference) -> &mut Self::Output {
        &mut self.0[reference as usize]
    }
}

/// The function that produces a substitution value.
#[derive(Copy, Clone, Debug, MallocSizeOf, Hash, Eq, PartialEq, ToShmem)]
pub enum SubstitutionFunctionKind {
    /// CSS variable / custom property
    Var,
    /// Environment variable
    Env,
    /// DOM attribute
    Attr,
    /// Parent's computed value of a custom property
    Inherit,
    /// An identifier built from strings, identifiers and integers.
    Ident,
    /// An inline conditional substitution.
    If,
    /// An item selected at computed-value time.
    RandomItem,
    /// A named function defined by `@function`.
    Function,
}

impl SubstitutionFunctionKind {
    /// Resolve a built-in substitution function by name.
    pub fn from_ident(name: &str) -> Result<Self, ()> {
        cssparser::match_ignore_ascii_case! { name,
            "var" => Ok(Self::Var),
            "env" => Ok(Self::Env),
            "attr" => Ok(Self::Attr),
            "inherit" => Ok(Self::Inherit),
            "ident" => cfg!(feature = "moli").then_some(Self::Ident).ok_or(()),
            "if" => cfg!(feature = "moli").then_some(Self::If).ok_or(()),
            "random-item" => cfg!(feature = "moli").then_some(Self::RandomItem).ok_or(()),
            _ => Err(()),
        }
    }
}

/// A wrapper map that encapsulates both the custom properties and attributes
/// for a given element.
#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComputedSubstitutionFunctions {
    /// The applicable custom properties (includes inherited and non-inherited).
    pub custom_properties: ComputedCustomProperties,
    /// The applicable DOM attributes.
    pub attributes: OwnMap,
}

impl ComputedSubstitutionFunctions {
    /// Creates a substitution function map from optional custom properties
    /// and DOM attributes.
    #[inline(always)]
    pub fn new(
        custom_properties: Option<ComputedCustomProperties>,
        attributes: Option<OwnMap>,
    ) -> Self {
        Self {
            custom_properties: custom_properties.unwrap_or_default(),
            attributes: attributes.unwrap_or_default(),
        }
    }

    #[inline(always)]
    pub(crate) fn insert_var(
        &mut self,
        registration: &PropertyDescriptors,
        name: &Name,
        value: ComputedRegisteredValue,
    ) {
        self.custom_properties.insert(registration, name, value);
    }

    #[inline(always)]
    pub(crate) fn insert_attr(&mut self, name: &Name, value: ComputedRegisteredValue) {
        self.attributes.insert(name.clone(), Some(value));
    }

    #[inline(always)]
    pub(crate) fn remove_var(&mut self, registration: &PropertyDescriptors, name: &Name) {
        self.custom_properties.remove(registration, name);
    }

    #[inline(always)]
    pub(crate) fn remove_attr(&mut self, name: &Name) {
        self.attributes.insert(name.clone(), None);
    }

    #[inline(always)]
    pub(crate) fn get_var(
        &self,
        registration: &PropertyDescriptors,
        name: &Name,
    ) -> Option<&ComputedRegisteredValue> {
        self.custom_properties.get(registration, name)
    }

    #[inline(always)]
    pub(crate) fn get_attr(&self, name: &Name) -> Option<&ComputedRegisteredValue> {
        self.attributes.get(name).and_then(|p| p.as_ref())
    }
}

#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem, Parse)]
enum AttributeType {
    Invalid,
    #[default]
    None,
    RawString,
    Type(SyntaxDescriptor),
    Unit(AttrUnit),
}

/// Data specific to an attr() call like type and namespace.
#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem)]
pub struct AttributeData {
    kind: AttributeType,
    namespace: ParsedNamespace,
    #[ignore_malloc_size_of = "shared mixin scope"]
    bindings: Option<mixins::Bindings>,
}

impl AttributeData {
    pub(crate) fn cache_key<'a>(&self, name: &'a Name) -> Cow<'a, Name> {
        match &self.bindings {
            Some(scope) => Cow::Owned(scope.attribute_key(name)),
            None => Cow::Borrowed(name),
        }
    }

    pub(crate) fn is_typed(&self) -> bool {
        matches!(self.kind, AttributeType::Type(..))
    }

    pub(crate) fn value_matches_type(&self, attr: &str, url_data: &UrlExtraData) -> bool {
        match &self.kind {
            AttributeType::Type(syntax) => {
                parse_typed_attr_value(attr, syntax, url_data, None).is_some()
            },
            _ => true,
        }
    }

    pub(crate) fn untyped_value_is_valid(
        &self,
        name: &Name,
        attribute_tracker: &mut AttributeTracker,
    ) -> bool {
        let ParsedNamespace::Known(namespace) = &self.namespace else {
            return false;
        };
        let Some(attr) = LocalName::with_name(name, |local_name| {
            attribute_tracker.query(local_name, namespace)
        }) else {
            return false;
        };
        match self.kind {
            AttributeType::None | AttributeType::RawString => true,
            AttributeType::Unit(_) => parse_attr_number_token(&attr).is_some(),
            AttributeType::Invalid | AttributeType::Type(_) => false,
        }
    }
}

/// For a CSS string, the range, counted in bytes, that is attr()-tainted.
#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem, ToComputedValue)]
pub struct AttrTaintedRange {
    /// Start of the range, counted in bytes. Inclusive.
    start: usize,
    /// End of the range, counted in bytes. Exclusive.
    end: usize,
}

impl AttrTaintedRange {
    /// Creates a range within a CSS string that is tainted by attr().
    #[inline(always)]
    pub fn new(start: usize, end: usize) -> Self {
        debug_assert!(start <= end);
        Self { start, end }
    }
}

/// In CSS Values and Units, values produced by `attr()` are considered attr()-tainted, as are
/// functions that contain an attr()-tainted value. Using an attr()-tainted value as or in a <url>
/// makes a declaration invalid at computed-value time.
/// https://drafts.csswg.org/css-values-5/#attr-security
#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem)]
pub struct AttrTaint(SmallVec<[AttrTaintedRange; 1]>);

impl AttrTaint {
    /// For a CSS string, determine whether any `<url>` overlapping this `range`
    /// is disallowed due to attr()-tainting.
    #[inline(always)]
    pub fn should_disallow_urls_in_range(&self, range: &AttrTaintedRange) -> bool {
        self.0
            .iter()
            .any(|r| r.start <= range.end && r.end >= range.start)
    }

    /// Returns true if the attr()-tainted range contains no elements.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline(always)]
    fn new_fully_tainted(end: usize) -> Self {
        let mut taint = Self::default();
        taint.push(0, end);
        taint
    }

    #[inline(always)]
    fn push(&mut self, start: usize, end: usize) {
        self.0.push(AttrTaintedRange::new(start, end));
    }
}

/// The fallback of a particular value.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct VariableFallback {
    // Include whitespace in Typed OM without changing the substitution range.
    raw_start: usize,
    // Both offsets exclude the optional surrounding braces.
    start: num::NonZeroUsize,
    end: usize,
    first_token_type: TokenSerializationType,
    last_token_type: TokenSerializationType,
    /// References from this fallback value.
    pub references: References,
}

/// A reference to a substitution function like env() / var() / attr().
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct SubstitutionFunctionReference {
    /// The identifier for this substitution function (the first argument).
    pub(crate) name: SubstitutionFunctionName,
    start: usize,
    end: usize,
    /// The fallback for this function, if any.
    pub fallback: Option<VariableFallback>,
    /// attr() specific data, only relevant if substitution_kind is `Attr`..
    pub attribute_data: AttributeData,
    prev_token_type: TokenSerializationType,
    next_token_type: TokenSerializationType,
    /// The kind of substitution function we are.
    pub substitution_kind: SubstitutionFunctionKind,
}

impl SubstitutionFunctionReference {
    /// Whether we're an attr(... type(...)) reference.
    pub fn is_attr_with_type(&self) -> bool {
        self.substitution_kind == SubstitutionFunctionKind::Attr && self.attribute_data.is_typed()
    }

    pub(crate) fn argument_value(&self) -> Option<&VariableValue> {
        self.name.argument_value()
    }

    pub(crate) fn resolve_argument(
        &self,
        substitution_functions: &ComputedSubstitutionFunctions,
        stylist: &Stylist,
        computed_context: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
        traversal: &mut SubstitutionTraversal,
    ) -> (Option<(Name, Cow<'_, AttributeData>)>, bool) {
        let SubstitutionFunctionName::Unparsed(argument) = &self.name else {
            let parsed = self
                .name
                .computed_name(computed_context)
                .map(|name| (name, Cow::Borrowed(&self.attribute_data)));
            return (parsed, false);
        };
        let Ok(substituted) = substitute_internal(
            &argument.value,
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
            None,
            None,
        ) else {
            return (None, false);
        };
        let namespaces = argument
            .namespaces
            .as_ref()
            .map(|namespaces| namespaces.iter().cloned().collect::<FxHashMap<_, _>>());
        let parsed = Parser::new(&substituted.css)
            .parse_entirely(|input| {
                parse_substitution_name(
                    input,
                    self.substitution_kind,
                    namespaces.as_ref(),
                    &argument.value.url_data,
                )
            })
            .ok()
            .and_then(|(name, mut data)| {
                data.bindings = self.attribute_data.bindings.clone();
                Some((name.computed_name(computed_context)?, Cow::Owned(data)))
            });
        (parsed, substituted.attr_tainted)
    }
}

/// A struct holding information about the external references to that a custom property value may
/// have.
#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem)]
pub struct References {
    /// Inline type of a mixin parameter or private property.
    #[ignore_malloc_size_of = "Arc"]
    pub(crate) local_registration: Option<Arc<PropertyDescriptors>>,
    /// The actual list of references that we end up with.
    pub(crate) refs: Vec<SubstitutionFunctionReference>,
    /// Various flags about the kind of references we hold. Note that these include data about our
    /// nested references.
    ///
    /// TODO(emilio): Do we need to distinguish between own and nested flags?
    pub flags: ReferenceFlags,
}

impl References {
    // Parsed substitutions and directly supplied references share their metadata.
    fn push(
        &mut self,
        substitution_kind: SubstitutionFunctionKind,
        name: SubstitutionFunctionName,
        range: std::ops::Range<usize>,
        prev_token_type: TokenSerializationType,
    ) -> &mut SubstitutionFunctionReference {
        if name.has_font_relative_length() {
            self.flags.insert(ReferenceFlags::FONT_UNITS);
        }
        match substitution_kind {
            SubstitutionFunctionKind::Var => self.flags.insert(ReferenceFlags::VAR),
            SubstitutionFunctionKind::Inherit => self.flags.insert(ReferenceFlags::INHERIT),
            SubstitutionFunctionKind::If => self.flags.insert(ReferenceFlags::IF),
            SubstitutionFunctionKind::RandomItem => self.flags.insert(ReferenceFlags::RANDOM_ITEM),
            SubstitutionFunctionKind::Ident => self.flags.insert(ReferenceFlags::IDENT),
            SubstitutionFunctionKind::Function => self.flags.insert(ReferenceFlags::FUNCTION),
            SubstitutionFunctionKind::Env => self.flags.insert(ReferenceFlags::ENV),
            SubstitutionFunctionKind::Attr => self.flags.insert(ReferenceFlags::ATTR),
        }
        self.refs.push_mut(SubstitutionFunctionReference {
            name,
            start: range.start,
            end: range.end,
            prev_token_type,
            next_token_type: TokenSerializationType::Nothing,
            fallback: None,
            attribute_data: AttributeData::default(),
            substitution_kind,
        })
    }

    fn has_references(&self) -> bool {
        !self.refs.is_empty()
    }
}

impl ReferenceFlags {
    pub(crate) fn non_custom_references(self, is_root_element: bool) -> ReferenceFlags {
        let mut mask = ReferenceFlags::NON_ROOT_DEPENDENCIES;
        if is_root_element {
            mask |= ReferenceFlags::ROOT_DEPENDENCIES
        }
        self & mask
    }
}

#[derive(Default)]
struct ValueEndRecovery<'a> {
    // Nested arguments share the declaration's source property and source-order counter.
    random_scope: Option<(&'a crate::properties::PropertyId, &'a std::cell::Cell<u32>)>,
    suffix: String,
    drop_trailing_backslash: bool,
    track_custom_functions: bool,
}

impl ValueEndRecovery<'_> {
    fn for_nested_value(&self) -> Self {
        Self {
            track_custom_functions: self.track_custom_functions,
            random_scope: self.random_scope,
            ..Self::default()
        }
    }

    fn replace_trailing_escape(&mut self) {
        self.drop_trailing_backslash = true;
        self.suffix.push('�');
    }

    fn added_bytes(&self) -> usize {
        self.suffix.len() - usize::from(self.drop_trailing_backslash)
    }

    fn apply<'i>(&self, css: &'i str) -> Cow<'i, str> {
        if self.suffix.is_empty() {
            return Cow::Borrowed(css);
        }
        let css = if self.drop_trailing_backslash {
            css.strip_suffix('\\').unwrap()
        } else {
            css
        };
        let mut recovered = String::with_capacity(css.len() + self.suffix.len());
        recovered.push_str(css);
        recovered.push_str(&self.suffix);
        Cow::Owned(recovered)
    }
}

impl VariableValue {
    fn empty(url_data: &UrlExtraData) -> Self {
        Self {
            css: String::new(),
            last_token_type: Default::default(),
            first_token_type: Default::default(),
            url_data: url_data.clone(),
            references: Default::default(),
            explicitly_attr_tainted: false,
        }
    }

    /// Create a new custom property without parsing if the CSS is known to be valid and contain no
    /// references.
    pub fn new(
        css: String,
        url_data: &UrlExtraData,
        first_token_type: TokenSerializationType,
        last_token_type: TokenSerializationType,
    ) -> Self {
        Self {
            css,
            url_data: url_data.clone(),
            first_token_type,
            last_token_type,
            references: References::default(),
            explicitly_attr_tainted: false,
        }
    }

    /// A single decoded CSSVariableReferenceValue with no fallback. Preserve
    /// the spelling needed for substitution without tokenizing it again.
    #[cfg(feature = "moli")]
    pub(crate) fn variable_reference(name: &str, url_data: &UrlExtraData) -> Option<Self> {
        let normalized;
        let name = if name.contains('\0') {
            normalized = name.replace('\0', "\u{fffd}");
            &normalized
        } else {
            name
        };
        let variable = custom_property_name_from_ident(name)?;
        let mut css = String::with_capacity(name.len() + 5);
        css.push_str("var(");
        cssparser::serialize_identifier(name, &mut css).ok()?;
        css.push(')');

        let mut value = Self::new(
            css,
            url_data,
            TokenSerializationType::Function,
            TokenSerializationType::Function,
        );
        value.references.refs.reserve_exact(1);
        value.references.push(
            SubstitutionFunctionKind::Var,
            SubstitutionFunctionName::Static(variable),
            0..value.css.len(),
            TokenSerializationType::Nothing,
        );
        Some(value)
    }

    fn push(
        &mut self,
        css: &str,
        css_first_token_type: TokenSerializationType,
        css_last_token_type: TokenSerializationType,
        trim_leading_comments: bool,
        trim_trailing_comments: bool,
        attr_taint: Option<&mut AttrTaint>,
    ) -> Result<(), ()> {
        /// Prevent values from getting terribly big since you can use custom
        /// properties exponentially.
        ///
        /// This number (2MB) is somewhat arbitrary, but silly enough that no
        /// reasonable page should hit it. We could limit by number of total
        /// substitutions, but that was very easy to work around in practice
        /// (just choose a larger initial value and boom).
        const MAX_VALUE_LENGTH_IN_BYTES: usize = 2 * 1024 * 1024;

        if self.css.len() + css.len() > MAX_VALUE_LENGTH_IN_BYTES {
            return Err(());
        }

        let (css, css_first_token_type, css_last_token_type) = trim_substitution_comments(
            css,
            css_first_token_type,
            css_last_token_type,
            trim_leading_comments,
            trim_trailing_comments,
        );

        // This happens e.g. between two subsequent var() functions:
        // `var(--a)var(--b)`.
        //
        // In that case, css_*_token_type is nonsensical.
        if css.is_empty() {
            return Ok(());
        }

        self.first_token_type.set_if_nothing(css_first_token_type);
        // If self.first_token_type was nothing,
        // self.last_token_type is also nothing and this will be false:
        if self
            .last_token_type
            .needs_separator_when_before(css_first_token_type)
        {
            self.css.push_str("/**/")
        }
        let start = self.css.len();
        self.css.push_str(css);
        let end = self.css.len();
        if let Some(taint) = attr_taint {
            taint.push(start, end);
        }
        self.last_token_type = css_last_token_type;
        Ok(())
    }

    /// Parse a custom property value.
    pub fn parse(
        input: &mut Parser,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
    ) -> Result<Self, ParseError> {
        Self::parse_with_recovery(
            input,
            namespaces,
            url_data,
            &mut ValueEndRecovery::default(),
        )
    }

    pub(crate) fn parse_for_property(
        input: &mut Parser,
        context: &ParserContext,
        property: &crate::properties::PropertyId,
        track_custom_functions: bool,
    ) -> Result<Self, ParseError> {
        let index = std::cell::Cell::new(0);
        let mut recovery = ValueEndRecovery {
            track_custom_functions,
            random_scope: Some((property, &index)),
            ..Default::default()
        };
        Self::parse_with_recovery(
            input,
            Some(&context.namespaces.prefixes),
            context.url_data,
            &mut recovery,
        )
    }

    /// Parse a descriptor or argument in a custom function evaluation.
    pub(crate) fn parse_function_value(
        input: &mut Parser,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
    ) -> Result<Self, ParseError> {
        let mut recovery = ValueEndRecovery {
            track_custom_functions: true,
            ..Default::default()
        };
        Self::parse_with_recovery(input, namespaces, url_data, &mut recovery)
    }

    fn parse_with_recovery(
        input: &mut Parser,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        end_recovery: &mut ValueEndRecovery,
    ) -> Result<Self, ParseError> {
        // References and fallback ranges are relative to the stored CSS.
        // Consume the initial whitespace token before recording offsets.
        // skip_whitespace() would also discard leading comments.
        let start = input.state();
        if !matches!(
            input.next_including_whitespace_and_comments(),
            Ok(Token::WhiteSpace(_))
        ) {
            input.reset(&start);
        }
        let mut references = References::default();
        let start_position = input.position();
        let tokens = parse_declaration_value(
            input,
            start_position,
            namespaces,
            url_data,
            &mut references,
            end_recovery,
        )?;
        // Trim trailing whitespace tokens without trimming whitespace inside a token, such as
        // an escaped space at the end of an identifier. Keep whitespace before an implied closer.
        let (end_position, last_token_type) = tokens
            .trailing_whitespace
            .filter(|_| end_recovery.suffix.is_empty())
            .unwrap_or((input.position(), tokens.last));
        let mut css = end_recovery
            .apply(input.slice(start_position..end_position))
            .into_owned();

        css.shrink_to_fit();
        references.refs.shrink_to_fit();

        Ok(Self {
            css,
            url_data: url_data.clone(),
            first_token_type: tokens.first,
            last_token_type,
            references,
            explicitly_attr_tainted: false,
        })
    }

    /// Returns whether this value is tainted by `attr()`.
    pub fn is_attr_tainted(&self) -> bool {
        self.references.flags.intersects(ReferenceFlags::ATTR) | self.explicitly_attr_tainted
    }

    /// Create VariableValue from an int.
    fn integer(number: i32, url_data: &UrlExtraData) -> Self {
        Self::from_token(
            Token::Number {
                has_sign: false,
                value: number as f32,
                int_value: Some(number),
            },
            url_data,
        )
    }

    /// Create VariableValue from an int.
    fn ident(ident: &'static str, url_data: &UrlExtraData) -> Self {
        Self::from_token(Token::Ident(ident.into()), url_data)
    }

    /// Create VariableValue from a float amount of CSS pixels.
    fn pixels(number: f32, url_data: &UrlExtraData) -> Self {
        // FIXME (https://github.com/servo/rust-cssparser/issues/266):
        // No way to get TokenSerializationType::Dimension without creating
        // Token object.
        Self::from_token(
            Token::Dimension {
                has_sign: false,
                value: number,
                int_value: None,
                unit: CowRcStr::from("px"),
            },
            url_data,
        )
    }

    /// Create VariableValue from an integer amount of milliseconds.
    fn int_ms(number: i32, url_data: &UrlExtraData) -> Self {
        Self::from_token(
            Token::Dimension {
                has_sign: false,
                value: number as f32,
                int_value: Some(number),
                unit: CowRcStr::from("ms"),
            },
            url_data,
        )
    }

    /// Create VariableValue from an integer amount of CSS pixels.
    fn int_pixels(number: i32, url_data: &UrlExtraData) -> Self {
        Self::from_token(
            Token::Dimension {
                has_sign: false,
                value: number as f32,
                int_value: Some(number),
                unit: CowRcStr::from("px"),
            },
            url_data,
        )
    }

    fn from_token(token: Token, url_data: &UrlExtraData) -> Self {
        let token_type = token.serialization_type();
        let mut css = token.to_css_string();
        css.shrink_to_fit();

        VariableValue {
            css,
            url_data: url_data.clone(),
            first_token_type: token_type,
            last_token_type: token_type,
            references: Default::default(),
            explicitly_attr_tainted: false,
        }
    }

    /// Returns the raw CSS text from this VariableValue
    pub fn css_text(&self) -> &str {
        &self.css
    }

    /// Visit the custom functions named in a function descriptor or argument.
    pub fn for_each_custom_function(&self, mut visit: impl FnMut(&Atom)) {
        let mut pending = SmallVec::<[_; 4]>::new();
        pending.push(&self.references);
        while let Some(references) = pending.pop() {
            for reference in &references.refs {
                if let SubstitutionFunctionName::Function(name, _) = &reference.name {
                    visit(name);
                }
                if let Some(argument) = reference.argument_value() {
                    pending.push(&argument.references);
                }
                if let Some(arguments) = reference.name.branch_arguments() {
                    pending.extend(arguments.map(|arg| &arg.value.references));
                }
                if let Some(fallback) = &reference.fallback {
                    pending.push(&fallback.references);
                }
            }
        }
    }

    /// Returns whether this variable value has any reference to the environment or other
    /// variables.
    pub fn has_references(&self) -> bool {
        self.references.has_references()
    }

    /// Collect attribute names, returning whether substitution can produce a dynamic name.
    pub fn collect_attribute_references(&self, references: &mut AttrReferenceSet) -> bool {
        let mut dynamic = false;
        let mut stack = SmallVec::<[&References; 5]>::new();
        stack.push(&self.references);
        while let Some(refs) = stack.pop() {
            for reference in &refs.refs {
                if let Some(fallback) = &reference.fallback {
                    stack.push(&fallback.references);
                }
                if let Some(argument) = reference.argument_value() {
                    dynamic |= reference.substitution_kind == SubstitutionFunctionKind::Attr;
                    stack.push(&argument.references);
                }
                if let Some(arguments) = reference.name.branch_arguments() {
                    stack.extend(arguments.map(|arg| &arg.value.references));
                }
                if reference.substitution_kind != SubstitutionFunctionKind::Attr {
                    continue;
                }
                let Some(name) = reference.name.as_static_name() else {
                    continue;
                };
                // Attribute matching can be ASCII-insensitive in HTML.
                references.insert(name.clone().into());
                let lowercase = name.to_ascii_lowercase();
                if *name != lowercase {
                    references.insert(lowercase.into());
                }
            }
        }
        dynamic
    }
}

fn parse_attr_arguments(
    input: &mut Parser,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
) -> Result<(Name, AttributeData), ParseError> {
    let mut namespace = ParsedNamespace::default();
    if let Some(namespaces) = namespaces {
        if let Ok(ns) = input.try_parse(|input| ParsedNamespace::parse(namespaces, input)) {
            namespace = ns;
            // A namespace separator must be immediately followed by the name.
            let state = input.state();
            let result = match input.next_including_whitespace()? {
                Token::Ident(_) => Ok(()),
                _ => Err(ParseError::unexpected_token()),
            };
            input.reset(&state);
            result?;
        }
    }
    let name = Atom::from(input.expect_ident()?.as_ref());
    let kind = parse_attr_type(input);
    Ok((
        name,
        AttributeData {
            kind,
            namespace,
            bindings: None,
        },
    ))
}

struct DeclarationValueTokens {
    first: TokenSerializationType,
    last: TokenSerializationType,
    /// The start of the trailing whitespace and the type of the preceding token.
    trailing_whitespace: Option<(SourcePosition, TokenSerializationType)>,
}

fn parse_substitution_name(
    input: &mut Parser,
    kind: SubstitutionFunctionKind,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    url_data: &UrlExtraData,
) -> Result<(SubstitutionFunctionName, AttributeData), ParseError> {
    let name = match kind {
        SubstitutionFunctionKind::Var | SubstitutionFunctionKind::Inherit => {
            SubstitutionFunctionName::parse_custom_property(input, url_data)?
        },
        SubstitutionFunctionKind::Env => {
            // The environment only exposes unindexed names.
            SubstitutionFunctionName::Static(Atom::from(input.expect_ident()?.as_ref()))
        },
        SubstitutionFunctionKind::Attr => {
            let (name, data) = parse_attr_arguments(input, namespaces)?;
            return Ok((SubstitutionFunctionName::Static(name), data));
        },
        SubstitutionFunctionKind::Ident
        | SubstitutionFunctionKind::If
        | SubstitutionFunctionKind::RandomItem
        | SubstitutionFunctionKind::Function => {
            unreachable!("The function does not take a lookup name")
        },
    };
    Ok((name, AttributeData::default()))
}

/// Parse a free-form argument, reporting whether a surrounding brace had to be closed at EOF.
/// <https://drafts.csswg.org/css-values-5/#component-function-commas>
fn parse_free_form_argument<'i, T>(
    input: &mut Parser<'i>,
    delimiters: Delimiters,
    parse: impl FnOnce(&mut Parser<'i>) -> Result<T, ParseError>,
) -> Result<(T, bool), ParseError> {
    if input
        .try_parse(|input| input.expect_curly_bracket_block())
        .is_err()
    {
        return input
            .parse_until_before(delimiters, parse)
            .map(|value| (value, false));
    }

    let (value, inner_end) = input.parse_nested_block(|input| {
        let value = parse(input)?;
        Ok((value, input.position()))
    })?;
    Ok((value, inner_end == input.position()))
}

/// Parse one comma-delimited argument in a custom function call.
pub(crate) fn parse_custom_function_argument<'i, T>(
    input: &mut Parser<'i>,
    parse: impl FnOnce(&mut Parser<'i>) -> Result<T, ParseError>,
) -> Result<Option<T>, ParseError> {
    input.parse_until_before(Delimiter::Comma, |input| {
        if input.is_exhausted() {
            return Ok(None);
        }
        let (argument, _) = parse_free_form_argument(input, Delimiter::CurlyBracketBlock, |input| {
            if input.is_exhausted() {
                return Err(ParseError::unexpected_token());
            }
            parse(input)
        })?;
        Ok(Some(argument))
    })
}

fn parse_substitution_first_argument(
    input: &mut Parser,
    function_start: SourcePosition,
    kind: SubstitutionFunctionKind,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    url_data: &UrlExtraData,
    end_recovery: &mut ValueEndRecovery,
) -> Result<(SubstitutionFunctionName, AttributeData), ParseError> {
    let mut references = References::default();
    let mut recovery = end_recovery.for_nested_value();
    let ((start, end, tokens), unclosed) = parse_free_form_argument(
        input,
        Delimiter::Comma | Delimiter::CurlyBracketBlock,
        |input| {
            input.skip_whitespace();
            if input.is_exhausted() {
                return Err(ParseError::unexpected_token());
            }
            let start = input.position();
            let tokens = parse_declaration_value(
                input,
                start,
                namespaces,
                url_data,
                &mut references,
                &mut recovery,
            )?;
            Ok((start, input.position(), tokens))
        },
    )?;
    let (end, last_token_type) = tokens
        .trailing_whitespace
        .filter(|_| recovery.suffix.is_empty())
        .unwrap_or((end, tokens.last));
    let css = recovery.apply(input.slice(start..end));
    end_recovery.suffix.push_str(&recovery.suffix);
    end_recovery.drop_trailing_backslash |= recovery.drop_trailing_backslash;
    if unclosed {
        end_recovery.suffix.push('}');
    }

    if kind != SubstitutionFunctionKind::Ident && !references.has_references() {
        let parsed = Parser::new(&css)
            .parse_entirely(|input| parse_substitution_name(input, kind, namespaces, url_data));
        return Ok(parsed.unwrap_or((SubstitutionFunctionName::Invalid, AttributeData::default())));
    }

    let namespaces = if kind == SubstitutionFunctionKind::Attr {
        namespaces.map(|map| {
            map.iter()
                .map(|(prefix, namespace)| (prefix.clone(), namespace.clone()))
                .collect()
        })
    } else {
        None
    };
    let value = VariableValue {
        css: css.into_owned(),
        url_data: url_data.clone(),
        references,
        first_token_type: tokens.first,
        last_token_type,
        explicitly_attr_tainted: false,
    };
    Ok((
        SubstitutionFunctionName::Unparsed(Box::new(UnparsedSubstitutionArgument {
            value,
            namespaces,
            offset: start.byte_index() - function_start.byte_index(),
        })),
        AttributeData::default(),
    ))
}

fn parse_substitution_fallback(
    input: &mut Parser,
    input_start: SourcePosition,
    kind: SubstitutionFunctionKind,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    url_data: &UrlExtraData,
    end_recovery: &mut ValueEndRecovery,
) -> Result<VariableFallback, ParseError> {
    // inherit() takes a strict free-form fallback. Legacy functions such as var()
    // also accept top-level commas and curly blocks in an unwrapped fallback.
    let delimiters = match kind {
        SubstitutionFunctionKind::Inherit => Delimiter::Comma | Delimiter::CurlyBracketBlock,
        _ => Delimiter::None,
    };
    let (fallback, unclosed) = parse_free_form_argument(input, delimiters, |input| {
        let raw_start = input.position().byte_index() - input_start.byte_index();
        input.skip_whitespace();
        let start =
            num::NonZeroUsize::new(input.position().byte_index() - input_start.byte_index())
                .unwrap();
        let mut references = References::default();
        let tokens = parse_declaration_value(
            input,
            input_start,
            namespaces,
            url_data,
            &mut references,
            end_recovery,
        )?;
        Ok(VariableFallback {
            raw_start,
            start,
            end: input.position().byte_index() - input_start.byte_index()
                + end_recovery.added_bytes(),
            first_token_type: tokens.first,
            last_token_type: tokens.last,
            references,
        })
    })?;
    if unclosed {
        end_recovery.suffix.push('}');
    }
    Ok(fallback)
}

/// <https://drafts.csswg.org/css-syntax-3/#typedef-declaration-value>
fn parse_declaration_value(
    input: &mut Parser,
    input_start: SourcePosition,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    url_data: &UrlExtraData,
    references: &mut References,
    end_recovery: &mut ValueEndRecovery,
) -> Result<DeclarationValueTokens, ParseError> {
    input.parse_until_before(Delimiter::Bang | Delimiter::Semicolon, |input| {
        parse_declaration_value_block(
            input,
            input_start,
            namespaces,
            url_data,
            references,
            end_recovery,
        )
    })
}

fn has_unescaped_trailing_backslash(text: &str) -> bool {
    !text
        .bytes()
        .rev()
        .take_while(|&byte| byte == b'\\')
        .count()
        .is_multiple_of(2)
}

fn has_unescaped_suffix(text: &str, delimiter: char) -> bool {
    text.strip_suffix(delimiter)
        .is_some_and(|prefix| !has_unescaped_trailing_backslash(prefix))
}

/// Like parse_declaration_value, but accept `!` and `;` since they are only invalid at the top level.
fn parse_declaration_value_block(
    input: &mut Parser,
    input_start: SourcePosition,
    namespaces: Option<&FxHashMap<Prefix, Namespace>>,
    url_data: &UrlExtraData,
    references: &mut References,
    end_recovery: &mut ValueEndRecovery,
) -> Result<DeclarationValueTokens, ParseError> {
    let mut is_first = true;
    let mut first_token_type = TokenSerializationType::Nothing;
    let mut last_token_type = TokenSerializationType::Nothing;
    let mut trailing_whitespace = None;
    let mut prev_reference_index: Option<usize> = None;
    loop {
        let token_start = input.position();
        let Ok(token) = input.next_including_whitespace_and_comments() else {
            break;
        };

        let prev_token_type = last_token_type;
        let serialization_type = token.serialization_type();
        last_token_type = serialization_type;
        if serialization_type == TokenSerializationType::WhiteSpace {
            trailing_whitespace.get_or_insert((token_start, prev_token_type));
        } else {
            trailing_whitespace = None;
        }
        if is_first {
            first_token_type = last_token_type;
            is_first = false;
        }

        macro_rules! nested {
            ($closing:expr) => {{
                let mut inner_end_position = None;
                let result = input.parse_nested_block(|input| {
                    let result = parse_declaration_value_block(
                        input,
                        input_start,
                        namespaces,
                        url_data,
                        references,
                        end_recovery,
                    )?;
                    inner_end_position = Some(input.position());
                    Ok(result)
                })?;
                if inner_end_position.unwrap() == input.position() {
                    end_recovery.suffix.push_str($closing);
                }
                result
            }};
        }
        if let Some(index) = prev_reference_index.take() {
            references.refs[index].next_token_type = serialization_type;
        }
        match *token {
            Token::Comment(_) => {
                let token_slice = input.slice_from(token_start);
                if !token_slice.ends_with("*/") {
                    end_recovery.suffix.push_str(if token_slice.ends_with('*') {
                        "/"
                    } else {
                        "*/"
                    })
                }
            },
            Token::BadUrl(..) => {
                let e = StyleParseErrorKind::BadUrlInDeclarationValueBlock;
                return Err(ParseError::custom(e));
            },
            Token::BadString(..) => {
                let e = StyleParseErrorKind::BadStringInDeclarationValueBlock;
                return Err(ParseError::custom(e));
            },
            Token::CloseParenthesis => {
                let e = StyleParseErrorKind::UnbalancedCloseParenthesisInDeclarationValueBlock;
                return Err(ParseError::custom(e));
            },
            Token::CloseSquareBracket => {
                let e = StyleParseErrorKind::UnbalancedCloseSquareBracketInDeclarationValueBlock;
                return Err(ParseError::custom(e));
            },
            Token::CloseCurlyBracket => {
                let e = StyleParseErrorKind::UnbalancedCloseCurlyBracketInDeclarationValueBlock;
                return Err(ParseError::custom(e));
            },
            Token::Function(ref name) => {
                let substitution_kind = SubstitutionFunctionKind::from_ident(name).ok();
                if let Some(substitution_kind) = substitution_kind {
                    let (name, attribute_data, fallback, inner_end) =
                        input.parse_nested_block(|input| {
                            let branch = match substitution_kind {
                                SubstitutionFunctionKind::If => {
                                    Some(SubstitutionFunctionName::Conditional(Box::new(
                                        IfFunction::parse(
                                            input,
                                            token_start,
                                            namespaces,
                                            url_data,
                                            end_recovery,
                                        )?,
                                    )))
                                },
                                SubstitutionFunctionKind::RandomItem => {
                                    Some(SubstitutionFunctionName::RandomItem(Box::new(
                                        RandomItem::parse(
                                            input,
                                            token_start,
                                            namespaces,
                                            url_data,
                                            end_recovery,
                                        )?,
                                    )))
                                },
                                _ => None,
                            };
                            if let Some(name) = branch {
                                return Ok((
                                    name,
                                    AttributeData::default(),
                                    None,
                                    input.position(),
                                ));
                            }
                            let (name, attribute_data) = parse_substitution_first_argument(
                                input,
                                token_start,
                                substitution_kind,
                                namespaces,
                                url_data,
                                end_recovery,
                            )?;
                            let fallback = if substitution_kind != SubstitutionFunctionKind::Ident
                                && input.try_parse(|input| input.expect_comma()).is_ok()
                            {
                                Some(parse_substitution_fallback(
                                    input,
                                    input_start,
                                    substitution_kind,
                                    namespaces,
                                    url_data,
                                    end_recovery,
                                )?)
                            } else {
                                None
                            };
                            // Only whitespace and comments may follow a braced argument.
                            input.expect_exhausted()?;
                            parse_declaration_value_block(
                                input,
                                input_start,
                                namespaces,
                                url_data,
                                &mut References::default(),
                                end_recovery,
                            )?;
                            Ok((name, attribute_data, fallback, input.position()))
                        })?;
                    if inner_end == input.position() {
                        end_recovery.suffix.push(')');
                    }

                    if let Some(argument) = name.argument_value() {
                        references.flags |= argument.references.flags;
                    }
                    if let Some(arguments) = name.branch_arguments() {
                        for argument in arguments {
                            references.flags |=
                                argument.value.references.flags & !ReferenceFlags::NON_CUSTOM;
                        }
                    }
                    if let Some(ref fallback) = fallback {
                        references.flags |= fallback.references.flags;
                    }

                    prev_reference_index = Some(references.refs.len());
                    let start = token_start.byte_index() - input_start.byte_index();
                    let end = input.position().byte_index() - input_start.byte_index()
                        + end_recovery.added_bytes();
                    let reference =
                        references.push(substitution_kind, name, start..end, prev_token_type);
                    reference.fallback = fallback;
                    reference.attribute_data = attribute_data;
                } else if end_recovery.track_custom_functions && parse_name(name).is_ok() {
                    let name = Atom::from(name.as_ref());
                    let mut recovery = end_recovery.for_nested_value();
                    let (value, offset, inner_end) = input.parse_nested_block(|input| {
                        input.skip_whitespace();
                        let start = input.state();
                        while !input.is_exhausted() {
                            parse_custom_function_argument(input, |input| {
                                while let Ok(token) = input.next() {
                                    // The braces group an argument and do not become part
                                    // of its declaration value.
                                    if matches!(token, Token::Delim('!') | Token::Semicolon) {
                                        return Err(ParseError::unexpected_token());
                                    }
                                }
                                Ok(())
                            })?;
                            if !input.is_exhausted() {
                                input.expect_comma()?;
                            }
                        }
                        input.reset(&start);
                        let offset = start.position().byte_index() - token_start.byte_index();
                        let value = VariableValue::parse_with_recovery(
                            input,
                            namespaces,
                            url_data,
                            &mut recovery,
                        )?;
                        Ok((value, offset, input.position()))
                    })?;
                    end_recovery.suffix.push_str(&recovery.suffix);
                    end_recovery.drop_trailing_backslash |= recovery.drop_trailing_backslash;
                    if inner_end == input.position() {
                        end_recovery.suffix.push(')');
                    }
                    references.flags |= value.references.flags | ReferenceFlags::FUNCTION;
                    let namespaces = namespaces
                        .map(|ns| ns.iter().map(|(p, n)| (p.clone(), n.clone())).collect());
                    prev_reference_index = Some(references.refs.len());
                    references.refs.push(SubstitutionFunctionReference {
                        name: SubstitutionFunctionName::Function(
                            name,
                            Box::new(UnparsedSubstitutionArgument {
                                value,
                                namespaces,
                                offset,
                            }),
                        ),
                        start: token_start.byte_index() - input_start.byte_index(),
                        end: input.position().byte_index() - input_start.byte_index()
                            + end_recovery.added_bytes(),
                        prev_token_type,
                        next_token_type: TokenSerializationType::Nothing,
                        fallback: None,
                        attribute_data: AttributeData::default(),
                        substitution_kind: SubstitutionFunctionKind::Function,
                    });
                } else {
                    nested!(")");
                }
            },
            Token::ParenthesisBlock => {
                nested!(")");
            },
            Token::CurlyBracketBlock => {
                nested!("}");
            },
            Token::SquareBracketBlock => {
                nested!("]");
            },
            Token::QuotedString(_) => {
                let token_slice = input.slice_from(token_start);
                let quote = char::from(token_slice.as_bytes()[0]);
                debug_assert!(matches!(quote, '"' | '\''));
                if token_slice.len() == 1 || !has_unescaped_suffix(token_slice, quote) {
                    // A dangling escape at EOF in a string contributes no character.
                    end_recovery.drop_trailing_backslash |=
                        has_unescaped_trailing_backslash(token_slice);
                    end_recovery.suffix.push(quote);
                }
            },
            Token::Ident(ref value)
            | Token::AtKeyword(ref value)
            | Token::Hash(ref value)
            | Token::IDHash(ref value)
            | Token::UnquotedUrl(ref value)
            | Token::Dimension {
                unit: ref value, ..
            } => {
                references.flags.insert(ReferenceFlags::from_unit(value));
                let ends_in_replacement = value.ends_with('�');
                let is_unquoted_url = matches!(token, Token::UnquotedUrl(_));
                let token_slice = input.slice_from(token_start);
                if ends_in_replacement && token_slice.ends_with('\\') {
                    // The decoded token ends in U+FFFD only if the last
                    // backslash was an escape at EOF.
                    end_recovery.replace_trailing_escape();
                }
                if is_unquoted_url && !has_unescaped_suffix(token_slice, ')') {
                    end_recovery.suffix.push(')');
                }
            },
            _ => {},
        };
    }
    Ok(DeclarationValueTokens {
        first: first_token_type,
        last: last_token_type,
        trailing_whitespace,
    })
}

/// Parse <attr-type> = type( <syntax> ) | raw-string | number | <attr-unit>.
/// https://drafts.csswg.org/css-values-5/#attr-notation
fn parse_attr_type(input: &mut Parser) -> AttributeType {
    input
        .try_parse(|input| {
            Ok(match input.next()? {
                Token::Function(name) if name.eq_ignore_ascii_case("type") => {
                    let syntax = input.parse_nested_block(SyntaxDescriptor::from_css_parser)?;
                    // <url> is not an allowed syntax component for attr(), even
                    // in a list or an alternative that matches another type.
                    if syntax.components.iter().any(|component| {
                        matches!(component.name(), ComponentName::DataType(DataType::Url))
                    }) {
                        AttributeType::Invalid
                    } else {
                        AttributeType::Type(syntax)
                    }
                },
                Token::Ident(ident) => {
                    if ident.eq_ignore_ascii_case("raw-string") {
                        AttributeType::RawString
                    } else if let Ok(unit) = AttrUnit::from_ident(ident) {
                        AttributeType::Unit(unit)
                    } else {
                        AttributeType::Invalid
                    }
                },
                Token::Delim('%') => AttributeType::Unit(AttrUnit::Percentage),
                _ => return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError)),
            })
        })
        .unwrap_or(AttributeType::None)
}

/// Attribute values may reference other substitution functions we may need to process.
/// See step 6: https://drafts.csswg.org/css-values-5/#attr-substitution
pub fn get_attr_value_for_cycle_resolution(
    name: &Name,
    attribute_data: &AttributeData,
    url_data: &UrlExtraData,
    attribute_tracker: &mut AttributeTracker,
) -> Result<ComputedRegisteredValue, ()> {
    let namespace = match attribute_data.namespace {
        ParsedNamespace::Known(ref ns) => ns,
        ParsedNamespace::Unknown => return Err(()),
    };
    let attr = LocalName::with_name(name, |local_name| {
        attribute_tracker.query(local_name, namespace).ok_or(())
    })?;
    let mut parser = Parser::new(&attr);
    // TODO(Bug 2021110): Support namespaced attributes in chained references.
    // Typed attribute contents participate in function substitution and cycle
    // detection just like a custom property in the same scope.
    let mut value = if cfg!(feature = "moli") {
        VariableValue::parse_function_value(&mut parser, None, url_data)
    } else {
        VariableValue::parse(&mut parser, None, url_data)
    }
    .map_err(|_| ())?;
    if let Some(scope) = &attribute_data.bindings {
        scope.bind_references(&mut value.references);
    }
    Ok(ComputedRegisteredValue::universal(Arc::new(value)))
}

/// Parse typed attribute values consistently during dependency traversal and substitution.
fn parse_typed_attr_value(
    attr: &str,
    syntax: &SyntaxDescriptor,
    url_data: &UrlExtraData,
    scope: Option<&RandomScope>,
) -> Option<SpecifiedRegisteredValue> {
    SpecifiedRegisteredValue::parse_for_property(
        &mut Parser::new(attr),
        syntax,
        url_data,
        None,
        AllowComputationallyDependent::Yes,
        AttrTaint::default(),
        scope,
    )
    .ok()
}

/// See https://drafts.csswg.org/css-variables-2/#invalid-at-computed-value-time
pub fn handle_invalid_at_computed_value_time(
    name: &Name,
    registration: &PropertyDescriptors,
    context: &mut computed::Context,
) {
    if context.function_scope.is_none() && !registration.is_universal() {
        // For the root element, inherited maps are empty. We should just
        // use the initial value if any, rather than removing the name.
        if registration.inherits() && !context.builder.is_root_element {
            let inherited = context.builder.inherited_style.custom_properties();
            if let Some(value) = inherited.get(registration, name) {
                context.builder.substitution_functions.insert_var(
                    registration,
                    name,
                    value.clone(),
                );
                return;
            }
        } else if let Some(ref initial_value) = registration.initial_value {
            if let Ok(initial_value) = compute_value(
                Some(RandomProperty::Custom(name)),
                &initial_value.css,
                &initial_value.url_data,
                registration,
                context,
                AttrTaint::default(),
            ) {
                context.builder.substitution_functions.insert_var(
                    registration,
                    name,
                    initial_value,
                );
                return;
            }
        }
    }
    context
        .builder
        .substitution_functions
        .remove_var(registration, name);
}

/// Replace substitution functions in a pre-existing variable value.
/// A cascade-dependent keyword leaves the value untouched and asks the caller to roll back.
pub fn substitute_references_if_needed_and_apply(
    name: &Name,
    kind: SubstitutionFunctionKind,
    value: &Arc<VariableValue>,
    stylist: &Stylist,
    context: &mut computed::Context,
    attribute_tracker: &mut AttributeTracker,
) -> Option<RevertKind> {
    substitute_and_apply(name, kind, value, stylist, context, attribute_tracker, None)
}

/// Resolves a cascaded custom property during animation sampling. If
/// substitution encounters a pending dependency, leave the value untouched so
/// the caller can sample the dependency and retry.
pub fn resolve_cascaded_custom_property(
    name: &Name,
    value: &Arc<VariableValue>,
    stylist: &Stylist,
    context: &mut computed::Context,
    attribute_tracker: &mut AttributeTracker,
    lookup: PropertyDependencyLookup<'_>,
) {
    substitute_and_apply(
        name,
        SubstitutionFunctionKind::Var,
        value,
        stylist,
        context,
        attribute_tracker,
        Some(lookup),
    );
}

fn substitute_and_apply(
    name: &Name,
    kind: SubstitutionFunctionKind,
    value: &Arc<VariableValue>,
    stylist: &Stylist,
    context: &mut computed::Context,
    attribute_tracker: &mut AttributeTracker,
    lookup: Option<PropertyDependencyLookup<'_>>,
) -> Option<RevertKind> {
    debug_assert!(matches!(
        kind,
        SubstitutionFunctionKind::Var | SubstitutionFunctionKind::Attr
    ));
    let is_var = matches!(kind, SubstitutionFunctionKind::Var);
    let registration = context.custom_property_registration(stylist, name);
    if is_var
        && !value.has_references()
        && registration.is_universal()
        && context.function_scope.is_none()
    {
        // Trivial path: no references and no need to compute the value, just apply it directly.
        let computed_value = ComputedRegisteredValue::universal(Arc::clone(value));
        context
            .builder
            .substitution_functions
            .insert_var(registration, name, computed_value);
        return None;
    }

    let url_data = &value.url_data;
    let mut traversal = SubstitutionTraversal {
        lookup,
        // Attribute values may be reused by several declarations. Wait for
        // the consuming property before expanding their random keys.
        early_random: is_var.then(|| RandomScope::new(RandomProperty::Custom(name), context, true)),
        ..Default::default()
    };
    let substitution = substitute_internal(
        value,
        &context.builder.substitution_functions,
        stylist,
        context,
        attribute_tracker,
        &mut traversal,
        None,
        None,
    );

    if traversal.deferred {
        return None;
    }
    if context.has_pending_function_dependency() {
        // The caller must visit the newly discovered dependency before applying a result.
        return None;
    }

    let Ok(substitution) = substitution else {
        if is_var {
            handle_invalid_at_computed_value_time(name, registration, context);
        } else {
            context.builder.substitution_functions.remove_attr(name);
        }
        return None;
    };

    // If variable fallback results in a wide keyword, deal with it now.
    let inherited = context.builder.inherited_style.custom_properties();
    if is_var {
        let css = &substitution.css;
        let css_wide_kw = {
            let mut input = Parser::new(css);
            input.try_parse(CSSWideKeyword::parse)
        };

        if let Ok(kw) = css_wide_kw {
            if let Some(ref scope) = context.function_scope {
                let value = match kw {
                    CSSWideKeyword::Initial => scope.initial_value(name).cloned(),
                    CSSWideKeyword::Inherit => {
                        inherited_custom_property_value(name, stylist, context).and_then(|value| {
                            let variable = value.to_variable_value();
                            let url_data = variable.url_data.clone();
                            Substitution::from_value(variable, value.attr_tainted)
                                .into_value(Some(name), &url_data, registration, context)
                                .ok()
                        })
                    },
                    _ => None,
                };
                let variables = &mut context.builder.substitution_functions;
                if let Some(value) = value {
                    variables.insert_var(registration, name, value);
                } else {
                    variables.remove_var(registration, name);
                }
                return None;
            }
            if let Some(revert_kind) = kw.revert_kind() {
                return Some(revert_kind);
            }
            match (kw, registration.inherits(), context.is_root_element()) {
                (CSSWideKeyword::Initial, _, _)
                | (CSSWideKeyword::Unset, false, _)
                | (CSSWideKeyword::Unset, true, true)
                | (CSSWideKeyword::Inherit, _, true) => {
                    remove_and_insert_initial_value(
                        name,
                        registration,
                        &mut context.builder.substitution_functions,
                    );
                },
                (CSSWideKeyword::Inherit, _, false) | (CSSWideKeyword::Unset, true, false) => {
                    match inherited.get(registration, name) {
                        Some(value) => {
                            context.builder.substitution_functions.insert_var(
                                registration,
                                name,
                                value.clone(),
                            );
                        },
                        None => {
                            context
                                .builder
                                .substitution_functions
                                .remove_var(registration, name);
                        },
                    };
                },
                (
                    CSSWideKeyword::Revert
                    | CSSWideKeyword::RevertLayer
                    | CSSWideKeyword::RevertRule,
                    ..,
                ) => {
                    unreachable!()
                },
            }
            return None;
        }
    }

    if let Some(lookup) = traversal.lookup
        && !custom_property_dependencies_ready(
            registration,
            value,
            &substitution.css,
            context.is_root_element(),
            lookup,
        )
    {
        return None;
    }

    match kind {
        SubstitutionFunctionKind::Var => {
            let value = substitution.into_value(Some(name), url_data, registration, context);
            // An untyped function result only resolves its units here.
            if context.has_pending_function_dependency() {
                return None;
            }
            let value = match value {
                Ok(v) => v,
                Err(()) => {
                    handle_invalid_at_computed_value_time(name, registration, context);
                    return None;
                },
            };
            context
                .builder
                .substitution_functions
                .insert_var(registration, name, value);
        },
        SubstitutionFunctionKind::Attr => {
            let mut value = ComputedRegisteredValue::universal(Arc::new(VariableValue::new(
                substitution.css.into_owned(),
                url_data,
                substitution.first_token_type,
                substitution.last_token_type,
            )));
            value.attr_tainted |= substitution.attr_tainted;
            context
                .builder
                .substitution_functions
                .insert_attr(name, value);
        },
        SubstitutionFunctionKind::Env
        | SubstitutionFunctionKind::Inherit
        | SubstitutionFunctionKind::Ident
        | SubstitutionFunctionKind::If
        | SubstitutionFunctionKind::RandomItem
        | SubstitutionFunctionKind::Function => {
            unreachable!("Only custom properties and attributes have cascade entries")
        },
    }
    None
}

#[derive(Default, Debug)]
struct Substitution<'a> {
    css: Cow<'a, str>,
    first_token_type: TokenSerializationType,
    last_token_type: TokenSerializationType,
    attr_tainted: bool,
}

impl<'a> Substitution<'a> {
    fn from_value(v: VariableValue, attr_tainted: bool) -> Self {
        Substitution {
            css: v.css.into(),
            first_token_type: v.first_token_type,
            last_token_type: v.last_token_type,
            attr_tainted,
        }
    }

    fn into_value(
        self,
        name: Option<&Name>,
        url_data: &UrlExtraData,
        registration: &PropertyDescriptors,
        computed_context: &computed::Context,
    ) -> Result<ComputedRegisteredValue, ()> {
        if registration.is_universal() {
            let mut value = ComputedRegisteredValue::universal(Arc::new(VariableValue::new(
                self.css.into_owned(),
                url_data,
                self.first_token_type,
                self.last_token_type,
            )));
            value.attr_tainted |= self.attr_tainted;
            return Ok(value);
        }
        let taint = if self.attr_tainted {
            // Per spec: substitution value of an arbitrary substitution function is
            // attr()-tainted as a whole if any attr()-tainted values were involved
            // in creating that substitution value.
            // https://drafts.csswg.org/css-values-5/#attr-security
            AttrTaint::new_fully_tainted(self.css.len())
        } else {
            AttrTaint::default()
        };
        let mut v = compute_value(
            name.map(RandomProperty::Custom),
            &self.css,
            url_data,
            registration,
            computed_context,
            taint,
        )?;
        v.attr_tainted |= self.attr_tainted;
        Ok(v)
    }

    fn new(
        css: Cow<'a, str>,
        first_token_type: TokenSerializationType,
        last_token_type: TokenSerializationType,
        attr_tainted: bool,
    ) -> Self {
        Self {
            css,
            first_token_type,
            last_token_type,
            attr_tainted,
        }
    }
}

/// Result of var(), env(), and attr() substitution.
#[derive(Debug)]
pub struct SubstitutionResult<'a> {
    /// The resolved CSS string after substitution.
    pub css: Cow<'a, str>,
    /// Regions in the `css` string that are attr()-tainted, if any.
    pub attr_taint: AttrTaint,
}

fn compute_value(
    property: Option<RandomProperty>,
    css: &str,
    url_data: &UrlExtraData,
    registration: &PropertyDescriptors,
    computed_context: &computed::Context,
    attr_taint: AttrTaint,
) -> Result<ComputedRegisteredValue, ()> {
    debug_assert!(!registration.is_universal());

    use crate::values::computed::ToComputedValue;
    let value = SpecifiedRegisteredValue::parse_for_property(
        &mut Parser::new(css),
        registration.syntax.as_ref().ok_or(())?,
        url_data,
        None,
        AllowComputationallyDependent::Yes,
        attr_taint,
        property
            .map(|property| RandomScope::new(property, computed_context, false))
            .as_ref(),
    )
    .map_err(|_| ())?;
    Ok(value.to_computed_value(computed_context))
}

/// Removes the named registered custom property and inserts its uncomputed initial value.
pub(crate) fn remove_and_insert_initial_value(
    name: &Name,
    registration: &PropertyDescriptors,
    substitution_functions: &mut ComputedSubstitutionFunctions,
) {
    substitution_functions.remove_var(registration, name);
    if let Some(ref initial_value) = registration.initial_value {
        let value = ComputedRegisteredValue::universal(Arc::clone(initial_value));
        substitution_functions.insert_var(registration, name, value);
    }
}

// Preserve comments inside the original token sequence. At a substitution boundary, the
// surrounding tokens can come from different values, so let push() insert any separator they need.
fn trim_substitution_comments(
    css: &str,
    first: TokenSerializationType,
    last: TokenSerializationType,
    trim_leading: bool,
    trim_trailing: bool,
) -> (&str, TokenSerializationType, TokenSerializationType) {
    let trim_leading = trim_leading && css.starts_with("/*");
    let trim_trailing =
        trim_trailing && last == TokenSerializationType::DelimSlash && css.ends_with("*/");
    if !trim_leading && !trim_trailing {
        return (css, first, last);
    }

    let mut first_token = None;
    let mut last_token = (0, last);
    let mut input = Parser::new(css);
    let mut offset = 0;
    loop {
        let start = offset + input.position().byte_index();
        let Ok(token) = input.next_including_whitespace_and_comments() else {
            break;
        };
        if matches!(token, Token::Comment(_)) {
            continue;
        }
        let token_type = token.serialization_type();
        first_token.get_or_insert((start, token_type));
        if !trim_trailing {
            break;
        }
        let opens_block = matches!(
            token,
            Token::Function(_)
                | Token::ParenthesisBlock
                | Token::SquareBracketBlock
                | Token::CurlyBracketBlock
        );
        let end = offset + input.position().byte_index();
        last_token = (end, token_type);
        if opens_block {
            // A fragment can end inside a block at the next reference. Read the block's tokens
            // as part of the fragment instead of having the parser skip to the closing delimiter.
            offset = end;
            input = Parser::new(&css[offset..]);
        }
    }

    let Some(first_token) = first_token else {
        // A custom property can contain only comments.
        return (css, first, last);
    };
    let (start, first) = if trim_leading {
        first_token
    } else {
        (0, first)
    };
    let (end, last) = if trim_trailing {
        last_token
    } else {
        (css.len(), last)
    };
    (&css[start..end], first, last)
}

/// Called before reading a property during animation sampling. Return false to
/// defer evaluation until the dependency has been sampled.
pub type PropertyDependencyLookup<'a> = &'a mut dyn FnMut(PropertyDeclarationId<'_>) -> bool;

/// Check registered property's non-custom dependencies after variable substitution.
pub fn custom_property_dependencies_ready(
    registration: &PropertyDescriptors,
    specified: &VariableValue,
    css: &str,
    is_root: bool,
    lookup: PropertyDependencyLookup<'_>,
) -> bool {
    use crate::properties::cascade::find_non_custom_references;
    use crate::properties_and_values::syntax::data_type::DependentDataTypes;

    if registration.is_universal() {
        return true;
    }
    let supports_length = registration.syntax.as_ref().is_some_and(|syntax| {
        syntax
            .dependent_types()
            .intersects(DependentDataTypes::LENGTH)
    });
    let flags = if supports_length && css != specified.css {
        // Substitution can introduce units or discard them with an unused
        // fallback. Inspect the actual resolved value.
        VariableValue::parse(&mut Parser::new(css), None, &specified.url_data)
            .map_or(ReferenceFlags::empty(), |value| value.references.flags)
    } else {
        specified.references.flags
    };
    let mut ready = true;
    find_non_custom_references(registration, flags, is_root).for_each_non_custom(is_root, |id| {
        if ready {
            ready = lookup(PropertyDeclarationId::Longhand(
                id.to_prioritary_id().to_longhand(),
            ));
        }
    });
    ready
}

#[derive(Default)]
pub(crate) struct SubstitutionTraversal<'a, 'property> {
    function_index: usize,
    early_random: Option<RandomScope<'property>>,
    seen: SmallVec<[Name; 8]>,
    lookup: Option<PropertyDependencyLookup<'a>>,
    deferred: bool,
}

fn do_substitute_chunk<'a>(
    css: &'a str,
    start: usize,
    end: usize,
    first_token_type: TokenSerializationType,
    last_token_type: TokenSerializationType,
    url_data: &UrlExtraData,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    references: &'a [SubstitutionFunctionReference],
    attribute_tracker: &mut AttributeTracker,
    traversal: &mut SubstitutionTraversal,
    mut attr_taint: Option<&mut AttrTaint>,
    mut unresolved_condition_values: Option<&mut usize>,
) -> Result<Substitution<'a>, ()> {
    if start == end {
        // Empty string. Easy.
        return Ok(Substitution::default());
    }
    // Easy case: no references involved.
    if references.is_empty() {
        let result = &css[start..end];
        return Ok(Substitution::new(
            Cow::Borrowed(result),
            first_token_type,
            last_token_type,
            Default::default(),
        ));
    }

    let mut substituted = ComputedValue::empty(url_data);
    let mut next_token_type = first_token_type;
    let mut cur_pos = start;
    let mut attr_tainted = false;
    let references = references.iter();
    for reference in references {
        if reference.start != cur_pos {
            substituted.push(
                &css[cur_pos..reference.start],
                next_token_type,
                reference.prev_token_type,
                /* trim_leading_comments */ cur_pos != start,
                /* trim_trailing_comments */ true,
                /* attr_taint */ None,
            )?;
        }

        let substitution = match substitute_one_reference(
            css,
            url_data,
            substitution_functions,
            reference,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
        ) {
            Ok(value) => value,
            Err(()) => {
                let unresolved = unresolved_condition_values.as_deref_mut().ok_or(())?;
                *unresolved += 1;
                Substitution::new(
                    Cow::Borrowed(&css[reference.start..reference.end]),
                    TokenSerializationType::Function,
                    TokenSerializationType::Other,
                    false,
                )
            },
        };

        // Optimize the property: var(--...) case to avoid allocating at all.
        if reference.start == start && reference.end == end {
            if let Some(taint) = attr_taint.filter(|_| substitution.attr_tainted) {
                taint.push(start, substitution.css.len());
            }
            return Ok(substitution);
        }

        substituted.push(
            &substitution.css,
            substitution.first_token_type,
            substitution.last_token_type,
            /* trim_leading_comments */ reference.start != start,
            /* trim_trailing_comments */ reference.end != end,
            attr_taint
                .as_deref_mut()
                .filter(|_| substitution.attr_tainted),
        )?;
        attr_tainted |= substitution.attr_tainted;
        next_token_type = reference.next_token_type;
        cur_pos = reference.end;
    }
    // Push the rest of the value if needed.
    if cur_pos != end {
        substituted.push(
            &css[cur_pos..end],
            next_token_type,
            last_token_type,
            /* trim_leading_comments */ true,
            /* trim_trailing_comments */ false,
            /* attr_taint */ None,
        )?;
    }
    Ok(Substitution::from_value(substituted, attr_tainted))
}

fn quoted_css_string(src: &str) -> String {
    let mut dest = String::with_capacity(src.len() + 2);
    cssparser::serialize_string(src, &mut dest).unwrap();
    dest
}

/// Parse exactly one number token, excluding surrounding whitespace and comments.
/// Keep its representation to preserve integer flags, signed zero and exponents
/// without introducing another floating-point conversion during substitution.
fn parse_attr_number_token(attr: &str) -> Option<&str> {
    Parser::new(attr)
        .parse_entirely(|input| -> Result<_, ParseError> {
            input.skip_whitespace();
            let start = input.position();
            input.expect_number()?;
            Ok(input.slice_from(start))
        })
        .ok()
}

fn substitute_one_reference<'a>(
    css: &'a str,
    url_data: &UrlExtraData,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    reference: &'a SubstitutionFunctionReference,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
    traversal: &mut SubstitutionTraversal,
) -> Result<Substitution<'a>, ()> {
    if let SubstitutionFunctionName::RandomItem(function) = &reference.name {
        let (item, tainted) = function.select(
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
        )?;
        let mut result = substitute_internal(
            item,
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
            None,
            None,
        )?;
        result.attr_tainted |= tainted;
        return Ok(result);
    }
    if let SubstitutionFunctionName::Conditional(function) = &reference.name {
        return function.substitute(
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
        );
    }
    if reference.substitution_kind == SubstitutionFunctionKind::Ident {
        let argument = reference.argument_value().ok_or(())?;
        let substituted = substitute_internal(
            argument,
            substitution_functions,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
            None,
            None,
        )?;
        let mut parse_context = ident_function_parser_context(&argument.url_data);
        let function = parse_context
            .parse_with_random_scope(traversal.early_random.as_ref(), |context| {
                Parser::new(&substituted.css)
                    .parse_entirely(|input| SpecifiedIdentFunction::parse_arguments(context, input))
            })
            .map_err(|_| ())?;
        let ident = function.resolve_ident(computed_context).ok_or(())?;
        return Ok(Substitution::new(
            Cow::Owned(ident.to_css_string()),
            TokenSerializationType::Ident,
            TokenSerializationType::Ident,
            substituted.attr_tainted,
        ));
    }
    if let SubstitutionFunctionName::Function(name, arguments) = &reference.name {
        let namespaces = arguments
            .namespaces
            .as_ref()
            .map(|ns| ns.iter().cloned().collect());
        let bindings = &substitution_functions.custom_properties;
        let call = computed::FunctionCall::new(
            computed_context.function_scope.map(|scope| scope.call),
            traversal.early_random.as_ref().map(|scope| scope.property),
            name,
            traversal.function_index,
        );
        traversal.function_index += 1;
        let (css, tainted) = match computed_context.function_scope {
            Some(ref scope) => {
                (scope.resolve)(scope, call, &arguments.value, namespaces.as_ref(), bindings)
            },
            None => computed_context.resolve_style_function.ok_or(())?(
                computed_context,
                call,
                &arguments.value,
                namespaces.as_ref(),
                bindings,
                attribute_tracker,
            ),
        }?;
        let mut input = Parser::new(&css);
        let value = VariableValue::parse(&mut input, None, url_data).map_err(|_| ())?;
        return Ok(Substitution::from_value(value, tainted));
    }
    let simple_attr_subst = |s: &str| {
        Some(Substitution::new(
            Cow::Owned(quoted_css_string(s)),
            TokenSerializationType::Nothing,
            TokenSerializationType::Nothing,
            /* attr_tainted */ true,
        ))
    };
    let (argument, argument_attr_tainted) = reference.resolve_argument(
        substitution_functions,
        stylist,
        computed_context,
        attribute_tracker,
        traversal,
    );
    let substitution = match (reference.substitution_kind, argument) {
        (SubstitutionFunctionKind::Var, Some((name, _))) => {
            if let Some(lookup) = traversal.lookup.as_mut() {
                if !lookup(PropertyDeclarationId::Custom(&name)) {
                    traversal.deferred = true;
                    return Err(());
                }
            }
            let registration = computed_context.custom_property_registration(stylist, &name);
            let value = substitution_functions
                .get_var(registration, &name)
                .filter(|value| {
                    !computed_context
                        .function_scope
                        .as_ref()
                        .is_some_and(|scope| scope.awaits_caller_binding(&name, registration, value))
                });
            match value {
                None => None,
                // If the referenced value is itself still unresolved (i.e. it has references),
                // we are substituting against a partially-resolved map. Resolve it recursively,
                // guarding against cycles; an invalid dynamic name or unresolved primary must
                // fall through to this reference's fallback rather than aborting substitution.
                Some(v) => match v.as_universal() {
                    Some(u) if u.has_references() => {
                        if traversal.seen.contains(&name) {
                            None
                        } else {
                            traversal.seen.push(name.clone());
                            let result = substitute_internal(
                                u,
                                substitution_functions,
                                stylist,
                                computed_context,
                                attribute_tracker,
                                traversal,
                                /* attr_taint */ None,
                                None,
                            );
                            traversal.seen.pop();
                            match result {
                                Ok(mut substitution) => {
                                    substitution.attr_tainted |= v.attr_tainted;
                                    Some(substitution)
                                },
                                Err(()) => None,
                            }
                        }
                    },
                    _ => Some(Substitution::from_value(
                        v.to_variable_value(),
                        v.attr_tainted,
                    )),
                },
            }
        },
        (SubstitutionFunctionKind::Env, Some((name, _))) => {
            let device = stylist.device();
            device
                .environment()
                .get(&name, device, url_data)
                .map(|v| Substitution::from_value(v, /* attr_tainted */ false))
        },
        (SubstitutionFunctionKind::Inherit, Some((name, _))) => {
            inherited_custom_property_value(&name, stylist, computed_context).map(|value| {
                Substitution::from_value(value.to_variable_value(), value.attr_tainted)
            })
        },
        // https://drafts.csswg.org/css-values-5/#attr-substitution
        (SubstitutionFunctionKind::Attr, Some((name, attribute_data))) => {
            #[cfg(feature = "gecko")]
            let local_name = LocalName::cast(&name);
            #[cfg(feature = "servo")]
            let _local_name = LocalName::from(name.as_ref());
            let namespace = match attribute_data.namespace {
                ParsedNamespace::Known(ref ns) => Some(ns),
                ParsedNamespace::Unknown => None,
            };
            namespace
                .and_then(|namespace| {
                    LocalName::with_name(&name, |local_name| {
                        attribute_tracker.query(local_name, namespace)
                    })
                })
                .map_or_else(
                    || {
                        // Special case when fallback and <attr-type> are omitted.
                        // See FAILURE: https://drafts.csswg.org/css-values-5/#attr-substitution
                        if reference.fallback.is_none()
                            && attribute_data.kind == AttributeType::None
                        {
                            simple_attr_subst("")
                        } else {
                            None
                        }
                    },
                    |attr| {
                        let attr = if let AttributeType::Type(_) = &attribute_data.kind {
                            // If we're evaluating a container query, we haven't run the cascade
                            // and populated substitution_functions.attributes, so we can't do the
                            // get_attr() lookup here.
                            // TODO: This means chained attr() references will not work reliably in
                            // container style queries:
                            // https://bugzilla.mozilla.org/show_bug.cgi?id=2028861
                            if computed_context.in_container_query {
                                attr
                            } else {
                                substitution_functions
                                    .get_attr(&attribute_data.cache_key(&name))
                                    .map(|v| v.to_variable_value())?
                                    .css
                            }
                        } else {
                            attr
                        };
                        match &attribute_data.kind {
                            AttributeType::Unit(unit) => {
                                let css = {
                                    let mut s = parse_attr_number_token(&attr)?.to_owned();
                                    s.push_str(unit.as_ref());
                                    s
                                };
                                let serialization = match unit {
                                    AttrUnit::Number => TokenSerializationType::Number,
                                    AttrUnit::Percentage => TokenSerializationType::Percentage,
                                    _ => TokenSerializationType::Dimension,
                                };
                                let value =
                                    ComputedValue::new(css, url_data, serialization, serialization);
                                Some(Substitution::from_value(
                                    value, /* attr_tainted */ true,
                                ))
                            },
                            AttributeType::Type(syntax) => {
                                let value = parse_typed_attr_value(
                                    &attr,
                                    syntax,
                                    url_data,
                                    traversal.early_random.as_ref(),
                                )?;
                                let value = value.to_variable_value();
                                Some(Substitution::from_value(
                                    value, /* attr_tainted */ true,
                                ))
                            },
                            AttributeType::RawString | AttributeType::None => {
                                simple_attr_subst(&attr)
                            },
                            AttributeType::Invalid => None,
                        }
                    },
                )
        },
        (
            SubstitutionFunctionKind::Ident
            | SubstitutionFunctionKind::If
            | SubstitutionFunctionKind::RandomItem
            | SubstitutionFunctionKind::Function,
            _,
        ) => {
            unreachable!()
        },
        (_, None) => None,
    };

    if traversal.deferred {
        return Err(());
    }
    let mut substitution = if let Some(substitution) = substitution {
        substitution
    } else {
        let fallback = reference.fallback.as_ref().ok_or(())?;
        do_substitute_chunk(
            css,
            fallback.start.get(),
            fallback.end,
            fallback.first_token_type,
            fallback.last_token_type,
            url_data,
            substitution_functions,
            stylist,
            computed_context,
            &fallback.references.refs,
            attribute_tracker,
            traversal,
            /* attr_taint */ None,
            None,
        )?
    };
    substitution.attr_tainted |= argument_attr_tainted;
    Ok(substitution)
}

/// Replace substitution functions. Condition parsing can retain failed references
/// until it knows whether they are part of style comparison values.
fn substitute_internal<'a>(
    variable_value: &'a VariableValue,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
    traversal: &mut SubstitutionTraversal,
    mut attr_taint: Option<&mut AttrTaint>,
    unresolved_condition_values: Option<&mut usize>,
) -> Result<Substitution<'a>, ()> {
    let mut result = do_substitute_chunk(
        &variable_value.css,
        /* start = */ 0,
        /* end = */ variable_value.css.len(),
        variable_value.first_token_type,
        variable_value.last_token_type,
        &variable_value.url_data,
        substitution_functions,
        stylist,
        computed_context,
        &variable_value.references.refs,
        attribute_tracker,
        traversal,
        attr_taint.as_deref_mut(),
        unresolved_condition_values,
    )?;
    // A value committed by an animation can already be tainted even if
    // substitution has removed every reference to the original attribute.
    if variable_value.explicitly_attr_tainted {
        result.attr_tainted = true;
        if let Some(taint) = attr_taint {
            *taint = AttrTaint::new_fully_tainted(result.css.len());
        }
    }
    Ok(result)
}

/// Replace substitution functions, returning the resulting CSS string.
pub fn substitute<'a>(
    variable_value: &'a VariableValue,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
) -> Result<SubstitutionResult<'a>, ()> {
    substitute_with_property_lookup(
        variable_value,
        substitution_functions,
        stylist,
        computed_context,
        attribute_tracker,
        None,
    )
}

/// Substitute against a map whose animated custom properties may still be
/// pending. The caller can sample a deferred property and retry with its value.
pub fn substitute_with_property_lookup<'a>(
    variable_value: &'a VariableValue,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
    lookup: Option<PropertyDependencyLookup<'_>>,
) -> Result<SubstitutionResult<'a>, ()> {
    substitute_for_property(
        variable_value,
        substitution_functions,
        stylist,
        computed_context,
        attribute_tracker,
        lookup,
        None,
    )
}

pub(crate) fn substitute_for_property<'a>(
    variable_value: &'a VariableValue,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
    lookup: Option<PropertyDependencyLookup<'_>>,
    property: Option<&'static str>,
) -> Result<SubstitutionResult<'a>, ()> {
    debug_assert!(variable_value.has_references());
    let mut attr_taint = AttrTaint::default();
    let v = substitute_internal(
        variable_value,
        substitution_functions,
        stylist,
        computed_context,
        attribute_tracker,
        &mut SubstitutionTraversal {
            lookup,
            early_random: property
                .map(|name| RandomScope::new(RandomProperty::Named(name), computed_context, true)),
            ..Default::default()
        },
        Some(&mut attr_taint),
        None,
    )?;
    Ok(SubstitutionResult {
        css: v.css,
        attr_taint,
    })
}

/// Resolve an argument in the caller's context and compute its parameter type.
pub(crate) fn compute_function_argument(
    name: &Name,
    value: &VariableValue,
    registration: &PropertyDescriptors,
    stylist: &Stylist,
    context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
) -> Option<ComputedRegisteredValue> {
    let mut substitution = substitute_internal(
        value,
        &context.builder.substitution_functions,
        stylist,
        context,
        attribute_tracker,
        &mut SubstitutionTraversal {
            early_random: Some(RandomScope::new(
                RandomProperty::Custom(name),
                context,
                true,
            )),
            ..Default::default()
        },
        None,
        None,
    )
    .ok()?;
    substitution.attr_tainted |= value.explicitly_attr_tainted;
    if CSSWideKeyword::parse(&mut Parser::new(&substitution.css)).is_ok() {
        return None;
    }
    substitution
        .into_value(Some(name), &value.url_data, registration, context)
        .ok()
}

/// Compute the return value in the function's scope. Keep serialization outside
/// the generic element cascade so its callers share one set of CSS serializers.
pub(crate) fn compute_function_result(
    result: &VariableValue,
    return_type: &SyntaxDescriptor,
    stylist: &Stylist,
    context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
) -> Result<(String, bool), ()> {
    let (css, attr_taint) = if result.has_references() {
        let substituted = substitute_for_property(
            result,
            &context.builder.substitution_functions,
            stylist,
            context,
            attribute_tracker,
            None,
            Some("result"),
        )?;
        (substituted.css, substituted.attr_taint)
    } else {
        (Cow::Borrowed(result.css_text()), Default::default())
    };
    let tainted = !attr_taint.is_empty() || result.explicitly_attr_tainted;
    if return_type.is_universal() {
        return Ok((css.into_owned(), tainted));
    }
    let registration = PropertyDescriptors {
        syntax: Some(return_type.clone()),
        inherits: None,
        initial_value: None,
    };
    compute_value(
        Some(RandomProperty::Named("result")),
        &css,
        &result.url_data,
        &registration,
        context,
        attr_taint,
    )
    .map(|value| (value.to_css_string(), tainted || value.attr_tainted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_variable_value(css: &str) -> VariableValue {
        let url_data = UrlExtraData::from(url::Url::parse("https://example.test/").unwrap());
        let input = css;
        let mut parser = Parser::new(input);
        VariableValue::parse(&mut parser, None, &url_data).unwrap()
    }

    #[cfg(feature = "moli")]
    #[test]
    fn standalone_variable_matches_parsed_reference_metadata() {
        let url = UrlExtraData::from(url::Url::parse("https://example.test/").unwrap());
        for name in ["--x", "--å 雪", "--a\0b", "--a), var(--b", "--\\", "--\n2"] {
            let direct = VariableValue::variable_reference(name, &url).unwrap();
            let parsed = parse_variable_value(&direct.css);
            assert_eq!(direct.references, parsed.references, "{name}");
            assert_eq!(direct.first_token_type, parsed.first_token_type);
            assert_eq!(direct.last_token_type, parsed.last_token_type);
            assert_eq!(
                direct.explicitly_attr_tainted,
                parsed.explicitly_attr_tainted
            );
        }
        for name in ["", "--", "not-a-custom-property"] {
            assert!(VariableValue::variable_reference(name, &url).is_none());
        }
    }

    #[test]
    fn leading_whitespace_precedes_the_origin_of_substitution_ranges() {
        for prefix in ["", " ", "\t\n  ", "\r\n\x0c"] {
            let css = "/*雪*/var(--a, var(--b))";
            let value = parse_variable_value(&format!("{prefix}{css}  "));
            assert_eq!(value.css, css);
            let outer = &value.references.refs[0];
            assert_eq!(&value.css[outer.start..outer.end], "var(--a, var(--b))");
            let inner = &outer.fallback.as_ref().unwrap().references.refs[0];
            assert_eq!(&value.css[inner.start..inner.end], "var(--b)");
        }
        let var = parse_variable_value("  var(--a)");
        assert_eq!(var.first_token_type, TokenSerializationType::Function);
        assert_eq!(var.references.refs[0].end, var.css.len());
        assert!(parse_variable_value("  ").css.is_empty());
    }

    #[test]
    fn substitution_boundary_trimming_handles_comments_inside_blocks() {
        use TokenSerializationType::{DelimSlash, Function, Ident, Other};
        assert_eq!(
            trim_substitution_comments(
                "f(a/* keep */b/* remove */",
                Function,
                DelimSlash,
                false,
                true,
            ),
            ("f(a/* keep */b", Function, Ident),
        );
        assert_eq!(
            trim_substitution_comments(
                "/* remove */f('/* keep */')/* remove */",
                DelimSlash,
                DelimSlash,
                true,
                true,
            ),
            ("f('/* keep */')", Function, Other),
        );
        assert_eq!(
            trim_substitution_comments("/* keep */", DelimSlash, DelimSlash, true, true),
            ("/* keep */", DelimSlash, DelimSlash),
        );
    }

    #[test]
    fn custom_property_keeps_token_types_after_whitespace_trimming() {
        use TokenSerializationType::{DelimSlash, Ident};
        for (source, expected, last_token_type) in [
            ("a \t", "a", Ident),
            ("a/* comment */ \t", "a/* comment */", DelimSlash),
            (r"a\ ", r"a\ ", Ident),
            (r"a\  ", r"a\ ", Ident),
        ] {
            let value = parse_variable_value(source);
            assert_eq!(value.css_text(), expected);
            assert_eq!(value.last_token_type, last_token_type);
        }
        assert_eq!(parse_variable_value("f(a  ").css_text(), "f(a  )");
    }

    #[test]
    fn custom_property_repairs_escapes_at_the_end_of_input() {
        for (source, expected) in [
            (r"foo\", "foo�"),
            (r"1foo\", "1foo�"),
            (r"#foo\", "#foo�"),
            (r"@foo\", "@foo�"),
            (r"url(foo\", "url(foo�)"),
            (r"foo\\", r"foo\\"),
            (r"foo\�", r"foo\�"),
            (r#""foo\"#, r#""foo""#),
            (r#""foo\\"#, r#""foo\\""#),
            (r#""foo\\\"#, r#""foo\\""#),
            (r#""foo\""#, r#""foo\"""#),
            (r#""foo\\""#, r#""foo\\""#),
            (r"url(foo\)", r"url(foo\))"),
            (r"url(foo\\)", r"url(foo\\)"),
            (r"var(--x\", "var(--x�)"),
            (r"env(foo\", "env(foo�)"),
        ] {
            assert_eq!(
                parse_variable_value(source).css_text(),
                expected,
                "{source:?}"
            );
        }
    }

    #[test]
    fn nested_var_fallback_ranges_use_the_recovered_length() {
        for (source, recovered) in [
            (r#""foo\"#, r#""foo""#),
            (r"foo\", "foo�"),
            (r"url(foo\", "url(foo�)"),
        ] {
            for (opening, closing) in [("", ")"), ("{", "})")] {
                let value = parse_variable_value(&format!(
                    "var(--outer, {opening}var(--inner, {opening}{source}"
                ));
                let outer = &value.references.refs[0];
                let fallback = outer.fallback.as_ref().unwrap();
                let inner = &fallback.references.refs[0];
                let inner_fallback = inner.fallback.as_ref().unwrap();

                assert_eq!(outer.end, value.css.len());
                assert_eq!(inner.end, fallback.end);
                assert_eq!(&value.css[fallback.end..outer.end], closing);
                assert_eq!(&value.css[inner_fallback.end..inner.end], closing);
                assert_eq!(
                    &value.css[inner_fallback.start.get()..inner_fallback.end],
                    recovered
                );
            }
        }
    }

    #[test]
    fn var_reference_name_allows_ident_function() {
        let value = parse_variable_value(r#"var(ident("--myprop" calc(3 * sign(1em - 1px))))"#);
        assert_eq!(value.references.refs.len(), 1);
        let name = &value.references.refs[0].name;
        if cfg!(feature = "moli") {
            assert_eq!(
                name.argument_value().unwrap().css,
                r#"ident("--myprop" calc(3 * sign(1em - 1px)))"#
            );
        } else {
            assert!(matches!(name, SubstitutionFunctionName::DynamicIdent(_)));
        }
        assert!(
            value
                .references
                .flags
                .non_custom_references(false)
                .intersects(ReferenceFlags::FONT_UNITS)
        );
    }

    #[test]
    fn invalid_var_reference_ident_function_uses_fallback_at_computed_time() {
        let value = parse_variable_value(r#"var(ident("nodash"), PASS)"#);
        assert_eq!(value.references.refs.len(), 1);
        let reference = &value.references.refs[0];
        if cfg!(feature = "moli") {
            assert_eq!(
                reference.argument_value().unwrap().css,
                r#"ident("nodash")"#
            );
        } else {
            assert!(matches!(
                reference.name,
                SubstitutionFunctionName::DynamicIdent(_)
            ));
        }
        let fallback = reference.fallback.as_ref().unwrap();
        assert_eq!(value.css[fallback.start.get()..fallback.end].trim(), "PASS");
    }
}
