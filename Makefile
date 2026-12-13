# Ryll - Rust SPICE VDI Client
# Build and development targets

RYLL_IMAGE := ryll-dev
RYLL_FUZZ_IMAGE := ryll-fuzz
RYLL_DENY_IMAGE := ryll-deny
# Kasm Workspaces image built by `make kasm-image`; see
# docs/kasm-workspace.md.
KASM_IMAGE ?= ryll-kasm:latest
KASM_STAGING := target/kasm
DEVCONTAINER_DIR := .devcontainer
# Cargo download cache, bind-mounted into the devcontainer so crates are
# not re-downloaded on every build. Override CARGO_CACHE to point at a
# location outside the checkout that survives across CI runs (the
# in-checkout default is deleted by `actions/checkout`, whose default
# `clean: true` runs `git clean -ffdx` and so removes this gitignored
# directory every run). Resolved to an absolute path so an override may
# itself be absolute. `make clean` only removes the cache when it lies
# inside the checkout, so pointing this at a shared directory is safe.
CARGO_CACHE ?= .cargo-cache
# `?=` treats CARGO_CACHE= in the environment as set, so an override fed
# by an unset CI variable leaves this empty. Every target degrades badly
# on that -- the mounts become -v "/registry":..., the mkdir rule becomes
# `mkdir -p /registry`, and `clean` used to expand to `rm -rf /` -- and
# the resulting permission error names none of it. One check at parse
# time covers the lot.
ifeq ($(strip $(CARGO_CACHE)),)
$(error CARGO_CACHE is empty; unset it or give it a path)
endif
CARGO_CACHE_DIR := $(abspath $(CARGO_CACHE))

# Test QEMU SPICE server settings
QEMU_SPICE_PORT := 5900
QEMU_PID_FILE := /tmp/ryll-test-qemu.pid
# QMP control socket for the test guest. tools/web-soak.sh drives the
# guest through it with `sendkey`, which is what makes an unattended
# soak produce screen activity to encode.
QEMU_QMP_SOCKET := /tmp/ryll-test-qemu-qmp.sock
QEMU_TEST_IMAGE := testdata/uefi-latency-guest.qcow2
QEMU_TEST_IMAGE_URL := https://images.shakenfist.com/testimages/uefi-latency-guest.qcow2
# Pinned so a substituted or re-cut image is a plain checksum failure
# rather than a guest that boots strangely. The image has been
# byte-identical since 2025-05-27; when it is deliberately regenerated
# this line moves with it, and until it does the rdp-smoke lane fails
# with a mismatch.
QEMU_TEST_IMAGE_SHA256 := 19303459a1dca66f880e26518155f842ff09b0a1a28f7bb9a73a5f2fef0c1c7e
OVMF_CODE := /usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS := /usr/share/OVMF/OVMF_VARS_4M.fd
QEMU_VARS_COPY := /tmp/ryll-test-ovmf-vars.fd

# The RDP smoke lane (`make rdp-smoke`; see "The RDP smoke lane" in
# docs/ci.md). Its image carries QEMU, OVMF, Xvfb and FreeRDP so the
# devcontainer does not have to. The lane runs its own QEMU inside that
# container, on a port and paths of its own, never the test-qemu ones
# above. RDP_SMOKE_LOGS is where the driver's logs land; CI points it
# outside the checkout.
RDP_SMOKE_IMAGE := ryll-rdp-smoke
RDP_SMOKE_DIR := target/rdp-smoke
RDP_SMOKE_LOGS ?= $(RDP_SMOKE_DIR)/logs

# Desktop test guest, used for manual --web verification. Unlike the
# UEFI latency guest above this is a real XFCE desktop with
# spice-vdagent, an audio device and a cursor, which is what makes
# mouse mode, viewport resize, audio and cursor shape testable at all.
DESKTOP_IMAGE_URL := https://images.shakenfist.com/debian-xfce:13/latest.qcow2
DESKTOP_BASE_IMAGE := testdata/debian-xfce-13.qcow2
DESKTOP_OVERLAY := testdata/debian-xfce-13-overlay.qcow2
DESKTOP_SEED := testdata/debian-xfce-13-seed.iso
DESKTOP_PASSWORD := ryll

# Detect user/group for permission-safe container builds
UID := $(shell id -u)
GID := $(shell id -g)

# Embed the current git SHA into the binary so a running ryll can
# identify which build it is. Computed once on the host (the
# devcontainer can't see the worktree's gitdir) and passed as an
# env var to ryll/build.rs. Falls back to "unknown" if git is
# unavailable. "-dirty" is appended when the working tree has
# uncommitted changes, so dogfooding a quick edit doesn't quietly
# masquerade as the last committed SHA.
RYLL_GIT_SHA := $(shell git rev-parse --short=8 HEAD 2>/dev/null)$(shell test -n "$$(git status --porcelain 2>/dev/null)" && echo -dirty)
RYLL_GIT_SHA := $(if $(RYLL_GIT_SHA),$(RYLL_GIT_SHA),unknown)

# Shared pieces of the devcontainer docker-run invocation.
# CARGO_BUILD_JOBS is forwarded only when set in the caller's
# environment, so parallelism can be bounded on small machines
# (docker omits the variable entirely when it is unset on the
# host). Targets append extra -e flags and the image name; a later
# -w flag overrides the default working directory. The workspace and
# cache mounts are split out because the offline compile takes them
# read-only; see the security model below.
DOCKER_BASE_ARGS := \
	-w /workspace \
	-u $(UID):$(GID) \
	-e HOME=/build \
	-e CARGO_BUILD_JOBS \
	-e RYLL_GATHERING_SOAK

# The checkout, writable in full: for the targets that compile nothing,
# for the three that compile with the network up anyway (see DOCKER_RUN),
# and for `lint-fix`, which has to write sources.
WORKSPACE_MOUNT_RW := -v "$(CURDIR)":/workspace
# The checkout read-only, with only target/ writable on top of it. The
# target/ bind mount needs its host directory to exist first -- docker
# cannot create a mountpoint inside a read-only mount -- which is what
# the target-dir prerequisite is for.
WORKSPACE_MOUNT_RO := \
	-v "$(CURDIR)":/workspace:ro \
	-v "$(CURDIR)/target":/workspace/target

