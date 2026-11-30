//! Which Bot processes to start or stop so they match the disk.
//!
//! Pure planning: the caller passes what the manifests say and what is
//! running, and applies the returned actions (see
//! [`crate::supervisor::process::BotManager::reconcile`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::supervisor::registry::BotManifest;

/// One change to the running processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Start an enabled Bot that is not running.
    Start(BotManifest),
    /// Stop a running Bot that is disabled, deleted or unreadable.
    Stop(String),
    /// Stop and start a Bot whose manifest moved it to another port.
    Restart(BotManifest),
}

/// Plan the actions that make `running` (name to port) match `manifests`.
///
/// Stops come first, so a port given up by one Bot is free before another
/// starts on it.
pub fn plan_reconcile(
    manifests: &[BotManifest],
    running: &BTreeMap<String, u16>,
) -> Vec<ReconcileAction> {
    let enabled: Vec<&BotManifest> = manifests.iter().filter(|bot| bot.enabled).collect();
    let wanted: BTreeSet<&str> = enabled.iter().map(|bot| bot.name.as_str()).collect();

    let stops = running
        .keys()
        .filter(|name| !wanted.contains(name.as_str()))
        .map(|name| ReconcileAction::Stop(name.clone()));
    let starts = enabled
        .iter()
        .filter_map(|bot| match running.get(&bot.name) {
            None => Some(ReconcileAction::Start((*bot).clone())),
            Some(port) if *port != bot.port => Some(ReconcileAction::Restart((*bot).clone())),
            Some(_) => None,
        });
    stops.chain(starts).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(name: &str, port: u16, enabled: bool) -> BotManifest {
        BotManifest {
            name: name.to_string(),
            title: name.to_string(),
            description: String::new(),
            port,
            enabled,
            created_at: String::new(),
        }
    }

    fn running(entries: &[(&str, u16)]) -> BTreeMap<String, u16> {
        entries
            .iter()
            .map(|(name, port)| (name.to_string(), *port))
            .collect()
    }

    #[test]
    fn an_enabled_bot_that_is_not_running_is_started() {
        let alpha = bot("alpha", 18800, true);
        assert_eq!(
            plan_reconcile(std::slice::from_ref(&alpha), &running(&[])),
            [ReconcileAction::Start(alpha)]
        );
    }

    #[test]
    fn a_disabled_bot_that_is_running_is_stopped() {
        let plan = plan_reconcile(&[bot("alpha", 18800, false)], &running(&[("alpha", 18800)]));
        assert_eq!(plan, [ReconcileAction::Stop("alpha".into())]);
    }

    #[test]
    fn a_running_bot_whose_folder_is_gone_is_stopped() {
        let plan = plan_reconcile(&[], &running(&[("gone", 18800)]));
        assert_eq!(plan, [ReconcileAction::Stop("gone".into())]);
    }

    #[test]
    fn a_bot_on_a_new_port_is_restarted() {
        let alpha = bot("alpha", 18805, true);
        let plan = plan_reconcile(std::slice::from_ref(&alpha), &running(&[("alpha", 18800)]));
        assert_eq!(plan, [ReconcileAction::Restart(alpha)]);
    }

    #[test]
    fn nothing_changes_when_disk_and_processes_agree() {
        let plan = plan_reconcile(
            &[bot("alpha", 18800, true), bot("beta", 18801, false)],
            &running(&[("alpha", 18800)]),
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn stops_come_before_starts() {
        let beta = bot("beta", 18800, true);
        let plan = plan_reconcile(std::slice::from_ref(&beta), &running(&[("alpha", 18800)]));
        assert_eq!(
            plan,
            [
                ReconcileAction::Stop("alpha".into()),
                ReconcileAction::Start(beta)
            ]
        );
    }
}
