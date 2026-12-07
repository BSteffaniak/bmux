//! Which attached client sizes a session's panes.
//!
//! A session has one layout and one PTY size per pane, but several clients can
//! be attached to it from terminals of different sizes. Every client that may
//! resize the session reports its terminal's viewport; the session then sizes
//! itself from one of those reports, chosen by the [`SizingPolicy`]:
//!
//! - `latest` (default): the client that most recently interacted with the
//!   session owns its size. Attaching, focusing or zooming a pane, an explicit
//!   claim, or resizing a focused terminal take ownership at once. Typing takes
//!   it only once the current owner has been idle for the typing hold, so two
//!   people typing at once do not resize the programs on every keystroke.
//! - `first`: the earliest attached client that still reports a viewport.
//! - `largest` / `smallest`: the largest or smallest content area on each
//!   axis across every reporting client.
//!
//! A report alone never moves ownership: background resynchronization re-sends
//! a client's size without stealing the session from the client using it.
//! When the owner detaches, the most recently active remaining client takes
//! over; with no reports left the session keeps its last size.
use bmux_pane_runtime_state::AttachViewport;
use bmux_session_models::ClientId;
use std::collections::BTreeMap;
use std::time::Duration;
use switchy_time::Instant;

/// How long the owner must be idle before another client's typing takes the
/// session's size.
pub(crate) const DEFAULT_TYPING_HOLD: Duration = Duration::from_millis(400);

/// Longest client label kept, in characters.
pub(crate) const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SizingPolicy {
    #[default]
    Latest,
    First,
    Largest,
    Smallest,
}

impl SizingPolicy {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "latest" => Ok(Self::Latest),
            "first" => Ok(Self::First),
            "largest" => Ok(Self::Largest),
            "smallest" => Ok(Self::Smallest),
            other => Err(format!(
                "pane runtime `viewport.sizing` must be one of latest, first, largest, smallest; got `{other}`"
            )),
        }
    }
}

/// `[plugins.settings."bmux.pane_runtime".viewport]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewportSettings {
    pub policy: SizingPolicy,
    pub typing_hold: Duration,
}

impl Default for ViewportSettings {
    fn default() -> Self {
        Self {
            policy: SizingPolicy::Latest,
            typing_hold: DEFAULT_TYPING_HOLD,
        }
    }
}

impl ViewportSettings {
    /// Parse the plugin's `viewport` settings table.
    ///
    /// # Errors
    /// Rejects unknown keys and values of the wrong type or range.
    pub(crate) fn parse(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let Some(table) = settings.and_then(|settings| settings.get("viewport")) else {
            return Ok(parsed);
        };
        let table = table
            .as_table()
            .ok_or("pane runtime `viewport` settings must be a table")?;
        for (key, value) in table {
            match key.as_str() {
                "sizing" => {
                    let value = value
                        .as_str()
                        .ok_or("pane runtime `viewport.sizing` must be a string")?;
                    parsed.policy = SizingPolicy::parse(value)?;
                }
                "typing_hold_ms" => {
                    let millis = value
                        .as_integer()
                        .and_then(|value| u64::try_from(value).ok())
                        .filter(|value| *value <= 60_000)
                        .ok_or(
                            "pane runtime `viewport.typing_hold_ms` must be an integer from 0 to 60000",
                        )?;
                    parsed.typing_hold = Duration::from_millis(millis);
                }
                other => {
                    return Err(format!("unknown pane runtime `viewport` setting `{other}`"));
                }
            }
        }
        Ok(parsed)
    }
}

/// What a client did to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interaction {
    /// Attaching, focusing or zooming a pane, resizing a focused terminal or
    /// an explicit claim: takes ownership at once.
    Claim,
    /// Input to a pane: takes ownership once the owner has been idle for the
    /// typing hold.
    Typing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Report {
    pub viewport: AttachViewport,
    pub cell_pixels: (u16, u16),
    /// Order in which clients first reported; the `first` policy's key.
    order: u64,
}

/// The result of sizing: the viewport the session should use and the report
/// whose cell pixel size applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sizing {
    pub viewport: AttachViewport,
    pub cell_pixels: (u16, u16),
    /// The client whose report decides the size, when one client does
    /// (`latest` and `first`).
    pub sized_by: Option<ClientId>,
}

/// Per-session sizing state.
#[derive(Debug, Default)]
pub(crate) struct ViewportSizing {
    reports: BTreeMap<ClientId, Report>,
    /// Clients by most recent interaction, most recent first.
    recent: Vec<ClientId>,
    owner: Option<ClientId>,
    owner_active_at: Option<Instant>,
    /// Clients that attached and take ownership with their first report.
    pending_claims: Vec<ClientId>,
    next_order: u64,
}

