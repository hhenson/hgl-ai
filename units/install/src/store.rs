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

pub fn checks(sys: &dyn System, host: &Host, limits: &Limits) -> Vec<Check> {
    let varz = installed(host).and_then(|(monitor, name)| fetch(sys, monitor, &name));
    let store = varz
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e:#}"))
        .and_then(stated);
    let consumers = varz
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e:#}"))
        .map(default_max_consumers);
    vec![row(store, limits), consumers_row(consumers)]
}

/// The monitor address and the server name of the hub that is installed here.
fn installed(host: &Host) -> Result<(SocketAddrV4, String)> {
    let conf = conf(host)?;
    Ok((monitor(&conf)?, hub::checked_name(&conf)?))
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

fn monitor(conf: &str) -> Result<SocketAddrV4> {
    let conf =
        crate::conf::parse(conf).map_err(|_| anyhow::anyhow!("invalid NATS configuration"))?;
    let at = conf.get("http").and_then(crate::conf::Value::as_str);
    Ok(at.context("the hub has no monitor port")?.parse()?)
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

fn default_max_consumers(varz: &Value) -> Option<u64> {
    varz["jetstream"]["limits"]["default_max_consumers"]
        .as_u64()
        .filter(|n| *n > 0)
}

fn consumers_row(limit: Result<Option<u64>>) -> Check {
    match limit {
        Ok(Some(n)) => Check::ok(
            CONSUMERS_ROW,
            format!("{n} per stream (stream_consumers of the hub's profile)"),
        ),
        Ok(None) => Check::warn(
            CONSUMERS_ROW,
            "not set on the running hub (server default applies)",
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

        let consumers = |varz| {
            let found = fetch(&Port(varz), port, "ours").map(|v| default_max_consumers(&v));
            consumers_row(found)
        };
        let with = |name: &str, limit: Value| {
            Some(json!({"server_name": name, "jetstream": {
                "limits": {"default_max_consumers": limit}}}))
        };
        assert_eq!(
            consumers(with("ours", json!(10000))).line(),
            "ok   hub consumers: 10000 per stream (stream_consumers of the hub's profile)"
        );
        for unset in [
            with("ours", json!(0)),
            with("ours", json!(-1)),
            with("ours", Value::Null),
            Some(json!({"server_name": "ours"})),
        ] {
            let check = consumers(unset.clone());
            assert_eq!(check.level, Level::Warn, "{unset:?}");
            assert!(check.detail.contains("not set"), "{}", check.detail);
        }
        for bad in [None, with("theirs", json!(10000))] {
            let check = consumers(bad.clone());
            assert_eq!(check.level, Level::Warn, "{bad:?}");
            assert!(check.detail.contains("not known"), "{}", check.detail);
        }
    }
}
