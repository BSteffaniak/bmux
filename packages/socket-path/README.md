# BMUX socket path

Unix socket addresses for socket paths of any length. A path that fits the
platform's `sun_path` is used as is; a longer one is reached through a short,
deterministic alias in a private per-user directory, so binder and connector
agree without coordinating. See the crate documentation for details.
