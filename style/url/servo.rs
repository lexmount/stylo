/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Servo-specific logic for CSS url() values.

use crate::derives::*;
use crate::parser::ParserContext;
use crate::stylesheets::CorsMode;
use crate::values::computed::{Context, ToComputedValue};
use servo_arc::Arc;
use std::fmt::{self, Write};
use std::ops::Deref;
use style_traits::{CssWriter, ToCss};
use to_shmem::{SharedMemoryBuilder, ToShmem};
use url::Url;

/// A CSS url() value for servo.
///
/// Servo eagerly resolves SpecifiedUrls, which it can then take advantage of
/// when computing values. In contrast, Gecko uses a different URL backend, so
/// eagerly resolving with rust-url would be duplicated work.
///
/// However, this approach is still not necessarily optimal: See
/// <https://bugzilla.mozilla.org/show_bug.cgi?id=1347435#c6>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize, SpecifiedValueInfo)]
#[css(function = "url")]
#[repr(C)]
pub struct CssUrl(#[ignore_malloc_size_of = "Arc"] pub Arc<CssUrlData>);

/// Data shared between CssUrls.
///
#[derive(Debug, Deserialize, MallocSizeOf, Serialize, SpecifiedValueInfo)]
#[repr(C)]
pub struct CssUrlData {
    /// The original URI. This might be optional since we may insert computed
    /// values of images into the cascade directly, and we don't bother to
    /// convert their serialization.
    ///
    /// Refcounted since cloning this should be cheap and data: uris can be
    /// really large.
    #[ignore_malloc_size_of = "Arc"]
    original: Option<Arc<String>>,

    /// The resolved value for the url, if valid.
    #[ignore_malloc_size_of = "Arc"]
    resolved: Option<Arc<Url>>,

    /// The parser's base is needed to attribute CSS subresource requests.
    /// It does not participate in URL equality or CSS serialization.
    #[cfg(feature = "moli")]
    #[serde(skip)]
    #[value_info(skip)]
    base_url: Option<crate::stylesheets::UrlExtraData>,
}

impl ToShmem for CssUrl {
    fn to_shmem(&self, _builder: &mut SharedMemoryBuilder) -> to_shmem::Result<Self> {
        unimplemented!(
            "If servo wants to share stylesheets across processes, ToShmem for Url must be implemented"
        );
    }
}

impl Deref for CssUrl {
    type Target = CssUrlData;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl CssUrl {
    /// Try to parse a URL from a string value that is a valid CSS token for a
    /// URL.
    pub(super) fn new_from_string(
        url: String,
        context: &ParserContext,
        cors_mode: CorsMode,
    ) -> Self {
        Self::resolve(Arc::new(url), context, cors_mode)
    }

    // FIXME(emilio): Should honor CorsMode.
    fn resolve(serialization: Arc<String>, context: &ParserContext, _cors_mode: CorsMode) -> Self {
        // Per https://drafts.csswg.org/css-values-4/#url-empty
        // If the original url is empty, then the resolved url is considered invalid.
        let resolved = (!serialization.is_empty())
            .then(|| context.url_data.0.join(&serialization))
            .and_then(Result::ok)
            .map(Arc::new);
        CssUrl(Arc::new(CssUrlData {
            original: Some(serialization),
            resolved,
            #[cfg(feature = "moli")]
            base_url: Some(context.url_data.clone()),
        }))
    }

    /// Resolve a specified Typed OM URL in the destination without copying
    /// its spelling. Computed and canonical absolute URLs are independent
    /// of the base, and can share the same data (including large data: URLs).
    #[cfg(feature = "moli")]
    pub(crate) fn for_typed_write(
        &self,
        context: &ParserContext,
        cors_mode: CorsMode,
    ) -> Option<Self> {
        // A typed input has no textual spans for resolving partial taint.
        if !context.attr_tainted_regions.is_empty() {
            return None;
        }
        match &self.original {
            Some(text) if self.as_str() != text.as_str() => {
                Some(Self::resolve(text.clone(), context, cors_mode))
            },
            _ => Some(self.clone()),
        }
    }

    /// Returns true if the URL is definitely invalid. For Servo URLs, we can
    /// use its |resolved| status.
    pub fn is_invalid(&self) -> bool {
        self.resolved.is_none()
    }

    /// Returns true if this URL looks like a fragment.
    /// See https://drafts.csswg.org/css-values/#local-urls
    pub fn is_fragment(&self) -> bool {
        self.original
            .as_ref()
            .is_some_and(|text| text.starts_with('#'))
    }

    /// Returns the resolved url if it was valid.
    pub fn url(&self) -> Option<&Arc<Url>> {
        self.resolved.as_ref()
    }

    /// Return the resolved url as string, or the empty string if it's invalid.
    ///
    /// TODO(emilio): Should we return the original one if needed?
    pub fn as_str(&self) -> &str {
        match self.resolved {
            Some(ref url) => url.as_str(),
            None => "",
        }
    }

    /// Return the specified URL before resolution, when available.
    pub fn as_specified_str(&self) -> &str {
        self.original
            .as_deref()
            .map(String::as_str)
            .or_else(|| self.url().map(|url| url.as_str()))
            .unwrap_or("about:invalid")
    }

    /// Creates an already specified url value from an already resolved URL
    /// for insertion in the cascade.
    pub fn for_cascade(url: Arc<::url::Url>) -> Self {
        CssUrl(Arc::new(CssUrlData {
            original: None,
            resolved: Some(url),
            #[cfg(feature = "moli")]
            base_url: None,
        }))
    }

    /// Gets a new url from a string for unit tests.
    pub fn new_for_testing(url: &str) -> Self {
        CssUrl(Arc::new(CssUrlData {
            original: Some(Arc::new(url.into())),
            #[cfg(feature = "moli")]
            base_url: None,
            resolved: (!url.is_empty())
                .then(|| ::url::Url::parse(url))
                .and_then(Result::ok)
                .map(Arc::new),
        }))
    }
}

impl PartialEq for CssUrl {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(feature = "moli")]
        {
            match (self.is_fragment(), other.is_fragment()) {
                (true, true) => return self.original == other.original,
                (true, false) | (false, true) => return false,
                (false, false) => {},
            }
            if self.resolved.is_none() && other.resolved.is_none() {
                return self.original == other.original;
            }
        }
        self.resolved == other.resolved
    }
}