impl ViewportSizing {
    pub(crate) const fn owner(&self) -> Option<ClientId> {
        self.owner
    }

    pub(crate) fn report(&self, client: ClientId) -> Option<&Report> {
        self.reports.get(&client)
    }

    /// A client attached (or switched into) this session: its first report
    /// claims the session.
    pub(crate) fn attached(&mut self, client: ClientId) {
        if !self.pending_claims.contains(&client) {
            self.pending_claims.push(client);
        }
    }

    /// Record a client's viewport. Ownership moves only for a client that just
    /// attached, or when nobody owns the session yet.
    pub(crate) fn record(
        &mut self,
        client: ClientId,
        viewport: AttachViewport,
        cell_pixels: (u16, u16),
        now: Instant,
    ) {
        let order = if let Some(report) = self.reports.get(&client) {
            report.order
        } else {
            let order = self.next_order;
            self.next_order += 1;
            order
        };
        let cell_pixels = if cell_pixels.0 > 0 && cell_pixels.1 > 0 {
            cell_pixels
        } else {
            self.reports
                .get(&client)
                .map_or((0, 0), |report| report.cell_pixels)
        };
        self.reports.insert(
            client,
            Report {
                viewport,
                cell_pixels,
                order,
            },
        );
        if let Some(index) = self.pending_claims.iter().position(|c| *c == client) {
            self.pending_claims.remove(index);
            self.take(client, now);
        } else if self.owner.is_none() {
            self.take(client, now);
        }
    }

    /// A client interacted with the session. Returns whether ownership moved.
    pub(crate) fn interact(
        &mut self,
        client: ClientId,
        interaction: Interaction,
        now: Instant,
        typing_hold: Duration,
    ) -> bool {
        if !self.reports.contains_key(&client) {
            // A client that cannot size the session (view-only, or not yet
            // reported) never owns it.
            return false;
        }
        if self.owner == Some(client) {
            self.owner_active_at = Some(now);
            self.touch(client);
            return false;
        }
        let takes = match interaction {
            Interaction::Claim => true,
            Interaction::Typing => self.owner_active_at.is_none_or(|active| {
                now.checked_duration_since(active)
                    .is_none_or(|idle| idle >= typing_hold)
            }),
        };
        if takes {
            self.take(client, now);
        } else {
            self.touch(client);
        }
        takes
    }

    /// Whether typing by `client` now could change anything: it may take the
    /// session, or it owns it and its activity is due a refresh (at most
    /// twice per hold, so the owner's every keystroke need not write).
    pub(crate) fn typing_matters(
        &self,
        client: ClientId,
        now: Instant,
        typing_hold: Duration,
    ) -> bool {
        if !self.reports.contains_key(&client) {
            return false;
        }
        if self.owner != Some(client) {
            return true;
        }
        self.owner_active_at.is_none_or(|active| {
            now.checked_duration_since(active)
                .is_none_or(|idle| idle >= typing_hold / 2)
        })
    }

    /// A client detached: forget it and hand ownership to the most recently
    /// active remaining client.
    pub(crate) fn detached(&mut self, client: ClientId) {
        self.reports.remove(&client);
        self.recent.retain(|c| *c != client);
        self.pending_claims.retain(|c| *c != client);
        if self.owner == Some(client) {
            self.owner = self
                .recent
                .iter()
                .copied()
                .find(|c| self.reports.contains_key(c))
                .or_else(|| {
                    self.reports
                        .iter()
                        .min_by_key(|(_, report)| report.order)
                        .map(|(client, _)| *client)
                });
            // The new owner was not using the session: anyone may take it.
            self.owner_active_at = None;
        }
    }

    /// The size the session should have, or `None` to keep its current one.
    pub(crate) fn resolve(&self, policy: SizingPolicy) -> Option<Sizing> {
        match policy {
            SizingPolicy::Latest => self.single(self.owner?),
            SizingPolicy::First => {
                let (client, _) = self.reports.iter().min_by_key(|(_, r)| r.order)?;
                self.single(*client)
            }
            SizingPolicy::Largest => self.combined(Iterator::max),
            SizingPolicy::Smallest => self.combined(Iterator::min),
        }
    }

    fn single(&self, client: ClientId) -> Option<Sizing> {
        let report = self.reports.get(&client)?;
        Some(Sizing {
            viewport: report.viewport,
            cell_pixels: report.cell_pixels,
            sized_by: Some(client),
        })
    }

