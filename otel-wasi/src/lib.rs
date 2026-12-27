use opentelemetry::{
    Context as OtelContext, KeyValue,
    propagation::{Extractor, Injector, TextMapPropagator},
    trace::{Status, TraceContextExt, TracerProvider as _},
};
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator as W3cTraceContextPropagator,
    trace::{Sampler, SdkTracerProvider},
};
use opentelemetry_wasi::{TraceContextPropagator, WasiPropagator, WasiSpanProcessor};
use std::{
    cell::RefCell,
    fmt::{self, Display},
    future::Future,
    pin::Pin,
    str::FromStr,
    sync::OnceLock,
    task::{Context, Poll},
    time::Instant,
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{Registry, layer::SubscriberExt};

pub use opentelemetry::KeyValue as Attribute;
#[cfg(feature = "macros")]
pub use otel_wasi_macros::wasi_instrument;
pub use tracing::span;

const SPAN_DROPPED_SLUG: &str = "otel-wasi-span-dropped-without-finish";

static TRACE_INIT: OnceLock<()> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropagationContext {
    pub traceparent: String,
    pub tracestate: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropagationError {
    InvalidTraceparent,
    InvalidTracestate,
}

impl Display for PropagationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTraceparent => f.write_str("invalid W3C traceparent"),
            Self::InvalidTracestate => f.write_str("invalid W3C tracestate"),
        }
    }
}

impl std::error::Error for PropagationError {}

impl Extractor for PropagationContext {
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "traceparent" => Some(&self.traceparent),
            "tracestate" => self.tracestate.as_deref(),
            _ => None,
        }
    }

    fn keys(&self) -> Vec<&str> {
        let mut keys = vec!["traceparent"];
        if self.tracestate.is_some() {
            keys.push("tracestate");
        }
        keys
    }
}

#[derive(Default)]
struct PropagationInjector(Option<PropagationContext>);

impl Injector for PropagationInjector {
    fn set(&mut self, key: &str, value: String) {
        let context = self.0.get_or_insert_with(|| PropagationContext {
            traceparent: String::new(),
            tracestate: None,
        });
        match key {
            "traceparent" => context.traceparent = value,
            "tracestate" if !value.is_empty() => context.tracestate = Some(value),
            _ => {}
        }
    }
}

pub fn inject_context(context: &OtelContext) -> Option<PropagationContext> {
    let mut injector = PropagationInjector::default();
    W3cTraceContextPropagator::new().inject_context(context, &mut injector);
    injector.0.filter(|value| !value.traceparent.is_empty())
}

pub fn current_propagation_context() -> Option<PropagationContext> {
    inject_context(&Span::current().context())
}

pub fn context_from_propagation(
    value: &PropagationContext,
) -> Result<OtelContext, PropagationError> {
    if let Some(tracestate) = &value.tracestate {
        opentelemetry::trace::TraceState::from_str(tracestate)
            .map_err(|_| PropagationError::InvalidTracestate)?;
    }

    let context = W3cTraceContextPropagator::new().extract(value);
    if !context.span().span_context().is_valid() {
        return Err(PropagationError::InvalidTraceparent);
    }
    Ok(context)
}

thread_local! {
    static MAIN_SPAN_STACK: RefCell<Vec<Span>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Clone)]
pub struct SpanConfig {
    service_name: &'static str,
    span_name: &'static str,
}

impl SpanConfig {
    pub fn builder() -> SpanConfigBuilder {
        SpanConfigBuilder::default()
    }

    pub fn service_name(&self) -> &'static str {
        self.service_name
    }

    pub fn span_name(&self) -> &'static str {
        self.span_name
    }
}

#[derive(Debug, Default, Clone)]
pub struct SpanConfigBuilder {
    service_name: Option<&'static str>,
    span_name: Option<&'static str>,
}

impl SpanConfigBuilder {
    pub fn service_name(mut self, service_name: &'static str) -> Self {
        self.service_name = Some(service_name);
        self
    }