impl Eq for CssUrl {}

#[cfg(all(test, feature = "moli"))]
mod tests {
    use super::*;
    use crate::context::QuirksMode;
    use crate::moli_declaration_block::style_context;
    use crate::stylesheets::UrlExtraData;

    #[test]
    fn typed_urls_reuse_the_original_or_resolved_url_data() {
        let base = UrlExtraData::from(Url::parse("https://example.test/page").unwrap());
        let context = style_context(&base, QuirksMode::NoQuirks);
        let write = |url: &CssUrl| url.for_typed_write(&context, CorsMode::None).unwrap();
        let relative = CssUrl::new_for_testing("image.svg");
        let rebased = write(&relative);
        assert_eq!(rebased.as_str(), "https://example.test/image.svg");
        assert!(Arc::ptr_eq(
            relative.original.as_ref().unwrap(),
            rebased.original.as_ref().unwrap(),
        ));
        let computed = CssUrl::for_cascade(rebased.url().unwrap().clone());
        let absolute = CssUrl::new_for_testing("data:,a,b");
        for url in [computed, absolute] {
            assert!(Arc::ptr_eq(&url.0, &write(&url).0));
        }
    }

    #[test]
    fn computed_urls_keep_their_own_base_without_changing_resource_identity() {
        use style_traits::ToCss;

        let parse = |sheet: &str| {
            let base = UrlExtraData::from(Url::parse(sheet).unwrap());
            let context = style_context(&base, QuirksMode::NoQuirks);
            CssUrl::new_from_string("../image.png".into(), &context, CorsMode::None)
        };
        let a = ComputedUrl::Valid(parse("https://example.test/a/style.css"));
        let b = ComputedUrl::Valid(parse("https://example.test/b/style.css"));
        assert_eq!(a, b);
        assert_eq!(
            a.base_url().unwrap().as_str(),
            "https://example.test/a/style.css"
        );
        assert_eq!(
            b.base_url().unwrap().as_str(),
            "https://example.test/b/style.css"
        );
        assert_eq!(
            a.to_css_string(),
            r#"url("https://example.test/image.png")"#
        );
        let specified = CssUrl::from_computed_value(&a);
        assert_eq!(specified.to_css_string(), a.to_css_string());
        assert_eq!(specified.base_url.as_ref(), a.base_url());
    }

