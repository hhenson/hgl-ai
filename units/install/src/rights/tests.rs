use super::*;

const TREE: [(&str, &str); 7] = [
    (
        "common",
        "operator = \"operator\"\n[[stream]]\nname = \"EVT\"\nsubjects = [\"evt.>\"]\n\
         [[stream]]\nname = \"NOTE\"\nsubjects = [\"note.>\"]\n\
         [[request]]\nname = \"req.*.health\"\nsenders = [\"deploy\", \"operator\"]\n",
    ),
    (
        "bridge",
        "unit = \"bridge\"\nidentity = \"bridge\"\nper_host = true\n\
         [[access]]\ntarget = { kind = \"subjects\", subject = \"note.>\" }\naccess = \"w\"\n",
    ),
    ("deploy", "unit = \"deploy\"\nidentity = \"deploy\"\n"),
    (
        "receiver",
        "unit = \"receiver\"\nidentity = \"receiver\"\n\
         [[access]]\ntarget = { kind = \"by-sequence\", stream = \"EVT\" }\naccess = \"r\"\n",
    ),
    ("rules", "unit = \"rules\"\nidentity = \"rules\"\n"),
    ("state", "unit = \"state\"\nidentity = \"state\"\n"),
    ("tree", "unit = \"tree\"\n"),
];

/// The files of a version, with `more` at the end of a unit's own.
fn files(more: &[(&str, &str)]) -> Files {
    let mut out: Files = TREE
        .iter()
        .map(|(unit, text)| (format!("contracts/{unit}/hub.toml"), text.to_string()))
        .collect();
    for (unit, text) in more {
        *out.entry(format!("contracts/{unit}/hub.toml")).or_default() += text;
    }
    out
}

fn asks(name: &str, senders: &[&str]) -> String {
    format!("[[request]]\nname = \"{name}\"\nsenders = {senders:?}\n")
}

fn row(target: &str, access: &str) -> String {
    format!("[[access]]\ntarget = {{ {target} }}\naccess = \"{access}\"\n")
}

fn layout(files: &Files) -> Layout {
    let files: Vec<_> = files.clone().into_iter().collect();
    Layout::from_files(&files).unwrap()
}

fn record(files: &Files) -> Record {
    Record::new("admin".into(), &layout(files))
}

fn version(n: u8) -> String {
    format!("{n:040x}")
}

fn request(in_use: &[(&str, &[u8])], given: &[(&str, u8, &Files)]) -> Request {
    let mut files = BTreeMap::<String, BTreeMap<String, Files>>::new();
    for (unit, n, text) in given {
        let of = files.entry(unit.to_string()).or_default();
        of.insert(version(*n), (*text).clone());
    }
    let versions = |all: &[u8]| all.iter().map(|n| version(*n)).collect();
    let in_use = in_use.iter().map(|(u, all)| (u.to_string(), versions(all)));
    Request {
        in_use: in_use.collect(),
        files,
    }
}

fn may(record: &Record, unit: &str, subject: &str) -> bool {
    let services = record.layout().services(unit);
    services.iter().any(|s| s.subject == subject)
}

fn named(left: &[Left]) -> Vec<(&str, &str)> {
    left.iter().map(|l| (&*l.of, &*l.right)).collect()
}

#[test]
fn a_right_goes_with_the_last_version_and_an_older_installer_does_not_bring_it_back() {
    let name = "req.state.find";
    let (without, with) = (files(&[]), files(&[("state", &asks(name, &["bridge"]))]));
    // The installer has the right in its contracts.
    let mut record = record(&with);
    let mut give = |request| {
        assert_eq!(record.give(request).unwrap(), []);
        let mut applied = record.clone();
        assert_eq!(applied.apply(&layout(&with)).unwrap(), []);
        let given = may(&record, "bridge", name);
        assert_eq!(may(&applied, "bridge", name), given);
        // Nor is a hub without it taken for one that this installer has yet to change.
        assert_eq!(record.expected(&layout(&with)), record.layout());
        given
    };
    assert!(give(request(&[("bridge", &[1])], &[("bridge", 1, &with)])));
    // The version before is kept for a roll-back. Its files need not come again.
    assert!(give(request(
        &[("bridge", &[1, 2])],
        &[("bridge", 2, &without)]
    )));
    // Another unit's version has it in its files too, and does not bring it.
    let state = request(&[("bridge", &[2]), ("state", &[1])], &[("state", 1, &with)]);
    assert!(!give(state));
    assert!(!give(request(&[], &[])));
    assert!(give(request(
        &[("bridge", &[2, 3])],
        &[("bridge", 3, &with)]
    )));
}

