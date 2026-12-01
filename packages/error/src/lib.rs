//! The error report bmux code propagates to a top-level reporter.
//!
//! An [`Error`] holds one source (a standard error or a message) under any
//! number of context layers that callers add with [`Context`] on the way up.
//! Libraries whose callers branch on a failure return their own typed errors;
//! `?` converts those into an [`Error`], and [`Error::downcast_ref`] finds them
//! again.
//!
//! Rendering:
//!
//! - `{}` shows the outermost layer; `{:#}` shows every cause joined by `": "`.
//! - `{:?}` shows the outermost layer, a `Caused by:` list of the rest (numbered
//!   when there is more than one), and the backtrace when one was captured;
//!   `{:#?}` shows the layers' structure.
//!
//! A backtrace is captured when the source is created, only when
//! `RUST_LIB_BACKTRACE` or `RUST_BACKTRACE` enables it.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::any::{Any, TypeId};
use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error as StdError;
use std::fmt::{self, Debug, Display, Write as _};

use thin::ThinBox;

mod thin;

/// `Result` whose error defaults to [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A source error or message under the context layers callers added.
///
/// `Error` deliberately does not implement [`std::error::Error`], so `?`
/// converts any standard error into it.
pub struct Error {
    layer: ThinBox,
}

impl Error {
    /// Wraps a standard error, keeping its `source()` chain.
    #[must_use]
    pub fn new<E>(error: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self::from_source(Failure(error))
    }

    /// Wraps a standard error that arrives already boxed (from code that hands
    /// its errors out as `Box<dyn Error>`), keeping its `source()` chain.
    /// [`Error::downcast_ref`] does not look inside the box;
    /// [`Error::chain`] does.
    #[must_use]
    pub fn from_boxed(error: Box<dyn StdError + Send + Sync + 'static>) -> Self {
        Self::from_source(BoxedSource(error))
    }

    /// Creates an error from a message, displayed as is.
    #[must_use]
    pub fn msg<M>(message: M) -> Self
    where
        M: Display + Debug + Send + Sync + 'static,
    {
        Self::from_source(Message(message))
    }

    /// Creates an error from `format_args!` output, without allocating for a
    /// message that has no arguments. [`err!`] calls this.
    #[must_use]
    pub fn from_args(args: fmt::Arguments<'_>) -> Self {
        args.as_str().map_or_else(
            || Self::from_source(Message(fmt::format(args))),
            |text| Self::from_source(Message(text)),
        )
    }

    /// Adds a context layer above this error.
    #[must_use]
    pub fn context<C>(mut self, context: C) -> Self
    where
        C: Display + Send + Sync + 'static,
    {
        let context = ContextRepr::of(context);
        if let Some(free) = self.layer.get_mut().free_context() {
            *free = Some(context);
            return self;
        }
        Self {
            layer: ThinBox::new(ContextLayer {
                context,
                below: self,
            }),
        }
    }

    fn from_source<O: SourceObject>(object: O) -> Self {
        Self::from_source_under(object, None)
    }

    /// A source with its first context already set: one allocation, the same
    /// as adding the context afterwards.
    fn from_source_under<O: SourceObject>(object: O, context: Option<ContextRepr>) -> Self {
        Self {
            layer: ThinBox::new(SourceLayer {
                context,
                // simulation-safe: reads RUST_LIB_BACKTRACE/RUST_BACKTRACE once per process and
                // captures nothing unless a developer enables it.
                backtrace: Backtrace::capture(),
                object,
            }),
        }
    }

    /// The error for a `None` given `context`.
    fn absent<C>(context: C) -> Self
    where
        C: Display + Send + Sync + 'static,
    {
        Self::from_source(Absent(context))
    }

    /// The outermost layer as a standard error.
    fn head(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self.layer.get().head()
    }