# The detached fuzz workspace, and the two directories cargo-fuzz
# writes inside it. They are mounted writable over the read-only
# checkout exactly as target/ is, because `cargo fuzz run` saves its
# corpus and any crash reproducer there -- and the nightly lane reads
# the reproducers from these host paths, so they have to stay where
# they are rather than move under target/.
FUZZ_DIR := shakenfist-spice-protocol/fuzz
FUZZ_MOUNTS := \
	-v "$(CURDIR)/$(FUZZ_DIR)/corpus":/workspace/$(FUZZ_DIR)/corpus \
	-v "$(CURDIR)/$(FUZZ_DIR)/artifacts":/workspace/$(FUZZ_DIR)/artifacts

CACHE_MOUNTS := \
	-v "$(CARGO_CACHE_DIR)/registry":/build/.cargo/registry \
	-v "$(CARGO_CACHE_DIR)/git":/build/.cargo/git
CACHE_MOUNTS_RO := \
	-v "$(CARGO_CACHE_DIR)/registry":/build/.cargo/registry:ro \
	-v "$(CARGO_CACHE_DIR)/git":/build/.cargo/git:ro

# Networked invocation with a writable cache. Two groups use it. The
# ones that compile nothing: `fetch` and `lock` (which resolve and
# download only), `fuzz-fmt-check` and `fuzz-fmt` (`cargo fmt`, which
# rewrites sources but compiles nothing), and the packaging and smoke
# targets that run after a build (`deb`, `rpm`, `web-smoke`,
# `web-smoke-tls`), which repackage or run an already-built binary,
# and `fuzz-fetch`, which is `cargo fetch` against the detached fuzz
# workspace. And the one that does compile with the network up, and so
# executes build scripts unisolated: `publish-crates` -- see docs/ci.md
# for why it cannot be isolated. `ensure-cache`'s permission fix is not
# one of these: it needs a root container, so it writes its own docker
# run.
DOCKER_RUN := docker run --rm $(DOCKER_BASE_ARGS) $(WORKSPACE_MOUNT_RW) $(CACHE_MOUNTS)

# Offline invocation for every target that compiles crates. A build
# script (build.rs) runs arbitrary code at compile time for each
# dependency in the tree -- the supply-chain attack surface. Three
# defences:
#
# - --network none severs the network namespace, so a compromised
#   dependency cannot reach a C2 or exfiltrate secrets (its download
#   call fails and the build aborts loudly).
# - The cargo cache is mounted read-only, so a build script cannot
#   poison it for later runs.
# - The checkout is mounted read-only with only target/ writable. The
#   cache mount alone is not enough: the default cache, .cargo-cache,
#   lives inside the checkout, so a writable /workspace would let a
#   build script rewrite /workspace/.cargo-cache -- which cargo trusts
#   once a source is marked .cargo-ok, and which CI's cargo-cache
#   action then saves and carries forward through its prefix
#   restore-keys -- or plant core.fsmonitor or core.hooksPath in
#   /workspace/.git/config, which runs on the host, with network, the
#   next time anything there runs git: pre-commit's own `git diff`, or
#   a developer's `git status`.
#
# Crates must be pre-populated by `make fetch`, the one target allowed
# network, which every offline target below depends on. What a build
# script can still write is target/, so treat target/ as being exactly
# as trustworthy as the code that was compiled into it.
DOCKER_RUN_OFFLINE := docker run --rm --network none \
	$(DOCKER_BASE_ARGS) $(WORKSPACE_MOUNT_RO) $(CACHE_MOUNTS_RO)

# Offline, read-only cache, but a WRITABLE checkout: for `lint-fix`
# only, because rustfmt and `clippy --fix` rewrite sources in place,
# and clippy compiles the dependency tree to do it. Its build scripts
# therefore run with the whole checkout writable -- including .git and
# an in-checkout .cargo-cache -- so the protection above does not
# apply. Run `make lint-fix` only on code you trust; CI never runs it.
DOCKER_RUN_OFFLINE_RW := docker run --rm --network none \
	$(DOCKER_BASE_ARGS) $(WORKSPACE_MOUNT_RW) $(CACHE_MOUNTS_RO)

# Echo one variable's expansion, so a check can take a value from here
# instead of restating it. tools/check-offline-mount.sh reads
# DOCKER_RUN_OFFLINE and CARGO_CACHE_DIR this way: a check carrying its
# own copy of the mount flags would keep passing while the real ones
# changed, which is the silence it exists to close. Not in .PHONY,
# because it is a pattern rule.
print-%:
	@echo '$($*)'

.PHONY: all build release propose-release tag-release clean clean-testdata \
	devcontainer fuzz-devcontainer ensure-cache fetch lock target-dir \
	lint lint-fix test help \
	test-crates \
	deb rpm kasm-image web-smoke web-smoke-tls fuzz-fmt-check fuzz-fmt package-check publish-crates \
	fuzz-fetch fuzz-lock fuzz-dirs \
	test-qemu test-qemu-usb test-qemu-desktop test-qemu-stop test-k1-idle \
	macos-prereqs macos-build macos-release \
	build-tokio-console check-windows release-rdp rdp-smoke-image rdp-smoke \
	offline-mount-check deny deny-devcontainer

all: build

help:
	@echo "Ryll build targets:"
	@echo "  make fetch                  - Pre-download crates into the cargo cache"
	@echo "  make lock                   - Refresh Cargo.lock after a dependency change"
	@echo "  make build                  - Build debug version"
	@echo "  make release                - Build release version"
	@echo "  make propose-release X.Y.Z  - Branch, bump versions, push for PR review"
	@echo "  make tag-release X.Y.Z      - After PR merge: tag develop, trigger release"
	@echo "  make test                   - Run tests"
	@echo "  make test-crates            - Run each published crate's tests standalone"
	@echo "  make lint                   - Run rustfmt and clippy checks"
	@echo "  make lint-fix               - Run rustfmt and clippy with auto-fix"
	@echo "  make check-windows          - Cross-check the Windows (gnu) target"
	@echo "  make package-check          - Package and verify every crate as crates.io would"
	@echo "  make deb                    - Package the release binary as a .deb"
	@echo "  make rpm                    - Package the release binary as an .rpm"
	@echo "  make kasm-image             - Build a Kasm Workspaces image from the .deb"
	@echo "  make web-smoke              - Smoke-test ryll --web (plain HTTP)"
	@echo "  make web-smoke-tls          - Smoke-test ryll --web (TLS)"
	@echo "  make release-rdp            - Build release ryll with the rdp feature"
	@echo "  make rdp-smoke-image        - Build the RDP smoke lane's image (QEMU, Xvfb, FreeRDP)"
	@echo "  make rdp-smoke              - Run the RDP smoke lane: FreeRDP against the UEFI guest"
	@echo "  make devcontainer           - Build the development container"
	@echo "  make fuzz-devcontainer      - Build the fuzzing container (nightly + cargo-fuzz)"
	@echo "  make fuzz-fetch             - Pre-download the detached fuzz workspace's crates"
	@echo "  make fuzz-lock              - Refresh the detached fuzz workspace's Cargo.lock"
	@echo "  make fuzz-fmt-check         - Format-check the detached fuzz workspace"
	@echo "  make fuzz-fmt               - Reformat the detached fuzz workspace"
	@echo "  make fuzz-build-TARGET      - Build one cargo-fuzz target"
	@echo "  make fuzz-smoke-TARGET      - Smoke-run one cargo-fuzz target (~30s)"
	@echo "  make deny                   - Run cargo-deny's licence, ban and advisory policy"
	@echo "  make offline-mount-check    - Re-measure the read-only offline build mount"
	@echo "  make clean                  - Remove build artifacts"
	@echo ""
	@echo "macOS native (run on a Mac, not in the devcontainer):"
	@echo "  make macos-build            - Native debug build for the host Mac"
	@echo "  make macos-release          - Native release build for the host Mac"
	@echo ""
	@echo "Test SPICE server:"
	@echo "  make test-qemu              - Start a QEMU instance with SPICE on port $(QEMU_SPICE_PORT)"
	@echo "  make test-qemu-usb          - Same, with USB redirection enabled"
	@echo "  make test-qemu-desktop      - Start an XFCE desktop guest (vdagent, audio, cursor)"
	@echo "  make test-qemu-stop         - Stop the test QEMU instance"

