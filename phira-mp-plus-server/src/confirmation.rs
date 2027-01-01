//! Host-side confirmation broker for the `pmp` TUI and headless `pmp confirm`.
//!
//! Pending confirmations live in daemon memory only (never persisted): a
//! confirmation is created by host code (never by plugins or external
//! clients), listed through the read-only `confirmation.list` RPC and answered
//! through the mutating `confirmation.respond` RPC. Every pending entry
//! expires after a bounded TTL; once expired the next sweep finalizes it as an
//! automatic rejection and records the result in the audit ring.
//!
//! The model and provider boundary are intentionally generic so later features
//! can plug in without changing the wire protocol: `uds_pair` (pairing) and
//! `plugin_update` (plugin approval) are reserved kinds with no producer in
//! this build, while `host_action` is the generic host action slot. Providers
//! are optional host-registered adapters ([`ConfirmationProvider`]); no
//! production provider is registered here.
//!
//! Request text is sanitized to plain text (ANSI/control characters removed,
//! line count and length bounded) before storage and again before listing.
//! Audit entries record only id/kind/origin/action/choice and never include
//! the title or body (which can contain short-lived pairing codes later).

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Upper bound for pending confirmations; creation fails when full.
pub const MAX_PENDING: usize = 32;
/// Upper bound for resolved/expired tombstones kept to explain late answers.
pub const MAX_TOMBSTONES: usize = 256;
/// Upper bound for the in-memory audit ring.
pub const MAX_AUDIT_ENTRIES: usize = 256;
/// Default time-to-live for a pending confirmation.
pub const DEFAULT_TTL_MS: u64 = 60_000;
/// Maximum time-to-live accepted from callers.
pub const MAX_TTL_MS: u64 = 3_600_000;
/// Minimum time-to-live accepted from callers (tests use very short values).
pub const MIN_TTL_MS: u64 = 10;
/// Upper bound for the number of body lines kept.
pub const MAX_BODY_LINES: usize = 16;
/// Upper bound for the character count of one body line.
pub const MAX_BODY_LINE_CHARS: usize = 240;
/// Upper bound for the character count of a title.
pub const MAX_TITLE_CHARS: usize = 120;
/// Upper bound for the character count of a choice label.
pub const MAX_CHOICE_LABEL_CHARS: usize = 80;
/// Prefix of generated confirmation ids.
pub const CONFIRMATION_ID_PREFIX: &str = "cfm-";

/// Built-in host origin strings.
pub const ORIGIN_HOST_ACTION: &str = "host:action";
pub const ORIGIN_HOST_SESSION: &str = "host:session";
pub const ORIGIN_HOST_PAIRING: &str = "host:pairing";
pub const ORIGIN_HOST_PLUGIN_MANAGER: &str = "host:plugin_manager";

/// Choice ids accepted by the broker (the allowlist).
pub const ALLOWED_CHOICES: &[&str] = &["approve", "reject", "later", "confirm", "cancel"];

/// What a pending confirmation is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConfirmationKind {
    /// A client asks to be paired with the daemon (reserved for pairing).
    UdsPair,
    /// A plugin update adds sensitive capabilities and awaits approval
    /// (reserved for the plugin approval provider).
    PluginUpdate,
    /// A generic host action that needs an explicit operator decision.
    HostAction,
}

impl ConfirmationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UdsPair => "uds_pair",
            Self::PluginUpdate => "plugin_update",
            Self::HostAction => "host_action",
        }
    }

    /// Default choice allowlist for new confirmations of this kind.
    pub fn default_choices(self) -> &'static [&'static str] {
        match self {
            Self::UdsPair | Self::PluginUpdate => &["approve", "reject", "later"],
            Self::HostAction => &["confirm", "cancel", "later"],
        }
    }
}

/// Visual weight of a choice, mirrored by the TUI modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceStyle {
    Primary,
    Danger,
    Default,
}

impl ChoiceStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Danger => "danger",
            Self::Default => "default",
        }
    }
}

/// One selectable choice of a confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationChoice {
    pub id: &'static str,
    pub label: String,
    pub style: ChoiceStyle,
}

/// A pending confirmation as stored and listed by the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub id: String,
    pub kind: ConfirmationKind,
    pub origin: String,
    pub title: String,
    pub body_lines: Vec<String>,
    pub choices: Vec<ConfirmationChoice>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub danger: bool,
}

impl Confirmation {
    /// JSON shape served by `confirmation.list`.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind.as_str(),
            "origin": self.origin,
            "title": self.title,
            "body_lines": self.body_lines,
            "choices": self.choices.iter().map(|choice| json!({
                "id": choice.id,
                "label": choice.label,
                "style": choice.style.as_str(),
            })).collect::<Vec<_>>(),
            "created_at_ms": self.created_at_ms,
            "expires_at_ms": self.expires_at_ms,
            "danger": self.danger,
        })
    }

    fn allows_choice(&self, choice: &str) -> bool {
        self.choices.iter().any(|allowed| allowed.id == choice)
    }

    fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms <= now_ms
    }
}