    /// Every cause, outermost first: each context layer, the source, and the
    /// source's own `source()` chain.
    #[must_use]
    pub fn chain(&self) -> Chain<'_> {
        Chain {
            next: Some(self.head()),
        }
    }

    /// The innermost cause.
    #[must_use]
    pub fn root_cause(&self) -> &(dyn StdError + 'static) {
        let mut cause: &(dyn StdError + 'static) = self.head();
        while let Some(next) = cause.source() {
            cause = next;
        }
        cause
    }

    /// The backtrace captured with the source; disabled unless the
    /// environment asked for one.
    #[must_use]
    pub fn backtrace(&self) -> &Backtrace {
        self.layer.get().backtrace()
    }

    /// Whether a context value or the source is a `T`.
    #[must_use]
    pub fn is<T: 'static>(&self) -> bool {
        self.downcast_ref::<T>().is_some()
    }

    /// A context value or the source, if it is a `T`. Causes inside a source
    /// error's own `source()` chain are reached through [`Error::chain`].
    #[must_use]
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.layer.get().find(TypeId::of::<T>())?.downcast_ref()
    }

    /// Mutable access to what [`Error::downcast_ref`] finds.
    #[must_use]
    pub fn downcast_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.layer
            .get_mut()
            .find_mut(TypeId::of::<T>())?
            .downcast_mut()
    }

    /// Takes out what [`Error::downcast_ref`] finds, dropping the other
    /// layers, or returns the error unchanged.
    ///
    /// # Errors
    ///
    /// Returns `self` when no context value and not the source is a `T`.
    pub fn downcast<T: 'static>(self) -> Result<T, Self> {
        if !self.is::<T>() {
            return Err(self);
        }
        let value = self
            .layer
            .take()
            .take(TypeId::of::<T>())
            .unwrap_or_else(|| unreachable!("checked by Error::is"));
        Ok(*value
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("found by its type")))
    }
}

impl<E> From<E> for Error
where
    E: StdError + Send + Sync + 'static,
{
    fn from(error: E) -> Self {
        Self::new(error)
    }
}

impl Display for Error {
    /// Formatting flags other than `#` do not apply.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.head())?;
        if f.alternate() {
            for cause in self.chain().skip(1) {
                write!(f, ": {cause}")?;
            }
        }
        Ok(())
    }
}

impl Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            return self.fmt_structure(f);
        }
        write!(f, "{}", self.head())?;
        if let Some(cause) = self.head().source() {
            f.write_str("\n\nCaused by:")?;
            let numbered = cause.source().is_some();
            for (index, cause) in (Chain { next: Some(cause) }).enumerate() {
                f.write_char('\n')?;
                let mut indented = Indented {
                    inner: f,
                    number: numbered.then_some(index),
                    started: false,
                };
                write!(indented, "{cause}")?;
            }
        }
        let backtrace = self.backtrace();
        if backtrace.status() == BacktraceStatus::Captured {
            let mut text = backtrace.to_string();
            f.write_str("\n\n")?;
            if text.starts_with("stack backtrace:") {
                // Capitalised to match "Caused by:".
                text.replace_range(0..1, "S");
            } else {
                f.write_str("Stack backtrace:\n")?;
            }
            f.write_str(text.trim_end())?;
        }
        Ok(())
    }
}

impl Error {
    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.layer.get().fmt_structure(f)
    }
}

/// The outermost layer as a standard error; its `source()` walks the rest.
impl AsRef<dyn StdError + Send + Sync + 'static> for Error {
    fn as_ref(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self.head()
    }
}

/// The outermost layer as a standard error; its `source()` walks the rest.
impl AsRef<dyn StdError + 'static> for Error {
    fn as_ref(&self) -> &(dyn StdError + 'static) {
        self.head()
    }
}

impl From<Error> for Box<dyn StdError + Send + Sync + 'static> {
    fn from(error: Error) -> Self {
        Box::new(Boxed(error))
    }
}

impl From<Error> for Box<dyn StdError + 'static> {
    fn from(error: Error) -> Self {
        Box::new(Boxed(error))
    }
}

/// An [`Error`] handed to code that wants a standard error.
struct Boxed(Error);

impl Display for Boxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Debug for Boxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

impl StdError for Boxed {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.head().source()
    }
}

/// Iterator over an error's causes, outermost first.
#[derive(Clone)]
pub struct Chain<'a> {
    next: Option<&'a (dyn StdError + 'static)>,
}