# Build the devcontainer image. The base image is pulled through
# tools/docker-pull-retry.sh, which retries a pull that fails in transit
# and skips an image the local store already has: see "The base image
# pull is retried" in docs/ci.md.
devcontainer:
	tools/docker-pull-retry.sh $(DEVCONTAINER_DIR)/Dockerfile
	docker build -t $(RYLL_IMAGE) $(DEVCONTAINER_DIR)

# Refuse a symlinked cargo cache, for the same reason target-dir
# refuses a symlinked target/: .gitignore lists /.cargo-cache/ with a
# trailing slash, so a branch can commit a `.cargo-cache` symlink, and
# the default CARGO_CACHE is inside the checkout. `mkdir -p` follows
# one, and ensure-cache's root `chown -R /cache` follows it off the
# checkout and onto the host. Both recipes below use it: the directory
# rule does not run when the directories already exist, which is
# exactly the state a committed symlink arrives in.
REFUSE_CACHE_SYMLINK = \
	if [ -L "$(CARGO_CACHE)" ]; then \
		echo "$(CARGO_CACHE) is a symlink; refusing to create or chown through it" >&2; \
		exit 1; \
	fi

# Create cargo cache directories
$(CARGO_CACHE)/registry $(CARGO_CACHE)/git:
	@$(REFUSE_CACHE_SYMLINK)
	mkdir -p $@

# Ensure cargo cache directories are writable by the build user.
# A previous root-owned docker run can leave these owned by root.
ensure-cache: devcontainer $(CARGO_CACHE)/registry $(CARGO_CACHE)/git
	@$(REFUSE_CACHE_SYMLINK)
	@if [ ! -w "$(CARGO_CACHE)/registry" ] || [ ! -w "$(CARGO_CACHE)/git" ]; then \
		echo "Fixing cargo cache permissions..."; \
		docker run --rm \
			-v "$(CARGO_CACHE_DIR)":/cache \
			$(RYLL_IMAGE) \
			chown -R $(UID):$(GID) /cache; \
	fi

# Populate the cargo cache. This is the ONLY build target permitted
# network access. `cargo fetch` downloads every crate named in
# Cargo.lock but compiles nothing, so no build script runs here -- the
# untrusted code only executes later, offline, in the compile targets.
# --locked additionally refuses to proceed if Cargo.lock is stale.
fetch: ensure-cache
	$(DOCKER_RUN) $(RYLL_IMAGE) cargo fetch --locked

# Refresh Cargo.lock after editing a Cargo.toml. The only target
# allowed to write the lockfile: `fetch` passes --locked and every
# compile passes --frozen, so without this there is no in-devcontainer
# path to a lockfile update at all, and the first `make build` after
# adding or bumping a dependency fails at `fetch` with "the lock file
# needs to be updated but --locked was passed". Still runs no build
# script -- `cargo fetch` resolves and downloads, it does not compile.
lock: ensure-cache
	$(DOCKER_RUN) $(RYLL_IMAGE) cargo fetch

# Create target/ on the host so the offline targets can mount it
# writable over their read-only checkout. Refuse a symlink: target/ is
# gitignored only as a directory, so a branch can commit a `target`
# symlink, and mounting that writable would hand a build script
# whatever it points at -- .git, say -- and undo the read-only mount.
target-dir:
	@if [ -L target ]; then \
		echo "target is a symlink; refusing to mount it writable" >&2; \
		exit 1; \
	fi
	mkdir -p target

# Create the fuzz workspace's writable directories on the host, for the
# same reason as target-dir: docker cannot create a mountpoint inside a
# read-only mount. Symlinks are refused for the same reason too --
# fuzz/.gitignore lists `corpus/` and `artifacts/` with trailing
# slashes, so a branch can commit a `corpus` symlink, and mounting that
# writable would hand a fuzz target whatever it points at.
fuzz-dirs:
	@for directory in corpus artifacts; do \
		if [ -L "$(FUZZ_DIR)/$$directory" ]; then \
			echo "$(FUZZ_DIR)/$$directory is a symlink; refusing to mount it writable" >&2; \
			exit 1; \
		fi; \
	done
	mkdir -p $(FUZZ_DIR)/corpus $(FUZZ_DIR)/artifacts

# Build debug version
build: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		-e RYLL_GIT_SHA="$(RYLL_GIT_SHA)" \
		$(RYLL_IMAGE) \
		cargo build --frozen -p ryll

# Diagnostic-only build: compile ryll with the tokio-console
# feature on, plus RUSTFLAGS=--cfg tokio_unstable so tokio's
# instrumentation hooks are active. The resulting binary, when
# run with RYLL_TOKIO_CONSOLE=1, exposes a unix socket on
# 127.0.0.1:6669 that the `tokio-console` TUI viewer connects
# to. Used during the K1 hang investigation; will go away when
# the feature is removed.
build-tokio-console: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		-e RYLL_GIT_SHA="$(RYLL_GIT_SHA)" \
		-e RUSTFLAGS="--cfg tokio_unstable" \
		$(RYLL_IMAGE) \
		cargo build --frozen -p ryll --features tokio-console

