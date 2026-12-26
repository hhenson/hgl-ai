//! The two homes of a Mac, as `packaging/v3-macos/bootstrap.sh` prepares them
//! (#2663). The seat role runs the bridge. The build role runs the builder and
//! the tester, and has no logins and no bridge (#2775). A home is adopted as it
//! is: nothing here makes an account or a directory of the bootstrap, asks for
//! a job or starts one.
use super::*;
use crate::{components::Local, requests::WORKERS};
use hgl_ai_kit::Check;
use rustix::{
    fs::{Dir, statat},
    io::Errno,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    /// The Linux host of the hub.
    Hub,
    Seat,
    Build,
    /// The one stack of a person's own Mac (`single_user`).
    Single,
}

const SEAT: [&str; 3] = ["logins", "queue-bridge", "queue-deploy"];
const BUILD: [&str; 2] = ["queue-builder", "queue-tester"];
/// The rest of what the bootstrap makes in a build home.
const PRIVATE: [&str; 6] = ["work", "logs", "cache", "credentials", "cargo", "toolchain"];
/// What a build home may hold besides the workers.
const TOOLS: [&str; 5] = ["cap", "tree", "checks", "cli", "install"];

fn private(root: &File, name: &str) -> Result<File> {
    files::child_dir(root, name, false).with_context(|| format!("{name} of this home"))
}

/// Which role the home at `root` has. The other role's directories refuse it.
pub(super) fn adopt(root: &File) -> Result<Role> {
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
            private(root, name)?;
        }
        return Ok(Role::Single);
    }
    match (any(&SEAT)?, any(&BUILD)?) {
        (true, true) => anyhow::bail!("this home has directories of both the seat and build roles"),
        (false, true) => {
            for name in PRIVATE {
                private(root, name)?;
            }
            for job in WORKERS {
                requested(root, job)?;
            }
            Ok(Role::Build)
        }
        _ => {
            files::child_dir(root, "logins", false)?;
            files::child_dir(root, "queue-bridge", false)?;
            Ok(Role::Seat)
        }
    }
}

/// Whether the queue of `job` holds the request that lets launchd start it.
fn requested(root: &File, job: &str) -> Result<bool> {
    let name = format!("queue-{job}");
    let queue = private(root, &name)?;
    let mut found = false;
    for entry in Dir::read_from(&queue)? {
        let entry = entry?;
        match entry.file_name().to_bytes() {
            b"." | b".." => continue,
            b"ready" => {}
            _ => anyhow::bail!("unexpected entry in {name}"),
        }
        let m = File::from(openat(
            &queue,
            "ready",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
        .metadata()?;
        ensure!(
            m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
            "unsafe request in {name}"
        );
        found = true;
    }
    Ok(found)
}

impl Role {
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
                    !service || unit == "bridge" || unit == crate::hub::DEPLOY,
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
                !service || single_user::SERVICES.contains(&unit) && per_host,
                "{unit} does not run on a single-user Mac, which has the bridge, the builder and the tester of its own host"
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
                    && s.worker.is_none()
                    && !shared,
            "landing, the workers' login, skills, manifests, limits, load and shared places do not belong in the home of the build role"
        );
        let mut units = s.program.keys().filter_map(|role| role.split('.').next());
        ensure!(
            s.contracts.is_none() || units.any(|unit| WORKERS.contains(&unit)),
            "give [contracts] together with the builder or the tester"
        );
        Ok(())
    }
}

