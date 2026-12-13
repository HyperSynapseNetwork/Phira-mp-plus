//! Capability changes between two plugin versions.
//!
//! Whether a capability is sensitive is owned by the capability catalog, not by
//! this module: callers pass the predicate so the sensitivity marks are not
//! duplicated here.

use std::collections::BTreeSet;

/// Capabilities added to and removed from a plugin between two versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionDiff {
    /// Capabilities present in the new version but not in the previous one.
    pub added: Vec<String>,
    /// Capabilities present in the previous version but not in the new one.
    pub removed: Vec<String>,
}

impl PermissionDiff {
    /// Compute the diff between the previous and the next capability set.
    ///
    /// The result is ordered and de-duplicated so callers can compare and
    /// render it deterministically.
    pub fn between(previous: &[String], next: &[String]) -> Self {
        let previous: BTreeSet<&str> = previous.iter().map(String::as_str).collect();
        let next: BTreeSet<&str> = next.iter().map(String::as_str).collect();
        Self {
            added: next
                .difference(&previous)
                .map(|capability| (*capability).to_string())
                .collect(),
            removed: previous
                .difference(&next)
                .map(|capability| (*capability).to_string())
                .collect(),
        }
    }

    /// Whether the capability set is identical.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// Added capabilities that `is_sensitive` classifies as sensitive.
    pub fn sensitive_added(&self, is_sensitive: impl Fn(&str) -> bool) -> Vec<String> {
        self.added
            .iter()
            .filter(|capability| is_sensitive(capability))
            .cloned()
            .collect()
    }

    /// Whether applying the change requires operator approval, i.e. the new
    /// version asks for at least one sensitive capability it did not have.
    pub fn requires_approval(&self, is_sensitive: impl Fn(&str) -> bool) -> bool {
        self.added
            .iter()
            .any(|capability| is_sensitive(capability))
    }
}

/// How a permission change may be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionChange {
    /// The capability set is identical.
    Unchanged,
    /// Only non-sensitive changes: the update may be applied directly.
    AutoApply(PermissionDiff),
    /// A sensitive capability was added: the update stays pending approval until
    /// an operator accepts the new permissions.
    PendingApproval {
        diff: PermissionDiff,
        sensitive_added: Vec<String>,
    },
}

/// Classify a capability diff for the plugin update flow.
///
/// `is_sensitive` is supplied by the caller (the capability catalog owns the
/// sensitivity marks) so this module does not duplicate the capability table.
pub fn classify_permission_change(
    previous: &[String],
    next: &[String],
    is_sensitive: impl Fn(&str) -> bool,
) -> PermissionChange {
    let diff = PermissionDiff::between(previous, next);
    if diff.is_empty() {
        return PermissionChange::Unchanged;
    }
    let sensitive_added = diff.sensitive_added(&is_sensitive);
    if sensitive_added.is_empty() {
        PermissionChange::AutoApply(diff)
    } else {
        PermissionChange::PendingApproval {
            diff,
            sensitive_added,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn is_sensitive(capability: &str) -> bool {
        matches!(capability, "admin" | "room.manage" | "http" | "tcp")
    }

    #[test]
    fn diff_reports_added_and_removed_in_order() {
        let diff = PermissionDiff::between(
            &capabilities(&["send", "timer", "http"]),
            &capabilities(&["send", "state.read", "admin"]),
        );
        assert_eq!(diff.added, capabilities(&["admin", "state.read"]));
        assert_eq!(diff.removed, capabilities(&["http", "timer"]));
        assert!(!diff.is_empty());
    }

    #[test]
    fn identical_capability_sets_have_an_empty_diff() {
        let diff = PermissionDiff::between(&capabilities(&["send"]), &capabilities(&["send"]));
        assert!(diff.is_empty());
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
    }

    #[test]
    fn removal_only_does_not_require_approval() {
        let diff = PermissionDiff::between(
            &capabilities(&["send", "admin"]),
            &capabilities(&["send"]),
        );
        assert_eq!(diff.removed, capabilities(&["admin"]));
        assert!(!diff.requires_approval(is_sensitive));
    }

    #[test]
    fn non_sensitive_addition_does_not_require_approval() {
        let diff = PermissionDiff::between(
            &capabilities(&["send"]),
            &capabilities(&["send", "timer"]),
        );
        assert!(!diff.requires_approval(is_sensitive));
        assert!(diff.sensitive_added(is_sensitive).is_empty());
    }

    #[test]
    fn sensitive_addition_requires_approval() {
        let diff =
            PermissionDiff::between(&capabilities(&["send"]), &capabilities(&["send", "admin"]));
        assert!(diff.requires_approval(is_sensitive));
        assert_eq!(diff.sensitive_added(is_sensitive), capabilities(&["admin"]));
    }

    #[test]
    fn unchanged_classification() {
        let change = classify_permission_change(
            &capabilities(&["send"]),
            &capabilities(&["send"]),
            is_sensitive,
        );
        assert_eq!(change, PermissionChange::Unchanged);
    }

    #[test]
    fn removal_only_is_auto_applied() {
        let change = classify_permission_change(
            &capabilities(&["send", "http"]),
            &capabilities(&["send"]),
            is_sensitive,
        );
        match change {
            PermissionChange::AutoApply(diff) => {
                assert_eq!(diff.removed, capabilities(&["http"]));
            }
            other => panic!("expected AutoApply, got {other:?}"),
        }
    }

    #[test]
    fn sensitive_addition_is_pending_approval() {
        let change = classify_permission_change(
            &capabilities(&["send"]),
            &capabilities(&["send", "http", "admin"]),
            is_sensitive,
        );
        match change {
            PermissionChange::PendingApproval {
                diff,
                sensitive_added,
            } => {
                assert_eq!(sensitive_added, capabilities(&["admin", "http"]));
                assert_eq!(diff.added, capabilities(&["admin", "http"]));
            }
            other => panic!("expected PendingApproval, got {other:?}"),
        }
    }
}