# Build release version. Without ryll's default-off `rdp` feature:
# the --rdp mode is not in release builds yet.
release: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		-e RYLL_GIT_SHA="$(RYLL_GIT_SHA)" \
		$(RYLL_IMAGE) \
		cargo build --release --frozen -p ryll

# Build release ryll with the default-off `rdp` feature, for the RDP
# smoke lane. Offline and read-only, as `release` is. The binary is
# copied out of target/release, which this build shares with `release`
# so the dependencies compile once, so that a later `make release`
# (which leaves `rdp` off) cannot swap it under the lane.
release-rdp: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		-e RYLL_GIT_SHA="$(RYLL_GIT_SHA)" \
		$(RYLL_IMAGE) \
		sh -c "cargo build --release --frozen -p ryll --features rdp && \
			mkdir -p $(RDP_SMOKE_DIR) && cp target/release/ryll $(RDP_SMOKE_DIR)/ryll"

# Cheap smoke-tier proxy for the Windows builds that run in the merge
# tier: `cargo check` against the gnu triple, which mingw-w64 lets us
# cross-compile from Linux. The msvc triples CI actually builds
# cannot be cross-checked this way -- aws-lc-sys needs an MSVC
# toolchain to compile its vendored BoringSSL C sources -- but the
# gnu triple shares the cfg(windows)/windows-sys surface with msvc,
# so it catches the common case cheaply. The feature set matches the
# Windows matrix legs: the default features but `capture`, and not
# the default-off `rdp`. See docs/ci.md.
check-windows: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		$(RYLL_IMAGE) \
		cargo check --frozen --target x86_64-pc-windows-gnu --no-default-features \
			--features ryll/gui,ryll/audio -p ryll

# Cutting a release takes two steps so the version bump goes
# through review and the merge queue rather than landing directly
# on develop: the release gate only releases a commit the queue's
# CI run passed. See docs/releasing.md.
#
# First, `make propose-release X.Y.Z` creates a release-X.Y.Z
# branch off develop, bumps the workspace version, pushes the
# branch, and opens the pull request.
#
# Then, after the PR merges through the queue, `make tag-release
# X.Y.Z` tags the commit that merged it and pushes the tag, which
# triggers .github/workflows/release.yml.
#
# The second word of MAKECMDGOALS is the version; the no-op
# rules below catch X.Y.Z-shaped goals so make does not
# complain about "no rule to make target 0.1.4".
RELEASE_VERSION := $(word 2,$(MAKECMDGOALS))
propose-release:
	@if [ -z "$(RELEASE_VERSION)" ]; then \
		echo "usage: make propose-release X.Y.Z"; exit 1; \
	fi
	./tools/propose-release.sh $(RELEASE_VERSION)

tag-release:
	@if [ -z "$(RELEASE_VERSION)" ]; then \
		echo "usage: make tag-release X.Y.Z"; exit 1; \
	fi
	./tools/tag-release.sh $(RELEASE_VERSION)

# Absorb a version-shaped second word as a no-op target. This only
# matches X.Y.Z numeric forms, so typos in real targets still fail
# loudly.
ifneq ($(filter propose-release tag-release,$(MAKECMDGOALS)),)
$(RELEASE_VERSION):
	@:
endif

# Run tests. ryll's default-off `rdp` feature is turned on so the
# --rdp mode is compiled and its tests run; release builds leave it
# off. The renderer's default-off `harness` feature is turned on
# because the handler-allocation test needs it: cargo silently skips a
# target whose `required-features` are not enabled, so without this the
# gate would be absent from every run and nothing would say so.
test: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		$(RYLL_IMAGE) \
		cargo test --frozen --workspace --features shakenfist-spice-compression/encode,ryll/rdp,shakenfist-spice-renderer/harness

# Run each published library crate's tests in its own cargo
# resolution. `test` above is one invocation over the workspace, and
# cargo unifies features across an invocation, so a library crate's
# tests run there with whatever its siblings switch on rather than
# with the features a crates.io consumer gets. The script says which
# crates and which configurations, and why that difference has already
# hidden a real failure (#633, #634).
#
# Separate from `test` rather than folded into it: each resolution
# rebuilds the dependencies whose features differ, so this costs build
# time, and keeping it its own target (and its own CI step) means a
# failure here names the resolution rather than looking like a flaky
# workspace test.
test-crates: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		$(RYLL_IMAGE) \
		tools/test-crates-standalone.sh

# Run linting checks (rustfmt + clippy). The first clippy turns on
# ryll's default-off `rdp` feature, as `test` does, so the --rdp mode
# is linted. The second builds ryll with `digest-decode`, the only
# configuration in which the `ChannelEvent::DigestUpdated` match arm
# in ryll/src/app/events.rs is compiled at all: that arm is there so
# that a new ChannelEvent variant fails to compile rather than being
# silently ignored, which is only true if something builds it. `gui`
# is named rather than left to the default set because `mod app` is
# gated on it, so without it this lane compiles no arm at all. No
# ryll test or bench target has a `digest-decode` cfg and the first
# lane already covers every ryll target, so this one needs no
# --all-targets.
#
# The third clippy is the only lane that compiles ryll's
# `cfg(test)` code outside the default feature set. The two lanes
# above both build ryll with default features, and the
# `--no-default-features` builds elsewhere are `cargo check`
# without `--all-targets`, so they compile the binary and not its
# tests: #829 added a test calling a `gui`-gated module and nothing
# noticed. It builds no heavy codecs, so it costs little. Note that
# it catches a test that does not compile without the default
# features, not one that compiles there and then fails: nothing
# runs ryll's tests outside the default set.
#
# The rustdoc step denies broken intra-doc links only. Moving an item
# to another module leaves every `[`Thing`]` link to it unresolved,
# and nothing else here notices: two such links went unnoticed for a
# month while app.rs was split up. --document-private-items is
# load-bearing, since the links that broke were on private fields,
# which rustdoc otherwise never collects. Only this lint is denied,
# and for ryll and shakenfist-spice-renderer: the full warning set
# trips on four pre-existing unclosed-HTML-tag comments here, and
# widening to --workspace wants four `[32]`-shaped array links fixed
# in shakenfist-spice-usbredir and one `capabilities::`-prefixed link
# in shakenfist-spice-protocol first. The renderer crate was added
# because #831 landed a broken link there that this lane did not see,
# alongside six older ones; a crate whose links nothing checks
# accumulates them. The
# fourth clippy builds the encoders the way a server-role consumer
# does, with no decoders. The final step
# (tools/check-slim-renderer.sh) builds shakenfist-spice-renderer
# with no default features, feature by feature, and fails if a gated
# dependency (codecs, usb, webdav, audio output) leaks into that build.
lint: fetch target-dir
	$(DOCKER_RUN_OFFLINE) \
		$(RYLL_IMAGE) \
		sh -c "cargo fmt --all --check && cargo clippy --frozen --workspace --all-targets --features shakenfist-spice-compression/encode,ryll/rdp -- -D warnings && cargo clippy --frozen -p ryll --features gui,digest-decode -- -D warnings && cargo clippy --frozen -p ryll --no-default-features --all-targets -- -D warnings && RUSTDOCFLAGS=\"-D rustdoc::broken_intra_doc_links\" cargo doc --frozen --no-deps --document-private-items -p ryll -p shakenfist-spice-renderer && cargo clippy --frozen -p shakenfist-spice-compression --no-default-features --features encode -- -D warnings && tools/check-slim-renderer.sh"

