# Installation profiles

## Slack status channel

After [setting up Slack Q&A](install.md#slack-qa-and-status), invite the same bot
to a separate private channel for hourly status digests. Set its channel ID in
the server user's configuration.

```toml
[slack]
# Alongside the existing Q&A settings
status_channel = "C12345679"
```

Apply the steps printed by `hgl-ai server install --slack --keep-token --print-root-steps`
to refresh hub permissions and restart the console and Slack adapter. The Q&A app
scopes and tokens cover both channels. Run `hgl-ai doctor` as the server user to
check whether `status_channel` is set. Leaving it unset disables hourly digests.