/// Input accepted by [`ConfirmationBroker::create`]. Built by host code only;
/// `body_lines` comes from plain host data and is sanitized before storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConfirmation {
    pub kind: ConfirmationKind,
    pub origin: String,
    pub title: String,
    pub body_lines: Vec<String>,
    pub choices: Vec<&'static str>,
    pub ttl_ms: u64,
    pub danger: bool,
}

impl NewConfirmation {
    pub fn new(
        kind: ConfirmationKind,
        origin: impl Into<String>,
        title: impl Into<String>,
        body_lines: Vec<String>,
        danger: bool,
    ) -> Self {
        Self {
            kind,
            origin: origin.into(),
            title: title.into(),
            body_lines,
            choices: kind.default_choices().to_vec(),
            ttl_ms: DEFAULT_TTL_MS,
            danger,
        }
    }

    pub fn with_choices(mut self, choices: Vec<&'static str>) -> Self {
        self.choices = choices;
        self
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }
}

/// Outcome of answering a pending confirmation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConfirmationResponse {
    pub id: String,
    pub choice: String,
    /// False for `later` (entry stays pending) or when a provider defers it.
    pub resolved: bool,
    /// One of `approved`, `rejected`, `deferred`, or a provider status.
    pub status: String,
    /// Number of host-broker pending confirmations left after the answer.
    pub remaining_pending: usize,
}

impl ConfirmationResponse {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// Outcome returned by a registered provider for an owned confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAnswer {
    pub resolved: bool,
    pub status: String,
}

/// Optional adapter for confirmations owned by another host subsystem.
///
/// Implementations must only own read-only/host data; plugins cannot register
/// providers or reach this trait. Returning `None` from `respond` means the id
/// is not owned by this provider.
pub trait ConfirmationProvider: Send + Sync {
    /// Pending confirmations owned by this provider.
    fn pending(&self) -> Vec<Confirmation>;

    /// Handle a response for a confirmation owned by this provider.
    fn respond(&self, id: &str, choice: &str) -> Option<Result<ProviderAnswer, String>>;
}

/// One audit record; deliberately contains no title/body text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConfirmationAuditEntry {
    pub at_ms: u64,
    pub id: String,
    pub kind: String,
    pub origin: String,
    /// `created`, `already_pending`, `deferred`, `approved`, `rejected`,
    /// `expired`, `evicted`, `provider_answered` or `provider_error`.
    pub action: String,
    pub choice: Option<String>,
}

/// Why a confirmation request was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationError {
    /// A required field is missing or invalid.
    InvalidInput(String),
    /// A choice id is outside the confirmation allowlist.
    InvalidChoice(String),
    /// No pending confirmation with that id exists.
    NotFound,
    /// The id belongs to a pending confirmation that expired before the answer.
    Expired,
    /// The id was already answered (approved/rejected) earlier.
    AlreadyResolved(String),
    /// A registered provider failed to handle its confirmation.
    Provider(String),
    /// The broker lock is poisoned.
    Unavailable(String),
}

impl ConfirmationError {
    /// Stable error code for `confirmation.respond` / diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "CONFIRM_INVALID_INPUT",
            Self::InvalidChoice(_) => "CONFIRM_INVALID_CHOICE",
            Self::NotFound => "CONFIRM_NOT_FOUND",
            Self::Expired => "CONFIRM_EXPIRED",
            Self::AlreadyResolved(_) => "CONFIRM_ALREADY_RESOLVED",
            Self::Provider(_) => "CONFIRM_PROVIDER_ERROR",
            Self::Unavailable(_) => "CONFIRM_UNAVAILABLE",
        }
    }
}

impl std::fmt::Display for ConfirmationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(message) => write!(f, "{message}"),
            Self::InvalidChoice(choice) => write!(f, "choice '{choice}' is not allowed"),
            Self::NotFound => write!(f, "confirmation not found"),
            Self::Expired => write!(f, "confirmation expired (auto-rejected)"),
            Self::AlreadyResolved(status) => {
                write!(f, "confirmation already handled ({status})")
            }
            Self::Provider(message) => write!(f, "confirmation provider failed: {message}"),
            Self::Unavailable(message) => write!(f, "confirmation broker unavailable: {message}"),
        }
    }
}

impl std::error::Error for ConfirmationError {}

/// Outcome of [`ConfirmationBroker::create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(Confirmation),
    /// A pending confirmation of the same kind/origin/title already exists;
    /// callers that re-run on every poll must reuse it instead of flooding the
    /// operator with duplicates.
    AlreadyPending(Confirmation),
}

impl CreateOutcome {
    pub fn confirmation(&self) -> &Confirmation {
        match self {
            Self::Created(confirmation) | Self::AlreadyPending(confirmation) => confirmation,
        }
    }
}

/// Current time as Unix milliseconds (saturating, never panics).
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

struct PendingEntry {
    confirmation: Confirmation,
    seq: u64,
}

struct ResolvedEntry {
    status: String,
}

struct BrokerState {
    pending: BTreeMap<String, PendingEntry>,
    resolved: BTreeMap<String, ResolvedEntry>,
    resolved_order: VecDeque<String>,
    audit: VecDeque<ConfirmationAuditEntry>,
}