# Run linting with auto-fix. The one offline target with a writable
# checkout, because rustfmt and `clippy --fix` rewrite sources; see
# DOCKER_RUN_OFFLINE_RW. Trusted code only.
lint-fix: fetch
	$(DOCKER_RUN_OFFLINE_RW) \
		$(RYLL_IMAGE) \
		sh -c "cargo fmt --all && cargo clippy --fix --frozen --allow-dirty --workspace --all-targets --features shakenfist-spice-compression/encode -- -D warnings"

# Package the release binary as a .deb. cargo-deb is baked into the
# devcontainer image; --no-build packages the binary produced by
# `make release`.
deb: release
	$(DOCKER_RUN) \
		$(RYLL_IMAGE) \
		cargo deb --no-build -p ryll

# Package the release binary as an .rpm.
rpm: release
	$(DOCKER_RUN) \
		$(RYLL_IMAGE) \
		cargo generate-rpm -p ryll

# Build a Kasm Workspaces image around the .deb. The build context is a
# staging directory holding only the Dockerfile, the startup script and
# the newest .deb, so the whole checkout (target/ included) is not sent
# to the docker daemon.
kasm-image: deb
	rm -rf $(KASM_STAGING)
	mkdir -p $(KASM_STAGING)
	cp tools/kasm/Dockerfile tools/kasm/custom_startup.sh $(KASM_STAGING)/
	cp "$$(ls -t target/debian/ryll_*.deb | head -n 1)" $(KASM_STAGING)/ryll.deb
	docker build -t $(KASM_IMAGE) $(KASM_STAGING)

# Smoke-test `ryll --web` startup/shutdown. Runs inside the
# devcontainer, which has the runtime libraries the binary links
# against (the self-hosted CI runners do not).
web-smoke: release
	$(DOCKER_RUN) \
		$(RYLL_IMAGE) \
		tools/web-smoke.sh target/release/ryll

web-smoke-tls: release
	$(DOCKER_RUN) \
		$(RYLL_IMAGE) \
		tools/web-smoke.sh --tls target/release/ryll

# The RDP smoke lane's image: Debian with QEMU, OVMF, Xvfb, FreeRDP,
# xdotool and xwd. The build context is its directory alone. Its base
# is pulled with the same retry as the devcontainer's.
rdp-smoke-image:
	tools/docker-pull-retry.sh tools/rdp-smoke/Dockerfile
	docker build -t $(RDP_SMOKE_IMAGE) tools/rdp-smoke

# Run the RDP smoke lane: tools/rdp-smoke.py, in the image above, drives
# FreeRDP against `ryll --rdp` against the UEFI latency guest, which it
# boots in its own QEMU. --network none: everything talks over the
# container's loopback, so nothing on this host's ports is touched.
# /dev/kvm is passed in, with its group, when the host has one; without
# it QEMU falls back to TCG. --init reaps whatever the driver leaves.
rdp-smoke: release-rdp rdp-smoke-image $(QEMU_TEST_IMAGE)
	mkdir -p "$(RDP_SMOKE_LOGS)"
	docker run --rm --init --network none \
		$$(test -c /dev/kvm && echo --device /dev/kvm --group-add $$(stat -c %g /dev/kvm)) \
		-u $(UID):$(GID) \
		-v "$(CURDIR)/tools/rdp-smoke.py":/smoke/rdp-smoke.py:ro \
		-v "$(CURDIR)/$(RDP_SMOKE_DIR)/ryll":/smoke/ryll:ro \
		-v "$(abspath $(QEMU_TEST_IMAGE))":/smoke/guest.qcow2:ro \
		-v "$(abspath $(RDP_SMOKE_LOGS))":/smoke/logs \
		$(RDP_SMOKE_IMAGE) \
		python3 /smoke/rdp-smoke.py --ryll /smoke/ryll --guest /smoke/guest.qcow2 --workdir /smoke/logs

# Build the fuzzing container: the base devcontainer plus the
# nightly toolchain and cargo-fuzz.
fuzz-devcontainer: devcontainer
	docker build -t $(RYLL_FUZZ_IMAGE) \
		-f $(DEVCONTAINER_DIR)/fuzz/Dockerfile $(DEVCONTAINER_DIR)/fuzz

# The fuzz crate is a detached workspace (see fuzz/Cargo.toml's
# `[workspace]` table), so the top-level `make lint` does not reach
# it. Format-check it here.
fuzz-fmt-check: ensure-cache fuzz-devcontainer
	$(DOCKER_RUN) \
		-w /workspace/shakenfist-spice-protocol/fuzz \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fmt --check

# The fix for the above. The nightly files an issue naming this target
# when the format check fails, so it has to exist: the alternative is an
# issue that tells a human to reconstruct the docker invocation.
fuzz-fmt: ensure-cache fuzz-devcontainer
	$(DOCKER_RUN) \
		-w /workspace/shakenfist-spice-protocol/fuzz \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fmt

# Populate the cargo cache for the detached fuzz workspace. The main
# `fetch` does not reach it -- see fuzz/Cargo.toml's `[workspace]`
# table -- which is why the two targets below used to compile with the
# network up, executing every build.rs in that tree unisolated on every
# merge-group entry. Like `fetch`: network, writable cache, compiles
# nothing, so no build script runs here.
fuzz-fetch: ensure-cache fuzz-devcontainer
	$(DOCKER_RUN) \
		-w /workspace/$(FUZZ_DIR) \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fetch --locked

