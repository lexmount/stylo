//! Context-sensitive Typed OM writes. All conversions happen before the
//! declaration block is edited. A failed list never partially changes it.

use super::*;
use crate::derives::ToShmem;
use crate::properties::{CSSWideKeyword, LonghandId, SpecifiedUnit};
use crate::typed_om::expression::{MathOperator, NumericNode, NumericUnit};
use crate::typed_om::{ImageValue, NumericValue, TypedValue};
use crate::values::specified::border::{BorderImageRepeat, BorderImageRepeatKeyword};
use crate::values::specified::color::{Color, SystemColor};
use servo_arc::Arc;
use std::ops::ControlFlow;

/// Input precision or structure that cannot be reconstructed from the
/// declaration. This shares a single sparse list and invalidation policy.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum SpecifiedInput {
    Unit(SpecifiedUnit),
    Keyword(String),
    Math(Arc<Expression>),
    Transform(Vec<TransformInput>),
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
pub(super) enum RetainedInput {
    Specified(SpecifiedInput),
    BorderImageRepeat(BorderImageRepeatKeyword),
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
pub(crate) struct SpecifiedItem {
    pub index: usize,
    pub(super) input: RetainedInput,
}

impl SpecifiedItem {
    pub(crate) fn unit(index: usize, unit: SpecifiedUnit) -> Self {
        Self {
            index,
            input: RetainedInput::Specified(SpecifiedInput::Unit(unit)),
        }
    }

    #[cfg(test)]
    pub(crate) fn as_unit(&self) -> &SpecifiedUnit {
        let RetainedInput::Specified(SpecifiedInput::Unit(unit)) = &self.input else {
            panic!("expected a unit")
        };
        unit
    }
}

/// A script value after Web IDL conversion. Distinguish authored CSS and
/// property-bound values from objects whose class constrains their grammar.
pub enum TypedInput {
    Text(String),
    Opaque(Arc<OpaqueValue>),
    Unparsed(String),
    /// The only segment is a variable reference with no fallback.
    VariableReference(String),
    Keyword(String),
    Unit {
        value: f64,
        unit: String,
    },
    Math(Arc<Expression>),
    Transform(Vec<TransformInput>),
    Image(Arc<ImageValue>),
    Color(Arc<TypedColor>),
}

impl TypedInput {
    /// Keep one immutable graph through validation, declaration storage and reads.
    pub fn math(nodes: Expression) -> Self {
        Self::Math(Arc::new(nodes))
    }
}

impl ParsedCssomProperty {
    /// Prepare a replacement in the destination's actual parser context.
    /// For append, borrow the previous declaration after script conversions.
    pub fn from_typed(
        name: &str,
        values: &[TypedInput],
        append: bool,
        previous: Option<&PropertyDeclarationBlock>,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let property = PropertyId::parse_unchecked(name, context.use_counters).ok()?;
        Self::from_typed_by_id(property, values, append, previous, context)
    }

    /// Prepare a Typed OM write using the ID resolved by the map lookup.
    pub fn from_typed_by_id(
        property: PropertyId,
        values: &[TypedInput],
        append: bool,
        previous: Option<&PropertyDeclarationBlock>,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let property = property.validate_for_context(context).ok()?;
        let remaining = std::cell::Cell::new(crate::typed_om::expression::MAX_WORK);
        let [first, rest @ ..] = values else {
            return None;
        };
        if !append && rest.is_empty() {
            // The numeric form of vertical-align is a baseline shift with
            // the other baseline properties reset by the shorthand.
            if matches!(first, TypedInput::Unit { .. } | TypedInput::Math(_))
                && property.as_shorthand().ok() == Some(ShorthandId::VerticalAlign)
            {
                use crate::properties::{LonghandId, shorthands::vertical_align};
                let shift = PropertyId::NonCustom(LonghandId::BaselineShift.into());
                let mut parsed = Self::typed_item(&shift, first, context, &remaining)?;
                let PropertyDeclaration::BaselineShift(value) =
                    parsed.declarations.declarations.pop()?
                else {
                    return None;
                };
                // Keep an explicit zero from a typed write distinct from
                // an omitted shift, even if both serialize as zero.
                if let TypedInput::Unit { value: n, unit } = first
                    && *n == 0.
                    && parsed.specified_items.is_empty()
                {
                    parsed
                        .specified_items
                        .push(SpecifiedItem::unit(0, SpecifiedUnit::new(*n, unit.clone())));
                }
                parsed.property = property;
                vertical_align::expand(None, None, Some(value))
                    .expand(&mut parsed.declarations, context);
                return Some(parsed);
            }
            return Self::typed_item(&property, first, context, &remaining);
        }
        let id = property
            .longhand_id()
            .filter(|id| id.accepts_typed_list())?;
        let mut parts = Vec::with_capacity(values.len());
        let mut units = Vec::new();
        let mut offset = 0;

        if append
            && let Some(block) = previous
            && let Some(decl) = block.cssom_declaration(&property)
        {
            let CssomDeclaration::Property(decl) = decl else {
                return None;
            };
            offset = decl.typed_list_len()?;
            units.extend_from_slice(block.specified_items(id));
            parts.push(decl.clone());
        }
        for value in values {
            let mut parsed = Self::typed_item(&property, value, context, &remaining)?;
            let decl = parsed.declarations.declarations.pop()?;
            let count = decl.typed_list_len()?;
            for mut unit in parsed.specified_items {
                unit.index += offset;
                units.push(unit);
            }
            offset += count;
            parts.push(decl);
        }
        let decl = PropertyDeclaration::join_typed_lists(parts)?;
        Some(Self {
            property,
            importance: Importance::Normal,
            declarations: SourcePropertyDeclaration::with_one(decl),
            specified_items: units,
        })
    }

