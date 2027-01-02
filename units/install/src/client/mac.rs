//! The two homes of a Mac, as `units/install/mac/bootstrap.sh` prepares them
//! (#2663). The seat role can also run the scheduler. The build role runs the builder and
//! the tester, and has no logins and no bridge (#2775). A home is adopted as it
//! is: nothing here makes an account or a directory of the bootstrap, asks for
//! a job or starts one.
use super::*;
use crate::{components::Local, hub::SCHEDULER, requests::WORKERS};
use hgl_ai_kit::Check;
use rustix::{
    fs::{Dir, statat},
    io::Errno,
};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    /// The Linux host of the hub.
    Hub,
    Seat,
    Build,
    /// The one stack of a person's own Mac (`single_user`).
    Single,
}

const SEAT: [&str; 4] = ["logins", "queue-bridge", "queue-deploy", "queue-scheduler"];
const BUILD: [&str; 2] = ["queue-builder", "queue-tester"];
/// The rest of what the bootstrap makes in a build home.
const PRIVATE: [&str; 6] = ["work", "logs", "cache", "credentials", "cargo", "toolchain"];
/// What a build home may hold besides the workers.
const TOOLS: [&str; 5] = ["cap", "tree", "checks", "cli", "install"];

fn private(root: &File, home: &Path, name: &str) -> Result<File> {
    files::child_dir(root, &home.join(name), false).with_context(|| format!("{name} of this home"))
}

/// What a refused queue of a home does to the command that opens it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Queues {
    /// It refuses the home.
    Checked,
    /// Doctor shows it in a row ([`rows`], [`seat_rows`], [`refused_queues`]).
    Shown,
}

/// The queues without which the bootstrap left no home. Those of an older one can lack the others.
const NEEDED: [&str; 3] = ["bridge", "builder", "tester"];

