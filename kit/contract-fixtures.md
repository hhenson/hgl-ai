# Contract fixtures in unit tests

Use `hgl_ai_kit::testing::contract_fixtures` when a test runs from a pack with
only executables. The kit embeds the published JSON and TOML files under
`contracts/` when it builds.

```rust
use hgl_ai_kit::testing::contract_fixtures::{CONTRACTS, stage_unit};

let (_dir, roots, manifest) =
    stage_unit("unit-contracts", include_str!("../unit.toml"), |name| {
        name.starts_with("common/") || name.starts_with("rules/")
    })
    .unwrap();

// Pass &roots and &manifest to the contract player. Keep _dir alive while it runs.
let example = &CONTRACTS["rules/doc.rules.v2.examples/ok/empty.json"];
```

Select the roots the test reads, including any referenced schemas. Use
`CONTRACTS` alone when the test only needs fixture text, and `stage` when it
already has a destination directory.

For item 5 of hgl-ai#7523, this puts the repeated build-time packing, lookup,
and directory setup in the kit. Each test supplies its manifest and chooses
the contracts it exercises.
