//! Permission classes and the one rule that decides a call.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Classifies what a command does to the account's data.
///
/// # Examples
///
/// ```
/// use ansi_plugin::Permission;
///
/// assert_eq!(Permission::Sensitive.name(), "sensitive");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Reads data and changes nothing.
    Read,
    /// Changes data in a way the account owner can undo.
    Write,
    /// Acts on behalf of the owner toward others, such as sending.
    Sensitive,
    /// Removes data permanently.
    Destructive,
}

impl Permission {
    /// Returns the stable snake_case name.
    pub fn name(self) -> &'static str {
        match self {
            Permission::Read => "read",
            Permission::Write => "write",
            Permission::Sensitive => "sensitive",
            Permission::Destructive => "destructive",
        }
    }

    /// Maps this permission class into canonical [`ansi_action::Effect`]s.
    #[must_use]
    pub fn to_action_effects(self) -> Vec<ansi_action::Effect> {
        match self {
            Permission::Read => vec![ansi_action::Effect::external_observe()],
            Permission::Write | Permission::Sensitive => {
                vec![ansi_action::Effect::external_mutate()]
            }
            Permission::Destructive => vec![ansi_action::Effect::external_destroy()],
        }
    }

    /// Returns the default delivery semantics for this permission class.
    #[must_use]
    pub const fn default_delivery(self) -> ansi_action::DeliverySemantics {
        match self {
            Permission::Read => ansi_action::DeliverySemantics::IdempotentWithKey,
            Permission::Write => ansi_action::DeliverySemantics::IdempotentWithKey,
            Permission::Sensitive | Permission::Destructive => {
                ansi_action::DeliverySemantics::UnsafeToRetry
            }
        }
    }
}

/// Who asked for the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The model, through its shell.
    Model,
    /// A person, through `!` or `!!` in the REPL.
    Human,
}

/// The permission classes a caller was granted on one plugin.
///
/// # Examples
///
/// ```
/// use ansi_plugin::{Grants, Permission};
///
/// let grants = Grants::new([Permission::Read]);
/// assert!(grants.covers(Permission::Read));
/// assert!(!grants.covers(Permission::Write));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    classes: BTreeSet<Permission>,
}

impl Grants {
    /// Creates a grant set from the listed classes.
    pub fn new(classes: impl IntoIterator<Item = Permission>) -> Self {
        let mut set = BTreeSet::new();
        for class in classes {
            set.insert(class);
        }
        Grants { classes: set }
    }

    /// Returns whether the class was granted.
    pub fn covers(&self, class: Permission) -> bool {
        self.classes.contains(&class)
    }
}

/// The outcome of checking one call against its caller's grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The call may run.
    Allowed,
    /// The call may not run for this caller.
    Denied,
    /// The call may run only if a person runs it.
    ApprovalRequired,
}

/// Decides one call.
///
/// A person's own command is its own approval. The model needs the read or
/// write grant its command's class falls under, and sensitive or destructive
/// commands are never run for the model directly.
///
/// # Examples
///
/// ```
/// use ansi_plugin::{decide, Decision, Grants, Permission, Source};
///
/// let grants = Grants::new([Permission::Read, Permission::Write]);
/// assert_eq!(decide(Permission::Read, &grants, Source::Model), Decision::Allowed);
/// assert_eq!(decide(Permission::Sensitive, &grants, Source::Model), Decision::ApprovalRequired);
/// assert_eq!(decide(Permission::Sensitive, &grants, Source::Human), Decision::Allowed);
/// ```
pub fn decide(class: Permission, grants: &Grants, source: Source) -> Decision {
    match source {
        Source::Human => Decision::Allowed,
        Source::Model => match class {
            Permission::Read => {
                if grants.covers(Permission::Read) {
                    Decision::Allowed
                } else {
                    Decision::Denied
                }
            }
            Permission::Write => {
                if grants.covers(Permission::Write) {
                    Decision::Allowed
                } else {
                    Decision::Denied
                }
            }
            Permission::Sensitive | Permission::Destructive => {
                if grants.covers(Permission::Write) {
                    Decision::ApprovalRequired
                } else {
                    Decision::Denied
                }
            }
        },
    }
}
