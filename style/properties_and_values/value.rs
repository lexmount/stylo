/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Parsing for registered custom properties.

use super::{
    rule::Descriptors as PropertyDescriptors,
    syntax::{
        Component as SyntaxComponent, ComponentName, Descriptor, Multiplier, data_type::DataType,
    },
};
use crate::custom_properties::{AttrTaint, ComputedValue as ComputedPropertyValue};
use crate::derives::*;
use crate::parser::{Parse, ParserContext, RandomScope};
use crate::properties;
use crate::properties::{CSSWideKeyword, CustomDeclarationValue};
use crate::stylesheets::{CssRuleType, Origin, UrlExtraData};
use crate::values::{
    CustomIdent,
    animated::{self, Animate, Procedure},
    computed::{self, ToComputedValue},
    resolved::ToResolvedValue,
    specified,
};
use crate::{Atom, Namespace, Prefix};
use cssparser::{
    BasicParseErrorKind, ParseErrorKind, Parser as CSSParser, Token, TokenSerializationType,
    serialize_identifier,
};
use rustc_hash::FxHashMap;
use selectors::matching::QuirksMode;
use servo_arc::Arc;
use smallvec::SmallVec;
use std::fmt::{self, Write};
use style_traits::{
    CssWriter, ParseError as StyleParseError, ParsingMode,
    StyleParseErrorKind, ToCss, owned_str::OwnedStr,
};

/// A single component of the computed value.
pub type ComputedValueComponent = GenericValueComponent<
    computed::Length,
    computed::Number,
    computed::Percentage,
    computed::LengthPercentage,
    computed::Color,
    computed::Image,
    computed::url::ComputedUrl,
    computed::Integer,
    computed::Angle,
    computed::Time,
    computed::Resolution,
    computed::Transform,
    CustomIdent,
>;

/// A single component of the specified value.
pub type SpecifiedValueComponent = GenericValueComponent<
    specified::Length,
    specified::Number,
    specified::Percentage,
    specified::LengthPercentage,
    specified::Color,
    specified::Image,
    specified::url::SpecifiedUrl,
    specified::Integer,
    specified::Angle,
    specified::Time,
    specified::Resolution,
    specified::Transform,
    SpecifiedCustomIdent,
>;

impl<L, N, P, LP, C, Image, U, Integer, A, T, R, Transform, CustomIdent>
    GenericValueComponent<L, N, P, LP, C, Image, U, Integer, A, T, R, Transform, CustomIdent>
{
    fn serialization_types(&self) -> (TokenSerializationType, TokenSerializationType) {
        let first_token_type = match self {
            Self::Length(_) | Self::Angle(_) | Self::Time(_) | Self::Resolution(_) => {
                TokenSerializationType::Dimension
            },
            Self::Number(_) | Self::Integer(_) => TokenSerializationType::Number,
            Self::Percentage(_) | Self::LengthPercentage(_) => TokenSerializationType::Percentage,
            Self::Color(_)
            | Self::Image(_)
            | Self::Url(_)
            | Self::TransformFunction(_)
            | Self::TransformList(_) => TokenSerializationType::Function,
            Self::CustomIdent(_) => TokenSerializationType::Ident,
            Self::String(_) => TokenSerializationType::Other,
        };
        let last_token_type = if first_token_type == TokenSerializationType::Function {
            TokenSerializationType::Other
        } else {
            first_token_type
        };
        (first_token_type, last_token_type)
    }
}

/// A generic enum used for both specified value components and computed value components.
#[derive(
    Animate, Clone, ToCss, ToComputedValue, ToResolvedValue, Debug, MallocSizeOf, PartialEq, ToShmem,
)]
#[animation(no_bound(Image, Url, CustomIdent))]
pub enum GenericValueComponent<
    Length,
    Number,
    Percentage,
    LengthPercentage,
    Color,
    Image,
    Url,
    Integer,
    Angle,
    Time,
    Resolution,
    TransformFunction,
    CustomIdent,
