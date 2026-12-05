# syntax=docker/dockerfile:1
# cargo-deny container: the base ryll-dev image (build that first with
# `make devcontainer`) plus cargo-deny, so `make deny` can run the
# licence, ban and advisory policy in deny.toml before a push rather
# than only in CI.
#
# A layer of its own rather than a line in the base image's
# `cargo install`: every build job builds the base image, and nothing
# but `make deny` needs this binary. Built by `make deny-devcontainer`.
FROM ryll-dev

# umask 0000 keeps the shared /build cargo dirs world-writable so any
# host UID can use them, matching the base image's rustup install.
RUN umask 0000 && cargo install cargo-deny --locked

# Verify installation
RUN cargo deny --version
