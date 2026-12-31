# Grants and repository-built resources

## Grants

Each command runs under cap with the directories it may write and those it
may only read, named separately. On macOS a step also reads the downloads
of the dependency fetch.

- A step writes its build directory, its scratch and its Cargo home. It reads
  its checkout, tree's shared clone, the pinned mirrors, the SDKs, a compiler
  cache seed, the lane's toolchains, the directory of `checks` and that of the build's
  own checks program. Unlike v2, a step cannot write its checkout.
- On Linux the Cargo home is `cargo-home` in the checkout's build directory. The
  builder makes it before the first step. The first build of a checkout downloads
  its crates, and later ones reuse them. No two branches share it. Before the first
  step of each build the builder removes `config.toml`, `config`, `bin` and
  `registry/src` from it, so that nothing of these that a step left changes a later
  build (#3563). It follows no link there: one in place of the home or of a directory
  is removed. If an entry cannot be removed, the whole home goes. A step cannot
  read the account's Cargo home, except its `bin`, so the account's Cargo
  settings and registry credentials do not apply.
- The fetch of main runs in the shared clone and writes only that. It gets no
  grant of the checkout, but the account's settings for the checkout and its
  branch apply. A standalone repository is fetched in its checkout. On a remote, a lost
  fetch ends before the next fetch of the same clone starts, from whatever checkout and
  also between the builder and a `build shell`.
- On macOS the dependency fetch of a unit reads the whole checkout, but no `.git` in it,
  as the unit's manifest names packages beside the unit. It also reads the rustup home.
  Where the Cargo on `PATH` is no rustup proxy, it reads that Cargo's distribution
  instead: its `bin`, and `lib` and `libexec` beside it, if there is a `lib/rustlib`. It
  reads nothing else in the directory above them, which can be `$HOME/.local` or
  `$HOME/.cargo`, and nothing where that is the home or a directory above it.
- On macOS a step has the real compiler of Xcode or the Command Line Tools, whichever
  `xcode-select -p` names, right before `/usr/bin` on its PATH, and `SDKROOT`. Apple's
  `/usr/bin/cc` needs the account's own temporary directory, which no step has. So does a
  recipe that names `/usr/bin/clang` by its path. The builder looks once, and again if
  the compiler is gone: restart it after another choice. Without one, `builder health`
  has a failed `compiler` check, and a build is not run and says why.
- A macOS step writes its output into a pipe, and the builder all of it into the log.
  On macOS a step can open `/dev/fd/1`, but cap does not grant the link `/dev/stdout`.
  Native Linux jobs also use a pipe so the builder can restore host paths in the log.
- A Git query reads a tree checkout and its clone, and writes neither.
- The first SDK of an empty folder is installed in two runs. The first, `provision-hgraph-deps.log`,
  has the network and writes the new dependency directory. It needs `micromamba` on the
  builder's PATH, and reads a private copy of it. The second builds the SDK, as for each
  later one, and only reads the dependencies. Both share the hour of one installation.

A build of main may install a missing SDK. So may a gate or Ready build of the unit
`repository`, with the installer pins of the recipe that `recipe activate` installed
from main. The tag is that of the job's compiler. Without an activated recipe, and for
any other build, a missing SDK ends the build as not run.

An install writes the path and size of each of its files to `.hgl-ai-files` in the SDK.
The builder compares them at its start and when a build selects the SDK, not at each
heartbeat. It no longer offers a damaged SDK: a lane that can install it does so again.
An SDK without the list is served unchecked.

cap grants no home, and Git stops at an account configuration it cannot read.
Git that the builder runs gets a private copy of the system's and the
account's configuration, with the includes that hold for the command's
repository. Only a command that uses the network gets all of it. Any other gets `safe.*`. Keep the forge credential in
that configuration (`http.<url>.extraHeader`): a credential helper or a key
file that needs the home does not work. A step gets
`GIT_CONFIG_GLOBAL=/dev/null` unless its recipe sets another.

### Repository-built resources

A native builder can keep a directory for its build and test steps.
For example, a root recipe can declare

```toml
[[resource]]
name = "support_lib"
mode = "plain"
platforms = ["linux", "macos"]
paths = ["lib/**", "scripts/build-support.sh"]
run = "sh scripts/build-support.sh plain"
output = "out/support"
```

For a tool from another repository, reference a declared Git pin.

```toml
[[git]]
name = "tool"
repo = "example"
rev = "d92d91d159c84a02343112bb92c667efd7983e41"

[[resource]]
name = "compiler"
mode = "plain"
platforms = ["linux", "macos"]
paths = []
git = "tool"
lock = "Cargo.lock"
output = "bin"
run = """
set -eu
cd "$HGL_AI_RESOURCE_SRC"
cargo build --locked --offline --release
mkdir "$HGL_AI_BUILD_DIR/bin"
cp "$CARGO_TARGET_DIR/release/compiler" "$HGL_AI_BUILD_DIR/bin/"
"""

[[step]]
name = "compile"
needs = ["resource:compiler/plain"]
run = '"$HGL_AI_RESOURCE_COMPILER/compiler" --version'
```

On a miss the builder checks out the full commit under `HGL_AI_RESOURCE_SRC`, including recursive submodules.
The repository and each resolved submodule URL must be configured on the host.
Git metadata stays out of the producer's tree.
For Cargo, name the pinned tree's workspace lock with `lock`.
The builder checks the workspace root with Cargo and verifies the locked packages after fetching.
Both phases use the same Rust toolchain, including a pin in the workspace or its ancestors inside the checkout.
Read fetch failures with `build log BUILD --step @fetch-NAME-MODE.log`.
The builder runs a locked fetch against the adjacent manifest in a separate sandbox and gives the producer a private Cargo home and target directory.
The producer runs without network from the recipe directory with the default memory and time limits.
Build needs stage resources before steps start and set `HGL_AI_RESOURCE_<NAME>` to a read-only directory on success.
Omitting the mode selects `plain`.
Only steps selected to run trigger early production.
Packing reuses their archives and prepares the remaining resources.
Only the tracked files
matched by the checkout-relative globs are copied to its read-only source
tree. Include the producer scripts and any generated sources there. The
producer has private scratch and a fresh `HGL_AI_BUILD_DIR`. Write the
directory named by `output` beneath it. Links and special files are refused.
The producer reads the same SDK directories as a build step, including
verified SDK installations and their dependencies. The builder sets
`HGL_SDK_<NAME>` before expanding recipe variables. The producer has no
access to earlier build outputs or the resource store.

The input key covers the resource declaration, repository and recipe
directory, selected file names, contents and executable bits, recipe
environment, host, platform, architecture, toolchain, SDK prefixes,
read grants and the verified commit for each installed SDK tag.
Builds with the same landed inputs wait for one producer.
The key includes the Git pin, which fixes the lock contents and every submodule commit.
A changed recipe, pin or selected producer file gets a private copy and cannot populate the shared store.
The builder checks the SHA-256 of every copy.
The private store under `resource-store` keeps up to `resource_store_mib` of tar data in all, dropping the least recently used idle entries first.
Zero removes the limit.
Each build publishes its own copy under `artifacts/@resource/NAME/MODE.tar` with its other artifacts.
If busy entries prevent eviction, the build still uses its verified copy
and the store skips saving a new entry.

The build reports the key and `made`, `taken` or `missing` in `resources`.
A failed producer or an executor without a local sandbox leaves the
resource missing. A test can ask for `resource:support_lib/plain` in
`needs`. The tester verifies the digest, grants read-only access and
sets `HGL_AI_RESOURCE_SUPPORT_LIB` on success. Keep project-specific
environment mappings and the fallback for a missing library in the tests.

## The Rust of a checkout

On macOS, before the dependency fetch, the builder reads the channel of the checkout's
`rust-toolchain.toml` (or `rust-toolchain`): the unit's own, else the one at the root.
With rustup it installs that channel.
Without rustup, as in a Mac build home (`packaging/v3-macos`), it compares the channel
with the `rustc` on its `PATH`. `1.100` allows each release `1.100.N`; `stable`, `beta`
and `nightly` allow their own kind. A dated channel needs rustup, as `rustc` does not
name its date. If they differ, or `rustc` does not run, the build ends as not run and
its reason names both versions.
Repair: put the named distribution in place of the old one and set
`[builder].toolchain` to its fingerprint. A checkout without the file is not checked.