impl<'a> Iterator for Chain<'a> {
    type Item = &'a (dyn StdError + 'static);

    fn next(&mut self) -> Option<Self::Item> {
        let cause = self.next?;
        self.next = cause.source();
        Some(cause)
    }
}

/// Adds context to a failed `Result` or a `None`.
pub trait Context<T>: sealed::Sealed {
    /// Wraps the error (or the absence) in `context`.
    ///
    /// # Errors
    ///
    /// Returns the error under the new context layer, or for `None` an error
    /// whose source is `context`.
    fn context<C>(self, context: C) -> Result<T>
    where
        C: Display + Send + Sync + 'static;

    /// Like [`Context::context`], building the context only on failure.
    ///
    /// # Errors
    ///
    /// As [`Context::context`].
    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: Display + Send + Sync + 'static,
        F: FnOnce() -> C;
}

impl<T, E> Context<T> for std::result::Result<T, E>
where
    E: IntoError,
{
    fn context<C>(self, context: C) -> Result<T>
    where
        C: Display + Send + Sync + 'static,
    {
        self.map_err(|error| error.into_error_under(context))
    }

    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.map_err(|error| error.into_error_under(context()))
    }
}

impl<T> Context<T> for Option<T> {
    fn context<C>(self, context: C) -> Result<T>
    where
        C: Display + Send + Sync + 'static,
    {
        self.ok_or_else(|| Error::absent(context))
    }

    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.ok_or_else(|| Error::absent(context()))
    }
}

/// Errors [`Context`] accepts: any standard error and an [`Error`].
pub trait IntoError: sealed::SealedError {
    #[doc(hidden)]
    fn into_error(self) -> Error;

    /// `self` under `context`, built in one step for a standard error.
    #[doc(hidden)]
    fn into_error_under<C>(self, context: C) -> Error
    where
        C: Display + Send + Sync + 'static;
}

impl<E> IntoError for E
where
    E: StdError + Send + Sync + 'static,
{
    fn into_error(self) -> Error {
        Error::new(self)
    }

    fn into_error_under<C>(self, context: C) -> Error
    where
        C: Display + Send + Sync + 'static,
    {
        Error::from_source_under(Failure(self), Some(ContextRepr::of(context)))
    }
}

impl IntoError for Error {
    fn into_error(self) -> Error {
        self
    }

    fn into_error_under<C>(self, context: C) -> Error
    where
        C: Display + Send + Sync + 'static,
    {
        self.context(context)
    }
}

mod sealed {
    use super::{Error, IntoError, StdError};

    /// Closes [`super::Context`] to `Result` and `Option`.
    pub trait Sealed {}

    impl<T, E: IntoError> Sealed for Result<T, E> {}
    impl<T> Sealed for Option<T> {}

    /// Closes [`super::IntoError`] to standard errors and [`Error`].
    pub trait SealedError {}

    impl<E> SealedError for E where E: StdError + Send + Sync + 'static {}
    impl SealedError for Error {}
}

/// A context that is a `&'static str` or a `String`, the common cases, kept
/// without an allocation of its own. Downcasts find the original type.
enum Text {
    Static(&'static str),
    Owned(String),
}

impl Text {
    /// `value` as text when it is a `&'static str` or a `String`.
    fn of<T: 'static>(value: T) -> Result<Self, T> {
        let mut slot = Some(value);
        let any: &mut dyn Any = &mut slot;
        let text = if any.is::<Option<&'static str>>() {
            any.downcast_mut::<Option<&'static str>>()
                .and_then(Option::take)
                .map(Self::Static)
        } else {
            any.downcast_mut::<Option<String>>()
                .and_then(Option::take)
                .map(Self::Owned)
        };
        match (text, slot) {
            (Some(text), _) => Ok(text),
            (None, Some(value)) => Err(value),
            (None, None) => unreachable!("a value is taken only when it becomes text"),
        }
    }

    const fn as_str(&self) -> &str {
        match self {
            Self::Static(text) => text,
            Self::Owned(text) => text.as_str(),
        }
    }
}

