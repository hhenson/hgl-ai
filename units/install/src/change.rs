//! What differs between two configurations of the hub, right by right (hgl-ai#4080). A
//! running server takes what is only added, and a larger store, by a reload.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{hub::nats::IDENTITY_MARK, testing::layout::local_subject};

use crate::{
    conf::{Value, parse},
    hub::{APART, carries},
};

/// What keeps a change from being a reload.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    /// Each right that is taken away, and whose it was.
    pub lost: Vec<String>,
    /// Each setting that a running server does not take.
    pub settings: Vec<String>,
    /// Any setting outside the accounts differs, including one a running server takes by reload.
    pub any_setting: bool,
    /// Among `lost` is a key or a whole account.
    pub ends: bool,
}

impl Change {
    pub fn only_adds(&self) -> bool {
        self.lost.is_empty() && self.settings.is_empty()
    }

    /// What the change does that a reload cannot, one phrase for each kind.
    pub fn reasons(&self) -> Vec<String> {
        let mut out = self.settings.clone();
        if !self.lost.is_empty() {
            out.push(format!(
                "these rights would be taken away, and a version in use may need them: {}",
                self.lost.join("; ")
            ));
        }
        out
    }
}

struct User {
    key: String,
    identity: String,
    publish: BTreeSet<String>,
    subscribe: BTreeSet<String>,
    /// What it is denied, and all else that its entry says.
    rest: String,
}

fn strings(v: Option<&Value>) -> BTreeSet<String> {
    let items = v.map(Value::items).unwrap_or_default();
    let texts = items.into_iter().filter_map(Value::as_str);
    texts.map(str::to_owned).collect()
}

fn items<'a>(account: &'a Value, key: &str) -> Vec<&'a Value> {
    account.get(key).map(Value::items).unwrap_or_default()
}

/// The entries of a map, but those of `keys`.
fn without(v: &Value, keys: &[&str]) -> Vec<(String, Value)> {
    let entries = v.entries().iter();
    let other = entries.filter(|(k, _)| !keys.contains(&k.as_str()));
    other.cloned().collect()
}

fn user(v: &Value) -> Result<User> {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
    let key = text(v.get("nkey")).context("a user of the hub without a key")?;
    let permissions = v.get("permissions").context("a user without permissions")?;
    let side = |name: &str| permissions.get(name).context("a user without permissions");
    let (publish, subscribe) = (side("publish")?, side("subscribe")?);
    let mark = format!("{IDENTITY_MARK}.");
    let denied = strings(subscribe.get("deny"));
    let identity = denied.iter().find_map(|d| d.strip_prefix(&mark));
    Ok(User {
        identity: identity.context("a user without an identity")?.into(),
        publish: strings(publish.get("allow")),
        subscribe: strings(subscribe.get("allow")),
        rest: format!(
            "{denied:?} {:?} {:?} {:?} {:?}",
            without(publish, &["allow"]),
            without(subscribe, &["allow", "deny"]),
            without(permissions, &["publish", "subscribe"]),
            without(v, &["nkey", "permissions"])
        ),
        key,
    })
}

/// The settings beside the accounts. The server's name is no setting of its own: it says
/// which configuration it is.
fn settings(conf: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (key, value) in without(conf, &["server_name", "accounts"]) {
        match &value {
            Value::Map(inner) => {
                out.extend(inner.iter().map(|(k, v)| (format!("{key}.{k}"), v.clone())))
            }
            _ => drop(out.insert(key, value)),
        }
    }
    out
}

/// The limits of the store, which a running server lets grow and not shrink.
const LIMITS: [&str; 2] = ["jetstream.max_memory_store", "jetstream.max_file_store"];

/// The one block of limits that this installer writes. The server reads its number anew at
/// each consumer that is made, and one that is there stays, so any number is a reload.
const CONSUMERS: &str = "jetstream.limits";

fn only_consumers(limits: Option<&Value>) -> bool {
    limits.is_none_or(|l| {
        matches!(l, Value::Map(_)) && without(l, &["default_max_consumers"]).is_empty()
    })
}

