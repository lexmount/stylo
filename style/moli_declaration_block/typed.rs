//! Context-sensitive Typed OM writes. All conversions happen before the
//! declaration block is edited. A failed list never partially changes it.

use super::*;
use crate::derives::ToShmem;
use crate::properties::{CSSWideKeyword, LonghandId, SpecifiedUnit};
use crate::typed_om::expression::{MathOperator, NumericNode, NumericUnit};
use crate::typed_om::{ImageValue, NumericValue, TypedValue};
use crate::values::specified::color::{Color, SystemColor};
use servo_arc::Arc;
use std::ops::ControlFlow;

/// Input precision or structure that cannot be reconstructed from the
/// declaration. This shares a single sparse list and invalidation policy.
#[derive(Clone, Debug, PartialEq, ToShmem)]
pub enum SpecifiedInput {
    Unit(SpecifiedUnit),
    Keyword(String),
    Math(Expression),
    Transform(Vec<TransformInput>),
}

#[derive(Clone, Debug, PartialEq, ToShmem)]
pub(crate) struct SpecifiedItem {
    pub index: usize,
    pub input: SpecifiedInput,
}

impl SpecifiedItem {
    pub(crate) fn unit(index: usize, unit: SpecifiedUnit) -> Self {
        Self {
            index,
            input: SpecifiedInput::Unit(unit),
        }
    }

    #[cfg(test)]
    pub(crate) fn as_unit(&self) -> &SpecifiedUnit {
        let SpecifiedInput::Unit(unit) = &self.input else {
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
    Math(Expression),
    Transform(Vec<TransformInput>),
    Image(Arc<ImageValue>),
    Color(Arc<TypedColor>),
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
            if shorthand == ShorthandId::VerticalAlign {
                use crate::properties::shorthands::vertical_align;
                use crate::values::specified::{AlignmentBaseline, BaselineSource};
                vertical_align::Longhands {
                    alignment_baseline: AlignmentBaseline::Baseline,
                    baseline_shift: input.get()?,
                    baseline_source: BaselineSource::Auto,
                }
                .expand(&mut declarations, context);
            } else {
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
            }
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
                // The source remains a double. Bound the representation used by
                // the cascade so an overflowing literal is still valid CSS.
                let original = *value;
                let mut source = SpecifiedUnit::for_cascade(original, unit)?;
                let value = source.value;
                // SVG user coordinates parse as lengths. Preserve an explicitly
                // supplied number, including when its range check is deferred.
                if unit == "number" && id.is_some_and(is_stroke_coordinate) {
                    let mut parsed = parse(&value.to_string()).or_else(|| {
                        source.calculation = true;
                        parse(&format!("calc({value} * 1px)"))
                    })?;
                    source.value = original;
                    parsed.specified_items.push(SpecifiedItem::unit(0, source));
                    return Some(parsed);
                }
                let direct = numeric(NumericInput::unit(context, &source));
                source.value = original;
                let mut parsed = if let Some(parsed) = direct {
                    parsed
                } else {
                    // A range-restricted value defers clamping to computed
                    // value time. Reuse the native math path for its operand.
                    let parsed = calculation(&[NumericNode::Unit(NumericUnit {
                        value,
                        unit: unit.clone(),
                    })])?;
                    let (canonical, ratio) = canonical_unit(unit);
                    source = SpecifiedUnit::calculation(original * ratio, canonical.into());
                    parsed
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
                if id == Some(LonghandId::ColumnRuleWidth) {
                    parsed.specified_items.push(SpecifiedItem::unit(0, source));
                } else if id.is_some() {
                    return Some(parsed.with_unit(source, &numeric));
                }
                Some(parsed)
            },
            TypedInput::Keyword(keyword) => {
                if let Ok(wide) = CSSWideKeyword::from_ident(keyword) {
                    return match property.longhand_id() {
                        Some(id) => Some(single(PropertyDeclaration::css_wide_keyword(id, wide))),
                        None => parse(wide.to_str()),
                    };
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
                let mut text = String::new();
                cssparser::serialize_identifier(keyword, &mut text).ok()?;
                let mut parsed = parse(&text)?;
                let TypedValue::Keyword(keyword) = parsed.single_typed_item()? else {
                    return None;
                };
                if matches!(
                    property.longhand_id(),
                    Some(LonghandId::ColumnRuleStyle | LonghandId::ColumnRuleWidth)
                ) {
                    parsed.specified_items.push(SpecifiedItem {
                        index: 0,
                        input: SpecifiedInput::Keyword(keyword.0),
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
                    && let Some(mut unit) = SpecifiedUnit::for_cascade(v.value, &v.unit)
                    && id.from_typed_unit(context, &unit).is_some()
                {
                    unit.value = v.value;
                    return Some(parsed.with_unit(unit, &value));
                }
                parsed.specified_items.push(SpecifiedItem {
                    index: 0,
                    input: SpecifiedInput::Math(nodes.clone()),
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
                        input: SpecifiedInput::Transform(items.clone()),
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

    fn with_unit(mut self, unit: SpecifiedUnit, value: &NumericValue) -> Self {
        if let Some(unit) = unit.retained_for(value) {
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
                    &[TypedInput::Math(nodes)],
                    false,
                    None,
                    context,
                )
            };
            for name in ["stroke-width", "stroke-dashoffset", "stroke-dasharray"] {
                let sum = parse(name, MathOperator::Sum, "number").unwrap();
                assert!(
                    matches!(&sum.specified_items[0].input, SpecifiedInput::Math(nodes)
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
        with_detached_style_context(|context| {
            for (name, value, unit, text) in [
                ("width", 12.5, "px", "12.5px"),
                ("height", 5., "em", "5em"),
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
                let input = SpecifiedUnit::new(value, unit.into());
                let native = id
                    .from_typed_unit(context, &input)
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
        TypedInput::Math(nodes)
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
                        SpecifiedInput::Math(_)
                    ));
                }
            }
            for value in [0., -0.] {
                let grid = ParsedCssomProperty::from_typed(
                    "grid-template-columns",
                    &[scalar(value, "fr")],
                    false,
                    None,
                    ctx,
                );
                assert_eq!(grid.is_some(), value.is_sign_positive());
            }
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
                let name = id.name();
                // Typed OM interprets numbers in SVG stroke coordinates as
                // user units, including when a calculation returns a number.
                let stroke = PropertyId::parse(name, ctx)
                    .ok()
                    .and_then(|p| p.longhand_id())
                    .is_some_and(is_stroke_coordinate);
                let numeric = |text: &str| {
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
                            matches!(&parsed.specified_items[0].input, SpecifiedInput::Math(saved) if saved == nodes),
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
                                input: SpecifiedInput::Math(_),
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
            assert!(convert("margin", TypedInput::Keyword("initial".into())).is_some());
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
            let escaped = convert("grid-row-start", TypedInput::Keyword("a b".into())).unwrap();
            assert_eq!(escaped.value().as_deref(), Some(r"a\ b"));
            let width = convert("width", scalar(-1.1234567891234567, "cm")).unwrap();
            assert!(width.specified_items[0].as_unit().is_calculation());
            assert_eq!(width.specified_items[0].as_unit().unit, "px");
        });
    }
}