    pub fn span_name(mut self, span_name: &'static str) -> Self {
        self.span_name = Some(span_name);
        self
    }

    pub fn build(self) -> SpanConfig {
        let service_name = self.service_name.expect(
            "SpanConfig requires service_name; use SpanConfig::builder().service_name(...)",
        );
        let span_name = self
            .span_name
            .expect("SpanConfig requires span_name; use SpanConfig::builder().span_name(...)");

        SpanConfig {
            service_name,
            span_name,
        }
    }
}

/// An error that carries its own slug for OTel span recording.
pub trait WasiError {
    /// A stable slug identifying this error class (e.g. "auth-callout-timeout").
    fn slug(&self) -> &'static str;

    /// A human-readable message for the span's `exception.message` attribute.
    fn message(&self) -> String;
}

/// Holds for every type that carries no slug yet, so a second slug cannot replace the first.
///
/// The slug helpers require it and leave `Marker` to inference. Any type matches the first impl
/// and only a [`WasiError`] also matches the second, which leaves `Marker` ambiguous and fails to
/// compile. An error about `CarriesNoSlug` therefore means that the value already has a slug.
pub trait CarriesNoSlug<Marker> {}

#[doc(hidden)]
pub struct AlreadySlugged;

impl<T: ?Sized> CarriesNoSlug<()> for T {}
impl<T: ?Sized + WasiError> CarriesNoSlug<AlreadySlugged> for T {}

/// A convenience error type implementing [`WasiError`].
///
/// The generic parameter `E` is the payload that travels with the error. For
/// plain string exports it defaults to `String`; for typed component exports it
/// can be the WIT error type (e.g. `ErrorCode`). The payload is also the span
/// message via its `Display` implementation.
#[derive(Debug, Clone)]
pub struct Error<E = String> {
    slug: &'static str,
    inner: E,
}

impl Error<String> {
    pub fn new(slug: &'static str, message: impl Display) -> Self {
        let message = message.to_string();
        Self {
            slug,
            inner: message,
        }
    }
}

impl<E> Error<E> {
    /// Consume the error and return the original payload.
    pub fn into_inner(self) -> E {
        self.inner
    }

    pub fn map_inner<U>(self, f: impl FnOnce(E) -> U) -> Error<U> {
        Error {
            slug: self.slug,
            inner: f(self.inner),
        }
    }
}

impl<E: Display> Error<E> {
    pub fn into_message(self) -> Error<String> {
        self.map_inner(|inner| inner.to_string())
    }
}

impl<E: Display> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl<E: Display> WasiError for Error<E> {
    fn slug(&self) -> &'static str {
        self.slug
    }

    fn message(&self) -> String {
        self.inner.to_string()
    }
}

/// Creates an [`Error`] with a slug and a [`format!`]-style message.
#[macro_export]
macro_rules! wasi_error {
    ($slug:literal, $($arg:tt)*) => {
        $crate::Error::new($slug, format!($($arg)*))
    };
}

