# bmux_start_screen

What the start screen offers and how it answers, without drawing anything: the
sessions there are, which one is chosen, what a key does, and how things move.

Scenes differ in more than their looks: each arranges the sessions its own way and
decides how one moves through them. What they share is here, and so are the promises
none may break: the first session is chosen at once and Enter goes into it, typing
finds, "always" can be reached, and a decision means the same everywhere.

- `StartScreen` holds the sessions and takes `Input`. It answers with an `Outcome`
  once somebody decided.
- `Spring` moves a value the way everything here moves. It can be given another goal
  at any time and goes on from where it is, as fast as it is, so no motion has to end
  before the next one begins.
