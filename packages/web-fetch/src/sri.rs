//! Subresource Integrity (W3C SRI): parsing metadata, choosing the strongest hashes and
//! matching bytes. SHA-256 comes from `switchy_digest`; SHA-384 and SHA-512 from
//! [`crate::sha512`].

/// An SRI hash algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Algorithm {
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl Algorithm {
    /// Parse a token (`sha256`, `sha384`, `sha512`, ASCII case-insensitive).
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "sha256" => Some(Self::Sha256),
            "sha384" => Some(Self::Sha384),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    /// The digest of `bytes`.
    #[must_use]
    pub fn digest(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => switchy_digest::sha256(bytes).to_vec(),
            Self::Sha384 => crate::sha512::sha384(bytes).to_vec(),
            Self::Sha512 => crate::sha512::sha512(bytes).to_vec(),
        }
    }
}

/// One integrity metadata item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    /// The algorithm.
    pub algorithm: Algorithm,
    /// The expected digest in base64 (or base64url).
    pub value: String,
}

/// "Parse metadata": unknown algorithms are skipped; options after `?` are ignored.
#[must_use]
pub fn parse_metadata(metadata: &str) -> Vec<Metadata> {
    metadata
        .split(['\t', '\n', '\x0C', '\r', ' '])
        .filter(|item| !item.is_empty())
        .filter_map(|item| {
            let expression = item.split('?').next().unwrap_or(item);
            let (algorithm, value) = expression.split_once('-')?;
            Some(Metadata {
                algorithm: Algorithm::parse(algorithm)?,
                value: value.to_string(),
            })
        })
        .collect()
}

/// "Get the strongest metadata from set".
#[must_use]
pub fn strongest(metadata: &[Metadata]) -> Vec<Metadata> {
    let Some(best) = metadata.iter().map(|m| m.algorithm).max() else {
        return Vec::new();
    };
    metadata
        .iter()
        .filter(|m| m.algorithm == best)
        .cloned()
        .collect()
}

fn normalize(value: &str) -> String {
    value
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect()
}

/// "Do bytes match metadataList?": true when the list has no recognized metadata.
#[must_use]
pub fn bytes_match(bytes: &[u8], metadata_list: &str) -> bool {
    let parsed = parse_metadata(metadata_list);
    if parsed.is_empty() {
        return true;
    }
    strongest(&parsed).iter().any(|item| {
        let actual = crate::base64::encode(&item.algorithm.digest(bytes));
        normalize(&actual) == normalize(&item.value)
    })
}

#[cfg(test)]
mod tests {
    use super::bytes_match;

    #[test]
    fn matches_strongest() {
        // `alert('Hello, world.');`
        let body = b"alert('Hello, world.');";
        let sha256 = "sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng=";
        let sha384 = "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO";
        assert!(bytes_match(body, sha256));
        assert!(bytes_match(body, sha384));
        assert!(bytes_match(body, &format!("{sha256} {sha384}")));
        // The strongest (sha384) wins even if sha256 is wrong.
        assert!(bytes_match(body, &format!("sha256-AAAA {sha384}")));
        assert!(!bytes_match(body, &format!("{sha256} sha384-AAAA")));
        assert!(bytes_match(body, "md5-whatever"));
        assert!(!bytes_match(b"other", sha256));
        assert!(bytes_match(
            body,
            "sha256-qznLcsROx4GACP2dm0UCKCzCG-HiZ1guq6ZZDob_Tng"
        ));
    }
}