fn compare_settings(old: &Value, new: &Value) -> (Vec<String>, bool) {
    let (old, new) = (settings(old), settings(new));
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    let changed: Vec<_> = keys
        .into_iter()
        .filter(|k| old.get(*k) != new.get(*k))
        .collect();
    let any = !changed.is_empty();
    let named = changed.into_iter().filter_map(|key| {
        if key == CONSUMERS && only_consumers(old.get(key)) && only_consumers(new.get(key)) {
            return None;
        }
        let size = |of: &BTreeMap<String, Value>| of.get(key)?.as_str()?.parse::<u64>().ok();
        match (LIMITS.contains(&key.as_str()), size(&old), size(&new)) {
            (true, Some(was), Some(is)) if is > was => None,
            (true, Some(was), Some(is)) => Some(format!("{key} gets smaller, {was} to {is}")),
            _ => Some(format!("{key} changes")),
        }
    });
    (named.collect(), any)
}

/// One export for one account that it is for.
#[derive(PartialEq)]
struct Export {
    subject: String,
    account: String,
    /// How it answers.
    rest: Vec<(String, Value)>,
}

fn exports(hub: &Value) -> Vec<Export> {
    let mut out = vec![];
    for export in items(hub, "exports") {
        let subject = export.get("service").and_then(Value::as_str);
        let rest = without(export, &["accounts", "service"]);
        out.extend(strings(export.get("accounts")).into_iter().map(|account| {
            let (subject, rest) = (subject.unwrap_or("?").to_owned(), rest.clone());
            Export {
                subject,
                account,
                rest,
            }
        }));
    }
    out
}

/// Who loses which subject. A right is in the hub's exports, in the account's imports and in
/// the line of each key: it is named once.
#[derive(Default)]
struct Lost {
    subjects: BTreeMap<String, BTreeSet<String>>,
    /// By account, as the account itself names the subject.
    named: BTreeSet<(String, String)>,
}

impl Lost {
    fn right(&mut self, account: &str, subject: &str) {
        let local = (account.to_owned(), local_subject(subject));
        self.named.insert(local);
        self.of(subject, account);
    }
    fn of(&mut self, subject: &str, who: &str) {
        let whose = self.subjects.entry(subject.to_owned()).or_default();
        whose.insert(who.to_owned());
    }
}

#[cfg(test)]
pub fn between(old: &str, new: &str) -> Result<Change> {
    ending(old, new, &[])
}