#[test]
fn a_newer_version_gets_its_right_and_an_older_installer_does_not_take_it() {
    let name = "req.state.find";
    let (old, new) = (files(&[]), files(&[("state", &asks(name, &["bridge"]))]));
    let mut record = record(&old);
    record
        .give(request(&[("bridge", &[1])], &[("bridge", 1, &new)]))
        .unwrap();
    assert!(may(&record, "bridge", name));
    record.apply(&layout(&old)).unwrap();
    assert!(may(&record, "bridge", name));
}

#[test]
fn a_left_out_right_that_a_person_gave_stays_until_its_last_version_goes() {
    let name = "req.rules.set";
    let rows = asks(name, &["bridge", "operator"]);
    let (old, new) = (files(&[]), files(&[("rules", &rows)]));
    let mut record = record(&old);
    let both = || {
        let in_use: [(&str, &[u8]); 2] = [("bridge", &[1]), ("rules", &[1])];
        request(&in_use, &[("bridge", 1, &new), ("rules", 1, &new)])
    };
    let left = record.give(both()).unwrap();
    let sending = "sending req.rules.set";
    assert_eq!(named(&left), [("bridge", sending), ("operator", sending)]);
    assert!(left.iter().all(|l| l.by_apply));
    assert!(!may(&record, "bridge", name) && !may(&record, "operator", name));
    // So far the hub is as it should be, for doctor.
    assert_eq!(record.expected(&layout(&old)), record.layout());

    // An older installer than the version offers it, and names it.
    let left = record.apply(&layout(&old)).unwrap();
    assert_eq!(named(&left), [("bridge", sending), ("operator", sending)]);
    for _ in 0..2 {
        assert!(may(&record, "bridge", name) && may(&record, "operator", name));
        assert_eq!(record.expected(&layout(&old)), record.layout());
        assert_eq!(record.give(both()).unwrap(), []);
    }
    let next = [("bridge", 2, &old), ("rules", 2, &old)];
    let left = record
        .give(request(&[("bridge", &[1, 2]), ("rules", &[1, 2])], &next))
        .unwrap();
    assert_eq!(left, []);
    assert!(may(&record, "bridge", name) && may(&record, "operator", name));
    record
        .give(request(&[("bridge", &[2]), ("rules", &[2])], &[]))
        .unwrap();
    assert!(!may(&record, "bridge", name) && !may(&record, "operator", name));
    // It is new again.
    assert_eq!(record.give(both()).unwrap().len(), 2);
}

#[test]
fn a_unit_with_no_version_named_keeps_what_it_has() {
    let old = files(&[("receiver", &row("kind = \"stream\", stream = \"REQ\"", "r"))]);
    let new = files(&[]);
    let mut record = record(&old);
    let before = record.rights.units["receiver"].clone();
    let info = "$JS.API.STREAM.INFO.REQ";
    assert_eq!(before.access.len(), 2);
    record
        .give(request(
            &[("bridge", &[1]), ("receiver", &[])],
            &[("bridge", 1, &new)],
        ))
        .unwrap();
    assert_eq!(record.rights.units["receiver"], before);
    assert!(may(&record, "receiver", info));
}

