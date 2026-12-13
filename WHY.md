# Why

Rust `target/` directories grow without bound. Every commit, feature flip, or
toolchain switch leaves artifacts Cargo will never delete, and `cargo clean`
throws away everything including what the next build needs. On machines running
many coding agents in parallel the problem is worse: each workspaces builds its
own copy, and a handful of them can fill a small cloud VM's disk.

Existing approaches prune by generation: they remove artifacts no recent run
used. That is safe and effective, but it does not compress what remains and it
usually requires wrapping every command. `cargo-compact` takes a complementary
angle:

1. Prune only what provably cannot be used — artifacts whose crate is absent
   from `Cargo.lock`.
2. Compress the survivors into a single archive.
3. Do it without being asked: a dependency's build script starts a one-shot
   daemon, so a project that opts in never has to remember a wrapper command.

The crate has zero runtime dependencies and a hand-rolled CLI because the tool
must be cheap to start, cheap to depend on, and safe to hand to an agent.
