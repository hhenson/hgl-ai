# Compiler cache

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
life of the process. Jobs then use host paths and share less of the C++
cache. Other trial errors stop the step and leave the next job free to
try again. After a successful trial, a failure setting up a step's mounts
stops that step before the recipe runs.

The supervisor keeps the real paths for grants, collection and cleanup.
It translates the names in logs and parsed failures back to those paths.
On Linux the cache key includes the selected SDK tag and commit. Native
jobs also key on each installed SDK directory's guest name and resolved
host path, so changing a target invalidates reuse across jobs. Precompiled
headers retain their existing bypass. Foreground checkouts and macOS keep
their host paths.

Rust steps have no compiler cache. The builder ignores a former `sccache`
setting and passes no `RUSTC_WRAPPER` or `SCCACHE_*` of its own environment to
a step.

A C++ step can opt into ccache. Each call is keyed on its preprocessed source, so a hit
still runs the preprocessor. A build never waits for a lock of the store of seeds: while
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

Operator rule (#3101, #3894): on a builder host, or anywhere its steps can
reach, run no server that starts programs for a client it does not
authenticate. An sccache server is the example: it starts the compiler that a
step names, outside the step's sandbox, grants and limits. The rule holds for
every transport: a Unix socket, a TCP port on loopback (sccache's default is
4226) or a TCP port on another address. The sandbox does not stop a step from
reaching such a server over TCP.

A server that the step starts itself is fine: it runs inside the step's sandbox
and limits.