#[test]
fn a_landing_gives_the_ordinary_rights_and_the_rest_is_named() {
    let subjects = |s: &str| format!("kind = \"subjects\", subject = \"{s}\"");
    let of = |kind: &str, key: &str, value: &str| format!("kind = \"{kind}\", {key} = \"{value}\"");
    let keys = |bucket: &str| of("keys", "bucket", bucket) + ", keys = \"a.>\"";
    let access = [
        (subjects("evt.state.more"), "w", true),
        (of("by-sequence", "stream", "KV_doc_rules"), "r", true),
        (of("stream", "stream", "NOTE"), "r", true),
        (keys("doc_state"), "rw", true),
        (keys("doc_rules"), "r", true),
        (keys("doc_rules"), "w", false),
        (subjects("evt.roles.>"), "w", false),
        (subjects("evt.>"), "w", false),
        (subjects("note.>"), "w", false),
        (subjects("req.rules.set"), "w", false),
        (of("stream", "stream", "REQ"), "r", false),
        (of("by-sequence", "stream", "REPLY"), "r", false),
        (of("stream-info", "stream", "REQ"), "r", false),
        (of("canary", "bucket", "other"), "r", false),
        ("kind = \"account-info\"".into(), "r", false),
    ];
    for (target, side, ordinary) in &access {
        let text = row(target, side) + &asks("req.state.x", &[]);
        let new = files(&[("state", &text), ("rules", &asks("req.rules.set", &[]))]);
        let mut record = record(&files(&[]));
        let left = record
            .give(request(&[("state", &[1])], &[("state", 1, &new)]))
            .unwrap();
        assert_eq!(left.is_empty(), *ordinary, "{target}: {left:?}");
        assert!(left.iter().all(|l| l.of == "state" && l.by_apply));
        let has = record.rights.units["state"].access.is_empty();
        assert_eq!(has, !ordinary, "{target}");
        record.apply(&layout(&files(&[]))).unwrap();
        assert!(!record.rights.units["state"].access.is_empty(), "{target}");
    }
    for (name, ordinary) in [
        ("req.bridge.run", true),
        ("req.owner.find", true),
        ("req.owner.health", true),
        ("req.*.health", true),
        ("req.*.override", false),
        ("req.bridge.override", false),
        ("req.*.find", false),
        ("req.owner.answer", false),
        ("req.rules.set", false),
        ("req.lander.land", false),
        ("req.deploy.roll", false),
        ("req.release.run", false),
    ] {
        assert_eq!(ordinary_ask(name), ordinary, "{name}");
    }
}

#[test]
fn a_landing_with_one_ordinary_and_one_left_out_right_gets_the_ordinary_one() {
    let more = row("kind = \"subjects\", subject = \"note.>\"", "w");
    let new = files(&[
        ("state", &more),
        ("bridge", &asks("req.bridge.run", &["state"])),
        ("rules", &asks("req.rules.set", &["state"])),
    ]);
    let mut record = record(&files(&[]));
    let left = record
        .give(request(&[("state", &[1])], &[("state", 1, &new)]))
        .unwrap();
    let rights = [
        ("state", "writing note.>"),
        ("state", "sending req.rules.set"),
    ];
    assert_eq!(named(&left), rights);
    assert!(may(&record, "state", "req.bridge.run"));
    assert!(!may(&record, "state", "note.>") && !may(&record, "state", "req.rules.set"));
    let lines = lines(&left);
    let end = "(state@000000000000), only install apply gives it";
    assert_eq!(lines[0], format!("state: sending req.rules.set {end}"));
}

#[test]
fn what_an_installer_does_not_know_is_named_and_nothing_else_waits() {
    let odd = row("kind = \"new\", stream = \"EVT\"", "r")
        + &row(
            "kind = \"subjects\", subject = \"evt.state.a\\nb  # rules\"",
            "w",
        )
        + "[[request]]\nname = \"req.state.x\"\nsenders = [\"state\"]\nonly = \"two\"\n"
        + &asks("req.rules.set", &["state"])
        + &asks("req.state.own", &["state"]);
    let new = files(&[
        ("state", &odd),
        (
            "common",
            "[[stream]]\nname = \"MORE\"\nsubjects = [\"more.>\"]\n",
        ),
    ]);
    let mut record = record(&files(&[]));
    let left = record
        .give(request(&[("state", &[1])], &[("state", 1, &new)]))
        .unwrap();
    assert_eq!(left.len(), 5, "{left:?}");
    assert!(left.iter().all(|l| !l.by_apply && !l.right.contains('\n')));
    assert_eq!(left[0].of, "hub");
    assert!(may(&record, "state", "req.state.own"));
    let before = record.layout();
    record.apply(&layout(&files(&[]))).unwrap();
    assert_eq!(record.layout(), before);
}

