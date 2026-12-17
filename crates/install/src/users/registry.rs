use super::*;

/// What a hub user may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// A client host: its bridge, agents and command line. Notes to seats, agent traffic
    /// for the owner, the shared buckets; never the owner's subjects.
    Seat,
    /// Dedicated host management agent. Its user name binds it to one label.
    Host,
    /// Operator credential for host restarts and management reads only.
    #[serde(rename = "host-restart")]
    HostRestart,
    /// The delegated landing service: a seat's rights and active repository configuration writes.
    Lander,
    /// A controller process's own credential on a shared host (hgl-ai#866): a seat's rights
    /// and review recipe imports, never the active gate recipe. Distinct from
    /// `ControllerBridge`, which owns only release decisions.
    Controller,
    /// The coordinator service: a seat's rights and `HGL_METRICS`.
    Coord,
    /// A builder service (`builder run`, docs/build.md BUILD-15): a seat's rights and the
    /// local build verdicts (`HGL_STATE/verdict.*`), which no seat may write.
    Builder,
    /// The owner's console: the owner's subjects, `HGL_THREADS`, `tick` notes.
    Console,
    /// The console's page in a browser, over WebSocket (docs/owner.md §3): reads and
    /// watches [`VIEWER_BUCKETS`] and nothing else. Its subject permissions are read-only,
    /// but replies are not enforced until hgl-ai#141: with one NATS account, JetStream
    /// replies let any role write any subject.
    Viewer,
    /// Slack Q&A: owner actions, its own feed and delivery state.
    Slack,
    /// The controller's intake screen: its inbox, replies, rules and log.
    Screen,
    /// The controller's rule writer and screen log reader.
    #[serde(rename = "screen-rules")]
    ScreenRules,
    /// Owner-held pre-check rule writer.
    #[serde(rename = "precheck-rules")]
    PrecheckRules,
    /// Runs judgement models for the coordinator.
    Precheck,
    /// Durable release decisions for a headless controller's bridge (hgl-ai#764).
    #[serde(rename = "controller-bridge")]
    ControllerBridge,
    /// The ticks-only scheduler service (hgl-ai#786, hgl-ai#1018): holds its lease,
    /// writes `HGL_TIMERS`, reads `HGL_STATE/schedule.>` and publishes `tick` events.
    Scheduler,
    /// Publishes Forgejo issue, comment, review, push and merge events.
    #[serde(rename = "forge-adaptor")]
    ForgeAdaptor,
    /// Pulls and acknowledges the provisioned Forge backup tick feed.
    #[serde(rename = "forge-backup")]
    ForgeBackup,
    /// Publishes verified review imports from supervised turns only.
    #[serde(rename = "review-recipe")]
    ReviewRecipe,
    /// Everything: provisioning the stream and buckets (`hgl-ai init`, `server install`).
    Admin,
}

impl Role {
    pub const ALL: [Role; 20] = [
        Role::Seat,
        Role::Host,
        Role::HostRestart,
        Role::Lander,
        Role::Controller,
        Role::Coord,
        Role::Builder,
        Role::Console,
        Role::Viewer,
        Role::Slack,
        Role::Screen,
        Role::ScreenRules,
        Role::PrecheckRules,
        Role::Precheck,
        Role::ControllerBridge,
        Role::Scheduler,
        Role::ForgeAdaptor,
        Role::ForgeBackup,
        Role::ReviewRecipe,
        Role::Admin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Seat => "seat",
            Role::Host => "host",
            Role::HostRestart => "host-restart",
            Role::Lander => "lander",
            Role::Controller => "controller",
            Role::Coord => "coord",
            Role::Builder => "builder",
            Role::Console => "console",
            Role::Viewer => "viewer",
            Role::Slack => "slack",
            Role::Screen => "screen",
            Role::ScreenRules => "screen-rules",
            Role::PrecheckRules => "precheck-rules",
            Role::Precheck => "precheck",
            Role::ControllerBridge => "controller-bridge",
            Role::Scheduler => "scheduler",
            Role::ForgeAdaptor => "forge-adaptor",
            Role::ForgeBackup => "forge-backup",
            Role::ReviewRecipe => "review-recipe",
            Role::Admin => "admin",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        Role::ALL
            .into_iter()
            .find(|r| r.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown hub role {s:?}: seat, host, host-restart, lander, coord, builder, console, viewer, slack, screen, screen-rules, precheck-rules, precheck, controller, controller-bridge, scheduler, forge-adaptor, forge-backup, review-recipe or admin"
                )
            })
    }
}

/// One registered user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    pub role: Role,
    /// The public NKey (`U...`).
    pub nkey: String,
    pub created_at: String,
    /// Present only for a controller credential issued for a specific seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<hgl_ai_proto::Seat>,
}