/// Extension trait to attach a slug to any type that carries none yet.
pub trait WithSlug: Sized {
    fn with_slug<Marker>(self, slug: &'static str) -> Error<String>
    where
        Self: Display + CarriesNoSlug<Marker>;

    fn with_typed_slug<Marker>(self, slug: &'static str) -> Error<Self>
    where
        Self: CarriesNoSlug<Marker>;
}

impl<T> WithSlug for T {
    fn with_slug<Marker>(self, slug: &'static str) -> Error<String>
    where
        T: Display + CarriesNoSlug<Marker>,
    {
        Error::new(slug, self)
    }

    fn with_typed_slug<Marker>(self, slug: &'static str) -> Error<Self>
    where
        T: CarriesNoSlug<Marker>,
    {
        Error { slug, inner: self }
    }
}

/// Extension trait to attach a slug to the error of a [`Result`], when it carries none yet.
pub trait ResultWithSlug<T, E> {
    fn error_with_slug<Marker>(self, slug: &'static str) -> Result<T, Error<String>>
    where
        E: Display + CarriesNoSlug<Marker>;

    fn error_with_typed_slug<Marker>(self, slug: &'static str) -> Result<T, Error<E>>
    where
        E: CarriesNoSlug<Marker>;
}

impl<T, E> ResultWithSlug<T, E> for Result<T, E> {
    fn error_with_slug<Marker>(self, slug: &'static str) -> Result<T, Error<String>>
    where
        E: Display + CarriesNoSlug<Marker>,
    {
        self.map_err(|error| Error::new(slug, error))
    }

    fn error_with_typed_slug<Marker>(self, slug: &'static str) -> Result<T, Error<E>>
    where
        E: CarriesNoSlug<Marker>,
    {
        self.map_err(|error| Error { slug, inner: error })
    }
}

pub trait SpanOutcome {
    fn record_on(&self, span: &WasiSpan);
}

impl SpanOutcome for () {
    fn record_on(&self, span: &WasiSpan) {
        span.set_status_ok();
    }
}

impl<T, E: WasiError> SpanOutcome for Result<T, E> {
    fn record_on(&self, span: &WasiSpan) {
        match self {
            Ok(_) => span.set_status_ok(),
            Err(e) => span.set_status_error(e.slug(), e.message()),
        }
    }
}

pub struct WasiSpan {
    span: Span,
    started_at: Instant,
    finished: bool,
}

impl WasiSpan {
    /// Create a WasiSpan from an existing tracing Span.
    ///
    /// The span must be created after tracing initialization. Use `#[wasi_instrument]` for entrypoints.
    pub fn from_span(span: Span, config: SpanConfig) -> Self {
        ensure_init(config.service_name);

        let parent_cx = TraceContextPropagator::new().extract(&OtelContext::current());
        Self::from_span_and_parent(span, config, parent_cx)
    }

    pub fn from_span_with_parent(
        span: Span,
        config: SpanConfig,
        parent: Option<&PropagationContext>,
    ) -> Self {
        ensure_init(config.service_name);
        let parent_cx = parent.map(context_from_propagation).transpose();
        let (parent_cx, propagation_error) = match parent_cx {
            Ok(parent) => (parent.unwrap_or_default(), None),
            Err(error) => (OtelContext::new(), Some(error)),
        };
        let wasi_span = Self::from_span_and_parent(span, config, parent_cx);
        if let Some(error) = propagation_error {
            wasi_span.set_attribute(KeyValue::new("otel.propagation.error", true));
            wasi_span.set_attribute(KeyValue::new(
                "exception.slug",
                "capability-invalid-parent-context",
            ));
            wasi_span.set_attribute(KeyValue::new("exception.message", error.to_string()));
        }
        wasi_span
    }

    fn from_span_and_parent(span: Span, config: SpanConfig, parent_cx: OtelContext) -> Self {
        let _ = span.set_parent(parent_cx);

        span.set_attribute(
            "trace_id",
            span.context().span().span_context().trace_id().to_string(),
        );
        span.set_attribute("service_name", config.service_name);
        span.set_attribute("service_version", env!("CARGO_PKG_VERSION"));

        if let Some(git_hash) = option_env!("GIT_HASH") {
            span.set_attribute("service.build.git_hash", git_hash);
        }

        WasiSpan {
            span,
            started_at: Instant::now(),
            finished: false,
        }
    }

    pub fn enter(&self) -> tracing::span::Entered<'_> {
        self.span.enter()
    }

    pub fn span(&self) -> &Span {
        &self.span
    }

    pub fn set_attribute(&self, attr: KeyValue) {
        self.span.set_attribute(attr.key, attr.value);
    }

    pub fn set_attributes(&self, attrs: impl IntoIterator<Item = KeyValue>) {
        for attr in attrs {
            self.set_attribute(attr);
        }
    }

    pub fn finish<R: SpanOutcome>(mut self, result: &R) {
        self.finished = true;
        self.record_duration();
        result.record_on(&self);
    }

    pub fn finish_ok(mut self) {
        self.finished = true;
        self.record_duration();
        self.set_status_ok();
    }

    pub fn finish_error(mut self, slug: &'static str, message: impl Display) {
        self.finished = true;
        self.record_duration();
        self.set_status_error(slug, message);
    }

    fn record_duration(&self) {
        self.span
            .set_attribute("duration_ms", self.started_at.elapsed().as_millis() as i64);
    }

    fn set_status_ok(&self) {
        self.span.set_status(Status::Ok);
    }

    fn set_status_error(&self, slug: &'static str, message: impl Display) {
        let message = message.to_string();
        self.span.set_attribute("error", true);
        self.span.set_attribute("exception.slug", slug);
        self.span
            .set_attribute("exception.message", message.clone());
        self.span.set_status(Status::error(message));
    }
}

impl Drop for WasiSpan {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        self.record_duration();
        self.set_status_error(
            SPAN_DROPPED_SLUG,
            "WasiSpan dropped before finish was called",
        );
    }
}

pub struct MainSpanGuard {
    _private: (),
}

pub fn enter_main_span(span: Span) -> MainSpanGuard {
    MAIN_SPAN_STACK.with(|stack| stack.borrow_mut().push(span));
    MainSpanGuard { _private: () }
}

impl Drop for MainSpanGuard {
    fn drop(&mut self) {
        MAIN_SPAN_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

pub fn current_main_span() -> Option<Span> {
    MAIN_SPAN_STACK.with(|stack| stack.borrow().last().cloned())
}

pub fn set_current_attributes(attrs: impl IntoIterator<Item = KeyValue>) {
    let span = Span::current();
    set_span_attributes(&span, attrs);
}

pub fn set_main_attributes(attrs: impl IntoIterator<Item = KeyValue>) {
    let Some(span) = current_main_span() else {
        debug_assert!(
            false,
            "otel_wasi::main_attribute! called outside #[wasi_instrument] main span"
        );
        return;
    };

    set_span_attributes(&span, attrs);
}

pub struct WithMainSpan<F> {
    main_span: Span,
    future: Pin<Box<F>>,
}

pub fn with_main_span<F>(main_span: Span, future: F) -> WithMainSpan<F>
where
    F: Future,
{
    WithMainSpan {
        main_span,
        future: Box::pin(future),
    }
}

impl<F> Future for WithMainSpan<F>
where
    F: Future,
{
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let guard = enter_main_span(self.main_span.clone());
        let poll = self.future.as_mut().poll(cx);
        drop(guard);
        poll
    }
}

pub fn set_span_attributes(span: &Span, attrs: impl IntoIterator<Item = KeyValue>) {
    for attr in attrs {
        span.set_attribute(attr.key, attr.value);
    }
}

#[macro_export]
macro_rules! attribute {
    (span: $span:expr, $($key:literal = $value:expr),+ $(,)?) => {{
        $crate::set_span_attributes(
            $span,
            [$($crate::Attribute::new($key, $value)),+],
        );
    }};

    ($($key:literal = $value:expr),+ $(,)?) => {{
        $crate::set_current_attributes([
            $($crate::Attribute::new($key, $value)),+
        ]);
    }};
}

#[macro_export]
macro_rules! main_attribute {
    ($($key:literal = $value:expr),+ $(,)?) => {{
        $crate::set_main_attributes([
            $($crate::Attribute::new($key, $value)),+
        ]);
    }};
}

#[doc(hidden)]
pub fn __private_ensure_init(service_name: &'static str) {
    ensure_init(service_name);
}

#[doc(hidden)]
#[macro_export]
macro_rules! __private_start_span {
    ($level:expr, $span_name:literal, $config:expr $(,)?) => {{
        let __otel_wasi_config = $config;
        $crate::__private_ensure_init(__otel_wasi_config.service_name());
        let __otel_wasi_tracing_span = $crate::span!($level, $span_name);
        $crate::WasiSpan::from_span(__otel_wasi_tracing_span, __otel_wasi_config)
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __private_start_span_with_parent {
    ($level:expr, $span_name:literal, $config:expr, $parent:expr $(,)?) => {{
        let __otel_wasi_config = $config;
        $crate::__private_ensure_init(__otel_wasi_config.service_name());
        let __otel_wasi_tracing_span = $crate::span!($level, $span_name);
        let __otel_wasi_parent = &$parent;
        $crate::WasiSpan::from_span_with_parent(
            __otel_wasi_tracing_span,
            __otel_wasi_config,
            __otel_wasi_parent.as_ref(),
        )
    }};
}

fn ensure_init(service_name: &'static str) {
    TRACE_INIT.get_or_init(|| {
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
            .with_span_processor(WasiSpanProcessor::new())
            .with_resource(Resource::builder().with_service_name(service_name).build())
            .build();
        let tracer = provider.tracer(service_name);
        let subscriber =
            Registry::default().with(tracing_opentelemetry::layer().with_tracer(tracer));

        let _ = tracing::subscriber::set_global_default(subscriber);
        opentelemetry::global::set_tracer_provider(provider);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;

    #[test]
    fn main_span_context_is_scoped() {
        assert!(current_main_span().is_none());

        let first = Span::none();
        let first_guard = enter_main_span(first);
        assert!(current_main_span().is_some());

        {
            let second = Span::none();
            let _second_guard = enter_main_span(second);
            assert!(current_main_span().is_some());
        }

        assert!(current_main_span().is_some());
        drop(first_guard);
        assert!(current_main_span().is_none());
    }

    #[test]
    fn set_main_attributes_uses_registered_span() {
        let span = Span::none();
        let _guard = enter_main_span(span);

        set_main_attributes([KeyValue::new("test.value", 1_i64)]);
    }

    #[test]
    fn interleaved_futures_do_not_leak_main_span() {
        struct YieldOnce(bool);

        impl Future for YieldOnce {
            type Output = ();

            fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                assert!(current_main_span().is_some());
                if self.0 {
                    Poll::Ready(())
                } else {
                    self.0 = true;
                    Poll::Pending
                }
            }
        }

        let mut first = pin!(with_main_span(Span::none(), YieldOnce(false)));
        let mut second = pin!(with_main_span(Span::none(), YieldOnce(false)));
        let waker = std::task::Waker::noop();
        let mut context = Context::from_waker(waker);

        assert!(first.as_mut().poll(&mut context).is_pending());
        assert!(current_main_span().is_none());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert!(current_main_span().is_none());
        assert!(first.as_mut().poll(&mut context).is_ready());
        assert!(current_main_span().is_none());
        assert!(second.as_mut().poll(&mut context).is_ready());
        assert!(current_main_span().is_none());
    }

    #[test]
    fn w3c_context_round_trips() {
        let value = PropagationContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
            tracestate: Some("vendor=value".into()),
        };

        let context = context_from_propagation(&value).unwrap();
        assert_eq!(inject_context(&context), Some(value));
    }

    #[test]
    fn unsampled_context_is_preserved() {
        let value = PropagationContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00".into(),
            tracestate: None,
        };

        let context = context_from_propagation(&value).unwrap();
        assert!(!context.span().span_context().is_sampled());
        assert_eq!(inject_context(&context), Some(value));
    }

    #[test]
    fn malformed_context_reports_specific_errors() {
        let invalid_parent = PropagationContext {
            traceparent: "not-a-traceparent".into(),
            tracestate: None,
        };
        assert!(matches!(
            context_from_propagation(&invalid_parent),
            Err(PropagationError::InvalidTraceparent)
        ));

        let invalid_state = PropagationContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
            tracestate: Some("invalid".into()),
        };
        assert!(matches!(
            context_from_propagation(&invalid_state),
            Err(PropagationError::InvalidTracestate)
        ));
    }
}
