//! Context-sensitive Typed OM writes. All conversions happen before the
//! declaration block is edited. A failed list never partially changes it.

use super::*;
use crate::derives::ToShmem;
use crate::properties::{CSSWideKeyword, LonghandId, SpecifiedUnit};
use crate::typed_om::expression::{MathOperator, NumericNode};
use crate::typed_om::{NumericValue, TypedValue};
use std::ops::ControlFlow;

/// Original operands that cannot be reconstructed from a single-precision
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
    Unparsed(String),
    Keyword(String),
    Unit { value: f64, unit: String },
    Math(Expression),
    Transform(Vec<TransformInput>),
    Image(String),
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
        let property = PropertyId::parse(name, context).ok()?;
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

    fn typed_item(
        property: &PropertyId,
        input: &TypedInput,
        context: &ParserContext<'_>,
        remaining: &std::cell::Cell<usize>,
    ) -> Option<Self> {
        let parse = |text: &str| {
            Parser::new(text).next().ok()?;
            Self::parse_value(property.clone(), text, false, context)
        };
        let single = |decl| Self {
            property: property.clone(),
            importance: Importance::Normal,
            declarations: SourcePropertyDeclaration::with_one(decl),
            specified_items: Vec::new(),
        };
        match input {
            TypedInput::Text(text) => Self::parse_typed_text(property.clone(), text, context),
            TypedInput::Unparsed(text) => {
                let parsed = parse(text)?;
                (!parsed.is_removal()
                    && (matches!(property, PropertyId::Custom(_)) || parsed.has_unresolved_value()))
                .then_some(parsed)
            },
            _ if matches!(property, PropertyId::Custom(_)) => None,
            TypedInput::Unit { value, unit } => {
                if !value.is_finite() {
                    return None;
                }
                let id = property.longhand_id();
                // The source remains a double. Bound the representation used by
                // the cascade so an overflowing literal is still valid CSS.
                let original = *value;
                let mut source = SpecifiedUnit::new(
                    original.clamp(f32::MIN as f64, f32::MAX as f64),
                    unit.clone(),
                );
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
                let direct = id.and_then(|id| id.from_typed_unit(context, &source));
                source.value = original;
                let mut parsed = if let Some(decl) = direct {
                    single(decl)
                } else {
                    // More complex grammars and deferred range checks use the
                    // property parser, preserving the original double.
                    let suffix = match unit.as_str() {
                        "number" => "",
                        "percent" => "%",
                        s if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic()) => s,
                        _ => return None,
                    };
                    let text = format!("{value}{suffix}");
                    parse(&text).or_else(|| {
                        let (canonical, ratio) = canonical_unit(unit);
                        source.calculation = true;
                        source.value = original * ratio;
                        source.unit = canonical.into();
                        parse(&format!("calc({text})"))
                    })?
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
                if let Some(id) = id
                    && let Some(unit) = source
                        .retained_for(&numeric)
                        .or_else(|| (id == LonghandId::ColumnRuleWidth).then_some(source))
                {
                    parsed.specified_items.push(SpecifiedItem::unit(0, unit));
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
                let mut expression = TypedCalculation::new(nodes, remaining)?;
                expression.number_as_px = property.longhand_id().is_some_and(is_stroke_coordinate);
                let mut parsed = Self::parse_value(
                    property.clone(),
                    expressions::CALC,
                    false,
                    &context.with_typed_math(&expression),
                )?;
                let TypedValue::Numeric(_) = parsed.single_typed_item()? else {
                    return None;
                };
                // A shorthand can reify as a scalar but has no single longhand
                // on which to store an authored expression.
                let Some(id) = property.longhand_id() else {
                    return Some(parsed);
                };
                if let [
                    NumericNode::Math(MathOperator::Sum, children),
                    NumericNode::Unit(v),
                ] = nodes.as_slice()
                    && children == &[1]
                    && v.value.is_finite()
                {
                    let unit = SpecifiedUnit::new(v.value, v.unit.clone());
                    // A positive number alone does not establish integer or range validity.
                    if id.from_typed_unit(context, &unit).is_some() {
                        parsed.specified_items.push(SpecifiedItem::unit(0, unit));
                        return Some(parsed);
                    }
                }
                // The cascade may fold a sum to one value. Declared maps
                // still expose the original operands, even for an exact sum.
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
            TypedInput::Image(text) => {
                let parsed = parse(text)?;
                matches!(parsed.single_typed_item()?, TypedValue::Image(_)).then_some(parsed)
            },
        }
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
            let escaped = convert("grid-row-start", TypedInput::Keyword("a b".into())).unwrap();
            assert_eq!(escaped.value().as_deref(), Some(r"a\ b"));
            let width = convert("width", scalar(-1.1234567891234567, "cm")).unwrap();
            assert!(width.specified_items[0].as_unit().is_calculation());
            assert_eq!(width.specified_items[0].as_unit().unit, "px");
        });
    }
}
