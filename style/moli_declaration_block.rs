//! Moli-facing CSS declaration block hooks.

use std::borrow::Cow;
use std::fmt::Write;

use cssparser::Parser;
use servo_arc::Arc;
use style_traits::{CssString, ParsingMode, ToCss};

use crate::{
    context::QuirksMode,
    custom_properties::AttrTaint,
    parser::ParserContext,
    properties::{
        AllShorthand, Importance, PropertyDeclaration, PropertyDeclarationBlock,
        PropertyDeclarationId, PropertyId, ShorthandId, SourcePropertyDeclaration,
        SourcePropertyDeclarationUpdate, SubpropertiesVec, append_declaration_value,
        parse_property_declaration_list,
    },
    stylesheets::{CssRuleType, Namespaces, Origin, UrlExtraData},
};

#[cfg(feature = "moli")]
mod colors;
#[cfg(feature = "moli")]
pub use colors::{ChannelProjection, ColorChannel, ParsedColor, TypedColor};
#[cfg(feature = "moli")]
mod expressions;
#[cfg(feature = "moli")]
pub(crate) use expressions::TypedCalculation;
#[cfg(feature = "moli")]
pub use expressions::{Expression, NumericInput, TransformInput};
#[cfg(feature = "moli")]
mod typed;
#[cfg(feature = "moli")]
pub use crate::typed_om::sum_value::canonical_unit;
#[cfg(feature = "moli")]
pub(crate) use typed::SpecifiedItem;
#[cfg(feature = "moli")]
pub use typed::{SpecifiedInput, TypedInput};
#[cfg(feature = "moli")]
mod opaque;
#[cfg(feature = "moli")]
pub use opaque::OpaqueValue;
#[cfg(feature = "moli")]
mod values;
#[cfg(feature = "moli")]
pub use values::StyleMapValue;

#[cfg(feature = "moli")]
fn is_stroke_coordinate(id: crate::properties::LonghandId) -> bool {
    use crate::properties::LonghandId;
    matches!(
        id,
        LonghandId::StrokeWidth | LonghandId::StrokeDashoffset | LonghandId::StrokeDasharray
    )
}

