# bmux_attach_token_state

A host's attach tokens as an activation port, in both packaging modes.

The server owns the token manager and offers it to every activation;
the plugin that runs attach streams takes it with
`AttachTokenPort::for_activation`.
