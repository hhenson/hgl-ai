# The steps of the hosted workflow

`hgl-ai-release hosted STEP` does on GitHub's runner what the scripts of `ci/` do (hgl-ai#8210).
`.github/workflows/release.yml` still calls the scripts.
It keeps the hosted actions, the signing and the trial of the formula by Homebrew.

Each step runs in the root of the checkout of the released commit.
The names of the archives, their targets, the tap, its branch and the template come from `release.toml`.
An error is shown as `::error::` too, and the exit is then 1.

| Step | What it does | In place of |
| --- | --- | --- |
| `plan` | Tells `published`, `build` and `build_run` | `release-plan.sh` |
| `verify` | Checks each archive, its checksum file and its attestation, and tells `manifest` | `verify-release.sh` |
| `publish` | Makes or finishes the draft, and publishes it once it has the verified files alone | `publish-release.sh` |
| `formula --out FILE` | Renders the formula from the checksum files of the build | `tap-formula.sh formula` |
| `package TARGET` | Builds the units of a platform and packs them | `release-package.sh` |
| `tap` | Opens the tap's pull request, or checks the one that is there | `release-tap.sh`, `tap-app-token.sh`, `tap-formula.sh check` |

## What it takes

GitHub sets each `GITHUB_*` and `RUNNER_TEMP`.
The built files are in `$RUNNER_TEMP/dist`.

| Variable | Steps |
| --- | --- |
| `VERSION` | All. In `package` it may be left out |
| `GH_TOKEN` | `plan`, `verify`, `publish`, `tap`: the token of the run |
| `RELEASE_COMMIT` | `plan`, `publish`, `tap` |
| `INTENT_ID`, `INTENT_COMMIT` | `plan`, for a start by hand on a tag |
| `BUILD_RUN` | `verify`, where the files are of an earlier run |
| `VERIFIED_MANIFEST` | `publish`: the `manifest` of `verify` |
| `TAP_APP_ID`, `TAP_APP_PRIVATE_KEY` | `tap` |
| `HGL_AI_BUILD_COMMIT`, `CARGO_TARGET_DIR`, `DIST_DIR`, `CC_<target>` | `package`. Only `CC_<target>` has to be set, for musl |

`verify` and `publish` start `gh`, for the signature and for the upload.
`package` starts `cargo` and `tar`, and `file` on Linux or `codesign` and `lipo` on macOS.

## Other than the scripts

- **A file that nobody verified** stops `publish`, also where every verified one is there.
- **A run of a branch with the tag's name** is passed over in `plan` where GitHub names its whole ref.
  Otherwise `verify` refuses what it built.
- **The token of the tap** never leaves `tap`, and counts only with just the rights that were asked for.
- **The checksums of the tap's formula** are those that GitHub computed for the published archives.
- **The targets** are those of the list, not of `RELEASE_TARGETS`.

## The template

`hgl-ai.rb.tmpl` is the template by which the unit checks the tap's formula.
`packaging/hgl-ai.rb.tmpl` stays until the workflow uses these steps, since `ci/tap-formula.sh` renders it.
Until then both have to give the same text, so a change is made in both.
`{{web}}` is the site, which the other one has written out.
