## Compiler cache

Native Linux jobs use a private user and mount namespace for each recipe
step. The checkout appears at `/mnt/hgl/src`, the output at `/mnt/hgl/build`
and each installed SDK directory at `/mnt/hgl/HGL_SDK_<NAME>`. The checkout's
Cargo home stays under the build directory at `/mnt/hgl/build/cargo-home`. Later steps
see the same names, including in CMake files. The lane needs a non-root
account, unprivileged user namespaces and an existing `/mnt` directory.
Keep job and SDK roots and their resolved targets outside `/mnt`, which
the child covers with a private tmpfs. The builder checks these paths
before setup. Aliases to supported directories work.

The builder first tries private mounts in a child process. If the host
refuses them, the builder warns once and remembers the refusal for the
life of the process. Jobs then use host paths. The C++ cache does not
depend on the mounts (see below). Other trial errors stop the step and leave the next job free to
try again. After a successful trial, a failure setting up a step's mounts
stops that step before the recipe runs.

The supervisor keeps the real paths for grants, collection and cleanup.
It translates the names in logs and parsed failures back to those paths.
On Linux the cache key includes the selected SDK tag and commit. Native
jobs also key on each installed SDK directory's guest name and resolved
host path, so changing a target invalidates reuse across jobs. Precompiled
headers retain their existing bypass. Foreground checkouts and macOS keep
their host paths.