    // Only CSSOM accepts an empty string as a request to remove a declaration.
    // Check for a token on the same parser that consumes the value.
    pub(super) fn parse_typed_value(
        property: PropertyId,
        value: &str,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let mut input = Parser::new(value);
        if input.is_exhausted() {
            return None;
        }
        Self::parse_input(property, Some(input), false, context)
    }

    fn typed_item(
        property: &PropertyId,
        input: &TypedInput,
        context: &ParserContext<'_>,
        remaining: &std::cell::Cell<usize>,
    ) -> Option<Self> {
        let parse = |text: &str| Self::parse_typed_value(property.clone(), text, context);
        let prepared = |declarations| Self {
            property: property.clone(),
            importance: Importance::Normal,
            declarations,
            specified_items: Vec::new(),
        };
        let single = |decl| prepared(SourcePropertyDeclaration::with_one(decl));
        let numeric = |input: NumericInput<'_>| {
            if let Some(id) = property.longhand_id() {
                return id.from_typed_numeric(input).map(single);
            }
            // Mirror visit_shorthand_item. Only values represented by a single
            // numeric component can be supplied as a CSSNumericValue.
            let shorthand = property.as_shorthand().ok()?;
            let mut declarations = SourcePropertyDeclaration::default();
            let mut ids = shorthand.longhands();
            let (first, second) = (ids.next()?, ids.next()?);
            if ids.next().is_some()
                || !first.is_logical()
                || !second.is_logical()
                || first.logical_group()? != second.logical_group()?
            {
                return None;
            }
            declarations.push(first.from_typed_numeric(input)?);
            declarations.push(second.from_typed_numeric(input)?);
            Some(prepared(declarations))
        };
        let calculation = |nodes: &[NumericNode]| {
            let mut plan = TypedCalculation::new(nodes, remaining)?;
            plan.number_as_px = property.longhand_id().is_some_and(is_stroke_coordinate);
            numeric(NumericInput::calculation(context, &plan))
        };
        let color = |value| {
            property
                .non_custom_id()?
                .from_typed_color(context, value)
                .map(prepared)
        };
        match input {
            TypedInput::Opaque(value) => value.prepare(property, context),
            TypedInput::Text(text) => Self::parse_typed_text(property.clone(), text, context),
            TypedInput::VariableReference(name) => {
                use crate::custom_properties::VariableValue;
                use crate::properties::{CustomDeclaration, CustomDeclarationValue};
                let value = VariableValue::variable_reference(name, context.url_data)?;
                let mut declarations = SourcePropertyDeclaration::default();
                match property {
                    PropertyId::Custom(name) => {
                        declarations.push(PropertyDeclaration::Custom(CustomDeclaration {
                            name: name.clone(),
                            value: CustomDeclarationValue::Unparsed(Arc::new(value)),
                        }))
                    },
                    PropertyId::NonCustom(id) => {
                        declarations.push_with_variables(
                            id.longhand_or_shorthand(),
                            value,
                            id.is_legacy_mask_composite(),
                            false,
                        );
                        if let Some(counters) = context.use_counters {
                            counters.non_custom_properties.record(*id);
                        }
                    },
                }
                Some(prepared(declarations))
            },
            TypedInput::Unparsed(text) => {
                let parsed = parse(text)?;
                (!parsed.is_removal()
                    && (matches!(property, PropertyId::Custom(_)) || parsed.has_unresolved_value()))
                .then_some(parsed)
            },
            _ if matches!(property, PropertyId::Custom(_)) => None,
            TypedInput::Unit { value, unit } => {
                let id = property.longhand_id();
                let input = NumericInput::unit(context, *value, unit)?;
                // A unitless SVG stroke is a user coordinate, even when the
                // range check needs a deferred length calculation.
                if unit == "number" && id.is_some_and(is_stroke_coordinate) {
                    let (bounded, _) = input.literal()?;
                    let mut source = SpecifiedUnit::new(*value, unit.clone());
                    let mut parsed = parse(&bounded.to_string()).or_else(|| {
                        source.calculation = true;
                        parse(&format!("calc({bounded} * 1px)"))
                    })?;
                    parsed.specified_items.push(SpecifiedItem::unit(0, source));
                    return Some(parsed);
                }
                let direct = numeric(input);
                let defer_clamping = direct.is_none();
                let mut parsed = if let Some(parsed) = direct {
                    parsed
                } else {
                    let (bounded, _) = input.literal()?;
                    calculation(&[NumericNode::Unit(NumericUnit {
                        value: bounded,
                        unit: unit.clone(),
                    })])?
                };
                let TypedValue::Numeric(numeric) = parsed.single_typed_item()? else {
                    return None;
                };
                if let NumericValue::Unit(result) = &numeric {
                    let actual = result.css_unit_name();
                    if actual != unit && !(unit == "percent" && actual == "number") {
                        return None;
                    }
                }
                if id == Some(LonghandId::ColumnRuleWidth) && !defer_clamping {
                    parsed.specified_items.push(SpecifiedItem::unit(
                        0,
                        SpecifiedUnit::new(*value, unit.clone()),
                    ));
                } else if id.is_some() {
                    return Some(parsed.with_unit(*value, unit, &numeric, defer_clamping));
                }
                Some(parsed)
            },
            TypedInput::Keyword(keyword) => {
                if let Ok(wide) = CSSWideKeyword::from_ident(keyword) {
                    if let Some(id) = property.longhand_id() {
                        return Some(single(PropertyDeclaration::css_wide_keyword(id, wide)));
                    }
                    let id = property.non_custom_id()?;
                    let mut declarations = SourcePropertyDeclaration::default();
                    declarations.push_css_wide_keyword(id.longhand_or_shorthand(), wide);
                    if let Some(counters) = context.use_counters {
                        counters.non_custom_properties.record(id);
                    }
                    return Some(prepared(declarations));
                }
                // A keyword object is one specified item. CSS text and computed
                // values represent the same repeat pair as an opaque value.
                if property.longhand_id() == Some(crate::properties::LonghandId::BorderImageRepeat)
                {
                    let repeat = BorderImageRepeatKeyword::from_ident(keyword).ok()?;
                    let mut parsed = single(PropertyDeclaration::BorderImageRepeat(
                        BorderImageRepeat(repeat, repeat),
                    ));
                    parsed.specified_items.push(SpecifiedItem {
                        index: 0,
                        input: RetainedInput::BorderImageRepeat(repeat),
                    });
                    return Some(parsed);
                }
                // CSSColorValue.parse returns keywords for these colors. A property
                // read may still reify a system color as an opaque CSSStyleValue.
                let named = if keyword.eq_ignore_ascii_case("currentcolor") {
                    Some(Color::CurrentColor)
                } else {
                    SystemColor::from_ident(keyword).ok().map(Color::System)
                };
                if let Some(parsed) = named.and_then(color) {
                    return Some(parsed);
                }
                // Custom identifiers are supplied unescaped by CSSKeywordValue.
                // Short keywords can use stack storage. Escaping may also
                // push a short identifier past the inline capacity.
                let mut inline = arrayvec::ArrayString::<32>::new();
                let mut parsed = if keyword.len() <= inline.capacity()
                    && cssparser::serialize_identifier(keyword, &mut inline).is_ok()
                {
                    parse(&inline)?
                } else {
                    let mut text = String::with_capacity(keyword.len().max(2 * inline.capacity()));
                    cssparser::serialize_identifier(keyword, &mut text).ok()?;
                    parse(&text)?
                };
                let TypedValue::Keyword(keyword) = parsed.single_typed_item()? else {
                    return None;
                };
                if matches!(
                    property.longhand_id(),
                    Some(LonghandId::ColumnRuleStyle | LonghandId::ColumnRuleWidth)
                ) {
                    parsed.specified_items.push(SpecifiedItem {
                        index: 0,
                        input: RetainedInput::Specified(SpecifiedInput::Keyword(keyword.0)),
                    });
                }
                Some(parsed)
            },
            TypedInput::Math(nodes) => {
                let mut parsed = calculation(nodes)?;
                let TypedValue::Numeric(value) = parsed.single_typed_item()? else {
                    return None;
                };
                // A shorthand can reify as a scalar but has no single longhand
                // on which to store an authored expression.
                let Some(id) = property.longhand_id() else {
                    return Some(parsed);
                };
                // Only a single, independently valid operand is a scalar.
                // Equal totals do not preserve operand order or shared nodes.
                if let [
                    NumericNode::Math(MathOperator::Sum, children),
                    NumericNode::Unit(v),
                ] = nodes.as_slice()
                    && children == &[1]
                    && let Some(input) = NumericInput::unit(context, v.value, &v.unit)
                    && id.from_typed_numeric(input).is_some()
                {
                    return Some(parsed.with_unit(v.value, &v.unit, &value, false));
                }
                parsed.specified_items.push(SpecifiedItem {
                    index: 0,
                    input: RetainedInput::Specified(SpecifiedInput::Math(nodes.clone())),
                });
                Some(parsed)
            },
            TypedInput::Transform(items) => {
                if property.longhand_id()? != crate::properties::LonghandId::Transform {
                    return None;
                }
                let mut parsed = single(TransformInput::declaration(items, context, remaining)?);
                let TypedValue::Transform(result) = parsed.single_typed_item()? else {
                    return None;
                };
                if result.len() != items.len()
                    || result.iter().zip(items).any(|(v, original)| {
                        TransformInput::from_component(v).ok().as_ref() != Some(original)
                    })
                {
                    parsed.specified_items.push(SpecifiedItem {
                        index: 0,
                        input: RetainedInput::Specified(SpecifiedInput::Transform(items.clone())),
                    });
                }
                Some(parsed)
            },
            TypedInput::Color(input) => color(input.specified(context, remaining)?),
            TypedInput::Image(image) => property
                .longhand_id()?
                .from_typed_image(context, image)
                .map(single),
        }
    }