/// Which role the home has, which is open as `root`. The other role's directories refuse it.
pub(super) fn adopt(root: &File, home: &Path, queues: Queues) -> Result<Role> {
    let any = |names: &[&str]| -> Result<bool> {
        for name in names {
            match statat(root, *name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Ok(true),
                Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    };
    if any(&[single_user::MARK])? {
        for name in single_user::DIRS {
            private(root, home, name)?;
        }
        return Ok(Role::Single);
    }
    let seat = any(&SEAT)?;
    let build = any(&BUILD)? || !seat && any(&["cargo", "toolchain"])?;
    match (seat, build) {
        (true, true) => anyhow::bail!("this home has directories of both the seat and build roles"),
        (false, true) => {
            for name in PRIVATE {
                private(root, home, name)?;
            }
            if queues == Queues::Checked {
                for job in WORKERS {
                    requested(root, home, job)?;
                }
            }
            Ok(Role::Build)
        }
        _ => {
            files::child_dir(root, &home.join("logins"), false)?;
            if queues == Queues::Checked {
                queue(root, home, "bridge")?;
            }
            Ok(Role::Seat)
        }
    }
}

/// The mode of a queue that takes no request. The bootstrap's start script refuses any but
/// 0700, and a start that is past that check cannot write here.
const HELD: u32 = 0o500;

/// The queue of `job` in `home`, which is open as `root`, and whether a stage holds it or was cut off while it did.
fn queue(root: &File, home: &Path, job: &str) -> Result<(File, bool)> {
    let name = format!("queue-{job}");
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let open = || -> Result<(File, bool)> {
        let at = home.join(&name);
        let opened = openat(root, &name, flags, Mode::empty());
        let opened = opened.with_context(|| format!("cannot open the folder {}", at.display()));
        let dir = File::from(opened?);
        let m = dir.metadata()?;
        let mode = m.mode() & 0o777;
        let wrong = format!("its mode is {mode:04o}, not 0700");
        let found = Found::new(&m).owner(unsafe { libc::geteuid() });
        let found = found.also(matches!(mode, 0o700 | HELD), wrong);
        found.accept("unsafe queue", &at)?;
        Ok((dir, mode == HELD))
    };
    open().with_context(|| format!("{name} of this home"))
}

/// The queues that take no request while a stage exchanges what their jobs run.
#[derive(Default)]
pub(super) struct Hold {
    /// Those of this stage.
    own: Vec<File>,
    /// Those that a stage before this one left held.
    left: Vec<File>,
    /// Why a queue that is wanted is not held.
    refused: Option<anyhow::Error>,
}

impl Hold {
    /// Hold the queue of each job that is `wanted`. Only then look whether the job is stopped
    /// and its queue empty: a held queue neither gets a request nor loses one.
    pub(super) fn take(host: &Host, wanted: impl Fn(&str) -> bool) -> Result<Self> {
        let root = host.managed.dir(&host.base)?;
        let mut hold = Self::default();
        for &job in host.role.queues() {
            let found = queue(&root, &host.base, job);
            if let Ok((_, true)) = found {
                hold.left.extend(found.map(|(dir, _)| dir));
                continue;
            }
            if !wanted(job) {
                continue;
            }
            let own = found.and_then(|(dir, _)| {
                ensure!(
                    !requested(&root, &host.base, job)?,
                    "queue-{job} held a request when this stage began. Empty the queue and stop {job} first"
                );
                #[cfg(test)]
                if launch::INTERRUPT.get() == Some(job) {
                    anyhow::bail!("queue-{job} cannot be held");
                }
                dir.set_permissions(fs::Permissions::from_mode(HELD))?;
                Ok(dir)
            });
            match own {
                Ok(dir) => hold.own.push(dir),
                Err(e) => {
                    hold.refused.get_or_insert(e);
                }
            }
        }
        Ok(hold)
    }

    /// Refuse the stage unless each queue that is wanted is held.
    pub(super) fn complete(&mut self) -> Result<()> {
        self.refused.take().map_or(Ok(()), Err)
    }

    /// From here on files of the services change. If that is cut off, the queues stay held
    /// until a stage is complete: nothing starts from half of an exchange.
    pub(super) fn keep(&mut self) {
        self.left.append(&mut self.own);
    }

    /// The exchange is complete: let each job be asked for again.
    pub(super) fn release(self) -> Result<()> {
        for dir in &self.left {
            dir.set_permissions(fs::Permissions::from_mode(0o700))
                .context("all is staged, but a queue still takes no request. Repeat the stage")?;
        }
        Ok(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        for dir in &self.own {
            let _ = dir.set_permissions(fs::Permissions::from_mode(0o700));
        }
    }
}

/// Doctor's row of each queue that a stage left held, also where nothing is recorded of that
/// stage. Doctor itself runs beside no stage.
pub(crate) fn held(host: &Host) -> Vec<Check> {
    let Ok(root) = host.managed.dir(&host.base) else {
        return vec![];
    };
    let held = |job: &&&str| matches!(queue(&root, &host.base, job), Ok((_, true)));
    let row = |job: &&str| {
        Check::fail(
            format!("{job} queue"),
            "takes no request, since a stage was cut off: launchd cannot start the service",
            "repeat that stage to its end",
        )
    };
    host.role.queues().iter().filter(held).map(row).collect()
}

/// Whether the queue of `job` holds the request that lets launchd start it.
fn requested(root: &File, home: &Path, job: &str) -> Result<bool> {
    let name = format!("queue-{job}");
    let (queue, _) = queue(root, home, job)?;
    let mut found = false;
    for entry in Dir::read_from(&queue)? {
        let entry = entry?;
        match entry.file_name().to_bytes() {
            b"." | b".." => continue,
            b"ready" => {}
            other => {
                let at = home.join(&name);
                let entry = String::from_utf8_lossy(other);
                anyhow::bail!(Told::new(
                    format!(
                        "unexpected entry in {}: {}",
                        at.display(),
                        entry.escape_debug()
                    ),
                    "it has an entry that is no request",
                    Cause::Unsaid,
                ))
            }
        }
        let at = home.join(&name).join("ready");
        let request = files::open_at(&queue, "ready".as_ref());
        let request = request.map_err(|e| {
            let why = std::io::Error::from(e);
            Told::new(
                format!("cannot open {}: {why}", at.display()),
                format!("its request ready cannot be opened: {why}"),
                Cause::Unsaid,
            )
        })?;
        let m = request.metadata()?;
        let request = Found::new(&m).file().owner(unsafe { libc::geteuid() });
        request.closed().accept("unsafe request", &at)?;
        found = true;
    }
    Ok(found)
}

impl Role {
    /// The jobs that launchd starts once their queue holds a request.
    pub(super) fn queues(self) -> &'static [&'static str] {
        match self {
            // A person's own Mac has no queue: apply alone starts a service there.
            Role::Hub | Role::Single => &[],
            Role::Seat => &["bridge", crate::hub::DEPLOY, SCHEDULER],
            Role::Build => &WORKERS,
        }
    }

    /// Whether a home of this role can have the builder and the tester of a Mac.
    pub(crate) fn builds(self) -> bool {
        matches!(self, Role::Build | Role::Single)
    }

    /// Whether this home takes the program of `unit`.
    pub(super) fn takes(self, unit: &str, service: bool, per_host: bool) -> Result<()> {
        let worker = WORKERS.contains(&unit);
        match self {
            Role::Hub => {}
            Role::Seat => {
                ensure!(!worker, "{unit} belongs in the home of the build role");
                ensure!(
                    !service || matches!(unit, "bridge" | crate::hub::DEPLOY | SCHEDULER),
                    "{unit} runs on the hub's host: remote services need host-specific issuance"
                );
            }
            Role::Build => {
                ensure!(
                    worker || TOOLS.contains(&unit),
                    "{unit} does not belong in the home of the build role"
                );
                ensure!(
                    !worker || per_host,
                    "{unit} has one identity for the whole fleet, and it runs on Linux. A second one needs a host identity (hgl-ai#2680)"
                );
            }
            Role::Single => ensure!(
                !service || unit == SCHEDULER || single_user::CAP_USERS.contains(&unit) && per_host,
                "{unit} does not run on a single-user Mac"
            ),
        }
        Ok(())
    }

    /// Refuse the settings of the other role's home.
    pub(super) fn holds(self, s: &Settings) -> Result<()> {
        let worker = |name: &String| WORKERS.contains(&name.as_str());
        let foreign = match self {
            Role::Hub => false,
            Role::Seat => s.program.keys().any(worker),
            Role::Build => {
                let tool = |name: &String| name == "hgl-ai" || TOOLS.contains(&name.as_str());
                !s.logins.is_empty()
                    || s.landing.is_some()
                    || !s.program.keys().all(|name| worker(name) || tool(name))
            }
            Role::Single => {
                let service = |name: &String| crate::hub::APPLICATIONS.contains(&name.as_str());
                let own = |name: &String| single_user::SERVICES.contains(&name.as_str());
                s.landing.is_some() || s.program.keys().any(|name| service(name) && !own(name))
            }
        };
        ensure!(!foreign, "the host file is of another role's home");
        Ok(())
    }

    /// Refuse the inputs of the other role, before anything is read or made.
    pub(super) fn inputs(self, s: &Stage) -> Result<()> {
        if !self.builds() {
            ensure!(
                s.contracts.is_none() && s.build_home.is_none(),
                "[contracts] and [build_home] are for the home of the build role"
            );
            return Ok(());
        }
        let shared = s.tree.as_ref().is_some_and(|t| t.shared_places);
        ensure!(
            self != Role::Single
                || (s.landing.is_none() && s.manifests.is_empty() && s.worker.is_none() && !shared),
            "landing, manifests, the workers' login and shared places do not belong on a single-user Mac"
        );
        ensure!(
            self != Role::Build
                || s.landing.is_none()
                    && s.skills.is_empty()
                    && s.manifests.is_empty()
                    && s.limits.is_none()
                    && s.load.is_none()
                    && s.bridge.is_none()
                    && s.worker.is_none()
                    && !shared,
            "landing, the workers' login, skills, manifests, limits, load, the bridge's figures and shared places do not belong in the home of the build role"
        );
        let mut units = s.program.keys().filter_map(|role| role.split('.').next());
        ensure!(
            s.contracts.is_none() || units.any(|unit| WORKERS.contains(&unit)),
            "give [contracts] together with the builder or the tester"
        );
        Ok(())
    }
}

/// The private offline Rust staged for this login.
pub(super) fn toolchain(host: &Host, tools: &[&str]) -> Result<()> {
    let bin = host.home.join("toolchain/bin");
    host.managed.dir(&bin)?;
    for dir in [bin.parent().unwrap(), &bin] {
        files::directory(dir, false)?;
    }
    for tool in tools {
        let at = bin.join(tool);
        let m = at.symlink_metadata();
        let m = m.with_context(|| format!("no {tool} in toolchain/bin"))?;
        let found = Found::new(&m).file().owner(unsafe { libc::geteuid() });
        let found = found.any(0o100, "its owner run it").closed();
        found.accept("unsafe tool", &at)?;
    }
    Ok(())
}

/// The end of a launcher's search for the bootstrap's Git directory: only a
/// directory with a `git` in it counts, and the system's own needs no entry.
pub(super) const GIT_CHECK: &str = r#"case "$gitdir" in
    *[!a-zA-Z0-9_./@+-]*|/usr/bin) gitdir= ;;
    /*) [ -x "$gitdir/git" ] || gitdir= ;;
    *) gitdir= ;;
esac"#;

/// The environment of a worker's launcher. launchd gives it the toolchain, the
/// audited Git directory and the system path, in that order. The toolchain and
/// the Cargo home are this home's own, whatever the caller has.
pub(super) fn environment(host: &Host) -> Result<String> {
    let quoted = |path: &str| -> Result<String> {
        let path = host.home.join(path);
        Ok(shell_quote(path.to_str().context("bad launch path")?))
    };
    Ok(format!(
        r#"bin={bin}
toolchain={toolchain}
gitdir=
case "${{PATH-}}" in
    "$toolchain":/*:{SYSTEM_PATH}) gitdir=${{PATH#"$toolchain":}}; gitdir=${{gitdir%:{SYSTEM_PATH}}} ;;
esac
{GIT_CHECK}
export CARGO_HOME={cargo}
export PATH="$bin:$toolchain:${{gitdir:+$gitdir:}}{SYSTEM_PATH}":{local}:{tools}"#,
        bin = quoted(".local/bin/v3/bin")?,
        toolchain = quoted("toolchain/bin")?,
        cargo = quoted("cargo")?,
        local = quoted(".local/bin")?,
        tools = quoted("cargo/bin")?,
    ))
}

/// The same path without the Git directory, which only launchd knows.
pub(super) fn service_path(home: &Path) -> String {
    let h = home.display();
    format!("{h}/.local/bin/v3/bin:{h}/toolchain/bin:{SYSTEM_PATH}:{h}/.local/bin:{h}/cargo/bin")
}

/// The path of [`environment`], for a pair that launchd starts without a launcher.
pub(crate) fn worker_path(home: &str, git: &str) -> String {
    format!(
        "{home}/.local/bin/v3/bin:{home}/toolchain/bin:{git}:{SYSTEM_PATH}:{home}/.local/bin:{home}/cargo/bin"
    )
}

/// The path of the bridge and its roles on a Mac, which `Bundle::role` writes
/// too. cap grants a seat the toolchain and `.cargo/bin`, and not the workers' `cargo/bin`.
pub(super) fn seat_path(home: &Path) -> String {
    let h = home.display();
    format!("{h}/.local/bin/v3/bin:{SYSTEM_PATH}:{h}/.local/bin:{h}/toolchain/bin:{h}/.cargo/bin")
}

/// 512-byte sectors per GiB, as `hdiutil attach -nomount ram://<sectors>` expects.
const SECTORS_PER_GIB: u64 = 1 << 21;

/// What a Mac tester launcher should do for `[tester] scratch` before `exec`.
enum ScratchPlan<'a> {
    None,
    Volume {
        path: &'a str,
        name: &'a str,
        sectors: u64,
        bytes: u64,
    },
    Unsupported {
        path: &'a str,
    },
}

/// Inspect `[tester]` settings to decide whether a Mac launcher should make an APFS
/// disk in memory (`scratch` set and `scratch_memory_gib > 0`). Any absolute path the
/// tester accepts is accepted here too; unsupported layouts warn at launch rather than
/// failing staging or stopping the tester (hgl-ai#5563).
pub(super) fn scratch_settings(settings: &toml::Table) -> Result<(Option<&str>, u32)> {
    let scratch = match settings.get("scratch") {
        None => None,
        Some(value) => {
            let path = value
                .as_str()
                .context("tester.scratch must be an absolute path")?;
            ensure!(
                Path::new(path).is_absolute(),
                "tester.scratch must be an absolute path"
            );
            Some(path)
        }
    };
    let gib = match settings.get("scratch_memory_gib") {
        None => 0u32,
        Some(value) => value
            .as_integer()
            .and_then(|n| u32::try_from(n).ok())
            .context("tester.scratch_memory_gib must be a non-negative integer")?,
    };
    Ok((scratch, gib))
}

fn scratch_plan(settings: &toml::Table) -> Result<ScratchPlan<'_>> {
    let (scratch, gib) = scratch_settings(settings)?;
    let Some(path) = scratch else {
        return Ok(ScratchPlan::None);
    };
    if gib == 0 {
        return Ok(ScratchPlan::None);
    }
    let valid_name = |name: &&str| {
        let ok = |b: u8| b.is_ascii_alphanumeric() || b"._- ".contains(&b);
        let len = (1..=255).contains(&name.len());
        len && !name.starts_with(['.', '-', ' ']) && !name.ends_with(' ') && name.bytes().all(ok)
    };
    Ok(match path.strip_prefix("/Volumes/").filter(valid_name) {
        Some(name) => ScratchPlan::Volume {
            path,
            name,
            sectors: u64::from(gib) * SECTORS_PER_GIB,
            bytes: u64::from(gib) << 30,
        },
        None => ScratchPlan::Unsupported { path },
    })
}

/// Shell step for a Mac tester launcher: make an APFS disk in memory at `path` when
/// nothing is mounted there, mode 0700. A failure warns on stderr, cleans up any newly
/// attached disk, and never stops the tester from starting (hgl-ai#5563).
fn render_scratch_disk(path: &str, name: &str, sectors: u64, bytes: u64) -> String {
    let path = shell_quote(path);
    let name = shell_quote(name);
    format!(
        r#"(
    scratch={path}
    mounted_dev() {{
        [ -d "$1" ] && [ ! -L "$1" ] || return 1
        line=$(df -P "$1" 2>/dev/null | awk 'NR == 2 {{ print }}') || return 1
        [ -n "$line" ] || return 1
        mp=$(printf '%s\n' "$line" | awk '{{ sub(/^.*[[:space:]][0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+[[:space:]]+([0-9]+%|-)[[:space:]]+/, ""); print }}')
        [ "$mp" = "$1" ] || return 1
        printf '%s\n' "$line" | awk '{{ print $1 }}'
    }}
    warn() {{
        printf 'warning: tester scratch %s: %s\n' "$scratch" "$1" >&2
    }}
    detach() {{
        hdiutil detach "$1" >/dev/null 2>&1 || hdiutil detach -force "$1" >/dev/null 2>&1 || :
    }}
    is_store_of() {{
        base=$1
        cand=$2
        case "$cand" in
            "$base") return 0 ;;
            "${{base}}s"[0-9]*)
                case "${{cand#"${{base}}s"}}" in
                    *[!0-9]*) return 1 ;;
                    *) return 0 ;;
                esac ;;
            *) return 1 ;;
        esac
    }}
    owns_volume() {{
        base=${{1#/dev/}}
        vol=$2
        case "$vol" in
            /dev/*)
                if is_store_of "$base" "${{vol#/dev/}}"; then
                    return 0
                fi ;;
            *) return 1 ;;
        esac
        info=$(diskutil info "$vol" 2>/dev/null) || return 1
        store=$(printf '%s\n' "$info" | awk -F: '
            /^[[:space:]]*APFS Physical Store:/ {{
                v = $2
                gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
                print v
                exit
            }}
        ')
        if [ -z "$store" ]; then
            container=$(printf '%s\n' "$info" | awk -F: '
                /^[[:space:]]*(APFS Container|Part of Whole):/ {{
                    v = $2
                    gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
                    print v
                    exit
                }}
            ')
            case "$container" in
                disk[0-9]*)
                    case "${{container#disk}}" in
                        *[!0-9]*) container= ;;
                    esac ;;
                *) container= ;;
            esac
            if [ -n "$container" ]; then
                cinfo=$(diskutil info "/dev/$container" 2>/dev/null) || return 1
                store=$(printf '%s\n' "$cinfo" | awk -F: '
                    /^[[:space:]]*APFS Physical Store:/ {{
                        v = $2
                        gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
                        print v
                        exit
                    }}
                ')
            fi
        fi
        [ -n "$store" ] && is_store_of "$base" "$store"
    }}
    find_volume() {{
        base=${{1#/dev/}}
        out=$2
        vol=$(diskutil apfs list 2>/dev/null | awk -v base="$base" '
            /Container disk[0-9]+|APFS Container Reference:/ {{ in_ours = 0 }}
            /APFS Physical Store Disk:/ {{
                s = $NF
                in_ours = (s == base || (index(s, base "s") == 1 && substr(s, length(base) + 2) ~ /^[0-9]+$/))
            }}
            in_ours && /APFS Volume Disk/ {{
                for (i = 1; i <= NF; i++) {{
                    if ($i ~ /^disk[0-9]+s[0-9]+$/) {{
                        print "/dev/" $i
                        exit
                    }}
                }}
            }}
        ')
        if [ -z "$vol" ]; then
            vol=$(printf '%s\n' "$out" | awk '
                /Formatting disk[0-9]+s[0-9]+ / {{
                    for (i = 1; i <= NF; i++) {{
                        if ($i ~ /^disk[0-9]+s[0-9]+$/) {{
                            print "/dev/" $i
                            exit
                        }}
                    }}
                }}
            ')
        fi
        [ -n "$vol" ] && owns_volume "$1" "$vol" && printf '%s\n' "$vol"
    }}
    if mounted_dev "$scratch" >/dev/null; then
        exit 0
    fi
    existing_empty=0
    if [ -d "$scratch" ] && [ ! -L "$scratch" ]; then
        rmdir "$scratch" 2>/dev/null || :
    fi
    if [ -e "$scratch" ] || [ -L "$scratch" ]; then
        if [ -d "$scratch" ] && [ ! -L "$scratch" ]; then
            if ! entries=$(ls -A "$scratch" 2>/dev/null); then
                warn 'exists and cannot be read'
                exit 0
            fi
            if [ -n "$entries" ]; then
                warn 'exists, is not empty, and nothing is mounted there'
                exit 0
            fi
            existing_empty=1
        else
            warn 'exists and nothing is mounted there'
            exit 0
        fi
    fi
    before_ok=0
    before_disks=
    if before_raw=$(diskutil list 2>/dev/null); then
        before_disks=$(printf '%s\n' "$before_raw" | awk '/^\/dev\/disk[0-9]+[[:space:]]/ {{ printf " %s", $1 }}')
        if [ -n "$before_disks" ]; then
            before_ok=1
        fi
    fi
    if ! raw=$(hdiutil attach -nomount ram://{sectors}); then
        warn 'hdiutil attach failed'
        exit 0
    fi
    dev=$(printf '%s\n' "$raw" | awk '
        NF == 0 {{ next }}
        {{
            lines++
            if (lines == 1 && NF == 1 && $1 ~ /^\/dev\/disk[0-9]+$/) {{
                ok = $1
            }} else {{
                bad = 1
            }}
        }}
        END {{ if (lines == 1 && !bad) print ok }}
    ')
    if [ -z "$dev" ]; then
        cand=$(printf '%s\n' "$raw" | awk '
            {{
                for (i = 1; i <= NF; i++) {{
                    if ($i ~ /^\/dev\/r?disk[0-9]+(s[0-9]+)?$/) {{
                        d = $i
                        sub(/^\/dev\/r?disk/, "/dev/disk", d)
                        sub(/s[0-9]+$/, "", d)
                        if (!seen[d]++) {{
                            count++
                            only = d
                        }}
                    }}
                }}
            }}
            END {{ if (count == 1) print only }}
        ')
        identified=0
        if [ -n "$cand" ] && [ "$before_ok" = 1 ]; then
            case "$before_disks " in
                *" $cand "*) ;;
                *)
                    if cinfo=$(diskutil info "$cand" 2>/dev/null) && printf '%s\n' "$cinfo" | awk -v bytes={bytes} '
                        /^[[:space:]]*Whole:[[:space:]]*Yes[[:space:]]*$/ {{ whole = 1 }}
                        /^[[:space:]]*Protocol:[[:space:]]*Disk Image[[:space:]]*$/ {{ proto = 1 }}
                        /^[[:space:]]*Disk Size:/ && index($0, "(" bytes " Bytes)") > 0 {{ size = 1 }}
                        /^[[:space:]]*Mounted:[[:space:]]*(No|Not applicable( \([^)]*\))?)[[:space:]]*$/ {{ unmounted = 1 }}
                        END {{ exit !(whole && proto && size && unmounted) }}
                    '; then
                        identified=1
                    fi ;;
            esac
        fi
        if [ "$identified" = 1 ]; then
            if hdiutil detach "$cand" >/dev/null 2>&1; then
                warn "unexpected hdiutil output (detached $cand)"
            else
                warn "unexpected hdiutil output; failed to detach $cand (memory disk may remain attached)"
            fi
        else
            warn 'unexpected hdiutil output; memory disk may remain attached'
        fi
        exit 0
    fi
    if ! erase_out=$(diskutil erasevolume APFS {name} "$dev"); then
        detach "$dev"
        warn 'diskutil erasevolume failed'
        exit 0
    fi
    if [ "$existing_empty" = 1 ]; then
        new_vol=$(find_volume "$dev" "$erase_out") || new_vol=
        if [ -z "$new_vol" ] || ! diskutil unmount "$new_vol" >/dev/null || ! diskutil mount -mountPoint "$scratch" "$new_vol" >/dev/null; then
            detach "$dev"
            warn 'could not mount volume on existing empty scratch directory'
            exit 0
        fi
    fi
    if ! vol=$(mounted_dev "$scratch"); then
        detach "$dev"
        warn 'volume did not mount there'
        exit 0
    fi
    if ! owns_volume "$dev" "$vol"; then
        detach "$dev"
        warn 'volume at scratch does not belong to the new memory disk'
        exit 0
    fi
    if ! chmod 700 "$scratch"; then
        detach "$dev"
        warn 'chmod 700 failed'
        exit 0
    fi
) || :
"#
    )
}

/// Shell step when `[tester]` requests an in-memory disk at a path that cannot be mounted
/// directly by `diskutil erasevolume APFS`: warn if nothing is mounted there and still
/// start the tester (hgl-ai#5563).
fn render_unsupported_scratch(path: &str) -> String {
    let path = shell_quote(path);
    format!(
        r#"(
    scratch={path}
    mounted() {{
        [ -d "$1" ] && [ ! -L "$1" ] || return 1
        mp=$(df -P "$1" 2>/dev/null | awk 'NR == 2 {{ sub(/^.*[[:space:]][0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+[[:space:]]+([0-9]+%|-)[[:space:]]+/, ""); print }}') || return 1
        [ "$mp" = "$1" ]
    }}
    if ! mounted "$scratch"; then
        printf 'warning: tester scratch %s: automatic memory disk requires /Volumes/<name>\n' "$scratch" >&2
    fi
) || :
"#
    )
}

/// Optional shell block before `exec` in a Mac tester's launcher, when `[tester]` sets
/// `scratch` and a non-zero `scratch_memory_gib` (hgl-ai#5563).
pub(super) fn scratch_disk(settings: &toml::Table) -> Result<String> {
    Ok(match scratch_plan(settings)? {
        ScratchPlan::None => String::new(),
        ScratchPlan::Volume {
            path,
            name,
            sectors,
            bytes,
        } => render_scratch_disk(path, name, sectors, bytes),
        ScratchPlan::Unsupported { path } => render_unsupported_scratch(path),
    })
}

/// The files of a contract tree by their path in it. An installed one is
/// private. The reviewed digest covers the bytes read here, and only those are
/// published, so the modes of a source do not matter.
pub(super) fn tree(root: &Path, installed: bool) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        let m = look(&dir)?;
        let found = Found::new(&m).folder();
        found.accept("unsafe contract tree", &dir)?;
        if installed {
            files::directory(&dir, false)?;
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.symlink_metadata()?.is_dir() {
                dirs.push(path);
                continue;
            }
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .with_context(|| format!("cannot open the contract file {}", path.display()))?;
            let m = file.metadata()?;
            let mut found = Found::new(&m).file();
            if installed {
                found = found.owner(unsafe { libc::geteuid() }).mode(0o600);
            }
            found.accept("unsafe contract file", &path)?;
            let name = path.strip_prefix(root)?.to_str();
            let name = name.filter(|n| !n.contains(char::is_control));
            let mut bytes = vec![];
            file.read_to_end(&mut bytes)?;
            files.insert(name.context("bad contract file name")?.to_owned(), bytes);
        }
    }
    Ok(files)
}

/// The digest of what `find . -type f | LC_ALL=C sort | xargs shasum -a 256`
/// prints in the tree.
pub(super) fn tree_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let lines = files
        .iter()
        .map(|(name, bytes)| format!("{}  ./{name}\n", digest(bytes)));
    digest(lines.collect::<String>().as_bytes())
}

/// A tree has its digest for a name, so a worker's settings say which it reads
/// and a later one takes no staged tree's place.
pub(super) fn contracts_at(base: &Path, sha: &str) -> PathBuf {
    base.join("contracts").join(sha)
}

pub(super) fn verify_contracts(base: &Path, s: &Settings) -> Result<()> {
    for sha in s.contracts.values().collect::<BTreeSet<_>>() {
        ensure!(
            sha.len() == 64
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && &tree_digest(&tree(&contracts_at(base, sha), true)?) == sha,
            "staged contract tree drift"
        );
    }
    Ok(())
}

/// A reviewed contract tree, checked and not yet in its place.
pub(super) struct Contracts {
    pub sha: String,
    /// None where the same tree is there already.
    files: Option<BTreeMap<String, Vec<u8>>>,
}

impl Contracts {
    pub(super) fn check(host: &Host, given: &Policy) -> Result<Self> {
        ensure!(given.path.is_absolute(), "absolute path required");
        let files = tree(&given.path, false)?;
        ensure!(
            !files.is_empty() && tree_digest(&files) == given.sha256,
            "contract tree digest mismatch"
        );
        let place = contracts_at(&host.base, &given.sha256);
        let there = match place.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            found => {
                found?;
                ensure!(
                    tree_digest(&tree(&place, true)?) == given.sha256,
                    "staged contract tree drift"
                );
                true
            }
        };
        Ok(Self {
            sha: given.sha256.clone(),
            files: (!there).then_some(files),
        })
    }

    /// The tree appears whole. What an interrupted run left is made again.
    pub(super) fn publish(self, host: &Host) -> Result<()> {
        let Some(files) = self.files else {
            return Ok(());
        };
        let place = contracts_at(&host.base, &self.sha);
        let parent = place.parent().unwrap();
        if !parent.try_exists()? {
            host.managed.mkdir(parent)?;
        }
        let dir = host.managed.destination(parent)?;
        files::directory(parent, false)?;
        let stage = parent.join(".new");
        match fs::remove_dir_all(&stage) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut made = BTreeSet::new();
        let mut mkdir = |path: &Path| -> Result<()> {
            use std::os::unix::fs::DirBuilderExt;
            if made.insert(path.to_owned()) {
                fs::DirBuilder::new().mode(0o700).create(path)?;
            }
            Ok(())
        };
        mkdir(&stage)?;
        for (name, bytes) in files {
            let path = stage.join(&name);
            let above: Vec<_> = path
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != stage)
                .collect();
            for dir in above.into_iter().rev() {
                mkdir(dir)?;
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        for path in &made {
            File::open(path)?.sync_all()?;
        }
        renameat_with(&dir, ".new", &dir, &self.sha, RenameFlags::NOREPLACE)?;
        dir.sync_all()?;
        Ok(())
    }
}

/// What launchd says of a job of the bootstrap.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    Unregistered,
    Dormant,
    Active,
    Unknown,
}

/// The first value of `key` in what `launchctl print` says: that of the job itself.
pub(super) fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    first(text.lines(), key)
}

/// The first value of `key` in these lines of it.
fn first<'a>(lines: impl Iterator<Item = &'a str>, key: &str) -> Option<&'a str> {
    let mut rows = lines.filter_map(|l| l.trim().split_once(" = "));
    rows.find(|(k, _)| *k == key).map(|(_, v)| v.trim())
}

/// The lines of the job itself, without those of its endpoints and the like.
fn top(text: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0;
    text.lines().filter(move |line| {
        match line.trim() {
            "}" => depth -= 1,
            line if line.ends_with('{') => depth += 1,
            _ => return depth == 1,
        }
        false
    })
}

/// The bootstrap's own reading of `launchctl print` (`loaded` there).
fn printed(text: &str, program: &Path, user: &str) -> Job {
    let field = |key: &str| field(text, key);
    let Some(state) = field("state") else {
        return Job::Unknown;
    };
    if field("program") != program.to_str() || field("username") != Some(user) {
        return Job::Unknown;
    }
    let pid = field("pid").is_some_and(|v| v != "0");
    if state == "not running" && !pid {
        Job::Dormant
    } else {
        Job::Active
    }
}

fn job(sys: &dyn System, host: &Host, user: &str, name: &str) -> Job {
    let Some(parent) = host.home.parent() else {
        return Job::Unknown;
    };
    let program = parent.join(format!("launch-{name}"));
    asked(sys, name, |text| printed(text, &program, user))
}

/// What `read` makes of launchd's answer for the job `name`.
fn asked(sys: &dyn System, name: &str, read: impl Fn(&str) -> Job) -> Job {
    let cmd = Cmd::new("/bin/launchctl")
        .args(["print", &format!("system/org.hgl-ai.v3.{name}")])
        .bounded_output(1 << 20);
    match sys.run(&cmd) {
        Ok(o) if o.ok() && !o.stdout_invalid => read(&o.stdout),
        Ok(o) if matches!(o.code, Some(3 | 113 | 125)) => Job::Unregistered,
        _ => Job::Unknown,
    }
}

/// What launchd says of a job that root's step or a roll loaded, as the root helper reads it
/// (units/deploy, `src/mac/launchd.rs`): one of these definitions, program and login. It runs
/// only with a process of its own, whatever its `state` says and its endpoints have.
fn moved(sys: &dyn System, name: &str, files: &[PathBuf], program: &Path, user: &str) -> Job {
    asked(sys, name, |text| {
        let field = |key: &str| first(top(text), key);
        let ours = files.iter().any(|file| field("path") == file.to_str());
        if !ours || field("program") != program.to_str() || field("username") != Some(user) {
            return Job::Unknown;
        }
        match field("pid").and_then(|pid| pid.parse::<u32>().ok()) {
            Some(1..) => Job::Active,
            _ => Job::Dormant,
        }
    })
}

/// Where launchd finds at boot what `install mac-pairs` and a roll keep there.
fn at_boot(name: &str) -> PathBuf {
    let daemons = Path::new("/Library").join("LaunchDaemons");
    daemons.join(format!("org.hgl-ai.v3.{name}.plist"))
}

/// Whether launchd will start `app` as soon as its program is there.
pub(super) fn waits(host: &Host, app: &str) -> Result<bool> {
    requested(&host.managed.dir(&host.base)?, &host.base, app)
}

/// Where root keeps what deploy rolls on this Mac, beside the homes (`install mac-pairs`).
pub(crate) fn units(home: &Path) -> Result<PathBuf> {
    Ok(home
        .parent()
        .context("no parent of this home")?
        .join("units"))
}

/// Where cap keeps its lock-file shares on this Mac: beside the homes of a dedicated Mac,
/// or inside the private stack of a single-user Mac. Linux uses abstract sockets.
pub(crate) fn shares_dir(home: &Path, role: Role) -> Result<Option<PathBuf>> {
    match role {
        Role::Hub => Ok(None),
        Role::Seat | Role::Build => Ok(Some(
            home.parent()
                .context("no parent of this home")?
                .join("cap-shares"),
        )),
        Role::Single => Ok(Some(home.join("cap-shares"))),
    }
}

/// Doctor's row for the shared `cap-shares` directory of a dedicated Mac.
pub(crate) fn shares_row(host: &Host) -> Check {
    shares_row_for(host, unsafe { libc::getegid() })
}

fn shares_row_for(host: &Host, gid: u32) -> Check {
    let name = "cap shares";
    if !matches!(host.role, Role::Build | Role::Seat) {
        return Check::ok(name, "not used on this role");
    }
    let fix = "run the Mac bootstrap or install mac-pairs as root";
    let path = match shares_dir(&host.home, host.role) {
        Ok(Some(path)) => path,
        Ok(None) => return Check::ok(name, "not used on this role"),
        Err(e) => return Check::fail(name, format!("{e:#}"), fix),
    };
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Check::warn(name, format!("{} is missing", path.display()), fix);
        }
        Err(e) => {
            return Check::fail(name, format!("cannot inspect {}: {e}", path.display()), fix);
        }
    };
    let mode = meta.mode() & 0o7777;
    let mut found = Found::new(&meta).folder().owner(host.root.uid).also(
        matches!(mode, 0o1770 | 0o1777),
        format!("its mode is {mode:04o}, not 1770 or 1777"),
    );
    if mode == 0o1770 {
        found = found.group(gid);
    }
    match found.accept("unsafe cap shares", &path) {
        Ok(()) => Check::ok(name, format!("{} ({mode:04o})", path.display())),
        Err(e) => Check::fail(name, format!("{e:#}"), fix),
    }
}

/// Whether root's step has moved `app` there.
pub(super) fn handed_over(host: &Host, app: &str) -> Result<bool> {
    match units(&host.home)?.join(app).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// How many seconds the two looks of [`only_tried`] are apart. launchd waits 10 s from one start
/// of a job to the next, so a start between them is likely. Nothing rests on there being one.
const BETWEEN_LOOKS: u32 = 11;

/// Doctor's word, and that of `install stopped`, for a job of [`only_tried`].
const TRIED: &str = "stopped; launchd still tries";

/// What installs the start scripts, and so has their text.
const BOOTSTRAP: &str = include_str!("../../mac/bootstrap.sh");

/// The start script after its settings (`launcher` of the bootstrap), up to the start of the
/// program.
fn start_text() -> Option<&'static str> {
    let (_, body) = BOOTSTRAP.split_once(r#""service_path=$path" '"#)?;
    let start = r#"exec "$home/$exe" ;;"#;
    body.get(..body.find(start)? + start.len())
}

/// Whether this is the bootstrap's start script of `app` in this home. It ends without the
/// request `queue-<app>/ready`, before it starts the program. This alone makes [`only_tried`]
/// safe: launchd goes on with its starts while the program is exchanged.
fn refuses(script: &str, home: &Path, app: &str) -> bool {
    let uid = unsafe { libc::geteuid() };
    let settings = format!(
        "#!/bin/sh -p\nset -efu\numask 077\nexport PATH={SYSTEM_PATH} LC_ALL=C\nuid={uid}\nhome={}\njob={app}\nservice_path=",
        home.display()
    );
    let Some(start) = start_text() else {
        return false;
    };
    let rest = script.strip_prefix(&settings);
    rest.and_then(|rest| rest.split_once('\n'))
        .is_some_and(|(path, body)| {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"_./@+:-".contains(&b);
            path.bytes().all(plain) && body.starts_with(start)
        })
}

/// Whether root alone can change the start script: `protected_file` and `protected_dir` of the
/// bootstrap, which also refuse an access list, and each directory above it.
fn protected(sys: &dyn System, script: &Path) -> bool {
    let paths: Option<Vec<_>> = script
        .ancestors()
        .filter(|path| path.parent().is_some())
        .map(Path::to_str)
        .collect();
    let Some(paths) = paths else {
        return false;
    };
    let ask = |program: &str, options: &[&str]| {
        let cmd = Cmd::new(program)
            .args(options.iter().chain(&paths).copied())
            .bounded_output(1 << 16);
        let out = sys.run(&cmd).ok().filter(|o| o.ok() && !o.stdout_invalid)?;
        let lines: Vec<_> = out.stdout.lines().map(str::to_owned).collect();
        // An access list has lines of its own.
        (lines.len() == paths.len()).then_some(lines)
    };
    let Some(modes) = ask("/usr/bin/stat", &["-f", "%u %Lp %l %HT"]) else {
        return false;
    };
    let dir = |line: &String| {
        let words: Vec<_> = line.split_whitespace().collect();
        matches!(words[..], ["0", mode, _, "Directory"]
            if u32::from_str_radix(mode, 8).is_ok_and(|mode| mode & 0o022 == 0))
    };
    modes[0] == "0 755 1 Regular File"
        && modes[1..].iter().all(dir)
        && ask("/bin/ls", &["-lde"]).is_some()
}

/// Whether this login has no process of `app`: of its program, or of the launcher that a stage
/// wrote, which a shell runs. A failed look is no sign of that.
fn no_process(sys: &dyn System, host: &Host, app: &str) -> bool {
    let program = host.base.join("services/bin").join(app);
    let launcher = host.home.join("bin").join(app);
    let uid = unsafe { libc::geteuid() }.to_string();
    let runs = |line: &str| {
        let mut words = line.split_whitespace();
        if words.next() != Some(&uid) {
            return false;
        }
        let first = words.next().map(Path::new);
        let shell = first.is_some_and(|first| first.ends_with("sh"));
        let script = words.find(|word| !word.starts_with('-')).map(Path::new);
        first == Some(&program) || first == Some(&launcher) || shell && script == Some(&launcher)
    };
    let cmd = Cmd::new("/bin/ps")
        .args(["-axww", "-o", "uid=,command="])
        .bounded_output(16 << 20);
    // The list has this `ps` at least. An empty one says nothing.
    sys.run(&cmd).is_ok_and(|out| {
        out.ok()
            && !out.stdout_invalid
            && !out.stdout.trim().is_empty()
            && !out.stdout.lines().any(runs)
    })
}

/// What changes in the queue of `app` with each request that comes or goes, also with one that
/// does both between two looks.
fn queue_stamp(host: &Host, app: &str) -> Result<[i64; 5]> {
    let root = host.managed.dir(&host.base)?;
    let m = queue(&root, &host.base, app)?.0.metadata()?;
    let inode = i64::try_from(m.ino())?;
    Ok([inode, m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()])
}

/// Whether launchd only tries to start `app`, which nobody asked for (hgl-ai#7837), and what it
/// says of the job at the end: `Active` while it still tries. It can miss that the queue is
/// empty, and then starts the job every 10 s for as long as the Mac is up. Each start ends at
/// once. This takes [`BETWEEN_LOOKS`] seconds.
///
/// A process of `app` needs a request. None was there at the first look, and none came since, or
/// the queue had changed. So none can have started in between, seen or not.
fn only_tried(sys: &dyn System, host: &Host, user: &str, app: &str) -> Option<Job> {
    let parent = host.home.parent()?;
    let script = parent.join(format!("launch-{app}"));
    if !refuses(&fs::read_to_string(&script).ok()?, &host.home, app) || !protected(sys, &script) {
        return None;
    }
    let idle = || {
        let tries = Cell::new(false);
        let job = asked(sys, app, |text| {
            let pid = field(text, "pid").is_some_and(|pid| pid != "0");
            tries.set(field(text, "state") == Some("spawn scheduled") && !pid);
            printed(text, &script, user)
        });
        let idle = (job == Job::Dormant || job == Job::Active && tries.get())
            && no_process(sys, host, app)
            && waits(host, app).is_ok_and(|asked| !asked);
        idle.then_some(job)
    };
    let second = Cmd::new("/bin/sleep")
        .arg("1")
        .time_limit(Some(Duration::from_secs(60)));
    let before = queue_stamp(host, app).ok()?;
    idle()?;
    for _ in 0..BETWEEN_LOOKS {
        if !sys.run(&second).is_ok_and(|out| out.ok()) || !no_process(sys, host, app) {
            return None;
        }
    }
    let job = idle()?;
    (queue_stamp(host, app).ok()? == before).then_some(job)
}

/// Whether `app` runs on this Mac, and whether its queue asks for it, or why that is not known.
/// A job that runs on after its request was removed is not stopped, nor is one whose request is still there. One that launchd only
/// tries to start is stopped. It is `Active` here if launchd still does so at the end.
fn local(sys: &dyn System, host: &Host, user: &str, app: &str) -> (Job, Result<bool>, Local) {
    let job = job(sys, host, user, app);
    let asked = waits(host, app);
    let state = match (job, asked.as_ref().ok()) {
        (Job::Active, Some(true)) => Local::Running,
        (Job::Dormant | Job::Unregistered, Some(false)) => Local::Stopped,
        (Job::Active, Some(false)) => match only_tried(sys, host, user, app) {
            Some(last) => return (last, asked, Local::Stopped),
            None => Local::Unsure,
        },
        _ => Local::Unsure,
    };
    (job, asked, state)
}

pub(super) fn stopped(sys: &dyn System, host: &Host, app: &str) -> bool {
    if host.role == Role::Single {
        return single_user::stopped(sys, host, app);
    }
    identity("id", "-un").is_ok_and(|user| local(sys, host, &user, app).2 == Local::Stopped)
}

/// `install stopped APP`: the rule by which a stage exchanges a program, for the scripts that
/// wait for a stop.
pub(crate) fn say_stopped(sys: &dyn System, host: &Host, user: &str, app: &str) -> Result<()> {
    let apps: &[&str] = match host.role {
        Role::Seat => &["bridge", crate::hub::DEPLOY, SCHEDULER],
        Role::Build => &WORKERS,
        Role::Hub | Role::Single => &[],
    };
    ensure!(
        apps.contains(&app),
        "{app} has no launchd job of the Mac bootstrap in this home"
    );
    ensure!(
        !handed_over(host, app)?,
        "{app} runs from its protected directory, and deploy rolls its program"
    );
    let (job, _, state) = local(sys, host, user, app);
    ensure!(state == Local::Stopped, "{app} is not seen stopped");
    let word = if job == Job::Active { TRIED } else { "stopped" };
    report!("{app} {word}");
    Ok(())
}

/// Why the queue of `app` is refused. One that the home of an older bootstrap lacks is not.
fn queue_fault(host: &Host, app: &str) -> Option<anyhow::Error> {
    let e = waits(host, app).err()?;
    (NEEDED.contains(&app) || !no_queue(host, app)).then_some(e)
}

/// The queues that [`rows`] checks for this home.
fn row_apps(role: Role, s: &Settings) -> &'static [&'static str] {
    if role == Role::Build {
        &WORKERS
    } else if role == Role::Seat && s.program.contains_key(SCHEDULER) {
        &[SCHEDULER]
    } else {
        &[]
    }
}

/// The services whose queues [`seat_rows`] checks on a seat home.
const SEAT_ROWS: [&str; 2] = ["bridge", crate::hub::DEPLOY];

/// Whether [`rows`] or [`seat_rows`] inspects the queue of `app` for these settings.
fn service_checks_queue(host: &Host, s: &Settings, app: &str) -> bool {
    let listed = row_apps(host.role, s).contains(&app)
        || (host.role == Role::Seat && SEAT_ROWS.contains(&app));
    listed && matches!(handed_over(host, app), Ok(false))
}

/// Doctor's rows of the refused queues where no row of a service says so: each of them if
/// nothing is staged, and else those that neither [`rows`] nor [`seat_rows`] inspects (an
/// unstaged scheduler, or a service that has moved to root's directory).
pub(crate) fn refused_queues(host: &Host, settings: Option<&Settings>) -> Vec<Check> {
    let apps = host.role.queues().iter();
    let apps = apps.filter(|app| settings.is_none_or(|s| !service_checks_queue(host, s, app)));
    apps.filter_map(|app| {
        let e = queue_fault(host, app)?;
        Some(queue_row(format!("{app} queue"), app, &e))
    })
    .collect()
}

/// Doctor's row of a service whose queue is refused. The queue and the failed check are named, and
/// neither a path nor what somebody put there.
fn queue_row(name: String, app: &str, e: &anyhow::Error) -> Check {
    Check::fail(
        name,
        format!("state unsure: queue-{app} is refused: {}", told(e)),
        format!("make queue-{app} a directory of this login, mode 0700, with no entry but ready"),
    )
}

/// Doctor's row of a job that launchd only tries to start.
fn tried(name: String) -> Check {
    Check::warn(
        name,
        TRIED,
        "nothing has to be done: each start ends at once without a request in its queue, and its program can be replaced",
    )
}

/// Doctor's rows of the bootstrap's services. The hub's own checks need the operator's
/// key, which stays on the hub.
pub(crate) fn rows(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    let mut out = vec![];
    for &app in row_apps(host.role, s) {
        let worker = WORKERS.contains(&app);
        let name = format!("{app} service");
        match handed_over(host, app) {
            Ok(false) => {}
            there => {
                let (row, program) = rolled(sys, host, &s.user, app, there);
                out.push(row);
                if worker && let Some(program) = program {
                    out.extend(health(sys, host, app, &program));
                }
                continue;
            }
        }
        let (job, asked, state) = local(sys, host, &s.user, app);
        let staged = s.program.contains_key(app);
        let asked = match asked {
            Ok(asked) => asked,
            Err(e) => {
                out.push(queue_row(name, app, &e));
                continue;
            }
        };
        out.push(match (state, staged) {
            (Local::Stopped, _) if job == Job::Active => tried(name),
            (Local::Stopped, _) if job == Job::Unregistered => Check::fail(
                name,
                "inactive, its launchd job is not registered",
                "finish the Mac bootstrap, see units/install/mac",
            ),
            (Local::Stopped, false) => Check::ok(name, "inactive, no program staged"),
            (Local::Stopped, true) if app == SCHEDULER => Check::warn(
                name,
                "staged, its launchd job is dormant",
                "on the chosen scheduler host, run ../launch-scheduler start from the seat home",
            ),
            (Local::Stopped, true) => Check::warn(
                name,
                "inactive: staged, its launchd job is dormant and its queue is empty",
                "leave it so until the operator's switch to two hosts (hgl-ai#2680)",
            ),
            (Local::Running, true) => Check::ok(name, "running"),
            (Local::Running, false) => Check::fail(
                name,
                "running without a staged program",
                "stop its launchd job",
            ),
            (Local::Unsure | Local::Failed, _) => {
                let why = match (job, asked) {
                    (Job::Active, _) => "running without a request in its queue",
                    (Job::Dormant, _) => "requested, but not running",
                    (Job::Unregistered, _) => "requested, but its launchd job is not registered",
                    (Job::Unknown, _) => "launchd does not say, or has another job of that name",
                };
                Check::fail(
                    name,
                    format!("state unsure: {why}"),
                    format!("inspect it: launchctl print system/org.hgl-ai.v3.{app}"),
                )
            }
        });
        if state == Local::Running && staged && worker {
            let program = host.base.join("services/bin").join(app);
            out.extend(health(sys, host, app, &program));
        }
    }
    out
}

/// Whether nothing at all is at the queue of `app`.
fn no_queue(host: &Host, app: &str) -> bool {
    let at = host.base.join(format!("queue-{app}"));
    matches!(crate::refusal::seen(&at), Ok(None))
}

/// Doctor's rows of what root's step moved to its own directory from a seat home
/// (`install mac-pairs`). Before that there is a row only for a job that launchd keeps trying
/// to start, and for a queue that is refused.
pub(crate) fn seat_rows(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    let services = SEAT_ROWS
        .into_iter()
        .filter_map(|app| match handed_over(host, app) {
            Ok(false) => {
                let (job, asked, state) = local(sys, host, &s.user, app);
                let name = format!("{app} service");
                match asked {
                    Err(_) if !NEEDED.contains(&app) && no_queue(host, app) => None,
                    Err(e) => Some(queue_row(name, app, &e)),
                    Ok(_) => (job == Job::Active && state == Local::Stopped).then(|| tried(name)),
                }
            }
            there => Some(rolled(sys, host, &s.user, app, there).0),
        });
    services.chain(command_rows(host, s)).collect()
}

/// Doctor's rows of the commands that deploy rolls here: whether this login starts them from there.
pub(crate) fn command_rows(host: &Host, s: &Settings) -> Vec<Check> {
    let row = |name: &str| -> Result<Option<Check>> {
        if !handed_over(host, name)? {
            return Ok(None);
        }
        let program = units(&host.home)?.join(name).join("bin").join(name);
        let title = format!("{name} place");
        Ok(Some(if crate::pair::in_place(host, s, name, &program)? {
            Check::ok(
                title,
                "deploy rolls it, and this login starts it from there",
            )
        } else {
            Check::warn(
                title,
                "deploy rolls it, but this login still starts the staged program",
                format!("install pair {name}"),
            )
        }))
    };
    let rows = crate::pair::COMMANDS.into_iter().filter_map(|name| {
        row(name).unwrap_or_else(|e| {
            let fix = format!("install pair {name}");
            Some(Check::fail(format!("{name} place"), format!("{e:#}"), fix))
        })
    });
    rows.collect()
}

/// The row of a unit that deploy rolls here, and its program if that runs.
fn rolled(
    sys: &dyn System,
    host: &Host,
    user: &str,
    app: &str,
    there: Result<bool>,
) -> (Check, Option<PathBuf>) {
    let agent = app == crate::hub::DEPLOY;
    let name = if agent {
        "deploy agent service".into()
    } else {
        format!("{app} service")
    };
    let dir = match there.and_then(|_| units(&host.home)) {
        Ok(units) => units.join(app),
        Err(e) => {
            let fix = "inspect the directory units beside this home";
            return (Check::fail(name, format!("state unsure: {e:#}"), fix), None);
        }
    };
    if agent {
        // One job: its guard, which starts the agent.
        let label = crate::hub::AGENT;
        let guard = [at_boot(label)];
        let state = moved(sys, label, &guard, &dir.join("hgl-ai-deploy"), user);
        let why = match state {
            Job::Active => return (Check::ok(name, "running"), None),
            Job::Dormant => "launchd has its job, but no process of it",
            Job::Unregistered => "its launchd job is not loaded",
            Job::Unknown => "launchd does not say, or has another job of that name",
        };
        let fix = format!("inspect it: launchctl print system/org.hgl-ai.v3.{label}");
        return (Check::fail(name, why, fix), None);
    }
    let program = dir.join("bin").join(app);
    // One file at boot holds the definition of the selected slot.
    let boot = at_boot(&format!("{app}-a.pair"));
    let slots = ["a", "b"].map(|slot| {
        let files = [boot.clone(), dir.join(format!("{slot}.plist"))];
        moved(sys, &format!("{app}-{slot}"), &files, &program, user)
    });
    // As the root helper reads it.
    let hands_over = fs::read_to_string(dir.join("profile"))
        .is_ok_and(|text| text.lines().any(|line| line == "hands_over yes"));
    let verify = format!("ask as root: {}/hgl-ai-deploy verify", dir.display());
    let half = |runs: &str, other: &str| {
        format!(
            "state unsure: slot {runs} runs, but of slot {other} launchd does not say, or has \
             another job of that name"
        )
    };
    let idle = |runs: &str, other: &str| {
        format!(
            "running, slot {runs} of its pair, but launchd has slot {other} without a process, \
             so no roll can start"
        )
    };
    let row = match slots {
        [Job::Active, Job::Unregistered] => Check::ok(name, "running, slot a of its pair"),
        [Job::Unregistered, Job::Active] => Check::ok(name, "running, slot b of its pair"),
        [Job::Active, Job::Active] if hands_over => Check::ok(
            name,
            "running in both slots: the old process ends its work beside the new one",
        ),
        [Job::Active, Job::Active] => Check::warn(
            name,
            "running in both slots: a roll is under way or was cut off",
            "hgl-ai deploy status",
        ),
        [Job::Active, Job::Unknown] => Check::fail(name, half("a", "b"), verify),
        [Job::Unknown, Job::Active] => Check::fail(name, half("b", "a"), verify),
        [Job::Unknown, _] | [_, Job::Unknown] => Check::fail(
            name,
            "state unsure: launchd does not say, or has another job of that name",
            verify,
        ),
        [Job::Active, Job::Dormant] => Check::warn(name, idle("a", "b"), verify),
        [Job::Dormant, Job::Active] => Check::warn(name, idle("b", "a"), verify),
        [Job::Dormant, _] | [_, Job::Dormant] => Check::fail(
            name,
            "not running: launchd has its slot, but no process of it",
            verify,
        ),
        [Job::Unregistered, Job::Unregistered] => Check::fail(
            name,
            "not running: neither slot of its pair is loaded",
            verify,
        ),
    };
    let runs = slots.contains(&Job::Active) && !slots.contains(&Job::Unknown);
    (row, runs.then_some(program))
}

/// The worker's report on its own settings, asked of its program and not of
/// the hub.
pub(super) fn health(sys: &dyn System, host: &Host, app: &str, exe: &Path) -> Vec<Check> {
    let group = if app == "tester" { "test" } else { app };
    let run = || -> Result<Vec<Check>> {
        let file = host.base.join("services").join(format!("{app}.toml"));
        let cmd = Cmd::new(exe.to_str().context("bad program path")?)
            .args([group, "health", "--json"])
            .cwd(&host.home)
            .env("HOME", host.home.display().to_string())
            .env("PATH", host.service_path())
            .env("CARGO_HOME", host.home.join("cargo").display().to_string())
            .env("HGL_AI_HOST_FILE", file.display().to_string())
            .bounded_output(1 << 20);
        let out = sys.run(&cmd)?;
        ensure!(
            matches!(out.code, Some(0 | 1)) && !out.stdout_invalid,
            "no report"
        );
        crate::doctor::command_summary(app, &out)
    };
    run().unwrap_or_else(|_| vec![crate::doctor::unavailable(app)])
}

#[cfg(test)]
pub(crate) mod home {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    /// The directories that the bootstrap makes for each role, and the build
    /// user's own toolchain.
    pub const SEAT_DIRS: &str =
        "work logs cache credentials bin logins queue-bridge queue-deploy queue-scheduler";
    pub const BUILD_DIRS: &str =
        "work logs cache credentials bin cargo queue-builder queue-tester toolchain toolchain/bin";

    /// Those of `install prepare --single-user`, and the person's own toolchain.
    pub const SINGLE_DIRS: &str = "single-user work logs cache credentials bin cargo logins cap-shares toolchain toolchain/bin";

    pub struct Home {
        pub dir: OwnedDir,
        pub path: PathBuf,
    }

    pub fn put(path: &Path, text: &str, mode: u32) -> Result<()> {
        fs::write(path, text)?;
        Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
    }

    /// Set a mode with a bit above 0777, and say whether it is there: Seatbelt can drop such
    /// a bit without an error, or refuse it.
    pub fn keeps(path: &Path, mode: u32) -> Result<bool> {
        match fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(false),
            done => done?,
        }
        Ok(path.metadata()?.mode() & 0o7777 == mode)
    }

    impl Home {
        pub fn new(dirs: &str) -> Result<Self> {
            Self::within("mac", dirs)
        }

        /// One in a directory whose name starts with `prefix`.
        pub fn within(prefix: &str, dirs: &str) -> Result<Self> {
            let dir = OwnedDir::new(prefix)?;
            let parent = dir.path().canonicalize()?;
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
            let path = parent.join("role");
            files::directory(&path, true)?;
            for name in dirs.split(' ') {
                files::directory(&path.join(name), true)?;
            }
            if dirs.ends_with("toolchain/bin") {
                for tool in ["cargo", "rustc"] {
                    put(&path.join("toolchain/bin").join(tool), "#!/bin/sh\n", 0o755)?;
                }
            }
            Ok(Self { dir, path })
        }

        pub fn open(&self) -> Result<Host> {
            Host::open_at(self.path.clone(), true)
        }

        /// The bootstrap's `launch-builder` of a build home, and the Git directory that it
        /// names, there as `named`. The directory is still empty.
        pub fn git_tools(&self, named: &str) -> Result<PathBuf> {
            let parent = self.path.parent().context("parent")?;
            let git = parent.join("git-tools");
            fs::create_dir_all(&git)?;
            let launcher = format!(
                "#!/bin/sh -p\nservice_path={}:{named}:{SYSTEM_PATH}\n",
                self.path.join("toolchain/bin").display()
            );
            put(&parent.join("launch-builder"), &launcher, 0o755)?;
            Ok(git)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::home::*;
    use super::*;

    #[test]
    fn a_refused_part_of_a_home_is_named_with_what_is_wrong() -> Result<()> {
        use crate::refusal::tests::{chmod, why};
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let root = File::open(&home.path)?;
        let queue_at = home.path.join("queue-builder");
        chmod(&queue_at, 0o750);
        assert_eq!(
            why(queue(&root, &home.path, "builder")),
            format!(
                "queue-builder of this home: unsafe queue {}: its mode is 0750, not 0700",
                queue_at.display()
            )
        );
        chmod(&queue_at, 0o700);
        let ready = queue_at.join("ready");
        put(&ready, "", 0o620)?;
        assert_eq!(
            why(requested(&root, &home.path, "builder")),
            format!(
                "unsafe request {}: its mode 0620 lets others write it",
                ready.display()
            )
        );
        let tool = home.path.join("toolchain/bin/cargo");
        put(&tool, "", 0o600)?;
        assert_eq!(
            why(toolchain(&host, &["cargo"])),
            format!(
                "unsafe tool {}: its mode 0600 does not let its owner run it",
                tool.display()
            )
        );
        let contract = home.path.join("work/contract");
        put(&contract, "", 0o644)?;
        assert_eq!(
            why(tree(contract.parent().unwrap(), true)),
            format!(
                "unsafe contract file {}: its mode is 0644, not 0600",
                contract.display()
            )
        );
        assert_eq!(
            why(tree(&contract, false)),
            format!(
                "unsafe contract tree {}: it is not a folder",
                contract.display()
            )
        );
        Ok(())
    }

    use crate::sys::Output;
    use hgl_ai_kit::Level;

    #[test]
    fn a_home_has_the_one_role_whose_directories_it_has() -> Result<()> {
        assert_eq!(Home::new(SEAT_DIRS)?.open()?.role, Role::Seat);
        let build = Home::new(BUILD_DIRS)?;
        assert_eq!(build.open()?.role, Role::Build);
        assert_eq!(Home::new(SINGLE_DIRS)?.open()?.role, Role::Single);
        for (role, dirs, other) in [
            ("seat", SEAT_DIRS, "queue-tester"),
            ("build", BUILD_DIRS, "logins"),
            ("build", BUILD_DIRS, "queue-deploy"),
            ("build", BUILD_DIRS, "queue-scheduler"),
        ] {
            let home = Home::new(&format!("{dirs} {other}"))?;
            let e = home.open().err().context(role)?.to_string();
            assert!(e.contains("both the seat and build roles"), "{e}");
        }
        // Each directory of the bootstrap is there and private.
        for name in BUILD_DIRS.split(' ').filter(|n| *n != "toolchain/bin") {
            let home = Home::new(BUILD_DIRS)?;
            let dir = home.path.join(name);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
            assert!(home.open().is_err(), "{name}");
            fs::remove_dir_all(&dir)?;
            assert!(home.open().is_err(), "{name}");
        }
        // A queue holds the bootstrap's request and nothing else.
        let queue = build.path.join("queue-builder");
        put(&queue.join("ready"), "", 0o600)?;
        assert!(waits(&build.open()?, "builder")?);
        assert!(!waits(&build.open()?, "tester")?);
        put(&queue.join("other"), "", 0o600)?;
        assert_eq!(
            crate::refusal::tests::why(build.open()),
            format!("unexpected entry in {}: other", queue.display())
        );
        fs::remove_file(queue.join("other"))?;
        fs::remove_file(queue.join("ready"))?;
        std::os::unix::fs::symlink("/dev/null", queue.join("ready"))?;
        assert!(build.open().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn doctor_reports_each_missing_worker_queue() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        for job in WORKERS {
            fs::remove_dir(home.path.join(format!("queue-{job}")))?;
        }
        let host = Host::to_diagnose(home.path.clone(), true)?;
        assert_eq!(host.role, Role::Build);
        let (rows, _) = crate::doctor::run(&host).await?;
        let queues: Vec<_> = rows
            .iter()
            .filter(|row| row.name.ends_with(" queue"))
            .collect();
        assert_eq!(
            queues
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["builder queue", "tester queue"]
        );
        assert!(queues.iter().all(|row| row.level == Level::Fail));
        Ok(())
    }

    #[test]
    fn a_held_queue_takes_no_request_until_the_exchange_is_over() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let mode = |job: &str| -> Result<u32> {
            let queue = home.path.join(format!("queue-{job}"));
            Ok(queue.metadata()?.mode() & 0o777)
        };
        let take = |job: &str| Hold::take(&host, |app| app == job);
        // What is refused before a write leaves the queue as it was.
        let hold = take("builder")?;
        assert_eq!((mode("builder")?, mode("tester")?), (HELD, 0o700));
        assert!(!waits(&host, "builder")?);
        drop(hold);
        assert_eq!(mode("builder")?, 0o700);

        // One that is cut off later stays held, also for the next that is refused.
        let mut hold = take("builder")?;
        hold.keep();
        drop(hold);
        drop(take("tester")?);
        assert_eq!((mode("builder")?, mode("tester")?), (HELD, 0o700));
        let mut hold = take("tester")?;
        hold.keep();
        hold.release()?;
        assert_eq!((mode("builder")?, mode("tester")?), (0o700, 0o700));

        // Without a hold of each that is wanted nothing may be written, also if what was in
        // the way is gone by then.
        let queue = home.path.join("queue-builder");
        put(&queue.join("ready"), "", 0o600)?;
        let mut hold = Hold::take(&host, |_| true)?;
        fs::remove_file(queue.join("ready"))?;
        let e = hold.complete().unwrap_err().to_string();
        assert!(e.contains("queue-builder held a request"), "{e}");
        drop(hold);
        assert_eq!((mode("builder")?, mode("tester")?), (0o700, 0o700));
        fs::set_permissions(&queue, fs::Permissions::from_mode(0o750))?;
        let mut hold = take("builder")?;
        fs::set_permissions(&queue, fs::Permissions::from_mode(0o700))?;
        assert!(hold.complete().is_err());
        Ok(())
    }

    /// A first stage that was cut off has recorded nothing yet.
    #[tokio::test]
    async fn doctor_names_each_held_queue_before_anything_is_recorded() -> Result<()> {
        for (dirs, jobs) in [
            (SEAT_DIRS, Role::Seat.queues()),
            (BUILD_DIRS, Role::Build.queues()),
        ] {
            let home = Home::new(dirs)?;
            let host = home.open()?;
            assert!(held(&host).is_empty());
            assert!(crate::doctor::run(&host).await.is_err());
            for &job in jobs {
                let mut hold = Hold::take(&host, |app| app == job)?;
                hold.keep();
                drop(hold);
                let (rows, _) = crate::doctor::run(&host).await?;
                let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
                assert_eq!(names, [&format!("{job} queue"), "install settings"]);
                assert!(rows.iter().all(|r| r.level == Level::Fail));
                Hold::take(&host, |_| false)?.release()?;
            }
        }
        Ok(())
    }

    #[test]
    fn home_fixture_parent_is_private_for_managed_checks() -> Result<()> {
        let home = Home::new(SINGLE_DIRS)?;
        let parent = home.path.parent().context("parent")?;
        assert_eq!(parent.metadata()?.mode() & 0o777, 0o700);
        Managed::new(parent, parent.metadata()?.uid()).dir(parent)?;
        Ok(())
    }

    #[test]
    fn a_contract_tree_has_the_digest_that_a_shell_prints() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let root = home.dir.path().join("tree");
        fs::create_dir_all(root.join("a"))?;
        put(&root.join("a/b"), "one\n", 0o644)?;
        put(&root.join("a.c"), "two\n", 0o644)?;
        // find . -type f | LC_ALL=C sort | xargs shasum -a 256 | shasum -a 256
        let sha = "8252ebb8baccc2d91edabed2c1a56034ba4f0d9d6253943af1d0b73a5639aed5";
        assert_eq!(tree_digest(&tree(&root, false)?), sha);

        let host = home.open()?;
        let given = Policy {
            path: root.clone(),
            sha256: sha.into(),
        };
        // A run that was cut off left a part behind.
        files::directory(&home.path.join("contracts"), true)?;
        files::directory(&home.path.join("contracts/.new"), true)?;
        put(&home.path.join("contracts/.new/half"), "", 0o600)?;
        Contracts::check(&host, &given)?.publish(&host)?;
        let mut s = Settings::default();
        s.contracts.insert("builder".into(), sha.into());
        verify_contracts(&host.base, &s)?;
        assert!(!home.path.join("contracts/.new").exists());
        // The same tree again is taken as it is.
        assert!(Contracts::check(&host, &given)?.files.is_none());
        let staged = contracts_at(&host.base, sha);
        assert_eq!(staged.join("a/b").metadata()?.mode() & 0o777, 0o600);
        put(&staged.join("a/b"), "other\n", 0o600)?;
        assert!(verify_contracts(&host.base, &s).is_err());
        assert!(Contracts::check(&host, &given).is_err());
        put(&root.join("a/b"), "other\n", 0o644)?;
        assert!(Contracts::check(&host, &given).is_err());
        std::os::unix::fs::symlink("b", root.join("a/link"))?;
        assert!(tree(&root, false).is_err());
        Ok(())
    }

    /// launchd with these answers for the workers, and the tester's program at that place.
    struct Mac<'a>(BTreeMap<&'a str, Output>, PathBuf);
    impl System for Mac<'_> {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            if cmd.program == "/bin/launchctl" {
                assert_eq!(cmd.args[0], "print");
                let job = cmd.args[1].strip_prefix("system/org.hgl-ai.v3.").unwrap();
                return Ok(self.0[job].clone());
            }
            assert_eq!(Path::new(&cmd.program), self.1);
            assert_eq!(cmd.args, ["test", "health", "--json"]);
            let file = cmd.env.iter().find(|(k, _)| k == "HGL_AI_HOST_FILE");
            assert!(file.unwrap().1.ends_with("/services/tester.toml"));
            Ok(Output::success(
                r#"{"version":"7","checks":[{"level":"ok","name":"root"}]}"#,
            ))
        }
    }

    #[test]
    fn doctor_checks_the_scheduler_job_and_queue_together() -> Result<()> {
        let home = Home::new(SEAT_DIRS)?;
        let host = home.open()?;
        let parent = home.path.parent().unwrap().display();
        let mut s = Settings::bootstrap("one", "seat", "nats://127.0.0.1:0");
        s.program.insert(SCHEDULER.into(), "0".into());
        let level = |state: &str| {
            let job = Output::success(format!(
                "state = {state}\nprogram = {parent}/launch-scheduler\nusername = seat\n"
            ));
            let report = rows(&Mac([(SCHEDULER, job)].into(), PathBuf::new()), &host, &s);
            assert_eq!(report.len(), 1);
            assert_eq!(report[0].name, "scheduler service");
            report[0].level
        };
        assert_eq!(level("not running"), Level::Warn);
        put(&home.path.join("queue-scheduler/ready"), "", 0o600)?;
        assert_eq!(level("not running"), Level::Fail);
        assert_eq!(level("running\npid = 41"), Level::Ok);
        Ok(())
    }

    #[test]
    fn doctor_names_a_refused_queue_and_the_cause_without_what_is_in_it() -> Result<()> {
        use crate::refusal::tests::chmod;
        for (dirs, app) in [
            (BUILD_DIRS, "builder"),
            (BUILD_DIRS, "tester"),
            (SEAT_DIRS, SCHEDULER),
            (SEAT_DIRS, "bridge"),
            (SEAT_DIRS, crate::hub::DEPLOY),
        ] {
            let home = Home::new(dirs)?;
            let queue = home.path.join(format!("queue-{app}"));
            files::directory(&queue, true)?;
            let parent = home.path.parent().context("parent")?;
            let job = Output::success(format!(
                "x = {{\n\tstate = not running\n\tprogram = {}/launch-{app}\n\tusername = me\n}}\n",
                parent.display()
            ));
            let mac = Tries {
                says: vec![job],
                looks: Cell::new(0),
                waited: Cell::new(0),
                ps: &|_| Output::success("0 /sbin/launchd\n"),
                script: ROOTS,
                acl: "",
            };
            let mut s = Settings::bootstrap("one", "me", "nats://127.0.0.1:0");
            s.program.insert(app.into(), "0".into());
            let mut without = Settings::bootstrap("one", "me", "nats://127.0.0.1:0");
            without.program.insert("bridge".into(), "0".into());
            // The fault is there before doctor opens the home.
            let row = || {
                let host = Host::to_diagnose(home.path.clone(), true).unwrap();
                let mut out = rows(&mac, &host, &s);
                if host.role == Role::Seat {
                    out.extend(seat_rows(&mac, &host, &s));
                }
                assert!(refused_queues(&host, Some(&s)).is_empty());
                out.into_iter().find(|r| r.name == format!("{app} service"))
            };
            let refused = |cause: &str| {
                // What changes the home refuses it as before.
                let open = home.open();
                assert!(open.is_err() || !["builder", "tester"].contains(&app));
                drop(open);
                let host = Host::to_diagnose(home.path.clone(), true).unwrap();
                let alone = refused_queues(&host, None);
                assert_eq!(alone.len(), 1, "{app}");
                assert_eq!(alone[0].name, format!("{app} queue"));
                assert_eq!(local(&mac, &host, "me", app).2, Local::Unsure, "{app}");
                if app == SCHEDULER {
                    assert!(rows(&mac, &host, &without).is_empty());
                    assert!(seat_rows(&mac, &host, &without).is_empty());
                    let fallback = refused_queues(&host, Some(&without));
                    assert_eq!(fallback.len(), 1);
                    assert_eq!(fallback[0].name, "scheduler queue");
                    assert_eq!(fallback[0].level, Level::Fail);
                    assert_eq!(fallback[0].detail, alone[0].detail);
                }
                drop(host);
                let row = row().unwrap();
                assert_eq!(row.detail, alone[0].detail);
                assert_eq!(row.level, Level::Fail, "{app}");
                let said = format!("state unsure: queue-{app} is refused: {cause}");
                assert_eq!(row.detail, said);
            };
            chmod(&queue, 0o750);
            refused("unsafe queue: its mode is 0750, not 0700");
            chmod(&queue, 0o700);
            let other = queue.join("s3cret");
            put(&other, "", 0o600)?;
            refused("it has an entry that is no request");
            fs::remove_file(&other)?;
            let ready = queue.join("ready");
            put(&ready, "", 0o620)?;
            refused("unsafe request: its mode 0620 lets others write it");
            fs::remove_file(&ready)?;
            std::os::unix::fs::symlink("s3cret", &ready)?;
            let link = std::io::Error::from(Errno::LOOP);
            refused(&format!("its request ready cannot be opened: {link}"));
            fs::remove_file(&ready)?;
            assert!(row().is_none_or(|row| !row.detail.contains("refused")));
            // Once root has moved the service, its own row says nothing of the queue.
            let moved = units(&home.path)?.join(app);
            fs::create_dir_all(&moved)?;
            chmod(&queue, 0o750);
            let host = Host::to_diagnose(home.path.clone(), true)?;
            let out = refused_queues(&host, Some(&s));
            assert_eq!(out.len(), 1, "{app}");
            assert_eq!(out[0].name, format!("{app} queue"));
            drop(host);
            fs::remove_dir(&moved)?;
            chmod(&queue, 0o700);
            if app == SCHEDULER {
                let host = Host::to_diagnose(home.path.clone(), true)?;
                assert!(refused_queues(&host, Some(&without)).is_empty());
                drop(host);
                fs::remove_dir(&queue)?;
                let host = Host::to_diagnose(home.path.clone(), true)?;
                assert!(refused_queues(&host, Some(&without)).is_empty());
                drop(host);
                assert!(row().unwrap().detail.contains("os error 2"));
            }
            if app == "bridge" {
                fs::remove_dir(&queue)?;
                assert!(home.open().is_err());
                assert!(row().unwrap().detail.contains("os error 2"));
            }
            // No queue of the agent is that of an older home, and no fault.
            if app == crate::hub::DEPLOY {
                fs::remove_dir(&queue)?;
                assert!(row().is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn doctor_says_which_worker_is_dormant_and_asks_one_that_runs() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let parent = home.path.parent().unwrap().display().to_string();
        let said = |job: &str, state: &str| {
            Output::success(format!(
                "system/org.hgl-ai.v3.{job} = {{\n\tactive count = 0\n\tstate = {state}\n\tprogram = {parent}/launch-{job}\n\tusername = _v3b\n\tendpoints = {{\n\t\tstate = other\n\t}}\n}}\n"
            ))
        };
        let mut s = Settings::bootstrap("one", "_v3b", "nats://127.0.0.1:0");
        let mac = |builder: Output, tester: Output| {
            let jobs = [("builder", builder), ("tester", tester)];
            Mac(jobs.into(), host.base.join("services/bin/tester"))
        };
        let look =
            |s: &Settings, builder: Output, tester: Output| rows(&mac(builder, tester), &host, s);
        let dormant = |job: &str| said(job, "not running");
        let running = |job: &str| said(job, "running\n\tpid = 41");
        let levels = |rows: &[Check]| rows.iter().map(|r| r.level).collect::<Vec<_>>();

        let out = look(&s, dormant("builder"), Output::failure(113, ""));
        assert_eq!(levels(&out), [Level::Ok, Level::Fail]);
        assert!(out[1].detail.contains("not registered"), "{out:?}");
        for app in WORKERS {
            s.program.insert(app.into(), "0".into());
        }
        let out = look(&s, dormant("builder"), dormant("tester"));
        assert_eq!(levels(&out), [Level::Warn, Level::Warn]);
        assert!(out[0].detail.starts_with("inactive"), "{out:?}");

        // It runs with a request, and then answers for itself.
        put(&home.path.join("queue-tester/ready"), "", 0o600)?;
        let out = look(&s, dormant("builder"), running("tester"));
        let lines: Vec<_> = out[1..].iter().map(|r| r.name.as_str()).collect();
        assert_eq!(lines, ["tester service", "tester", "tester root"]);
        assert!(!hgl_ai_kit::way::any_fail(&out), "{out:?}");

        // No other state passes for either, and none is taken for stopped.
        let foreign = said("builder", "not running")
            .stdout
            .replace("_v3b", "_v3s");
        for (builder, tester) in [
            (running("builder"), dormant("tester")),
            (Output::success(foreign), Output::failure(113, "")),
            (Output::failure(1, ""), Output::failure(1, "")),
            (Output::success(""), said("builder", "running")),
        ] {
            let out = look(&s, builder.clone(), tester.clone());
            assert_eq!(levels(&out), [Level::Fail, Level::Fail], "{out:?}");
            let mac = mac(builder, tester);
            for app in WORKERS {
                assert_eq!(local(&mac, &host, "_v3b", app).2, Local::Unsure);
            }
        }
        Ok(())
    }

    /// A Mac whose launchd answers with the next of `says` at each look, and with the last one
    /// from then on. It counts the seconds that it was told to wait.
    struct Tries<'a> {
        says: Vec<Output>,
        looks: Cell<usize>,
        waited: Cell<u32>,
        /// What `ps` prints once that many seconds have gone.
        ps: &'a dyn Fn(u32) -> Output,
        /// What `stat` prints of the start script and the directories above it. Those that it
        /// leaves out are root's.
        script: &'a str,
        /// The lines of an access list on one of them.
        acl: &'a str,
    }
    impl System for Tries<'_> {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            match cmd.program.as_str() {
                "/bin/launchctl" => {
                    let look = self.looks.replace(self.looks.get() + 1);
                    Ok(self.says[look.min(self.says.len() - 1)].clone())
                }
                "/bin/sleep" => {
                    assert_eq!(cmd.args, ["1"]);
                    self.waited.set(self.waited.get() + 1);
                    Ok(Output::success(""))
                }
                "/bin/ps" => Ok((self.ps)(self.waited.get())),
                "/usr/bin/stat" => {
                    assert_eq!(cmd.args[..2], ["-f", "%u %Lp %l %HT"]);
                    let paths = above(&cmd.args[2..]);
                    let left = paths.saturating_sub(self.script.lines().count());
                    let rest = "0 755 9 Directory\n".repeat(left);
                    Ok(Output::success(format!("{}{rest}", self.script)))
                }
                "/bin/ls" => {
                    assert_eq!(cmd.args[0], "-lde");
                    let lines = "drwxr-xr-x  9 root  wheel\n".repeat(above(&cmd.args[1..]));
                    Ok(Output::success(format!("{lines}{}", self.acl)))
                }
                other => panic!("{other}"),
            }
        }
    }

    /// How many paths these are: the start script and each directory above it but `/`.
    fn above(paths: &[String]) -> usize {
        let all = Path::new(&paths[0]).ancestors();
        assert!(all.eq(paths.iter().map(Path::new).chain([Path::new("/")])));
        paths.len()
    }

    /// What `stat` prints of a start script that root alone can change.
    const ROOTS: &str = "0 755 1 Regular File\n";

    /// The start script that the bootstrap of this tree installs for `app` of this home.
    fn start_script(home: &Path, app: &str) -> String {
        let (_, rest) = BOOTSTRAP.split_once("\"service_path=$path\" '").unwrap();
        let (body, _) = rest.split_once("'\n}\n").unwrap();
        let uid = unsafe { libc::geteuid() };
        format!(
            "#!/bin/sh -p\nset -efu\numask 077\nexport PATH={SYSTEM_PATH} LC_ALL=C\nuid={uid}\nhome={}\njob={app}\nservice_path=/opt/git/bin:{SYSTEM_PATH}\n{body}\n",
            home.display()
        )
    }

    #[test]
    fn a_start_script_that_refuses_without_a_request_makes_an_exchange_safe() {
        let home = Path::new("/srv/role");
        let script = start_script(home, "bridge");
        assert!(refuses(&script, home, "bridge"));
        // That of another job or home looks for another request.
        assert!(!refuses(&script, home, "deploy"));
        assert!(!refuses(&script, Path::new("/srv/other"), "bridge"));
        // The bootstrap's own text is what is compared, so it has to have the refusal.
        let guard = r#"[ -f "$marker" ] || exit 1"#;
        let start = start_text().unwrap();
        assert!(start.contains(&format!("\n    run:*)\n        {guard}\n")));
        assert!(start.contains("\nqueue=queue-$job\n"));
        assert!(start.contains("\nmarker=$queue/ready\n"));
        for (from, to) in [
            (guard, ""),
            (guard, r#"if false; then [ -f "$marker" ] || exit 1; fi"#),
            ("marker=$queue/ready", "marker=$queue/other"),
            ("queue=queue-$job", "queue=queue-other"),
            ("umask 077", "umask 077; exec program"),
            ("service_path=", "service_path=$(program)"),
        ] {
            let other = script.replacen(from, to, 1);
            assert_ne!(other, script, "{from}");
            assert!(!refuses(&other, home, "bridge"), "{to}");
        }
        assert!(!refuses("", home, "bridge"));
    }

    #[test]
    fn a_job_that_launchd_only_tries_to_start_is_stopped() -> Result<()> {
        for (dirs, app) in [
            (SEAT_DIRS, "bridge"),
            (BUILD_DIRS, "builder"),
            (BUILD_DIRS, "tester"),
        ] {
            let home = Home::new(dirs)?;
            let host = home.open()?;
            let parent = home.path.parent().context("parent")?;
            let script = parent.join(format!("launch-{app}"));
            put(&script, &start_script(&home.path, app), 0o755)?;
            let said = |state: &str| {
                Output::success(format!(
                    "x = {{\n\tstate = {state}\n\tprogram = {}\n\tusername = me\n}}\n",
                    script.display()
                ))
            };
            let tries = || said("spawn scheduled");
            let program = home.path.join("services/bin").join(app);
            let uid = unsafe { libc::geteuid() };
            let line = |uid: u32| format!("0 /sbin/launchd\n{uid} {} serve\n", program.display());
            let others = |_: u32| Output::success(line(uid + 1));
            let acl = Cell::new("");
            let seen = |says: Vec<Output>, ps: &dyn Fn(u32) -> Output, script: &str| {
                let (looks, waited) = (Cell::new(0), Cell::new(0));
                let mac = Tries {
                    says,
                    looks,
                    waited,
                    ps,
                    script,
                    acl: acl.get(),
                };
                let (job, _, state) = local(&mac, &host, "me", app);
                (job, state, mac.waited.get())
            };
            let look = |says: Vec<Output>, ps: &dyn Fn(u32) -> Output| {
                let (_, state, waited) = seen(says, ps, ROOTS);
                (state, waited)
            };

            assert_eq!(look(vec![tries()], &others), (Local::Stopped, 11), "{app}");
            // launchd can let go of it in that time.
            let let_go = vec![tries(), tries(), said("not running")];
            let last = seen(let_go, &others, ROOTS);
            assert_eq!(last, (Job::Dormant, Local::Stopped, 11));
            assert_eq!(seen(vec![tries()], &others, ROOTS).0, Job::Active);
            // A stage holds the queue before it looks.
            let held = Hold::take(&host, |job| job == app)?;
            assert_eq!(look(vec![tries()], &others), (Local::Stopped, 11), "{app}");
            drop(held);

            // The launcher that a stage wrote is the service too. Who only names a file is not.
            let launcher = home.path.join("bin").join(app).display().to_string();
            for (command, state) in [
                (format!("/bin/sh {launcher}"), Local::Unsure),
                (format!("/bin/sh -p {launcher} serve"), Local::Unsure),
                (launcher.clone(), Local::Unsure),
                (format!("vi {launcher}"), Local::Stopped),
                (format!("vi {}", program.display()), Local::Stopped),
                (format!("/bin/sh -c x {launcher}"), Local::Stopped),
                (format!("{}-other", program.display()), Local::Stopped),
            ] {
                let ps = |_| Output::success(format!("{uid} {command}\n"));
                assert_eq!(look(vec![tries()], &ps).0, state, "{command}");
            }

            // A process at the first look, between the two, or at the second.
            for from in [0, 5, 11] {
                let ps = |waited: u32| match waited >= from {
                    true => Output::success(line(uid)),
                    false => others(waited),
                };
                assert_eq!(look(vec![tries()], &ps), (Local::Unsure, from), "{from}");
            }
            // One that came and went.
            let ps = |waited: u32| match waited {
                5 => Output::success(line(uid)),
                _ => others(waited),
            };
            assert_eq!(look(vec![tries()], &ps).0, Local::Unsure);
            let mut garbled = others(0);
            garbled.stdout_invalid = true;
            for none in [Output::failure(1, ""), Output::success(""), garbled] {
                assert_eq!(look(vec![tries()], &|_| none.clone()).0, Local::Unsure);
            }
            for last in [
                said("running\n\tpid = 41"),
                said("spawn scheduled\n\tpid = 41"),
                Output::failure(1, ""),
            ] {
                let says = vec![tries(), tries(), last];
                assert_eq!(look(says, &others), (Local::Unsure, 11));
            }
            let runs = said("running\n\tpid = 41");
            assert_eq!(look(vec![runs], &others), (Local::Unsure, 0));

            // A start that is asked for is none of this, also one that comes in between.
            let ready = home.path.join(format!("queue-{app}/ready"));
            let asks = |waited: u32| {
                if waited == 5 {
                    put(&ready, "", 0o600).unwrap();
                }
                others(waited)
            };
            assert_eq!(look(vec![tries()], &asks), (Local::Unsure, 11));
            assert_eq!(look(vec![tries()], &others), (Local::Running, 0));
            fs::remove_file(&ready)?;

            // Nor is one that comes and goes between two looks, with a process that no look sees.
            let queue = File::open(ready.parent().context("queue")?)?;
            queue.set_modified(std::time::SystemTime::UNIX_EPOCH)?;
            let brief = |waited: u32| {
                if waited == 5 {
                    put(&ready, "", 0o600).unwrap();
                    fs::remove_file(&ready).unwrap();
                }
                others(waited)
            };
            assert_eq!(look(vec![tries()], &brief), (Local::Unsure, 11));

            // Without the script's refusal launchd's next start could run the program.
            for stat in [
                "",
                "501 755 1 Regular File\n",
                "0 775 1 Regular File\n",
                "0 755 2 Regular File\n",
                "0 755 1 Symbolic Link\n",
                "0 755 1 Regular File\n0 775 9 Directory\n",
                "0 755 1 Regular File\n501 755 9 Directory\n",
                // Further up.
                "0 755 1 Regular File\n0 755 9 Directory\n0 757 9 Directory\n",
                "0 755 1 Regular File\n0 755 9 Directory\n0 755 1 Symbolic Link\n",
            ] {
                let out = seen(vec![tries()], &others, stat);
                assert_eq!(out, (Job::Active, Local::Unsure, 0), "{stat}");
            }
            // An access list can let the service's user write what the mode does not.
            acl.set(" 0: user:me allow write\n");
            assert_eq!(look(vec![tries()], &others), (Local::Unsure, 0));
            acl.set("");
            put(&script, "#!/bin/sh\nexec program\n", 0o755)?;
            assert_eq!(look(vec![tries()], &others), (Local::Unsure, 0));
        }
        Ok(())
    }

    #[test]
    fn doctor_and_the_command_name_a_job_that_launchd_only_tries_to_start() -> Result<()> {
        for (dirs, app) in [(SEAT_DIRS, "bridge"), (BUILD_DIRS, "tester")] {
            let home = Home::new(dirs)?;
            let host = home.open()?;
            let parent = home.path.parent().context("parent")?.display();
            for app in ["bridge", "deploy", "builder", "tester"] {
                let script = home.path.with_file_name(format!("launch-{app}"));
                put(&script, &start_script(&home.path, app), 0o755)?;
            }
            let said = |state: &str| {
                Output::success(format!(
                    "x = {{\n\tstate = {state}\n\tprogram = {parent}/launch-{app}\n\tusername = me\n}}\n"
                ))
            };
            let mac = |state: &str| Tries {
                says: vec![said(state)],
                looks: Cell::new(0),
                waited: Cell::new(0),
                ps: &|_| Output::success("0 /sbin/launchd\n"),
                script: ROOTS,
                acl: "",
            };
            // The other job of the home has another program in this answer, so it is unsure.
            let s = Settings::bootstrap("one", "me", "nats://127.0.0.1:0");
            let mut out = rows(&mac("spawn scheduled"), &host, &s);
            if host.role == Role::Seat {
                out.extend(seat_rows(&mac("spawn scheduled"), &host, &s));
            }
            let name = format!("{app} service");
            let row = out.iter().find(|row| row.name == name).context("row")?;
            assert_eq!(row.detail, "stopped; launchd still tries");
            assert_eq!(row.level, Level::Warn);

            let say = |state: &str, app: &str| say_stopped(&mac(state), &host, "me", app);
            say("spawn scheduled", app)?;
            say("not running", app)?;
            let e = say("running\n\tpid = 41", app).unwrap_err().to_string();
            assert!(e.contains("not seen stopped"), "{e}");
            assert!(say("not running", "lander").is_err());
            // Once it is a pair, its old job says nothing of it.
            fs::create_dir_all(units(&home.path)?.join(app))?;
            let e = say("not running", app).unwrap_err().to_string();
            assert!(e.contains("protected directory"), "{e}");
        }
        Ok(())
    }

    #[test]
    fn doctor_reads_the_slots_of_what_deploy_rolls_here() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let units = units(&home.path)?;
        let s = Settings::bootstrap("one", "_v3b", "nats://127.0.0.1:0");
        for app in WORKERS {
            fs::create_dir_all(units.join(app))?;
        }
        let boot = at_boot("tester-a.pair");
        let said = |job: &str, file: &Path, state: &str| {
            Output::success(format!(
                "system/org.hgl-ai.v3.{job} = {{\n\tpath = {}\n\tstate = {state}\n\tprogram = {}\n\tusername = _v3b\n\tendpoints = {{\n\t\tpid = 77\n\t}}\n}}\n",
                file.display(),
                units.join("tester/bin/tester").display()
            ))
        };
        let runs = |slot: &str| said(&format!("tester-{slot}"), &boot, "running\n\tpid = 41");
        let is = |slot: &str, state: &str| {
            let file = units.join(format!("tester/{slot}.plist"));
            said(&format!("tester-{slot}"), &file, state)
        };
        let gone = || Output::failure(113, "");
        // The bootstrap's own jobs are not asked for: `Mac` knows none.
        let look = |a: Output, b: Output| {
            let jobs = [
                ("builder-a", gone()),
                ("builder-b", gone()),
                ("tester-a", a),
                ("tester-b", b),
            ];
            rows(
                &Mac(jobs.into(), units.join("tester/bin/tester")),
                &host,
                &s,
            )
        };
        // An endpoint's process is none of the job, and a start that is due is no process.
        for idle in ["not running", "spawn scheduled", "running\n\tpid = 0"] {
            for (a, b, detail) in [
                (
                    runs("a"),
                    is("b", idle),
                    "slot a of its pair, but launchd has slot b",
                ),
                (
                    is("a", idle),
                    runs("b"),
                    "slot b of its pair, but launchd has slot a",
                ),
            ] {
                let out = look(a, b);
                assert_eq!(out[1].level, Level::Warn, "{idle}: {out:?}");
                assert!(out[1].detail.contains(detail), "{idle}: {out:?}");
                assert!(out[1].detail.contains("no roll can start"), "{out:?}");
                assert_eq!(out.last().unwrap().name, "tester root");
            }
            for (a, b) in [(is("a", idle), gone()), (gone(), is("b", idle))] {
                let out = look(a, b);
                assert_eq!(out.len(), 2, "{idle}: {out:?}");
                assert_eq!(out[1].level, Level::Fail, "{idle}: {out:?}");
            }
        }
        for (a, b, level, detail) in [
            (runs("a"), gone(), Level::Ok, "slot a"),
            (gone(), runs("b"), Level::Ok, "slot b"),
            (is("a", "running\n\tpid = 41"), gone(), Level::Ok, "slot a"),
            (runs("a"), runs("b"), Level::Warn, "cut off"),
        ] {
            let out = look(a, b);
            assert!(out[0].detail.contains("neither slot"), "{out:?}");
            assert_eq!(out[0].level, Level::Fail);
            assert_eq!(out[1].level, level, "{out:?}");
            assert!(out[1].detail.contains(detail), "{out:?}");
            // The program that runs answers for itself.
            assert_eq!(out.last().unwrap().name, "tester root");
        }
        fs::write(units.join("tester/profile"), "binary /x\nhands_over yes\n")?;
        let out = look(runs("a"), runs("b"));
        assert_eq!(out[1].level, Level::Ok, "{out:?}");

        // Another definition, program or login under the slot's label. The other slot stays
        // named.
        let other = |from: &str, to: &str| Output::success(runs("a").stdout.replace(from, to));
        let foreign = [
            other(boot.to_str().unwrap(), at_boot("other").to_str().unwrap()),
            // The definition of the other slot.
            said(
                "tester-a",
                &units.join("tester/b.plist"),
                "running\n\tpid = 41",
            ),
            other("/bin/tester", "/bin/other"),
            other("_v3b", "_v3s"),
            Output::failure(1, ""),
        ];
        for a in foreign {
            let out = look(a.clone(), runs("b"));
            assert_eq!(out.len(), 2, "{out:?}");
            assert_eq!(out[1].level, Level::Fail, "{out:?}");
            assert!(
                out[1].detail.contains("slot b runs, but of slot a"),
                "{out:?}"
            );
            let out = look(a, gone());
            assert_eq!((out.len(), out[1].level), (2, Level::Fail), "{out:?}");
            assert!(!out[1].detail.contains("runs"), "{out:?}");
        }
        let out = look(runs("a"), Output::failure(1, ""));
        assert!(
            out[1].detail.contains("slot a runs, but of slot b"),
            "{out:?}"
        );
        let out = look(gone(), gone());
        assert_eq!((out.len(), out[1].level), (2, Level::Fail), "{out:?}");
        Ok(())
    }

    #[test]
    fn doctor_shows_the_bridge_and_the_agent_once_root_has_moved_them() -> Result<()> {
        let home = Home::new(SEAT_DIRS)?;
        let host = home.open()?;
        let units = units(&home.path)?;
        let s = Settings::bootstrap("one", "_v3s", "nats://127.0.0.1:0");
        let gone = || Output::failure(113, "");
        let jobs = [("bridge", gone()), ("deploy", gone())];
        let none = Mac(jobs.into(), PathBuf::new());
        assert!(seat_rows(&none, &host, &s).is_empty());
        for app in ["bridge", "deploy"] {
            fs::create_dir_all(units.join(app))?;
        }
        let said = |file: &str, program: &str, state: &str| {
            let (file, program) = (at_boot(file), units.join(program));
            Output::success(format!(
                "x = {{\n\tpath = {}\n\tstate = {state}\n\tprogram = {}\n\tusername = _v3s\n}}\n",
                file.display(),
                program.display()
            ))
        };
        let bridge = said("bridge-a.pair", "bridge/bin/bridge", "running\n\tpid = 41");
        let agent = |state: &str| said("deploy-agent", "deploy/hgl-ai-deploy", state);
        let look = |agent: Output| {
            let gone = Output::failure(113, "");
            let jobs = [
                ("bridge-a", bridge.clone()),
                ("bridge-b", gone),
                ("deploy-agent", agent),
            ];
            seat_rows(&Mac(jobs.into(), PathBuf::new()), &host, &s)
        };
        let out = look(agent("running\n\tpid = 42"));
        let names: Vec<_> = out.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["bridge service", "deploy agent service"]);
        assert!(out.iter().all(|r| r.level == Level::Ok), "{out:?}");
        for agent in [
            agent("not running"),
            agent("spawn scheduled"),
            said("other", "deploy/hgl-ai-deploy", "running\n\tpid = 42"),
            Output::failure(113, ""),
            Output::failure(1, ""),
        ] {
            assert_eq!(look(agent)[1].level, Level::Fail);
        }
        Ok(())
    }

    #[test]
    fn tester_memory_scratch_validates_settings_and_computes_sectors() -> Result<()> {
        let parse = |text: &str| -> Result<String> {
            let table: toml::Table = toml::from_str(text)?;
            scratch_disk(&table)
        };
        for empty in [
            "",
            "scratch_memory_gib = 32",
            "scratch = '/srv/scratch'",
            "scratch = '/srv/scratch'\nscratch_memory_gib = 0",
            "scratch = '/Volumes/hgl-scratch'\nscratch_memory_gib = 0",
        ] {
            assert_eq!(parse(empty)?, "", "{empty}");
        }
        let script = parse("scratch = '/Volumes/hgl-scratch'\nscratch_memory_gib = 32")?;
        for part in [
            "scratch=/Volumes/hgl-scratch",
            "ram://67108864",
            "diskutil erasevolume APFS hgl-scratch \"$dev\"",
            "chmod 700 \"$scratch\"",
            ") || :\n",
        ] {
            assert!(script.contains(part), "{part}\n{script}");
        }
        assert!(!script.contains("<<"), "{script}");
        let one = parse("scratch = '/Volumes/HGL_Scratch.1'\nscratch_memory_gib = 1")?;
        assert!(one.contains("ram://2097152"), "{one}");
        assert!(one.contains("APFS HGL_Scratch.1"), "{one}");
        let spaced = parse("scratch = '/Volumes/Build Scratch'\nscratch_memory_gib = 16")?;
        assert!(spaced.contains("ram://33554432"), "{spaced}");
        assert!(
            spaced.contains("scratch='/Volumes/Build Scratch'"),
            "{spaced}"
        );
        assert!(
            spaced.contains("diskutil erasevolume APFS 'Build Scratch' \"$dev\""),
            "{spaced}"
        );
        for (bad, why) in [
            ("scratch = 123", "absolute path"),
            ("scratch = ''", "absolute path"),
            ("scratch = 'Volumes/hgl-scratch'", "absolute path"),
            ("scratch_memory_gib = -1", "non-negative integer"),
            ("scratch_memory_gib = '32'", "non-negative integer"),
            ("scratch_memory_gib = 4294967296", "non-negative integer"),
        ] {
            let err = parse(bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
        // Unsupported layouts warn at launch rather than failing staging.
        for unsupported in [
            "/srv/scratch",
            "/Volumes/",
            "/Volumes/build/scratch",
            "/Volumes/hgl-scratch/",
            "/Volumes/.hidden",
            "/Volumes/-flag",
            "/Volumes/bad;cmd",
        ] {
            let text = format!("scratch = '{unsupported}'\nscratch_memory_gib = 16");
            let script = parse(&text)?;
            assert!(
                script.contains("automatic memory disk requires /Volumes/<name>"),
                "{unsupported}: {script}"
            );
            assert!(!script.contains("hdiutil"), "{unsupported}: {script}");
        }
        Ok(())
    }

    #[test]
    fn shares_dir_is_beside_dedicated_mac_homes_inside_single_user_and_absent_on_linux() {
        let dedicated = Path::new("/Library/hgl-v3/build");
        let seat = Path::new("/Library/hgl-v3/deploy");
        let single = Path::new("/srv/single/.hgl-v3-single-user");
        let linux = Path::new("/var/lib/hgl-v3");
        assert_eq!(shares_dir(linux, Role::Hub).unwrap(), None);
        assert_eq!(
            shares_dir(dedicated, Role::Build).unwrap(),
            Some(PathBuf::from("/Library/hgl-v3/cap-shares"))
        );
        assert_eq!(
            shares_dir(seat, Role::Seat).unwrap(),
            Some(PathBuf::from("/Library/hgl-v3/cap-shares"))
        );
        assert_eq!(
            shares_dir(single, Role::Single).unwrap(),
            Some(single.join("cap-shares"))
        );
    }

    #[test]
    fn doctor_checks_the_dedicated_mac_cap_shares_directory() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let path = shares_dir(&host.home, host.role)?.context("shares_dir")?;

        // Missing is a warning until root runs the Mac bootstrap or mac-pairs.
        let row = shares_row(&host);
        assert_eq!(row.name, "cap shares");
        assert_eq!(row.level, Level::Warn);

        // Symlink or file is refused.
        std::os::unix::fs::symlink(&home.path, &path)?;
        assert_eq!(shares_row(&host).level, Level::Fail);
        fs::remove_file(&path)?;

        // Sticky 1770 and 1777 pass; wrong group on 1770 and non-sticky 0770 fail.
        fs::create_dir(&path)?;
        let dir_gid = path.metadata()?.gid();
        let other_gid = dir_gid.wrapping_add(1);
        for mode in [0o1770, 0o1777] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            let row = shares_row_for(&host, dir_gid);
            assert_eq!(row.level, Level::Ok, "{mode:04o}: {row:?}");
        }
        // Mode 1777 accepts any group, while 1770 requires the caller's GID.
        assert_eq!(shares_row_for(&host, other_gid).level, Level::Ok);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o1770))?;
        let row = shares_row_for(&host, other_gid);
        assert_eq!(row.level, Level::Fail);
        assert!(row.detail.contains("its group is GID"), "{}", row.detail);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o770))?;
        let row = shares_row_for(&host, dir_gid);
        assert_eq!(row.level, Level::Fail);
        assert!(row.detail.contains("not 1770 or 1777"), "{}", row.detail);

        // Single-user Mac checks cap-shares in single_user::Login::layout (0700), not here.
        let single = Home::new(SINGLE_DIRS)?;
        let single_host = single.open()?;
        assert_eq!(single_host.role, Role::Single);
        let row = shares_row(&single_host);
        assert_eq!(row.level, Level::Ok);
        assert_eq!(row.detail, "not used on this role");
        Ok(())
    }
}

crate::integration_items!("src_client_mac.rs");