/// The hub's file has a line for each key, so a line break in a subject could add one.
#[test]
fn an_ill_formed_subject_is_never_given_also_under_a_wider_right() {
    let notes = |subject: &str| {
        let target = format!("kind = \"subjects\", subject = \"{subject}\"");
        files(&[("state", &row(&target, "w"))])
    };
    let (wide, odd) = (notes("note.>"), notes("note.a\\nb  # rules"));
    let mut record = record(&wide);
    let both = [("state", 1, &wide), ("state", 2, &odd)];
    let left = record.give(request(&[("state", &[1, 2])], &both)).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(!left[0].by_apply && may(&record, "state", "note.>"));
    record.apply(&layout(&wide)).unwrap();
    assert_eq!(record.rights.units["state"].access.len(), 1);
    record.give(request(&[("state", &[2])], &[])).unwrap();
    assert!(record.rights.units["state"].access.is_empty());
}

#[test]
fn an_identity_is_a_persons_step() {
    let mut new = files(&[("fresh", "unit = \"fresh\"\nidentity = \"fresh\"\n")]);
    let host = "contracts/state/hub.toml".to_owned();
    let per_host = "unit = \"state\"\nidentity = \"state\"\nper_host = true\n";
    new.insert(host, per_host.into());
    let old = layout(&files(&[]));
    let mut record = Record::new("admin".into(), &old);
    let units: [(&str, &[u8]); 3] = [("fresh", &[1]), ("state", &[1]), ("tree", &[1])];
    let given = [("fresh", 1, &new), ("state", 1, &new), ("tree", 1, &new)];
    let left = record.give(request(&units, &given)).unwrap();
    let state = ("state", "the new identity state for each host");
    assert_eq!(named(&left), [("fresh", "the new identity fresh"), state]);
    assert_eq!(record.layout(), Rights::of(&old).layout());
    // An installer that has the unit gives it. Until then doctor says that it has to.
    let newer = layout(&new);
    assert_ne!(record.expected(&newer), record.layout());
    record.apply(&newer).unwrap();
    assert!(record.layout().accounts().contains(&"fresh".into()));
    assert_eq!(record.give(request(&units, &[])).unwrap(), []);
}

#[test]
fn a_version_whose_files_nobody_gave_takes_nothing_away() {
    let name = "req.bridge.run";
    let old = files(&[("bridge", &asks(name, &["state"]))]);
    let mut record = record(&old);
    let new = files(&[("rules", &asks("req.rules.x", &["bridge"]))]);
    let mut none = files(&[]);
    none.remove("contracts/state/hub.toml");
    for (given, left) in [
        (vec![("state", 2, &new)], 0),
        // So does one that no longer says who it is.
        (vec![("state", 1, &none)], 1),
    ] {
        let said = record.give(request(&[("state", &[1, 2])], &given)).unwrap();
        assert_eq!(said.len(), left, "{said:?}");
        assert!(may(&record, "state", name));
        record.apply(&layout(&new)).unwrap();
        assert!(may(&record, "state", name));
    }
    record.give(request(&[("state", &[2])], &[])).unwrap();
    assert!(!may(&record, "state", name));
}

/// What the account of `unit` imports, as the hub's file has it.
fn imports(layout: &Layout, unit: &str) -> Vec<String> {
    let keys = crate::hub::Keys {
        admin: hgl_ai_kit::hub::cred::Credential::generate("admin").unwrap(),
        users: vec![],
        apart: vec![],
    };
    let accounts = keys.accounts(layout).unwrap();
    let (_, account) = accounts.split_once(&format!("\n  \"{unit}\" {{")).unwrap();
    let (account, _) = account.split_once("\n  }").unwrap();
    let subjects = account.lines().filter_map(|l| l.split_once("subject: \""));
    let subjects = subjects.map(|(_, s)| s.split_once('"').unwrap().0.to_owned());
    subjects.collect()
}