/// The offline Rust that the build user staged for the bootstrap.
pub(super) fn toolchain(host: &Host) -> Result<()> {
    let bin = host.home.join("toolchain/bin");
    host.managed.dir(&bin)?;
    for dir in [bin.parent().unwrap(), &bin] {
        files::directory(dir, false)?;
    }
    for tool in ["cargo", "rustc"] {
        let m = bin.join(tool).symlink_metadata();
        let m = m.with_context(|| format!("no {tool} in toolchain/bin"))?;
        ensure!(
            m.is_file()
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o100 != 0
                && m.mode() & 0o022 == 0,
            "unsafe {tool} in toolchain/bin"
        );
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

/// The path of the bridge and its roles on a person's own Mac, which `Bundle::role` writes
/// too. cap grants a seat the toolchain and `.cargo/bin`, and not the workers' `cargo/bin`.
pub(super) fn single_path(home: &Path) -> String {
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
fn scratch_plan(settings: &toml::Table) -> Result<ScratchPlan<'_>> {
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
fn tree(root: &Path, installed: bool) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        ensure!(dir.symlink_metadata()?.is_dir(), "unsafe contract tree");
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
                .open(&path)?;
            let m = file.metadata()?;
            ensure!(
                m.is_file()
                    && (!installed
                        || m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o777 == 0o600),
                "unsafe contract file"
            );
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
fn tree_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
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
    let mut rows = text.lines().filter_map(|l| l.trim().split_once(" = "));
    rows.find(|(k, _)| *k == key).map(|(_, v)| v.trim())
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
    let cmd = Cmd::new("/bin/launchctl")
        .args(["print", &format!("system/org.hgl-ai.v3.{name}")])
        .bounded_output(1 << 20);
    match sys.run(&cmd) {
        Ok(o) if o.ok() && !o.stdout_invalid => {
            printed(&o.stdout, &parent.join(format!("launch-{name}")), user)
        }
        Ok(o) if matches!(o.code, Some(3 | 113 | 125)) => Job::Unregistered,
        _ => Job::Unknown,
    }
}

/// Whether launchd will start `app` as soon as its program is there.
pub(super) fn waits(host: &Host, app: &str) -> Result<bool> {
    requested(&host.managed.dir(&host.base)?, app)
}

/// Where root keeps what deploy rolls on this Mac, beside the homes (`install mac-pairs`).
pub(crate) fn units(home: &Path) -> Result<PathBuf> {
    Ok(home
        .parent()
        .context("no parent of this home")?
        .join("units"))
}

/// Whether root's step has moved `app` there.
pub(super) fn handed_over(host: &Host, app: &str) -> Result<bool> {
    match units(&host.home)?.join(app).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Whether `app` runs on this Mac. A job that runs on after its request was
/// removed is not stopped, nor is one whose request is still there.
fn local(sys: &dyn System, host: &Host, user: &str, app: &str) -> (Job, Option<bool>, Local) {
    let job = job(sys, host, user, app);
    let asked = waits(host, app).ok();
    let state = match (job, asked) {
        (Job::Active, Some(true)) => Local::Running,
        (Job::Dormant | Job::Unregistered, Some(false)) => Local::Stopped,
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

/// Doctor's rows of the build role's services. The hub's own checks need the operator's
/// key, which stays on the hub.
pub(crate) fn rows(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    let mut out = vec![];
    for app in WORKERS {
        let (job, asked, state) = local(sys, host, &s.user, app);
        let name = format!("{app} service");
        let staged = s.program.contains_key(app);
        out.push(match (state, staged) {
            (Local::Stopped, _) if job == Job::Unregistered => Check::fail(
                name,
                "inactive, its launchd job is not registered",
                "finish the Mac bootstrap, see packaging/v3-macos",
            ),
            (Local::Stopped, false) => Check::ok(name, "inactive, no program staged"),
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
                    (_, None) => "its queue cannot be read",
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
        if state == Local::Running && staged {
            out.extend(health(sys, host, app));
        }
    }
    out
}

/// The worker's report on its own settings, asked of its program and not of
/// the hub.
pub(super) fn health(sys: &dyn System, host: &Host, app: &str) -> Vec<Check> {
    let group = if app == "tester" { "test" } else { app };
    let run = || -> Result<Vec<Check>> {
        let exe = host.base.join("services/bin").join(app);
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
pub(super) mod home {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    /// The directories that the bootstrap makes for each role, and the build
    /// user's own toolchain.
    pub const SEAT_DIRS: &str = "work logs cache credentials bin logins queue-bridge queue-deploy";
    pub const BUILD_DIRS: &str =
        "work logs cache credentials bin cargo queue-builder queue-tester toolchain toolchain/bin";

    /// Those of `install prepare --single-user`, and the person's own toolchain.
    pub const SINGLE_DIRS: &str =
        "single-user work logs cache credentials bin cargo logins toolchain toolchain/bin";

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
            let dir = OwnedDir::new("mac")?;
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
    }
}

#[cfg(test)]
mod tests {
    use super::home::*;
    use super::*;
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
        assert!(build.open().is_err());
        fs::remove_file(queue.join("other"))?;
        fs::remove_file(queue.join("ready"))?;
        std::os::unix::fs::symlink("/dev/null", queue.join("ready"))?;
        assert!(build.open().is_err());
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

    /// launchd with these answers for the workers, and their programs.
    struct Mac<'a>(BTreeMap<&'a str, Output>);
    impl System for Mac<'_> {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            if cmd.program == "/bin/launchctl" {
                assert_eq!(cmd.args[0], "print");
                let job = cmd.args[1].strip_prefix("system/org.hgl-ai.v3.").unwrap();
                return Ok(self.0[job].clone());
            }
            let app = Path::new(&cmd.program).file_name().unwrap();
            assert_eq!(app, "tester");
            assert_eq!(cmd.args, ["test", "health", "--json"]);
            let file = cmd.env.iter().find(|(k, _)| k == "HGL_AI_HOST_FILE");
            assert!(file.unwrap().1.ends_with("/services/tester.toml"));
            Ok(Output::success(
                r#"{"version":"7","checks":[{"level":"ok","name":"root"}]}"#,
            ))
        }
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
        let look = |s: &Settings, builder: Output, tester: Output| {
            rows(
                &Mac([("builder", builder), ("tester", tester)].into()),
                &host,
                s,
            )
        };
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
            let mac = Mac([("builder", builder), ("tester", tester)].into());
            for app in WORKERS {
                assert_eq!(local(&mac, &host, "_v3b", app).2, Local::Unsure);
            }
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
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::home::*;
    use super::*;
    use crate::client::launch::{INTERRUPT, fixtures::Run};
    use crate::sys::Output;
    use hgl_ai_kit::testing::layout::Layout;
    use std::process::Command;

    const BUILDER: &str = r#"#!/bin/sh
set -eu
[ "$*" = "builder serve" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/services/builder.toml" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
checks change
"#;
    const TESTER: &str = r#"#!/bin/sh
set -eu
[ "$*" = "test serve" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/services/tester.toml" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
"#;
    // What a launcher's program finds, for the test to compare.
    const FOUND: &str =
        "echo \"$(command -v git) $(command -v cargo) $(command -v rustc) $CARGO_HOME\"\n";
    const CAP: &str = r#"#!/bin/sh
set -eu
if [ "$*" = "cap 2G -- true" ]; then exit 0; fi
[ "$5" = --profile ] && [ "$7" = --writable ] && [ -d "$8" ] && [ "$9" = -- ]
shift 13
[ -f "$1" ] && [ -f "$2" ]
echo confined
"#;

    struct Fixture {
        home: Home,
        contracts: PathBuf,
    }

    impl Fixture {
        fn new(dirs: &str) -> Result<Self> {
            let home = Home::new(dirs)?;
            for role in [
                "builder.one",
                "tester.one",
                "builder",
                "tester",
                "bridge.one",
            ] {
                let key = Credential::generate(role)?.render();
                put(
                    &home.path.join(format!("credentials/{role}.cred")),
                    &key,
                    0o600,
                )?;
            }
            let contracts = home.dir.path().canonicalize()?.join("contracts");
            fs::create_dir_all(contracts.join("common"))?;
            put(&contracts.join("common/a.json"), "{}\n", 0o644)?;
            Ok(Self { home, contracts })
        }

        fn table(&self, role: &str, code: &str, more: &str) -> Result<String> {
            let unit = match role.split('.').next().unwrap() {
                "deploy-agent" => "deploy",
                unit => unit,
            };
            let at = |name: String| self.home.dir.path().join(name);
            let (sha, manifest) = (digest(code.as_bytes()), at(format!("{unit}.toml")));
            let path = at(format!("{unit}-{}", &sha[..12]));
            put(&path, code, 0o600)?;
            let commands = match unit {
                "cap" | "tree" | "checks" => format!("commands=['{unit}']\n"),
                "builder" if role == unit => "commands=['build']\n".into(),
                "tester" if role == unit => "commands=['test']\n".into(),
                _ => String::new(),
            };
            let platforms = "platforms=['linux-x86_64','linux-arm64','macos-arm64']";
            put(
                &manifest,
                &format!("name='{unit}'\njob='x'\n{platforms}\n{commands}"),
                0o600,
            )?;
            Ok(format!(
                "[program.'{role}']\npath='{}'\nsha256='{sha}'\nmanifest='{}'\n{more}",
                path.display(),
                manifest.display()
            ))
        }

        fn tools(&self) -> Result<String> {
            let tree = "#!/bin/sh\n[ \"$*\" = 'tree list --json' ]\n";
            Ok(self.table("cap", CAP, "")?
                + &self.table("tree", tree, "")?
                + &self.table("checks", "#!/bin/sh\n[ \"$*\" = change ]\n", "")?)
        }

        fn workers(&self, end: &str, replace: &str) -> Result<String> {
            let builder = format!("{replace}[program.'builder.one'.settings]\ntoolchain='rust'\n");
            let tester = format!("includes=['hgl-ai#3193']\n{replace}");
            Ok(
                self.table("builder.one", &format!("{BUILDER}{end}"), &builder)?
                    + &self.table("tester.one", &format!("{TESTER}{end}"), &tester)?
                    + &self.shared()?,
            )
        }

        fn shared(&self) -> Result<String> {
            Ok(format!(
                "[tree]\nclone_url='https://example.invalid/{{repo}}'\n[contracts]\npath='{}'\nsha256='{}'\n",
                self.contracts.display(),
                tree_digest(&tree(&self.contracts, false)?)
            ))
        }

        fn stage(&self, layout: &Layout, tables: &str, stopped: bool) -> Result<()> {
            self.stage_by(layout, tables, |_, _| stopped)
        }

        fn stage_by(
            &self,
            layout: &Layout,
            tables: &str,
            stopped: impl Fn(&Host, &str) -> bool,
        ) -> Result<()> {
            let s = toml::from_str(&format!(
                "host='one'\nmachine='{}'\nuser='{}'\nendpoint='nats://127.0.0.1:0'\n{tables}",
                identity("uname", "-n")?,
                identity("id", "-un")?
            ))?;
            self.home.open()?.stage_on(layout, s, stopped)
        }

        fn refused(&self, layout: &Layout, tables: &str, why: &str) -> Result<()> {
            let e = self.stage(layout, tables, true).err();
            let e = format!("{:#}", e.with_context(|| format!("not refused: {why}"))?);
            assert!(e.contains(why), "{why}: {e}");
            Ok(())
        }

        /// Each file of the home, with its content and inode.
        fn state(&self) -> Result<BTreeMap<PathBuf, (u64, Vec<u8>)>> {
            let (mut out, mut dirs) = (BTreeMap::new(), vec![self.home.path.clone()]);
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir)? {
                    let path = entry?.path();
                    let m = path.symlink_metadata()?;
                    if m.is_dir() {
                        dirs.push(path);
                    } else {
                        out.insert(path.clone(), (m.ino(), fs::read(path)?));
                    }
                }
            }
            Ok(out)
        }

        fn launch(&self, app: &str, path: &str) -> Result<String> {
            let mut cmd = Command::new(self.home.path.join("bin").join(app));
            let out = self.home.dir.path().join("out");
            cmd.env_clear()
                .env("HOME", &self.home.path)
                .env("PATH", path)
                .stdout(File::create(&out)?);
            ensure!(cmd.run()?.success(), "{app} failed");
            ensure!(!cmd.arg("extra").run()?.success(), "{app} took a word");
            Ok(fs::read_to_string(out)?)
        }
    }

    #[test]
    fn both_workers_are_staged_in_the_bootstrap_home_and_find_their_tools() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        let all = f.tools()? + &f.workers(FOUND, "")?;
        f.refused(&crate::hub::workers(false)?, &all, "hgl-ai#2680")?;
        assert!(!home.join("host.toml").exists() && !home.join("services").exists());
        f.stage(&layout, &all, false)?;
        let first = f.state()?;
        f.stage(&layout, &all, false)?;
        assert_eq!(f.state()?, first);

        // Nothing of a seat, no request, and no secret in what a step may read.
        for name in ["logins", "queue-bridge", "queue-deploy", "bridge"] {
            assert!(!home.join(name).exists(), "{name}");
        }
        for app in WORKERS {
            assert_eq!(fs::read_dir(home.join(format!("queue-{app}")))?.count(), 0);
        }
        let text = fs::read_to_string(home.join("host.toml"))?;
        assert!(
            !text.contains("[bridge") && !text.contains(".cred") && !text.contains("hub_store"),
            "{text}"
        );
        for (app, root) in [("builder", "build"), ("tester", "test")] {
            let file = fs::read_to_string(home.join(format!("services/{app}.toml")))?;
            let cfg: toml::Table = toml::from_str(&file)?;
            let at = |table: &str, key: &str| PathBuf::from(cfg[table][key].as_str().unwrap());
            let key = format!("credentials/{app}.one.cred");
            assert_eq!(at("hub", "credential"), home.join(key));
            assert_eq!(at(app, "root"), home.join(root));
            assert_eq!(home.join(root).metadata()?.mode() & 0o777, 0o700);
            assert!(at(app, "contracts").join("common/a.json").is_file());
            assert_eq!(at("tree", "work_root"), home.join("work"));
        }

        // The bootstrap's launchd job gives this path.
        let git = f.home.dir.path().canonicalize()?.join("git-tools");
        let v2 = f.home.dir.path().canonicalize()?.join("v2");
        for (dir, tool) in [(&git, "git"), (&v2, "git"), (&v2, "cargo")] {
            fs::create_dir_all(dir)?;
            put(&dir.join(tool), "#!/bin/sh\nexit 1\n", 0o755)?;
        }
        let own = home.join("toolchain/bin");
        let [own, git, v2] = [&own, &git, &v2].map(|p| p.display().to_string());
        let tools = format!("{own}/cargo {own}/rustc {}/cargo\n", home.display());
        for app in WORKERS {
            let found = f.launch(app, &format!("{own}:{git}:{SYSTEM_PATH}"))?;
            assert_eq!(found, format!("{git}/git {tools}"));
            // A caller's own path brings in neither its Git nor its Cargo.
            let found = f.launch(app, &format!("{v2}:{SYSTEM_PATH}"))?;
            assert!(found.ends_with(&tools) && !found.contains(&v2), "{found}");
        }

        // Doctor's runner does not retry a program that a sibling test's fork
        // still holds open for writing (hgl-ai#3306). Once it ran, none does.
        let mut cap = Command::new(home.join("bin/cap"));
        assert!(cap.args(["cap", "2G", "--", "true"]).run()?.success());
        let host = f.home.open()?;
        let checks = crate::isolation::worker_checks(&host, &host.settings()?);
        assert_eq!(checks.len(), 2);
        assert!(!hgl_ai_kit::way::any_fail(&checks), "{checks:?}");
        drop(host);
        // Only the credential of this host counts.
        fs::rename(home.join("credentials/builder.one.cred"), home.join("kept"))?;
        let host = f.home.open()?;
        let checks = crate::isolation::worker_checks(&host, &host.settings()?);
        assert!(hgl_ai_kit::way::any_fail(&checks), "{checks:?}");
        drop(host);
        fs::rename(home.join("kept"), home.join("credentials/builder.one.cred"))?;

        let tree = home
            .join("contracts")
            .join(tree_digest(&tree(&f.contracts, false)?));
        for path in [
            home.join("bin/builder"),
            home.join("services/bin/tester"),
            home.join("services/tester.toml"),
            tree.join("common/a.json"),
        ] {
            let (text, mode) = (fs::read_to_string(&path)?, path.metadata()?.mode());
            put(&path, "changed\n", mode)?;
            assert!(f.home.open().is_err(), "{path:?}");
            put(&path, &text, mode)?;
            f.home.open()?;
        }
        fs::remove_file(home.join("toolchain/bin/cargo"))?;
        f.refused(&layout, &all, "no cargo in toolchain/bin")
    }

    #[test]
    fn a_missing_tool_is_a_warning_of_the_stage_and_its_list_is_a_setting() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let stage = |tables: &str| -> Result<String> {
            crate::MESSAGES.set(Some(vec![]));
            let done = f.stage(&layout, tables, true);
            let said = crate::MESSAGES.take().unwrap_or_default().join("\n");
            done.map(|()| said)
        };
        let own = "[build_home]\ntools=['cargo','hgl-absent']\n";
        let said = stage(&(f.tools()? + own))?;
        assert!(
            said.contains("WARNING: build tools: no hgl-absent on the workers' PATH"),
            "{said}"
        );
        // A bad value is refused and leaves the last one, which a later stage keeps.
        let state = f.state()?;
        f.refused(&layout, "[build_home]\ntools=[]\n", "build_home.tools")?;
        f.refused(&layout, "[build_home]\n", "no reviewed programs")?;
        assert_eq!(f.state()?, state);
        assert!(stage(&f.tools()?)?.contains("hgl-absent"));
        // It can be staged alone.
        let said = stage("[build_home]\ntools=['cargo']\n")?;
        assert!(!said.contains("WARNING"), "{said}");
        Ok(())
    }

    #[test]
    fn a_seat_stages_the_build_and_test_commands_without_worker_services() -> Result<()> {
        let seat = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let code = "#!/bin/sh\nexit 0\n";
        let tables = seat.table("builder", code, "")? + &seat.table("tester", code, "")?;
        seat.stage(&layout, &tables, false)?;

        let host = seat.home.open()?;
        let settings = host.settings()?;
        let groups = settings.command_groups(&host)?;
        for (group, unit) in [("build", "builder"), ("test", "tester")] {
            assert_eq!(groups.get(group).map(String::as_str), Some(unit));
            assert!(settings.staged_command(&host, unit).unwrap().is_file());
            assert!(!settings.program.contains_key(unit));
            assert!(!host.base.join("services/bin").join(unit).exists());
        }
        Ok(())
    }

    #[test]
    fn neither_home_takes_what_belongs_to_the_other() -> Result<()> {
        let (build, seat) = (Fixture::new(BUILD_DIRS)?, Fixture::new(SEAT_DIRS)?);
        let layout = crate::hub::workers(true)?;
        let code = "#!/bin/sh\nexit 0\n";
        for unit in [
            "bridge.one",
            "roles",
            "seat-claude",
            "deploy",
            "rules",
            "release",
        ] {
            let table = build.table(unit, code, "")? + "[tree]\nclone_url='https://e/{repo}'\n";
            build.refused(&layout, &table, "not belong in the home of the build role")?;
        }
        let tools = build.tools()?;
        for more in [
            "[limits]\nadaptor_seconds=600\n",
            "[worker]\nuser='w'\nfile='/w'\napi='a'\nmain='m'\nwrites=[]\nreads=[]\n",
            "[landing]\npath='/p'\nsha256='0'\n",
            "[skills.a]\npath='/p'\nsha256='0'\n",
            "[tree]\nclone_url='https://e/{repo}'\nshared_places=true\n",
        ] {
            build.refused(&layout, &format!("{tools}{more}"), "do not belong")?;
        }
        build.refused(
            &layout,
            &(tools.clone() + &build.shared()?),
            "together with",
        )?;
        // The workers need their commands, and one identity is not another's.
        let workers = build.workers("", "")?;
        build.refused(&layout, &workers, "missing worker command cap")?;
        let other = workers.replace("builder.one", "builder.two");
        build.refused(&layout, &(tools.clone() + &other), "role does not match")?;
        assert!(!build.home.path.join("host.toml").exists());

        for role in ["builder.one", "tester.one"] {
            let table = seat.table(role, code, "includes=['hgl-ai#3193']\n")?;
            seat.refused(&layout, &table, "belongs in the home of the build role")?;
        }
        // Not the command alone either: only the hub's login has the operator's key.
        let table = seat.table("release", code, "")?;
        seat.refused(&layout, &table, "need host-specific issuance")?;
        assert!(!seat.home.path.join("host.toml").exists());
        let shared = seat.tools()? + &seat.shared()?;
        seat.refused(&layout, &shared, "are for the home of the build role")?;
        let own = seat.tools()? + "[build_home]\ntools=['jq']\n";
        seat.refused(&layout, &own, "are for the home of the build role")?;

        // A staged home does not change its role.
        build.stage(&layout, &(tools + &workers), true)?;
        let home = &build.home.path;
        for app in WORKERS {
            fs::remove_dir(home.join(format!("queue-{app}")))?;
        }
        for dir in ["logins", "queue-bridge"] {
            files::directory(&home.join(dir), true)?;
        }
        let e = build.home.open().err().context("another role")?;
        assert!(e.to_string().contains("another role"), "{e}");
        Ok(())
    }

    #[test]
    fn staging_starts_no_worker_and_replaces_only_a_stopped_one() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let ready = f.home.path.join("queue-tester/ready");
        let first = f.tools()? + &f.workers("", "")?;
        put(&ready, "", 0o600)?;
        f.refused(&layout, &first, "queue-tester holds a request")?;
        assert!(!f.home.path.join("bin/tester").exists());
        fs::remove_file(&ready)?;
        f.stage(&layout, &first, false)?;
        // The same table does not disturb a tester that was started since.
        put(&ready, "", 0o600)?;
        f.stage(&layout, &first, false)?;
        fs::remove_file(&ready)?;

        // A newer build comes with its contracts. The older tree stays, so a
        // cut-off replacement leaves each settings file with the tree it names.
        put(&f.contracts.join("common/a.json"), "{\"v\":2}\n", 0o644)?;
        let next = f.workers("exit 0\n", "replace=true\n")?;
        f.refused(&layout, &f.workers("exit 0\n", "")?, "say replace = true")?;
        let e = f.stage(&layout, &next, false).unwrap_err().to_string();
        assert!(
            e.contains("builder is not seen stopped") && e.contains("queue-builder"),
            "{e}"
        );
        INTERRUPT.set(Some("services/tester.toml"));
        let cut = f.stage(&layout, &next, true);
        INTERRUPT.set(None);
        assert!(cut.is_err());
        f.refused(&layout, &f.tools()?, "Repeat its stage first")?;
        f.stage(&layout, &next, true)?;
        let state = f.state()?;
        f.stage(&layout, &next, false)?;
        assert_eq!(f.state()?, state);
        assert_eq!(fs::read_dir(f.home.path.join("contracts"))?.count(), 2);
        for app in WORKERS {
            let file = fs::read_to_string(f.home.path.join(format!("services/{app}.toml")))?;
            assert!(
                file.contains(&tree_digest(&tree(&f.contracts, false)?)),
                "{file}"
            );
            f.launch(app, SYSTEM_PATH)?;
        }
        Ok(())
    }

    #[test]
    fn one_persons_stack_takes_the_bridge_and_both_workers() -> Result<()> {
        use single_user::tests::{Mac, login};
        let f = Fixture::new(SINGLE_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        assert_eq!(f.home.open()?.role, Role::Single);
        let tools = f.tools()?;
        for (more, why) in [
            (f.table("deploy", "x", "")?, "does not run on a single-user"),
            (f.table("rules", "x", "")?, "does not run on a single-user"),
            (
                "[landing]\npath='/p'\nsha256='0'\n".into(),
                "do not belong on a single-user Mac",
            ),
        ] {
            f.refused(&layout, &format!("{tools}{more}"), why)?;
        }
        assert!(!home.join("host.toml").exists());

        // The bridge alone needs no toolchain, and the workers do.
        let cargo = home.join("toolchain/bin/cargo");
        fs::remove_file(&cargo)?;
        let code = "#!/bin/sh\necho \"$PATH ${CARGO_HOME-none}\"\ncommand -v vendor\n\
                    command -v own || echo none\ncommand -v made\n";
        f.stage(&layout, &f.table("bridge.one", code, "")?, false)?;
        // A seat has the same tools at its sign-in, in doctor and in a turn of the bridge.
        for (dir, tool) in [
            (".cargo", "vendor"),
            ("cargo", "own"),
            ("toolchain", "made"),
        ] {
            fs::create_dir_all(home.join(dir).join("bin"))?;
            put(&home.join(dir).join("bin").join(tool), "#!/bin/sh\n", 0o755)?;
        }
        let host = f.home.open()?;
        let cmd = host.command(&host.settings()?, "bridge")?;
        drop(host);
        let path = cmd.env.iter().find(|(name, _)| name == "PATH");
        let path = &path.context("no PATH")?.1;
        assert!(cmd.env.iter().all(|(name, _)| name != "CARGO_HOME"));
        let at = home.display();
        assert_eq!(
            f.launch("bridge", SYSTEM_PATH)?,
            format!("{path} none\n{at}/.cargo/bin/vendor\nnone\n{at}/toolchain/bin/made\n")
        );
        let all = tools + &f.workers("", "")?;
        f.refused(&layout, &all, "no cargo in toolchain/bin")?;
        put(&cargo, "#!/bin/sh\n", 0o755)?;
        f.stage(&layout, &all, false)?;
        let state = f.state()?;
        f.stage(&layout, &all, false)?;
        assert_eq!(f.state()?, state);
        assert!(fs::read_to_string(home.join("host.toml"))?.contains("[bridge.hub]"));
        for app in single_user::SERVICES {
            f.launch(app, SYSTEM_PATH)?;
        }

        // Stage starts nothing. Apply does, and adds only the empty logs to the stack.
        let person = home.parent().context("home")?;
        files::directory(&person.join("Library"), true)?;
        let mac = Mac::new(person);
        let login = login(&f.home.open()?)?;
        let apply = || -> Result<()> {
            let host = f.home.open()?;
            login.apply(&mac, &host, &host.settings()?, None)
        };
        apply()?;
        let applied = f.state()?;
        let (logs, rest): (BTreeMap<_, _>, BTreeMap<_, _>) = applied
            .clone()
            .into_iter()
            .partition(|(path, _)| path.starts_with(home.join("logs")));
        assert_eq!(rest, state);
        let empty = |app: &str| logs[&home.join(format!("logs/{app}.log"))].1.is_empty();
        assert!(logs.len() == 3 && single_user::SERVICES.into_iter().all(empty));
        let state = applied;
        let agents = person.join("Library/LaunchAgents");
        assert_eq!(fs::read_dir(&agents)?.count(), 3);

        // A program is replaced once its service is stopped.
        let new = f.table("bridge.one", "#!/bin/sh\necho new\n", "replace=true\n")?;
        let replace = || f.stage_by(&layout, &new, |h, app| single_user::stopped(&mac, h, app));
        let e = replace().err().context("it runs")?.to_string();
        assert!(e.contains("install stop bridge --single-user"), "{e}");
        assert_eq!(f.state()?, state);
        login.stop(&mac, &["bridge"])?;
        replace()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 2);
        apply()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 3);

        // cap holds what all of them run, so none may be there while it is replaced.
        let new = f.table("cap", &format!("{CAP}# new\n"), "replace=true\n")?;
        let replace = || f.stage_by(&layout, &new, |h, app| single_user::stopped(&mac, h, app));
        for left in single_user::SERVICES {
            let state = f.state()?;
            let e = replace().err().context("one runs")?.to_string();
            assert!(e.contains(left) && e.contains("cap is replaced"), "{e}");
            assert_eq!(f.state()?, state);
            login.stop(&mac, &[left])?;
        }
        replace()?;
        apply()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 3);
        Ok(())
    }

    /// The shell of a LaunchAgent, with this system's `stat`.
    #[test]
    fn a_service_writes_to_no_log_but_a_private_file_of_its_own() -> Result<()> {
        let script = if cfg!(target_os = "macos") {
            single_user::LOGGED.to_owned()
        } else {
            // There %h is the number of links, and %A the mode in letters.
            let look = "look() {\nform=$(echo \"$1\" | sed 's/%l/%h/; s/%Sp/%A/')\n\
                        stat -c \"$form\" \"${2:--}\"\n}\n";
            look.to_owned() + &single_user::LOGGED.replace("/usr/bin/stat -f", "look")
        };
        let dir = Home::new(SINGLE_DIRS)?;
        let (log, own) = (dir.path.join("logs/x.log"), dir.path.join("own"));
        let run = || -> Result<()> {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script.as_str(), "service"]).arg(&dir.path);
            // It runs in the stack, not in its logs.
            cmd.args([
                "x",
                "/bin/sh",
                "-c",
                "[ -d logs ] && echo out; echo err >&2",
            ]);
            // A refusal is no failure, or launchd would try again.
            ensure!(cmd.run()?.success(), "it failed");
            Ok(())
        };
        run()?;
        run()?;
        assert_eq!(fs::read_to_string(&log)?, "out\nerr\nout\nerr\n");
        assert_eq!(log.metadata()?.mode() & 0o777, 0o600);
        fs::remove_file(&log)?;

        std::os::unix::fs::symlink(&own, &log)?;
        run()?;
        assert!(!own.exists());
        put(&own, "mine", 0o600)?;
        run()?;
        fs::remove_file(&log)?;
        fs::hard_link(&own, &log)?;
        run()?;
        assert_eq!(fs::read_to_string(&own)?, "mine");
        fs::remove_file(&log)?;
        for mode in [0o644, 0o4600] {
            put(&log, "", 0o600)?;
            let kept = keeps(&log, mode)?;
            assert!(kept || mode > 0o777, "{mode:o}");
            if kept {
                run()?;
                assert_eq!(fs::read_to_string(&log)?, "", "{mode:o}");
            }
            fs::remove_file(&log)?;
        }

        // A directory in the place of `logs`, or of the stack, that is a link or not private.
        let (logs, kept) = (dir.path.join("logs"), dir.path.join("kept"));
        fs::rename(&logs, &kept)?;
        std::os::unix::fs::symlink(&kept, &logs)?;
        run()?;
        fs::remove_file(&logs)?;
        fs::rename(&kept, &logs)?;
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o755))?;
        run()?;
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o700))?;
        // A restore can leave out the empty directory that cap knows the stack by.
        let mark = dir.path.join(single_user::MARK);
        fs::remove_dir(&mark)?;
        run()?;
        files::directory(&mark, true)?;
        let moved = dir.path.with_extension("moved");
        fs::rename(&dir.path, &moved)?;
        std::os::unix::fs::symlink(&moved, &dir.path)?;
        run()?;
        fs::remove_file(&dir.path)?;
        fs::rename(&moved, &dir.path)?;
        assert_eq!(fs::read_dir(&logs)?.count(), 0);
        run()?;
        assert_eq!(fs::read_to_string(&log)?, "out\nerr\n");
        Ok(())
    }

    const AGENT: &str = "#!/bin/sh\n[ \"$*\" = agent ] && \
                         [ \"$HGL_AI_HOST_FILE\" = \"$HOME/services/deploy.toml\" ]\n";

    /// A home with the key that the hub issued for the agent of host `one`.
    fn agent_home() -> Result<Fixture> {
        let f = Fixture::new(SEAT_DIRS)?;
        for role in ["deploy-agent.one", "deploy"] {
            let key = Credential::generate("deploy")?.render();
            let file = f.home.path.join(format!("credentials/{role}.cred"));
            put(&file, &format!("# issued by A for {role}\n{key}"), 0o600)?;
        }
        Ok(f)
    }

    /// The program table of `role`, with the places that root makes for its two units.
    fn agent_table(f: &Fixture, role: &str, code: &str, replace: &str) -> Result<String> {
        let platform = platform();
        let key = nkeys::KeyPair::new_user().public_key();
        let at = format!("program.'{role}'.settings");
        let lock = f.home.path.join("work/agent.lock");
        let mut more = format!(
            "{replace}[{at}]\nrepo='example'\n[{at}.keys]\ninstall=['{key}']\n\
             [{at}.agent]\nplatform='{platform}'\nlock='{}'\nreboot='/fixture/reboot'\n",
            lock.display()
        );
        let mut archive = format!("[manifests.{}]\n", "a".repeat(40));
        for unit in ["bridge", "deploy"] {
            let dir = units(&f.home.path)?.join(unit);
            let (dir, service) = (dir.display(), unit == "bridge");
            more += &format!(
                "[{at}.agent.units.{unit}]\nhelper='{dir}/hgl-ai-deploy'\nstage='{dir}/stage'\n\
                 binary='{dir}/bin/{unit}'\nartifact='bin/{unit}'\nservice={service}\n"
            );
            let text = format!("name='{unit}'\njob='x'\nplatforms=['{platform}']\n");
            let manifest = f.home.dir.path().join(format!("archived-{unit}"));
            put(&manifest, &text, 0o600)?;
            archive += &format!(
                "'{unit}/unit.toml'={{path='{}',sha256='{}'}}\n",
                manifest.display(),
                digest(text.as_bytes())
            );
        }
        f.table(role, code, &(more + &archive))
    }

    #[test]
    fn a_seat_home_takes_the_agent_of_its_own_host_and_no_other_part_of_deploy() -> Result<()> {
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let table = agent_table(&f, "deploy-agent.one", AGENT, "")?;
        for role in ["deploy", "deploy-agent", "deploy-agent.two"] {
            let other = table.replace("deploy-agent.one", role);
            f.refused(
                &layout,
                &other,
                "runs the agent of deploy and not its service",
            )?;
        }
        let signer = table.replace("repo='example'", "repo='example'\nsigner='/fixture/signer'");
        f.refused(&layout, &signer, "agent cannot sign")?;
        // Another key of deploy has the same identity, and is not this agent's.
        let creds = f.home.path.join("credentials");
        let own = creds.join("deploy-agent.one.cred");
        let kept = fs::read_to_string(&own)?;
        let service = fs::read_to_string(creds.join("deploy.cred"))?;
        put(&own, &service, 0o600)?;
        f.refused(&layout, &table, "issued for deploy-agent.one")?;
        fs::remove_file(&own)?;
        assert!(f.stage(&layout, &table, true).is_err());
        put(&own, &kept, 0o600)?;
        assert!(!f.home.path.join("bin/deploy").exists());

        // The build home of the same Mac has none.
        let build = Fixture::new(BUILD_DIRS)?;
        let table = agent_table(&build, "deploy-agent.one", AGENT, "")?;
        let why = "not belong in the home of the build role";
        build.refused(&layout, &table, why)
    }

    #[test]
    fn staging_the_agent_starts_nothing_and_root_takes_it_over_once() -> Result<()> {
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        let first = agent_table(&f, "deploy-agent.one", AGENT, "")?;
        let ready = home.join("queue-deploy/ready");
        put(&ready, "", 0o600)?;
        f.refused(&layout, &first, "queue-deploy holds a request")?;
        for file in ["bin/deploy", "services/bin/deploy", "services/deploy.toml"] {
            assert!(!home.join(file).exists(), "{file}");
        }
        fs::remove_file(&ready)?;
        // Nor does the bridge start, if both come in one stage.
        let ready = home.join("queue-bridge/ready");
        put(&ready, "", 0o600)?;
        let both = f.table("bridge.one", "#!/bin/sh\nexit 0\n", "")? + &first;
        f.refused(&layout, &both, "queue-bridge holds a request")?;
        for file in ["bin/bridge", "bin/deploy", "host.toml"] {
            assert!(!home.join(file).exists(), "{file}");
        }
        fs::remove_file(&ready)?;

        f.stage(&layout, &first, false)?;
        let state = f.state()?;
        f.stage(&layout, &first, false)?;
        assert_eq!(f.state()?, state);
        for queue in ["queue-bridge", "queue-deploy"] {
            assert_eq!(fs::read_dir(home.join(queue))?.count(), 0, "{queue}");
        }
        // The bootstrap's job calls this without arguments.
        f.launch("deploy", SYSTEM_PATH)?;
        assert!(!home.join("bin/deploy-agent").exists());
        let file = fs::read_to_string(home.join("services/deploy.toml"))?;
        let cfg: toml::Table = toml::from_str(&file)?;
        let set = |key: &str| cfg["deploy"][key].as_str().unwrap().to_owned();
        let key = home.join("credentials/deploy-agent.one.cred");
        assert_eq!(set("credential"), key.display().to_string());
        assert_eq!(set("host"), "one");
        assert!(cfg["deploy"].get("signer").is_none());
        // No path to the bridge's key, and no seed.
        assert!(
            !file.contains("bridge.one") && !file.contains("seed"),
            "{file}"
        );

        let next = agent_table(
            &f,
            "deploy-agent.one",
            &format!("{AGENT}exit 0\n"),
            "replace=true\n",
        )?;
        let e = f.stage(&layout, &next, false).unwrap_err().to_string();
        assert!(
            e.contains("empty queue-deploy") && e.contains("org.hgl-ai.v3.deploy"),
            "{e}"
        );
        assert_eq!(f.state()?, state);
        // Between its files the new program has the old settings. Root gets no such pair.
        INTERRUPT.set(Some("services/deploy.toml"));
        let cut = f.stage(&layout, &next, true);
        INTERRUPT.set(None);
        assert!(cut.is_err());
        let whole = || {
            let host = f.home.open()?;
            host.whole(&host.settings()?)
        };
        let e = whole().unwrap_err().to_string();
        assert!(e.contains("a replacement was interrupted"), "{e}");
        f.stage(&layout, &next, true)?;
        whole()?;
        // Once root has it, only a roll replaces the program.
        fs::create_dir_all(units(home)?.join("deploy"))?;
        let state = f.state()?;
        let last = agent_table(
            &f,
            "deploy-agent.one",
            &format!("{AGENT}exit 1\n"),
            "replace=true\n",
        )?;
        f.refused(&layout, &last, "runs from its protected directory")?;
        // Settings alone may change, but for what root's guard and helpers rest on.
        for (from, to, why) in [
            ("work/agent.lock", "work/other.lock", "agent.lock stays"),
            ("/deploy/stage", "/deploy/other", "agent.units.deploy.stage"),
        ] {
            assert!(next.contains(from));
            f.refused(&layout, &next.replace(from, to), why)?;
        }
        assert_eq!(f.state()?, state);
        let other = next.replace("/fixture/reboot", "/fixture/other");
        f.stage(&layout, &other, false)?;
        let file = fs::read_to_string(home.join("services/deploy.toml"))?;
        assert!(file.contains("/fixture/other"), "{file}");
        Ok(())
    }

    /// launchd with one answer for the bridge's job.
    struct Launchd(Output);
    impl System for Launchd {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert_eq!(
                cmd.line(),
                "/bin/launchctl print system/org.hgl-ai.v3.bridge"
            );
            Ok(self.0.clone())
        }
    }

    #[test]
    fn the_bridge_of_a_seat_home_is_replaced_only_where_its_job_is_stopped() -> Result<()> {
        let f = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let (old, new) = ("#!/bin/sh\necho old\n", "#!/bin/sh\necho new\n");
        let stage = |code: &str, says: &Output| -> Result<()> {
            let table = f.table("bridge.one", code, "replace=true\n")?;
            let launchd = Launchd(says.clone());
            f.stage_by(&layout, &table, |host, app| stopped(&launchd, host, app))
        };
        let parent = f.home.path.parent().context("parent")?.display();
        let user = identity("id", "-un")?;
        let job = |state: &str| {
            Output::success(format!(
                "system/org.hgl-ai.v3.bridge = {{\n\tstate = {state}\n\tprogram = \
                 {parent}/launch-bridge\n\tusername = {user}\n}}\n"
            ))
        };
        let (dormant, running) = (job("not running"), job("running\n\tpid = 41"));
        let program = || fs::read_to_string(f.home.path.join("services/bin/bridge"));
        // The first stage replaces nothing, so nothing has to be stopped.
        stage(old, &Output::failure(1, ""))?;
        assert_eq!(program()?, old);

        let ready = f.home.path.join("queue-bridge/ready");
        for (what, asked, says) in [
            ("it runs", true, running.clone()),
            ("it runs on after its request went", false, running),
            ("launchd is about to start it", true, dormant.clone()),
            ("launchd gives no answer", false, Output::failure(1, "")),
            ("launchd says nothing of it", false, Output::success("")),
        ] {
            if asked {
                put(&ready, "", 0o600)?;
            }
            let before = f.state()?;
            let e = stage(new, &says).err().context(what)?.to_string();
            assert!(e.contains("bridge is not seen stopped"), "{what}: {e}");
            assert!(
                e.contains("empty queue-bridge and stop the launchd job org.hgl-ai.v3.bridge")
                    && !e.contains("systemctl"),
                "{what}: {e}"
            );
            assert_eq!(f.state()?, before, "{what}");
            if asked {
                fs::remove_file(&ready)?;
            }
        }
        stage(new, &dormant)?;
        assert_eq!(program()?, new);
        // Nor does a job run that launchd does not know.
        stage(old, &Output::failure(113, ""))?;
        assert_eq!(program()?, old);
        Ok(())
    }

    #[test]
    fn tester_launcher_makes_the_scratch_disk_and_never_stops_on_failure() -> Result<()> {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("scratch-disk")?;
        let root = dir.path().canonicalize()?;
        let bin = root.join("bin");
        let state = root.join("state");
        let vols = root.join("Volumes");
        let target = vols.join("hgl-scratch");
        let df_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
[ "$1" = -P ] && [ "$#" = 2 ]
if [ -f "$state/mounted" ]; then
    dev=$(awk 'NR == 1 { print $1 }' "$state/mounted")
    mp=$(awk 'NR == 1 { sub(/^[^ ]+ /, ""); print }' "$state/mounted")
    if [ "$mp" = "$2" ]; then
        printf 'Filesystem 512-blocks Used Available Capacity Mounted on\n'
        printf '%s 67108864 1234 67096519 1%% %s\n' "$dev" "$2"
        exit 0
    fi
fi
printf 'Filesystem 512-blocks Used Available Capacity Mounted on\n'
printf '/dev/disk3s1s1 965595304 21474832 412345678 5%% /\n'
"#;
        let hdiutil_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
printf 'hdiutil %s\n' "$*" >> "$state/calls"
case "$1" in
attach)
    if [ -e "$state/hdiutil_fail" ]; then exit 1; fi
    if [ -e "$state/attach_orphan" ]; then
        printf '/dev/disk9 (disk image)\n' > "$state/extra_disk"
    fi
    if [ -f "$state/hdiutil_out" ]; then
        cat "$state/hdiutil_out"
    else
        printf '/dev/disk9          \n'
    fi ;;