impl Text {
    const fn value_type(&self) -> TypeId {
        match self {
            Self::Static(_) => TypeId::of::<&'static str>(),
            Self::Owned(_) => TypeId::of::<String>(),
        }
    }

    fn value(&self) -> &dyn Any {
        match self {
            Self::Static(text) => text,
            Self::Owned(text) => text,
        }
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        match self {
            Self::Static(text) => text,
            Self::Owned(text) => text,
        }
    }

    fn into_value(self) -> Box<dyn Any> {
        match self {
            Self::Static(text) => Box::new(text),
            Self::Owned(text) => Box::new(text),
        }
    }
}

impl Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(self.as_str(), f)
    }
}

impl Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(self.as_str(), f)
    }
}

/// A context layer's value: text, or any other displayable value, boxed.
enum ContextRepr {
    Text(Text),
    Boxed(Box<dyn ContextValue>),
}

impl ContextRepr {
    fn of<C>(context: C) -> Self
    where
        C: Display + Send + Sync + 'static,
    {
        match Text::of(context) {
            Ok(text) => Self::Text(text),
            Err(context) => Self::Boxed(Box::new(Contextual(context))),
        }
    }

    fn value_type(&self) -> TypeId {
        match self {
            Self::Text(text) => text.value_type(),
            Self::Boxed(context) => context.value_type(),
        }
    }

    fn value(&self) -> &dyn Any {
        match self {
            Self::Text(text) => text.value(),
            Self::Boxed(context) => context.value(),
        }
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        match self {
            Self::Text(text) => text.value_mut(),
            Self::Boxed(context) => context.value_mut(),
        }
    }

    fn into_value(self) -> Box<dyn Any> {
        match self {
            Self::Text(text) => text.into_value(),
            Self::Boxed(context) => context.into_value(),
        }
    }
}

impl Display for ContextRepr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => Display::fmt(text, f),
            Self::Boxed(context) => Display::fmt(&**context, f),
        }
    }
}

/// What a source is made of: a standard error, a message, or the context of a
/// `None`. Each kind is stored in its layer's allocation.
trait SourceObject: Send + Sync + 'static {
    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static);
    /// The type of [`SourceObject::value`], known without a virtual call.
    fn value_type(&self) -> TypeId;
    /// The value `downcast` finds: the wrapped error or message.
    fn value(&self) -> &dyn Any;
    fn value_mut(&mut self) -> &mut dyn Any;
    fn into_value(self) -> Box<dyn Any>;
    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}

struct Failure<E>(E);

