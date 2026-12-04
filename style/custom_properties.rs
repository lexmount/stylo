/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Support for [custom properties for cascading variables][custom].
//!
//! [custom]: https://drafts.csswg.org/css-variables/

use crate::custom_properties_map::{CustomPropertiesMap, OwnMap};
use crate::device::Device;
use crate::dom::AttributeTracker;
use crate::parser::ParserContext;
use crate::properties::{CSSWideKeyword, PrioritaryPropertyId, PropertyDeclarationId};
use crate::properties_and_values::{
    rule::Descriptors as PropertyDescriptors,
    syntax::{ComponentName, Descriptor as SyntaxDescriptor, data_type::DataType},
    value::{
        AllowComputationallyDependent, ComputedValue as ComputedRegisteredValue,
        SpecifiedIdentFunction, SpecifiedValue as SpecifiedRegisteredValue,
    },
};
use crate::stylesheets::UrlExtraData;
use crate::stylesheets::container_rule::AttrReferenceSet;
use crate::stylesheets::{CssRuleType, Origin};
use crate::stylist::Stylist;
use crate::typed_om::{
    ToTyped, TypedValue, UnparsedSegment, UnparsedValue, VariableReferenceValue,
};
use crate::values::computed;
use crate::values::generics::calc::SortKey as AttrUnit;
use crate::values::specified::{NoCalcLength, ParsedNamespace};
use crate::{Atom, LocalName, Namespace, Prefix, derives::*};
use cssparser::{CowRcStr, Delimiter, Parser, SourcePosition, Token, TokenSerializationType};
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

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) enum SubstitutionFunctionName {
    Static(Name),
    DynamicIdent(SpecifiedIdentFunction),
    AttrArguments(Box<AttributeArguments>),
}

/// The first attr() argument is substituted before parsing its name and type.
/// Keep it separate from the fallback so a substituted comma cannot split it.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct AttributeArguments {
    value: VariableValue,
    namespaces: Option<ThinVec<(Prefix, Namespace)>>,
}

impl SubstitutionFunctionName {
    fn parse_var<'i, 't>(input: &mut Parser, context: &ParserContext) -> Result<Self, ParseError> {
        if let Ok(name) = input.try_parse(|input| input.expect_ident_cloned()) {
            return match custom_property_name_from_ident(&name) {
                Some(name) => Ok(Self::Static(name)),
                None => Err(cssparser::ParseError::custom(
                    SelectorParseErrorKind::UnexpectedIdent,
                )),
            };
        }

        input.expect_function_matching("ident")?;
        Ok(Self::DynamicIdent(SpecifiedIdentFunction::parse(
            context, input,
        )?))
    }

    fn from_static_name(name: Name) -> Self {
        Self::Static(name)
    }

    pub(crate) fn as_static_name(&self) -> Option<&Name> {
        match *self {
            Self::Static(ref name) => Some(name),
            Self::DynamicIdent(_) | Self::AttrArguments(_) => None,
        }
    }

    pub(crate) fn to_resolved_var_name(&self, context: &computed::Context) -> Option<Name> {
        match *self {
            Self::Static(ref name) => Some(name.clone()),
            Self::DynamicIdent(ref function) => {
                let ident = function.to_computed_ident(context);
                custom_property_name_from_ident(ident.0.as_ref())
            },
            Self::AttrArguments(_) => None,
        }
    }

    fn has_font_relative_length(&self) -> bool {
        matches!(*self, Self::DynamicIdent(ref function) if function.has_font_relative_length())
    }
}

fn parse_var_reference_name<'i, 't>(
    input: &mut Parser,
    context: &ParserContext,
) -> Result<SubstitutionFunctionName, ParseError> {
    SubstitutionFunctionName::parse_var(input, context)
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

    /// var(), env(), attr() or non-custom property (e.g. through `em`) references.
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
    reify_variable_value_range(&value.css, &value.references, 0, value.css.len())
}

fn reify_variable_value_range(
    css: &str,
    references: &References,
    start: usize,
    end: usize,
) -> Result<UnparsedValue, ()> {
    let mut values = ThinVec::new();
    let mut cursor = start;
    append_variable_references(css, references, &mut values, &mut cursor)?;
    if cursor < end {
        values.push(UnparsedSegment::String(CssString::from(
            css.get(cursor..end).ok_or(())?,
        )));
    }
    Ok(values)
}

