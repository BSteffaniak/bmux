//! DOM errors, mapping to `DOMException` names (and the few `TypeError`s the DOM throws).

use std::fmt;

/// An error a DOM algorithm throws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DomError {
    /// `IndexSizeError`: an offset or index is out of range.
    IndexSize,
    /// `HierarchyRequestError`: the operation would yield an incorrect node tree.
    HierarchyRequest,
    /// `WrongDocumentError`: the object is in the wrong document.
    WrongDocument,
    /// `InvalidCharacterError`: a string contains invalid characters.
    InvalidCharacter,
    /// `NoModificationAllowedError`: the object cannot be modified.
    NoModificationAllowed,
    /// `NotFoundError`: the object cannot be found here.
    NotFound,
    /// `NotSupportedError`: the operation is not supported.
    NotSupported,
    /// `InUseAttributeError`: the attribute is in use by another element.
    InUseAttribute,
    /// `InvalidStateError`: the object is in an invalid state.
    InvalidState,
    /// `SyntaxError`: the string did not match the expected pattern.
    Syntax,
    /// `InvalidModificationError`: the object cannot be modified in this way.
    InvalidModification,
    /// `NamespaceError`: the operation is not allowed by Namespaces in XML.
    Namespace,
    /// `InvalidNodeTypeError`: the node is of the wrong type for this operation.
    InvalidNodeType,
    /// A JavaScript `TypeError` with a short reason.
    Type(&'static str),
    /// The node id is stale (its node was freed) or names no node of this arena. Script
    /// bindings never see this: script-held nodes are kept alive.
    StaleNode,
}

impl DomError {
    /// The `DOMException` name (`"TypeError"` for [`DomError::Type`]).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::IndexSize => "IndexSizeError",
            Self::HierarchyRequest => "HierarchyRequestError",
            Self::WrongDocument => "WrongDocumentError",
            Self::InvalidCharacter => "InvalidCharacterError",
            Self::NoModificationAllowed => "NoModificationAllowedError",
            Self::NotFound | Self::StaleNode => "NotFoundError",
            Self::NotSupported => "NotSupportedError",
            Self::InUseAttribute => "InUseAttributeError",
            Self::InvalidState => "InvalidStateError",
            Self::Syntax => "SyntaxError",
            Self::InvalidModification => "InvalidModificationError",
            Self::Namespace => "NamespaceError",
            Self::InvalidNodeType => "InvalidNodeTypeError",
            Self::Type(_) => "TypeError",
        }
    }

    /// The legacy `DOMException.code` (0 for errors without one).
    #[must_use]
    pub const fn code(self) -> u16 {
        match self {
            Self::IndexSize => 1,
            Self::HierarchyRequest => 3,
            Self::WrongDocument => 4,
            Self::InvalidCharacter => 5,
            Self::NoModificationAllowed => 7,
            Self::NotFound | Self::StaleNode => 8,
            Self::NotSupported => 9,
            Self::InUseAttribute => 10,
            Self::InvalidState => 11,
            Self::Syntax => 12,
            Self::InvalidModification => 13,
            Self::Namespace => 14,
            Self::InvalidNodeType => 24,
            Self::Type(_) => 0,
        }
    }

    /// Whether this is a `DOMException` (rather than a `TypeError`).
    #[must_use]
    pub const fn is_dom_exception(self) -> bool {
        !matches!(self, Self::Type(_))
    }
}

impl fmt::Display for DomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(reason) => write!(f, "TypeError: {reason}"),
            Self::StaleNode => f.write_str("NotFoundError: stale node id"),
            other => f.write_str(other.name()),
        }
    }
}

impl std::error::Error for DomError {}

/// A DOM result.
pub type DomResult<T> = Result<T, DomError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_codes() {
        assert_eq!(DomError::HierarchyRequest.name(), "HierarchyRequestError");
        assert_eq!(DomError::HierarchyRequest.code(), 3);
        assert_eq!(DomError::InvalidNodeType.code(), 24);
        assert!(!DomError::Type("x").is_dom_exception());
        assert_eq!(DomError::Type("bad").to_string(), "TypeError: bad");
    }
}
