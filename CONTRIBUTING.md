# Contributing

Use a small circuit that demonstrates the behavior you want to change. Include the sheet, symbol transforms, expected nets and actual result. Replace customer data and proprietary libraries with synthetic fixtures.

Run these checks before opening a change.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
RUST_MIN_STACK=8388608 cargo test --locked --all-features -- --test-threads=2
cargo doc --locked --no-deps
cargo package --locked
```

For changes to routing or placement, test rotated and mirrored symbols, coincident pin locations and an obstructed path. For changes to operations, check replay and undo as well as the immediate edit. Explain any golden file changes in the pull request. A faster run must still produce a valid drawing.

Keep storage, network clients, application credentials and rendering code in the host. The package has no publishing workflow. Public access and registry publication require a separate maintainer decision.