> {
    /// A <length> value
    Length(Length),
    /// A <number> value
    Number(Number),
    /// A <percentage> value
    Percentage(Percentage),
    /// A <length-percentage> value
    LengthPercentage(LengthPercentage),
    /// A <color> value
    Color(Color),
    /// An <image> value
    #[animation(error)]
    Image(Image),
    /// A <url> value
    #[animation(error)]
    Url(Url),
    /// An <integer> value
    Integer(Integer),
    /// An <angle> value
    Angle(Angle),
    /// A <time> value
    Time(Time),
    /// A <resolution> value
    Resolution(Resolution),
    /// A <transform-function> value
    /// TODO(bug 1884606): <transform-function> `none` should not interpolate.
    TransformFunction(TransformFunction),
    /// A <custom-ident> value
    #[animation(error)]
    CustomIdent(CustomIdent),
    /// A <transform-list> value, equivalent to <transform-function>+
    /// TODO(bug 1884606): <transform-list> `none` should not interpolate.
    TransformList(TransformFunction),
    /// A <string> value
    #[animation(error)]
    String(OwnedStr),
}

/// A specified `<custom-ident>` component for registered custom properties.
#[derive(Clone, ToCss, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum SpecifiedCustomIdent {
    /// A plain identifier.
    Ident(CustomIdent),
    /// An `ident()` function, resolved at computed-value time.
    IdentFunction(SpecifiedIdentFunction),
}

impl ToComputedValue for SpecifiedCustomIdent {
    type ComputedValue = CustomIdent;

    fn to_computed_value(&self, context: &computed::Context) -> Self::ComputedValue {
        match *self {
            Self::Ident(ref ident) => ident.clone(),
            Self::IdentFunction(ref function) => function.to_computed_ident(context),
        }
    }

    fn from_computed_value(computed: &Self::ComputedValue) -> Self {
        Self::Ident(computed.clone())
    }
}

impl ToResolvedValue for SpecifiedCustomIdent {
    type ResolvedValue = Self;
    fn to_resolved_value(self, _: &crate::values::resolved::Context) -> Self {
        self
    }
    fn from_resolved_value(resolved: Self::ResolvedValue) -> Self {
        resolved
    }
}

impl Animate for SpecifiedCustomIdent {
    fn animate(&self, _other: &Self, _procedure: Procedure) -> Result<Self, ()> {
        Err(())
    }
}

/// A specified `ident()` function.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct SpecifiedIdentFunction {
    components: crate::OwnedSlice<IdentFunctionComponent>,
}

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
enum IdentFunctionComponent {
    Ident(OwnedStr),
    String(OwnedStr),
    Integer(specified::Integer),
    CalcNumber(specified::calc::CalcNode),
}

impl ToCss for IdentFunctionComponent {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        match *self {
            Self::Ident(ref ident) => serialize_identifier(ident, dest),
            Self::String(ref string) => string.to_css(dest),
            Self::Integer(ref integer) => integer.to_css(dest),
            Self::CalcNumber(ref calc) => calc.to_css(dest),
        }
    }
}

impl ToCss for SpecifiedIdentFunction {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        dest.write_str("ident(")?;
        let mut iter = self.components.iter();
        if let Some(first) = iter.next() {
            first.to_css(dest)?;
            for component in iter {
                dest.write_str(" ")?;
                component.to_css(dest)?;
            }
        }
        dest.write_str(")")
    }
}

impl SpecifiedIdentFunction {
    pub(crate) fn parse<'i, 't>(
        context: &ParserContext,
        input: &mut CSSParser,
    ) -> Result<Self, StyleParseError> {
        input.parse_nested_block(|input| Self::parse_arguments(context, input))
    }

    pub(crate) fn parse_arguments(
        context: &ParserContext,
        input: &mut CSSParser,
    ) -> Result<Self, StyleParseError> {
        let mut components = vec![];
        while !input.is_exhausted() {
            let component = match *input.next()? {
                Token::Ident(ref ident) => {
                    IdentFunctionComponent::Ident(OwnedStr::from(ident.as_ref().to_owned()))
                },
                Token::QuotedString(ref string) => {
                    IdentFunctionComponent::String(OwnedStr::from(string.as_ref().to_owned()))
                },
                Token::Number {
                    int_value: Some(value),
                    ..
                } => IdentFunctionComponent::Integer(specified::Integer::new(value)),
                Token::Function(ref name) => {
                    let function = specified::calc::CalcNode::math_function(context, name)?;
                    let value =
                        specified::calc::CalcNode::parse_number_node(context, input, function)?;
                    IdentFunctionComponent::CalcNumber(value)
                },
                _ => return Err(StyleParseError::unexpected_token()),
            };
            components.push(component);
        }
        if components.is_empty() {
            return Err(cssparser::ParseError::custom(
                StyleParseErrorKind::UnspecifiedError,
            ));
        }
        Ok(Self {
            components: components.into(),
        })
    }