impl BrokerState {
    fn record_audit(
        &mut self,
        now: u64,
        id: &str,
        kind: &str,
        origin: &str,
        action: &str,
        choice: Option<&str>,
    ) {
        let entry = ConfirmationAuditEntry {
            at_ms: now,
            id: id.to_string(),
            kind: kind.to_string(),
            origin: origin.to_string(),
            action: action.to_string(),
            choice: choice.map(str::to_string),
        };
        if self.audit.len() >= MAX_AUDIT_ENTRIES {
            self.audit.pop_front();
        }
        self.audit.push_back(entry.clone());
        // Audit logs never include the title/body to keep pairing codes and
        // other short-lived secrets out of logs.
        tracing::info!(
            confirmation_id = %entry.id,
            kind = %entry.kind,
            origin = %entry.origin,
            action = %entry.action,
            choice = ?entry.choice,
            "confirmation audit"
        );
    }

    fn remember_resolved(&mut self, id: String, status: String) {
        self.resolved.insert(id.clone(), ResolvedEntry { status });
        self.resolved_order.push_back(id);
        while self.resolved_order.len() > MAX_TOMBSTONES {
            if let Some(oldest) = self.resolved_order.pop_front() {
                self.resolved.remove(&oldest);
            }
        }
    }

    fn sweep_expired(&mut self, now: u64) {
        let expired_ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.confirmation.is_expired(now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            if let Some(entry) = self.pending.remove(&id) {
                self.record_audit(
                    now,
                    &id,
                    entry.confirmation.kind.as_str(),
                    &entry.confirmation.origin,
                    "expired",
                    None,
                );
                self.remember_resolved(id, "expired".to_string());
            }
        }
    }
}

/// In-memory host confirmation broker.
pub struct ConfirmationBroker {
    state: Mutex<BrokerState>,
    providers: Mutex<Vec<Arc<dyn ConfirmationProvider>>>,
    next_seq: AtomicU64,
    /// Optional clock override for deterministic tests.
    clock_ms: Option<Box<dyn Fn() -> u64 + Send + Sync>>,
}

impl std::fmt::Debug for ConfirmationBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmationBroker")
            .field("pending", &self.stats().pending)
            .finish()
    }
}

impl Default for ConfirmationBroker {
    fn default() -> Self {
        Self::new()
    }
}

fn empty_state() -> BrokerState {
    BrokerState {
        pending: BTreeMap::new(),
        resolved: BTreeMap::new(),
        resolved_order: VecDeque::new(),
        audit: VecDeque::new(),
    }
}