impl<E> SourceObject for Failure<E>
where
    E: StdError + Send + Sync + 'static,
{
    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        &self.0
    }

    fn value_type(&self) -> TypeId {
        TypeId::of::<E>()
    }

    fn value(&self) -> &dyn Any {
        &self.0
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_value(self) -> Box<dyn Any> {
        Box::new(self.0)
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

struct BoxedSource(Box<dyn StdError + Send + Sync + 'static>);

impl SourceObject for BoxedSource {
    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        &*self.0
    }

    fn value_type(&self) -> TypeId {
        TypeId::of::<Box<dyn StdError + Send + Sync + 'static>>()
    }

    fn value(&self) -> &dyn Any {
        &self.0
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_value(self) -> Box<dyn Any> {
        Box::new(self.0)
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

struct Message<M>(M);

impl<M: Display> Display for Message<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<M: Debug> Debug for Message<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

impl<M: Display + Debug> StdError for Message<M> {}

impl<M> SourceObject for Message<M>
where
    M: Display + Debug + Send + Sync + 'static,
{
    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn value_type(&self) -> TypeId {
        TypeId::of::<M>()
    }

    fn value(&self) -> &dyn Any {
        &self.0
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_value(self) -> Box<dyn Any> {
        Box::new(self.0)
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

/// The context given for a `None`: shown with `Display` in every form.
struct Absent<C>(C);

impl<C: Display> Display for Absent<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<C: Display> Debug for Absent<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<C: Display> StdError for Absent<C> {}

impl<C> SourceObject for Absent<C>
where
    C: Display + Send + Sync + 'static,
{
    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn value_type(&self) -> TypeId {
        TypeId::of::<C>()
    }

    fn value(&self) -> &dyn Any {
        &self.0
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_value(self) -> Box<dyn Any> {
        Box::new(self.0)
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// A context value, kept as its own type so `downcast` finds it.
trait ContextValue: Display + Send + Sync + 'static {
    fn value_type(&self) -> TypeId;
    fn value(&self) -> &dyn Any;
    fn value_mut(&mut self) -> &mut dyn Any;
    fn into_value(self: Box<Self>) -> Box<dyn Any>;
}

struct Contextual<C>(C);

impl<C: Display> Display for Contextual<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<C> ContextValue for Contextual<C>
where
    C: Display + Send + Sync + 'static,
{
    fn value_type(&self) -> TypeId {
        TypeId::of::<C>()
    }

    fn value(&self) -> &dyn Any {
        &self.0
    }

    fn value_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_value(self: Box<Self>) -> Box<dyn Any> {
        Box::new(self.0)
    }
}

/// One allocation of an [`Error`], reached through [`ThinBox`]: the source
/// with the first context added to it ([`SourceLayer`]), or each later context
/// over the error below ([`ContextLayer`]).
trait Layer: Send + Sync + 'static {
    /// The outermost cause in this layer.
    fn head(&self) -> &(dyn StdError + Send + Sync + 'static);

    /// The empty context slot a new context fills instead of adding a layer.
    fn free_context(&mut self) -> Option<&mut Option<ContextRepr>>;

    fn backtrace(&self) -> &Backtrace;

    /// The outermost context value or source whose type is `target`.
    fn find(&self, target: TypeId) -> Option<&dyn Any>;

    fn find_mut(&mut self, target: TypeId) -> Option<&mut dyn Any>;

    /// Takes out what [`Layer::find`] finds, dropping the rest.
    fn take(self: Box<Self>, target: TypeId) -> Option<Box<dyn Any>>;

    /// `{:#?}`: each context over the structure below it, down to the source.
    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}

/// A source and the first context added to it.
struct SourceLayer<O> {
    context: Option<ContextRepr>,
    backtrace: Backtrace,
    object: O,
}

impl<O: SourceObject> Layer for SourceLayer<O> {
    fn head(&self) -> &(dyn StdError + Send + Sync + 'static) {
        if self.context.is_some() {
            self
        } else {
            self.object.as_error()
        }
    }

    fn free_context(&mut self) -> Option<&mut Option<ContextRepr>> {
        self.context.is_none().then_some(&mut self.context)
    }

    fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }

    fn find(&self, target: TypeId) -> Option<&dyn Any> {
        if let Some(context) = self
            .context
            .as_ref()
            .filter(|context| context.value_type() == target)
        {
            return Some(context.value());
        }
        (self.object.value_type() == target).then(|| self.object.value())
    }

    fn find_mut(&mut self, target: TypeId) -> Option<&mut dyn Any> {
        if let Some(context) = self
            .context
            .as_mut()
            .filter(|context| context.value_type() == target)
        {
            return Some(context.value_mut());
        }
        (self.object.value_type() == target).then(|| self.object.value_mut())
    }

    fn take(self: Box<Self>, target: TypeId) -> Option<Box<dyn Any>> {
        let Self {
            context, object, ..
        } = *self;
        if let Some(context) = context.filter(|context| context.value_type() == target) {
            return Some(context.into_value());
        }
        (object.value_type() == target).then(|| object.into_value())
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(context) = &self.context else {
            return self.object.fmt_structure(f);
        };
        f.debug_struct("Error")
            .field("context", &Quoted(context))
            .field(
                "source",
                &Structure(|f: &mut fmt::Formatter<'_>| self.object.fmt_structure(f)),
            )
            .finish()
    }
}

/// The chain item for the layer's context, whose `source()` is the source.
/// ([`Layer::head`] hands it out only when the context is set.)
impl<O: SourceObject> Display for SourceLayer<O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.context {
            Some(context) => Display::fmt(context, f),
            None => Display::fmt(self.object.as_error(), f),
        }
    }
}

impl<O: SourceObject> Debug for SourceLayer<O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_structure(f)
    }
}

impl<O: SourceObject> StdError for SourceLayer<O> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        if self.context.is_some() {
            Some(self.object.as_error())
        } else {
            self.object.as_error().source()
        }
    }
}

/// A context added over an error that already has one.
struct ContextLayer {
    context: ContextRepr,
    below: Error,
}

impl Layer for ContextLayer {
    fn head(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn free_context(&mut self) -> Option<&mut Option<ContextRepr>> {
        None
    }

    fn backtrace(&self) -> &Backtrace {
        self.below.backtrace()
    }

    fn find(&self, target: TypeId) -> Option<&dyn Any> {
        if self.context.value_type() == target {
            Some(self.context.value())
        } else {
            self.below.layer.get().find(target)
        }
    }

    fn find_mut(&mut self, target: TypeId) -> Option<&mut dyn Any> {
        if self.context.value_type() == target {
            Some(self.context.value_mut())
        } else {
            self.below.layer.get_mut().find_mut(target)
        }
    }

    fn take(self: Box<Self>, target: TypeId) -> Option<Box<dyn Any>> {
        let Self { context, below } = *self;
        if context.value_type() == target {
            Some(context.into_value())
        } else {
            below.layer.take().take(target)
        }
    }

    fn fmt_structure(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("context", &Quoted(&self.context))
            .field(
                "source",
                &Structure(|f: &mut fmt::Formatter<'_>| self.below.fmt_structure(f)),
            )
            .finish()
    }
}

/// The chain item for this context, whose `source()` is the layer below.
impl Display for ContextLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.context, f)
    }
}

impl Debug for ContextLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_structure(f)
    }
}

impl StdError for ContextLayer {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.below.head())
    }
}

