//! Git children operating on an explicitly selected repository.
//!
//! A hook's Git-local environment overrides both `-C` and `current_dir`.
//! Foreign-repository operations must use the selected repository's own refs,
//! index, objects and configuration. SSH selectors and global/system Git
//! configuration remain inherited; call-site network consent and watchdogs are
//! unchanged. Current-repository staged checks deliberately do not use this seam.

use std::process::Command;

// Git's `rev-parse --local-env-vars` inventory, also checked against the native
// executable below. Removing CONFIG_COUNT makes KEY_n/VALUE_n pairs inert.
const LOCAL_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Isolate a child that selects its own repositories from inherited Git context.
///
/// Apply immediately after constructing fixture Git commands, before deliberate
/// per-command overrides. Do not apply to current-repository staged operations.
/// SSH selectors and global/system Git configuration remain unchanged.
pub fn isolate(mut command: Command) -> Command {
    for name in LOCAL_ENV {
        command.env_remove(name);
    }
    command
}

/// Isolate a configured duct expression that selects a foreign repository.
///
/// Duct applies outer environment modifiers first. Wrap the configured
/// expression last; deliberate Git-local overrides must be inside this wrapper.
/// Current-repository staged operations deliberately retain their context.
pub fn isolate_duct(mut command: duct::Expression) -> duct::Expression {
    for name in LOCAL_ENV {
        command = command.env_remove(name);
    }
    command
}
