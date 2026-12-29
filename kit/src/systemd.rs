//! Environment for contacting the systemd user manager.

/// Address the effective user's manager, including when invoked without a login session.
pub fn user_manager_env() -> [(&'static str, String); 2] {
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    let bus = format!("unix:path={runtime}/bus");
    [
        ("XDG_RUNTIME_DIR", runtime),
        ("DBUS_SESSION_BUS_ADDRESS", bus),
    ]
}
