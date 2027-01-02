# Compile-only gates and kept packs

The lander can ask for a compile-only gate with `req.builder.run.v3`.
The builder selects compilation and packing steps, their prerequisites
and the requested `quick_steps` from the landed recipe. It packs the
test programs without handing them to the tester. A pass carries
`proof: compiled` for the merged tree and base. It gives no test verdict.

In the activated recipe, `compile = "build"` selects a producer and
`compile = "suites"` selects a test program producer. A step marked
`compile = "check"` runs when requested or needed. These steps can use
multiline scripts. Quick steps and prerequisites need a `compile` role or
a recognized command. For steps without the key the kit's compile command
list (`compile_command`) decides. It refuses a Cargo command that it does
not know. With or without the key, it pins the exact bytes of each
`pack.sh`, which has to be UTF-8. Add the new pin there before the script
changes. The Cargo parser collects programs from JSON compiler messages.
Packing checks the release plan against the compiled suites. Reuse checks
the original file inventory again.

A step that only runs tests is left out if it has no `compile` key, no
`parser = "cargo"` and another name than `compile`, `build` or `pack`.
Otherwise the build is refused. It is also refused where such a step is a
quick step or a prerequisite, and where one step runs tests beside
another Cargo command or a `pack.sh`. A step that the platform or the
trigger leaves out is not judged.

With `compile_only.keep`, the stack generation and UTC deadline are
recorded from acceptance. The pass and its charge for the producer's
pack are saved together. Reuse shares that charge. The lander can end
a reservation early with `req.builder.release-pack.v1` addressed to the
recorded host. Cleanup waits for the last reservation and active reads.
`build show BUILD` displays the generation, deadline and byte count.

For a full kept compile, name the ordinary gate's runnable extra checks
in `quick_steps`, including the generated checks where applicable.
The builder saves the ordinary build plan before filtering. A repository
compile keeps comparison, path selection and trigger skips. It publishes
no test plan. The lander sends `req.builder.gate.v1` to the owning host
with the whole test plan and both revisions. The builder checks the
published proof and the pack's contents, then commits one run in the
build record. `build show BUILD` shows its scope and requester. Release
and expiry end the reservation, but that run pins the producer's pack
until its matching terminal record. Replaying the same scope returns
the same run even after cleanup.

Admission checks the deadline once when it acquires the pack lock.
Release, expiry and pruning wait for that decision, even if verification
or the write runs past the deadline. Cleanup waits for a recorded end
on every kept build sharing the pack and for every admitted run to end.
After a restart, the end write either preserves a committed gate or
changes the revision so a delayed gate write fails. A redelivery of a
decided request retrieves its answer even after the request deadline.