    pub(crate) fn to_computed_ident(&self, context: &computed::Context) -> CustomIdent {
        let value = self
            .compute_ident(context, Some(0))
            .expect("unresolved numbers have a fallback");
        CustomIdent(Atom::from(value))
    }

    pub(crate) fn resolve_ident(&self, context: &computed::Context) -> Option<CustomIdent> {
        self.compute_ident(context, None)
            .filter(|ident| !ident.is_empty())
            .map(|ident| CustomIdent(Atom::from(ident)))
    }

    fn compute_ident(
        &self,
        context: &computed::Context,
        unresolved_number: Option<i32>,
    ) -> Option<String> {
        let mut result = String::new();
        for component in self.components.iter() {
            match *component {
                IdentFunctionComponent::Ident(ref ident)
                | IdentFunctionComponent::String(ref ident) => result.push_str(ident),
                IdentFunctionComponent::Integer(ref integer) => {
                    result.push_str(&integer.to_computed_value(context).to_string())
                },
                IdentFunctionComponent::CalcNumber(ref calc) => {
                    let value = calc
                        .to_number_with_context(context)
                        .ok()
                        .map(|value| (value + 0.5).floor() as i32)
                        .or(unresolved_number)?;
                    result.push_str(&value.to_string());
                },
            }
        }
        Some(result)
    }

    pub(crate) fn has_font_relative_length(&self) -> bool {
        self.components.iter().any(|component| match *component {
            IdentFunctionComponent::CalcNumber(ref calc) => calc.has_font_relative_length(),
            _ => false,
        })
    }
}

/// A list of component values, including the list's multiplier.
#[derive(Clone, ToComputedValue, ToResolvedValue, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct ComponentList<Component> {
    /// Multiplier
    pub multiplier: Multiplier,
    /// The list of components contained.
    pub components: crate::OwnedSlice<Component>,
}

impl<Component: Animate> Animate for ComponentList<Component> {
    fn animate(&self, other: &Self, procedure: Procedure) -> Result<Self, ()> {
        if self.multiplier != other.multiplier {
            return Err(());
        }
        let components = animated::lists::by_computed_value::animate(
            &self.components,
            &other.components,
            procedure,
        )?;
        Ok(Self {
            multiplier: self.multiplier,
            components,
        })
    }
}

impl<Component: ToCss> ToCss for ComponentList<Component> {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        let mut iter = self.components.iter();
        let Some(first) = iter.next() else {
            return Ok(());
        };
        first.to_css(dest)?;

        // The separator implied by the multiplier for this list.
        let separator = match self.multiplier {
            // <https://drafts.csswg.org/cssom-1/#serialize-a-whitespace-separated-list>
            Multiplier::Space => " ",
            // <https://drafts.csswg.org/cssom-1/#serialize-a-comma-separated-list>
            Multiplier::Comma => ", ",
        };
        for component in iter {
            dest.write_str(separator)?;
            component.to_css(dest)?;
        }
        Ok(())
    }
}

/// A struct for a single specified registered custom property value that includes its original URL
/// data so the value can be uncomputed later.
#[derive(Clone, Debug, MallocSizeOf, ToCss, ToComputedValue, ToResolvedValue, ToShmem, ToTyped)]
// Registered components are visited through ValueInner. URL and taint data are metadata.
#[typed(skip_derive_fields)]
pub struct Value<Component> {
    /// The registered custom property value.
    pub(crate) v: ValueInner<Component>,
    /// The URL data of the registered custom property from before it was computed. This is
    /// necessary to uncompute registered custom properties.
    #[css(skip)]
    url_data: UrlExtraData,
    /// Flag indicating whether this value is tainted by an attr().
    #[css(skip)]
    pub attr_tainted: bool,
}

impl<Component: PartialEq> PartialEq for Value<Component> {
    // Ignore the url_data field when comparing values for equality.
    // attr_tainted is compared so the cascade doesn't treat a tainted
    // value as equal to an untainted one, which could lose the taint.
    fn eq(&self, other: &Self) -> bool {
        self.v == other.v && self.attr_tainted == other.attr_tainted
    }
}