/// A removal the hub has not confirmed: the key it may still accept, and whose it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revoked {
    pub name: String,
    pub nkey: String,
}

/// Saved in the same registry write as the replacement user. Never store
/// seeds or host paths here. Once observed, the cutoff is immutable on retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRotation {
    pub name: String,
    pub predecessor: String,
    pub through: Option<u64>,
}

/// `<data_dir>/hub-users.toml`
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    /// The handoff id of a system install whose server step wrote this and whose last
    /// step (`server user apply --handoff ID`, after the hub starts and `init` provisions
    /// as its admin) has not run: user changes wait for it, so none lands between them,
    /// and only that step ends it (hgl-ai#1624).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_rotation: Option<ReleaseRotation>,
    /// Keys removed here that the hub has not yet confirmed no longer serving: kept
    /// until a change it confirms, which finishes them (hgl-ai#1623). Each is bound to
    /// the key it revokes, so a later user of the same name is not touched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoking: Vec<Revoked>,
    #[serde(default, rename = "user")]
    pub users: Vec<User>,
    /// A public key with no rights, new at each write of `nats.conf` and never stored:
    /// the hub accepts it only once it serves that very file (`server user add`).
    #[serde(skip)]
    pub probe: Option<String>,
}

pub fn registry_path(data_dir: &Path) -> PathBuf {
    data_dir.join("hub-users.toml")
}

/// Where `server` writes the credential of `name`: `<config_dir>/hub-users/<name>.cred`.
pub fn cred_path(config_dir: &Path, name: &str) -> PathBuf {
    config_dir.join("hub-users").join(format!("{name}.cred"))
}

/// User names: like host labels, `[a-z0-9][a-z0-9_-]{0,31}`.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && (name.len() <= 32 || host_label(name).is_ok() || deploy_controller(name).is_some())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && !name.starts_with(['-', '_']);
    if ok {
        Ok(())
    } else {
        Err(other(format!(
            "hub user name {name:?}: use [a-z0-9_-], at most 32, starting with a letter or digit"
        )))
    }
}

impl Registry {
    pub fn load(sys: &dyn System, data_dir: &Path) -> Result<Registry> {
        let p = registry_path(data_dir);
        if !sys.exists(&p) {
            return Ok(Registry::default());
        }
        let text = sys.read_to_string(&p).map_err(io_at(&p))?;
        toml::from_str(&text).map_err(|e| other(format!("{}: {e}", p.display())))
    }

    pub fn save(&self, sys: &dyn System, data_dir: &Path) -> Result<()> {
        let p = registry_path(data_dir);
        let body = toml::to_string_pretty(self)
            .map_err(|e| other(format!("serialising the hub users: {e}")))?;
        let text =
            format!("# hgl-ai hub users, written by `hgl-ai server`; public keys only.\n{body}");
        // A trusted directory can expose the public bindings to service
        // accounts without granting access to the private registry. Invalidate
        // before changing it so a failed write cannot leave obsolete authority.
        let readers = data_dir.join("review-authority");
        let view = registry_path(&readers);
        let enabled = sys.exists(&readers);
        if enabled {
            sys.write(&view, b"user = []\n", 0o644)
                .map_err(io_at(&view))?;
        }
        sys.write(&p, text.as_bytes(), token::MODE)
            .map_err(io_at(&p))?;
        self.refresh_review_view(sys, data_dir)
    }

    pub(crate) fn refresh_review_view(&self, sys: &dyn System, data_dir: &Path) -> Result<()> {
        let readers = data_dir.join("review-authority");
        if !sys.exists(&readers) {
            return Ok(());
        }
        let view = registry_path(&readers);
        if self.installing.is_some() {
            sys.write(&view, b"user = []\n", 0o644)
                .map_err(io_at(&view))?;
        } else {
            let public = Registry {
                users: self
                    .users
                    .iter()
                    .filter(|u| {
                        (matches!(u.role, Role::Seat | Role::Coord)
                            || (u.role == Role::Controller && u.seat.is_some()))
                            && !self
                                .revoking
                                .iter()
                                .any(|r| r.name == u.name || r.nkey == u.nkey)
                    })
                    .cloned()
                    .collect(),
                ..Default::default()
            };
            let body = toml::to_string(&public).map_err(|e| other(e.to_string()))?;
            sys.write(&view, body.as_bytes(), 0o644)
                .map_err(io_at(&view))?;
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|u| u.name == name)
    }

    /// Add `name` with a fresh key, or give it a fresh key (`rotate`). Returns the
    /// credential text, to be written once and never printed.
    pub fn issue(&mut self, name: &str, role: Role, rotate: bool) -> Result<String> {
        self.issue_for_seat(name, role, rotate, None)
    }