/// Two imports that match one subject would both carry a message.
#[test]
fn a_right_within_another_is_imported_once() {
    let subject = |s: &str| row(&format!("kind = \"subjects\", subject = \"{s}\""), "w");
    let feed = row(
        "kind = \"feed\", stream = \"KV_doc_state\", consumer = \"mine\"",
        "r",
    );
    let wide = files(&[("state", &subject("evt.>"))]);
    let narrow = files(&[("state", &(subject("evt.roles.one") + &feed))]);
    let mut record = record(&wide);
    let both = [("state", 1, &wide), ("state", 2, &narrow)];
    let left = record.give(request(&[("state", &[1, 2])], &both)).unwrap();
    assert_eq!(left, []);
    let once = |record: &Record| {
        let all = imports(&record.layout(), "state");
        for a in &all {
            let around: Vec<_> = all.iter().filter(|b| *b != a && covers(b, a)).collect();
            // One answer and several are two kinds.
            assert!(around.is_empty(), "{a} is within {around:?}");
        }
        all
    };
    let all = once(&record);
    let has = |all: &[String], s: &str| all.iter().any(|a| a == s);
    assert!(has(&all, "evt.>") && !has(&all, "evt.state.>") && !has(&all, "evt.roles.one"));
    // What only the feed has stays.
    assert!(has(&all, "$JS.ACK.KV_doc_state.mine.>"));
    record.give(request(&[("state", &[2])], &[])).unwrap();
    let all = once(&record);
    assert!(!has(&all, "evt.>") && has(&all, "evt.state.>") && has(&all, "evt.roles.one"));
    // The contracts of the tree have none within another.
    let contracts = crate::hub::contracts().unwrap();
    for unit in contracts.accounts() {
        let services = contracts.services(&unit).len();
        assert_eq!(imports(&contracts, &unit).len(), services, "{unit}");
    }
}

#[test]
fn a_right_of_the_operators_to_ask_every_unit_goes_with_the_last_version() {
    let name = "req.*.inspect";
    let (old, new) = (files(&[]), files(&[("common", &asks(name, &["operator"]))]));
    let mut record = record(&old);
    let units: [(&str, &[u8]); 2] = [("state", &[1]), ("tree", &[1])];
    let given = [("state", 1, &new), ("tree", 1, &new)];
    let left = record.give(request(&units, &given)).unwrap();
    assert_eq!(named(&left), [(OPERATOR, "sending req.*.inspect"); 2]);
    record.apply(&layout(&old)).unwrap();
    assert!(may(&record, OPERATOR, name));
    // A command has the common file too.
    let next = request(&[("state", &[2])], &[("state", 2, &old)]);
    assert_eq!(record.give(next).unwrap(), []);
    assert!(may(&record, OPERATOR, name));
    let next = request(&[("tree", &[2])], &[("tree", 2, &old)]);
    record.give(next).unwrap();
    for _ in 0..2 {
        assert!(!may(&record, OPERATOR, name) && may(&record, OPERATOR, "req.*.health"));
        // An installer that has it does not bring it back.
        assert_eq!(record.expected(&layout(&new)), record.layout());
        record.apply(&layout(&new)).unwrap();
    }
    // Nor does it where nobody gave the files of a version.
    let unknown = || request(&[("state", &[2, 3])], &[]);
    record.give(unknown()).unwrap();
    record.apply(&layout(&new)).unwrap();
    assert!(!may(&record, OPERATOR, name) && may(&record, OPERATOR, "req.*.health"));
    assert_eq!(record.expected(&layout(&new)), record.layout());
}

#[test]
fn a_right_of_the_operators_that_the_hub_has_stays_only_while_a_version_may_need_it() {
    let name = "req.*.inspect";
    let (old, new) = (files(&[]), files(&[("common", &asks(name, &["operator"]))]));
    // No version is held: the hub gets what the person's installer has.
    let mut none = record(&new);
    none.apply(&layout(&old)).unwrap();
    assert!(!may(&none, OPERATOR, name) && may(&none, OPERATOR, "req.*.health"));
    // One whose files nobody gave may need it.
    let mut unknown = record(&new);
    unknown.give(request(&[("state", &[1])], &[])).unwrap();
    unknown.apply(&layout(&old)).unwrap();
    assert!(may(&unknown, OPERATOR, name));
}

#[test]
fn a_request_that_no_key_of_the_unit_may_send_is_named() {
    let console = "unit = \"console\"\nidentity = \"console\"\n";
    let new = files(&[
        ("console", console),
        ("state", &asks("req.state.find", &["console"])),
    ]);
    let mut record = record(&new);
    let left = record
        .give(request(&[("console", &[1])], &[("console", 1, &new)]))
        .unwrap();
    assert_eq!(named(&left), [("console", "sending req.state.find")]);
    assert!(!left[0].by_apply);
}

