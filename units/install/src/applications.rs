// Installed processes for the first Linux deployment (#2675). Only the kit
// assigns identities and grants. A second deploy key serves the local agent.
pub const APPLICATIONS: &[&str] = &[
    "rules",
    "state",
    "usage",
    "forge",
    "coordinator",
    "lander",
    "builder",
    "tester",
    "bridge",
    "deploy",
    "deploy-agent",
    "notifier",
    "console",
    "scheduler",
    "watcher",
    "owner",
];