Rust steps have no compiler cache, but there are [two trials](#trials-for-rust). The builder ignores a former `sccache`
setting and passes no `RUSTC_WRAPPER` or `SCCACHE_*` of its own environment to
a step.

A C++ step can opt into ccache. Each call is keyed on its preprocessed source, so a hit
still runs the preprocessor. The key holds:

- the preprocessed source, with the paths of its files, and the compiler's options;
- the content of the compiler, and on Linux of its `cc1plus` and `as`;
- the repository and the step's mode, on Linux the SDK's tag and commit and the installed
  SDK directories, and on macOS the content of Apple's `clang++`.

The job's folder carries the task's name, so the key has the paths below it in another form
(#7522). `CCACHE_BASEDIR` is that folder, which holds the checkout and the build folder.
ccache makes the source file, the include directories and the files that they lead to
relative to the working directory, such as `../../src/a.cpp`. It does not change the value of
a `-D`: a call that defines a path of the job as a macro has the task's name in its key, and
misses in each new job. With private mounts the base folder matches no path, and the paths
are the same in each job without it.

On a miss ccache compiles with the relative paths, so `__FILE__`, the debug information and
the dependency file have them. A hit returns the object and the dependency file of such a
compile. A call that bypasses the cache, and a build without it, keeps the paths that the
build system gave. A program that opens a file next to `__FILE__` from another directory
than the one it was compiled in would so fail only with the cache. Compile such a source
with `-DHGL_AI_ABSOLUTE_PATHS`, in one word, for example as a compile definition of its CMake
target. The launcher then leaves the base folder out for that call, and the program has the
paths that the build system gave, with and without the cache. Where these hold the job's
folder, the call misses in each new job. With private mounts they do not, and it can hit.

An unpacked source lies below the build folder at
`hgl-ai-sources/b-<digest prefix>-<n>/<digest>`. `n` is 0 where no live claim in that folder
has the name, as in a job, which has its build folder to itself. Another live build in the
same folder gets the next number, and its calls miss. A profiled macOS builder has the
sources at one place outside the job.

A build never waits for a lock of the store of seeds: while
another build has it, this one goes on without a seed, or keeps no candidate. A passing
`gate`, `ready`, `artifact` or `release` build on the unmodified landed recipe publishes
its cache as a candidate; the next build whose fetched `main` first-parent history holds
that tree promotes it to the lane's seed (#5707). Each seed lives sealed read-only under
`<work_root>/.builder/cxx-store/entry-<nonce>/cache`, outside every job and checkout, and `cap` grants
later steps read-only access to that directory alone (`--readable`, never `--writable`,
under Landlock on Linux and Seatbelt on macOS). `<work_root>` is tree's. A build's cache
gets there by a rename, which cannot cross a mount, so the store is not in the builder's
own root (#6257). A link in place of `.builder` or `cxx-store` there is not followed: such a
builder saves no cache. Where the cache of such a build cannot be saved, its summary and
`build status` say `C++ cache not saved: <reason>`.

## Trials for Rust

Two trials (#8244), each off by default and set by host and repository in the rules:

```json
{
  "cargo_incremental": {"build-a": {"hgl-compiler": true}},
  "rust_seed_gib": {"build-a": {"hgl-compiler": 120}}
}
```

Both apply from the next build on, in the place that a task keeps.
A cold, `artifact` or `release` build and a reader of a shared gate take no part.
`build status` shows what a trial did in `build slot`.

**`cargo_incremental`** sets `CARGO_INCREMENTAL=1` in every step, above the recipe's `env`.
A script that sets it in its own command still wins.
Cargo takes the crates of the workspace for other ones with it, so the first build after a switch compiles them all again, and the outputs of before stay until the place goes.
Third-party packages are not affected.
It costs disk in each place of a task and in each Cargo group: `build status` says `incremental state N MiB` after each build of a local lane. A builder with a remote executor does not measure it: look there with `du`.
For this unit's own tests, with debug information, the state took 976 MiB beside 1,157 MiB of other output.

**`rust_seed_gib`** is the room for the repository's seeds; 0 clears their store at the next build.
A passing `gate` or `ready` build on the landed recipe that runs a step saves a clone of its build folder as a candidate.
The first build of a place takes the newest one whose tree is on `main`, by the same proof as the C++ seed.
The store is `<work_root>/.builder/rust-store-<digest>`, and no step can read it.

- **The whole folder, not Cargo's output alone.** The output of a build script can name files elsewhere in it, such as a native cache, and a crate that Cargo takes for built would not make them again. `cargo-home`, `ccache`, unpacked sources, cold builds and the state of incremental compiling stay out.
- **Source times.** A new checkout has new times, for which Cargo compiles every crate of the workspace again. So each tracked file with the same blob, mode and bytes in the checkout, and each directory with the same tracked names, gets the time that it had in the saved build. Every other one gets the time of now, also in a checkout that is used again, so nothing that differs is older than the seed's output. A seed with an output that is not older than now, as after a correction of the clock, is declined. One that a step wrote in the saved build counts as changed. Attributes and filters can give one blob other bytes, so each build with this trial reads every tracked file once, up to 4 GiB together: a larger checkout takes and saves no seed (#8509). A tracked symbolic link that is changed, or that leads to anything but a tracked file or directory of the checkout, a tracked name that is not UTF-8 or a Git that cannot list the submodules declines the seed. The times change before a gate lends its checkout to another build.
- **Copy-on-write only.** A file system that does not clone files keeps no seed, and the status says so: `Rust seed not saved`. ZFS needs `zfs_bclone_enabled=1`, and XFS `reflink=1`. ext4 has no clones.
- **Linux with private mounts only.** Cargo's fingerprints hold paths, which are the same in each job only there.
- **Fresh folders only.** A build folder that holds anything of an earlier build takes no seed. One that cannot be moved in whole is taken out again.
- **Same roots only.** A seed is for the builder root and generation that made it, as a warm place is.
- **Room.** The sizes of the files, 4 KiB at least for each file, directory and link, and the list of sources count, which is more than the clones take. A seed pins the blocks that its task has written over or removed. The oldest candidate goes first and the seed of `main` last, so leave room for the seed and for the candidates that wait to land.
- **Trust.** A seeded build trusts what a warm place trusts: the outputs of an earlier build, and Cargo's look at times.

The trials do not add up: a seed has the output of the mode of its build. After `cargo_incremental` is switched, seeds of before save the third-party packages alone.

To measure, compare the step times of `build status` for a one-line change of a large crate with and without `cargo_incremental`, each as the second build of its task, and for the first Ready of a new task with and without a seed.

## Servers that start compilers

Operator rule (#3101, #3894): on a builder host, or anywhere its steps can
reach, run no server that starts programs for a client it does not
authenticate. An sccache server is the example: it starts the compiler that a
step names, outside the step's sandbox, grants and limits. The rule holds for
every transport: a Unix socket, a TCP port on loopback (sccache's default is
4226) or a TCP port on another address. The sandbox does not stop a step from
reaching such a server over TCP.

A server that the step starts itself is fine: it runs inside the step's sandbox
and limits.
