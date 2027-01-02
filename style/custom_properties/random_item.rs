/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Deferred selection of a component value in random-item().
//! <https://drafts.csswg.org/css-values-5/#funcdef-random-item>

use super::*;
use crate::parser::Parse;
use crate::values::computed::ToComputedValue;
use crate::values::specified::Number;

#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub(crate) struct RandomItem {
    // The first argument is the key. Retain all the original offsets for Typed OM.
    pub(crate) arguments: Box<[BranchArgument]>,
    property: Atom,
    index: u32,
}

impl RandomItem {
    pub(super) fn parse(
        input: &mut Parser,
        start: SourcePosition,
        namespaces: Option<&FxHashMap<Prefix, Namespace>>,
        url_data: &UrlExtraData,
        recovery: &mut ValueEndRecovery,
    ) -> Result<Self, ParseError> {
        // Take the index before parsing any nested random-item() functions.
        let (property, index) = match recovery.random_scope {
            Some((id, index)) => {
                index.set(index.get() + 1);
                (Atom::from(id.to_css_string()), index.get())
            },
            None => (Atom::default(), start.byte_index() as u32 + 1),
        };
        let mut arguments = Vec::new();
        loop {
            let argument =
                BranchArgument::parse_result(input, start, namespaces, url_data, recovery)?;
            if arguments.is_empty() && Parser::new(&argument.value.css).is_exhausted() {
                return Err(ParseError::unexpected_token());
            }
            arguments.push(argument);
            if arguments.len() >= 2 && input.is_exhausted() {
                break;
            }
            input.expect_comma()?;
        }
        Ok(Self {
            arguments: arguments.into_boxed_slice(),
            property,
            index,
        })
    }

    pub(crate) fn key(&self) -> &VariableValue {
        &self.arguments[0].value
    }

    /// Resolve only the key. Both the cycle walk and substitution must choose
    /// the same item without evaluating references in any of the other items.
    pub(crate) fn select(
        &self,
        functions: &ComputedSubstitutionFunctions,
        stylist: &Stylist,
        context: &computed::Context,
        tracker: &mut AttributeTracker,
        traversal: &mut SubstitutionTraversal,
    ) -> Result<(&VariableValue, bool), ()> {
        let key = substitute_internal(
            self.key(),
            functions,
            stylist,
            context,
            tracker,
            traversal,
            None,
            None,
        )?;
        let base = Parser::new(&key.css)
            .parse_entirely(|input| self.parse_key(input, context))
            .map_err(|_| ())?;
        let options = &self.arguments[1..];
        let index = (base * options.len() as f32) as usize;
        Ok((
            &options[index.min(options.len() - 1)].value,
            key.attr_tainted,
        ))
    }

    fn parse_key(
        &self,
        input: &mut Parser,
        context: &computed::Context,
    ) -> Result<f32, ParseError> {
        if input
            .try_parse(|p| p.expect_ident_matching("fixed"))
            .is_ok()
        {
            let parser = ident_function_parser_context(&self.key().url_data);
            let number = Number::parse(&parser, input)?;
            let base = number.to_computed_value(context);
            if number.as_calc().is_none() && !(0.0..=1.0).contains(&base) {
                return Err(ParseError::unexpected_token());
            }
            return Ok(base.clamp(0., 1.));
        }

        let indexed_name = || Atom::from(format!("ua-{}-{}", self.property, self.index));
        let mut name = None;
        let mut scope = None;
        let mut element_scoped = false;
        if input.try_parse(|p| p.expect_ident_matching("auto")).is_ok() {
            element_scoped = true;
            scope = Some(indexed_name());
        } else {
            while !input.is_exhausted() {
                let ident = input.expect_ident()?;
                if name.is_none() && ident.starts_with("--") {
                    name = Some(Atom::from(ident.as_ref()));
                } else if !element_scoped && ident.eq_ignore_ascii_case("element-scoped") {
                    element_scoped = true;
                } else if scope.is_none() && ident.eq_ignore_ascii_case("property-scoped") {
                    scope = Some(Atom::from(format!("ua-{}", self.property)));
                } else if scope.is_none() && ident.eq_ignore_ascii_case("property-index-scoped") {
                    scope = Some(indexed_name());
                } else if scope.is_none() && ident.starts_with("ua-") {
                    scope = Some(Atom::from(ident.as_ref()));
                } else {
                    return Err(ParseError::unexpected_token());
                }
            }
            if !element_scoped && name.is_none() && scope.is_none() {
                return Err(ParseError::unexpected_token());
            }
        }
        Ok(context.sample_random((name, scope), element_scoped))
    }
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::properties::PropertyId;

    #[test]
    fn arguments_preserve_groups_empty_items_and_preorder_indices() {
        let url = UrlExtraData::from(url::Url::parse("about:blank").unwrap());
        let context = ident_function_parser_context(&url);
        let property = PropertyId::parse_unchecked_for_testing("border-color").unwrap();
        let parse = |css: &str| {
            Parser::new(css).parse_entirely(|input| {
                VariableValue::parse_for_property(input, &context, &property, false)
            })
        };
        let value = parse("random-item({var(--k)},,{a,b}, random-item(auto, c, d),)").unwrap();
        let SubstitutionFunctionName::RandomItem(outer) = &value.references.refs[0].name else {
            panic!("expected random-item()");
        };
        assert_eq!(outer.key().css, "var(--k)");
        assert_eq!(outer.arguments.len(), 5);
        assert_eq!(outer.arguments[1].value.css, "");
        assert_eq!(outer.arguments[2].value.css, "a,b");
        assert_eq!(outer.arguments[4].value.css, "");
        let SubstitutionFunctionName::RandomItem(inner) =
            &outer.arguments[3].value.references.refs[0].name
        else {
            panic!("expected a nested random-item()");
        };
        assert_eq!(outer.index, 1);
        assert_eq!(inner.index, 2);
        assert_eq!(outer.property, inner.property);
        assert_eq!(outer.property, Atom::from("border-color"));
        for css in [
            "random-item(auto)",
            "random-item(,a)",
            "random-item({},a)",
            "random-item(auto,{a,b} c)",
            "random-item(auto,a {b})",
            "random-item(auto,a;b)",
            "random-item(auto,a !important)",
        ] {
            assert!(parse(css).is_err(), "{css}");
        }
    }
}