# Refresh the detached fuzz workspace's Cargo.lock after editing
# fuzz/Cargo.toml. What `lock` is for the main workspace, and needed for
# the same reason it is: `fuzz-fetch` passes --locked and the build
# targets run with CARGO_NET_OFFLINE, so without this there is no
# in-container path to a lockfile update and the first `make
# fuzz-build-%` after a dependency change fails at `fuzz-fetch` with
# "the lock file needs to be updated but --locked was passed". `lock`
# itself does not reach here: this crate detaches from the parent
# workspace (see fuzz/Cargo.toml's `[workspace]` table), so it resolves
# its own lockfile. Compiles nothing, so no build script runs -- `cargo
# fetch` resolves and downloads.
fuzz-lock: ensure-cache fuzz-devcontainer
	$(DOCKER_RUN) \
		-w /workspace/$(FUZZ_DIR) \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fetch

# Build one cargo-fuzz target, e.g. `make fuzz-build-fuzz_link_mess_parse`.
#
# Offline, like every other target that compiles: --network none, the
# cargo cache read-only, and the checkout read-only with only target/
# and the fuzz workspace's corpus/ and artifacts/ writable. The build
# output goes to target/fuzz, since the default (fuzz/target) is inside
# the read-only mount.
#
# cargo-fuzz has no --frozen to pass on, so being frozen is split in
# two: `fuzz-fetch` resolves with --locked, and CARGO_NET_OFFLINE makes
# a build that wants to resolve anything more fail by name rather than
# by timing out against a severed network.
fuzz-build-%: fuzz-fetch target-dir fuzz-dirs
	$(DOCKER_RUN_OFFLINE) $(FUZZ_MOUNTS) \
		-e CARGO_NET_OFFLINE=true \
		-w /workspace/$(FUZZ_DIR) \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fuzz build --target-dir /workspace/target/fuzz $*

# Smoke-run one cargo-fuzz target for a bounded time. This is a
# build-and-doesn't-panic gate, not a real fuzz campaign — long
# coverage-guided fuzzing is tracked in shakenfist/ryll#135.
#
# Both memory ceilings are named rather than inherited, and the one that
# does the work is -malloc_limit_mb. It hooks the allocator and fails on
# the *request*, so it catches a server-chosen length reaching something
# like `vec![0i16; 0xffffffff]` -- an 8 GiB zeroed allocation asked for
# by a fourteen-byte message, which is the shape of the bug this lane
# exists to catch. -rss_limit_mb cannot: Linux overcommits and zero
# pages are lazy, so a process that never touches those pages has an RSS
# that never rises and an RSS ceiling that never fires.
#
# 1 GiB for the malloc limit, because the largest single allocation this
# tree deliberately permits is one decoded image at
# `limits::MAX_IMAGE_PIXELS` of RGBA, 256 MiB (see
# shakenfist-spice-compression/src/limits.rs), and a handler target can
# reach that from a small message by declaring large dimensions. 4x
# headroom above it keeps that legitimate path from aborting the
# nightly, and it still leaves the 8 GiB request above 8x clear of the
# ceiling, so the bug this is for aborts and anything larger does too.
#
# 4 GiB for the RSS limit, raised from libFuzzer's default 2048, because
# the handler target can hold a surface set (`MAX_TOTAL_SURFACE_PIXELS`,
# 512 MiB of RGBA) plus an image cache plus AddressSanitizer's own
# redzones and shadow, and a ceiling tight enough to be interesting
# there is a ceiling loose enough to be flaky. RSS is not the guard
# here; it is a backstop against a leak that the malloc limit, which is
# per request, would not notice.
#
# These apply to all twelve targets, the parser ones included. For a
# target that allocates nothing large this is documentation rather than a
# constraint; none of them comes near either figure.
fuzz-smoke-%: fuzz-fetch target-dir fuzz-dirs
	$(DOCKER_RUN_OFFLINE) $(FUZZ_MOUNTS) \
		-e CARGO_NET_OFFLINE=true \
		-w /workspace/$(FUZZ_DIR) \
		$(RYLL_FUZZ_IMAGE) \
		cargo +nightly fuzz run --target-dir /workspace/target/fuzz $* \
		-- -max_total_time=30 -runs=100000 \
		-rss_limit_mb=4096 -malloc_limit_mb=1024

# Build the cargo-deny container: the base devcontainer plus
# cargo-deny.
deny-devcontainer: devcontainer
	docker build -t $(RYLL_DENY_IMAGE) \
		-f $(DEVCONTAINER_DIR)/deny/Dockerfile $(DEVCONTAINER_DIR)/deny

# Run the licence, ban and advisory policy in deny.toml, as CI's
# `cargo deny` job does, with the same --all-features. Without this a
# dependency change could only be checked by pushing it: the policy
# lives in this repository but the binary that reads it lived only in
# a CI action.
#
# Networked, so DOCKER_RUN rather than DOCKER_RUN_OFFLINE: cargo-deny
# clones the advisory database. It compiles nothing -- it reads
# Cargo.lock and the manifests -- so no build script runs here, which
# is why network access is not the exposure docs/ci.md's "Build
# network isolation" section is about. The database is re-fetched each
# run, as CI's action also does, which is most of the time the target
# takes.
#
# `--all-features` goes before `check`: it is a global flag, and
# cargo-deny reads it after the subcommand as a positional WHICH
# value ("to pass '--all-features' as a value, use '-- --all-features'").
# The CI action composes the same two parts from its `command` and
# `arguments` inputs.
deny: ensure-cache deny-devcontainer
	$(DOCKER_RUN) $(RYLL_DENY_IMAGE) cargo deny --all-features check

# Assert that the offline build mount is still read-only where it has to
# be: that a container started with DOCKER_RUN_OFFLINE's flags cannot
# write .git/, the in-checkout cargo cache, the cache cargo reads or a
# source file, that it *can* write target/, and that target-dir still
# refuses a symlink. docs/ci.md's "Build network isolation" section
# records the measurement that justified the mount; this re-takes it.
#
# Depends on target-dir and the cache directories rather than on
# ensure-cache, which would build the devcontainer: the probe runs in a
# plain debian:13 and needs the mountpoints to exist, nothing more.
offline-mount-check: target-dir $(CARGO_CACHE)/registry $(CARGO_CACHE)/git
	tools/check-offline-mount.sh

# Package every workspace crate the way `cargo publish` would, and
# build each one from its tarball, without uploading anything. A
# release publishes the crates one at a time and crates.io cannot take
# a publish back, so a crate that fails cargo's checks after its
# dependencies are already up leaves a half-published release; v0.1.6
# stopped that way at the renderer (a dependency with no version).
# `--workspace` packages the crates together, so each dependent is
# verified against its siblings' packages rather than against whatever
# crates.io holds. Offline and read-only like every other compile; see
# tools/package-check-verify.sh for the one writable directory it
# needs.
package-check: fetch target-dir
	$(DOCKER_RUN_OFFLINE) $(RYLL_IMAGE) tools/package-check-verify.sh

