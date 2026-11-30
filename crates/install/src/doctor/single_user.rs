use super::*;

/// The staged client must never run a sign-in check in the owner's CLI home.
pub(super) fn checks(sys: &dyn System, cfg: &Config) -> Vec<Check> {
    let env = sys.env();
    let root = env.home.join(crate::client::single_user::STATE);
    let mut checks = vec![Check::warn(
        "single-user Mac",
        "attended, single-person host",
        "use separate service accounts on shared or unattended hosts",
    )];
    if cfg.main_node()
        || sys.exists(&service::system_unit_path(crate::Os::MacOs, Service::Hub))
        || sys.exists(&service::unit_path(env, Service::Hub))
    {
        checks.push(
            if cfg.single_user.as_ref().is_some_and(|p| p.sleep_capable) {
                Check::fail(
                    "main node",
                    "sleep-capable hub or controller",
                    "keep the main node awake",
                )
            } else {
                Check::warn(
                    "main node",
                    "this Mac runs the hub or controller",
                    "keep the main node awake",
                )
            },
        );
    }
    checks.push(
        match crate::client::single_user::check_credentials(sys, cfg, &root) {
            Ok(()) => Check::ok(
                "stack credentials",
                "file logins and fleet bot identity verified",
            ),
            Err(e) => Check::fail(
                "stack credentials",
                e.to_string(),
                "check the private stack login files",
            ),
        },
    );
    checks.push(Check::fail(
        "single-user Seatbelt",
        "this binary cannot verify the single-user launcher",
        "install the checked single-user launcher",
    ));
    checks
}
