/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg(feature = "servo")]

use style::moli_declaration_block::{CssSetResult, parse_declaration_block};

// Expanding and serializing `all` must see the same enabled longhands.
// Run in a separate test binary because other tests enable properties
// through process-wide preferences such as layout.grid.enabled.
#[test]
fn setting_all_projects_and_serializes_one_declaration() {
    let mut block = parse_declaration_block("display: block; color: red;");
    let update = block.set_property_with_projection("all", "inherit", false);
    assert_ne!(update.set_result, CssSetResult::ParseError);
    assert_eq!(update.entries.len(), 1);
    let entry = &update.entries[0];
    assert_eq!(entry.name, "all");
    assert_eq!(entry.value, "inherit");
    assert!(!entry.priority);
    assert_eq!(block.css_text(), "all: inherit;");
}