/// What lies below a layer's context, rendered as its structure whatever the
/// formatter's flags.
struct Structure<F>(F);

impl<F> Debug for Structure<F>
where
    F: Fn(&mut fmt::Formatter<'_>) -> fmt::Result,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (self.0)(f)
    }
}

/// A context's `Display` text as a quoted, escaped string.
struct Quoted<'a>(&'a dyn Display);

impl Debug for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('"')?;
        write!(Escaped(f), "{}", self.0)?;
        f.write_char('"')
    }
}

struct Escaped<'a, 'b>(&'a mut fmt::Formatter<'b>);

impl fmt::Write for Escaped<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        Display::fmt(&s.escape_debug(), self.0)
    }
}

/// Writes one `Caused by:` entry, indenting its continuation lines.
struct Indented<'a, 'b> {
    inner: &'a mut fmt::Formatter<'b>,
    number: Option<usize>,
    started: bool,
}

impl fmt::Write for Indented<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for (index, line) in s.split('\n').enumerate() {
            if !self.started {
                self.started = true;
                match self.number {
                    Some(number) => write!(self.inner, "{number: >5}: ")?,
                    None => self.inner.write_str("    ")?,
                }
            } else if index > 0 {
                self.inner.write_char('\n')?;
                if self.number.is_some() {
                    self.inner.write_str("       ")?;
                } else {
                    self.inner.write_str("    ")?;
                }
            }
            self.inner.write_str(line)?;
        }
        Ok(())
    }
}

/// Creates an [`Error`] from a format string and its arguments.
///
/// ```
/// let name = "pane";
/// let error = bmux_error::err!("unknown target {name}");
/// assert_eq!(error.to_string(), "unknown target pane");
/// ```
#[macro_export]
macro_rules! err {
    ($($format:tt)+) => {
        $crate::Error::from_args(::core::format_args!($($format)+))
    };
}

/// Returns early with an [`Error`] made by [`err!`].
#[macro_export]
macro_rules! bail {
    ($($format:tt)+) => {
        return ::core::result::Result::Err($crate::err!($($format)+))
    };
}

/// Returns early with an [`Error`] made by [`err!`] unless `condition` holds.
#[macro_export]
macro_rules! ensure {
    ($condition:expr, $($format:tt)+) => {
        if !$condition {
            $crate::bail!($($format)+);
        }
    };
}

#[cfg(test)]
mod tests;