impl ConfirmationBroker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(empty_state()),
            providers: Mutex::new(Vec::new()),
            next_seq: AtomicU64::new(1),
            clock_ms: None,
        }
    }

    /// Broker with a deterministic clock (tests only).
    pub fn with_clock(clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::new(empty_state()),
            providers: Mutex::new(Vec::new()),
            next_seq: AtomicU64::new(1),
            clock_ms: Some(Box::new(clock)),
        }
    }

    fn now(&self) -> u64 {
        match &self.clock_ms {
            Some(clock) => clock(),
            None => now_ms(),
        }
    }

    /// Register an optional host-side provider (for pairing/plugin features
    /// built later). Plugins cannot call this API.
    pub fn register_provider(&self, provider: Arc<dyn ConfirmationProvider>) {
        if let Ok(mut providers) = self.providers.lock() {
            providers.push(provider);
        }
    }

    fn providers_snapshot(&self) -> Vec<Arc<dyn ConfirmationProvider>> {
        self.providers
            .lock()
            .map(|providers| providers.clone())
            .unwrap_or_default()
    }

    /// Create a pending confirmation from host code.
    ///
    /// Validation: origin must start with `host:`, at least one title
    /// character is required after sanitization, and choices must be a
    /// non-empty, duplicate-free subset of [`ALLOWED_CHOICES`] containing at
    /// least one resolving choice (`approve`, `confirm` or `reject`). TTL is
    /// clamped to `MIN_TTL_MS..=MAX_TTL_MS`.
    pub fn create(&self, request: NewConfirmation) -> Result<CreateOutcome, ConfirmationError> {
        let now = self.now();
        let origin = sanitize_line(&request.origin, MAX_TITLE_CHARS);
        if !origin.starts_with("host:") {
            return Err(ConfirmationError::InvalidInput(
                "confirmation origin must be host-owned (host:*)".to_string(),
            ));
        }
        let title = sanitize_line(&request.title, MAX_TITLE_CHARS);
        if title.is_empty() {
            return Err(ConfirmationError::InvalidInput(
                "confirmation title is empty".to_string(),
            ));
        }
        let choices = normalize_choices(&request.choices)?;
        let body_lines = sanitize_body(request.body_lines);
        let ttl_ms = request.ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS);

        let mut state = self
            .state
            .lock()
            .map_err(|error| ConfirmationError::Unavailable(error.to_string()))?;
        state.sweep_expired(now);

        let duplicate = state
            .pending
            .values()
            .find(|entry| {
                entry.confirmation.kind == request.kind
                    && entry.confirmation.origin == origin
                    && entry.confirmation.title == title
            })
            .map(|entry| entry.confirmation.clone());
        if let Some(existing) = duplicate {
            let id = existing.id.clone();
            let kind = existing.kind.as_str();
            state.record_audit(now, &id, kind, &origin, "already_pending", None);
            return Ok(CreateOutcome::AlreadyPending(existing));
        }
        if state.pending.len() >= MAX_PENDING {
            return Err(ConfirmationError::InvalidInput(format!(
                "too many pending confirmations (max {MAX_PENDING})"
            )));
        }

        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("{CONFIRMATION_ID_PREFIX}{seq}-{now}");
        let confirmation = Confirmation {
            id: id.clone(),
            kind: request.kind,
            origin: origin.clone(),
            title,
            body_lines,
            choices,
            created_at_ms: now,
            expires_at_ms: now.saturating_add(ttl_ms),
            danger: request.danger,
        };
        state.pending.insert(
            id,
            PendingEntry {
                confirmation: confirmation.clone(),
                seq,
            },
        );
        state.record_audit(
            now,
            &confirmation.id,
            confirmation.kind.as_str(),
            &origin,
            "created",
            None,
        );
        Ok(CreateOutcome::Created(confirmation))
    }

    /// Pending confirmations in creation order (oldest first), including
    /// sanitized entries from registered providers. Expired entries are swept
    /// out before listing.
    pub fn list(&self) -> Result<Vec<Confirmation>, ConfirmationError> {
        let now = self.now();
        let mut state = self
            .state
            .lock()
            .map_err(|error| ConfirmationError::Unavailable(error.to_string()))?;
        state.sweep_expired(now);
        let mut listed: Vec<(u64, u64, Confirmation)> = state
            .pending
            .values()
            .map(|entry| {
                (
                    entry.confirmation.created_at_ms,
                    entry.seq,
                    entry.confirmation.clone(),
                )
            })
            .collect();
        // Drop the state lock while querying host providers; providers must
        // not call back into the broker.
        drop(state);
        let broker_pending: std::collections::HashSet<String> = listed
            .iter()
            .map(|(_, _, confirmation)| confirmation.id.clone())
            .collect();
        for provider in self.providers_snapshot() {
            for confirmation in provider.pending() {
                if confirmation.is_expired(now) || broker_pending.contains(&confirmation.id) {
                    continue;
                }
                if let Some(sanitized) = sanitize_listed(confirmation) {
                    listed.push((sanitized.created_at_ms, 0, sanitized));
                }
            }
        }
        listed.sort_by(|left, right| {
            (left.0, left.1)
                .cmp(&(right.0, right.1))
                .then_with(|| left.2.id.cmp(&right.2.id))
        });
        Ok(listed
            .into_iter()
            .map(|(_, _, confirmation)| confirmation)
            .collect())
    }

    /// Answer a pending confirmation. The choice must be in the
    /// confirmation's allowlist: `later` keeps the entry pending and returns
    /// `resolved=false` (`deferred`), while `approve`/`confirm` (`approved`)
    /// and `reject`/`cancel` (`rejected`) resolve it. Unknown ids, already
    /// resolved ids and expired ids return distinct errors.
    pub fn respond(
        &self,
        id: &str,
        choice: &str,
    ) -> Result<ConfirmationResponse, ConfirmationError> {
        let now = self.now();
        let id = id.trim();
        let choice = choice.trim();
        if id.is_empty() {
            return Err(ConfirmationError::InvalidInput("id required".to_string()));
        }
        if choice.is_empty() {
            return Err(ConfirmationError::InvalidInput(
                "choice required".to_string(),
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|error| ConfirmationError::Unavailable(error.to_string()))?;
        state.sweep_expired(now);

        if let Some(entry) = state.pending.get(id) {
            if !entry.confirmation.allows_choice(choice) {
                return Err(ConfirmationError::InvalidChoice(choice.to_string()));
            }
            if choice == "later" {
                let kind = entry.confirmation.kind.as_str();
                let origin = entry.confirmation.origin.clone();
                state.record_audit(now, id, kind, &origin, "deferred", Some(choice));
                return Ok(ConfirmationResponse {
                    id: id.to_string(),
                    choice: choice.to_string(),
                    resolved: false,
                    status: "deferred".to_string(),
                    remaining_pending: state.pending.len(),
                });
            }
            let status = resolve_status(choice);
            let removed = state.pending.remove(id);
            if let Some(entry) = removed {
                state.record_audit(
                    now,
                    id,
                    entry.confirmation.kind.as_str(),
                    &entry.confirmation.origin,
                    &status,
                    Some(choice),
                );
            }
            state.remember_resolved(id.to_string(), status.clone());
            return Ok(ConfirmationResponse {
                id: id.to_string(),
                choice: choice.to_string(),
                resolved: true,
                status,
                remaining_pending: state.pending.len(),
            });
        }
        if let Some(tombstone) = state.resolved.get(id) {
            if tombstone.status == "expired" {
                return Err(ConfirmationError::Expired);
            }
            return Err(ConfirmationError::AlreadyResolved(tombstone.status.clone()));
        }
        drop(state);

        for provider in self.providers_snapshot() {
            let Some(answer) = provider.respond(id, choice) else {
                continue;
            };
            return match answer {
                Ok(answer) => {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|error| ConfirmationError::Unavailable(error.to_string()))?;
                    state.sweep_expired(now);
                    state.record_audit(
                        now,
                        id,
                        "provider",
                        "host:provider",
                        "provider_answered",
                        Some(choice),
                    );
                    Ok(ConfirmationResponse {
                        id: id.to_string(),
                        choice: choice.to_string(),
                        resolved: answer.resolved,
                        status: answer.status,
                        remaining_pending: state.pending.len(),
                    })
                }
                Err(message) => {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|error| ConfirmationError::Unavailable(error.to_string()))?;
                    state.record_audit(
                        now,
                        id,
                        "provider",
                        "host:provider",
                        "provider_error",
                        Some(choice),
                    );
                    drop(state);
                    return Err(ConfirmationError::Provider(message));
                }
            };
        }
        Err(ConfirmationError::NotFound)
    }

    /// Return a snapshot of the audit ring (oldest first). Entries contain no
    /// title/body text; suitable for tests and diagnostics.
    pub fn audit_entries(&self) -> Vec<ConfirmationAuditEntry> {
        self.state
            .lock()
            .map(|state| state.audit.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Broker counters for diagnostics.
    pub fn stats(&self) -> BrokerStats {
        let now = self.now();
        let Ok(state) = self.state.lock() else {
            return BrokerStats::default();
        };
        let pending = state.pending.len();
        let expired_pending = state
            .pending
            .values()
            .filter(|entry| entry.confirmation.is_expired(now))
            .count();
        BrokerStats {
            pending,
            expired_pending,
            resolved: state.resolved.len(),
        }
    }

    /// Force an expiry sweep and return how many confirmations are pending.
    pub fn sweep(&self) -> usize {
        let now = self.now();
        match self.state.lock() {
            Ok(mut state) => {
                state.sweep_expired(now);
                state.pending.len()
            }
            Err(_) => 0,
        }
    }
}

/// Broker counters exposed for diagnostics/tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BrokerStats {
    pub pending: usize,
    pub expired_pending: usize,
    pub resolved: usize,
}