/// Fallback references belong to their own subtree and use absolute offsets
/// into the original token stream. Keep non-var() functions as text around
/// any nested variable references they contain.
fn append_variable_references(
    css: &str,
    references: &References,
    values: &mut UnparsedValue,
    cursor: &mut usize,
) -> Result<(), ()> {
    for reference in &references.refs {
        let (SubstitutionFunctionKind::Var, Some(name)) = (
            &reference.substitution_kind,
            reference.name.as_static_name(),
        ) else {
            if let Some(fallback) = &reference.fallback {
                append_variable_references(css, &fallback.references, values, cursor)?;
            }
            continue;
        };
        if *cursor < reference.start {
            values.push(UnparsedSegment::String(CssString::from(
                css.get(*cursor..reference.start).ok_or(())?,
            )));
        }
        let fallback = match &reference.fallback {
            Some(fallback) => reify_variable_value_range(
                css,
                &fallback.references,
                fallback.raw_start,
                reference.end - 1,
            )?,
            None => ThinVec::new(),
        };
        values.push(UnparsedSegment::VariableReference(VariableReferenceValue {
            variable: CssString::from(format!("--{name}")),
            fallback,
            has_fallback: reference.fallback.is_some(),
        }));
        *cursor = reference.end;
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
        self.inherited.is_empty() && self.non_inherited.is_empty()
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
        self.map_mut(registration).insert(name, value)
    }

    /// Remove a custom property from the corresponding inherited/non_inherited
    /// map, depending on whether the inherit flag is set or unset.
    pub fn remove(&mut self, registration: &PropertyDescriptors, name: &Name) {
        self.map_mut(registration).remove(name);
    }

    /// Shrink the capacity of the inherited maps as much as possible.
    pub fn shrink_to_fit(&mut self) {
        self.inherited.shrink_to_fit();
        self.non_inherited.shrink_to_fit();
    }

    fn map_mut(&mut self, registration: &PropertyDescriptors) -> &mut CustomPropertiesMap {
        if registration.inherits() {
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
        if registration.inherits() {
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

/// Both specified and computed values are VariableValues, the difference is
/// whether var() functions are expanded.
pub type SpecifiedValue = VariableValue;
/// Both specified and computed values are VariableValues, the difference is
/// whether var() functions are expanded.
pub type ComputedValue = VariableValue;

/// Set of flags to references this custom property makes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, MallocSizeOf, ToShmem)]
pub struct ReferenceFlags(u8);

bitflags! {
    impl ReferenceFlags : u8 {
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
                self.remove(Self::ROOT_FONT_UNITS);
                self |= Self::FONT_UNITS;
            }
            if self.intersects(Self::ROOT_LH_UNITS) {
                self.remove(Self::ROOT_LH_UNITS);
                self |= Self::LH_UNITS;
            }
        }

        for (_, r) in self.iter_names() {
            let single = match r {
                Self::FONT_UNITS => SingleNonCustomReference::FontUnits,
                Self::LH_UNITS => SingleNonCustomReference::LhUnits,
                Self::COLOR_SCHEME => SingleNonCustomReference::ColorScheme,
                Self::ROOT_FONT_UNITS
                | Self::ROOT_LH_UNITS
                | Self::VAR
                | Self::ENV
                | Self::ATTR => continue,
                _ => unreachable!("Unexpected single bit value"),
            };
            f(single);
        }
    }

    fn from_unit(value: &CowRcStr) -> Self {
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

/// A nested call starts in the defining tree, even when it is several
/// shadow hosts above the declaration (including ::part and ::slotted).
#[cfg(feature = "moli")]
#[derive(Clone, Copy)]
pub struct FunctionScope {
    pub(crate) level: crate::rule_tree::CascadeLevel,
    pub(crate) ancestors: usize,
}

/// An unavailable definition remains literal in Moli's untyped custom properties.
/// A visible definition without a matching result is guaranteed-invalid.
#[cfg(feature = "moli")]
pub enum FunctionValue {
    /// No visible definition.
    Unknown,
    /// A visible definition and its selected result, if any.
    Defined(Option<Arc<VariableValue>>),
}

/// Substitution function source: var, env, attr or a dashed function.
#[derive(Copy, Clone, Debug, MallocSizeOf, Hash, Eq, PartialEq, ToShmem, Parse)]
pub enum SubstitutionFunctionKind {
    /// CSS variable / custom property
    Var,
    /// Environment variable
    Env,
    /// DOM attribute
    Attr,
    /// A no-argument dashed call, scoped to the winning declaration.
    #[cfg(feature = "moli")]
    #[css(skip)]
    Function,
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

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem, Parse)]
enum AttributeType {
    Invalid,
    None,
    RawString,
    Type(SyntaxDescriptor),
    Unit(AttrUnit),
}

/// Data specific to an attr() call like type and namespace.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct AttributeData {
    kind: AttributeType,
    namespace: ParsedNamespace,
}

impl AttributeData {
    pub(crate) fn is_typed(&self) -> bool {
        matches!(self.kind, AttributeType::Type(..))
    }

    pub(crate) fn value_matches_type(&self, attr: &str, url_data: &UrlExtraData) -> bool {
        match &self.kind {
            AttributeType::Type(syntax) => parse_typed_attr_value(attr, syntax, url_data).is_some(),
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
    // NOTE(emilio): We don't track fallback end, because we rely on the missing closing
    // parenthesis, if any, to be inserted, which means that we can rely on our end being
    // reference.end - 1.
    start: num::NonZeroUsize,
    // Typed OM preserves whitespace after the comma. Substitution uses
    // `start`, the first non-whitespace token.
    raw_start: usize,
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

    pub(crate) fn attr_arguments(&self) -> Option<&VariableValue> {
        match &self.name {
            SubstitutionFunctionName::AttrArguments(arguments) => Some(&arguments.value),
            _ => None,
        }
    }

    pub(crate) fn resolve_attr(
        &self,
        substitution_functions: &ComputedSubstitutionFunctions,
        stylist: &Stylist,
        computed_context: &computed::Context,
        attribute_tracker: &mut AttributeTracker,
        traversal: &mut SubstitutionTraversal,
    ) -> Option<(Name, Cow<'_, AttributeData>)> {
        match &self.name {
            SubstitutionFunctionName::Static(name) => {
                Some((name.clone(), Cow::Borrowed(&self.attribute_data)))
            },
            SubstitutionFunctionName::AttrArguments(arguments) => {
                let substituted = substitute_internal(
                    &arguments.value,
                    substitution_functions,
                    stylist,
                    computed_context,
                    attribute_tracker,
                    traversal,
                    None,
                )
                .ok()?;
                let namespaces = arguments
                    .namespaces
                    .as_ref()
                    .map(|namespaces| namespaces.iter().cloned().collect::<FxHashMap<_, _>>());
                let (name, data) = Parser::new(&substituted.css)
                    .parse_entirely(|input| parse_attr_arguments(input, namespaces.as_ref()))
                    .ok()?;
                Some((name, Cow::Owned(data)))
            },
            SubstitutionFunctionName::DynamicIdent(_) => None,
        }
    }
}

/// A struct holding information about the external references to that a custom property value may
/// have.
#[derive(Clone, Debug, Default, MallocSizeOf, PartialEq, ToShmem)]
pub struct References {
    /// A call in this value or a fallback needs tree-scoped resolution.
    #[cfg(feature = "moli")]
    pub(crate) has_functions: bool,
    /// Winning declarations can cross shadow boundaries before substitution.
    #[cfg(feature = "moli")]
    pub(crate) function_scope: Option<crate::rule_tree::CascadeLevel>,
    /// The actual list of references that we end up with.
    pub(crate) refs: Vec<SubstitutionFunctionReference>,
    /// Various flags about the kind of references we hold. Note that these include data about our
    /// nested references.
    ///
    /// TODO(emilio): Do we need to distinguish between own and nested flags?
    pub flags: ReferenceFlags,
}

impl References {
    // Parsed functions reserve their place before walking nested arguments.
    // A native reference already knows its end and has no surrounding tokens.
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
            SubstitutionFunctionKind::Env => self.flags.insert(ReferenceFlags::ENV),
            SubstitutionFunctionKind::Attr => self.flags.insert(ReferenceFlags::ATTR),
            #[cfg(feature = "moli")]
            SubstitutionFunctionKind::Function => self.has_functions = true,
        }
        self.refs.push_mut(SubstitutionFunctionReference {
            name,
            start: range.start,
            end: range.end,
            prev_token_type,
            next_token_type: TokenSerializationType::Nothing,
            fallback: None,
            attribute_data: AttributeData {
                kind: AttributeType::None,
                namespace: ParsedNamespace::Known(Namespace::default()),
            },
            substitution_kind,
        })
    }

    /// A function body may depend on variables cascaded after this declaration.
    pub(crate) fn depends_on_substitution(&self) -> bool {
        #[cfg(feature = "moli")]
        if self.has_functions {
            return true;
        }
        self.flags
            .intersects(ReferenceFlags::ATTR | ReferenceFlags::VAR)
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
struct ValueEndRecovery {
    suffix: String,
    drop_trailing_backslash: bool,
}

impl ValueEndRecovery {
    fn replace_trailing_escape(&mut self) {
        self.drop_trailing_backslash = true;
        self.suffix.push('�');
    }

    fn added_bytes(&self) -> usize {
        self.suffix.len() - usize::from(self.drop_trailing_backslash)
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
        Self::parse_with_end_recovery(input, namespaces, url_data).map(|(value, _)| value)
    }

    fn parse_with_end_recovery(
        input: &mut Parser,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
    ) -> Result<(Self, ValueEndRecovery), ParseError> {
        let mut references = References::default();
        let mut end_recovery = ValueEndRecovery::default();
        let start_position = input.position();
        let tokens = parse_declaration_value(
            input,
            start_position,
            namespaces,
            url_data,
            &mut references,
            &mut end_recovery,
        )?;
        // Trim trailing whitespace tokens without trimming whitespace inside a token, such as
        // an escaped space at the end of an identifier. Keep whitespace before an implied closer.
        let (end_position, last_token_type) = tokens
            .trailing_whitespace
            .filter(|_| end_recovery.suffix.is_empty())
            .unwrap_or((input.position(), tokens.last));
        let mut css = input
            .slice(start_position..end_position)
            .trim_ascii_start()
            .to_owned();
        if end_recovery.drop_trailing_backslash {
            debug_assert!(css.ends_with('\\'));
            css.pop();
        }
        css.push_str(&end_recovery.suffix);

        css.shrink_to_fit();
        references.refs.shrink_to_fit();

        Ok((
            Self {
                css,
                url_data: url_data.clone(),
                first_token_type: tokens.first,
                last_token_type,
                references,
                explicitly_attr_tainted: false,
            },
            end_recovery,
        ))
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
                if let Some(arguments) = reference.attr_arguments() {
                    dynamic |= arguments.has_references();
                    stack.push(&arguments.references);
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
    Ok((name, AttributeData { kind, namespace }))
}

struct DeclarationValueTokens {
    first: TokenSerializationType,
    last: TokenSerializationType,
    /// The start of the trailing whitespace and the type of the preceding token.
    trailing_whitespace: Option<(SourcePosition, TokenSerializationType)>,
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
            ($closing:expr $(, $empty:ident)?) => {{
                let mut inner_end_position = None;
                let result = input.parse_nested_block(|input| {
                    $($empty = input.is_exhausted();)?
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
                #[cfg(feature = "moli")]
                if parse_name(name).is_ok() {
                    let name = Atom::from(name.as_ref());
                    let mut empty = false;
                    nested!(")", empty);
                    if empty {
                        prev_reference_index = Some(references.refs.len());
                        let start = token_start.byte_index() - input_start.byte_index();
                        let end = input.position().byte_index() - input_start.byte_index()
                            + missing_closing_characters.len();
                        references.push(
                            SubstitutionFunctionKind::Function,
                            SubstitutionFunctionName::Static(name),
                            start..end,
                            prev_token_type,
                        );
                    }
                    continue;
                }
                if let Some(substitution_kind) = substitution_kind {
                    let our_ref_index = references.refs.len();
                    let mut input_end_position = None;
                    let fallback = input.parse_nested_block(|input| {
                        let (name, attribute_data) = if substitution_kind
                            == SubstitutionFunctionKind::Attr
                        {
                            let value = input.parse_until_before(Delimiter::Comma, |input| {
                                input.skip_whitespace();
                                if input.is_exhausted() {
                                    return Err(ParseError::unexpected_token());
                                }
                                let (value, recovery) = VariableValue::parse_with_end_recovery(
                                    input, namespaces, url_data,
                                )?;
                                end_recovery.suffix.push_str(&recovery.suffix);
                                end_recovery.drop_trailing_backslash |=
                                    recovery.drop_trailing_backslash;
                                Ok(value)
                            })?;
                            references.flags |= value.references.flags;
                            let parsed = if !value.has_references() {
                                Parser::new(&value.css)
                                    .parse_entirely(|input| parse_attr_arguments(input, namespaces))
                                    .ok()
                            } else {
                                None
                            };
                            if let Some((name, data)) = parsed {
                                (SubstitutionFunctionName::Static(name), data)
                            } else {
                                (
                                    SubstitutionFunctionName::AttrArguments(Box::new(
                                        AttributeArguments {
                                            value,
                                            namespaces: namespaces.map(|map| {
                                                map.iter()
                                                    .map(|(prefix, namespace)| {
                                                        (prefix.clone(), namespace.clone())
                                                    })
                                                    .collect()
                                            }),
                                        },
                                    )),
                                    AttributeData {
                                        kind: AttributeType::Invalid,
                                        namespace: ParsedNamespace::default(),
                                    },
                                )
                            }
                        } else {
                            // TODO(emilio): For env() this should be <custom-ident> per spec,
                            // but no other browser does that, see csswg-drafts#3262.
                            let name_start = input.position();
                            let name = if substitution_kind == SubstitutionFunctionKind::Var {
                                let context = ParserContext::new(
                                    Origin::Author,
                                    url_data,
                                    Some(CssRuleType::Style),
                                    ParsingMode::DEFAULT,
                                    QuirksMode::NoQuirks,
                                    Default::default(),
                                    None,
                                    None,
                                    Default::default(),
                                );
                                parse_var_reference_name(input, &context)?
                            } else {
                                SubstitutionFunctionName::from_static_name(Atom::from(
                                    input.expect_ident()?.as_ref(),
                                ))
                            };
                            if name.as_static_name().is_some()
                                && has_unescaped_trailing_backslash(input.slice_from(name_start))
                            {
                                end_recovery.replace_trailing_escape();
                            }
                            (
                                name,
                                AttributeData {
                                    kind: AttributeType::None,
                                    namespace: ParsedNamespace::default(),
                                },
                            )
                        };

                        // Indexed environment variables accept one or more non-negative
                        // integer indices between their name and optional fallback.
                        if substitution_kind == SubstitutionFunctionKind::Env {
                            loop {
                                let state = input.state();
                                match input.next() {
                                    Ok(&Token::Number {
                                        has_sign: false,
                                        int_value: Some(index),
                                        ..
                                    }) if index >= 0 => {},
                                    _ => {
                                        input.reset(&state);
                                        break;
                                    },
                                }
                            }
                        }

                        let start = token_start.byte_index() - input_start.byte_index();
                        let reference =
                            references.push(substitution_kind, name, start..start, prev_token_type);
                        reference.attribute_data = attribute_data;

                        let mut fallback = None;
                        if input.try_parse(|input| input.expect_comma()).is_ok() {
                            let raw_start =
                                input.position().byte_index() - input_start.byte_index();
                            input.skip_whitespace();
                            let fallback_start = num::NonZeroUsize::new(
                                input.position().byte_index() - input_start.byte_index(),
                            )
                            .unwrap();
                            let mut references = References::default();
                            // NOTE(emilio): Intentionally using parse_declaration_value rather than
                            // parse_declaration_value_block, since that's what parse_fallback used to do.
                            let tokens = parse_declaration_value(
                                input,
                                input_start,
                                namespaces,
                                url_data,
                                &mut references,
                                end_recovery,
                            )?;
                            fallback = Some(VariableFallback {
                                raw_start,
                                start: fallback_start,
                                first_token_type: tokens.first,
                                last_token_type: tokens.last,
                                references,
                            });
                            input_end_position = Some(input.position());
                        } else {
                            let state = input.state();
                            // We still need to consume the rest of the potentially-unclosed
                            // tokens, but make sure to not consume tokens that would otherwise be
                            // invalid, by calling reset().
                            parse_declaration_value_block(
                                input,
                                input_start,
                                namespaces,
                                url_data,
                                references,
                                end_recovery,
                            )?;
                            input_end_position = Some(input.position());
                            input.reset(&state);
                        }
                        Ok(fallback)
                    })?;
                    if input_end_position.unwrap() == input.position() {
                        end_recovery.suffix.push(')');
                    }
                    prev_reference_index = Some(our_ref_index);
                    let reference = &mut references.refs[our_ref_index];
                    reference.end = input.position().byte_index() - input_start.byte_index()
                        + end_recovery.added_bytes();
                    reference.fallback = fallback;
                    // Bubble up flags from our fallback, so we know what we might reference from the outer scope.
                    if let Some(ref fb) = reference.fallback {
                        references.flags |= fb.references.flags;
                        #[cfg(feature = "moli")]
                        {
                            references.has_functions |= fb.references.has_functions;
                        }
                    }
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
    let value = VariableValue::parse(&mut parser, None, url_data).map_err(|_| ())?;
    Ok(ComputedRegisteredValue::universal(Arc::new(value)))
}

/// Parse typed attribute values consistently during dependency traversal and substitution.
fn parse_typed_attr_value(
    attr: &str,
    syntax: &SyntaxDescriptor,
    url_data: &UrlExtraData,
) -> Option<SpecifiedRegisteredValue> {
    SpecifiedRegisteredValue::parse(
        &mut Parser::new(attr),
        syntax,
        url_data,
        None,
        AllowComputationallyDependent::Yes,
        AttrTaint::default(),
    )
    .ok()
}

/// See https://drafts.csswg.org/css-variables-2/#invalid-at-computed-value-time
pub fn handle_invalid_at_computed_value_time(
    name: &Name,
    registration: &PropertyDescriptors,
    context: &mut computed::Context,
) {
    if !registration.is_universal() {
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

/// Replace `var()`, `env()`, and `attr()` functions in a pre-existing variable value.
pub fn substitute_references_if_needed_and_apply(
    name: &Name,
    kind: SubstitutionFunctionKind,
    value: &Arc<VariableValue>,
    stylist: &Stylist,
    context: &mut computed::Context,
    attribute_tracker: &mut AttributeTracker,
) {
    substitute_and_apply(name, kind, value, stylist, context, attribute_tracker, None);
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
) {
    debug_assert_ne!(kind, SubstitutionFunctionKind::Env);
    let is_var = matches!(kind, SubstitutionFunctionKind::Var);
    let registration = stylist.get_custom_property_registration(name);
    if is_var && !value.has_references() && registration.is_universal() {
        // Trivial path: no references and no need to compute the value, just apply it directly.
        let computed_value = ComputedRegisteredValue::universal(Arc::clone(value));
        context
            .builder
            .substitution_functions
            .insert_var(registration, name, computed_value);
        return;
    }

    let url_data = &value.url_data;
    let mut traversal = SubstitutionTraversal {
        lookup,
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
    );

    if traversal.deferred {
        return;
    }
    let Ok(substitution) = substitution else {
        if is_var {
            handle_invalid_at_computed_value_time(name, registration, context);
        } else {
            context.builder.substitution_functions.remove_attr(name);
        }
        return;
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
            // TODO: It's unclear what this should do for revert / revert-layer, see
            // https://github.com/w3c/csswg-drafts/issues/9131. For now treating as unset
            // seems fine?
            match (kw, registration.inherits(), context.is_root_element()) {
                (CSSWideKeyword::Initial, _, _)
                | (CSSWideKeyword::Revert, false, _)
                | (CSSWideKeyword::RevertLayer, false, _)
                | (CSSWideKeyword::RevertRule, false, _)
                | (CSSWideKeyword::Unset, false, _)
                | (CSSWideKeyword::Revert, true, true)
                | (CSSWideKeyword::RevertLayer, true, true)
                | (CSSWideKeyword::RevertRule, true, true)
                | (CSSWideKeyword::Unset, true, true)
                | (CSSWideKeyword::Inherit, _, true) => {
                    remove_and_insert_initial_value(
                        name,
                        registration,
                        &mut context.builder.substitution_functions,
                    );
                },
                (CSSWideKeyword::Revert, true, false)
                | (CSSWideKeyword::RevertLayer, true, false)
                | (CSSWideKeyword::RevertRule, true, false)
                | (CSSWideKeyword::Inherit, _, false)
                | (CSSWideKeyword::Unset, true, false) => {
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
            }
            return;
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
        return;
    }

    match kind {
        SubstitutionFunctionKind::Var => {
            let value = match substitution.into_value(url_data, registration, context) {
                Ok(v) => v,
                Err(()) => {
                    handle_invalid_at_computed_value_time(name, registration, context);
                    return;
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
        SubstitutionFunctionKind::Env => unreachable!("Kind cannot be env."),
        #[cfg(feature = "moli")]
        SubstitutionFunctionKind::Function => unreachable!("Functions are not properties"),
    }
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
        let mut v = compute_value(&self.css, url_data, registration, computed_context, taint)?;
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
    css: &str,
    url_data: &UrlExtraData,
    registration: &PropertyDescriptors,
    computed_context: &computed::Context,
    attr_taint: AttrTaint,
) -> Result<ComputedRegisteredValue, ()> {
    debug_assert!(!registration.is_universal());

    let mut input = Parser::new(css);
    SpecifiedRegisteredValue::compute(
        &mut input,
        registration,
        None,
        url_data,
        computed_context,
        AllowComputationallyDependent::Yes,
        attr_taint,
    )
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
pub(crate) struct SubstitutionTraversal<'a> {
    #[cfg(feature = "moli")]
    functions: Vec<Arc<VariableValue>>,
    #[cfg(feature = "moli")]
    scope: Option<FunctionScope>,
    #[cfg(feature = "moli")]
    calls: usize,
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

        let substitution = substitute_one_reference(
            css,
            url_data,
            substitution_functions,
            reference,
            stylist,
            computed_context,
            attribute_tracker,
            traversal,
        )?;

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
    let simple_attr_subst = |s: &str| {
        Some(Substitution::new(
            Cow::Owned(quoted_css_string(s)),
            TokenSerializationType::Nothing,
            TokenSerializationType::Nothing,
            /* attr_tainted */ true,
        ))
    };
    let substitution: Option<_> = match reference.substitution_kind {
        #[cfg(feature = "moli")]
        SubstitutionFunctionKind::Function => {
            // Bound acyclic fan-out as well as depth, even for empty results.
            traversal.calls += 1;
            if traversal.calls > 65_536 || traversal.functions.len() >= 32 {
                return Err(());
            }
            let name = reference.name.as_static_name().ok_or(())?;
            let mut flags = crate::computed_value_flags::ComputedValueFlags::empty();
            let mut scope = traversal.scope.unwrap_or(FunctionScope {
                level: computed_context.current_scope(),
                ancestors: 0,
            });
            let value = computed_context
                .element_context
                .function_result(stylist, name, &mut scope, &mut flags);
            computed_context.style().add_flags(flags);
            let FunctionValue::Defined(value) = value else {
                // Preserve unrecognized calls in untyped token streams.
                return Ok(Substitution::new(
                    Cow::Borrowed(&css[reference.start..reference.end]),
                    TokenSerializationType::Function,
                    TokenSerializationType::Other,
                    false,
                ));
            };
            let value = value.ok_or(())?;
            if !value.has_references() {
                return Ok(Substitution::new(
                    Cow::Owned(value.css.clone()),
                    value.first_token_type,
                    value.last_token_type,
                    false,
                ));
            }
            if traversal
                .functions
                .iter()
                .any(|active| Arc::ptr_eq(active, &value))
            {
                return Err(());
            }
            let previous = traversal.scope.replace(scope);
            traversal.functions.push(value.clone());
            let result = substitute_internal(
                &value,
                substitution_functions,
                stylist,
                computed_context,
                attribute_tracker,
                traversal,
                None,
            );
            traversal.functions.pop();
            traversal.scope = previous;
            let result = result?;
            Some(Substitution::new(
                Cow::Owned(result.css.into_owned()),
                result.first_token_type,
                result.last_token_type,
                result.attr_tainted,
            ))
        },
        SubstitutionFunctionKind::Var => {
            let name = reference.name.to_resolved_var_name(computed_context);
            if let (Some(name), Some(lookup)) = (name.as_ref(), traversal.lookup.as_mut()) {
                if !lookup(PropertyDeclarationId::Custom(name)) {
                    traversal.deferred = true;
                    return Err(());
                }
            }
            name.and_then(|name| {
                let registration = stylist.get_custom_property_registration(&name);
                match substitution_functions.get_var(registration, &name) {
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
                                #[cfg(feature = "moli")]
                                let previous = traversal.scope.take();
                                let result = substitute_internal(
                                    u,
                                    substitution_functions,
                                    stylist,
                                    computed_context,
                                    attribute_tracker,
                                    traversal,
                                    /* attr_taint */ None,
                                );
                                traversal.seen.pop();
                                #[cfg(feature = "moli")]
                                {
                                    traversal.scope = previous;
                                }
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
            })
        },
        SubstitutionFunctionKind::Env => {
            let Some(name) = reference.name.as_static_name() else {
                return Err(());
            };
            let device = stylist.device();
            device
                .environment()
                .get(name, device, url_data)
                .map(|v| Substitution::from_value(v, /* attr_tainted */ false))
        },
        // https://drafts.csswg.org/css-values-5/#attr-substitution
        SubstitutionFunctionKind::Attr => reference
            .resolve_attr(
                substitution_functions,
                stylist,
                computed_context,
                attribute_tracker,
                traversal,
            )
            .and_then(|(name, attribute_data)| {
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
                                        .get_attr(&name)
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
                                    let value = ComputedValue::new(
                                        css,
                                        url_data,
                                        serialization,
                                        serialization,
                                    );
                                    Some(Substitution::from_value(
                                        value, /* attr_tainted */ true,
                                    ))
                                },
                                AttributeType::Type(syntax) => {
                                    let value = parse_typed_attr_value(&attr, syntax, url_data)?;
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
            }),
    };

    if let Some(s) = substitution {
        return Ok(s);
    }

    if traversal.deferred {
        return Err(());
    }
    let Some(ref fallback) = reference.fallback else {
        return Err(());
    };

    do_substitute_chunk(
        css,
        fallback.start.get(),
        reference.end - 1, // Skip the closing parenthesis of the reference value.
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
    )
}

/// Replace `var()`, `env()`, and `attr()` functions. Return `Err(..)` for invalid at computed time.
fn substitute_internal<'a>(
    variable_value: &'a VariableValue,
    substitution_functions: &'a ComputedSubstitutionFunctions,
    stylist: &Stylist,
    computed_context: &computed::Context,
    attribute_tracker: &mut AttributeTracker,
    traversal: &mut SubstitutionTraversal,
    mut attr_taint: Option<&mut AttrTaint>,
) -> Result<Substitution<'a>, ()> {
    #[cfg(feature = "moli")]
    if let Some(level) = variable_value.references.function_scope {
        traversal.scope = Some(FunctionScope {
            level,
            ancestors: 0,
        });
    }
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

/// Replace var(), env(), and attr() functions, returning the resulting CSS string.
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
            ..Default::default()
        },
        Some(&mut attr_taint),
    )?;
    Ok(SubstitutionResult {
        css: v.css,
        attr_taint,
    })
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

    #[cfg(feature = "moli")]
    #[test]
    fn dashed_calls_respect_tokens_and_fallbacks() {
        let value =
            parse_variable_value(r#""--f()" /* --f() */ --f(1) foo--f() calc(--f(/**/) + 1px)"#);
        assert!(value.references.has_functions);
        assert_eq!(value.references.refs.len(), 1);
        let call = &value.references.refs[0];
        assert_eq!(&value.css[call.start..call.end], "--f(/**/)");
        let value = parse_variable_value(r"var(--missing, --\66 ())");
        assert!(value.references.has_functions);
        assert!(!parse_variable_value("--a(5px)").references.has_functions);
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
            let value = parse_variable_value(&format!("var(--outer, var(--inner, {source}"));
            let outer = &value.references.refs[0];
            let fallback = outer.fallback.as_ref().unwrap();
            let inner = &fallback.references.refs[0];
            let inner_fallback = inner.fallback.as_ref().unwrap();

            assert_eq!(outer.end, value.css.len());
            assert_eq!(inner.end, outer.end - 1);
            assert_eq!(
                &value.css[inner_fallback.start.get()..inner.end - 1],
                recovered
            );
        }
    }

    #[test]
    fn var_reference_name_allows_ident_function() {
        let value = parse_variable_value(r#"var(ident("--myprop" calc(3 * sign(1em - 1px))))"#);
        assert_eq!(value.references.refs.len(), 1);
        assert!(matches!(
            value.references.refs[0].name,
            SubstitutionFunctionName::DynamicIdent(_)
        ));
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
        assert!(matches!(
            value.references.refs[0].name,
            SubstitutionFunctionName::DynamicIdent(_)
        ));
    }
}
