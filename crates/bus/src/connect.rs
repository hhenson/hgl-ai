use super::*;

impl Bus {
    /// Connect with the host configuration: `hub.url` and the credential in
    /// `hub.token_file` (or `HGL_AI_HUB_CREDENTIAL`, see [`Config::token_file`]).
    pub async fn connect(cfg: &Config) -> Result<Bus> {
        let cred = read_credential(&cfg.token_file()?)?;
        Bus::open(&cfg.hub.url, cred, format!("hgl-ai {}", cfg.host)).await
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

    /// Wait until everything published on this connection reached the hub.
    pub async fn flush(&self) -> Result<()> {
        self.client
            .flush()
            .await
            .map_err(|e| nats("flushing the connection", e))
    }
}
