test:
    cargo test

check:
    cargo fmt --all --check
    cargo clippy --all-targets -- -D warnings

audit:
    cargo audit

run renderer name="Qobuz Connect":
    cargo run --release -- --renderer {{renderer}} --name "{{name}}"