    #[test]
    fn url_equality_keeps_unresolved_spellings_and_local_fragments_distinct() {
        let invalid = |text| CssUrl::new_for_testing(text);
        assert_eq!(invalid("first.png"), invalid("first.png"));
        assert_ne!(invalid("first.png"), invalid("second.png"));

        let base = UrlExtraData::from(Url::parse("https://example.test/page").unwrap());
        let context = style_context(&base, QuirksMode::NoQuirks);
        let url = |text: &str| CssUrl::new_from_string(text.into(), &context, CorsMode::None);
        assert_eq!(url("first.png"), url("./first.png"));
        assert_eq!(url("#paint"), url("#paint"));
        assert_ne!(url("#paint"), url("https://example.test/page#paint"));
    }
}

impl ToCss for CssUrl {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        dest.write_str("url(")?;
        self.as_specified_str().to_css(dest)?;
        dest.write_char(')')
    }
}

/// A specified url() value for servo.
pub type SpecifiedUrl = CssUrl;

impl ToComputedValue for SpecifiedUrl {
    type ComputedValue = ComputedUrl;

    // If we can't resolve the URL from the specified one, we fall back to the original
    // but still return it as a ComputedUrl::Invalid
    fn to_computed_value(&self, _: &Context) -> Self::ComputedValue {
        if self.is_fragment() {
            return ComputedUrl::Local(self.clone());
        }
        match self.resolved {
            #[cfg(feature = "moli")]
            Some(_) => ComputedUrl::Valid(self.clone()),
            #[cfg(not(feature = "moli"))]
            Some(ref url) => ComputedUrl::Valid(url.clone()),
            None => match self.original {
                Some(ref url) => ComputedUrl::Invalid(url.clone()),
                None => {
                    unreachable!("Found specified url with neither resolved or original URI!");
                },
            },
        }
    }

    fn from_computed_value(computed: &ComputedUrl) -> Self {
        let data = match *computed {
            ComputedUrl::Valid(ref url) => CssUrlData {
                original: None,
                #[cfg(feature = "moli")]
                resolved: url.resolved.clone(),
                #[cfg(feature = "moli")]
                base_url: url.base_url.clone(),
                #[cfg(not(feature = "moli"))]
                resolved: Some(url.clone()),
            },
            ComputedUrl::Invalid(ref url) => CssUrlData {
                original: Some(url.clone()),
                #[cfg(feature = "moli")]
                base_url: None,
                resolved: None,
            },
            ComputedUrl::Local(ref url) => return url.clone(),
        };
        CssUrl(Arc::new(data))
    }
}

/// The computed value of a CSS `url()`, resolved relative to the stylesheet URL.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum ComputedUrl {
    /// The `url()` was invalid or it wasn't specified by the user.
    Invalid(#[ignore_malloc_size_of = "Arc"] Arc<String>),
    /// The resolved `url()` relative to the stylesheet URL.
    #[cfg(not(feature = "moli"))]
    Valid(#[ignore_malloc_size_of = "Arc"] Arc<Url>),
    /// Share the parsed URL and its base without enlarging computed values.
    #[cfg(feature = "moli")]
    Valid(CssUrl),
    /// A fragment-only `url()` which retains its specified serialization.
    Local(CssUrl),
}

impl ComputedUrl {
    /// The base used to resolve this URL, if it came from a CSS parser.
    #[cfg(feature = "moli")]
    pub fn base_url(&self) -> Option<&crate::stylesheets::UrlExtraData> {
        match self {
            Self::Valid(url) | Self::Local(url) => url.base_url.as_ref(),
            Self::Invalid(_) => None,
        }
    }

    /// Returns the resolved url if it was valid.
    pub fn url(&self) -> Option<&Arc<Url>> {
        match *self {
            #[cfg(feature = "moli")]
            ComputedUrl::Valid(ref url) => url.url(),
            #[cfg(not(feature = "moli"))]
            ComputedUrl::Valid(ref url) => Some(url),
            ComputedUrl::Local(ref url) => url.url(),
            ComputedUrl::Invalid(_) => None,
        }
    }
}

impl ToCss for ComputedUrl {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: Write,
    {
        let string = match *self {
            ComputedUrl::Valid(ref url) => url.as_str(),
            ComputedUrl::Invalid(ref invalid_string) => invalid_string,
            ComputedUrl::Local(ref url) => url.as_specified_str(),
        };

        dest.write_str("url(")?;
        string.to_css(dest)?;
        dest.write_char(')')
    }
}
