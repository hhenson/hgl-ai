use super::*;

/// The staged client must never run a sign-in check in the owner's CLI home.
pub(super) async fn checks(sys: &dyn System, hub: &impl Hub, cfg: &Config) -> Vec<Check> {
    let env = sys.env();
    let root = env.home.join(crate::client::single_user::STATE);
    let mut checks = vec![Check::warn(
        "single-user Mac",
        "attended, single-person host",
        "use separate service accounts on shared or unattended hosts",
    )];
    checks.extend(isolation::checks(env, cfg));
    if cfg.main_node()
        || sys.exists(&service::system_unit_path(sys, Service::Hub))
        || sys.exists(&service::unit_path(sys, Service::Hub))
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
    let seat = root.join("seat.nk");
    let boundary = match crate::client::single_user::hub_key(&seat, "seat") {
        Ok((_, credential)) => hub.boundary_credential(cfg, credential).await,
        Err(_) => Err("missing stack seat credential".into()),
    };
    checks.push(match boundary {
        Ok(Some(b)) if b.accounts && b.wrote.is_empty() => Check::warn(
            "hub boundary",
            "role accounts served and no canary write observed",
            "audit the account layout on the hub",
        ),
        Ok(Some(b)) if !b.accounts => Check::fail(
            "hub boundary",
            "the stack seat connects to a single-account hub",
            "configure separate hub role accounts",
        ),
        Ok(Some(_)) => Check::fail(
            "hub boundary",
            "the hub stored a canary write outside the seat role",
            "audit the role account grants on the hub",
        ),
        _ => Check::fail(
            "hub boundary",
            "cannot verify role-account isolation with the stack seat credential",
            "check the role accounts and canary on the hub",
        ),
    });
    checks.push(Check::fail(
        "single-user Seatbelt",
        "this binary cannot verify the single-user launcher",
        "install the checked single-user launcher",
    ));
    checks
}
