# bmux Feedback

Give Bcode feedback about what is on screen: press `shift+b` in runtime mode, or
pick
"bmux Feedback: Give feedback about what's on screen" in the command palette.
Both open the
same "Give feedback" prompt; that is the only way to give feedback. Write what's
wrong or what
you would change and press Submit.

Submitting saves the feedback to Bcode's feedback list (`bcode feedback list`)
with facts
about the focused pane, and asks Bcode's intake session to triage it. While it
triages, the
intake agent may attach the span of bmux's rolling recording that shows the
problem; typed
input is never attached. Cancelling the prompt sends nothing.

After you submit, a "Sending feedback…" notice stays up until the outcome is
known, then a
notification gives the item's id and where triage stands:

* `Feedback fb-N saved · triage running`: Bcode is triaging it now.
* `Feedback fb-N saved · triage queued`: Bcode could not start yet and keeps retrying on its
  own, even after bmux closes or Bcode restarts.
* `Feedback fb-N saved · triage blocked`: run `bcode feedback triage fb-N` to try again.
* `Feedback not saved`: nothing was recorded; give the feedback again (the text is kept in the
  bmux server log).

`bcode feedback show fb-N` and `bcode feedback inbox` show where each item
stands.

The plugin's `submit` and `discard` commands only deliver the prompt's answer to
the bmux
server; they are internal and are not listed in the command palette.

Bcode is reached through its session bridge and only once feedback is given. By
default it
runs inside the bmux server (the `embedded-bcode` feature) and keeps sessions in
the user's
Bcode store; an installed Bcode is used instead when one is named or selected.
Loaded as a dynamic library, the plugin has no embedded Bcode and uses an
installed one, whose session bridge it runs as a child process.
Settings:

```toml
[plugins.settings."bmux.feedback"]
runtime = "auto"                # auto | installed | embedded
auto_preference = "embedded"    # what auto uses when no Bcode is named
bcode = "/path/to/bcode"        # BCODE_BIN outranks it
max_capture_seconds = 120
```

Disable it with `plugins.disabled = ["bmux.feedback"]`.