impl<Component: Animate> Animate for Value<Component> {
    fn animate(&self, other: &Self, procedure: Procedure) -> Result<Self, ()> {
        let v = self.v.animate(&other.v, procedure)?;
        Ok(Value {
            v,
            url_data: self.url_data.clone(),
            attr_tainted: self.attr_tainted || other.attr_tainted,
        })
    }
}

impl<Component> Value<Component> {
    /// Returns the typed components or the universal token stream of this value.
    pub fn inner(&self) -> &ValueInner<Component> {
        &self.v
    }

    /// Creates a new registered custom property value.
    pub fn new(v: ValueInner<Component>, url_data: UrlExtraData) -> Self {
        Self {
            v,
            url_data,
            attr_tainted: Default::default(),
        }
    }

    /// Creates a new registered custom property value presumed to have universal syntax.
    pub fn universal(var: Arc<ComputedPropertyValue>) -> Self {
        let attr_tainted = var.is_attr_tainted();
        let url_data = var.url_data.clone();
        let v = ValueInner::Universal(var);
        Self {
            v,
            url_data,
            attr_tainted,
        }
    }
}

impl<L, N, P, LP, C, Image, U, Integer, A, T, R, Transform, CustomIdent>
    Value<GenericValueComponent<L, N, P, LP, C, Image, U, Integer, A, T, R, Transform, CustomIdent>>
where
    Self: ToCss,
{
    fn serialization_types(&self) -> (TokenSerializationType, TokenSerializationType) {
        match &self.v {
            ValueInner::Component(component) => component.serialization_types(),
            ValueInner::Universal(_) => unreachable!(),
            ValueInner::List(list) => list
                .components
                .first()
                .map_or(Default::default(), |f| f.serialization_types()),
        }
    }

    /// Convert to an untyped variable value.
    pub fn to_variable_value(&self) -> ComputedPropertyValue {
        if let ValueInner::Universal(ref value) = self.v {
            return (**value).clone();
        }
        let serialization_types = self.serialization_types();
        ComputedPropertyValue::new(
            self.to_css_string(),
            &self.url_data,
            serialization_types.0,
            serialization_types.1,
        )
    }
}