    /// Combine every report's content area per axis; the chrome insets and
    /// cell pixels come from the owner (or the earliest report).
    fn combined(&self, pick: fn(std::vec::IntoIter<u16>) -> Option<u16>) -> Option<Sizing> {
        let base = self
            .owner
            .and_then(|owner| self.reports.get(&owner))
            .or_else(|| self.reports.values().min_by_key(|report| report.order))?;
        let regions = self
            .reports
            .values()
            .map(|report| report.viewport.content_region())
            .collect::<Vec<_>>();
        let cols = pick(
            regions
                .iter()
                .map(|region| region.cols)
                .collect::<Vec<_>>()
                .into_iter(),
        )?;
        let rows = pick(
            regions
                .iter()
                .map(|region| region.rows)
                .collect::<Vec<_>>()
                .into_iter(),
        )?;
        let insets = base.viewport;
        let viewport = AttachViewport::normalized(
            cols.saturating_add(insets.left_inset)
                .saturating_add(insets.right_inset),
            rows.saturating_add(insets.top_inset)
                .saturating_add(insets.bottom_inset),
            insets.top_inset,
            insets.right_inset,
            insets.bottom_inset,
            insets.left_inset,
        );
        Some(Sizing {
            viewport,
            cell_pixels: base.cell_pixels,
            sized_by: None,
        })
    }

    fn take(&mut self, client: ClientId, now: Instant) {
        self.owner = Some(client);
        self.owner_active_at = Some(now);
        self.touch(client);
    }

    fn touch(&mut self, client: ClientId) {
        self.recent.retain(|c| *c != client);
        self.recent.insert(0, client);
    }
}

