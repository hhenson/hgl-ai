use super::*;

impl Bus {
    /// Connect with the host configuration: `hub.url` and the credential in
    /// `hub.token_file` (or `HGL_AI_HUB_CREDENTIAL`, see [`Config::token_file`]).
    pub async fn connect(cfg: &Config) -> Result<Bus> {
        let cred = read_credential(&cfg.token_file()?)?;
        Box::pin(Self::connect_configured(cfg, cred)).await
    }

    /// Connect for read-only durable consumer inspection. A single-user host's normal
    /// role rules apply, except that an admin NKey may use its direct hub permissions.
    /// Every connection still applies the configured note intake policy.
    pub async fn connect_inbox_info(cfg: &Config) -> Result<Bus> {
        let cred = read_credential(&cfg.token_file()?)?;
        if cfg.single_user.is_none() || cred.as_ref().and_then(Credential::role) != Some("admin") {
            return Box::pin(Self::connect_configured(cfg, cred)).await;
        }
        Self::open_with_intake(cfg, cred).await
    }

    /// Apply the same intake policy when a service supplies its own credential.
    pub async fn connect_configured(cfg: &Config, cred: Option<Credential>) -> Result<Bus> {
        crate::privilege::check_selected(cfg, cred.as_ref())?;
        if cfg.single_user.is_some()
            && !matches!(&cred, Some(Credential::Nkey { role: Some(role), .. }) if matches!(role.as_str(), "seat" | "builder" | "screen"))
        {
            return Err(BusError::Nats(
                "single-user intake requires a role-specific hub NKey".into(),
            ));
        }
        let bus = Self::open_with_intake(cfg, cred).await?;
        if cfg.single_user.is_some() && bus.api_prefix != HUB_API_PREFIX {
            return Err(BusError::Nats(
                "single-user intake requires a role-account hub".into(),
            ));
        }
        Ok(bus)
    }

    async fn open_with_intake(cfg: &Config, cred: Option<Credential>) -> Result<Bus> {
        let intake = Intake::new(cfg)?;
        let mut bus = Box::pin(Bus::open(
            &cfg.hub.url,
            cred,
            format!("hgl-ai {}", cfg.host),
        ))
        .await?;
        bus.intake = Arc::new(intake);
        let name = std::env::var("HGL_AI_SEAT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cfg.host.clone());
        // A service and the local seats can publish with different keys on
        // the same host. Keep the service's hub user for signed intake.
        let local = Seat::new(name).ok();
        let user = bus.note_sender.take();
        let sender = match bus.credential_role() {
            Some(role) if role != "seat" => user.or(local),
            _ => local.or(user),
        };
        bus.note_sender = match (&cfg.single_user, bus.nkey_public()) {
            (Some(policy), Some(key)) => sender
                .filter(|seat| policy.seat_keys.get(seat) == Some(&key))
                .or_else(|| {
                    policy
                        .seat_keys
                        .iter()
                        .find(|(_, k)| **k == key)
                        .map(|(seat, _)| seat.clone())
                }),
            _ => sender,
        };
        Ok(bus)
    }

    /// Connect to `url`, with an optional token.
    pub async fn connect_url(url: &str, token: Option<String>) -> Result<Bus> {
        Bus::open(url, token.map(Credential::Token), "hgl-ai".to_string()).await
    }

    /// Connect to `url` with a credential.
    pub async fn connect_with(url: &str, cred: Option<Credential>) -> Result<Bus> {
        Bus::open(url, cred, "hgl-ai".to_string()).await
    }

    /// Who this connection is: `hub user NAME (ROLE)` or `shared token`.
    pub fn who(&self) -> &str {
        &self.who
    }

    /// The hub URL this connection was opened with.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether this user reached JetStream through a separate role account.
    pub fn uses_role_account(&self) -> bool {
        self.api_prefix == HUB_API_PREFIX
    }

    /// Wait until everything published on this connection reached the hub.
    pub async fn flush(&self) -> Result<()> {
        self.client
            .flush()
            .await
            .map_err(|e| nats("flushing the connection", e))
    }
}
