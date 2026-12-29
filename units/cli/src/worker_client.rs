//! Dispatch paired worker clients within the managed install tree.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;

pub fn command(root: &Path, unit: &str, group: &str, installed: &Path) -> Option<Command> {
    if !matches!(
        (unit, group),
        ("builder", "build" | "builder") | ("tester", "test")
    ) || !root.ends_with(".local/bin/v3")
    {
        return None;
    }
    let home = root.parent()?.parent()?.parent()?;
    // The seat installs a command wrapper with its own restrictions. Let it
    // handle the original arguments, as with other installed script owners.
    let mut prefix = [0; 2];
    File::open(installed).ok()?.read_exact(&mut prefix).ok()?;
    if &prefix == b"#!" || home.join("queue-bridge").is_dir() {
        return None;
    }

    let mut command = Command::new("/bin/sh");
    match std::env::consts::OS {
        "macos" => {
            let parent = home.parent()?;
            let pair = parent.join("units").join(unit).join("bin");
            let bootstrap = parent.join(format!("launch-{unit}"));
            if !pair.join(unit).is_file() && !home.join(format!("queue-{unit}")).is_dir() {
                return None;
            }
            let boot_plist = Path::new("/Library")
                .join("LaunchDaemons")
                .join(format!("org.hgl-ai.v3.{unit}-a.pair.plist"));
            command
                .args(["-c", include_str!("worker-client-mac.sh"), "hgl-ai"])
                .arg(installed)
                .arg(unit)
                .arg(pair)
                .arg(bootstrap)
                .arg(boot_plist);
        }
        "linux" => {
            let pair = Path::new("/opt")
                .join("hgl-v3/units")
                .join(unit)
                .join("bin");
            if !pair.join(unit).is_file() {
                return None;
            }
            command
                .args(["-c", include_str!("worker-client-linux.sh"), "hgl-ai"])
                .arg(installed)
                .arg(unit)
                .arg(pair);
        }
        _ => return None,
    }
    Some(command)
}