/// Keep a client-supplied label printable and short: it is shown on other
/// clients' terminals.
pub(crate) fn sanitize_label(label: &str) -> Option<String> {
    let cleaned = label
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect::<String>();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_uuid::Uuid;

    fn client(n: u128) -> ClientId {
        ClientId(Uuid::from_u128(n))
    }

    fn view(cols: u16, rows: u16) -> AttachViewport {
        AttachViewport::normalized(cols, rows, 0, 0, 0, 0)
    }

    const HOLD: Duration = Duration::from_millis(400);

    #[test]
    fn first_report_owns_an_unowned_session() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), now);
        sizing.record(client(2), view(80, 24), (0, 0), now);
        assert_eq!(sizing.owner(), Some(client(1)));
        let resolved = sizing.resolve(SizingPolicy::Latest).unwrap();
        assert_eq!((resolved.viewport.cols, resolved.viewport.rows), (120, 40));
        assert_eq!(resolved.sized_by, Some(client(1)));
    }

    #[test]
    fn a_report_does_not_move_ownership_but_attaching_does() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), now);
        sizing.record(client(2), view(80, 24), (0, 0), now);
        // Background resync re-sends client 2's size.
        sizing.record(client(2), view(80, 24), (0, 0), now);
        assert_eq!(sizing.owner(), Some(client(1)));
        sizing.attached(client(2));
        sizing.record(client(2), view(80, 24), (0, 0), now);
        assert_eq!(sizing.owner(), Some(client(2)));
        // The pending claim is spent.
        sizing.interact(client(1), Interaction::Claim, now, HOLD);
        sizing.record(client(2), view(81, 24), (0, 0), now);
        assert_eq!(sizing.owner(), Some(client(1)));
    }

    #[test]
    fn claims_move_ownership_at_once() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), now);
        sizing.record(client(2), view(80, 24), (0, 0), now);
        assert!(sizing.interact(client(2), Interaction::Claim, now, HOLD));
        assert_eq!(sizing.owner(), Some(client(2)));
        assert!(!sizing.interact(client(2), Interaction::Claim, now, HOLD));
    }

    #[test]
    fn typing_waits_for_the_owner_to_be_idle() {
        let start = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), start);
        sizing.record(client(2), view(80, 24), (0, 0), start);
        let soon = start + Duration::from_millis(100);
        assert!(!sizing.interact(client(2), Interaction::Typing, soon, HOLD));
        assert_eq!(sizing.owner(), Some(client(1)));
        // The owner keeps typing: still busy.
        let owner_typed = start + Duration::from_millis(300);
        sizing.interact(client(1), Interaction::Typing, owner_typed, HOLD);
        let still_busy = start + Duration::from_millis(600);
        assert!(!sizing.interact(client(2), Interaction::Typing, still_busy, HOLD));
        let idle = owner_typed + HOLD;
        assert!(sizing.interact(client(2), Interaction::Typing, idle, HOLD));
        assert_eq!(sizing.owner(), Some(client(2)));
    }

    #[test]
    fn only_typing_that_can_matter_needs_a_write() {
        let start = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), start);
        sizing.record(client(2), view(80, 24), (0, 0), start);
        // The owner, just active: nothing to record.
        assert!(!sizing.typing_matters(client(1), start, HOLD));
        assert!(sizing.typing_matters(client(1), start + HOLD / 2, HOLD));
        // Another reporting client may take the session; one without a
        // report never can.
        assert!(sizing.typing_matters(client(2), start, HOLD));
        assert!(!sizing.typing_matters(client(9), start, HOLD));
    }

    #[test]
    fn clients_without_a_report_never_own() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), now);
        assert!(!sizing.interact(client(9), Interaction::Claim, now, HOLD));
        assert_eq!(sizing.owner(), Some(client(1)));
    }

    #[test]
    fn detaching_owner_hands_over_to_most_recent() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(120, 40), (0, 0), now);
        sizing.record(client(2), view(80, 24), (0, 0), now);
        sizing.record(client(3), view(100, 30), (0, 0), now);
        sizing.interact(client(3), Interaction::Claim, now, HOLD);
        sizing.interact(client(2), Interaction::Claim, now, HOLD);
        sizing.detached(client(2));
        assert_eq!(sizing.owner(), Some(client(3)));
        // The new owner was idle: typing elsewhere takes over at once.
        assert!(sizing.interact(client(1), Interaction::Typing, now, HOLD));
        sizing.detached(client(1));
        sizing.detached(client(3));
        assert_eq!(sizing.owner(), None);
        assert!(sizing.resolve(SizingPolicy::Latest).is_none());
    }

    #[test]
    fn first_policy_keeps_the_earliest_client() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(5), view(120, 40), (0, 0), now);
        sizing.record(client(1), view(80, 24), (0, 0), now);
        sizing.interact(client(1), Interaction::Claim, now, HOLD);
        let resolved = sizing.resolve(SizingPolicy::First).unwrap();
        assert_eq!(resolved.sized_by, Some(client(5)));
        sizing.detached(client(5));
        let resolved = sizing.resolve(SizingPolicy::First).unwrap();
        assert_eq!(resolved.sized_by, Some(client(1)));
    }

    #[test]
    fn largest_and_smallest_combine_content_per_axis() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        // Owner has a one-row tab bar on top.
        sizing.record(
            client(1),
            AttachViewport::normalized(100, 20, 1, 0, 0, 0),
            (0, 0),
            now,
        );
        sizing.record(client(2), view(80, 40), (0, 0), now);
        let largest = sizing.resolve(SizingPolicy::Largest).unwrap();
        assert_eq!(largest.viewport.cols, 100);
        assert_eq!(largest.viewport.rows, 41);
        assert_eq!(largest.viewport.top_inset, 1);
        let region = largest.viewport.content_region();
        assert_eq!((region.cols, region.rows), (100, 40));
        let smallest = sizing.resolve(SizingPolicy::Smallest).unwrap();
        let region = smallest.viewport.content_region();
        assert_eq!((region.cols, region.rows), (80, 19));
        assert_eq!(smallest.sized_by, None);
    }

    #[test]
    fn cell_pixels_survive_reports_without_them() {
        let now = Instant::now();
        let mut sizing = ViewportSizing::default();
        sizing.record(client(1), view(80, 24), (9, 18), now);
        sizing.record(client(1), view(90, 24), (0, 0), now);
        assert_eq!(sizing.report(client(1)).unwrap().cell_pixels, (9, 18));
    }

    #[test]
    fn settings_parse() {
        let value: bmux_toml::Value =
            bmux_toml::from_str("[viewport]\nsizing = \"smallest\"\ntyping_hold_ms = 0\n").unwrap();
        let settings = ViewportSettings::parse(Some(&value)).unwrap();
        assert_eq!(settings.policy, SizingPolicy::Smallest);
        assert_eq!(settings.typing_hold, Duration::ZERO);
        assert_eq!(
            ViewportSettings::parse(None).unwrap(),
            ViewportSettings::default()
        );
        let bad: bmux_toml::Value =
            bmux_toml::from_str("[viewport]\nsizing = \"biggest\"\n").unwrap();
        assert!(ViewportSettings::parse(Some(&bad)).is_err());
        let unknown: bmux_toml::Value = bmux_toml::from_str("[viewport]\nsize = 1\n").unwrap();
        assert!(ViewportSettings::parse(Some(&unknown)).is_err());
    }

    #[test]
    fn labels_are_printable_and_short() {
        assert_eq!(
            sanitize_label("  laptop\u{1b}[31m "),
            Some("laptop[31m".to_string())
        );
        assert_eq!(sanitize_label("\n\t"), None);
        assert_eq!(
            sanitize_label(&"x".repeat(100)).unwrap().len(),
            MAX_LABEL_CHARS
        );
    }
}