detach)
    if [ -e "$state/detach_first_fail" ] && [ "$2" != -force ]; then exit 1; fi
    rm -f "$state/extra_disk"
    if [ ! -e "$state/keep_foreign_mount" ]; then
        rm -f "$state/mounted"
    fi ;;
*) exit 1 ;;
esac
"#;
        let diskutil_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
vols=${0%/bin/*}/Volumes
case "$1" in
list)
    if [ -e "$state/diskutil_list_fail" ]; then exit 1; fi
    printf '/dev/disk0 (internal, physical):\n'
    if [ -f "$state/preexisting_disk" ]; then
        cat "$state/preexisting_disk"
    fi
    if [ -f "$state/extra_disk" ]; then
        cat "$state/extra_disk"
    fi ;;
info)
    case "$2" in
    /dev/disk10s1)
        printf '   Device Identifier:         disk10s1\n'
        printf '   APFS Container:            disk10\n'
        if [ ! -e "$state/container_only_store" ]; then
            printf '   APFS Physical Store:       disk9s1\n'
        fi ;;
    /dev/disk10)
        printf '   Device Identifier:         disk10\n'
        printf '   APFS Physical Store:       disk9s1\n' ;;
    /dev/disk4s1)
        printf '   Device Identifier:         disk4s1\n'
        printf '   APFS Container:            disk4\n'
        printf '   APFS Physical Store:       disk0s2\n' ;;
    /dev/disk9)
        printf '   Device Identifier:         disk9\n'
        printf '   Whole:                     Yes\n'
        printf '   Protocol:                  Disk Image\n'
        printf '   Disk Size:                 34.4 GB (34359738368 Bytes)\n'
        if [ ! -e "$state/omit_mounted" ]; then
            printf '   Mounted:                   Not applicable (no file system)\n'
        fi ;;
    /dev/disk7|/dev/disk8)
        printf '   Device Identifier:         %s\n' "${2#/dev/}"
        printf '   Whole:                     Yes\n'
        printf '   Protocol:                  Disk Image\n'
        printf '   Disk Size:                 34.4 GB (34359738368 Bytes)\n'
        printf '   Mounted:                   No\n' ;;
    *) exit 1 ;;
    esac ;;
apfs)
    [ "$2" = list ]
    printf 'APFS Containers (1 found)\n'
    printf '+-- Container disk10\n'
    printf '    APFS Physical Store Disk:   disk9s1\n'
    printf '    APFS Volume Disk (Role):   disk10s1 (No specific role)\n' ;;
erasevolume)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$2" = APFS ] && [ "$#" = 4 ]
    if [ -e "$state/diskutil_fail" ]; then exit 1; fi
    if [ -e "$state/diskutil_nomount" ]; then
        echo 'Mounted elsewhere'
        exit 0
    fi
    if [ -e "$state/race_foreign" ]; then
        mkdir -m 755 "$vols/$3"
        printf '/dev/disk4s1 %s\n' "$vols/$3" > "$state/mounted"
        echo 'Formatting disk10s1 as APFS with name' "$3"
        exit 0
    fi
    if [ -d "$vols/$3" ]; then
        echo 'Formatting disk10s1 as APFS with name' "$3"
        exit 0
    fi
    mkdir -m 755 "$vols/$3"
    printf '/dev/disk10s1 %s\n' "$vols/$3" > "$state/mounted"
    echo 'Formatting disk10s1 as APFS with name' "$3" ;;
unmount)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$#" = 2 ] ;;
mount)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$2" = -mountPoint ] && [ "$#" = 4 ]
    printf '%s %s\n' "$4" "$3" > "$state/mounted" ;;
*) exit 1 ;;
esac
"#;
        let chmod_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
if [ -e "$state/chmod_fail" ]; then exit 1; fi
if [ -x /bin/chmod ]; then exec /bin/chmod "$@"; fi
exec /usr/bin/chmod "$@"
"#;
        let rmdir_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
if [ -e "$state/rmdir_fail" ]; then exit 1; fi
if [ -x /bin/rmdir ]; then exec /bin/rmdir "$@"; fi
exec /usr/bin/rmdir "$@"
"#;
        let setup = r#"cd "$1"
umask 022
mkdir bin state Volumes
printf %s "$2" > bin/df
printf %s "$3" > bin/hdiutil
printf %s "$4" > bin/diskutil
printf %s "$5" > bin/chmod
printf %s "$6" > bin/rmdir
chmod 755 bin/df bin/hdiutil bin/diskutil bin/chmod bin/rmdir
"#;
        let made = Command::new("/bin/sh")
            .args(["-euc", setup, "setup"])
            .arg(&root)
            .args([df_stub, hdiutil_stub, diskutil_stub, chmod_stub, rmdir_stub])
            .run()?;
        assert!(made.success());

        let target_str = target.to_str().context("target")?;
        let step = render_scratch_disk(target_str, "hgl-scratch", 32 << 21, 32 << 30);
        let script = format!(
            "set -eu\nexport PATH={}:{SYSTEM_PATH}\n{step}echo started\n",
            shell_quote(bin.to_str().context("bin")?)
        );
        let run = || -> Result<(String, String, Vec<String>)> {
            let _ = fs::remove_file(state.join("calls"));
            let out = Command::new("/bin/sh")
                .env_clear()
                .args(["-c", &script])
                .output()?;
            ensure!(out.status.success(), "launcher stopped the tester");
            let stdout = String::from_utf8(out.stdout)?;
            let stderr = String::from_utf8(out.stderr)?;
            let calls = fs::read_to_string(state.join("calls")).unwrap_or_default();
            let calls = calls.lines().map(str::to_owned).collect();
            Ok((stdout, stderr, calls))
        };

        // 1. Nothing mounted: creates the APFS disk in memory with mode 700.
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);

        // 2. Already mounted: does nothing.
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert!(calls.is_empty(), "{calls:?}");

        // 3. Stale empty unmounted directory: removed and replaced with a mounted RAM disk.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);

        // 4. Stale empty directory whose parent denies rmdir: mounts onto it directly.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(state.join("rmdir_fail"), "")?;
        fs::write(state.join("container_only_store"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        let mount_call = format!("diskutil mount -mountPoint {target_str} /dev/disk10s1");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "diskutil unmount /dev/disk10s1",
                mount_call.as_str(),
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);
        fs::remove_file(state.join("rmdir_fail"))?;
        fs::remove_file(state.join("container_only_store"))?;

        // 5. Non-empty unmounted directory: warns, preserves contents, does nothing.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(target.join("keep"), "data")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("exists, is not empty, and nothing is mounted there"),
            "{stderr}"
        );
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(target.metadata()?.mode() & 0o777, 0o755);
        assert_eq!(fs::read_to_string(target.join("keep"))?, "data");
        fs::remove_file(target.join("keep"))?;
        fs::remove_dir(&target)?;

        // 6. Exists as a symlink: warns and does nothing.
        let other = vols.join("other");
        fs::create_dir(&other)?;
        let mounted = format!("/dev/disk10s1 {target_str}");
        fs::write(state.join("mounted"), mounted)?;
        std::os::unix::fs::symlink(&other, &target)?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("exists and nothing is mounted there"),
            "{stderr}"
        );
        assert!(calls.is_empty(), "{calls:?}");
        fs::remove_file(&target)?;
        fs::remove_file(state.join("mounted"))?;

        // 7. Another volume takes scratch during setup: detaches RAM disk, skips chmod.
        fs::write(state.join("race_foreign"), "")?;
        fs::write(state.join("keep_foreign_mount"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("volume at scratch does not belong to the new memory disk"),
            "{stderr}"
        );
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o755);
        fs::remove_dir(&target)?;
        fs::remove_file(state.join("race_foreign"))?;
        fs::remove_file(state.join("keep_foreign_mount"))?;
        fs::remove_file(state.join("mounted"))?;

        // 8. hdiutil attach fails: warns, skips diskutil, starts the tester.
        fs::write(state.join("hdiutil_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("hdiutil attach failed"), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("hdiutil_fail"))?;

        // 9. Unexpected hdiutil output naming one newly attached disk: non-forced detach,
        //    reporting either clean release or the failed detach with the device name.
        let remain = "memory disk may remain attached";
        fs::write(state.join("hdiutil_out"), "notice\n/dev/disk9s1\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("detached /dev/disk9"), "{stderr}");
        assert!(!stderr.contains(remain), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::write(state.join("detach_first_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("failed to detach /dev/disk9"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::remove_file(state.join("detach_first_fail"))?;

        // 10. Ambiguous output naming two disks: detaches neither and warns disk may remain.
        let both = "notice /dev/disk8\n/dev/disk9s1\n";
        fs::write(state.join("hdiutil_out"), both)?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);

        // 11. Unexpected output naming a pre-existing same-size disk image: detaches nothing.
        let old = "/dev/disk7 (disk image)\n";
        fs::write(state.join("preexisting_disk"), old)?;
        fs::write(state.join("hdiutil_out"), "notice /dev/disk7\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("preexisting_disk"))?;

        // 12. Failed baseline diskutil list: refuses to guess or detach on unexpected output.
        fs::write(state.join("diskutil_list_fail"), "")?;
        fs::write(state.join("hdiutil_out"), "notice\n/dev/disk9s1\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("diskutil_list_fail"))?;

        // 13. Missing Mounted field in diskutil info: refuses to detach on unexpected output.
        fs::write(state.join("omit_mounted"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("omit_mounted"))?;

        // 14. Unrecognized stdout with no device token: never detaches concurrent disk images,
        //     and warns that a memory disk may remain attached.
        fs::write(state.join("hdiutil_out"), "not-a-device\n")?;
        fs::write(state.join("attach_orphan"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("hdiutil_out"))?;
        fs::remove_file(state.join("attach_orphan"))?;
        let _ = fs::remove_file(state.join("extra_disk"));

        // 15. diskutil erasevolume fails: detaches (with -force fallback), warns, starts tester.
        fs::write(state.join("diskutil_fail"), "")?;
        fs::write(state.join("detach_first_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("diskutil erasevolume failed"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
                "hdiutil detach -force /dev/disk9",
            ]
        );
        fs::remove_file(state.join("diskutil_fail"))?;
        fs::remove_file(state.join("detach_first_fail"))?;

        // 16. Volume did not mount at scratch: detaches, warns, starts the tester.
        fs::write(state.join("diskutil_nomount"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("volume did not mount there"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::remove_file(state.join("diskutil_nomount"))?;

        // 17. chmod 700 fails: detaches, warns, starts the tester.
        fs::write(state.join("chmod_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("chmod 700 failed"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        Ok(())
    }

    #[test]
    fn staging_a_mac_tester_with_memory_scratch_writes_the_disk_step() -> Result<()> {
        let layout = crate::hub::workers(true)?;
        let vol = "/Volumes/hgl-v3-test-scratch-5563";
        for dirs in [BUILD_DIRS, SINGLE_DIRS] {
            let f = Fixture::new(dirs)?;
            let home = &f.home.path;
            let tester = |settings: &str, replace: &str| -> Result<String> {
                let head = format!("includes=['hgl-ai#3193']\n{replace}");
                let more = format!("{head}[program.'tester.one'.settings]\n{settings}");
                Ok(f.tools()? + &f.table("tester.one", TESTER, &more)? + &f.shared()?)
            };
            // Relative scratch path is refused, as the tester itself refuses it.
            let bad = tester("scratch='relative/scratch'\nscratch_memory_gib=16\n", "")?;
            f.refused(&layout, &bad, "absolute path")?;
            assert!(!home.join("bin/tester").exists());

            // Unsupported disk layout stages cleanly, warns at launch, and starts tester.
            let nested = tester(
                "scratch='/Volumes/build/scratch'\nscratch_memory_gib=16\n",
                "",
            )?;
            f.stage(&layout, &nested, true)?;
            let err_file = f.home.dir.path().join("err");
            let mut cmd = Command::new(home.join("bin/tester"));
            cmd.env_clear()
                .env("HOME", home)
                .env("PATH", SYSTEM_PATH)
                .stderr(File::create(&err_file)?);
            assert!(cmd.run()?.success());
            let stderr = fs::read_to_string(&err_file)?;
            assert!(
                stderr.contains("automatic memory disk requires /Volumes/<name>"),
                "{stderr}"
            );

            // Volume name with a space stages cleanly and quotes the volume name.
            let spaced = tester(
                "scratch='/Volumes/Build Scratch'\nscratch_memory_gib=16\n",
                "replace=true\n",
            )?;
            f.stage(&layout, &spaced, true)?;
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(launcher.contains("ram://33554432"), "{launcher}");
            let erase = "diskutil erasevolume APFS 'Build Scratch'";
            assert!(launcher.contains(erase), "{launcher}");

            let with = tester(
                &format!("scratch='{vol}'\nscratch_memory_gib=32\n"),
                "replace=true\n",
            )?;
            f.stage(&layout, &with, true)?;
            let cfg_text = fs::read_to_string(home.join("services/tester.toml"))?;
            let cfg: toml::Table = toml::from_str(&cfg_text)?;
            assert_eq!(cfg["tester"]["scratch"].as_str(), Some(vol));
            assert_eq!(cfg["tester"]["scratch_memory_gib"].as_integer(), Some(32));
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(launcher.contains("ram://67108864"), "{launcher}");
            let erase = "diskutil erasevolume APFS hgl-v3-test-scratch-5563";
            assert!(launcher.contains(erase), "{launcher}");

            // A failing hdiutil warns on stderr and still executes the tester.
            let fail = "printf '#!/bin/sh\nexit 1\n' > \"$1\"\nchmod 755 \"$1\"\n";
            let made = Command::new("/bin/sh")
                .args(["-euc", fail, "setup"])
                .arg(home.join("toolchain/bin/hdiutil"))
                .run()?;
            assert!(made.success());
            let mut cmd = Command::new(home.join("bin/tester"));
            cmd.env_clear()
                .env("HOME", home)
                .env("PATH", SYSTEM_PATH)
                .stderr(File::create(&err_file)?);
            assert!(cmd.run()?.success());
            let stderr = fs::read_to_string(&err_file)?;
            assert!(stderr.contains("hdiutil attach failed"), "{stderr}");

            // Setting scratch_memory_gib to 0 removes the disk step from the launcher.
            let off_cfg = format!("scratch='{vol}'\nscratch_memory_gib=0\n");
            let off = tester(&off_cfg, "replace=true\n")?;
            f.stage(&layout, &off, true)?;
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(!launcher.contains("hdiutil"), "{launcher}");
        }
        Ok(())
    }
}
