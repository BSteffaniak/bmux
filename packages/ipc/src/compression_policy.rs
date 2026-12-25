//! What a connection compresses.
//!
//! Each end advertises what its own policy allows for the kind of connection it has
//! ([`compression_capabilities`]); the handshake keeps what both advertised, and both read their
//! codecs from that. So either end can turn compression off, and an end that knows nothing of a
//! capability never sees it used.
//!
//! A local connection compresses nothing: copying the bytes costs less than compressing them.

use crate::compression::resolve_codec;
use crate::{
    CAPABILITY_COMPRESSION_FRAME_LZ4, CAPABILITY_COMPRESSION_FRAME_ZSTD,
    CAPABILITY_COMPRESSION_PAYLOAD_LZ4, CAPABILITY_COMPRESSION_PAYLOAD_ZSTD,
};
use bmux_attach_image_protocol::CompressionId;

/// Where the other end of a connection is. Whoever opens or accepts the connection says so: a
/// stream's type does not tell (a local one may be bridged).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLocality {
    /// This machine.
    Local,
    /// Another machine, or a stream that may lead to one, compressed as this end's policy allows.
    Remote(CompressionPolicy),
}

/// Which codec large payloads are compressed with on their own, before they are framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PayloadCompression {
    /// None: only whole frames are compressed.
    None,
    /// The best one both ends have.
    #[default]
    Auto,
    Zstd,
    Lz4,
}

/// One end's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionPolicy {
    /// Whether this end compresses anything at all.
    pub enabled: bool,
    pub payloads: PayloadCompression,
}

impl Default for CompressionPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            payloads: PayloadCompression::Auto,
        }
    }
}

/// The compression capabilities to advertise on a connection.
#[must_use]
pub fn compression_capabilities(locality: ConnectionLocality) -> Vec<String> {
    let ConnectionLocality::Remote(policy) = locality else {
        return Vec::new();
    };
    if !policy.enabled {
        return Vec::new();
    }
    let payload = |codec| match policy.payloads {
        PayloadCompression::None => false,
        PayloadCompression::Auto => true,
        PayloadCompression::Zstd => codec == CompressionId::Zstd,
        PayloadCompression::Lz4 => codec == CompressionId::Lz4,
    };
    [
        (CAPABILITY_COMPRESSION_FRAME_LZ4, CompressionId::Lz4, true),
        (CAPABILITY_COMPRESSION_FRAME_ZSTD, CompressionId::Zstd, true),
        (
            CAPABILITY_COMPRESSION_PAYLOAD_LZ4,
            CompressionId::Lz4,
            payload(CompressionId::Lz4),
        ),
        (
            CAPABILITY_COMPRESSION_PAYLOAD_ZSTD,
            CompressionId::Zstd,
            payload(CompressionId::Zstd),
        ),
    ]
    .into_iter()
    .filter(|(_, codec, allowed)| *allowed && resolve_codec(*codec).is_some())
    .map(|(capability, _, _)| capability.to_string())
    .collect()
}

/// The codec for whole frames on a connection that negotiated `capabilities`: lz4, the faster
/// one, if both ends have it.
#[must_use]
pub fn negotiated_frame_codec(capabilities: &[String]) -> CompressionId {
    first_negotiated(
        capabilities,
        [
            (CAPABILITY_COMPRESSION_FRAME_LZ4, CompressionId::Lz4),
            (CAPABILITY_COMPRESSION_FRAME_ZSTD, CompressionId::Zstd),
        ],
    )
}

/// The codec for large payloads on a connection that negotiated `capabilities`: zstd, the
/// smaller one, if both ends have it.
#[must_use]
pub fn negotiated_payload_codec(capabilities: &[String]) -> CompressionId {
    first_negotiated(
        capabilities,
        [
            (CAPABILITY_COMPRESSION_PAYLOAD_ZSTD, CompressionId::Zstd),
            (CAPABILITY_COMPRESSION_PAYLOAD_LZ4, CompressionId::Lz4),
        ],
    )
}