/// A specified registered custom property value.
#[derive(
    Animate, ToComputedValue, ToResolvedValue, ToCss, Clone, Debug, MallocSizeOf, PartialEq, ToShmem,
)]
pub enum ValueInner<Component> {
    /// A single specified component value whose syntax descriptor component did not have a
    /// multiplier.
    Component(Component),
    /// A specified value whose syntax descriptor was the universal syntax definition.
    #[animation(error)]
    Universal(#[ignore_malloc_size_of = "Arc"] Arc<ComputedPropertyValue>),
    /// A list of specified component values whose syntax descriptor component had a multiplier.
    List(#[animation(field_bound)] ComponentList<Component>),
}

/// Specified custom property value.
pub type SpecifiedValue = Value<SpecifiedValueComponent>;

/// Computed custom property value.
pub type ComputedValue = Value<ComputedValueComponent>;

impl SpecifiedValue {
    /// Convert a registered custom property to a Computed custom property value, given input and a
    /// property registration.
    pub fn compute(
        input: &mut CSSParser,
        registration: &PropertyDescriptors,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        context: &computed::Context,
        allow_computationally_dependent: AllowComputationallyDependent,
        attr_taint: AttrTaint,
    ) -> Result<ComputedValue, ()> {
        debug_assert!(!registration.is_universal(), "Shouldn't be needed");
        let Some(ref syntax) = registration.syntax else {
            return Err(());
        };
        let Ok(value) = Self::parse(
            input,
            syntax,
            url_data,
            namespaces,
            allow_computationally_dependent,
            attr_taint,
        ) else {
            return Err(());
        };

        Ok(value.to_computed_value(context))
    }

    /// Parse and validate a registered custom property value according to its syntax descriptor,
    /// and check for computational independence.
    pub fn parse(
        input: &mut CSSParser,
        syntax: &Descriptor,
        url_data: &UrlExtraData,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        allow_computationally_dependent: AllowComputationallyDependent,
        attr_taint: AttrTaint,
    ) -> Result<Self, StyleParseError> {
        Self::parse_for_property(
            input,
            syntax,
            url_data,
            namespaces,
            allow_computationally_dependent,
            attr_taint,
            None,
        )
    }

    pub(crate) fn parse_for_property(
        input: &mut CSSParser,
        syntax: &Descriptor,
        url_data: &UrlExtraData,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        allow_computationally_dependent: AllowComputationallyDependent,
        attr_taint: AttrTaint,
        scope: Option<&RandomScope>,
    ) -> Result<Self, StyleParseError> {
        if syntax.is_universal() {
            let parsed = ComputedPropertyValue::parse(input, namespaces, url_data)?;
            return Ok(Self::new(
                ValueInner::Universal(Arc::new(parsed)),
                url_data.clone(),
            ));
        }

        let mut values = SmallComponentVec::new();
        let mut multiplier = None;
        {
            let mut parser = Parser::new(syntax, &mut values, &mut multiplier);
            parser.parse(
                input,
                url_data,
                allow_computationally_dependent,
                attr_taint,
                scope,
            )?;
        }
        let v = if let Some(multiplier) = multiplier {
            ValueInner::List(ComponentList {
                multiplier,
                components: values.to_vec().into(),
            })
        } else {
            ValueInner::Component(values[0].clone())
        };
        Ok(Self::new(v, url_data.clone()))
    }
}

impl ComputedValue {
    /// Uncomputes the value so that it can go back into the cascade.
    pub fn to_declared_value(&self) -> properties::CustomDeclarationValue {
        if let ValueInner::Universal(ref var) = self.v {
            // The attr()-taint of the wrapper must survive the round-trip through the declared
            // value, otherwise re-cascading the reference-free inner value
            // would launder the taint and allow attribute-derived URLs to be fetched.
            // This is necessary because we currently reimplement the cascade for animations in
            // Servo_GetComputedKeyframeValues. We should instead just use the 'normal' path for
            // animated values. For more information see Bug 1883255.
            // https://drafts.csswg.org/css-values-5/#attr-security
            if self.attr_tainted && !var.is_attr_tainted() {
                let mut tainted = (**var).clone();
                tainted.explicitly_attr_tainted = true;
                return properties::CustomDeclarationValue::Unparsed(Arc::new(tainted));
            }
            return properties::CustomDeclarationValue::Unparsed(Arc::clone(var));
        }
        properties::CustomDeclarationValue::Parsed(Arc::new(ToComputedValue::from_computed_value(
            self,
        )))
    }

    /// Returns the contained variable value if it exists, otherwise `None`.
    pub fn as_universal(&self) -> Option<&Arc<ComputedPropertyValue>> {
        if let ValueInner::Universal(ref var) = self.v {
            Some(var)
        } else {
            None
        }
    }
}

/// Whether the computed value parsing should allow computationaly dependent values like 3em or
/// var(-foo).
///
/// https://drafts.css-houdini.org/css-properties-values-api-1/#computationally-independent
pub enum AllowComputationallyDependent {
    /// Only computationally independent values are allowed.
    No,
    /// Computationally independent and dependent values are allowed.
    Yes,
}

type SmallComponentVec = SmallVec<[SpecifiedValueComponent; 1]>;

struct Parser<'a> {
    syntax: &'a Descriptor,
    output: &'a mut SmallComponentVec,
    output_multiplier: &'a mut Option<Multiplier>,
}

impl<'a> Parser<'a> {
    fn new(
        syntax: &'a Descriptor,
        output: &'a mut SmallComponentVec,
        output_multiplier: &'a mut Option<Multiplier>,
    ) -> Self {
        Self {
            syntax,
            output,
            output_multiplier,
        }
    }