    pub fn issue_for_seat(
        &mut self,
        name: &str,
        role: Role,
        rotate: bool,
        seat: Option<&hgl_ai_proto::Seat>,
    ) -> Result<String> {
        if seat.is_some_and(|s| role != Role::Controller || s.is_reserved()) {
            return Err(other(
                "--seat requires --role controller and a non-reserved seat name",
            ));
        }
        let kp = nkeys::KeyPair::new_user();
        let seed = kp
            .seed()
            .map_err(|e| other(format!("making an NKey: {e}")))?;
        self.register(name, role, &kp.public_key(), rotate)?;
        if let Some(seat) = seat {
            self.users
                .iter_mut()
                .find(|u| u.name == name)
                .expect("registered user")
                .seat = Some(seat.clone());
        }
        Ok(Credential::render_for_seat(
            name,
            role.as_str(),
            &seed,
            seat,
        ))
    }

    /// Add `name` by a public NKey whose seed stays on its host (a host that made its own
    /// key pair; docs/fleet.md FLEET-10), or replace its key (`rotate`). No secret is
    /// written here.
    pub fn register(&mut self, name: &str, role: Role, nkey: &str, rotate: bool) -> Result<()> {
        check_name(name)?;
        if role == Role::Host {
            if deploy_controller(name).is_some() {
                if self.users.iter().any(|u| {
                    u.role == Role::Host && u.name != name && deploy_controller(&u.name).is_some()
                }) {
                    return Err(other("a hub deploy user already exists"));
                }
            } else {
                host_label(name)?;
            }
        }
        check_public_key(nkey)?;
        if let Some(u) = self.get(name)
            && !rotate
        {
            return Err(other(format!(
                "hub user {name} exists (role {}); --rotate gives it a new key and voids the old credential",
                u.role
            )));
        }
        if let Some(u) = self.users.iter().find(|u| u.nkey == nkey && u.name != name) {
            return Err(other(format!("that key is already hub user {}", u.name)));
        }
        // Its removal may not be finished: an old credential file of it may remain, and
        // the hub may not have confirmed anything yet (hgl-ai#1623).
        if let Some(r) = self.revoking.iter().find(|r| r.nkey == nkey) {
            return Err(other(format!(
                "that key's removal from hub user {} is not finished; run \
                 `hgl-ai server user apply` first",
                r.name
            )));
        }
        let user = User {
            name: name.to_string(),
            role,
            nkey: nkey.to_string(),
            created_at: hgl_ai_proto::utc_now_stamp(),
            seat: None,
        };
        self.users.retain(|u| u.name != name);
        self.users.push(user);
        self.users.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.users.len();
        self.users.retain(|u| u.name != name);
        self.users.len() != before
    }

    /// Hold the removal of `name`'s key `nkey` pending until the hub confirms it.
    pub fn revoke(&mut self, name: &str, nkey: &str) {
        let r = Revoked {
            name: name.to_string(),
            nkey: nkey.to_string(),
        };
        if !self.revoking.contains(&r) {
            self.revoking.push(r);
        }
    }

    /// Whether a removal of a key of `name` is pending.
    pub fn is_revoking(&self, name: &str) -> bool {
        self.revoking.iter().any(|r| r.name == name)
    }
}

/// A user's public NKey: `U...`, checksum valid.
pub fn check_public_key(k: &str) -> Result<()> {
    if k.starts_with('U') && nkeys::KeyPair::from_public_key(k).is_ok() {
        Ok(())
    } else {
        Err(other("expected a user's public NKey (U...)"))
    }
}

/// A short fingerprint of a public key, for comparing it by eye: the first 16 hex
/// digits of its SHA-256, in groups of four.
pub fn fingerprint(nkey: &str) -> String {
    use sha2::Digest as _;
    let h = hex::encode(sha2::Sha256::digest(nkey.as_bytes()));
    h.as_bytes()[..16]
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("-")
}

/// Write a credential (mode 0600, its directory 0700).
pub fn write_cred(sys: &dyn System, path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        sys.mkdir(dir).map_err(io_at(dir))?;
        if !sys.dry_run() {
            sys.chmod(dir, 0o700).map_err(io_at(dir))?;
        }
    }
    sys.write(path, text.as_bytes(), token::MODE)
        .map_err(io_at(path))
}

/// The underscore keeps this namespace disjoint from every LABEL-host.
pub(crate) fn deploy_controller(name: &str) -> Option<hgl_ai_proto::Seat> {
    hgl_ai_proto::Seat::new(name.strip_prefix("deploy_")?)
        .ok()
        .filter(|s| !s.is_reserved())
}

pub fn host_label(name: &str) -> Result<&str> {
    name.strip_suffix("-host")
        .filter(|label| {
            !label.is_empty()
                && label.len() <= 32
                && !matches!(*label, hgl_ai_proto::BROADCAST | hgl_ai_proto::SCREEN)
                && !label.starts_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .ok_or_else(|| other("host user must be LABEL-host"))
}
