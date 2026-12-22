/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Inline types and values in an @private declaration list.

use crate::custom_properties::{Name, mixins::Bindings, parse_name};
use crate::parser::ParserContext;
use crate::properties::PropertyDeclarationBlock;
use crate::stylesheets::function_rule::FunctionParameter;
use cssparser::{Delimiter, Parser};

/// Parse each declaration independently. A private property has the grammar
/// of a function parameter, except that a value is required. Top-level
/// semicolons separate declarations, including during error recovery.
pub fn parse_declarations(context: &ParserContext, input: &mut Parser) -> PropertyDeclarationBlock {
    let mut block = PropertyDeclarationBlock::new();
    while !input.is_exhausted() {
        let Ok(parameter) = input.parse_until_after(Delimiter::Semicolon, |arg| {
            FunctionParameter::parse(context, arg)
        }) else {
            continue;
        };
        let registration = parameter.local_registration();
        let Some(value) = parameter.default_value else {
            continue;
        };
        let name =
            Name::from(parse_name(parameter.name.0.as_ref()).expect("validated property name"));
        Bindings::declare(&mut block, &name, Some(value), registration);
    }
    block
}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use crate::moli_rule_tree::parse_stylesheet_rule_tree;
    use crate::shared_lock::ToCssWithGuard;
    use crate::stylesheets::{CssRule, CssRuleType};

    #[test]
    fn private_rules_need_a_containing_style_or_mixin() {
        let sheet = parse_stylesheet_rule_tree(
            "@private { --invalid: red; }
             @media all { @private { --invalid: red; } }
             div { @private bad { --x: red; } @private { color: red; } }
             @mixin --theme { @private { --color: green; } }",
        );
        let guard = sheet.shared_lock.read();
        let rules = &sheet.contents.read_with(&guard).rules.read_with(&guard).0;
        assert_eq!(rules.len(), 3);
        assert!(rules[0].children(&guard).is_empty());
        let children = rules[1].children(&guard);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].to_css_string(&guard), "@private { }");
        assert_eq!(
            rules[2].children(&guard)[0].rule_type(),
            CssRuleType::Private
        );
    }

    #[test]
    fn private_declarations_preserve_types_order_and_parsed_references() {
        let sheet = parse_stylesheet_rule_tree(
            "div { @private {
                --a: old; --b type(<length>): 1em; --a: var(--b);
                --missing; --invalid <length>: red; --a: red !important;
                --c type(<color> | <length>): green;
                --d: 'a;b'; --e: 2px   ;
            } }",
        );
        let guard = sheet.shared_lock.read();
        let rules = &sheet.contents.read_with(&guard).rules.read_with(&guard).0;
        let child = &rules[0].children(&guard)[0];
        let CssRule::Private(lock) = child else {
            panic!()
        };
        assert!(lock.read_with(&guard).selectors.slice().is_empty());
        assert_eq!(
            child.to_css_string(&guard),
            "@private { --b <length>: 1em; --a: var(--b); --c type(<color> | <length>): green; --d: 'a;b'; --e: 2px; }"
        );
    }
}