    fn parse(
        &mut self,
        input: &mut CSSParser,
        url_data: &UrlExtraData,
        allow_computationally_dependent: AllowComputationallyDependent,
        attr_taint: AttrTaint,
        scope: Option<&RandomScope>,
    ) -> Result<(), StyleParseError> {
        use self::AllowComputationallyDependent::*;
        let parsing_mode = match allow_computationally_dependent {
            No => ParsingMode::DISALLOW_COMPUTATIONALLY_DEPENDENT,
            Yes => ParsingMode::DEFAULT,
        };
        let mut context = ParserContext::new(
            Origin::Author,
            url_data,
            Some(CssRuleType::Style),
            parsing_mode,
            QuirksMode::NoQuirks,
            /* namespaces = */ Default::default(),
            None,
            None,
            attr_taint,
        );
        for component in self.syntax.components.iter() {
            let result = context.parse_with_random_scope(scope, |context| {
                input.try_parse(|input| {
                    input.parse_entirely(|input| Self::parse_value(context, input, component))
                })
            });
            let Ok(values) = result else { continue };
            self.output.extend(values);
            *self.output_multiplier = component.multiplier();
            break;
        }
        if self.output.is_empty() {
            return Err(StyleParseError::from_basic_kind(
                BasicParseErrorKind::EndOfInput,
            ));
        }
        Ok(())
    }

    fn parse_value(
        context: &ParserContext,
        input: &mut CSSParser,
        component: &SyntaxComponent,
    ) -> Result<SmallComponentVec, StyleParseError> {
        let mut values = SmallComponentVec::new();
        values.push(Self::parse_component_without_multiplier(
            context, input, component,
        )?);

        if let Some(multiplier) = component.multiplier() {
            loop {
                let result = Self::expect_multiplier(input, &multiplier);
                if Self::expect_multiplier_yielded_eof_error(&result) {
                    break;
                }
                result?;
                values.push(Self::parse_component_without_multiplier(
                    context, input, component,
                )?);
            }
        }
        Ok(values)
    }

    fn parse_component_without_multiplier(
        context: &ParserContext,
        input: &mut CSSParser,
        component: &SyntaxComponent,
    ) -> Result<SpecifiedValueComponent, StyleParseError> {
        let data_type = match component.name() {
            ComponentName::DataType(ty) => ty,
            ComponentName::Ident(name) => {
                let ident = CustomIdent::parse(input, &[])?;
                if ident != *name {
                    return Err(StyleParseError::custom(
                        StyleParseErrorKind::UnspecifiedError,
                    ));
                }
                return Ok(SpecifiedValueComponent::CustomIdent(
                    SpecifiedCustomIdent::Ident(ident),
                ));
            },
        };

        let value = match data_type {
            DataType::Length => {
                SpecifiedValueComponent::Length(specified::Length::parse(context, input)?)
            },
            DataType::Number => {
                SpecifiedValueComponent::Number(specified::Number::parse(context, input)?)
            },
            DataType::Percentage => {
                SpecifiedValueComponent::Percentage(specified::Percentage::parse(context, input)?)
            },
            DataType::LengthPercentage => SpecifiedValueComponent::LengthPercentage(
                specified::LengthPercentage::parse(context, input)?,
            ),
            DataType::Color => {
                SpecifiedValueComponent::Color(specified::Color::parse(context, input)?)
            },
            DataType::Image => SpecifiedValueComponent::Image(
                specified::Image::parse_for_registered_custom_property(context, input)?,
            ),
            DataType::Url => {
                SpecifiedValueComponent::Url(specified::url::SpecifiedUrl::parse(context, input)?)
            },
            DataType::Integer => {
                SpecifiedValueComponent::Integer(specified::Integer::parse(context, input)?)
            },
            DataType::Angle => {
                SpecifiedValueComponent::Angle(specified::Angle::parse(context, input)?)
            },
            DataType::Time => {
                SpecifiedValueComponent::Time(specified::Time::parse(context, input)?)
            },
            DataType::Resolution => {
                SpecifiedValueComponent::Resolution(specified::Resolution::parse(context, input)?)
            },
            DataType::TransformFunction => SpecifiedValueComponent::TransformFunction(
                specified::Transform::parse_single_function(context, input)?,
            ),
            DataType::CustomIdent => {
                let name = input
                    .try_parse(|input| {
                        input.expect_function_matching("ident")?;
                        SpecifiedIdentFunction::parse(context, input)
                    })
                    .map(SpecifiedCustomIdent::IdentFunction)
                    .or_else(|_| CustomIdent::parse(input, &[]).map(SpecifiedCustomIdent::Ident))?;
                SpecifiedValueComponent::CustomIdent(name)
            },
            DataType::TransformList => {
                let transforms = specified::Transform::parse(context, input)?;
                if transforms.0.is_empty() {
                    return Err(StyleParseError::custom(
                        StyleParseErrorKind::UnspecifiedError,
                    ));
                }
                SpecifiedValueComponent::TransformList(transforms)
            },
            DataType::String => {
                let string = input.expect_string()?;
                SpecifiedValueComponent::String(string.as_ref().to_owned().into())
            },
        };
        Ok(value)
    }

