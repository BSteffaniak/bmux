# BMUX feeds

Things that change, as streams of their changes.

An application that shows remote state should hear about changes, not go
looking for them. Many servers push only some of what they know, and the rest
has to be asked about again and again. This crate keeps that difference out of
the application: a client offers each thing as a `Feed`, and decides behind it
whether changes are pushed, polled for, or both.

- `Attention` is the consumer's side: whether anyone is looking, how soon
  changes should be known, and "check now".
- `snapshots` makes a feed of something that is fetched whole. It says what the
  thing is, then only what it becomes.
- `Pushes` are what a server volunteers. With them a feed looks as soon as
  something happens, and otherwise only now and then in case one was missed.
  `reconnecting` keeps such a connection open.
- `Wakes` is the schedule beneath all of it, for feeds that need their own loop.

```rust
use std::time::Duration;
use bmux_feeds::{Attention, Feed, snapshots};

# #[derive(Clone)] struct Client;
# impl Client { async fn orders(&self) -> Result<Vec<u32>, std::io::Error> { Ok(vec![]) } }
impl Client {
    /// The open orders. Nothing pushes them today; when something does, it
    /// goes in place of `None`, and no consumer notices.
    fn orders_feed(&self, attention: &Attention) -> Feed<Result<Vec<u32>, std::io::Error>> {
        let client = self.clone();
        snapshots(attention, None, move || {
            let client = client.clone();
            async move { client.orders().await }
        })
    }
}

let attention = Attention::new(Duration::from_secs(15));
let orders = Client.orders_feed(&attention);
attention.set_looking(false); // the window went to the background
attention.check();            // someone pressed refresh
# drop(orders);
```

Timers and channels are `switchy_async`'s, so a feed runs on whichever backend
the application uses.
