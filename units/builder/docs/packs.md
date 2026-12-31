# Test programs and packs

## Test programs

Cargo test programs are in `pack/tests/<name>`. Where targets share a
name, the integration test takes that path first, then the library, then
the binary. Other programs take a target kind suffix such as `.bin`.
A tracked `tests/<name>/` directory that would overwrite the program
travels intact under `pack/test-sources/<name>/`. Additional outputs for
the same target kind go under `pack/variants/<index>/`.

### The packs of `kit` and `contracts`

They are laid out as `kit/README.md` says ("Tests from a pack"): the programs in
`tests/`, and `contracts/`, `kit/tests/fixtures/` and
`kit/tests/sample_unit/unit.toml` of the built tree at those paths. `tests.toml` is
that of the reviewed plan. The build fails if

- the plan runs a program that the build did not make, or the build made one that
  no step runs. A change that adds or removes a test program of the kit needs its
  step in `plans/hgl-ai/kit/tests.toml` landed first, and until that change lands
  too, each other build of the kit fails;
- some of the data is not in the tree, or a link is in it.

A landing of either builds no artifact: `evt.lander.landed` has no units then, and a
row of an older one that names them is passed over. The programs of the units
have the change from their next own landing on. A pack has thousands of files, so
its record (about 300 KB) loses their names when the task ends and the files go.