# Publish all workspace crates to crates.io in dependency order.
# Requires CARGO_REGISTRY_TOKEN in the environment; used by the
# release workflow, after its build-linux job has run package-check.
publish-crates: ensure-cache
	$(DOCKER_RUN) \
		-e CARGO_REGISTRY_TOKEN \
		$(RYLL_IMAGE) \
		tools/publish-crates.sh

# Native macOS build. Run this on a Mac — the devcontainer can't
# produce a binary that talks to the host window server, and ryll
# is a GUI app. Mirrors the CI matrix in
# .github/workflows/{ci,release}.yml: same
# MACOSX_DEPLOYMENT_TARGET, same CMAKE_POLICY_VERSION_MINIMUM
# (audiopus_sys source-builds libopus and the bundled CMakeLists
# uses a pre-3.5 cmake_minimum_required which CMake 4.x rejects
# without this override).
macos-prereqs:
	@if [ "$$(uname -s)" != "Darwin" ]; then \
		echo "error: macOS targets must run on macOS (uname -s says $$(uname -s))."; \
		echo "       use 'make build' / 'make release' for the Linux devcontainer."; \
		exit 1; \
	fi
	@missing=""; \
	for tool in cargo cmake pkg-config; do \
		if ! command -v $$tool >/dev/null 2>&1; then \
			missing="$$missing $$tool"; \
		fi; \
	done; \
	if [ -n "$$missing" ]; then \
		echo "error: missing required tool(s):$$missing"; \
		echo ""; \
		echo "  install with:"; \
		echo "    brew install cmake pkg-config"; \
		echo "    brew install rustup-init && rustup-init -y    # if cargo missing"; \
		echo ""; \
		echo "  cmake is needed because audiopus_sys source-builds libopus."; \
		echo "  pkg-config lets the build find system libraries cleanly."; \
		exit 1; \
	fi

macos-build: macos-prereqs
	MACOSX_DEPLOYMENT_TARGET=14.0 \
	CMAKE_POLICY_VERSION_MINIMUM=3.5 \
		cargo build -p ryll
	@echo ""
	@echo "Built debug binary: target/debug/ryll"

macos-release: macos-prereqs
	MACOSX_DEPLOYMENT_TARGET=14.0 \
	CMAKE_POLICY_VERSION_MINIMUM=3.5 \
		cargo build --release -p ryll
	@echo ""
	@echo "Built release binary: target/release/ryll"

# Clean build artifacts.
#
# The cargo cache is only removed when it lives inside the checkout.
# CARGO_CACHE may point at a shared directory that outlives this
# checkout (see its comment at the top of this file), and `clean` has
# no business deleting that. An empty CARGO_CACHE is rejected at parse
# time, so this recipe only has to decide in-tree versus out-of-tree.
#
# The fuzz crate is its own workspace. `fuzz-build-%` and
# `fuzz-smoke-%` send its build output to target/fuzz, which the first
# line removes, because cargo-fuzz's default (fuzz/target) is inside
# the read-only mount they compile under; the second line removes that
# default anyway, for a tree built before that change and for a
# `cargo fuzz` run by hand from inside the workspace. The workspace's
# corpus/ and artifacts/ are kept either way: they are fuzzing results
# (an artifact is a crash reproducer), not build output.
clean:
	rm -rf target/
	rm -rf $(FUZZ_DIR)/target/
	@case "$(CARGO_CACHE_DIR)/" in \
		"$(CURDIR)"/?*) rm -rf "$(CARGO_CACHE_DIR)/" ;; \
		*) echo "Kept $(CARGO_CACHE_DIR) (not below $(CURDIR); delete by hand)" ;; \
	esac

# Clean test data files
clean-testdata:
	rm -f testdata/usb-test.raw
	rm -f $(QEMU_TEST_IMAGE) $(QEMU_TEST_IMAGE).tmp
	rm -f $(DESKTOP_OVERLAY) $(DESKTOP_SEED)
	rm -f $(DESKTOP_OVERLAY:.qcow2=-ovmf-vars.fd)
	rm -f $(DESKTOP_BASE_IMAGE).tmp
	@echo "Kept $(DESKTOP_BASE_IMAGE) (delete by hand to re-download ~770MB)"

# Clean devcontainer image
clean-devcontainer:
	docker rmi -f $(RYLL_IMAGE) 2>/dev/null || true

# Download the UEFI latency test image.
#
# Download to a temporary name, verify the digest, and rename on
# success -- the same shape as the desktop image below, and for the
# same two reasons. Without --fail, curl writes an HTTP error page to
# the target and exits 0; without the rename, an interrupted transfer
# leaves a truncated file that make then treats as up to date. Either
# one boots as the guest, and the rdp-smoke lane boots this image
# nightly and unattended, so either turns into a confusing lane
# failure that persists until the file is deleted from the runner --
# which `make clean-testdata` now does.
#
# A copy already on a runner is not re-verified: make runs this rule
# only when the file is missing.
$(QEMU_TEST_IMAGE):
	mkdir -p testdata
	curl -fL -o $(QEMU_TEST_IMAGE).tmp $(QEMU_TEST_IMAGE_URL)
	echo "$(QEMU_TEST_IMAGE_SHA256)  $(QEMU_TEST_IMAGE).tmp" | sha256sum -c -
	mv $(QEMU_TEST_IMAGE).tmp $(QEMU_TEST_IMAGE)

# Start a test QEMU instance with SPICE enabled, booting the UEFI latency
# guest. Keystrokes change the screen colour, useful for latency testing.
# Connect with: ryll --direct localhost:$(QEMU_SPICE_PORT)
test-qemu: test-qemu-stop $(QEMU_TEST_IMAGE)
	cp $(OVMF_VARS) $(QEMU_VARS_COPY)
	qemu-system-x86_64 \
		-display none \
		-machine q35 \
		-m 128 \
		-drive if=pflash,format=raw,readonly=on,file=$(OVMF_CODE) \
		-drive if=pflash,format=raw,file=$(QEMU_VARS_COPY) \
		-drive file=$(QEMU_TEST_IMAGE),format=qcow2,if=virtio \
		-vga qxl \
		-spice port=$(QEMU_SPICE_PORT),disable-ticketing=on \
		-qmp unix:$(QEMU_QMP_SOCKET),server=on,wait=off \
		-daemonize \
		-pidfile $(QEMU_PID_FILE)
	@echo "QEMU SPICE server running on port $(QEMU_SPICE_PORT) (PID $$(cat $(QEMU_PID_FILE)))"
	@echo "Connect with: ryll --direct localhost:$(QEMU_SPICE_PORT)"
	@echo "QMP socket:   $(QEMU_QMP_SOCKET) (used by tools/web-soak.sh)"

