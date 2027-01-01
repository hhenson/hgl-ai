//! hgl-ai#8575: the staged program is exchanged while a turn of the earlier one runs.
use super::*;

/// The later program. Its request has another form, which the earlier one refuses.
const LATER: &str = r#"echo "$*" >>later-ran
exec bash -c '
exec 3<>"/dev/tcp/${HGL_AI_NOTE_ENDPOINT%:*}/${HGL_AI_NOTE_ENDPOINT##*:}"
printf "{\"token\":\"%s\",\"draft\":{\"sort\":\"ready\"}}\n" "$HGL_AI_NOTE_TOKEN" >&3
head -n 1 <&3
exit 1'"#;

/// Copied by a child: a fork of another test can hold a file open that this process writes,
/// and Linux starts no such file.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    let done = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(done.success());
}

#[test]
fn a_turn_hands_in_after_the_staged_program_was_exchanged() {
    let f = Fixture::new();
    // An install of the real front and of roles, which the fixture's `hgl-ai` hands over to.
    let install = f.root.join("install");
    let staged = install.join("units/roles/bin/hgl-ai-roles");
    copy(&built("cli", "hgl-ai"), &install.join("bin/hgl-ai"));
    copy(&program(), &staged);
    fs::write(
        install.join("units/roles/unit.toml"),
        include_str!("../../unit.toml"),
    )
    .unwrap();
    let front = f.root.join("bin/hgl-ai");
    let text = fs::read_to_string(&front).unwrap();
    let real = text.replace(r#"exec roles "$@""#, r#"exec install/bin/hgl-ai "$@""#);
    assert_ne!(real, text);
    fs::write(&front, real).unwrap();
    script(&f.root.join("later"), LATER);
    script(
        &f.root.join("bin/seat-claude"),
        r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
cat >prompt
echo change >>"$9/file"
staged=install/units/roles/bin/hgl-ai-roles
mv later $staged
if $staged direct >refused; then exit 1; fi
echo "$HGL_AI_ROLES_CLIENT" >client
hgl-ai note send --kind ready --headline Sooner. --body done --json >ack
exec run/program "$@""#,
    );
    let req = assign();
    let role = f.command(&req);
    // The same command, from the staged place.
    let mut cmd = Command::new(&staged);
    cmd.args(role.get_args()).current_dir(&f.root);
    for (key, value) in role.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    let output = cmd.output().unwrap();
    let r = f.checked(&req, &["--request", "request", "--json"], output);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);

    // The later program ran once, by its own path, and the server did not know its request.
    let ran = fs::read_to_string(f.root.join("later-ran")).unwrap();
    assert_eq!(ran, "direct\n");
    assert_eq!(read(f.root.join("refused"))["error"], "not a turn request");
    assert_eq!(read(f.root.join("ack"))["deferred"], true);
    let build = find(&r, "req.builder.run").unwrap();
    assert_eq!(build["body"]["purpose"], "ready");

    // The run could read the client, and nothing of it is left.
    let client = fs::read_to_string(f.root.join("client")).unwrap();
    let client = Path::new(client.trim()).parent().unwrap();
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    let granted = |w: &[Value]| w[0] == "--readable" && w[1] == json!(client);
    assert!(args.windows(2).any(granted), "{args:?}");
    assert!(!client.exists());
}