    fn with_unit(
        mut self,
        original: f64,
        unit: &str,
        value: &NumericValue,
        defer_clamping: bool,
    ) -> Self {
        if let Some(unit) = SpecifiedUnit::retained_for(original, unit, value, defer_clamping) {
            self.specified_items.push(SpecifiedItem::unit(0, unit));
        }
        self
    }

    fn single_typed_item(&self) -> Option<TypedValue> {
        let mut value = None;
        self.visit_specified_items(&mut |item| {
            if value.is_some() {
                return ControlFlow::Break(());
            }
            value = Some(item.reify());
            ControlFlow::Continue(())
        })
        .continue_value()?;
        value.flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_indent_flags_preserve_the_entire_value() {
        with_detached_style_context(|context| {
            let parse = |text| ParsedCssomProperty::parse("text-indent", text, false, context);
            assert!(parse("2em").unwrap().single_typed_item().is_some());
            for (input, css) in [
                ("hanging 2em", "2em hanging"),
                ("2em each-line", "2em each-line"),
                ("each-line 2em hanging", "2em hanging each-line"),
            ] {
                let value = parse(input).unwrap();
                assert_eq!(value.value().as_deref(), Some(css));
                assert!(value.single_typed_item().is_none());
            }
            for invalid in ["hanging", "2em hanging hanging", "each-line 0 each-line"] {
                assert!(parse(invalid).is_none());
            }
        });
    }

    #[test]
    fn typed_keywords_share_the_longhand_grammar() {
        static_prefs::set_pref!("layout.writing-mode.enabled", true);
        with_detached_style_context(|context| {
            let check = |name: &str, keyword: &str| {
                let parsed = ParsedCssomProperty::from_typed(
                    name,
                    &[TypedInput::Keyword(keyword.into())],
                    false,
                    None,
                    context,
                )
                .unwrap_or_else(|| panic!("{name}: {keyword}"));
                assert_eq!(parsed.value().as_deref(), Some(keyword));
                let Some(TypedValue::Keyword(value)) = parsed.single_typed_item() else {
                    panic!("expected a keyword for {name}: {keyword}");
                };
                assert_eq!(value.0, keyword);
            };
            for name in ["break-before", "break-after"] {
                for keyword in ["avoid-page", "avoid-column", "column", "recto", "verso"] {
                    check(name, keyword);
                    let legacy = format!("page-{name}");
                    assert!(ParsedCssomProperty::parse(&legacy, keyword, false, context).is_none());
                }
            }
            for caps in [
                "all-small-caps",
                "petite-caps",
                "all-petite-caps",
                "unicase",
                "titling-caps",
            ] {
                check("font-variant-caps", caps);
            }
            check("text-wrap-style", "pretty");
            check("writing-mode", "sideways-lr");
            check("writing-mode", "sideways-rl");
            check("pointer-events", "bounding-box");
            for pan in ["pan-left", "pan-right", "pan-up", "pan-down"] {
                check("touch-action", pan);
            }
        });
    }

    #[test]
    fn math_display_defaults_to_inline_and_preserves_explicit_block() {
        with_detached_style_context(|context| {
            let parse = |text| ParsedCssomProperty::parse("display", text, false, context);
            for text in ["math", "inline math", "math inline"] {
                let value = parse(text).unwrap();
                assert_eq!(value.value().as_deref(), Some("math"));
                assert!(matches!(
                    value.single_typed_item(),
                    Some(TypedValue::Keyword(_))
                ));
            }
            for text in ["block math", "math block"] {
                let value = parse(text).unwrap();
                assert_eq!(value.value().as_deref(), Some("block math"));
                assert!(value.single_typed_item().is_none());
            }
            for text in [
                "math math",
                "math list-item",
                "flex math",
                "inline block math",
            ] {
                assert!(parse(text).is_none(), "{text}");
            }
        });
    }

    #[test]
    fn touch_action_allows_one_pan_per_axis() {
        with_detached_style_context(|context| {
            let parse = |text| ParsedCssomProperty::parse("touch-action", text, false, context);
            for (text, canonical) in [
                (
                    "pan-down pinch-zoom pan-right",
                    "pan-right pan-down pinch-zoom",
                ),
                ("pan-down pan-x", "pan-x pan-down"),
                ("pan-y pan-left", "pan-left pan-y"),
            ] {
                let value = parse(text).unwrap();
                assert_eq!(value.value().as_deref(), Some(canonical));
                assert!(value.single_typed_item().is_none());
            }
            for text in [
                "pan-left pan-right",
                "pan-x pan-right",
                "pan-down pan-up",
                "pan-y pan-up",
                "pan-down pan-down",
                "auto pan-left",
                "pan-up manipulation",
            ] {
                assert!(parse(text).is_none(), "{text}");
            }
        });
    }

    fn scalar(value: f64, unit: &str) -> TypedInput {
        TypedInput::Unit {
            value,
            unit: unit.to_owned(),
        }
    }

    #[test]
    fn scalar_shorthands_accept_units_only_when_the_whole_value_is_numeric() {
        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            for (name, unit, accepted) in [
                ("vertical-align", "px", true),
                ("border-block-width", "px", true),
                ("border-inline-width", "percent", false),
                ("margin", "px", false),
            ] {
                let parsed = ParsedCssomProperty::from_typed(
                    name,
                    &[scalar(2., unit)],
                    false,
                    None,
                    context,
                );
                assert_eq!(parsed.is_some(), accepted, "{name}");
            }
        });
    }

    #[test]
    fn stroke_math_keeps_unitless_operands_and_only_converts_numeric_results() {
        use crate::typed_om::expression::NumericUnit;

        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            let parse = |name, op, unit: &str| {
                let nodes = vec![
                    NumericNode::Math(op, vec![1, 2]),
                    NumericNode::Unit(NumericUnit {
                        value: 2.,
                        unit: "number".into(),
                    }),
                    NumericNode::Unit(NumericUnit {
                        value: 3.,
                        unit: unit.into(),
                    }),
                ];
                ParsedCssomProperty::from_typed(
                    name,
                    &[TypedInput::math(nodes)],
                    false,
                    None,
                    context,
                )
            };
            for name in ["stroke-width", "stroke-dashoffset", "stroke-dasharray"] {
                let sum = parse(name, MathOperator::Sum, "number").unwrap();
                assert!(
                    matches!(&sum.specified_items[0].input, RetainedInput::Specified(SpecifiedInput::Math(nodes))
                    if matches!(&nodes[2], NumericNode::Unit(v) if v.unit == "number"))
                );
                assert!(parse(name, MathOperator::Product, "px").is_some());
                assert!(parse(name, MathOperator::Sum, "px").is_none());
                assert!(parse(name, MathOperator::Product, "s").is_none());
            }
            assert!(parse("width", MathOperator::Sum, "number").is_none());
        });
    }

    #[test]
    fn native_units_share_the_specified_grammar() {
        static_prefs::set_pref!("layout.unimplemented", true);
        static_prefs::set_pref!("layout.columns.enabled", true);
        with_detached_style_context(|context| {
            for (name, value, unit, text) in [
                ("width", 12.5, "px", "12.5px"),
                ("height", 5., "em", "5em"),
                ("column-height", 3.125, "cm", "3.125cm"),
                ("column-height", 0., "px", "0px"),
                ("min-width", 50., "percent", "50%"),
                ("margin-left", -5., "rem", "-5rem"),
                ("left", 4., "px", "4px"),
                ("padding-top", 3., "px", "3px"),
                ("line-height", 1.5, "number", "1.5"),
                ("order", -3., "number", "-3"),
                ("order", 1e45, "number", "2147483647"),
                ("opacity", 25., "percent", "25%"),
                ("animation-duration", 2., "s", "2s"),
                ("transition-duration", 0.5, "ms", "0.5ms"),
                ("background-size", 25., "percent", "25%"),
                ("mask-size", 1., "px", "1px"),
            ] {
                let property = PropertyId::parse(name, context).unwrap();
                let id = property.longhand_id().unwrap();
                let input = NumericInput::unit(context, value, unit).unwrap();
                let native = id
                    .from_typed_numeric(input)
                    .unwrap_or_else(|| panic!("{name}"));
                let parsed = ParsedCssomProperty::parse(name, text, false, context).unwrap();
                assert_eq!(parsed.declarations.declarations[0], native, "{name}");
                let typed = ParsedCssomProperty::from_typed(
                    name,
                    &[scalar(value, unit)],
                    false,
                    None,
                    context,
                )
                .unwrap();
                assert_eq!(typed.value(), parsed.value(), "{name}");
            }
        });
    }

    fn expression(op: MathOperator, terms: &[(f64, &str)]) -> TypedInput {
        let mut nodes = vec![NumericNode::Math(op, (1..=terms.len()).collect())];
        nodes.extend(terms.iter().map(|&(value, unit)| {
            NumericNode::Unit(NumericUnit {
                value,
                unit: unit.into(),
            })
        }));
        TypedInput::math(nodes)
    }

    #[test]
    fn typed_literals_respect_endpoints_before_narrowing() {
        static_prefs::set_pref!("layout.grid.enabled", true);
        with_detached_style_context(|ctx| {
            // Both members of each pair round to the same f32. A one-term
            // sum can discard its root only when the original literal fits.
            for (name, value, accepts) in [
                ("font-weight", 1., true),
                ("font-weight", 0.99999999, false),
                ("font-weight", 1000., true),
                ("font-weight", 1000.00001, false),
                ("initial-letter", 1., true),
                ("initial-letter", 0.99999999, false),
            ] {
                let write = |input| {
                    ParsedCssomProperty::from_typed(name, &[input], false, None, ctx).unwrap()
                };
                let literal = write(scalar(value, "number"));
                let sum = write(expression(MathOperator::Sum, &[(value, "number")]));
                if accepts {
                    assert!(literal.specified_items.is_empty(), "{name}: {value}");
                    assert!(sum.specified_items.is_empty(), "{name}: {value}");
                } else {
                    let deferred = literal.specified_items[0].as_unit();
                    assert!(deferred.is_calculation());
                    assert_eq!(deferred.value, value);
                    assert!(matches!(
                        &sum.specified_items[0].input,
                        RetainedInput::Specified(SpecifiedInput::Math(_))
                    ));
                }
            }
            for value in [0., -0., -1., -1e-40] {
                let grid = ParsedCssomProperty::from_typed(
                    "grid-template-columns",
                    &[scalar(value, "fr")],
                    false,
                    None,
                    ctx,
                );
                assert_eq!(grid.is_some(), value >= 0.);
            }
        });
    }

    #[test]
    fn shape_threshold_accepts_numeric_objects_only_if_the_result_is_a_number() {
        with_detached_style_context(|context| {
            let write = |v| {
                ParsedCssomProperty::from_typed("shape-image-threshold", &[v], false, None, context)
            };
            assert!(write(scalar(0.5, "number")).is_some());
            assert!(write(scalar(50., "percent")).is_none());
            assert!(
                write(expression(
                    MathOperator::Sum,
                    &[(0., "percent"), (0., "percent")]
                ))
                .is_none()
            );
            assert!(write(TypedInput::Text("50%".into())).is_some());
            let ratio = TypedInput::math(vec![
                NumericNode::Math(MathOperator::Product, vec![1, 2]),
                NumericNode::Unit(NumericUnit {
                    value: 50.,
                    unit: "percent".into(),
                }),
                NumericNode::Math(MathOperator::Invert, vec![3]),
                NumericNode::Unit(NumericUnit {
                    value: 20.,
                    unit: "percent".into(),
                }),
            ]);
            assert!(write(ratio).is_some());
        });
    }

    #[test]
    fn native_numeric_inputs_match_css_for_each_longhand_and_alias() {
        use crate::properties::NonCustomPropertyId;
        use MathOperator::*;

        static_prefs::set_pref!("layout.unimplemented", true);
        static_prefs::set_pref!("layout.columns.enabled", true);
        static_prefs::set_pref!("layout.grid.enabled", true);
        static_prefs::set_pref!("layout.css.scroll-driven-animations.enabled", true);
        with_detached_style_context(|ctx| {
            let check = |name: &str,
                         text: &str,
                         input: &TypedInput,
                         expected: Option<&ParsedCssomProperty>| {
                let actual = ParsedCssomProperty::from_typed(
                    name,
                    std::slice::from_ref(input),
                    false,
                    None,
                    ctx,
                );
                assert_eq!(
                    actual.as_ref().map(|p| &p.declarations.declarations),
                    expected.map(|p| &p.declarations.declarations),
                    "{name} {text}"
                );
                actual
            };
            let expressions = [
                (
                    "calc(-2px + 1px)",
                    expression(Sum, &[(-2., "px"), (1., "px")]),
                ),
                (
                    "calc(-2em + 1%)",
                    expression(Sum, &[(-2., "em"), (1., "percent")]),
                ),
                (
                    "calc(-2% + 1%)",
                    expression(Sum, &[(-2., "percent"), (1., "percent")]),
                ),
                (
                    "calc(-2 + 1)",
                    expression(Sum, &[(-2., "number"), (1., "number")]),
                ),
                (
                    "calc(-2deg + 1deg)",
                    expression(Sum, &[(-2., "deg"), (1., "deg")]),
                ),
                ("calc(-2s + 1s)", expression(Sum, &[(-2., "s"), (1., "s")])),
                (
                    "calc(3px * 1.5)",
                    expression(Product, &[(3., "px"), (1.5, "number")]),
                ),
                ("calc(-20deg)", expression(Negate, &[(20., "deg")])),
                ("calc(1 / 2)", expression(Invert, &[(2., "number")])),
                ("min(1px, 1em)", expression(Min, &[(1., "px"), (1., "em")])),
                ("max(1s, 2ms)", expression(Max, &[(1., "s"), (2., "ms")])),
                (
                    "clamp(0px, 50%, 80px)",
                    expression(Clamp, &[(0., "px"), (50., "percent"), (80., "px")]),
                ),
            ];
            for id in NonCustomPropertyId::iter() {
                // vertical-align expands a numeric input into three declarations.
                if id.as_shorthand() == Some(ShorthandId::VerticalAlign) {
                    continue;
                }
                let name = id.name();
                // Typed OM interprets numbers in SVG stroke coordinates as
                // user units, including when a calculation returns a number.
                let stroke = PropertyId::parse(name, ctx)
                    .ok()
                    .and_then(|p| p.longhand_id())
                    .is_some_and(is_stroke_coordinate);
                let numeric = |text: &str| {
                    // Only the CSS text grammar accepts a percentage here.
                    if name == "shape-image-threshold" && text.contains('%') {
                        return None;
                    }
                    let parsed = if stroke {
                        ParsedCssomProperty::parse_typed(name, text, ctx)
                    } else {
                        ParsedCssomProperty::parse(name, text, false, ctx)
                    };
                    parsed.filter(|p| matches!(p.single_typed_item(), Some(TypedValue::Numeric(_))))
                };
                for (text, input) in &expressions {
                    if let Some(parsed) = check(name, text, input, numeric(text).as_ref()) {
                        if parsed.property.longhand_id().is_none() {
                            assert!(parsed.specified_items.is_empty(), "{name} {text}");
                            continue;
                        }
                        let TypedInput::Math(nodes) = input else {
                            unreachable!()
                        };
                        assert!(
                            matches!(&parsed.specified_items[0].input, RetainedInput::Specified(SpecifiedInput::Math(saved)) if saved == nodes),
                            "{name} {text}"
                        );
                    }
                }
                // The text grammar independently decides whether a scalar
                // needs deferred clamping. CSS also accepts unitless lengths
                // in some contexts, but those are not CSS.number() values.
                for (text, value, unit) in [
                    ("1", 1., "number"),
                    ("0", 0., "number"),
                    ("-2", -2., "number"),
                    ("1.5", 1.5, "number"),
                    ("1001", 1001., "number"),
                    ("2px", 2., "px"),
                    ("-1.25cm", -1.25, "cm"),
                    ("2em", 2., "em"),
                    ("25%", 25., "percent"),
                    ("-2.5%", -2.5, "percent"),
                    ("2s", 2., "s"),
                    ("-1.25ms", -1.25, "ms"),
                    ("20deg", 20., "deg"),
                    ("1fr", 1., "fr"),
                ] {
                    let literal = numeric(text).filter(|p| {
                        unit != "number" || stroke || matches!(
                            p.single_typed_item(),
                            Some(TypedValue::Numeric(NumericValue::Unit(ref v))) if v.css_unit_name() == "number"
                        )
                    });
                    let calc = format!("calc({text})");
                    let deferred = numeric(&calc);
                    check(
                        name,
                        text,
                        &scalar(value, unit),
                        literal.as_ref().or(deferred.as_ref()),
                    );
                    let sum = expression(Sum, &[(value, unit)]);
                    if let Some(parsed) = check(name, &calc, &sum, deferred.as_ref()) {
                        let retained = matches!(
                            parsed.specified_items.as_slice(),
                            [SpecifiedItem {
                                input: RetainedInput::Specified(SpecifiedInput::Math(_)),
                                ..
                            }]
                        );
                        let has_source = parsed.property.longhand_id().is_some()
                            && (literal.is_none() || (stroke && unit == "number"));
                        assert_eq!(retained, has_source, "{name} {calc}");
                    }
                }
            }
        });
    }

    #[test]
    fn existing_lists_are_merged_without_losing_precision_or_boundaries() {
        with_detached_style_context(|context| {
            let property = "transition-duration";
            let a = 1.1234567891234567;
            let b = 2.123_456_789_123_457;
            let mut block = PropertyDeclarationBlock::new();
            let mut updates = SourcePropertyDeclarationUpdate::default();
            let mut parsed = ParsedCssomProperty::from_typed(
                property,
                &[TypedInput::Text("1s, 2s/*".into()), scalar(a, "s")],
                false,
                None,
                context,
            )
            .unwrap();
            assert!(parsed.prepare_cssom_update(&block, &mut updates));
            parsed.apply_update(&mut block, &mut updates);
            let append = |args: &[TypedInput]| {
                ParsedCssomProperty::from_typed(property, args, true, Some(&block), context)
            };
            let parsed = append(&[scalar(b, "ms"), TypedInput::Text("calc(4s".into())]).unwrap();
            assert_eq!(parsed.specified_items.len(), 2);
            assert_eq!(
                (
                    parsed.specified_items[0].index,
                    parsed.specified_items[0].as_unit().value
                ),
                (2, a)
            );
            assert_eq!(
                (
                    parsed.specified_items[1].index,
                    parsed.specified_items[1].as_unit().value
                ),
                (3, b)
            );
            assert!(append(&[scalar(2., "s"), scalar(3., "px")]).is_none());
            assert!(append(&[TypedInput::Keyword("initial".into())]).is_none());
            assert!(append(&[TypedInput::Text("var(--time)".into())]).is_none());
            assert_eq!(
                block
                    .specified_items(crate::properties::LonghandId::TransitionDuration)
                    .len(),
                1
            );
        });
    }

    #[test]
    fn typed_images_use_the_destination_grammar_and_url_context() {
        static_prefs::set_pref!("layout.unimplemented", true);
        let base = |url: &str| UrlExtraData::from(url::Url::parse(url).unwrap());
        let source = base("https://source.test/styles/");
        let destination = base("https://destination.test/assets/");
        let source = style_context(&source, QuirksMode::NoQuirks);
        let destination = style_context(&destination, QuirksMode::NoQuirks);
        let input = |text: &str| {
            let parsed =
                ParsedCssomProperty::parse("background-image", text, false, &source).unwrap();
            let Some(TypedValue::Image(image)) = parsed.single_typed_item() else {
                panic!("expected image");
            };
            TypedInput::Image(Arc::new(image))
        };
        let write = |name: &str, values: &[TypedInput]| {
            ParsedCssomProperty::from_typed(name, values, false, None, &destination)
        };
        for name in [
            "background-image",
            "mask-image",
            "list-style-image",
            "border-image-source",
            "-webkit-mask-box-image-source",
            "shape-outside",
        ] {
            for text in [
                "url(icon.svg)",
                "image-set(url(a) 1x, url(b) 2x)",
                "linear-gradient(red, blue)",
            ] {
                let native =
                    write(name, &[input(text)]).unwrap_or_else(|| panic!("{name}: {text}"));
                let parsed = ParsedCssomProperty::parse(name, text, false, &destination).unwrap();
                assert_eq!(
                    native.declarations.declarations[0], parsed.declarations.declarations[0],
                    "{name}: {text}"
                );
            }
        }
        let layers = write("background-image", &[input("url(a)"), input("url(b)")]).unwrap();
        assert_eq!(layers.value().as_deref(), Some(r#"url("a"), url("b")"#));
        for name in ["background", "width", "content", "cursor", "--image"] {
            assert!(write(name, &[input("url(a)")]).is_none(), "{name}");
        }
        let none = ImageValue::Specified(crate::values::specified::Image::None);
        assert!(write("background-image", &[TypedInput::Image(Arc::new(none))]).is_none());
    }

    #[test]
    fn standalone_variables_match_pending_declarations() {
        with_detached_style_context(|context| {
            for property in ["--x", "width", "-webkit-transform", "margin", "all"] {
                let write = |input| {
                    ParsedCssomProperty::from_typed(property, &[input], false, None, context)
                };
                let direct = write(TypedInput::VariableReference("--a b".into())).unwrap();
                let parsed = write(TypedInput::Unparsed(r"var(--a\ b)".into())).unwrap();
                assert_eq!(direct.value(), parsed.value(), "{property}");
                assert_eq!(direct.affected_names(), parsed.affected_names());
                assert_eq!(direct.has_unresolved_value(), parsed.has_unresolved_value());
                assert_eq!(
                    direct.declarations.declarations, parsed.declarations.declarations,
                    "{property}"
                );
                assert!(write(TypedInput::VariableReference("--".into())).is_none());
            }
        });
    }

    #[test]
    fn speak_is_inherited_and_reifies_speech_keywords() {
        use crate::properties::{LonghandId, longhands::speak};
        assert!(LonghandId::Speak.inherited());
        assert!(LonghandId::Speak.is_discrete_animatable());
        assert_eq!(speak::get_initial_value(), speak::computed_value::T::Auto);
        with_detached_style_context(|context| {
            let write = |word: &str| {
                ParsedCssomProperty::from_typed(
                    "speak",
                    &[TypedInput::Keyword(word.into())],
                    false,
                    None,
                    context,
                )
            };
            for word in ["auto", "never", "always"] {
                let parsed = write(&word.to_ascii_uppercase()).unwrap();
                assert_eq!(parsed.value().as_deref(), Some(word));
                assert!(
                    matches!(parsed.single_typed_item(), Some(TypedValue::Keyword(k)) if k.0 == word)
                );
            }
            for invalid in ["normal", "none", "spell-out", "digits"] {
                assert!(write(invalid).is_none());
            }
        });
    }

    #[test]
    fn css_wide_inputs_and_escaped_identifiers_stay_typed() {
        static_prefs::set_pref!("layout.grid.enabled", true);
        with_detached_style_context(|context| {
            let convert = |property, input| {
                ParsedCssomProperty::from_typed(property, &[input], false, None, context)
            };
            assert!(convert("width", scalar(0., "number")).is_none());
            assert!(convert("width", scalar(1., "s")).is_none());
            assert!(convert("width", scalar(f64::INFINITY, "px")).is_none());
            let large = convert("width", scalar(f64::MAX, "px")).unwrap();
            assert_eq!(large.specified_items[0].as_unit().value, f64::MAX);
            assert!(convert("width", TypedInput::Text(large.value().unwrap())).is_some());
            assert!(convert("--x", scalar(2., "px")).is_none());
            for name in ["width", "margin", "all"] {
                let wide = convert(name, TypedInput::Keyword("InItIaL".into())).unwrap();
                assert_eq!(wide.value().as_deref(), Some("initial"), "{name}");
                assert!(!wide.is_removal());
            }
            assert!(convert("width", TypedInput::Text("".into())).is_none());
            for blank in ["", "  ", "/**/", " /* empty */ "] {
                assert!(convert("--x", TypedInput::Text(blank.into())).is_none());
                assert!(convert("--x", TypedInput::Unparsed(blank.into())).is_none());
            }
            assert!(
                ParsedCssomProperty::parse("--x", "", false, context)
                    .unwrap()
                    .is_removal()
            );
            for (ident, css) in [
                ("a b", r"a\ b"),
                ("苹果-橘子", "苹果-橘子"),
                (
                    "123456789-0123456789-0123456789",
                    r"\31 23456789-0123456789-0123456789",
                ),
                (
                    "a long custom identifier with spaces",
                    r"a\ long\ custom\ identifier\ with\ spaces",
                ),
            ] {
                let escaped = convert("grid-row-start", TypedInput::Keyword(ident.into())).unwrap();
                assert_eq!(escaped.value().as_deref(), Some(css));
            }
            let width = convert("width", scalar(-1.1234567891234567, "cm")).unwrap();
            assert!(width.specified_items[0].as_unit().is_calculation());
            assert_eq!(width.specified_items[0].as_unit().unit, "px");
        });
    }
}