/// What `new` does to a server that runs `old`. The keys of `ended` go on purpose, so their
/// end is no loss. What else goes with them is.
pub fn ending(old: &str, new: &str, ended: &[String]) -> Result<Change> {
    let read = |text: &str| -> Result<Value> {
        let conf = parse(text).map_err(|_| anyhow::anyhow!("invalid NATS configuration"))?;
        ensure!(
            conf.repeated_keys().is_empty(),
            "ambiguous NATS configuration"
        );
        Ok(conf)
    };
    let (old, new) = (read(old)?, read(new)?);
    let (mut settings, any_setting) = compare_settings(&old, &new);
    let (mut whole, mut lost) = (vec![], Lost::default());
    let accounts = |conf: &Value| conf.get("accounts").cloned().context("missing accounts");
    let (old, new) = (accounts(&old)?, accounts(&new)?);
    let gone = |account: &str| new.get(account).is_none();
    for (name, was) in old.entries() {
        let Some(is) = new.get(name) else {
            whole.push(format!("everything of the account {name}"));
            continue;
        };
        let known = ["users", "exports", "imports"];
        if without(was, &known) != without(is, &known) {
            settings.push(format!("the account {name} changes"));
        }
        let now = exports(is);
        for right in exports(was).iter().filter(|r| !now.contains(r)) {
            if !gone(&right.account) {
                lost.right(&right.account, &right.subject);
            }
        }
        let now = items(is, "imports");
        for import in items(was, "imports") {
            let subject = |import: &Value| {
                let service = import.get("service").and_then(|s| s.get("subject"));
                let subject = service.and_then(Value::as_str);
                subject.unwrap_or("?").to_owned()
            };
            // The unit calls the subject by the name that `carries` takes it to have.
            let usual = |import: &Value| {
                let subject = subject(import);
                let to = import.get("to").and_then(Value::as_str);
                to.unwrap_or(&subject) == local_subject(&subject)
            };
            let was = subject(import);
            // A wider import takes the place of one within it (`hub::single_imports`).
            let wider = |i: &&Value| usual(i) && carries(&subject(i), &was);
            let carried = usual(import) && now.iter().any(wider);
            if !now.contains(&import) && !carried {
                lost.right(name, &was);
            }
        }
        let [was, is] = [was, is].map(|account| items(account, "users"));
        if name == "HUB" {
            if was != is {
                settings.push("the administrator's key changes".into());
            }
            continue;
        }
        let users = |of: Vec<&Value>| of.into_iter().map(user).collect::<Result<Vec<_>>>();
        let (was, is) = (users(was)?, users(is)?);
        for before in &was {
            let same = is.iter().find(|u| u.key == before.key);
            // Its login makes the key of one in `APART` anew, or takes it over.
            let anew = || {
                let own = |u: &&User| u.identity == before.identity;
                let new = |u: &&User| was.iter().all(|w| w.key != u.key);
                let mut keys = is.iter().filter(|u| own(u) && new(u));
                keys.next().filter(|u| APART.contains(&&*u.identity))
            };
            let Some(after) = same.or_else(anew) else {
                if ended.contains(&before.key) {
                    continue;
                }
                whole.push(format!("the key of {}", before.identity));
                continue;
            };
            let kept = |s: &String, now: &BTreeSet<String>| {
                now.contains(&s.replace(&before.key, &after.key))
            };
            // A key made anew takes no right from one in use: the earlier key ends. In the hub's
            // login it asks nothing (`Keys::accounts`), so its line may have less. What the
            // contracts take away is lost to the account, and named above.
            let publish = same.map(|_| &before.publish);
            for subject in publish.into_iter().flatten() {
                let named = (name.clone(), subject.clone());
                if !kept(subject, &after.publish) && !lost.named.contains(&named) {
                    lost.of(subject, &before.identity);
                }
            }
            for subject in &before.subscribe {
                if !kept(subject, &after.subscribe) {
                    lost.of(&format!("reading {subject}"), &before.identity);
                }
            }
            if before.rest.replace(&before.key, &after.key) != after.rest {
                settings.push(format!("the marks of {} change", before.identity));
            }
        }
    }
    let list = |set: BTreeSet<String>| set.into_iter().collect::<Vec<_>>().join(", ");
    let named = lost.subjects.into_iter();
    let ends = !whole.is_empty();
    whole.extend(named.map(|(subject, whose)| format!("{subject} ({})", list(whose))));
    Ok(Change {
        lost: whole,
        any_setting: any_setting || !settings.is_empty(),
        settings,
        ends,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Profile,
        hub::{Keys, Next, contracts, principals},
    };
    use hgl_ai_kit::{
        hub::cred::Credential,
        testing::layout::{Access, AccessRow, Layout, Target},
    };
    use std::path::Path;

    fn keys(layout: &Layout, hosts: &[&str]) -> Keys {
        let hosts: Vec<_> = hosts.iter().map(|h| h.to_string()).collect();
        let ids = principals(layout, &hosts).unwrap().into_iter();
        Keys {
            admin: Credential::generate("admin").unwrap(),
            users: ids
                .map(|(_, id)| Credential::generate(&id).unwrap())
                .collect(),
            apart: vec![],
        }
    }

    fn profile() -> Profile {
        toml::from_str(
            "machine='m'\naccount='svc'\nuid=7\nhome='/home/svc'\nhost='one'\nlisten='10.0.0.7'\n\
             loopback='127.0.0.1'\nclient=4322\nlocal=4323\nmonitor=8323\nmemory_mib=128\n\
             file_mib=256\n",
        )
        .unwrap()
    }

    fn next(old: &str, conf: &str, earlier: &[&str]) -> Result<Next> {
        crate::hub::next(old, conf, earlier, false, &[])
    }

    fn render(keys: &Keys, layout: &Layout, p: &Profile) -> String {
        keys.render(layout, p, Path::new("/srv/nats")).unwrap()
    }

    #[test]
    fn a_right_is_named_once_with_all_who_lose_it() {
        let layout = contracts().unwrap();
        let (keys, p) = (keys(&layout, &["one"]), profile());
        let full = render(&keys, &layout, &p);
        let mut less = layout.clone();
        let mut rows = less.requests.iter_mut();
        let row = rows.find(|r| r.name == "req.*.health").unwrap();
        assert!(row.senders.len() > 1);
        let mut senders = std::mem::replace(&mut row.senders, vec!["rules".into()]);
        senders.sort();
        let less = render(&keys, &less, &p);

        let change = between(&full, &less).unwrap();
        assert_eq!(change.settings, Vec::<String>::new());
        assert!(!change.any_setting);
        let lost = format!("req.*.health ({})", senders.join(", "));
        assert!(change.lost.contains(&lost), "{:?}", change.lost);
        let health = change.lost.iter().filter(|l| l.contains(".health"));
        // The other subject is that of a request to one host.
        assert_eq!(health.count(), 2, "{:?}", change.lost);
        assert!(!between(&less, &full).unwrap().only_adds());
        assert!(between(&full, &full).unwrap().only_adds());
    }

    #[test]
    fn an_import_gives_way_only_to_one_that_keeps_its_local_name() {
        let layout = contracts().unwrap();
        let (keys, p) = (keys(&layout, &["one"]), profile());
        let old = render(&keys, &layout, &p);
        let mut more = layout.clone();
        let rules = more.units.iter_mut().find(|u| u.unit == "rules").unwrap();
        rules.access.push(AccessRow {
            target: Target::Subjects {
                subject: "$JS.>".into(),
            },
            access: Access::W,
        });
        let full = render(&keys, &more, &p);
        let (head, account) = full.split_once("\n  \"rules\" {").unwrap();
        let (account, _) = account.split_once("\n  }").unwrap();
        let import = |subject: &str| format!("account: HUB, subject: \"{subject}\" }}");
        assert!(account.contains(&import("$JS.>")));
        // One goes by its own name, as the wider one does, and one does not.
        assert!(!account.contains(&import("$JS.ACK.EVT.>")));
        let info = "$JS.API.STREAM.INFO.EVT";
        let to = ", to: \"JS.HUB.API.STREAM.INFO.EVT\"";
        assert!(account.contains(&(import(info) + to)));
        assert!(between(&old, &full).unwrap().only_adds());

        let lost = [format!("{info} (rules)")];
        let with = |other: &str| {
            let account = account.replacen(&(import(info) + to), other, 1);
            let tail = &full[head.len() + "\n  \"rules\" {".len()..];
            let (_, rest) = tail.split_once("\n  }").unwrap();
            format!("{head}\n  \"rules\" {{{account}\n  }}{rest}")
        };
        let without = with(&import("evt.other"));
        assert_eq!(between(&old, &without).unwrap().lost, lost);
        let renamed = with(&(import(info) + ", to: \"elsewhere\""));
        assert_eq!(between(&old, &renamed).unwrap().lost, lost);
    }

    #[test]
    fn a_store_may_grow_and_every_other_setting_is_named() {
        let layout = contracts().unwrap();
        let (keys, p) = (keys(&layout, &["one"]), profile());
        let old = render(&keys, &layout, &p);
        let with = |change: &dyn Fn(&mut Profile)| {
            let mut p = p.clone();
            change(&mut p);
            between(&old, &render(&keys, &layout, &p)).unwrap()
        };
        for change in [
            with(&|p| p.file_mib += 1),
            with(&|p| p.memory_mib += 1),
            with(&|p| p.stream_consumers += 1),
            with(&|p| p.stream_consumers -= 1),
        ] {
            assert!(change.only_adds() && change.any_setting);
        }
        // A hub of before hgl-ai#5403 states no such limit.
        let line = "  limits { default_max_consumers: 10000 }\n";
        let earlier = old.replacen(line, "", 1);
        assert_ne!(earlier, old);
        let upgrade = between(&earlier, &old).unwrap();
        assert!(upgrade.only_adds() && upgrade.any_setting);
        let named = |change: Change, what: &[&str]| {
            assert_eq!(change.lost, Vec::<String>::new());
            assert_eq!(change.settings, what);
        };
        named(
            with(&|p| p.memory_mib -= 1),
            &["jetstream.max_memory_store gets smaller, 134217728 to 133169152"],
        );
        named(with(&|p| p.client += 1), &["port changes"]);
        named(with(&|p| p.monitor += 1), &["http changes"]);
        let elsewhere = keys.render(&layout, &p, Path::new("/srv/other")).unwrap();
        named(
            between(&old, &elsewhere).unwrap(),
            &["jetstream.store_dir changes", "pid_file changes"],
        );
        let debug = old.replacen("jetstream {", "debug: true\njetstream {", 1);
        named(between(&debug, &old).unwrap(), &["debug changes"]);
        let other = old.replacen("limits {", "limits { max_ha_assets: 5,", 1);
        named(
            between(&other, &old).unwrap(),
            &["jetstream.limits changes"],
        );
        for bad in ["limits: \"x\"", "limits: []"] {
            let non_map = old.replacen("limits { default_max_consumers: 10000 }", bad, 1);
            assert_ne!(non_map, old);
            let change = between(&non_map, &old).unwrap();
            named(change, &["jetstream.limits changes"]);
        }
    }

    #[test]
    fn a_key_goes_only_with_its_name_but_for_one_of_a_login_of_its_own() {
        let layout = contracts().unwrap();
        let (mut keys, p) = (keys(&layout, &["one", "two"]), profile());
        let old = render(&keys, &layout, &p);
        let lost = |keys: &Keys| {
            let change = between(&old, &render(keys, &layout, &p)).unwrap();
            assert_eq!(change.settings, Vec::<String>::new());
            change.lost
        };
        let at = |keys: &Keys, id: &str| keys.users.iter().position(|u| u.identity == id).unwrap();
        let console = keys.users.remove(at(&keys, "console"));
        assert_eq!(lost(&keys), ["the key of console"]);
        let anew = Credential::generate("console").unwrap().public_key();
        keys.apart = vec![("console".into(), anew)];
        assert_eq!(lost(&keys), Vec::<String>::new());
        keys.apart.clear();
        keys.users.push(console);

        let rules = at(&keys, "rules");
        let was = std::mem::replace(
            &mut keys.users[rules],
            Credential::generate("rules").unwrap(),
        );
        assert_eq!(lost(&keys), ["the key of rules"]);
        keys.users[rules] = was;
        keys.users.remove(at(&keys, "bridge.two"));
        let lost = lost(&keys);
        assert_eq!(lost[0], "the key of bridge.two");
        assert!(
            lost[1..]
                .iter()
                .all(|l| l.contains("req_bridge~two") || l.contains("bridge.two"))
        );
    }

    /// hgl-ai#7177: the console's key comes back to the hub's login, where it asks nothing.
    #[test]
    fn a_new_key_that_asks_nothing_takes_no_right_away_but_the_contracts_still_can() {
        let layout = contracts().unwrap();
        let (mut keys, p) = (keys(&layout, &["one"]), profile());
        let at = keys.users.iter().position(|u| u.identity == "console");
        let here = keys.users.remove(at.unwrap());
        let theirs = Credential::generate("console").unwrap();
        keys.apart = vec![("console".into(), theirs.public_key())];
        let old = render(&keys, &layout, &p);
        let asks = |conf: &str| {
            let line = conf.lines().find(|l| l.ends_with("  # console"));
            line.unwrap().contains("req.owner.answer")
        };
        assert!(asks(&old));

        keys.apart.clear();
        keys.users.push(here);
        let new = render(&keys, &layout, &p);
        assert!(!asks(&new));
        let change = between(&old, &new).unwrap();
        assert!(change.only_adds() && !change.ends, "{change:?}");

        // A right that the contracts no longer give is named all the same.
        let mut less = layout.clone();
        let mut rows = less.requests.iter_mut();
        let row = rows.find(|r| r.name == "req.owner.answer").unwrap();
        row.senders.retain(|s| s != "console");
        let lost = between(&old, &render(&keys, &less, &p)).unwrap().lost;
        let named = "req.owner.answer (console)".to_owned();
        assert!(lost.contains(&named), "{lost:?}");

        // The same key with less is one in use that loses rights.
        keys.users.pop();
        keys.users.push(theirs);
        let lost = between(&old, &render(&keys, &layout, &p)).unwrap().lost;
        assert!(lost.contains(&named), "{lost:?}");
    }

    /// hgl-ai#2777: the end of one of the keys of deploy, and of no other, is a reload.
    #[test]
    fn only_a_key_that_is_named_may_end_while_the_hub_runs() {
        let layout = contracts().unwrap();
        let (mut keys, p) = (keys(&layout, &["one", "two"]), profile());
        let [agent, other] = [(); 2].map(|()| Credential::generate("deploy").unwrap());
        let ended = [agent.public_key()];
        keys.users.extend([agent, other]);
        let old = render(&keys, &layout, &p);
        let without = |keys: &Keys, key: &str| {
            let users = keys.users.iter().filter(|u| u.public_key() != key);
            Keys {
                admin: keys.admin.clone(),
                users: users.cloned().collect(),
                apart: vec![],
            }
        };
        let less = without(&keys, &ended[0]);
        let new = render(&less, &layout, &p);
        assert_eq!(between(&old, &new).unwrap().lost, ["the key of deploy"]);
        assert!(ending(&old, &new, &ended).unwrap().only_adds());
        let next = crate::hub::next(&old, &new, &[], false, &ended).unwrap();
        let name = |conf: &str| crate::hub::checked_name(conf).unwrap();
        assert_eq!(name(&next.conf), name(&old));

        let last = less.users.last().unwrap().public_key();
        let none = render(&without(&less, &last), &layout, &p);
        let change = ending(&old, &none, &ended).unwrap();
        assert!(change.ends && !change.only_adds());
        assert_eq!(change.lost, ["the key of deploy"]);
    }

    #[test]
    fn a_change_that_only_adds_keeps_the_name_and_no_other_takes_one_that_may_run() {
        let layout = contracts().unwrap();
        let (keys, mut p) = (keys(&layout, &["one"]), profile());
        let name = |conf: &str| crate::hub::checked_name(conf).unwrap();
        let first = render(&keys, &layout, &p);
        p.file_mib += 1;
        let more = next(&first, &render(&keys, &layout, &p), &[]).unwrap();
        assert!(more.change.only_adds());
        assert_eq!(name(&more.conf), name(&first));
        // The server of that name has the larger store now.
        let back = next(&more.conf, &first, &[]).unwrap();
        assert!(!back.change.only_adds());
        assert_ne!(name(&back.conf), name(&first));
        // Written again it is the same, and what it adds to later keeps that name.
        let again = next(&back.conf, &first, &[&name(&first)]).unwrap();
        assert_eq!(again.conf, back.conf);
        p.file_mib -= 2;
        let other = render(&keys, &layout, &p);
        let smaller = next(&first, &other, &[]).unwrap();
        assert_eq!(smaller.conf, other);
        let smaller = next(&first, &other, &[&name(&other)]).unwrap();
        assert_ne!(name(&smaller.conf), name(&other));
    }

    /// hgl-ai#6721: a hub that runs without them takes both keys, and no other line changes.
    #[test]
    fn the_owner_and_the_watcher_join_a_running_hub_with_the_contracts_rights_alone() {
        let layout = contracts().unwrap();
        let (mut keys, p) = (keys(&layout, &["one"]), profile());
        let full = render(&keys, &layout, &p);
        let mine = |id: &String| ["owner", "watcher"].contains(&id.as_str());
        keys.users.retain(|key| !mine(&key.identity));
        let old = render(&keys, &layout, &p);
        let next = next(&old, &full, &[]).unwrap();
        assert!(next.change.only_adds() && !next.change.any_setting);
        let name = |conf: &str| crate::hub::checked_name(conf).unwrap();
        assert_eq!(name(&next.conf), name(&old));
        let body = |conf: &str| conf.lines().skip(1).map(str::to_owned).collect::<Vec<_>>();
        let (was, now) = (body(&old), body(&next.conf));
        let new: Vec<_> = now.iter().filter(|line| !was.contains(line)).collect();
        assert_eq!((new.len(), now.len()), (2, was.len() + 2), "{new:#?}");

        // Each request that the contracts let the unit send is in its line, and no other.
        for unit in ["owner", "watcher"] {
            let end = format!("  # {unit}");
            let line = new.iter().find(|line| line.ends_with(&end)).unwrap();
            for row in layout.requests.iter().filter(|r| !r.name.contains('*')) {
                let sends = row.senders.iter().any(|s| s == unit);
                let given = line.contains(&format!("\"_{}\"", row.name))
                    || line.contains(&format!("\"{}\"", row.name));
                assert_eq!(given, sends, "{unit}: {}", row.name);
            }
            // The words of the owner go to a seat as a note. The watcher writes none.
            assert_eq!(line.contains("\"note.>\""), unit == "owner");
        }
    }

    #[test]
    fn a_file_that_cannot_be_compared_needs_a_stop_and_no_more() {
        let layout = contracts().unwrap();
        let (keys, p) = (keys(&layout, &["one"]), profile());
        let new = render(&keys, &layout, &p);
        let older = new.replace("_identity.", "_other.");
        assert!(between(&older, &new).is_err());
        let (_, body) = older.split_once('\n').unwrap();
        let name = crate::hub::text_generation(&older).unwrap();
        let next = next(&format!("server_name: {name}\n{body}"), &new, &[]).unwrap();
        assert!(next.change.reasons()[0].contains("cannot be compared"));
        assert_eq!(next.conf, new);
    }
}