    fn expect_multiplier_yielded_eof_error(result: &Result<(), StyleParseError>) -> bool {
        matches!(
            result,
            Err(StyleParseError {
                kind: ParseErrorKind::Basic(BasicParseErrorKind::EndOfInput),
                ..
            })
        )
    }

    fn expect_multiplier(
        input: &mut CSSParser,
        multiplier: &Multiplier,
    ) -> Result<(), StyleParseError> {
        match multiplier {
            Multiplier::Space => {
                input.expect_whitespace()?;
                if input.is_exhausted() {
                    // If there was trailing whitespace, do not interpret it as a multiplier
                    return Err(StyleParseError::from_basic_kind(
                        BasicParseErrorKind::EndOfInput,
                    ));
                }
                Ok(())
            },
            Multiplier::Comma => Ok(input.expect_comma()?),
        }
    }
}

/// An animated value for custom property.
#[derive(Clone, Debug, MallocSizeOf, PartialEq)]
pub struct CustomAnimatedValue {
    /// The name of the custom property.
    pub(crate) name: crate::custom_properties::Name,
    /// The computed value of the custom property.
    /// `None` represents the guaranteed-invalid value.
    pub(crate) value: Option<ComputedValue>,
}

impl Animate for CustomAnimatedValue {
    fn animate(&self, other: &Self, procedure: Procedure) -> Result<Self, ()> {
        if self.name != other.name {
            return Err(());
        }
        let value = self.value.animate(&other.value, procedure)?;
        Ok(Self {
            name: self.name.clone(),
            value,
        })
    }
}

impl CustomAnimatedValue {
    pub(crate) fn from_computed(
        name: &crate::custom_properties::Name,
        value: Option<&ComputedValue>,
    ) -> Self {
        Self {
            name: name.clone(),
            value: value.cloned(),
        }
    }

