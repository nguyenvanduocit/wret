//! Named failure classes and the process exit code each one maps to.
//!
//! A class is attached where the failure happens (`.context(Failure::Archive)`);
//! `main` reads it back with [`exit_code`]. Anything unclassified exits 2.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    BrowserLaunch,
    Archive,
    RootUnreachable,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Failure::BrowserLaunch => "browser could not launch",
            Failure::Archive => "archive missing, unreadable or newer",
            Failure::RootUnreachable => "root URL unreachable or outside scope",
        })
    }
}

/// Exit code for an error: 3 browser launch, 4 archive, 5 root unreachable, 2 otherwise.
pub fn exit_code(err: &anyhow::Error) -> u8 {
    match err.downcast_ref::<Failure>() {
        Some(Failure::BrowserLaunch) => 3,
        Some(Failure::Archive) => 4,
        Some(Failure::RootUnreachable) => 5,
        None => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn exit_code_maps_classes() {
        let archive = anyhow!("x").context(Failure::Archive).context("outer");
        assert_eq!(exit_code(&archive), 4);
        let launch = anyhow!("x").context(Failure::BrowserLaunch);
        assert_eq!(exit_code(&launch), 3);
        let root = anyhow!("x")
            .context(Failure::RootUnreachable)
            .context("a")
            .context("b");
        assert_eq!(exit_code(&root), 5);
        assert_eq!(exit_code(&anyhow!("plain")), 2);
    }
}
