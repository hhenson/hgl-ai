//! The turn's agent starts a program of landed main by its name (hgl-ai#7882).
use super::*;

/// A program that says where it runs, and reads the file beside it.
fn demo(f: &Fixture) -> Value {
    let dir = f.root.join("programs/it's one");
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(dir.join("bin/beside"), "beside").unwrap();
    script(
        &dir.join("bin/demo-check"),
        r#"printf '%s\n' "$HOME" "$TMPDIR" "$CARGO_HOME" "$CARGO_TARGET_DIR" "${XDG_CONFIG_HOME:-none}" "$#" "$1" "$(cat "$(dirname "$0")/beside")"
echo kept >"$HOME/cache""#,
    );
    json!([{"name":"demo-check","for":"Checks a file.","dir":dir,"file":"bin/demo-check",
        "main_sha":"4f1d2c3b4a5968778695a4b3c2d1e0f901234567","built_at":"20261219T070000Z"},
        {"name":"democ","for":"Compiles.","missing":"none was built yet"}])
}

fn ran(f: &Fixture) {
    let said = fs::read_to_string(f.root.join("said")).unwrap();
    let lines: Vec<_> = said.lines().collect();
    assert_eq!(lines[0], format!("{}/programs-home", lines[1]), "{said}");
    assert_eq!(
        lines[2],
        format!("{}/programs-home/.cargo", lines[1]),
        "{said}"
    );
    assert_eq!(
        lines[3],
        format!("{}/programs-home/target", lines[1]),
        "{said}"
    );
    assert_eq!(lines[4..], ["none", "2", "a  b", "beside"], "{said}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("- `demo-check` (Checks a file.): built from main at 4f1d2c3b4a59, "));
    assert!(prompt.contains("- `democ` (Compiles.): not there: none was built yet."));
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    let readable = args.windows(2).filter(|w| w[0] == "--readable");
    let readable: Vec<_> = readable
        .map(|w| Path::new(w[1].as_str().unwrap()))
        .collect();
    let program = f.root.join("programs/it's one");
    assert!(readable.contains(&program.as_path()), "{args:?}");
    let client = readable
        .iter()
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("roles-client-"))
        })
        .expect("the turn's client copy");
    assert!(!client.exists(), "the client copy goes with the turn");
    let entries: Vec<_> = readable
        .iter()
        .filter(|path| **path != program && **path != *client && !path.exists())
        .collect();
    assert_eq!(entries.len(), 1, "{args:?}");
    assert!(!entries[0].exists(), "the entry folder goes with the turn");
}

#[test]
fn an_author_runs_a_program_with_a_home_in_the_turn() {
    let f = Fixture::new();
    f.adaptor(
        r#"
export XDG_CONFIG_HOME=/nowhere
demo-check "a  b" c >said
if command -v beside || command -v democ; then exit 1; fi
exec run/program "$@""#,
    );
    let mut req = assign();
    req["programs"] = demo(&f);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    ran(&f);
}

#[test]
fn a_reviewer_runs_a_program_too() {
    let f = Fixture::reviewer();
    fs::write(f.root.join("before"), "demo-check 'a  b' c >said\n").unwrap();
    let mut req = f.review("review", "clean");
    req["programs"] = demo(&f);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    ran(&f);
}