    pub(crate) fn from_declaration(
        declaration: &properties::CustomDeclaration,
        context: &computed::Context,
        attribute_tracker: &mut crate::dom::AttributeTracker,
        mut lookup: Option<crate::custom_properties::PropertyDependencyLookup<'_>>,
    ) -> Option<Self> {
        use crate::custom_properties::{
            PropertyDependencyLookup, custom_property_dependencies_ready,
            substitute_with_property_lookup,
        };

        let name = &declaration.name;
        let computed = |value| {
            Some(Self {
                name: name.clone(),
                value: Some(value),
            })
        };
        let value = match &declaration.value {
            CustomDeclarationValue::Parsed(value) => {
                return computed(value.to_computed_value(context));
            },
            CustomDeclarationValue::CSSWideKeyword(keyword) => {
                return Self::from_keyword(name, *keyword, context);
            },
            CustomDeclarationValue::Unparsed(value) => value,
        };

        let stylist = context
            .builder
            .stylist
            .expect("Need a Stylist to get property registration!");
        let registration = stylist.get_custom_property_registration(name);
        let universal = || computed(ComputedValue::universal(Arc::clone(value)));
        if registration.is_universal() {
            return universal();
        }

        // Resolve only the references selected by substitution. Their values
        // can introduce relative units or discard an unused fallback.
        let substitute = cfg!(feature = "moli") && value.has_references();
        let resolved;
        let (css, attr_taint) = if substitute {
            let Ok(result) = substitute_with_property_lookup(
                value,
                &context.builder.substitution_functions,
                stylist,
                context,
                attribute_tracker,
                lookup
                    .as_mut()
                    .map(|lookup| &mut **lookup as PropertyDependencyLookup<'_>),
            ) else {
                return Self::from_keyword(name, CSSWideKeyword::Unset, context);
            };
            resolved = result.css;
            (resolved.as_ref(), result.attr_taint)
        } else {
            (value.css.as_str(), AttrTaint::default())
        };
        let mut input = CSSParser::new(css);
        if substitute && let Ok(keyword) = input.try_parse(CSSWideKeyword::parse) {
            return Self::from_keyword(name, keyword, context);
        }
        if cfg!(feature = "moli")
            && let Some(lookup) = lookup
            && !custom_property_dependencies_ready(
                registration,
                value,
                css,
                context.is_root_element(),
                lookup,
            )
        {
            return None;
        }

        // URL validation consumes the ranges below. Keep the whole-value
        // taint for later var() substitutions of the sampled property.
        let attr_tainted = value.explicitly_attr_tainted || !attr_taint.is_empty();
        match SpecifiedValue::compute(
            &mut input,
            registration,
            None,
            &value.url_data,
            context,
            AllowComputationallyDependent::Yes,
            attr_taint,
        ) {
            Ok(mut value) => {
                value.attr_tainted |= attr_tainted;
                computed(value)
            },
            Err(()) if substitute => Self::from_keyword(name, CSSWideKeyword::Unset, context),
            Err(()) => universal(),
        }
    }

    fn from_keyword(
        name: &crate::custom_properties::Name,
        keyword: CSSWideKeyword,
        context: &computed::Context,
    ) -> Option<Self> {
        let stylist = context.builder.stylist.unwrap();
        let registration = stylist.get_custom_property_registration(name);
        let inherit = match keyword {
            CSSWideKeyword::Initial => false,
            CSSWideKeyword::Inherit => true,
            CSSWideKeyword::Unset => registration.inherits(),
            // FIXME(bug 1533327): Revert requires the value from an earlier cascade.
            CSSWideKeyword::Revert | CSSWideKeyword::RevertRule | CSSWideKeyword::RevertLayer => {
                return None;
            },
        };
        let values = if inherit {
            context.builder.inherited_custom_properties()
        } else {
            stylist.get_custom_property_initial_values()
        };
        Some(Self::from_computed(name, values.get(registration, name)))
    }

    pub(crate) fn to_declaration(&self) -> properties::PropertyDeclaration {
        properties::PropertyDeclaration::Custom(properties::CustomDeclaration {
            name: self.name.clone(),
            value: match &self.value {
                Some(value) => value.to_declared_value(),
                None => CustomDeclarationValue::CSSWideKeyword(CSSWideKeyword::Initial),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::properties_and_values::syntax::Descriptor as SyntaxDescriptor;
    use crate::stylesheets::UrlExtraData;

    fn parse_specified_value(css: &str, syntax: &str) -> SpecifiedValue {
        let url_data = UrlExtraData::from(url::Url::parse("https://example.test/").unwrap());
        let descriptor = SyntaxDescriptor::from_str(syntax, /* save_specified = */ false).unwrap();
        let input = css;
        let mut input = CSSParser::new(input);
        SpecifiedValue::parse(
            &mut input,
            &descriptor,
            &url_data,
            None,
            AllowComputationallyDependent::Yes,
            AttrTaint::default(),
        )
        .unwrap()
    }

    #[test]
    fn registered_interpolation_preserves_attr_taint_from_either_endpoint() {
        let url_data = UrlExtraData::from(url::Url::parse("https://example.test/").unwrap());
        let number = |n| {
            ComputedValue::new(
                ValueInner::Component(ComputedValueComponent::Number(n)),
                url_data.clone(),
            )
        };
        let clean = number(2.);
        let mut tainted = number(6.);
        tainted.attr_tainted = true;
        let midpoint = |a: &ComputedValue, b| {
            a.animate(b, Procedure::Interpolate { progress: 0.5 })
                .unwrap()
        };
        assert!(!midpoint(&clean, &clean).attr_tainted);
        for value in [midpoint(&clean, &tainted), midpoint(&tainted, &clean)] {
            assert!(value.attr_tainted);
            assert_eq!(
                value.v,
                ValueInner::Component(ComputedValueComponent::Number(4.))
            );
            let CustomDeclarationValue::Parsed(decl) = value.to_declared_value() else {
                panic!("expected a registered declaration");
            };
            assert!(decl.attr_tainted);
        }
    }

    #[test]
    fn registered_custom_ident_accepts_ident_function() {
        let value = parse_specified_value(
            r#"ident("--myident" calc(42 * sign(1em - 1px)))"#,
            "<custom-ident>",
        );
        assert_eq!(
            value.to_css_string(),
            r#"ident("--myident" calc(42 * sign(1em - 1px)))"#
        );
    }
}
