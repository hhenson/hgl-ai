//! How full the hub's store is, by the hub's own account (hgl-ai#3941). A full one
//! refuses every write, so this asks the monitor port and sends no request.
use crate::{
    client::{Host, Limits},
    hub,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Check;
use serde_json::Value;
use std::net::SocketAddrV4;

const ROW: &str = "hub store";
const CONSUMERS_ROW: &str = "hub consumers";

#[derive(Debug, PartialEq)]
pub struct Store {
    pub used: u64,
    pub limit: u64,
}

struct Installed {
    monitor: SocketAddrV4,
    name: String,
    consumers: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveConsumers {
    Limit(u64),
    Unlimited,
    Unset,
}

pub fn checks(sys: &dyn System, host: &Host, limits: &Limits) -> Vec<Check> {
    let read = installed(host).and_then(|hub| {
        let varz = fetch(sys, hub.monitor, &hub.name)?;
        Ok((hub.consumers, varz))
    });
    let store = read
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e:#}"))
        .and_then(|(_, varz)| stated(varz));
    let consumers = read
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e:#}"))
        .map(|(configured, varz)| (*configured, live_consumers(varz)));
    vec![row(store, limits), consumers_row(consumers)]
}

/// The monitor address, server name and configured consumer limit of the installed hub.
fn installed(host: &Host) -> Result<Installed> {
    let text = conf(host)?;
    let parsed =
        crate::conf::parse(&text).map_err(|_| anyhow::anyhow!("invalid NATS configuration"))?;
    Ok(Installed {
        monitor: monitor_from(&parsed)?,
        name: hub::checked_name(&text)?,
        consumers: configured_consumers(&parsed),
    })
}

fn conf(host: &Host) -> Result<String> {
    let conf = host.managed.read(&host.base.join("nats/nats.conf"))?;
    conf.context("no hub configuration")
}

/// `[hub_store]` of the host file: where the bridge reads the store, and the figures in
/// force, the defaults too, since it has none of its own (hgl-ai#4021). The hub's server
/// name is not in it: it changes with every change of the hub's configuration.
pub fn table(host: &Host, limits: &Limits) -> Result<toml::Table> {
    let mut table = toml::Table::new();
    table.insert("monitor".into(), monitor(&conf(host)?)?.to_string().into());
    table.insert("warn_percent".into(), limits.store_warn_percent.into());
    table.insert("fail_percent".into(), limits.store_fail_percent.into());
    Ok(table)
}

fn monitor_from(conf: &crate::conf::Value) -> Result<SocketAddrV4> {
    let at = conf.get("http").and_then(crate::conf::Value::as_str);
    Ok(at.context("the hub has no monitor port")?.parse()?)
}

fn monitor(conf: &str) -> Result<SocketAddrV4> {
    let parsed =
        crate::conf::parse(conf).map_err(|_| anyhow::anyhow!("invalid NATS configuration"))?;
    monitor_from(&parsed)
}

fn configured_consumers(conf: &crate::conf::Value) -> Option<i64> {
    conf.get("jetstream")?
        .get("limits")?
        .get("default_max_consumers")?
        .as_str()?
        .parse()
        .ok()
}

fn fetch(sys: &dyn System, monitor: SocketAddrV4, name: &str) -> Result<Value> {
    let url = format!("http://{monitor}/varz");
    let out = sys.run(
        &Cmd::new("/usr/bin/curl")
            .args(["-q", "-fsS", "--noproxy", "*", &url])
            .bounded_output(1 << 20),
    )?;
    ensure!(out.ok(), "the hub's monitor port does not answer");
    let varz: Value = serde_json::from_str(&out.stdout)?;
    ensure!(varz["server_name"] == name, "another hub answers");
    Ok(varz)
}

fn stated(varz: &Value) -> Result<Store> {
    let store = &varz["jetstream"];
    let used = store["stats"]["storage"].as_u64();
    let limit = store["config"]["max_storage"].as_u64().filter(|n| *n > 0);
    let (used, limit) = used.zip(limit).context("the hub does not state it")?;
    Ok(Store { used, limit })
}

fn live_consumers(varz: &Value) -> LiveConsumers {
    match varz["jetstream"]["limits"]["default_max_consumers"].as_i64() {
        Some(n) if n > 0 => LiveConsumers::Limit(n as u64),
        Some(-1) => LiveConsumers::Unlimited,
        _ => LiveConsumers::Unset,
    }
}

fn consumers_row(state: Result<(Option<i64>, LiveConsumers)>) -> Check {
    match state {
        Ok((Some(want), LiveConsumers::Limit(live))) if want > 0 && want as u64 == live => {
            Check::ok(
                CONSUMERS_ROW,
                format!("{live} per stream (stream_consumers of the hub's profile)"),
            )
        }
        Ok((None, LiveConsumers::Limit(live))) => Check::warn(
            CONSUMERS_ROW,
            format!("{live} per stream (server default; not set in the hub's configuration)"),
            "run install apply to set stream_consumers on the hub",
        ),
        Ok((None, LiveConsumers::Unset)) => Check::warn(
            CONSUMERS_ROW,
            "not set on the running hub (server default applies)",
            "run install apply to set stream_consumers on the hub",
        ),
        Ok((_, LiveConsumers::Unlimited)) => Check::warn(
            CONSUMERS_ROW,
            "unlimited (-1) on the running hub (outside stream_consumers bounds)",
            "run install apply to set stream_consumers on the hub",
        ),
        Ok((Some(want), LiveConsumers::Limit(live))) => Check::warn(
            CONSUMERS_ROW,
            format!(
                "{live} per stream on the running hub, but the hub's configuration sets {want}"
            ),
            "run install apply to reload stream_consumers on the hub",
        ),
        Ok((Some(want), LiveConsumers::Unset)) => Check::warn(
            CONSUMERS_ROW,
            format!("not reported on the running hub, though the hub's configuration sets {want}"),
            "run install apply to set stream_consumers on the hub",
        ),
        Err(e) => Check::warn(
            CONSUMERS_ROW,
            format!("the live consumer limit is not known: {e:#}"),
            "check that the hub runs, then run doctor again",
        ),
    }
}

fn row(store: Result<Store>, limits: &Limits) -> Check {
    let (warn, fail) = (limits.store_warn_percent, limits.store_fail_percent);
    let figures = format!(
        "warns from {warn}% (limits.store_warn_percent), fails from {fail}% (limits.store_fail_percent)"
    );
    let Store { used, limit } = match store {
        Ok(store) => store,
        Err(e) => {
            return Check::warn(
                ROW,
                format!("how full it is is not known: {e:#}; {figures}"),
                "check that the hub runs, then run doctor again",
            );
        }
    };
    let percent = u128::from(used) * 100 / u128::from(limit);
    let gb = |bytes: u64| bytes as f64 / 1e9;
    let detail = format!(
        "{:.1} GB of {:.1} GB used, {percent}%; {figures}",
        gb(used),
        gb(limit)
    );
    let fix = "find the stream that fills it and make room: a full hub refuses every write";
    if percent >= fail.into() {
        Check::fail(ROW, detail, fix)
    } else if percent >= warn.into() {
        Check::warn(ROW, detail, fix)
    } else {
        Check::ok(ROW, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::Level;
    use serde_json::json;

    const LIMIT: u64 = 65536 << 20;

    fn at(percent: u64) -> Result<Store> {
        // The least use that is `percent` of the limit.
        let used = (LIMIT * percent).div_ceil(100);
        Ok(Store { used, limit: LIMIT })
    }

    #[test]
    fn the_store_warns_and_fails_from_the_figures_in_force() {
        let limits = Limits::default();
        for (percent, level) in [
            (0, Level::Ok),
            (59, Level::Ok),
            (60, Level::Warn),
            (84, Level::Warn),
            (85, Level::Fail),
            (101, Level::Fail),
        ] {
            assert_eq!(row(at(percent), &limits).level, level, "{percent}");
        }
        let just_under = Store {
            used: at(60).unwrap().used - 1,
            limit: LIMIT,
        };
        assert_eq!(row(Ok(just_under), &limits).level, Level::Ok);
        let own = Limits {
            store_warn_percent: 10,
            store_fail_percent: 20,
            ..limits
        };
        assert_eq!(row(at(10), &own).level, Level::Warn);
        assert_eq!(row(at(20), &own).level, Level::Fail);
    }

    #[test]
    fn the_row_states_used_limit_and_both_figures() {
        let store = Store {
            used: 14_700_000_000,
            limit: LIMIT,
        };
        assert_eq!(
            row(Ok(store), &Limits::default()).line(),
            "ok   hub store: 14.7 GB of 68.7 GB used, 21%; warns from 60% \
             (limits.store_warn_percent), fails from 85% (limits.store_fail_percent)"
        );
    }

    #[test]
    fn only_the_installed_hubs_own_figures_count() {
        struct Port(Option<Value>);
        impl System for Port {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                assert!(format!("{cmd}").contains("http://127.0.0.1:8323/varz"));
                let mut out = Output::success("");
                match &self.0 {
                    Some(varz) => out.stdout = varz.to_string(),
                    None => out.code = Some(7),
                }
                Ok(out)
            }
        }
        let port = monitor("port: 4322\nhttp: \"127.0.0.1:8323\"\n").unwrap();
        assert!(monitor("port: 4322\n").is_err());
        let ask = |varz| fetch(&Port(varz), port, "ours").and_then(|v| stated(&v));
        let varz = |name: &str, used: Value, limit: Value| {
            Some(json!({"server_name": name, "jetstream": {
                "config": {"max_storage": limit}, "stats": {"storage": used}}}))
        };
        assert_eq!(
            ask(varz("ours", json!(3), json!(9))).unwrap(),
            Store { used: 3, limit: 9 }
        );
        for bad in [
            None,
            varz("theirs", json!(3), json!(9)),
            varz("ours", json!(3), json!(0)),
            varz("ours", json!(3), json!(-1)),
            varz("ours", Value::Null, json!(9)),
            Some(json!({"server_name": "ours"})),
        ] {
            let check = row(ask(bad.clone()), &Limits::default());
            assert_eq!(check.level, Level::Warn, "{bad:?}");
            assert!(check.detail.contains("not known"), "{}", check.detail);
        }

        let conf_limit = |s| configured_consumers(&crate::conf::parse(s).unwrap());
        let with_limit = "jetstream { limits { default_max_consumers: 10000 } }";
        assert_eq!(conf_limit(with_limit), Some(10_000));
        assert_eq!(conf_limit("jetstream {}"), None);
        let with_unlimited = "jetstream { limits { default_max_consumers: -1 } }";
        assert_eq!(conf_limit(with_unlimited), Some(-1));

        let consumers = |configured: Option<i64>, varz| {
            let found = fetch(&Port(varz), port, "ours").map(|v| (configured, live_consumers(&v)));
            consumers_row(found)
        };
        let with = |name: &str, limit: Value| {
            Some(json!({"server_name": name, "jetstream": {
                "limits": {"default_max_consumers": limit}}}))
        };
        assert_eq!(
            consumers(Some(10_000), with("ours", json!(10000))).line(),
            "ok   hub consumers: 10000 per stream (stream_consumers of the hub's profile)"
        );
        // Pre-#5403 hub: NATS 2.15.3 fills server default 1000 in /varz without a limits block.
        let pre = consumers(None, with("ours", json!(1000)));
        assert_eq!(pre.level, Level::Warn);
        assert!(
            pre.detail.contains("1000 per stream")
                && pre.detail.contains("server default")
                && pre.detail.contains("not set in the hub's configuration"),
            "{}",
            pre.detail
        );
        // Explicit -1 (unlimited) is distinct from the server default.
        for configured in [None, Some(-1), Some(10_000)] {
            let check = consumers(configured, with("ours", json!(-1)));
            assert_eq!(check.level, Level::Warn, "{configured:?}");
            assert!(check.detail.contains("unlimited (-1)"), "{}", check.detail);
        }
        // Pending reload or live/config drift.
        let drift = consumers(Some(20_000), with("ours", json!(10000)));
        assert_eq!(drift.level, Level::Warn);
        assert!(
            drift.detail.contains("10000 per stream") && drift.detail.contains("20000"),
            "{}",
            drift.detail
        );
        // Missing or zero live value.
        for unset in [
            with("ours", json!(0)),
            with("ours", Value::Null),
            Some(json!({"server_name": "ours"})),
        ] {
            let check = consumers(None, unset.clone());
            assert_eq!(check.level, Level::Warn, "{unset:?}");
            assert!(check.detail.contains("not set"), "{}", check.detail);
            let check = consumers(Some(10_000), unset.clone());
            assert_eq!(check.level, Level::Warn, "{unset:?}");
            assert!(check.detail.contains("not reported"), "{}", check.detail);
        }
        for bad in [None, with("theirs", json!(10000))] {
            let check = consumers(Some(10_000), bad.clone());
            assert_eq!(check.level, Level::Warn, "{bad:?}");
            assert!(check.detail.contains("not known"), "{}", check.detail);
        }
    }
}