/// A borrowed specified declaration in the authored CSSOM list.
#[derive(Clone, Copy)]
pub enum CssomDeclaration<'a> {
    /// A longhand or custom property.
    Property(&'a PropertyDeclaration),
    /// An unexpanded all shorthand.
    All(&'a AllShorthand),
    /// A complete shorthand with one pending substitution.
    Pending(ShorthandId, &'a crate::custom_properties::VariableValue),
}

impl CssomDeclaration<'_> {
    /// Name exposed to CSSOM.
    pub fn name(self) -> Cow<'static, str> {
        match self {
            Self::Property(decl) => decl.id().name(),
            Self::All(_) => Cow::Borrowed("all"),
            Self::Pending(id, _) => Cow::Borrowed(id.name()),
        }
    }

    /// Expose the same Typed OM items for stored and freshly parsed declarations.
    pub fn visit_specified_items(
        self,
        visit: &mut crate::typed_om::StyleItemVisitor<'_>,
    ) -> std::ops::ControlFlow<()> {
        match self {
            Self::Property(decl) => decl.visit_specified_items(visit),
            Self::Pending(_, value) => visit(value),
            Self::All(AllShorthand::CSSWideKeyword(keyword)) => visit(keyword),
            Self::All(AllShorthand::WithVariables(value)) => visit(&value.variable_value),
            Self::All(AllShorthand::NotSet) => std::ops::ControlFlow::Continue(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CssDeclarationEntry {
    pub name: String,
    pub value: String,
    pub priority: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CssSetResult {
    ParseError,
    Unchanged,
    ModifiedExisting,
    ChangedPropertySet,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CssRemoveResult {
    pub changed: bool,
    pub old_value: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CssMutationProjection {
    pub set_result: CssSetResult,
    pub entries: Vec<CssDeclarationEntry>,
    pub affected_names: Vec<String>,
    pub has_unresolved_value: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CssDeclarationBlock {
    block: PropertyDeclarationBlock,
}

impl CssDeclarationBlock {
    pub fn new(block: PropertyDeclarationBlock) -> Self {
        Self { block }
    }

    pub fn is_empty(&self) -> bool {
        self.block.is_empty()
    }

    pub fn len(&self) -> usize {
        #[cfg(feature = "moli")]
        return self.block.cssom_len();

        #[cfg(not(feature = "moli"))]
        self.block.len()
    }

    pub fn css_text(&self) -> String {
        declaration_block_css_text(&self.block)
    }

    /// Serialize declaration input without dropping the prefixed grammar needed
    /// by extended mask-composite operators and deferred substitution.
    pub fn style_resolution_text(&self) -> String {
        declaration_block_style_resolution_text(&self.block)
    }

    /// Apply the native declaration's grammar to a renderer projection while
    /// preserving every value token and custom-property byte.
    pub fn project_style_resolution_names(&self, text: String) -> String {
        if self
            .block
            .declaration_importance_iter()
            .any(|(declaration, _)| declaration.uses_legacy_mask_composite_syntax())
        {
            project_mask_composite_alias(text)
        } else {
            text
        }
    }

    pub fn item(&self, index: usize) -> Option<String> {
        #[cfg(feature = "moli")]
        return self.block.cssom_item(index).map(Cow::into_owned);

        #[cfg(not(feature = "moli"))]
        {
            let (declaration, _) = self.block.declaration_importance_iter().nth(index)?;
            Some(property_declaration_name(declaration.id()).into_owned())
        }
    }

    pub fn entries(&self) -> Vec<CssDeclarationEntry> {
        self.block
            .declaration_importance_iter()
            .filter_map(|(declaration, importance)| declaration_entry(declaration, importance))
            .collect()
    }

    pub fn property_value(&self, name: &str) -> Option<String> {
        let property = PropertyId::parse_enabled_for_all_content(name).ok()?;
        Some(property_value_by_id(&self.block, &property))
    }

    pub fn property_priority(&self, name: &str) -> bool {
        let Ok(property) = PropertyId::parse_enabled_for_all_content(name) else {
            return false;
        };
        self.block.property_priority(&property) == Importance::Important
    }

    pub fn property_is_declared(&self, name: &str) -> bool {
        let Ok(property) = PropertyId::parse_enabled_for_all_content(name) else {
            return false;
        };
        self.block.first_declaration_to_remove(&property).is_some()
    }

    pub fn affected_names_for_property(name: &str) -> Option<Vec<String>> {
        let property = PropertyId::parse_enabled_for_all_content(name).ok()?;
        Some(affected_names_for_property_id(&property))
    }

    pub fn set_property(&mut self, name: &str, value: &str, priority: bool) -> CssSetResult {
        self.set_property_with_projection(name, value, priority)
            .set_result
    }

    pub fn set_property_with_projection(
        &mut self,
        name: &str,
        value: &str,
        priority: bool,
    ) -> CssMutationProjection {
        let parsed = with_detached_style_context(|context| {
            ParsedCssomProperty::parse(name, value, priority, context)
        });
        match parsed {
            Some(property) => property.replace_with_projection(&mut self.block),
            None => CssMutationProjection::parse_error(),
        }
    }

    pub fn remove_property(&mut self, name: &str) -> CssRemoveResult {
        let Ok(property) = PropertyId::parse_enabled_for_all_content(name) else {
            return CssRemoveResult::default();
        };
        self.remove_property_by_id(&property)
    }

    pub fn into_inner(self) -> PropertyDeclarationBlock {
        self.block
    }

    /// Restore native pending substitutions after reparsing CSSOM text in its
    /// owning cascade context. A partially overwritten shorthand's surviving
    /// longhands serialize as empty values and cannot be recovered from text.
    pub fn restore_pending_substitutions(
        &self,
        block: &mut PropertyDeclarationBlock,
        url_data: &UrlExtraData,
    ) {
        for (declaration, importance) in self.block.declaration_importance_iter() {
            let PropertyDeclaration::WithVariables(variable) = declaration else {
                continue;
            };
            let mut variable = variable.clone();
            variable.value = Arc::new(variable.value.with_url_data(url_data));
            // A compatibility `all` declaration can still win by importance
            // in the text-parsed cascade even though CSSOM stores it separately.
            block.push(PropertyDeclaration::WithVariables(variable), importance);
        }
    }

    fn remove_property_by_id(&mut self, property: &PropertyId) -> CssRemoveResult {
        let Some(first_declaration) = self.block.first_declaration_to_remove(property) else {
            return CssRemoveResult::default();
        };
        let old_value = property_value_by_id(&self.block, property);
        self.block.remove_property(property, first_declaration);
        CssRemoveResult {
            changed: true,
            old_value: Some(old_value),
        }
    }
}

pub(crate) fn declaration_block_style_resolution_text(block: &PropertyDeclarationBlock) -> String {
    let mut output = CssString::new();
    block.to_css(&mut output).ok();
    if block
        .declaration_importance_iter()
        .any(|(declaration, _)| declaration.uses_legacy_mask_composite_syntax())
    {
        project_mask_composite_alias(output)
    } else {
        output
    }
}

fn project_mask_composite_alias(mut text: String) -> String {
    let mut input = Parser::new(&text);
    let mut declaration_start = true;
    let mut names = Vec::new();
    loop {
        let start = input.position().byte_index();
        let Ok(token) = input.next_including_whitespace_and_comments().cloned() else {
            break;
        };
        match token {
            cssparser::Token::WhiteSpace(_) | cssparser::Token::Comment(_) => {},
            cssparser::Token::Semicolon => declaration_start = true,
            cssparser::Token::Ident(name) if declaration_start => {
                if name == "mask-composite" {
                    names.push(start..input.position().byte_index());
                }
                declaration_start = false;
            },
            _ => declaration_start = false,
        }
    }
    drop(input);
    for range in names.into_iter().rev() {
        text.replace_range(range, "-webkit-mask-composite");
    }
    text
}

impl CssMutationProjection {
    /// An invalid property name or value.
    pub fn parse_error() -> Self {
        Self {
            set_result: CssSetResult::ParseError,
            entries: Vec::new(),
            affected_names: Vec::new(),
            has_unresolved_value: false,
        }
    }

    /// The projection of a CSSOM property removal.
    pub fn removal(affected_names: Vec<String>, changed: bool) -> Self {
        Self {
            set_result: if changed {
                CssSetResult::ChangedPropertySet
            } else {
                CssSetResult::Unchanged
            },
            entries: Vec::new(),
            affected_names,
            has_unresolved_value: false,
        }
    }
}

// Use the same expanded declarations for parse(), get() and getAll().
// Only a complete, single component can stand in for a shorthand.
fn visit_shorthand_item<'a>(
    id: ShorthandId,
    get: impl Fn(crate::properties::LonghandId) -> Option<&'a PropertyDeclaration>,
    visit: &mut crate::typed_om::StyleItemVisitor<'_>,
) -> std::ops::ControlFlow<()> {
    use std::ops::ControlFlow::Continue;
    let mut ids = id.longhands();
    let Some(first) = ids.next() else {
        return Continue(());
    };
    let Some(start) = get(first) else {
        return Continue(());
    };
    if let Some(keyword) = start.get_css_wide_keyword() {
        if ids
            .all(|id| get(id).and_then(PropertyDeclaration::get_css_wide_keyword) == Some(keyword))
        {
            return visit(&keyword);
        }
        return Continue(());
    }
    if id == ShorthandId::VerticalAlign {
        return crate::properties::shorthands::vertical_align::typed_component(
            id.longhands().filter_map(get),
        )
        .map_or(Continue(()), visit);
    }
    let Some(second) = ids.next() else {
        return Continue(());
    };
    if ids.next().is_some()
        || !first.is_logical()
        || !second.is_logical()
        || first.logical_group().is_none()
        || first.logical_group() != second.logical_group()
    {
        return Continue(());
    }
    let Some(end) = get(second) else {
        return Continue(());
    };
    let (mut left, mut right) = (String::new(), String::new());
    if start.to_css(&mut left).is_ok() && end.to_css(&mut right).is_ok() && left == right {
        return start.visit_specified_items(visit);
    }
    Continue(())
}

impl PropertyDeclarationBlock {
    /// Visit the scalar Typed OM item of a complete CSSOM shorthand.
    pub fn visit_shorthand_item(
        &self,
        id: ShorthandId,
        visit: &mut crate::typed_om::StyleItemVisitor<'_>,
    ) -> std::ops::ControlFlow<()> {
        visit_shorthand_item(
            id,
            |longhand| {
                self.get(PropertyDeclarationId::Longhand(longhand))
                    .map(|(decl, _)| decl)
            },
            visit,
        )
    }
}

/// A property parsed once in its style rule context, including any expanded
/// longhands. An empty value represents a CSSOM removal.
pub struct ParsedCssomProperty {
    property: PropertyId,
    importance: Importance,
    declarations: SourcePropertyDeclaration,
    #[cfg(feature = "moli")]
    specified_items: Vec<SpecifiedItem>,
}

fn declaration_property_id(declaration: &PropertyDeclaration) -> PropertyId {
    match declaration.id() {
        PropertyDeclarationId::Longhand(id) => PropertyId::NonCustom(id.into()),
        PropertyDeclarationId::Custom(name) => PropertyId::Custom(name.clone()),
    }
}

impl ParsedCssomProperty {
    /// Prepare a normal-priority CSSOM write from a single native declaration.
    /// Committed animation values already have specified types and must clear
    /// any Typed OM inputs retained for the declaration they replace.
    pub fn from_declaration(declaration: PropertyDeclaration) -> Self {
        Self {
            property: declaration_property_id(&declaration),
            importance: Importance::Normal,
            declarations: SourcePropertyDeclaration::with_one(declaration),
            #[cfg(feature = "moli")]
            specified_items: Vec::new(),
        }
    }

    /// Parse a CSSOM value with importance supplied separately.
    pub fn parse(
        name: &str,
        value: &str,
        important: bool,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let property = PropertyId::parse_unchecked(name, context.use_counters).ok()?;
        Self::parse_by_id(property, value, important, context)
    }

    /// Reuse a resolved name without bypassing the destination rule's restrictions.
    pub fn parse_by_id(
        property: PropertyId,
        value: &str,
        important: bool,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let property = property.validate_for_context(context).ok()?;
        let input = (!value.is_empty()).then(|| Parser::new(value));
        Self::parse_input(property, input, important, context)
    }

    fn parse_input(
        property: PropertyId,
        input: Option<Parser<'_>>,
        important: bool,
        context: &ParserContext<'_>,
    ) -> Option<Self> {
        let mut declarations = SourcePropertyDeclaration::default();
        if let Some(mut input) = input {
            input
                .parse_entirely(|input| {
                    PropertyDeclaration::parse_into(
                        &mut declarations,
                        property.clone(),
                        context,
                        input,
                    )
                })
                .ok()?;
        }
        Some(Self {
            property,
            importance: if important {
                Importance::Important
            } else {
                Importance::Normal
            },
            declarations,
            #[cfg(feature = "moli")]
            specified_items: Vec::new(),
        })
    }

    /// The parsed property ID, before shorthand expansion.
    pub fn property(&self) -> &PropertyId {
        &self.property
    }

    /// The property names affected by this mutation, including shorthand resets.
    pub fn affected_names(&self) -> Vec<String> {
        affected_names_for_property_id(&self.property)
    }

    /// Visit specified values before shorthand expansion loses the source
    /// property. Return no items for removal or an opaque shorthand. Callers
    /// can serialize the latter with `value()` if needed.
    pub fn visit_specified_items(
        &self,
        visit: &mut crate::typed_om::StyleItemVisitor<'_>,
    ) -> std::ops::ControlFlow<()> {
        let all = &self.declarations.all_shorthand;
        if !matches!(all, AllShorthand::NotSet) {
            return CssomDeclaration::All(all).visit_specified_items(visit);
        }
        match self.declarations.declarations.as_slice() {
            // A pending substitution is shared by the expanded longhands.
            // Visit the original token stream once for the whole declaration.
            [PropertyDeclaration::WithVariables(decl), ..] => visit(&decl.value.variable_value),
            [value] if self.property.as_shorthand().is_err() => {
                CssomDeclaration::Property(value).visit_specified_items(visit)
            },
            _ => match self.property.as_shorthand() {
                Ok(id) => visit_shorthand_item(
                    id,
                    |longhand| self.find_declaration(PropertyDeclarationId::Longhand(longhand)),
                    visit,
                ),
                _ => std::ops::ControlFlow::Continue(()),
            },
        }
    }

    /// Whether the write removes the property.
    pub fn is_removal(&self) -> bool {
        self.declarations.is_empty()
    }

    /// Whether the parsed value depends on variable substitution.
    pub fn has_unresolved_value(&self) -> bool {
        matches!(
            self.declarations.all_shorthand,
            AllShorthand::WithVariables(_)
        ) || self
            .declarations
            .declarations
            .iter()
            .any(|declaration| matches!(declaration, PropertyDeclaration::WithVariables(_)))
    }

    /// Whether the value expands to ordinary declarations ready to apply.
    pub fn is_ordinary_declaration_list(&self) -> bool {
        !self.declarations.declarations.is_empty() && !self.has_unresolved_value()
    }

    /// Whether the value has just one expanded declaration.
    pub fn is_single_declaration(&self) -> bool {
        self.declarations.declarations.len() == 1
    }

    /// Whether the given name occurs in the emitted entries with that spelling.
    pub fn contains_entry_name(&self, name: &str) -> bool {
        if !matches!(self.declarations.all_shorthand, AllShorthand::NotSet) {
            return name == "all";
        }
        self.declarations
            .declarations
            .iter()
            .any(|declaration| property_declaration_name(declaration.id()) == name)
    }

    /// Project the declarations as specified values for CSSOM.
    pub fn entries(&self) -> Option<Vec<CssDeclarationEntry>> {
        if !matches!(self.declarations.all_shorthand, AllShorthand::NotSet) {
            let value = self.value()?;
            return (!value.is_empty()).then(|| {
                vec![CssDeclarationEntry {
                    name: "all".to_owned(),
                    value,
                    priority: self.importance.important(),
                }]
            });
        }
        self.declarations
            .declarations
            .iter()
            .map(|declaration| declaration_entry(declaration, self.importance))
            .collect()
    }

    /// Serialize the parsed property value with Stylo's CSSOM serializers.
    pub fn value(&self) -> Option<String> {
        if self.is_removal() {
            return None;
        }
        let mut value = CssString::new();
        match self.property.as_shorthand() {
            Ok(ShorthandId::All) => {
                let css = match &self.declarations.all_shorthand {
                    AllShorthand::CSSWideKeyword(keyword) => keyword.to_str(),
                    AllShorthand::WithVariables(value) => &value.variable_value.css,
                    AllShorthand::NotSet => return None,
                };
                value.write_str(css).ok()?;
            },
            Ok(shorthand) => {
                // Use the CSSOM shorthand's enabled longhands in the same order
                // as PropertyDeclarationBlock::shorthand_to_css.
                let declarations = shorthand
                    .longhands()
                    .map(|id| self.find_declaration(PropertyDeclarationId::Longhand(id)))
                    .collect::<Option<SubpropertiesVec<_>>>();
                if let Some(appendable) = declarations
                    .as_ref()
                    .and_then(|declarations| shorthand.get_shorthand_appendable_value(declarations))
                {
                    append_declaration_value(&mut value, appendable).ok()?;
                }
            },
            Err(id) => {
                let decl = self.find_declaration(id)?;
                #[cfg(feature = "moli")]
                if let Some(exact) = SpecifiedItem::underflow_css(decl, &self.specified_items) {
                    return Some(exact);
                }
                decl.cssom_value_to_css(&mut value).ok()?;
            },
        }
        Some(value)
    }

    /// Look up a specified longhand before shorthand serialization.
    pub fn find_declaration(&self, id: PropertyDeclarationId<'_>) -> Option<&PropertyDeclaration> {
        self.declarations
            .declarations
            .iter()
            .find(|declaration| declaration.id() == id)
    }

    /// Append a declaration-list item, respecting existing declaration importance.
    pub fn append_to_declaration_list(mut self, target: &mut PropertyDeclarationBlock) {
        target.extend(self.declarations.drain(), self.importance);
    }

    /// Prepare an ordered update against the current block.
    pub fn prepare_for_update(
        &self,
        target: &PropertyDeclarationBlock,
        updates: &mut SourcePropertyDeclarationUpdate,
    ) -> bool {
        target.prepare_for_update(&self.declarations, self.importance, updates)
    }

    /// Prepare a CSSOM replacement while preserving the source of pending shorthands.
    #[cfg(feature = "moli")]
    pub fn prepare_cssom_update(
        &mut self,
        target: &PropertyDeclarationBlock,
        updates: &mut SourcePropertyDeclarationUpdate,
    ) -> bool {
        target.reuse_pending_shorthand_source(&mut self.declarations);
        self.prepare_for_update(target, updates)
            || target.specified_items_differ(&self.property, &self.specified_items)
    }

    /// Apply an update prepared against the same declarations and block.
    pub fn apply_update(
        mut self,
        target: &mut PropertyDeclarationBlock,
        updates: &mut SourcePropertyDeclarationUpdate,
    ) {
        target.update(self.declarations.drain(), self.importance, updates);
        #[cfg(feature = "moli")]
        if !self.specified_items.is_empty()
            && let Some(id) = self.property.specified_item_longhand()
        {
            target.save_specified_items(id, self.specified_items);
        }
    }

    /// Compare a single declaration's specified spelling after Stylo found
    /// typed equality. Values such as URLs can have equal typed values with
    /// different spellings.
    pub fn has_same_specified_value(&self, target: &PropertyDeclarationBlock) -> bool {
        let Some(incoming) = self.declarations.declarations.first() else {
            return false;
        };
        target
            .get(incoming.id())
            .is_some_and(|(existing, _)| specified_text(existing) == specified_text(incoming))
    }

    /// Replace only the expanded declarations for a CSSOM property write.
    pub fn replace_expanded_declarations(self, target: &mut PropertyDeclarationBlock) {
        if self.is_removal() || !matches!(self.declarations.all_shorthand, AllShorthand::NotSet) {
            remove_property(target, &self.property);
        } else {
            for declaration in &self.declarations.declarations {
                remove_property(target, &declaration_property_id(declaration));
            }
        }
        self.append_to_declaration_list(target);
    }

    /// Replace the property as a whole and project the resulting CSSOM change.
    pub fn replace_with_projection(
        self,
        target: &mut PropertyDeclarationBlock,
    ) -> CssMutationProjection {
        let affected_names = self.affected_names();
        if self.is_removal() {
            let changed = remove_property(target, &self.property);
            return CssMutationProjection::removal(affected_names, changed);
        }
        let Some(entries) = self.entries() else {
            return CssMutationProjection::parse_error();
        };
        let has_unresolved_value = self.has_unresolved_value();
        let before = declaration_block_css_text(target);
        let modified_existing = remove_property(target, &self.property);
        self.append_to_declaration_list(target);

        let set_result = if declaration_block_css_text(target) == before {
            CssSetResult::Unchanged
        } else if modified_existing {
            CssSetResult::ModifiedExisting
        } else {
            CssSetResult::ChangedPropertySet
        };
        CssMutationProjection {
            set_result,
            entries,
            affected_names,
            has_unresolved_value,
        }
    }
}

fn remove_property(block: &mut PropertyDeclarationBlock, property: &PropertyId) -> bool {
    let Some(index) = block.first_declaration_to_remove(property) else {
        return false;
    };
    block.remove_property(property, index);
    true
}

fn specified_text(declaration: &PropertyDeclaration) -> String {
    let mut text = CssString::new();
    let _ = declaration.to_css(&mut text);
    text
}

/// Serialize a borrowed declaration block.
pub fn declaration_block_css_text(block: &PropertyDeclarationBlock) -> String {
    let mut output = CssString::new();
    let _ = block.to_css(&mut output);
    output
}

/// Serialize a value from a borrowed declaration block.
pub fn property_value_by_id(block: &PropertyDeclarationBlock, property: &PropertyId) -> String {
    let mut output = CssString::new();
    let _ = block.property_value_to_css(property, &mut output);
    output
}

fn affected_names_for_property_id(property: &PropertyId) -> Vec<String> {
    let shorthand = match property.as_shorthand() {
        Ok(shorthand) => shorthand,
        Err(id) => return vec![property_declaration_name(id).into_owned()],
    };
    let name = shorthand.name();
    let mut names = vec![name.to_owned()];
    names.extend(shorthand.longhands().map(|id| id.cssom_name().to_owned()));
    append_moli_cssom_affected_names(name, &mut names);
    names
}

fn append_moli_cssom_affected_names(name: &str, names: &mut Vec<String>) {
    match name {
        "border" => append_unique_name(names, "border-image"),
        "font" => append_unique_name(names, "font-variant"),
        "overscroll-behavior" => {
            append_unique_name(names, "overscroll-behavior-x");
            append_unique_name(names, "overscroll-behavior-y");
        },
        _ => {},
    }
}

fn append_unique_name(names: &mut Vec<String>, name: &str) {
    if !names.iter().any(|existing| existing == name) {
        names.push(name.to_owned());
    }
}

/// Map a declaration ID to its exposed CSSOM spelling.
pub fn property_declaration_name(property: PropertyDeclarationId<'_>) -> Cow<'static, str> {
    property.name()
}

/// Serialize a single declaration to a CSSOM entry.
pub fn declaration_entry(
    declaration: &PropertyDeclaration,
    importance: Importance,
) -> Option<CssDeclarationEntry> {
    let name = property_declaration_name(declaration.id()).into_owned();
    let mut value = CssString::new();
    declaration.to_css(&mut value).ok()?;
    Some(CssDeclarationEntry {
        name,
        value,
        priority: importance.important(),
    })
}

pub fn parse_declaration_block(css_text: &str) -> CssDeclarationBlock {
    CssDeclarationBlock::new(parse_declarations(css_text))
}

/// Parse standalone style declarations into the native block.
pub fn parse_declarations(css_text: &str) -> PropertyDeclarationBlock {
    with_detached_style_context(|context| {
        parse_property_declaration_list(context, &mut Parser::new(css_text), &[])
    })
}

/// Construct the parser context for a CSSOM style rule.
pub fn style_context(url_data: &UrlExtraData, quirks_mode: QuirksMode) -> ParserContext<'_> {
    author_rule_context(url_data, quirks_mode, CssRuleType::Style)
}

/// An author rule with an explicit base URL, outside a stylesheet namespace map.
pub fn author_rule_context(
    url_data: &UrlExtraData,
    quirks_mode: QuirksMode,
    rule: CssRuleType,
) -> ParserContext<'_> {
    ParserContext::new(
        Origin::Author,
        url_data,
        Some(rule),
        ParsingMode::DEFAULT,
        quirks_mode,
        Cow::Owned(Namespaces::default()),
        None,
        None,
        AttrTaint::default(),
    )
}

/// Parse without a document. Share only the immutable URL. Parser state,
/// including the random-function index, is local to each parse.
pub fn detached_rule_context(rule: CssRuleType, mode: QuirksMode) -> ParserContext<'static> {
    static BASE: std::sync::LazyLock<UrlExtraData> = std::sync::LazyLock::new(|| {
        UrlExtraData::from(url::Url::parse("about:blank").expect("static URL"))
    });
    author_rule_context(&BASE, mode, rule)
}

/// Run a standalone declaration parse in standards mode.
pub fn with_detached_style_context<T>(f: impl FnOnce(&ParserContext<'_>) -> T) -> T {
    f(&detached_rule_context(
        CssRuleType::Style,
        QuirksMode::NoQuirks,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        CssDeclarationBlock, CssDeclarationEntry, CssSetResult, ParsedCssomProperty,
        parse_declaration_block, property_value_by_id, with_detached_style_context,
    };
    use crate::properties::PropertyDeclarationBlock;

    #[cfg(feature = "moli")]
    #[test]
    fn resolved_properties_obey_destination_rules_and_quirks() {
        use super::{CssRuleType, PropertyId, QuirksMode, TypedInput, detached_rule_context};

        let standards = detached_rule_context(CssRuleType::Style, QuirksMode::NoQuirks);
        let quirks = detached_rule_context(CssRuleType::Style, QuirksMode::Quirks);
        let position = detached_rule_context(CssRuleType::PositionTry, QuirksMode::NoQuirks);
        for (name, value, context, allowed) in [
            ("ToP", "2px", &position, true),
            ("color", "red", &position, false),
            ("--Sample", "red", &position, false),
            ("--Sample", "red", &standards, true),
            ("width", "12", &standards, false),
            ("width", "12", &quirks, true),
        ] {
            let id = PropertyId::parse(name, &standards).unwrap();
            let cssom = ParsedCssomProperty::parse_by_id(id.clone(), value, false, context);
            let typed = ParsedCssomProperty::from_typed_by_id(
                id,
                &[TypedInput::Text(value.into())],
                false,
                None,
                context,
            );
            assert_eq!(cssom.is_some(), allowed, "CSSOM {name}");
            assert_eq!(typed.is_some(), allowed, "Typed OM {name}");
        }
        let empty = PropertyId::Custom(crate::Atom::from(""));
        assert!(ParsedCssomProperty::parse_by_id(empty, "", false, &standards).is_none());
    }

    #[test]
    fn single_keywords_preserve_compound_grammar_boundaries() {
        use crate::typed_om::TypedValue;
        use std::ops::ControlFlow;
        static_prefs::set_pref!("layout.grid.enabled", true);
        static_prefs::set_pref!("layout.unimplemented", true);
        with_detached_style_context(|context| {
            for (property, css, expected) in [
                ("grid-row-start", "auto", Some("auto")),
                ("grid-row-start", r"a\ b", Some("a b")),
                ("grid-row-start", "2", None),
                ("grid-column-end", "span foo", None),
                ("paint-order", "normal", Some("normal")),
                ("paint-order", "fill", Some("fill")),
                ("paint-order", "fill stroke", None),
                ("text-overflow", "clip", Some("clip")),
                ("text-overflow", "ellipsis", Some("ellipsis")),
                ("text-overflow", "clip ellipsis", None),
                ("view-transition-name", "none", Some("none")),
                ("view-transition-name", r"a\ b", Some("a b")),
                ("position-area", "none", Some("none")),
                ("position-area", "span-all", Some("span-all")),
                ("position-area", "top left", None),
            ] {
                let Some(parsed) = ParsedCssomProperty::parse(property, css, false, context) else {
                    panic!("invalid {property} {css}");
                };
                assert!(
                    parsed
                        .visit_specified_items(&mut |item| {
                            let keyword = match item.reify() {
                                Some(TypedValue::Keyword(keyword)) => Some(keyword.0),
                                None => None,
                                other => panic!("unexpected {other:?}"),
                            };
                            assert_eq!(keyword.as_deref(), expected, "{property} {css}");
                            ControlFlow::Break(())
                        })
                        .is_break()
                );
            }
        });
    }

    #[test]
    fn specified_items_keep_unparsed_substitutions() {
        use crate::typed_om::{TypedValue, UnparsedSegment};
        use std::ops::ControlFlow;
        with_detached_style_context(|context| {
            let unparsed = |name, value| {
                let prop = ParsedCssomProperty::parse(name, value, false, context).unwrap();
                let mut result = None;
                let _ = prop.visit_specified_items(&mut |item| {
                    result = item.reify();
                    ControlFlow::Break(())
                });
                let Some(TypedValue::Unparsed(parts)) = result else {
                    panic!("expected unparsed value for {name}: {value}");
                };
                parts
            };
            let wide = unparsed("--x", "initial");
            assert!(
                matches!(wide.as_slice(), [UnparsedSegment::String(text)] if text == "initial")
            );
            let shorthand = unparsed("margin", "var(--value,)");
            assert!(
                matches!(shorthand.as_slice(), [UnparsedSegment::VariableReference(v)]
                if v.has_fallback && v.fallback.is_empty())
            );
            let nested = unparsed("width", "var(--A, var(--B, 4px))");
            let [UnparsedSegment::VariableReference(outer)] = nested.as_slice() else {
                panic!("missing outer variable");
            };
            let [
                UnparsedSegment::String(space),
                UnparsedSegment::VariableReference(inner),
            ] = outer.fallback.as_slice()
            else {
                panic!("missing inner variable");
            };
            assert_eq!(space, " ");
            assert_eq!(inner.variable, "--B");
            assert!(
                matches!(inner.fallback.as_slice(), [UnparsedSegment::String(text)] if text == " 4px")
            );
            let env = unparsed("width", "env(safe-area-inset-left, var(--B))");
            assert!(
                matches!(env.as_slice(), [UnparsedSegment::String(before), UnparsedSegment::VariableReference(_), UnparsedSegment::String(after)] if before == "env(safe-area-inset-left, " && after == ")")
            );
        });
    }

    #[cfg(feature = "moli")]
    #[test]
    fn only_a_complete_pending_shorthand_keeps_the_original_substitution() {
        use crate::properties::PropertyId;
        use crate::typed_om::TypedValue;
        use std::ops::ControlFlow;
        with_detached_style_context(|context| {
            let id = PropertyId::parse_enabled_for_all_content("margin").unwrap();
            let parse = |text: &str| {
                crate::properties::parse_cssom_declaration_list(
                    context,
                    &mut cssparser::Parser::new(text),
                )
            };
            let shorthand = id.as_shorthand().unwrap();
            assert!(
                parse("all: initial")
                    .cssom_shorthand_value(shorthand)
                    .is_none()
            );
            assert_eq!(
                parse("margin: 1px 2px")
                    .cssom_shorthand_value(shorthand)
                    .as_deref(),
                Some("1px 2px")
            );
            let authored = crate::properties::parse_property_declaration_list(
                context,
                &mut cssparser::Parser::new(
                    "margin:var(--m);margin-right:2px;all:initial !important",
                ),
                &[],
            );
            assert!(authored.cssom_declaration(&id).is_none());
            assert!(authored.cssom_shorthand_value(shorthand).is_none());
            let block = parse("margin: var(--offset, 2px)");
            let pending = block.cssom_declaration(&id).unwrap();
            assert_eq!(pending.name(), "margin");
            assert!(
                pending
                    .visit_specified_items(&mut |item| {
                        assert!(matches!(item.reify(), Some(TypedValue::Unparsed(_))));
                        ControlFlow::Break(())
                    })
                    .is_break()
            );
            for text in [
                "margin: var(--offset); margin-top: 2px",
                "margin: var(--offset); margin-right: var(--offset)",
                "margin: var(--offset); margin-top: 2px !important",
            ] {
                assert!(parse(text).cssom_declaration(&id).is_none());
            }
        });
    }

    #[cfg(feature = "moli")]
    #[test]
    fn typed_declarations_keep_authored_order_and_list_metadata() {
        use crate::properties::{LonghandId, PropertyId};
        use crate::typed_om::TypedValue;
        use std::ops::ControlFlow;
        assert!(LonghandId::TransitionDuration.is_typed_om_list());
        assert!(!LonghandId::TransitionProperty.is_typed_om_list());
        assert!(!LonghandId::Width.is_typed_om_list());
        with_detached_style_context(|context| {
            let block = crate::properties::parse_cssom_declaration_list(
                context,
                &mut cssparser::Parser::new("--x: red; all: initial; transition-duration: 1s, 2s"),
            );
            let names = (0..block.cssom_len())
                .map(|i| {
                    let decl = block.cssom_declaration_at(i).unwrap();
                    let name = decl.name();
                    let id = PropertyId::parse_enabled_for_all_content(&name).unwrap();
                    let by_id = block.cssom_declaration(&id).unwrap();
                    assert_eq!(by_id.name(), name);
                    let mut values = vec![];
                    let _ = by_id.visit_specified_items(&mut |item| {
                        values.push(item.reify().unwrap());
                        ControlFlow::Continue(())
                    });
                    match &*name {
                        "--x" => assert!(matches!(&values[..], [TypedValue::Unparsed(_)])),
                        "all" => assert!(
                            matches!(&values[..], [TypedValue::Keyword(k)] if k.0 == "initial")
                        ),
                        _ => assert_eq!(values.len(), 2),
                    }
                    name
                })
                .collect::<Vec<_>>();
            assert_eq!(names, ["--x", "all", "transition-duration"]);
        });
    }

    #[test]
    fn specified_items_keep_list_boundaries_and_support_early_exit() {
        use crate::typed_om::{NumericValue, TypedValue};
        use std::ops::ControlFlow;
        with_detached_style_context(|context| {
            let parse =
                |name, value| ParsedCssomProperty::parse(name, value, false, context).unwrap();
            let layers = parse("background-size", "25% auto, 2px 3px, contain");
            let mut count = 0;
            let status = layers.visit_specified_items(&mut |item| {
                count += 1;
                match count {
                    1 => assert!(matches!(
                        item.reify(),
                        Some(TypedValue::Numeric(NumericValue::Unit(_)))
                    )),
                    2 => {
                        assert!(item.reify().is_none());
                        assert_eq!(item.css_text(), "2px 3px");
                        return ControlFlow::Break(());
                    },
                    _ => unreachable!(),
                }
                ControlFlow::Continue(())
            });
            assert!(status.is_break());
            assert_eq!(count, 2);
            let shorthand = parse("margin", "1px");
            assert!(
                shorthand
                    .visit_specified_items(&mut |_| unreachable!())
                    .is_continue()
            );
            let all = parse("all", "inherit");
            assert!(
                all.visit_specified_items(&mut |item| {
                    assert!(
                        matches!(item.reify(), Some(TypedValue::Keyword(k)) if k.0 == "inherit")
                    );
                    ControlFlow::Break(())
                })
                .is_break()
            );
        });
    }

    #[test]
    fn parsed_values_match_declaration_block_serialization() {
        with_detached_style_context(|context| {
            for (name, value) in [
                ("width", "var(--width, 2px)"),
                ("padding", "1px 2px 3px 4px"),
                ("margin", "var(--margin, 1px 2px)"),
                ("border", "1px solid red"),
                ("background", "red url(./image.png) no-repeat"),
                ("-webkit-border-radius", "1px 2px / 3px 4px"),
                ("-webkit-background-clip", "border-box"),
                ("--Token", "var(--Other) /* preserved */"),
                ("--empty", " "),
            ] {
                for important in [false, true] {
                    let parsed = ParsedCssomProperty::parse(name, value, important, context)
                        .unwrap_or_else(|| panic!("failed to parse {name}: {value}"));
                    let property = parsed.property().clone();
                    let actual = parsed.value();
                    let mut block = PropertyDeclarationBlock::new();
                    parsed.append_to_declaration_list(&mut block);
                    let expected = property_value_by_id(&block, &property);
                    assert_eq!(
                        actual.as_deref(),
                        Some(expected.as_str()),
                        "{name}: {value}"
                    );
                }
            }
        });
    }

    #[cfg(feature = "moli")]
    #[test]
    fn text_indent_requires_a_length_or_percentage_and_unique_flags() {
        let mut block = parse_declaration_block("text-indent: each-line -15% HANGING");
        let expected = Some("-15% hanging each-line");
        assert_eq!(block.property_value("text-indent").as_deref(), expected);

        for invalid in [
            "hanging each-line",
            "hanging 1em hanging",
            "2px each-line each-line",
            "1em hanging 2em",
        ] {
            assert_eq!(
                block.set_property("text-indent", invalid, false),
                CssSetResult::ParseError,
                "{invalid}"
            );
            assert_eq!(block.property_value("text-indent").as_deref(), expected);
        }
    }

    #[cfg(feature = "moli")]
    #[test]
    fn break_longhands_keep_modern_values_out_of_legacy_shorthands() {
        let mut block = parse_declaration_block(
            "break-before: recto; break-after: column; break-inside: avoid-region",
        );
        for (suffix, value) in [
            ("before", "recto"),
            ("after", "column"),
            ("inside", "avoid-region"),
        ] {
            let property = format!("break-{suffix}");
            let legacy = format!("page-{property}");
            assert_eq!(block.property_value(&property).as_deref(), Some(value));
            assert_eq!(block.property_value(&legacy).as_deref(), Some(""));
            assert_eq!(
                block.set_property(&legacy, value, false),
                CssSetResult::ParseError
            );
        }
        assert_eq!(
            block.set_property("break-inside", "region", false),
            CssSetResult::ParseError
        );
        block.set_property("page-break-after", "always", false);
        assert_eq!(block.property_value("break-after").as_deref(), Some("page"));
    }

    #[cfg(feature = "moli")]
    #[test]
    fn filter_lists_preserve_url_references_and_reject_invalid_items() {
        let mut block =
            parse_declaration_block("filter: url(#first) blur(4px) url(filters.svg#last)");
        let expected = r##"url("#first") blur(4px) url("filters.svg#last")"##;
        assert_eq!(block.property_value("filter").as_deref(), Some(expected));
        for invalid in ["url(bad url)", "url(#first) none", "blur(4px), url(#last)"] {
            assert_eq!(
                block.set_property("filter", invalid, false),
                CssSetResult::ParseError
            );
            assert_eq!(block.property_value("filter").as_deref(), Some(expected));
        }
    }

    #[test]
    fn declared_values_preserve_cssom_spelling() {
        let block = parse_declaration_block(
            "transition-timing-function: step-start, steps(1, start), step-end, steps(3, jump-end); background: red; overflow: overlay; transform-origin: 20px 30px 0px; text-decoration-line: spelling-error;",
        );

        for (property, value) in [
            (
                "transition-timing-function",
                "steps(1, start), steps(1, start), steps(1), steps(3)",
            ),
            ("overflow", "overlay"),
            ("overflow-x", "overlay"),
            ("overflow-y", "overlay"),
            ("transform-origin", "20px 30px 0px"),
            ("text-decoration-line", "spelling-error"),
        ] {
            assert_eq!(
                block.property_value(property).as_deref(),
                Some(value),
                "{property}"
            );
        }

        let mut block = block;
        block.set_property("transform-origin", "20px 30px", false);
        block.set_property("overflow-x", "auto", false);
        block.set_property("text-decoration-line", "grammar-error", false);
        assert_eq!(
            block.property_value("transform-origin").as_deref(),
            Some("20px 30px")
        );
        assert_eq!(
            block.property_value("overflow").as_deref(),
            Some("auto overlay")
        );
        assert_eq!(
            block.property_value("text-decoration-line").as_deref(),
            Some("grammar-error")
        );
        assert_eq!(
            block.set_property("text-decoration-line", "underline spelling-error", false),
            CssSetResult::ParseError
        );
    }

    #[test]
    fn grid_auto_flow_serializes_repeated_template_tracks() {
        static_prefs::set_pref!("layout.grid.enabled", true);
        for value in [
            "repeat(3, 80px) / auto-flow",
            "repeat(auto-fit, 40px) / auto-flow dense 2em",
            "auto-flow dense / repeat(2, 1fr)",
            "auto-flow 10px / repeat(auto-fill, 2em)",
        ] {
            let block = parse_declaration_block(&format!("grid: {value}"));
            assert_eq!(block.property_value("grid").as_deref(), Some(value));
            assert_eq!(block.css_text(), format!("grid: {value};"));
        }

        for css in [
            "grid: repeat(2, 1fr) / auto-flow; grid-template-columns: 2em",
            "grid: auto-flow dense / repeat(2, 1fr); grid-auto-columns: 2em",
            "grid: repeat(2, 1fr) / auto-flow; grid-template-areas: \"a\" \"b\"",
        ] {
            let block = parse_declaration_block(css);
            assert_eq!(block.property_value("grid").as_deref(), Some(""), "{css}");
        }
    }

    #[cfg(feature = "moli")]
    #[test]
    fn pending_shorthand_serializes_only_its_own_substitutions() {
        use crate::properties::{Importance, LonghandId, PropertyDeclarationId};

        let mut block = parse_declaration_block("margin: var(--gap) !important;");
        assert_eq!(
            block.property_value("margin").as_deref(),
            Some("var(--gap)")
        );
        assert_eq!(block.property_value("margin-left").as_deref(), Some(""));
        assert!(block.property_priority("margin-left"));

        let unrelated = parse_declaration_block("margin: var(--gap) !important;");
        let id = PropertyDeclarationId::Longhand(LonghandId::MarginLeft);
        let replacement = unrelated.block.get(id).unwrap().0.clone();
        block.block.push(replacement, Importance::Important);

        assert_eq!(block.property_value("margin").as_deref(), Some(""));
        assert!(block.property_priority("margin"));
        assert!(block.property_priority("margin-left"));
    }

    #[cfg(feature = "moli")]
    #[test]
    fn compact_all_omits_redundant_keywords_but_preserves_pending_longhands() {
        // The author declaration parser orders important declarations last.
        for (priority, expected) in [
            ("", "--a: a; all: inherit; --b: b; direction: rtl;"),
            (
                " !important",
                "--a: a; --b: b; direction: rtl; all: inherit !important;",
            ),
        ] {
            let block = parse_declaration_block(&format!(
                "--a: a; all: inherit{priority}; --b: b; height: inherit{priority}; direction: rtl;"
            ));
            assert_eq!(block.css_text(), expected);
            assert_eq!(block.property_value("height").as_deref(), Some("inherit"));
            assert_eq!(block.property_priority("height"), !priority.is_empty());
        }
        let pending = parse_declaration_block("all: var(--x); height: var(--x);");
        assert_eq!(pending.css_text(), "all: var(--x); height: var(--x);");
    }

    #[cfg(feature = "moli")]
    #[test]
    fn literal_generic_family_names_keep_their_quotes() {
        for family in [
            "math",
            "MATH",
            "ui-serif",
            "ui-sans-serif",
            "ui-monospace",
            "ui-rounded",
        ] {
            let value = format!("\"{family}\"");
            let block = parse_declaration_block(&format!("font-family: {value};"));
            assert_eq!(
                block.property_value("font-family").as_deref(),
                Some(value.as_str())
            );
        }
    }

    #[cfg(feature = "moli")]
    #[test]
    fn compact_all_preserves_an_overriding_shorthand_with_the_same_tokens() {
        for priority in ["", " !important"] {
            let mut block =
                parse_declaration_block(&format!("all: var(--x); margin: var(--x){priority};"));
            let check = |block: &CssDeclarationBlock| {
                assert_eq!(block.property_value("all").as_deref(), Some(""));
                assert_eq!(block.property_value("color").as_deref(), Some("var(--x)"));
                assert_eq!(block.property_value("margin").as_deref(), Some("var(--x)"));
                assert_eq!(block.property_value("margin-left").as_deref(), Some(""));
                assert_eq!(block.property_priority("margin-left"), !priority.is_empty());
                assert!(
                    block
                        .css_text()
                        .contains(&format!("margin: var(--x){priority};"))
                );
            };
            check(&block);
            block.set_property("--unrelated", "1", false);
            check(&block);
            check(&parse_declaration_block(&block.css_text()));
        }
    }

    #[cfg(feature = "moli")]
    #[test]
    fn authored_all_orders_declarations_based_on_the_parsed_entry_count() {
        for source in [
            "color: red !important; color: blue; all: initial;",
            "color: red !important; all: initial; all: initial;",
        ] {
            let block = parse_declaration_block(source);
            assert_eq!(block.property_value("color").as_deref(), Some("red"));
            assert!(block.property_priority("color"));
            let text = block.css_text();
            assert!(text.contains("color: red !important;"));
            let reparsed = parse_declaration_block(&text);
            assert_eq!(reparsed.property_value("color").as_deref(), Some("red"));
            assert!(reparsed.property_priority("color"));
        }
    }

    #[cfg(feature = "moli")]
    #[test]
    fn author_declarations_reject_internal_property_spellings() {
        let mut block = parse_declaration_block(
            "-moz-box-sizing: border-box !important; box-sizing: content-box;",
        );
        assert_eq!(block.css_text(), "box-sizing: content-box;");
        assert_eq!(block.property_value("-moz-box-sizing"), None);
        assert!(!block.property_priority("-moz-box-sizing"));
        assert!(!block.remove_property("-moz-box-sizing").changed);
        assert_eq!(
            block.set_property("-MoZ-Box-Sizing", "border-box", false),
            CssSetResult::ParseError
        );
        assert_eq!(block.css_text(), "box-sizing: content-box;");
    }

    #[cfg(feature = "moli")]
    #[test]
    fn shorthand_snapshots_distinguish_scalars_and_compound_values() {
        use super::StyleMapValue;
        use crate::properties::ShorthandId;
        use crate::typed_om::TypedValue;

        static_prefs::set_pref!("layout.unimplemented", true);
        let block = parse_declaration_block(
            "margin: initial; vertical-align: calc(0% + 0%); padding-inline: 1px 2px;",
        );
        assert!(matches!(
            block.block.shorthand_style_value(ShorthandId::Margin),
            Some(StyleMapValue::Typed(TypedValue::Keyword(_)))
        ));
        assert!(matches!(
            block
                .block
                .shorthand_style_value(ShorthandId::VerticalAlign),
            Some(StyleMapValue::SpecifiedCalculation(_))
        ));
        assert!(matches!(
            block
                .block
                .shorthand_style_value(ShorthandId::PaddingInline),
            Some(StyleMapValue::Opaque(_))
        ));
    }

    #[cfg(feature = "moli")]
    #[test]
    fn system_font_shorthand_survives_unrelated_writes() {
        static_prefs::set_pref!("layout.unimplemented", true);
        static_prefs::set_pref!("layout.variable_fonts.enabled", true);
        let mut block = parse_declaration_block("font: small-caption !important; color: red;");
        assert_eq!(
            block.property_value("font").as_deref(),
            Some("small-caption")
        );
        for longhand in [
            "font-style",
            "font-size",
            "line-height",
            "font-kerning",
            "font-optical-sizing",
            "font-size-adjust",
        ] {
            assert_eq!(
                block.property_value(longhand).as_deref(),
                Some(""),
                "{longhand}"
            );
            assert!(block.property_priority(longhand));
        }
        assert_eq!(block.property_value("font-variant").as_deref(), Some(""));
        let Some(super::StyleMapValue::Opaque(variant)) = block
            .block
            .shorthand_style_value(crate::properties::ShorthandId::FontVariant)
        else {
            panic!("missing system font variant reset");
        };
        assert_eq!(variant.css_text().as_deref(), Some("normal"));
        assert_ne!(
            block.set_property("color", "blue", false),
            CssSetResult::ParseError
        );
        assert!(block.css_text().contains("font: small-caption !important;"));
        assert_ne!(
            block.set_property("font-variant-numeric", "tabular-nums", true),
            CssSetResult::ParseError
        );
        assert_eq!(
            block.property_value("font-variant").as_deref(),
            Some("tabular-nums")
        );
        assert_ne!(
            block.set_property("font-family", "serif", false),
            CssSetResult::ParseError
        );
        assert_eq!(block.property_value("font").as_deref(), Some(""));
        assert_eq!(
            block.property_value("font-family").as_deref(),
            Some("serif")
        );
        assert!(block.remove_property("font-size").changed);
        assert!(block.remove_property("font").changed);
        assert_eq!(block.css_text(), "color: blue;");
    }

    #[cfg(feature = "moli")]
    #[test]
    fn compact_all_preserves_explicit_entries_and_expands_for_the_cascade() {
        use crate::properties::{CSSWideKeyword, LonghandId, PropertyDeclarationId};

        let mut block = parse_declaration_block(
            "margin-left: 1px; direction: rtl; all: initial !important; color: red !important;",
        );
        assert_eq!(block.len(), 4);
        assert_eq!(block.item(0).as_deref(), Some("margin-left"));
        assert_eq!(block.item(1).as_deref(), Some("direction"));
        assert_eq!(block.item(2).as_deref(), Some("all"));
        assert_eq!(block.item(3).as_deref(), Some("color"));
        assert_eq!(block.property_value("all").as_deref(), Some(""));
        assert_eq!(block.property_value("color").as_deref(), Some("red"));
        assert_eq!(
            block.property_value("margin-left").as_deref(),
            Some("initial")
        );
        assert!(block.property_priority("all"));
        assert!(!block.property_priority("margin-left"));
        let id = PropertyDeclarationId::Longhand(LonghandId::MarginLeft);
        let (reset, priority) = block.block.get(id).unwrap();
        assert_eq!(reset.get_css_wide_keyword(), Some(CSSWideKeyword::Initial));
        assert!(priority.important());

        block.remove_property("color");
        assert_eq!(block.css_text(), "direction: rtl; all: initial !important;");
        assert_eq!(block.property_value("all").as_deref(), Some("initial"));
        assert!(block.remove_property("all").changed);
        assert_eq!(block.css_text(), "direction: rtl;");
        assert!(block.block.get(id).is_none());
    }

    #[cfg(feature = "moli")]
    #[test]
    fn legacy_mask_declarations_share_native_cssom_state() {
        static_prefs::set_pref!("layout.unimplemented", true);
        let mut block = parse_declaration_block("-webkit-mask-box-image: none !important;");
        assert_eq!(
            block.property_value("-webkit-mask-box-image").as_deref(),
            Some("")
        );
        assert_eq!(
            block
                .property_value("-webkit-mask-box-image-source")
                .as_deref(),
            Some("none")
        );
        assert_eq!(
            block
                .property_value("-webkit-mask-box-image-slice")
                .as_deref(),
            Some("initial")
        );
        assert!(block.property_priority("-webkit-mask-box-image"));
        assert_eq!(
            block.item(0).as_deref(),
            Some("-webkit-mask-box-image-source")
        );
        assert_ne!(
            block.set_property("border-image", "url(border.png)", false),
            CssSetResult::ParseError
        );
        assert!(block.remove_property("-webkit-mask-box-image").changed);
        assert!(
            block
                .css_text()
                .contains("border-image: url(\"border.png\");")
        );

        assert_ne!(
            block.set_property("-webkit-mask-composite", "source-over, xor", false),
            CssSetResult::ParseError
        );
        assert_eq!(
            block.property_value("mask-composite").as_deref(),
            Some("source-over, xor")
        );
        assert_eq!(
            block.set_property("mask-composite", "source-over", false),
            CssSetResult::ParseError
        );
        // The prefixed spelling also accepts the standard keywords.
        assert_eq!(
            block.set_property("-webkit-mask-composite", "add", false),
            CssSetResult::ModifiedExisting
        );
        assert_eq!(block.property_value("mask-composite").as_deref(), Some("add"));
    }

    #[cfg(feature = "moli")]
    #[test]
    fn mask_position_axes_use_the_public_names_in_all_operations() {
        static_prefs::set_pref!("layout.unimplemented", true);
        let mut block = parse_declaration_block(
            "mask-position-x: 9px; -webkit-mask-position-x: 2px !important; --token: mask-position-x;",
        );
        assert_eq!(block.len(), 2);
        assert_eq!(block.item(0).as_deref(), Some("-webkit-mask-position-x"));
        assert_eq!(
            block.property_value("-webkit-mask-position-x").as_deref(),
            Some("2px")
        );
        assert_eq!(block.property_value("mask-position-x"), None);
        assert!(block.property_priority("-webkit-mask-position-x"));
        assert_eq!(
            block.css_text(),
            "-webkit-mask-position-x: 2px !important; --token: mask-position-x;"
        );
        assert_eq!(
            block.set_property("mask-position-x", "4px", false),
            CssSetResult::ParseError
        );
        assert!(!block.remove_property("mask-position-x").changed);
        assert!(block.remove_property("-webkit-mask-position-x").changed);
        assert_eq!(block.css_text(), "--token: mask-position-x;");
    }

    #[test]
    fn parsed_all_serializes_its_compact_value() {
        with_detached_style_context(|context| {
            // Expanding all into a block and reading it back runs two passes
            // over enabled longhands. Other unit tests can enable preferences
            // between those passes. Its own specified value is independent of
            // which longhands are currently enabled.
            for (value, unresolved) in [("inherit", false), ("var(--shared, revert-layer)", true)] {
                for priority in [false, true] {
                    let parsed =
                        ParsedCssomProperty::parse("all", value, priority, context).unwrap();
                    assert_eq!(parsed.value().as_deref(), Some(value));
                    assert_eq!(parsed.has_unresolved_value(), unresolved);
                    assert_eq!(
                        parsed.entries().unwrap(),
                        [CssDeclarationEntry {
                            name: "all".to_owned(),
                            value: value.to_owned(),
                            priority,
                        }],
                    );
                }
            }
        });
    }

    #[cfg(feature = "moli")]
    #[test]
    fn native_declarations_replace_only_the_corresponding_cssom_input() {
        use super::TypedInput;
        use crate::properties::{LonghandId, SourcePropertyDeclarationUpdate};

        with_detached_style_context(|context| {
            let mut block = PropertyDeclarationBlock::new();
            let apply = |block: &mut PropertyDeclarationBlock, mut input: ParsedCssomProperty| {
                let mut updates = SourcePropertyDeclarationUpdate::default();
                assert!(input.prepare_cssom_update(block, &mut updates));
                input.apply_update(block, &mut updates);
            };
            for name in ["width", "height"] {
                let input = TypedInput::Unit {
                    value: 1.000000001,
                    unit: "px".into(),
                };
                apply(
                    &mut block,
                    ParsedCssomProperty::from_typed(name, &[input], false, None, context).unwrap(),
                );
            }
            for (name, value) in [("width", "1px"), ("--Token", "25%")] {
                let mut parsed = ParsedCssomProperty::parse(name, value, true, context).unwrap();
                let declaration = parsed.declarations.declarations.pop().unwrap();
                let native = ParsedCssomProperty::from_declaration(declaration);
                assert_eq!(native.affected_names(), [name]);
                let id = native.property().clone();
                apply(&mut block, native);
                assert_eq!(property_value_by_id(&block, &id), value);
                assert!(!block.property_priority(&id).important());
            }
            assert!(block.specified_items(LonghandId::Width).is_empty());
            assert_eq!(block.specified_items(LonghandId::Height).len(), 1);
        });
    }

    #[test]
    fn parsed_property_names_use_the_resolved_property_and_preserve_custom_case() {
        with_detached_style_context(|context| {
            for (name, value, expected) in [
                ("-webkit-background-clip", "border-box", "background-clip"),
                (
                    "font-stretch",
                    "condensed",
                    if cfg!(feature = "moli") {
                        "font-width"
                    } else {
                        "font-stretch"
                    },
                ),
                #[cfg(feature = "moli")]
                ("font-width", "expanded", "font-width"),
                ("--Token", "value", "--Token"),
            ] {
                let parsed = ParsedCssomProperty::parse(name, value, false, context).unwrap();
                assert_eq!(parsed.affected_names(), [expected]);
                assert!(parsed.contains_entry_name(expected));
                assert!(!parsed.contains_entry_name(&expected.to_ascii_uppercase()));
            }
        });
    }

    #[test]
    fn pending_substitutions_keep_their_native_grammar_and_adopt_the_cascade_base() {
        use crate::properties::{Importance, PropertyDeclaration};
        use crate::stylesheets::UrlExtraData;

        static_prefs::set_pref!("layout.unimplemented", true);

        let mut source = parse_declaration_block(
            "background: var(--paint) !important; -webkit-mask-composite: var(--operator);",
        );
        source.set_property("background-color", "blue", false);
        let original = source.clone();
        let mut reparsed = parse_declaration_block(&source.style_resolution_text()).into_inner();
        let base =
            UrlExtraData::from(url::Url::parse("https://example.org/styles/main.css").unwrap());
        source.restore_pending_substitutions(&mut reparsed, &base);
        let restored = CssDeclarationBlock::new(reparsed);
        assert_eq!(
            restored.property_value("background-color").as_deref(),
            Some("blue")
        );
        assert!(!restored.property_priority("background-color"));
        assert!(restored.property_priority("background-image"));
        assert_eq!(
            restored.property_value("background-image").as_deref(),
            Some("")
        );
        assert_eq!(
            source, original,
            "cascade projection must not mutate CSSOM ownership"
        );
        let mut pending_count = 0;
        for (declaration, importance) in restored.block.declaration_importance_iter() {
            let PropertyDeclaration::WithVariables(value) = declaration else {
                continue;
            };
            pending_count += 1;
            assert_eq!(value.value.variable_value.url_data, base);
            let source_declaration = source.block.get(declaration.id()).unwrap();
            assert_eq!(importance, source_declaration.1);
            if declaration.id().name() != "mask-composite" {
                assert_eq!(importance, Importance::Important);
            }
        }
        assert_eq!(pending_count, 9);
        let ordinary = parse_declaration_block("background: var(--paint)");
        let mut important = parse_declaration_block("all: initial !important").into_inner();
        ordinary.restore_pending_substitutions(&mut important, &base);
        // CSSOM keeps compact all and the explicit shorthand separately.
        // Check the winning declaration after expansion for the cascade.
        let (image, priority) = important
            .declaration_importance_iter()
            .find(|(decl, _)| decl.id().name() == "background-image")
            .unwrap();
        assert_eq!(image.get_css_wide_keyword(), Some(crate::properties::CSSWideKeyword::Initial));
        assert_eq!(priority, Importance::Important);
        assert!(
            restored
                .style_resolution_text()
                .contains("-webkit-mask-composite: var(--operator)")
        );
    }

    fn set_projection_entries(
        block: &mut CssDeclarationBlock,
        name: &str,
        value: &str,
        priority: bool,
    ) -> Vec<CssDeclarationEntry> {
        let projection = block.set_property_with_projection(name, value, priority);
        assert_ne!(projection.set_result, CssSetResult::ParseError);
        projection.entries
    }

    #[test]
    fn overlay_keywords_are_distinct_from_internal_top_layer_values() {
        with_detached_style_context(|context| {
            for (value, expected) in [
                ("AUTO", Some("auto")),
                ("none", Some("none")),
                ("top", None),
                ("auto none", None),
            ] {
                let parsed = ParsedCssomProperty::parse("overlay", value, false, context);
                assert_eq!(
                    parsed.and_then(|v| v.value()).as_deref(),
                    expected,
                    "{value}"
                );
            }
        });
    }

    #[test]
    fn declaration_block_accepts_pointer_events_keywords() {
        for keyword in [
            "auto",
            "none",
            "visiblePainted",
            "visibleFill",
            "visibleStroke",
            "visible",
            "painted",
            "fill",
            "stroke",
            "all",
        ] {
            let block = parse_declaration_block(&format!("pointer-events: {keyword}"));
            assert_eq!(
                block.property_value("pointer-events"),
                Some(keyword.to_ascii_lowercase()),
                "{keyword}"
            );
        }
    }

    #[test]
    fn webkit_gradient_keeps_deferred_numeric_stop_offsets() {
        let mut block = CssDeclarationBlock::default();
        for offset in [
            "calc(0.5 + 0.001 * sign(1em - 1px))",
            "calc(50% + 0.001% * sign(1em - 1px))",
        ] {
            let image = format!(
                "-webkit-gradient(linear, left top, left bottom, color-stop({offset}, blue))"
            );
            assert_ne!(
                block.set_property("background-image", &image, false),
                CssSetResult::ParseError,
                "{offset}"
            );
            let value = block.property_value("background-image").unwrap();
            assert!(value.contains("sign("), "{value}");
            assert!(value.contains('%'), "{value}");
        }
        for offset in ["calc(2px)", "calc(bad)", "calc(1% + 2em)"] {
            let image = format!(
                "-webkit-gradient(linear, left top, left bottom, color-stop({offset}, blue))"
            );
            assert_eq!(
                block.set_property("background-image", &image, false),
                CssSetResult::ParseError,
                "{offset}"
            );
        }
    }

    #[test]
    fn subtraction_keeps_unresolved_comparisons_as_single_operands() {
        use crate::typed_om::{MathValue, NumericValue, TypedValue};
        use std::ops::ControlFlow;

        let block = parse_declaration_block("width: calc(9px - min(3px, 2px));");
        assert_eq!(block.property_value("width").as_deref(), Some("calc(7px)"));

        with_detached_style_context(|context| {
            for (operator, inner) in [("min", "max"), ("max", "min")] {
                let css = format!("calc(1px - {operator}(0px, 2 * {inner}(1em, 1px)))");
                let parsed = ParsedCssomProperty::parse("width", &css, false, context).unwrap();
                let mut value = None;
                let _ = parsed.visit_specified_items(&mut |item| {
                    value = item.reify();
                    ControlFlow::Break(())
                });
                let Some(TypedValue::Numeric(NumericValue::Math(MathValue::Sum(sum)))) = value
                else {
                    panic!("expected a sum for {css}");
                };
                let NumericValue::Math(MathValue::Negate(negation)) = &sum.values[1] else {
                    panic!("expected subtraction for {css}");
                };
                assert!(matches!(
                    (operator, &*negation.value),
                    ("min", NumericValue::Math(MathValue::Min(_)))
                        | ("max", NumericValue::Math(MathValue::Max(_)))
                ));
            }
        });
    }

    #[test]
    fn serialize_unresolved_math_functions_at_the_calculation_root() {
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);
        for (property, value) in [
            ("orphans", "pow(2, sign(1em - 18px))"),
            ("opacity", "pow(2, sqrt(sibling-index()))"),
            ("opacity", "sqrt(sibling-index())"),
            ("opacity", "log(sibling-index(), 2)"),
            ("opacity", "exp(sibling-index())"),
            ("opacity", "sin(sibling-index())"),
            ("opacity", "cos(sibling-index())"),
            ("opacity", "tan(sibling-index())"),
            ("rotate", "asin(sibling-index())"),
            ("rotate", "acos(sibling-index())"),
            ("rotate", "atan(sibling-index())"),
            ("rotate", "atan2(1em, 2px)"),
        ] {
            let wrapped = format!("calc({value})");
            for input in [value, &wrapped] {
                let block = parse_declaration_block(&format!("{property}: {input};"));
                assert_eq!(
                    block.property_value(property).as_deref(),
                    Some(wrapped.as_str()),
                    "{property}: {input}"
                );
            }
        }

        for (value, expected) in [
            ("pow(2, 3)", "calc(8)"),
            (
                "min(1, pow(2, sibling-index()))",
                "min(1, pow(2, sibling-index()))",
            ),
            ("hypot(1, sibling-index())", "hypot(1, sibling-index())"),
        ] {
            let block = parse_declaration_block(&format!("opacity: {value};"));
            assert_eq!(block.property_value("opacity").as_deref(), Some(expected));
        }
    }

    #[test]
    fn trig_math_preserves_percentage_type_instead_of_accepting_number_arguments() {
        for value in [
            "calc(1px * pow(tan(atan2(50%, 1px)), 1))",
            "calc(1px * sqrt(tan(atan2(50%, 1px))))",
            "calc(1px * exp(tan(atan2(50%, 1px))))",
        ] {
            let mut block = CssDeclarationBlock::default();
            assert_eq!(
                block.set_property("width", value, false),
                CssSetResult::ParseError,
                "{value}"
            );
        }
        for value in [
            "calc(1px * pow(tan(atan2(1px, 1px)), 1))",
            "calc(1px * sqrt(tan(atan2(1px, 1px))))",
            "calc(1px * sin(45deg))",
            "calc(1px * sign(50%))",
        ] {
            let mut block = CssDeclarationBlock::default();
            assert_ne!(
                block.set_property("width", value, false),
                CssSetResult::ParseError,
                "{value}"
            );
        }
    }

    #[test]
    fn block_step_preserves_its_components_and_omits_defaults() {
        let mut block =
            parse_declaration_block("block-step: down start 2em padding-box !important");
        for (name, value) in [
            ("block-step", "2em padding-box start down"),
            ("block-step-size", "2em"),
            ("block-step-insert", "padding-box"),
            ("block-step-align", "start"),
            ("block-step-round", "down"),
        ] {
            assert_eq!(block.property_value(name).as_deref(), Some(value), "{name}");
            assert!(block.property_priority(name), "{name}");
        }
        for invalid in [
            "auto end",
            "0 none",
            "2em 3em",
            "content-box margin-box",
            "down up",
            "10%",
        ] {
            assert_eq!(
                block.set_property("block-step", invalid, false),
                CssSetResult::ParseError,
                "{invalid}"
            );
        }
        assert_eq!(
            block.property_value("block-step").as_deref(),
            Some("2em padding-box start down")
        );

        for (source, expected) in [
            ("0", "0px"),
            ("nearest none", "nearest"),
            ("up none margin-box auto", "none"),
            ("end content-box", "content-box end"),
        ] {
            block.set_property("block-step", source, false);
            assert_eq!(
                block.property_value("block-step").as_deref(),
                Some(expected)
            );
            assert!(!block.property_priority("block-step"));
        }
    }

    #[test]
    fn declaration_block_uses_stylo_parser_and_cssom_serialization() {
        let block = parse_declaration_block(
            "width: 0; color: invalid; margin: 1px 2px; --token: a b; color: red !important;",
        );

        assert_eq!(block.item(0).as_deref(), Some("width"));
        assert_eq!(block.item(1).as_deref(), Some("margin-top"));
        assert_eq!(block.item(99), None);
        assert_eq!(block.property_value("width").as_deref(), Some("0px"));
        assert_eq!(block.property_value("margin").as_deref(), Some("1px 2px"));
        assert_eq!(block.property_value("--token").as_deref(), Some("a b"));
        assert_eq!(block.property_value("color").as_deref(), Some("red"));
        assert!(block.property_priority("color"));
        assert_eq!(
            block.css_text(),
            "width: 0px; margin: 1px 2px; --token: a b; color: red !important;"
        );
    }

    #[test]
    fn opacity_cssom_serialization_preserves_calc_percentage_type() {
        let mut block = CssDeclarationBlock::default();
        for (value, expected) in [
            ("50%", "0.5"),
            ("calc(-50% - 50%)", "calc(-100%)"),
            ("calc(25% * 2)", "calc(50%)"),
            ("clamp(50%, 80%, 70%)", "calc(70%)"),
            ("calc(-0.5 - 0.5)", "calc(-1)"),
        ] {
            let entries = set_projection_entries(&mut block, "opacity", value, false);
            assert_eq!(entries.len(), 1, "{value}");
            assert_eq!(entries[0].value, expected, "{value}");
            assert_eq!(
                block.property_value("opacity").as_deref(),
                Some(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn declaration_block_item_and_entries_expose_custom_property_cssom_names() {
        let block = parse_declaration_block(r"--a\;b: value; --\\: other;");
        let entries = block.entries();

        assert_eq!(block.item(0).as_deref(), Some("--a;b"));
        assert_eq!(block.item(1).as_deref(), Some(r"--\"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "--a;b");
        assert_eq!(entries[0].value, "value");
        assert_eq!(entries[1].name, r"--\");
        assert_eq!(entries[1].value, "other");
        assert_eq!(block.property_value("--a;b").as_deref(), Some("value"));
        assert_eq!(block.property_value(r"--\").as_deref(), Some("other"));
        assert_eq!(block.css_text(), r"--a\;b: value; --\\: other;");
    }

    #[test]
    fn declaration_block_entries_are_expanded_pdb_declarations() {
        let block = parse_declaration_block("padding: 1px 2px; background-color: transparent;");
        let entries = block.entries();

        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].name, "padding-top");
        assert_eq!(entries[0].value, "1px");
        assert_eq!(entries[1].name, "padding-right");
        assert_eq!(entries[1].value, "2px");
        assert_eq!(entries[4].name, "background-color");
        assert_eq!(entries[4].value, "transparent");
    }

    #[test]
    fn columns_preserve_width_count_and_reset_height_and_wrap() {
        use crate::properties::{LonghandId, longhands::column_height};
        static_prefs::set_pref!("layout.columns.enabled", true);
        assert!(column_height::get_initial_value().is_auto());
        assert!(!LonghandId::ColumnHeight.inherited());
        assert!(LonghandId::ColumnHeight.is_animatable());
        assert!(LonghandId::ColumnWrap.is_discrete_animatable());

        for (input, expected) in [
            ("auto auto", "auto"),
            ("auto 3", "3"),
            ("0 1", "0px 1"),
            ("2 10px", "10px 2"),
            ("10px auto / auto", "10px"),
            ("auto / 0", "auto / 0px"),
            ("2 / 5em", "2 / 5em"),
            ("2 10px / 100px", "10px 2 / 100px"),
        ] {
            let block = parse_declaration_block(&format!("columns: {input}"));
            assert_eq!(block.property_value("columns").as_deref(), Some(expected));
        }
        let mut block = parse_declaration_block("columns: 2 / 12px; column-wrap: wrap");
        assert_eq!(
            block.property_value("column-height").as_deref(),
            Some("12px")
        );
        assert_eq!(block.property_value("columns").as_deref(), Some(""));
        for invalid in [
            "/ 1px",
            "2 /",
            "2 / 1",
            "2 / 5%",
            "2 / -1px",
            "2 / auto nowrap",
        ] {
            assert_eq!(
                block.set_property("columns", invalid, false),
                CssSetResult::ParseError
            );
        }
        assert_eq!(block.property_value("column-wrap").as_deref(), Some("wrap"));
        assert_eq!(
            block.property_value("column-height").as_deref(),
            Some("12px")
        );
        block.set_property("columns", "2", false);
        for property in ["column-height", "column-wrap"] {
            assert_eq!(block.property_value(property).as_deref(), Some("auto"));
        }
        assert_eq!(block.property_value("columns").as_deref(), Some("2"));
    }

    #[test]
    fn declaration_block_exposes_moli_cssom_compat_properties() {
        static_prefs::set_pref!("layout.columns.enabled", true);
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);
        let block = parse_declaration_block(
            "column-rule-width: 0; column-width: 0; scroll-margin-top: 0; \
             scroll-padding-bottom: 0; scroll-snap-align: start start; \
             scrollbar-color: auto; scrollbar-width: thin; shape-margin: 0; \
             appearance: auto; user-select: none; print-color-adjust: economy; \
             color-adjust: exact; forced-color-adjust: preserve-parent-color; \
             color-scheme: dark only; orphans: 2; widows: 3; \
             page-break-after: always; page-break-before: avoid; \
             page-break-inside: avoid; alignment-baseline: alphabetic; \
             background-attachment: local; background-clip: text; baseline-source: first; \
             bookmark-level: 1; bookmark-state: closed; border-collapse: collapse; \
             caption-side: bottom; clear: both; clip: rect(0px, 1px, 2px, 3px); \
             empty-cells: hide; link-parameters: param(--a, orange), param(--b); \
             list-style-position: inside; list-style-type: upper-alpha; \
             outline-style: auto; table-layout: fixed; \
             text-size-adjust: calc(10% * sibling-index()); text-transform: uppercase;",
        );

        assert_eq!(
            block.property_value("column-rule-width").as_deref(),
            Some("0px")
        );
        assert_eq!(block.property_value("column-width").as_deref(), Some("0px"));
        assert_eq!(
            block.property_value("scroll-margin-top").as_deref(),
            Some("0px")
        );
        assert_eq!(
            block.property_value("scroll-padding-bottom").as_deref(),
            Some("0px")
        );
        assert_eq!(
            block.property_value("scroll-snap-align").as_deref(),
            Some("start")
        );
        assert_eq!(
            block.property_value("scrollbar-color").as_deref(),
            Some("auto")
        );
        assert_eq!(
            block.property_value("scrollbar-width").as_deref(),
            Some("thin")
        );
        assert_eq!(block.property_value("shape-margin").as_deref(), Some("0px"));
        assert_eq!(block.property_value("appearance").as_deref(), Some("auto"));
        assert_eq!(block.property_value("user-select").as_deref(), Some("none"));
        assert_eq!(
            block.property_value("color-adjust").as_deref(),
            Some("exact")
        );
        assert_eq!(
            block.property_value("print-color-adjust").as_deref(),
            Some("exact")
        );
        assert_eq!(
            block.property_value("forced-color-adjust").as_deref(),
            Some("preserve-parent-color")
        );
        assert_eq!(
            block.property_value("color-scheme").as_deref(),
            Some("dark only")
        );
        assert_eq!(block.property_value("orphans").as_deref(), Some("2"));
        assert_eq!(block.property_value("widows").as_deref(), Some("3"));
        assert_eq!(
            block.property_value("page-break-after").as_deref(),
            Some("always")
        );
        assert_eq!(
            block.property_value("page-break-before").as_deref(),
            Some("avoid")
        );
        assert_eq!(
            block.property_value("page-break-inside").as_deref(),
            Some("avoid")
        );
        assert_eq!(
            block.property_value("alignment-baseline").as_deref(),
            Some("alphabetic")
        );
        assert_eq!(
            block.property_value("background-attachment").as_deref(),
            Some("local")
        );
        assert_eq!(
            block.property_value("background-clip").as_deref(),
            Some("text")
        );
        assert_eq!(
            block.property_value("baseline-source").as_deref(),
            Some("first")
        );
        assert_eq!(block.property_value("bookmark-level").as_deref(), Some("1"));
        assert_eq!(
            block.property_value("bookmark-state").as_deref(),
            Some("closed")
        );
        assert_eq!(
            block.property_value("border-collapse").as_deref(),
            Some("collapse")
        );
        assert_eq!(
            block.property_value("caption-side").as_deref(),
            Some("bottom")
        );
        assert_eq!(block.property_value("clear").as_deref(), Some("both"));
        assert_eq!(
            block.property_value("clip").as_deref(),
            Some("rect(0px, 1px, 2px, 3px)")
        );
        assert_eq!(block.property_value("empty-cells").as_deref(), Some("hide"));
        assert_eq!(
            block.property_value("link-parameters").as_deref(),
            Some("param(--a, orange), param(--b)")
        );
        assert_eq!(
            block.property_value("list-style-position").as_deref(),
            Some("inside")
        );
        assert_eq!(
            block.property_value("list-style-type").as_deref(),
            Some("upper-alpha")
        );
        assert_eq!(
            block.property_value("outline-style").as_deref(),
            Some("auto")
        );
        assert_eq!(
            block.property_value("table-layout").as_deref(),
            Some("fixed")
        );
        assert_eq!(
            block.property_value("text-size-adjust").as_deref(),
            Some("calc(10% * sibling-index())")
        );
        assert_eq!(
            block.property_value("text-transform").as_deref(),
            Some("uppercase")
        );
    }

    #[test]
    fn declaration_block_owns_computed_compat_longhands_in_stylo() {
        static_prefs::set_pref!("layout.columns.enabled", true);
        static_prefs::set_pref!("layout.css.scroll-driven-animations.enabled", true);
        static_prefs::set_pref!("layout.css.zoom.enabled", true);

        let block = parse_declaration_block(
            "animation-timeline: auto; animation-range-start: entry 10%; \
             animation-range-end: exit 20%; column-span: all; column-width: 12px; \
             font-variant-alternates: historical-forms; font-variant-emoji: emoji; \
             font-variant-position: super; zoom: 125%;",
        );

        for (property, expected) in [
            ("animation-timeline", "auto"),
            ("animation-range-start", "entry 10%"),
            ("animation-range-end", "exit 20%"),
            ("column-span", "all"),
            ("column-width", "12px"),
            ("font-variant-alternates", "historical-forms"),
            ("font-variant-emoji", "emoji"),
            ("font-variant-position", "super"),
            ("zoom", "125%"),
        ] {
            assert_eq!(
                block.property_value(property).as_deref(),
                Some(expected),
                "{property} should be parsed and serialized by Stylo",
            );
            assert!(block.property_is_declared(property));
        }

        let dynamic_zoom = parse_declaration_block("zoom: calc(sign(1em - 1px) * 2%);");
        assert_eq!(
            dynamic_zoom.property_value("zoom").as_deref(),
            Some("calc(2% * sign(1em - 1px))")
        );

        let variant = parse_declaration_block("font-variant: historical-forms emoji super;");
        assert_eq!(
            variant.property_value("font-variant-alternates").as_deref(),
            Some("historical-forms")
        );
        assert_eq!(
            variant.property_value("font-variant-emoji").as_deref(),
            Some("emoji")
        );
        assert_eq!(
            variant.property_value("font-variant-position").as_deref(),
            Some("super")
        );

        let reset = parse_declaration_block(
            "font-variant: historical-forms emoji super; font: italic 16px serif;",
        );
        for property in [
            "font-variant-alternates",
            "font-variant-emoji",
            "font-variant-position",
        ] {
            assert_eq!(reset.property_value(property).as_deref(), Some("normal"));
        }
    }

    #[test]
    fn declaration_block_handles_moli_cssom_compat_edge_values() {
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);

        let block = parse_declaration_block(
            "text-size-adjust: calc(10% + 5%); \
             link-parameters: param(--a, ); \
             bookmark-level: none;",
        );

        assert_eq!(
            block.property_value("text-size-adjust").as_deref(),
            Some("calc(15%)")
        );
        assert_eq!(
            block.property_value("link-parameters").as_deref(),
            Some("param(--a, )")
        );
        assert_eq!(
            block.property_value("bookmark-level").as_deref(),
            Some("none")
        );

        let block = parse_declaration_block(
            "text-size-adjust: calc(10% * sibling-index()); \
             link-parameters: param(--a);",
        );
        assert_eq!(
            block.property_value("text-size-adjust").as_deref(),
            Some("calc(10% * sibling-index())")
        );
        assert_eq!(
            block.property_value("link-parameters").as_deref(),
            Some("param(--a)")
        );

        let block = parse_declaration_block("link-parameters: param(--a");
        assert_eq!(
            block.property_value("link-parameters").as_deref(),
            Some("param(--a)")
        );
    }

    #[test]
    fn declaration_block_rejects_invalid_moli_cssom_compat_values() {
        let block = parse_declaration_block(
            "bookmark-level: 0; bookmark-state: none; \
             text-size-adjust: -100%; text-size-adjust: 10px; \
             link-parameters: param(-a); link-parameters: param(--a red); \
             link-parameters: param(--a, red) param(--b, blue);",
        );

        assert_eq!(block.property_value("bookmark-level").as_deref(), Some(""));
        assert_eq!(block.property_value("bookmark-state").as_deref(), Some(""));
        assert_eq!(
            block.property_value("text-size-adjust").as_deref(),
            Some("")
        );
        assert_eq!(block.property_value("link-parameters").as_deref(), Some(""));
        assert!(!block.property_is_declared("bookmark-level"));
        assert!(!block.property_is_declared("bookmark-state"));
        assert!(!block.property_is_declared("text-size-adjust"));
        assert!(!block.property_is_declared("link-parameters"));
    }

    #[test]
    fn declaration_block_set_property_updates_through_pdb() {
        static_prefs::set_pref!("layout.unimplemented", true);
        let mut block = parse_declaration_block("color: red !important; padding: 1px 2px;");

        let entries = set_projection_entries(&mut block, "color", "blue", false);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "color");
        assert_eq!(entries[0].value, "blue");
        assert_eq!(entries[0].priority, false);
        assert_eq!(block.property_value("color").as_deref(), Some("blue"));
        assert!(block.property_is_declared("color"));
        assert!(!block.property_priority("color"));

        let entries = set_projection_entries(&mut block, "margin", "0 2px", true);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["margin-top", "margin-right", "margin-bottom", "margin-left"]
        );
        assert_eq!(block.property_value("margin").as_deref(), Some("0px 2px"));
        assert!(block.property_is_declared("margin"));
        assert!(block.property_is_declared("margin-left"));
        assert!(block.property_priority("margin"));
        assert_eq!(
            block.css_text(),
            "padding: 1px 2px; color: blue; margin: 0px 2px !important;"
        );

        let entries = set_projection_entries(&mut block, "link-parameters", "param(--a", false);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "link-parameters");
        assert_eq!(entries[0].value, "param(--a)");
        assert_eq!(entries[0].priority, false);
        assert_eq!(
            block.property_value("link-parameters").as_deref(),
            Some("param(--a)")
        );
        assert!(!block.property_priority("link-parameters"));

        let mut longhand_block = parse_declaration_block("");
        for name in ["margin-top", "margin-right", "margin-bottom", "margin-left"] {
            set_projection_entries(&mut longhand_block, name, "0", true);
        }
        assert_eq!(
            longhand_block.property_value("margin").as_deref(),
            Some("0px")
        );
        assert!(longhand_block.property_priority("margin"));
        assert_eq!(longhand_block.css_text(), "margin: 0px !important;");

        let mut single_longhand_block = parse_declaration_block("");
        set_projection_entries(&mut single_longhand_block, "opacity", "0.5", true);
        assert_eq!(
            single_longhand_block.property_value("opacity").as_deref(),
            Some("0.5")
        );
        assert!(single_longhand_block.property_priority("opacity"));
        assert_eq!(single_longhand_block.css_text(), "opacity: 0.5 !important;");

        let mut all_block = parse_declaration_block("display: block; color: red;");
        let entries = set_projection_entries(&mut all_block, "all", "inherit", false);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "all");
        assert_eq!(entries[0].value, "inherit");
        assert_eq!(entries[0].priority, false);
        assert_eq!(all_block.css_text(), "all: inherit;");
    }

    #[test]
    fn declaration_block_animation_shorthand_uses_cssom_longhand_order() {
        static_prefs::set_pref!("layout.css.scroll-driven-animations.enabled", true);

        let mut block = parse_declaration_block("");
        let entries = set_projection_entries(
            &mut block,
            "animation",
            "fade 1s linear 2s 3 reverse both paused",
            false,
        );
        let expected = [
            "animation-duration",
            "animation-timing-function",
            "animation-delay",
            "animation-iteration-count",
            "animation-direction",
            "animation-fill-mode",
            "animation-play-state",
            "animation-name",
            "animation-timeline",
            "animation-range-start",
            "animation-range-end",
        ];
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(block.item(0).as_deref(), Some("animation-duration"));
        assert_eq!(block.item(7).as_deref(), Some("animation-name"));
        assert_eq!(block.item(10).as_deref(), Some("animation-range-end"));
        assert_eq!(
            block.property_value("animation").as_deref(),
            Some("1s linear 2s 3 reverse both paused fade")
        );
    }

    #[test]
    fn declaration_block_uses_stylo_easing_range_semantics() {
        static_prefs::set_pref!("layout.css.tree-counting-functions.enabled", true);

        for value in [
            "steps(calc(1), jump-none)",
            "steps(calc(-10), start)",
            "steps(calc(2 * sibling-index()), jump-none)",
            "cubic-bezier(calc(-2), calc(0.7 / 2), calc(1.5), calc(0))",
            "cubic-bezier(0, sibling-index(), 1, sign(2em - 20px))",
        ] {
            let mut block = parse_declaration_block("");
            let projection =
                block.set_property_with_projection("animation-timing-function", value, false);
            assert_ne!(
                projection.set_result,
                CssSetResult::ParseError,
                "valid easing value was rejected: {value}"
            );
            assert!(block.property_is_declared("animation-timing-function"));
        }

        let mut block = parse_declaration_block("");
        let projection = block.set_property_with_projection(
            "animation-timing-function",
            "steps(calc(0/0), jump-none)",
            false,
        );
        assert_eq!(projection.set_result, CssSetResult::ParseError);
        assert!(block.is_empty());

        let projection = block.set_property_with_projection(
            "animation-timing-function",
            "cubic-bezier(-0.1, 0.1, 0.5, 0.9)",
            false,
        );
        assert_eq!(projection.set_result, CssSetResult::ParseError);
        assert!(block.is_empty());
    }

    #[test]
    fn declaration_block_animation_longhands_keep_write_order() {
        let mut block = parse_declaration_block("");
        set_projection_entries(&mut block, "animation-name", "fade", false);
        set_projection_entries(&mut block, "animation-duration", "1s", false);
        assert_eq!(block.item(0).as_deref(), Some("animation-name"));
        assert_eq!(block.item(1).as_deref(), Some("animation-duration"));

        let mut block = parse_declaration_block("");
        set_projection_entries(&mut block, "animation-duration", "1s", false);
        set_projection_entries(&mut block, "animation-name", "fade", false);
        assert_eq!(block.item(0).as_deref(), Some("animation-duration"));
        assert_eq!(block.item(1).as_deref(), Some("animation-name"));
    }

    #[test]
    fn declaration_block_set_property_rejects_non_style_context_properties() {
        let mut block = CssDeclarationBlock::default();

        let projection = block.set_property_with_projection("size", "initial", false);
        assert_eq!(projection.set_result, CssSetResult::ParseError);
        assert!(projection.entries.is_empty());
        assert!(block.css_text().is_empty());

        let projection =
            block.set_property_with_projection("border-bottom-color", "inherit", false);
        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.entries[0].name, "border-bottom-color");
        assert_eq!(projection.entries[0].value, "inherit");
    }

    #[test]
    fn declaration_block_set_property_accepts_background_clip_text() {
        let mut block = CssDeclarationBlock::default();
        let projection = block.set_property_with_projection("background-clip", "text", false);

        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.entries[0].name, "background-clip");
        assert_eq!(projection.entries[0].value, "text");
        assert_eq!(projection.entries[0].name, "background-clip");
        assert_eq!(
            block.property_value("background-clip").as_deref(),
            Some("text")
        );
        assert_eq!(block.css_text(), "background-clip: text;");
    }

    #[test]
    fn moli_property_surface_matches_chromium_for_former_gecko_gates() {
        let chromium_supported = [
            "-webkit-line-clamp",
            "anchor-name",
            "anchor-scope",
            "clip-rule",
            "column-rule-color",
            "column-rule-style",
            "contain-intrinsic-block-size",
            "contain-intrinsic-height",
            "contain-intrinsic-inline-size",
            "contain-intrinsic-width",
            "content-visibility",
            "counter-set",
            "flood-color",
            "flood-opacity",
            "font-palette",
            "font-synthesis-small-caps",
            "font-synthesis-style",
            "lighting-color",
            "marker-end",
            "marker-mid",
            "marker-start",
            "offset-anchor",
            "offset-distance",
            "offset-position",
            "offset-rotate",
            "overflow-anchor",
            "page",
            "paint-order",
            "position-anchor",
            "position-try-order",
            "position-visibility",
            "resize",
            "scroll-snap-stop",
            "scroll-snap-type",
            "scrollbar-gutter",
            "shape-image-threshold",
            "shape-outside",
            "stop-color",
            "stop-opacity",
            "transform-box",
            "scroll-timeline-axis",
            "scroll-timeline-name",
            "view-timeline-axis",
            "view-timeline-inset",
            "view-timeline-name",
            "vector-effect",
            "hyphenate-character",
            "hyphenate-limit-chars",
            "ruby-position",
            "text-autospace",
            "text-box-edge",
            "text-box-trim",
            "initial-letter",
            "column-fill",
            "math-shift",
            "image-orientation",
            "text-anchor",
            "color-interpolation",
            "color-interpolation-filters",
            "shape-rendering",
            "hyphens",
            "ruby-align",
            "text-combine-upright",
            "text-wrap-style",
            "field-sizing",
            "dominant-baseline",
            "timeline-scope",
            "scroll-margin",
            "scroll-margin-block",
            "scroll-margin-inline",
            "scroll-padding",
            "scroll-padding-block",
            "scroll-padding-inline",
            "offset",
            "contain-intrinsic-size",
            "position-try",
            "marker",
            "scroll-timeline",
            "view-timeline",
            "column-rule",
            "font-synthesis",
            "text-box",
            "text-wrap",
        ];
        for name in chromium_supported {
            let mut block = CssDeclarationBlock::default();
            let projection = block.set_property_with_projection(name, "initial", false);
            assert_ne!(
                projection.set_result,
                CssSetResult::ParseError,
                "Chromium-supported property should be parsed for Moli: {name}"
            );
            assert!(
                !block.css_text().is_empty(),
                "Chromium-supported property should be retained: {name}"
            );
        }

        let chromium_unsupported = [
            "-moz-box-flex",
            "-moz-box-ordinal-group",
            "font-synthesis-position",
            "-moz-image-decoding",
            "masonry-auto-flow",
            "-moz-context-properties",
            "-moz-inert",
            "-moz-user-focus",
            "-moz-theme",
            "-moz-force-broken-image-icon",
            "-moz-subtree-hidden-only-visually",
            "-moz-window-input-region-margin",
            "-moz-window-opacity",
            "-moz-window-transform",
            "-moz-control-character-visibility",
            "-x-span",
            "-moz-float-edge",
            "-moz-top-layer",
            "-moz-orient",
            "-moz-osx-font-smoothing",
            "-moz-box-collapse",
            "-moz-text-size-adjust",
            "ime-mode",
            "-moz-window-dragging",
            "-moz-window-shadow",
            "-moz-box-align",
            "-moz-box-direction",
            "-moz-box-orient",
            "-moz-box-pack",
            "-moz-math-variant",
        ];
        for name in chromium_unsupported {
            let mut block = CssDeclarationBlock::default();
            let projection = block.set_property_with_projection(name, "initial", false);
            assert_eq!(
                projection.set_result,
                CssSetResult::ParseError,
                "Gecko-only property must not leak into Moli: {name}"
            );
            assert!(
                block.is_empty(),
                "rejected property must not be retained: {name}"
            );
        }
    }

    #[test]
    fn moli_chromium_shorthands_parse_non_wide_values() {
        for (name, value) in [
            ("scroll-margin", "1px 2px"),
            ("scroll-margin-block", "1px 2px"),
            ("scroll-margin-inline", "1px 2px"),
            ("scroll-padding", "1px 2px"),
            ("scroll-padding-block", "1px 2px"),
            ("scroll-padding-inline", "1px 2px"),
            ("offset", "none"),
            ("contain-intrinsic-size", "100px 200px"),
            ("position-try", "--fallback"),
            ("marker", "none"),
            ("scroll-timeline", "--scroll block"),
            ("view-timeline", "--view inline"),
            ("column-rule", "1px solid red"),
            ("font-synthesis", "weight style small-caps"),
            ("text-box", "normal"),
            ("text-wrap", "wrap balance"),
        ] {
            let mut block = CssDeclarationBlock::default();
            let projection = block.set_property_with_projection(name, value, false);
            assert_ne!(
                projection.set_result,
                CssSetResult::ParseError,
                "Chromium shorthand value should parse: {name}: {value}"
            );
            assert!(
                block
                    .property_value(name)
                    .is_some_and(|serialized| !serialized.is_empty()),
                "Chromium shorthand should serialize after parsing: {name}: {value}"
            );
        }
    }

    #[test]
    fn declaration_block_set_property_reports_cssom_mutation_results() {
        let mut block = parse_declaration_block("color: red;");

        assert_eq!(
            block.set_property("color", "red", false),
            CssSetResult::Unchanged
        );
        assert_eq!(
            block.set_property("color", "blue", false),
            CssSetResult::ModifiedExisting
        );
        assert_eq!(
            block.set_property("margin", "0", true),
            CssSetResult::ChangedPropertySet
        );
        assert_eq!(block.property_value("margin").as_deref(), Some("0px"));
        assert!(block.property_priority("margin"));

        assert_eq!(
            block.set_property("margin", "", false),
            CssSetResult::ChangedPropertySet
        );
        assert_eq!(block.property_value("margin").as_deref(), Some(""));
        assert!(!block.property_is_declared("margin"));
        assert_eq!(
            block.set_property("margin", "", false),
            CssSetResult::Unchanged
        );
    }

    #[test]
    fn declaration_block_exposes_cssom_affected_names_metadata() {
        static_prefs::set_pref!("layout.css.scroll-driven-animations.enabled", true);

        fn assert_contains(property: &str, names: &[&str]) {
            let affected = CssDeclarationBlock::affected_names_for_property(property)
                .unwrap_or_else(|| panic!("{property} should expose affected names"));
            for name in names {
                assert!(
                    affected.iter().any(|affected| affected == name),
                    "{property} should affect {name}; got {affected:?}"
                );
            }
        }

        assert_eq!(
            CssDeclarationBlock::affected_names_for_property("color"),
            Some(vec!["color".to_owned()])
        );
        assert_eq!(
            CssDeclarationBlock::affected_names_for_property("--token"),
            Some(vec!["--token".to_owned()])
        );
        assert_eq!(
            CssDeclarationBlock::affected_names_for_property("margin"),
            Some(vec![
                "margin".to_owned(),
                "margin-top".to_owned(),
                "margin-right".to_owned(),
                "margin-bottom".to_owned(),
                "margin-left".to_owned(),
            ])
        );
        assert_eq!(
            CssDeclarationBlock::affected_names_for_property("margin-top"),
            Some(vec!["margin-top".to_owned()])
        );
        assert_contains(
            "animation",
            &[
                "animation",
                "animation-timeline",
                "animation-range-start",
                "animation-range-end",
            ],
        );
        assert_contains("border", &["border", "border-image"]);
        assert_contains(
            "font",
            &[
                "font",
                "font-variant",
                "font-variant-alternates",
                "font-variant-position",
                "font-variant-emoji",
            ],
        );
        assert_contains(
            "font-variant",
            &[
                "font-variant",
                "font-variant-alternates",
                "font-variant-position",
                "font-variant-emoji",
            ],
        );
        assert_eq!(
            CssDeclarationBlock::affected_names_for_property("font-variant-alternates"),
            Some(vec!["font-variant-alternates".to_owned()])
        );
        assert_contains(
            "overscroll-behavior",
            &[
                "overscroll-behavior",
                "overscroll-behavior-x",
                "overscroll-behavior-y",
            ],
        );
        assert_eq!(CssDeclarationBlock::affected_names_for_property("--"), None);
    }

    #[test]
    fn declaration_block_preserves_unresolved_cssom_values_in_pdb() {
        let mut block = parse_declaration_block("");

        let projection = block.set_property_with_projection("margin", "var(--gap)", true);
        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert!(projection.has_unresolved_value);
        assert_eq!(
            block.property_value("margin").as_deref(),
            Some("var(--gap)")
        );
        assert!(block.property_priority("margin"));
        assert_eq!(block.css_text(), "margin: var(--gap) !important;");

        let projection =
            block.set_property_with_projection("padding-top", "env(safe-area-inset-top)", false);
        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert!(projection.has_unresolved_value);
        assert_eq!(
            block.property_value("padding-top").as_deref(),
            Some("env(safe-area-inset-top)")
        );

        let projection = block.set_property_with_projection("top", "env(test 0 1, green)", false);
        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert!(projection.has_unresolved_value);
        assert_eq!(
            block.property_value("top").as_deref(),
            Some("env(test 0 1, green)")
        );

        assert_eq!(
            block.set_property("--token", "var(--gap, 1px)", true),
            CssSetResult::ChangedPropertySet
        );
        assert_eq!(
            block.property_value("--token").as_deref(),
            Some("var(--gap, 1px)")
        );
        assert!(block.property_priority("--token"));
    }

    #[test]
    fn declaration_block_mutates_custom_properties_through_pdb() {
        let mut block = parse_declaration_block("--token: old;");

        let projection = block.set_property_with_projection("--token", "var(--gap, 1px)", true);
        assert_eq!(projection.set_result, CssSetResult::ModifiedExisting);
        assert_eq!(projection.affected_names, ["--token"]);
        assert_eq!(projection.entries[0].name, "--token");
        assert!(!projection.has_unresolved_value);
        assert_eq!(
            block.property_value("--token").as_deref(),
            Some("var(--gap, 1px)")
        );
        assert!(block.property_priority("--token"));
        assert_eq!(block.css_text(), "--token: var(--gap, 1px) !important;");

        let projection = block.set_property_with_projection("--token", "  ", false);
        assert_eq!(projection.set_result, CssSetResult::ModifiedExisting);
        assert_eq!(
            block.property_value("--token").as_deref(),
            Some(if cfg!(feature = "moli") { " " } else { "" })
        );
        assert!(!block.property_priority("--token"));
        assert_eq!(block.css_text(), "--token: ;");

        let projection = block.set_property_with_projection("--token", "", false);
        assert_eq!(projection.set_result, CssSetResult::ChangedPropertySet);
        assert!(projection.entries.is_empty());
        assert!(!block.property_is_declared("--token"));
        assert_eq!(block.property_value("--token").as_deref(), Some(""));
        assert_eq!(block.css_text(), "");
    }

    #[test]
    fn declaration_block_set_property_rejects_declaration_source_fragments() {
        let mut block = parse_declaration_block("color: red;");

        assert_eq!(
            block.set_property("color", "blue; width: 1px", false),
            CssSetResult::ParseError
        );
        assert_eq!(block.css_text(), "color: red;");
    }

    #[test]
    fn declaration_block_remove_property_uses_cssom_shorthand_semantics() {
        let mut block = parse_declaration_block("padding: 1px 2px; color: red;");

        let result = block.remove_property("padding-left");
        assert!(result.changed);
        assert_eq!(result.old_value.as_deref(), Some("2px"));
        assert_eq!(block.property_value("padding").as_deref(), Some(""));
        assert_eq!(block.property_value("padding-left").as_deref(), Some(""));
        assert_eq!(block.property_value("padding-top").as_deref(), Some("1px"));

        let result = block.remove_property("padding");
        assert!(result.changed);
        assert_eq!(result.old_value.as_deref(), Some(""));
        assert_eq!(block.property_value("padding-top").as_deref(), Some(""));
        assert_eq!(block.property_value("padding-right").as_deref(), Some(""));
        assert_eq!(block.remove_property("does-not-exist"), Default::default());
    }
}