fn first_negotiated(
    capabilities: &[String],
    preferred: [(&str, CompressionId); 2],
) -> CompressionId {
    preferred
        .into_iter()
        .find(|(capability, codec)| {
            capabilities.iter().any(|held| held == capability) && resolve_codec(*codec).is_some()
        })
        .map_or(CompressionId::None, |(_, codec)| codec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CORE_PROTOCOL_CAPABILITIES, ProtocolContract, negotiate_protocol};

    const AUTO: CompressionPolicy = CompressionPolicy {
        enabled: true,
        payloads: PayloadCompression::Auto,
    };
    const OFF: CompressionPolicy = CompressionPolicy {
        enabled: false,
        payloads: PayloadCompression::Auto,
    };

    #[cfg(all(feature = "compression-lz4", feature = "compression-zstd"))]
    fn policy(payloads: PayloadCompression) -> CompressionPolicy {
        CompressionPolicy {
            enabled: true,
            payloads,
        }
    }

    /// The (frame, payload) codecs two ends agree on.
    fn agreed(client: &[String], server: &[String]) -> (CompressionId, CompressionId) {
        let contract = |extra: &[String]| {
            let core = CORE_PROTOCOL_CAPABILITIES.iter().map(ToString::to_string);
            ProtocolContract::current(core.chain(extra.iter().cloned()).collect())
        };
        let negotiated = negotiate_protocol(
            &contract(client),
            &contract(server),
            CORE_PROTOCOL_CAPABILITIES,
        )
        .unwrap()
        .capabilities;
        (
            negotiated_frame_codec(&negotiated),
            negotiated_payload_codec(&negotiated),
        )
    }

    fn remote(policy: CompressionPolicy) -> Vec<String> {
        compression_capabilities(ConnectionLocality::Remote(policy))
    }

    /// What a build before this policy advertised on every connection.
    fn older_peer() -> Vec<String> {
        [
            CAPABILITY_COMPRESSION_PAYLOAD_ZSTD,
            crate::CAPABILITY_COMPRESSION_TRANSPORT_ZSTD,
            CAPABILITY_COMPRESSION_PAYLOAD_LZ4,
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn a_local_connection_compresses_nothing_whatever_the_other_end_says() {
        let local = compression_capabilities(ConnectionLocality::Local);
        assert_eq!(local, Vec::<String>::new());
        for other in [remote(AUTO), older_peer()] {
            let none = (CompressionId::None, CompressionId::None);
            assert_eq!(agreed(&local, &other), none);
            assert_eq!(agreed(&other, &local), none);
        }
    }

    #[test]
    fn either_end_turns_compression_off() {
        let none = (CompressionId::None, CompressionId::None);
        assert_eq!(agreed(&remote(OFF), &remote(AUTO)), none);
        assert_eq!(agreed(&remote(AUTO), &remote(OFF)), none);
    }

    #[cfg(all(feature = "compression-lz4", feature = "compression-zstd"))]
    #[test]
    fn remote_ends_agree_on_the_codecs_both_allow() {
        use CompressionId::{Lz4, None, Zstd};
        let agree = |client, server| agreed(&remote(policy(client)), &remote(policy(server)));
        let (auto, zstd, lz4, none) = (
            PayloadCompression::Auto,
            PayloadCompression::Zstd,
            PayloadCompression::Lz4,
            PayloadCompression::None,
        );
        assert_eq!(agree(auto, auto), (Lz4, Zstd));
        assert_eq!(agree(auto, lz4), (Lz4, Lz4));
        assert_eq!(agree(zstd, auto), (Lz4, Zstd));
        assert_eq!(agree(zstd, lz4), (Lz4, None));
        assert_eq!(agree(auto, none), (Lz4, None));
    }

    #[cfg(all(feature = "compression-lz4", feature = "compression-zstd"))]
    #[test]
    fn an_older_peer_gets_plain_frames_and_the_payload_codecs_it_reads() {
        let expected = (CompressionId::None, CompressionId::Zstd);
        assert_eq!(agreed(&older_peer(), &remote(AUTO)), expected);
        assert_eq!(agreed(&remote(AUTO), &older_peer()), expected);
    }

    /// A build without a codec neither advertises nor picks it.
    #[cfg(not(any(feature = "compression-lz4", feature = "compression-zstd")))]
    #[test]
    fn codecs_not_compiled_in_are_never_agreed_on() {
        assert_eq!(remote(AUTO), Vec::<String>::new());
        assert_eq!(negotiated_payload_codec(&older_peer()), CompressionId::None);
    }
}