/// Validate and normalize a `confirmation.respond` argument object.
pub fn parse_respond_params(params: &Value) -> Result<(String, String), ConfirmationError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ConfirmationError::InvalidInput("id required".to_string()))?;
    let choice = params
        .get("choice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|choice| !choice.is_empty())
        .ok_or_else(|| ConfirmationError::InvalidInput("choice required".to_string()))?;
    Ok((id.to_string(), choice.to_string()))
}

/// TTL helper used by docs/tests.
pub fn ttl_duration(ttl_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS))
}

fn normalize_choices(
    requested: &[&'static str],
) -> Result<Vec<ConfirmationChoice>, ConfirmationError> {
    if requested.is_empty() {
        return Err(ConfirmationError::InvalidInput(
            "confirmation needs at least one choice".to_string(),
        ));
    }
    let mut seen = Vec::new();
    let mut choices = Vec::new();
    for &id in requested {
        if !ALLOWED_CHOICES.contains(&id) {
            return Err(ConfirmationError::InvalidChoice(id.to_string()));
        }
        if seen.contains(&id) {
            return Err(ConfirmationError::InvalidInput(format!(
                "duplicate choice '{id}'"
            )));
        }
        seen.push(id);
        choices.push(ConfirmationChoice {
            id,
            label: choice_label(id),
            style: choice_style(id),
        });
    }
    if !choices
        .iter()
        .any(|choice| matches!(choice.id, "approve" | "reject" | "confirm"))
    {
        return Err(ConfirmationError::InvalidInput(
            "confirmations need a resolving choice (approve/confirm/reject)".to_string(),
        ));
    }
    Ok(choices)
}

fn resolve_status(choice: &str) -> String {
    match choice {
        "approve" | "confirm" => "approved".to_string(),
        "reject" | "cancel" => "rejected".to_string(),
        other => other.to_string(),
    }
}

fn choice_label(choice: &str) -> String {
    match choice {
        "approve" => "Approve".to_string(),
        "reject" => "Reject".to_string(),
        "later" => "Later".to_string(),
        "confirm" => "Confirm".to_string(),
        "cancel" => "Cancel".to_string(),
        other => other.to_string(),
    }
}

fn choice_style(choice: &str) -> ChoiceStyle {
    match choice {
        "approve" | "confirm" => ChoiceStyle::Primary,
        "reject" => ChoiceStyle::Danger,
        _ => ChoiceStyle::Default,
    }
}

fn sanitize_line(text: &str, max_chars: usize) -> String {
    let cleaned = crate::terminal::strip_ansi(text);
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in cleaned.chars() {
        let ch = if ch == '\t' { ' ' } else { ch };
        if ch.is_control() {
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated && max_chars > 1 {
        out.pop();
        out.push('…');
    }
    out.trim().to_string()
}

fn sanitize_body(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut truncated = false;
    'outer: for raw in lines {
        let cleaned = crate::terminal::strip_ansi(&raw);
        for part in cleaned.split(['\n', '\r']) {
            let line = sanitize_line(part, MAX_BODY_LINE_CHARS);
            if line.is_empty() {
                continue;
            }
            if out.len() >= MAX_BODY_LINES {
                truncated = true;
                break 'outer;
            }
            out.push(line);
        }
    }
    if truncated {
        out.truncate(MAX_BODY_LINES - 1);
        out.push("…".to_string());
    }
    out
}

/// Re-sanitize a provider-supplied confirmation before listing it.
fn sanitize_listed(confirmation: Confirmation) -> Option<Confirmation> {
    let id = sanitize_line(&confirmation.id, 128);
    if id.is_empty() {
        return None;
    }
    let title = sanitize_line(&confirmation.title, MAX_TITLE_CHARS);
    let origin = sanitize_line(&confirmation.origin, MAX_TITLE_CHARS);
    let body_lines = sanitize_body(confirmation.body_lines);
    let mut choices = Vec::new();
    let mut seen = Vec::new();
    for choice in confirmation.choices {
        if !ALLOWED_CHOICES.contains(&choice.id) || seen.contains(&choice.id) {
            continue;
        }
        seen.push(choice.id);
        choices.push(ConfirmationChoice {
            label: sanitize_line(&choice.label, MAX_CHOICE_LABEL_CHARS),
            ..choice
        });
    }
    if choices.is_empty() {
        return None;
    }
    Some(Confirmation {
        id,
        title,
        origin,
        body_lines,
        choices,
        ..confirmation
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Barrier;

    fn host_action(title: &str) -> NewConfirmation {
        NewConfirmation::new(
            ConfirmationKind::HostAction,
            ORIGIN_HOST_ACTION,
            title,
            vec!["Body line".to_string()],
            false,
        )
    }

    fn created(confirmation: CreateOutcome) -> Confirmation {
        match confirmation {
            CreateOutcome::Created(confirmation) => confirmation,
            CreateOutcome::AlreadyPending(other) => {
                panic!("expected a new confirmation, got {}", other.id)
            }
        }
    }

    #[test]
    fn create_validates_origin_choices_and_sanitizes_text() {
        let broker = ConfirmationBroker::new();
        let bad_origin = NewConfirmation::new(
            ConfirmationKind::HostAction,
            "plugin:evil",
            "Title",
            vec!["Body".to_string()],
            false,
        );
        let error = broker.create(bad_origin).expect_err("non-host origin");
        assert!(error.to_string().contains("host-owned"), "{error}");

        let empty_title = NewConfirmation::new(
            ConfirmationKind::HostAction,
            ORIGIN_HOST_ACTION,
            "  \x1b[31m\x07  ",
            vec!["Body".to_string()],
            false,
        );
        let error = broker.create(empty_title).expect_err("empty title");
        assert!(error.to_string().contains("title is empty"), "{error}");

        let unknown_choice = host_action("Title").with_choices(vec!["look"]);
        let error = broker.create(unknown_choice).expect_err("unknown choice");
        assert!(
            matches!(error, ConfirmationError::InvalidChoice(_)),
            "{error}"
        );

        let duplicate = host_action("Title").with_choices(vec!["confirm", "confirm"]);
        let error = broker.create(duplicate).expect_err("duplicate choice");
        assert!(error.to_string().contains("duplicate"), "{error}");

        let no_resolving = host_action("Title").with_choices(vec!["later"]);
        let error = broker.create(no_resolving).expect_err("later only");
        assert!(error.to_string().contains("resolving choice"), "{error}");

        let mut request = host_action("\x1b[1mTitle\x1b[0m").with_ttl_ms(0);
        request.body_lines = vec![
            "\x1b[31mClient: laptop\x1b[0m \x07bell".to_string(),
            "line one\nline two".to_string(),
            "x".repeat(MAX_BODY_LINE_CHARS + 20),
        ];
        let confirmation = created(broker.create(request).expect("create sanitized"));
        assert_eq!(confirmation.title, "Title");
        assert_eq!(confirmation.body_lines[0], "Client: laptop bell");
        assert_eq!(confirmation.body_lines[1], "line one");
        assert_eq!(confirmation.body_lines[2], "line two");
        assert!(confirmation.body_lines[3].chars().count() <= MAX_BODY_LINE_CHARS);
        assert!(confirmation.body_lines[3].ends_with('…'));
        assert!(confirmation.id.starts_with(CONFIRMATION_ID_PREFIX));
        assert_eq!(
            confirmation.expires_at_ms - confirmation.created_at_ms,
            MIN_TTL_MS
        );
        for line in &confirmation.body_lines {
            assert!(!line.contains('\x1b'));
            assert!(!line.chars().any(char::is_control));
        }
        let huge_ttl = created(
            broker
                .create(host_action("Huge ttl").with_ttl_ms(u64::MAX))
                .expect("create huge ttl"),
        );
        assert_eq!(huge_ttl.expires_at_ms - huge_ttl.created_at_ms, MAX_TTL_MS);
    }

    #[test]
    fn list_respond_later_and_error_shapes() {
        let broker = ConfirmationBroker::new();
        let confirmation = created(broker.create(host_action("Close room")).expect("create"));
        let listed = broker.list().expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, confirmation.id);
        assert_eq!(listed[0].kind, ConfirmationKind::HostAction);
        assert_eq!(listed[0].origin, ORIGIN_HOST_ACTION);
        let json = listed[0].to_json();
        assert_eq!(json["id"], json!(confirmation.id));
        assert_eq!(json["kind"], json!("host_action"));
        assert_eq!(json["origin"], json!(ORIGIN_HOST_ACTION));
        assert_eq!(json["title"], json!("Close room"));
        assert_eq!(json["body_lines"], json!(["Body line"]));
        assert_eq!(json["danger"], json!(false));
        assert_eq!(json["choices"][0]["id"], json!("confirm"));
        assert_eq!(json["choices"][0]["style"], json!("primary"));
        assert_eq!(json["choices"][1]["id"], json!("cancel"));
        assert_eq!(json["choices"][1]["style"], json!("default"));
        assert_eq!(json["choices"][2]["id"], json!("later"));

        // `approve` is not in the host_action default allowlist.
        let error = broker
            .respond(&confirmation.id, "approve")
            .expect_err("disallowed choice");
        assert!(
            matches!(error, ConfirmationError::InvalidChoice(_)),
            "{error}"
        );

        // `later` keeps the entry pending and returns resolved=false.
        let deferred = broker.respond(&confirmation.id, "later").expect("later");
        assert!(!deferred.resolved);
        assert_eq!(deferred.status, "deferred");
        assert_eq!(deferred.remaining_pending, 1);
        assert_eq!(broker.list().expect("list").len(), 1);

        let approved = broker
            .respond(&confirmation.id, "confirm")
            .expect("confirm");
        assert!(approved.resolved);
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.remaining_pending, 0);
        assert!(broker.list().expect("list").is_empty());

        // Resolved ids report a clear already-handled error (not "not found").
        let error = broker
            .respond(&confirmation.id, "confirm")
            .expect_err("already handled");
        assert!(
            matches!(&error, ConfirmationError::AlreadyResolved(status) if status == "approved"),
            "{error}"
        );
        assert!(error.to_string().contains("already handled"), "{error}");

        // Unknown ids are distinct.
        let error = broker
            .respond("cfm-missing", "confirm")
            .expect_err("unknown");
        assert!(matches!(error, ConfirmationError::NotFound), "{error}");
        assert!(broker.respond("", "confirm").is_err());
        assert!(broker.respond("cfm-missing", " ").is_err());

        // A second confirmation can be rejected with `cancel`.
        let second = created(broker.create(host_action("Second")).expect("create"));
        let rejected = broker.respond(&second.id, "cancel").expect("cancel");
        assert_eq!(rejected.status, "rejected");
        assert!(rejected.resolved);

        let actions: Vec<String> = broker
            .audit_entries()
            .into_iter()
            .map(|entry| entry.action)
            .collect();
        assert_eq!(
            actions,
            vec!["created", "deferred", "approved", "created", "rejected"]
        );
    }

    #[test]
    fn ttl_expiry_auto_rejects_once_with_audit() {
        let clock = Arc::new(AtomicU64::new(1_000));
        let clock_for_broker = Arc::clone(&clock);
        let broker =
            ConfirmationBroker::with_clock(move || clock_for_broker.load(Ordering::SeqCst));
        let confirmation = created(
            broker
                .create(host_action("Short lived").with_ttl_ms(100))
                .expect("create"),
        );
        clock.store(1_099, Ordering::SeqCst);
        assert_eq!(broker.list().expect("list before expiry").len(), 1);
        clock.store(1_100, Ordering::SeqCst);
        assert!(broker.list().expect("list at expiry").is_empty());

        let error = broker
            .respond(&confirmation.id, "confirm")
            .expect_err("expired");
        assert!(matches!(error, ConfirmationError::Expired), "{error}");
        assert!(error.to_string().contains("expired"), "{error}");
        // The sweep recorded the auto-rejection exactly once.
        let expired_count = broker
            .audit_entries()
            .into_iter()
            .filter(|entry| entry.action == "expired")
            .count();
        assert_eq!(expired_count, 1);
        assert_eq!(broker.stats().pending, 0);
        assert_eq!(broker.stats().resolved, 1);
    }

    #[test]
    fn duplicate_pending_is_reused_and_capacity_is_bounded() {
        let broker = ConfirmationBroker::new();
        let first = created(broker.create(host_action("Duplicate")).expect("first"));
        match broker.create(host_action("Duplicate")).expect("duplicate") {
            CreateOutcome::AlreadyPending(existing) => assert_eq!(existing.id, first.id),
            CreateOutcome::Created(_) => panic!("duplicate pending confirmation created"),
        }
        assert_eq!(broker.list().expect("list").len(), 1);
        for index in 1..MAX_PENDING {
            let request = host_action(&format!("Pending {index}"));
            broker.create(request).expect("fill pending");
        }
        let error = broker
            .create(host_action("Overflow"))
            .expect_err("capacity limit");
        assert!(error.to_string().contains("too many pending"), "{error}");
    }

    #[test]
    fn audit_never_contains_body_and_is_bounded() {
        let broker = ConfirmationBroker::new();
        let mut request = host_action("Pairing code");
        request.body_lines = vec!["识别码: 482913".to_string()];
        let confirmation = created(broker.create(request).expect("create"));
        let audit_json = serde_json::to_string(&broker.audit_entries()).expect("serialize audit");
        assert!(
            !audit_json.contains("482913"),
            "audit must not include body text: {audit_json}"
        );
        assert!(!audit_json.contains("Pairing code"));
        assert!(broker.list().expect("list")[0]
            .body_lines
            .iter()
            .any(|line| line.contains("482913")));
        broker
            .respond(&confirmation.id, "confirm")
            .expect("confirm");
        for index in 0..(MAX_AUDIT_ENTRIES + 40) {
            let request = host_action(&format!("Cycle {index}"));
            let item = created(broker.create(request).expect("create"));
            broker.respond(&item.id, "confirm").expect("confirm");
        }
        assert_eq!(broker.audit_entries().len(), MAX_AUDIT_ENTRIES);
    }

    #[test]
    fn concurrent_respond_has_one_winner() {
        let broker = Arc::new(ConfirmationBroker::new());
        let confirmation = created(broker.create(host_action("Race")).expect("create"));
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let broker = Arc::clone(&broker);
            let barrier = Arc::clone(&barrier);
            let id = confirmation.id.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                broker.respond(&id, "confirm")
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("join"))
            .collect();
        let successes = results.iter().filter(|result| result.is_ok()).count();
        let already = results
            .iter()
            .filter(|result| {
                matches!(
                    result,
                    Err(ConfirmationError::AlreadyResolved(status)) if status == "approved"
                )
            })
            .count();
        assert_eq!(successes, 1, "{results:?}");
        assert_eq!(already, 1, "{results:?}");
        assert_eq!(
            broker
                .audit_entries()
                .iter()
                .filter(|entry| entry.action == "approved")
                .count(),
            1
        );
    }

    struct FakeProvider {
        pending: Vec<Confirmation>,
    }

    impl ConfirmationProvider for FakeProvider {
        fn pending(&self) -> Vec<Confirmation> {
            self.pending.clone()
        }

        fn respond(&self, id: &str, choice: &str) -> Option<Result<ProviderAnswer, String>> {
            match id {
                "provider-1" if choice == "approve" => Some(Ok(ProviderAnswer {
                    resolved: true,
                    status: "provider-approved".to_string(),
                })),
                "provider-1" => Some(Err("choice not allowed".to_string())),
                "provider-fail" => Some(Err("provider backend error".to_string())),
                _ => None,
            }
        }
    }

    fn provider_confirmation(id: &str) -> Confirmation {
        Confirmation {
            id: id.to_string(),
            kind: ConfirmationKind::HostAction,
            origin: ORIGIN_HOST_ACTION.to_string(),
            title: "\x1b[1mProvider\x1b[0m".to_string(),
            body_lines: vec!["Provider body".to_string()],
            choices: vec![
                ConfirmationChoice {
                    id: "approve",
                    label: "Approve".to_string(),
                    style: ChoiceStyle::Primary,
                },
                ConfirmationChoice {
                    id: "reject",
                    label: "Reject".to_string(),
                    style: ChoiceStyle::Danger,
                },
            ],
            created_at_ms: 1,
            expires_at_ms: u64::MAX,
            danger: false,
        }
    }

    #[test]
    fn registered_provider_extends_listing_and_responding() {
        let broker = ConfirmationBroker::new();
        let host = created(broker.create(host_action("Host")).expect("create"));
        broker.register_provider(Arc::new(FakeProvider {
            pending: vec![
                provider_confirmation("provider-1"),
                provider_confirmation("provider-fail"),
            ],
        }));
        let listed = broker.list().expect("list");
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].id, "provider-1");
        assert_eq!(listed[0].title, "Provider");
        assert_eq!(listed[1].id, "provider-fail");
        assert_eq!(listed[2].id, host.id);

        let handled = broker
            .respond("provider-1", "approve")
            .expect("provider response");
        assert!(handled.resolved);
        assert_eq!(handled.status, "provider-approved");
        let error = broker
            .respond("provider-1", "reject")
            .expect_err("provider error");
        assert!(
            matches!(
                &error,
                ConfirmationError::Provider(message) if message == "choice not allowed"
            ),
            "{error}"
        );
        let error = broker
            .respond("provider-fail", "approve")
            .expect_err("provider failure");
        assert!(
            matches!(
                &error,
                ConfirmationError::Provider(message) if message == "provider backend error"
            ),
            "{error}"
        );
        let audit_actions: Vec<String> = broker
            .audit_entries()
            .into_iter()
            .map(|entry| entry.action)
            .collect();
        assert!(audit_actions.contains(&"provider_answered".to_string()));
        assert_eq!(
            audit_actions
                .iter()
                .filter(|action| action.as_str() == "provider_error")
                .count(),
            2,
            "{audit_actions:?}"
        );
    }
}
