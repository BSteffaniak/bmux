# bmux_sandbox_meta

The records of bmux sandboxes (throwaway roots with their own configuration,
runtime and state): each root's manifest and lock, and the index of all roots
that `bmux sandbox` lists, inspects and cleans up. Whatever starts a sandbox
writes them, `bmux sandbox run` and playbooks alike.
