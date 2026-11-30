# bmux_deflate

DEFLATE compression and decompression for BMUX, with the zlib and gzip
framings and their CRC-32 and Adler-32 checksums. Decompression is bounded by
a caller-supplied output limit and resumable, so callers can poll for
cancellation between steps.
