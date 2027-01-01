//! hgl-ai#8575: the staged program is exchanged while a turn of the earlier one runs.
use super::*;

/// The later program. Its request has another form, which the earlier one refuses.
const LATER: &str = r#"echo "$*" >>later-ran
exec bash -c '
exec 3<>"/dev/tcp/${HGL_AI_NOTE_ENDPOINT%:*}/${HGL_AI_NOTE_ENDPOINT##*:}"
printf "{\"token\":\"%s\",\"draft\":{\"sort\":\"ready\"}}\n" "$HGL_AI_NOTE_TOKEN" >&3
head -n 1 <&3
exit 1'"#;

#[test]
fn a_turn_hands_in_after_the_staged_program_was_exchanged() {
    let f = Fixture::new();
    let staged = f.root.join("bin/roles");
    fs::remove_file(&staged).unwrap();
    fs::copy(program(), &staged).unwrap();
    script(&f.root.join("later"), LATER);
    script(
        &f.root.join("bin/seat-claude"),
        r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
cat >prompt
echo change >>"$9/file"
mv later bin/roles
if bin/roles direct >refused; then exit 1; fi
command -v hgl-ai >client
hgl-ai --json note send --kind ready --headline Sooner. --body done >ack
hgl-ai help --json >front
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
    // Another group is the installed front's.
    assert!(read(f.root.join("front"))["groups"].is_array());

    // The run could read the client, and nothing of it is left.
    let client = fs::read_to_string(f.root.join("client")).unwrap();
    let client = Path::new(client.trim()).parent().unwrap();
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    let granted = |w: &[Value]| w[0] == "--readable" && w[1] == json!(client);
    assert!(args.windows(2).any(granted), "{args:?}");
    assert!(!client.exists());
}