# Stop the test QEMU instance
test-qemu-stop:
	@if [ -f $(QEMU_PID_FILE) ]; then \
		kill $$(cat $(QEMU_PID_FILE)) 2>/dev/null || true; \
		rm -f $(QEMU_PID_FILE) $(QEMU_QMP_SOCKET); \
		echo "Stopped test QEMU instance"; \
	fi
	@rm -f $(QEMU_VARS_COPY)

# Download the XFCE desktop test image (~770MB, cached in testdata/).
#
# Download to a temporary name and rename on success. Without --fail,
# curl writes an HTTP error page to the target and exits 0; without
# the rename, an interrupted transfer leaves a truncated file that
# make then treats as up to date. At 770MB neither is hypothetical.
$(DESKTOP_BASE_IMAGE):
	mkdir -p testdata
	curl -fL -o $(DESKTOP_BASE_IMAGE).tmp $(DESKTOP_IMAGE_URL)
	mv $(DESKTOP_BASE_IMAGE).tmp $(DESKTOP_BASE_IMAGE)

# Build the cloud-init seed ISO that gives the guest a password and
# saves it from waiting out cloud-init's datasource search.
#
# Depends on the Makefile as well as the script, because
# DESKTOP_PASSWORD is defined here: without it, changing the password
# left the old seed in place and the login this target prints was
# wrong.
$(DESKTOP_SEED): tools/make-cloud-seed.sh Makefile
	./tools/make-cloud-seed.sh --output $(DESKTOP_SEED) \
		--password $(DESKTOP_PASSWORD)

# Start the XFCE desktop test guest: SPICE, vdagent, audio and
# networking, which together make video, audio, keyboard, mouse,
# cursor and viewport resize all testable from a browser.
#
# Runs from a fresh qcow2 overlay each time, so the base image stays
# pristine and every run starts from the same state. Connect with
# `ryll --web --direct localhost:$(QEMU_SPICE_PORT)`; see
# docs/development.md for the manual verification checklist.
test-qemu-desktop: test-qemu-stop $(DESKTOP_BASE_IMAGE) $(DESKTOP_SEED)
	rm -f $(DESKTOP_OVERLAY)
	qemu-img create -q -f qcow2 -F qcow2 \
		-b $(notdir $(DESKTOP_BASE_IMAGE)) $(DESKTOP_OVERLAY)
	./tools/start-desktop-qemu.sh \
		--qcow2 $(DESKTOP_OVERLAY) \
		--seed $(DESKTOP_SEED) \
		--ovmf-code $(OVMF_CODE) \
		--ovmf-vars $(OVMF_VARS) \
		--spice-port $(QEMU_SPICE_PORT) \
		--pid-file $(QEMU_PID_FILE) \
		--qmp $(QEMU_QMP_SOCKET)
	@echo "Connect with: ryll --web --direct localhost:$(QEMU_SPICE_PORT)"
	@echo "Guest login: debian / $(DESKTOP_PASSWORD) (xfce autologins)"

# Long-idle regression test for K1 (main-channel-wedge). Requires a
# SPICE server reachable at $(HOST_PORT) — typically start one with
# `make test-qemu` first. Default idle window is 540s (~9 min, well
# past the historical T+466s wedge threshold). See
# tools/test-k1-idle.sh for the full assertion set.
test-k1-idle:
	./tools/test-k1-idle.sh

# Create a test RAW image for USB disk passthrough
testdata/usb-test.raw:
	mkdir -p testdata
	dd if=/dev/zero of=$@ bs=1M count=64 2>/dev/null
	@echo "Created 64MB test image: $@"

# Start a test QEMU instance with SPICE and USB redirection enabled.
# Connect with: ryll --direct localhost:$(QEMU_SPICE_PORT) --usb-disk testdata/usb-test.raw
test-qemu-usb: test-qemu-stop $(QEMU_TEST_IMAGE) testdata/usb-test.raw
	cp $(OVMF_VARS) $(QEMU_VARS_COPY)
	qemu-system-x86_64 \
		-display none \
		-machine q35 \
		-m 256 \
		-drive if=pflash,format=raw,readonly=on,file=$(OVMF_CODE) \
		-drive if=pflash,format=raw,file=$(QEMU_VARS_COPY) \
		-drive file=$(QEMU_TEST_IMAGE),format=qcow2,if=virtio \
		-vga qxl \
		-spice port=$(QEMU_SPICE_PORT),disable-ticketing=on \
		-device qemu-xhci,id=xhci \
		-chardev spicevmc,id=usbredir1,name=usbredir \
		-device usb-redir,chardev=usbredir1,id=redir1 \
		-daemonize \
		-pidfile $(QEMU_PID_FILE)
	@echo "QEMU SPICE+USB server on port $(QEMU_SPICE_PORT) (PID $$(cat $(QEMU_PID_FILE)))"
	@echo "Connect: ryll --direct localhost:$(QEMU_SPICE_PORT) --usb-disk testdata/usb-test.raw"

# Start a test QEMU instance with SPICE and WebDAV folder sharing enabled.
# Connect with: ryll --direct localhost:$(QEMU_SPICE_PORT) --share-dir /tmp/test-share
test-qemu-webdav: test-qemu-stop $(QEMU_TEST_IMAGE)
	cp $(OVMF_VARS) $(QEMU_VARS_COPY)
	qemu-system-x86_64 \
		-display none \
		-machine q35 \
		-m 256 \
		-drive if=pflash,format=raw,readonly=on,file=$(OVMF_CODE) \
		-drive if=pflash,format=raw,file=$(QEMU_VARS_COPY) \
		-drive file=$(QEMU_TEST_IMAGE),format=qcow2,if=virtio \
		-vga qxl \
		-spice port=$(QEMU_SPICE_PORT),disable-ticketing=on \
		-device virtio-serial-pci,id=virtio-serial0 \
		-chardev spiceport,name=org.spice-space.webdav.0,id=webdav0 \
		-device virtserialport,chardev=webdav0,name=org.spice-space.webdav.0 \
		-daemonize \
		-pidfile $(QEMU_PID_FILE)
	@echo "QEMU SPICE+WebDAV server on port $(QEMU_SPICE_PORT) (PID $$(cat $(QEMU_PID_FILE)))"
	@echo "Connect: ryll --direct localhost:$(QEMU_SPICE_PORT) --share-dir /tmp/test-share"