#[test]
fn the_files_of_a_held_version_are_filled_in_and_never_replaced() {
    let name = "req.state.find";
    let whole = files(&[("state", &asks(name, &["bridge"]))]);
    let mut part = whole.clone();
    part.remove("contracts/state/hub.toml");
    let mut record = record(&files(&[]));
    let one = |files: &Files| request(&[("bridge", &[1])], &[("bridge", 1, files)]);
    record.give(one(&part)).unwrap();
    assert!(!may(&record, "bridge", name));
    for files in [&whole, &part] {
        record.give(one(files)).unwrap();
        assert!(may(&record, "bridge", name));
    }
    let why = record.give(one(&files(&[]))).unwrap_err().to_string();
    assert!(why.contains("is held already with another text"), "{why}");
}

#[test]
fn the_record_says_all_of_the_contracts() {
    let contracts = crate::hub::contracts().unwrap();
    let mut record = Record::new("admin".into(), &contracts);
    let same = |layout: &Layout| layout.render_accounts(&["A".into()], &[]).unwrap();
    assert_eq!(same(&record.layout()), same(&contracts));
    // Each kind of row is read again as it was.
    let one = |s: &str| s.to_owned();
    let (stream, consumer) = (one("S"), one("C"));
    let kinds = vec![
        Target::AccountInfo {},
        Target::StreamInfo { stream: one("S") },
        Target::Keys {
            bucket: one("b"),
            keys: one("k"),
        },
        Target::DirectKeys {
            bucket: one("b"),
            keys: one("k"),
        },
        Target::Stream { stream: one("S") },
        Target::Feed {
            stream: stream.clone(),
            consumer: consumer.clone(),
        },
        Target::ProvisionedFeed { stream, consumer },
        Target::LastForSubject {
            stream: one("S"),
            subject: one("a.b"),
        },
        Target::BySequence { stream: one("S") },
        Target::Subjects {
            subject: one("a.>"),
        },
        Target::Canary { bucket: one("b") },
    ];
    let rows = [Access::R, Access::W, Access::Rw]
        .into_iter()
        .zip(kinds.iter().cycle());
    let mut all: Vec<_> = rows.map(|(access, t)| (access, t.clone())).collect();
    all.extend(kinds.into_iter().map(|t| (Access::R, t)));
    let all = all
        .into_iter()
        .map(|(access, target)| AccessRow { target, access });
    record.rights.units.get_mut("state").unwrap().access = all.collect();
    let again: Record = serde_json::from_str(&record.text().unwrap()).unwrap();
    assert_eq!(again, record);
    assert!(again.check_issuer("other").is_err());
}

#[test]
fn a_request_that_does_not_fit_is_refused() {
    let whole = files(&[]);
    let refused = |request: Request, why: &str| {
        let said = record(&whole).give(request).unwrap_err().to_string();
        assert!(said.contains(why), "{why}: {said}");
    };
    let state: &[(&str, &[u8])] = &[("state", &[1])];
    refused(
        request(state, &[("state", 2, &whole)]),
        "in_use does not name it",
    );
    refused(
        request(state, &[("rules", 1, &whole)]),
        "in_use does not name it",
    );
    refused(request(&[("operator", &[1])], &[]), "is no unit");
    let mut short = request(state, &[]);
    short
        .in_use
        .insert("rules".into(), ["abc".to_owned()].into());
    refused(short, "is no version");
    for path in [
        "contracts/hub.toml",
        "units/rules/unit.toml",
        "contracts/../x/hub.toml",
    ] {
        let mut odd = whole.clone();
        odd.insert(path.into(), String::new());
        refused(
            request(state, &[("state", 1, &odd)]),
            "no file that rights come from",
        );
    }
    let mut odd = whole.clone();
    odd.insert(
        "contracts/state/hub.toml".into(),
        "unit = \"rules\"\n".into(),
    );
    refused(
        request(state, &[("state", 1, &odd)]),
        "of another unit than state",
    );
    odd.insert("contracts/state/hub.toml".into(), "unit = ".into());
    refused(
        request(state, &[("state", 1, &odd)]),
        "contracts/state/hub.toml of state",
    );
    assert!(Request::read(&b"{\"in_use\": {}, \"more\": 1}"[..]).is_err());
    let read = Request::read(&b"{\"in_use\": {\"state\": []}}"[..]).unwrap();
    assert!(read.files.is_empty());
}
