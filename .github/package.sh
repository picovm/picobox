#!/bin/sh
# .github/package.sh [dir], run by release.yml on a tag (and by hand, to
# dry-run a release): the crates a registry takes (picobox-abi, picobox-image,
# picobox-vmm, picobox-runtime, picobox-oci, picobox)
# staged in a new workspace under dir (outside this repository; a new
# temporary one by default) and packaged there, each built from its package
# on stable Rust. A registry builds no artifact dependency and no nightly
# code, so picobox-runtime's package carries the kernel and init as this
# repository's build makes them, with its commit (its build.rs reads
# prebuilt/); the kernel and init are not published. Then the staged build
# is checked against the repository's: the same flat kernel, symbols,
# digest, init and commit, and `cargo install picobox` installing both
# commands. Needs jq, rustup's stable toolchain and a clean tree.
# Publishing would be `cargo publish --workspace` in the staged workspace.
set -e
dir=${1:-$(mktemp -d)}
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)
# Inside a repository, cargo would package git's files and read its
# .cargo/config.toml.
if git -C "$dir" rev-parse 2>/dev/null; then
	echo "$0: $dir is in a git repository" >&2 && exit 1
fi
cd "$(dirname "$0")/.."
# A new one each time: cargo keeps a package's unpacked sources by the
# path of the registry it made for them, so a staged workspace used again
# could be verified from old sources.
stage=$(mktemp -d "$dir/stage.XXXXXX")
crates="picobox-abi picobox-image picobox-vmm picobox-runtime picobox-oci picobox"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
# A path dependency with a version, as a registry needs.
versioned="s|^\(picobox-[a-z]*\) = { path = \"\([^\"]*\)\" }|\1 = { path = \"\2\", version = \"$version\" }|"

# The commands as the repository builds them; cargo's messages name the
# kernel's and init's files and give the runtime's build script's out dir
# and environment.
cargo build --release --locked -p picobox --bins --message-format=json >"$dir/repo.json"
artifact() { # name, in the repository's build
	jq -r "select(.reason == \"compiler-artifact\" and .target.name == \"$1\") | .executable" "$dir/repo.json"
}
built() { # messages, jq path: of picobox-runtime's build script's run
	jq -r "select(.reason == \"build-script-executed\" and (.package_id | test(\"/picobox-runtime#\"))) | $2" "$1"
}
commit=$("$(artifact pbox)" --version)
case $commit in
*-dirty) echo "$0: commit the tree first ($commit)" >&2 && exit 1 ;;
esac

cp -r $crates README.md LICENSE Cargo.lock "$stage"
# The workspace's manifest without what stable refuses (profile rustflags,
# the repository's builds' alone) and with what a registry needs (publish,
# versions); the profiles' panic setting is the one they keep, in the
# workspace's and in picobox's own, which `cargo install picobox` reads
# (a package's profile counts only where it is the root).
abort='[profile.release]\npanic = "abort"\n'
sed -e '/^cargo-features/d' -e '/^default-members/d' -e '/^\[profile/,$d' \
	-e 's/^publish = false/publish = true/' -e "$versioned" \
	-e "s/^members = .*/members = [$(printf '"%s", ' $crates)]/" \
	Cargo.toml >"$stage/Cargo.toml"
printf "$abort" >>"$stage/Cargo.toml"
for crate in picobox-runtime picobox-oci picobox; do
	sed -i -e '/artifact = /d' -e "$versioned" "$stage/$crate/Cargo.toml"
done
printf "\n$abort" >>"$stage/picobox/Cargo.toml"
prebuilt=$stage/picobox-runtime/prebuilt
mkdir "$prebuilt"
cp "$(artifact picobox-kernel)" "$prebuilt/picobox-kernel"
cp "$(artifact picobox-init)" "$prebuilt/pbox-init"
echo "${commit#pbox }" >"$prebuilt/commit"

cd "$stage"
export CARGO_TARGET_DIR="$stage/target"
cargo +stable package --workspace
ls -l target/package/*.crate
cargo +stable build --release -p picobox --bins --message-format=json >"$dir/stage.json"
repo=$(built "$dir/repo.json" .out_dir)
staged=$(built "$dir/stage.json" .out_dir)
cmp "$repo/picobox-kernel.bin" "$staged/picobox-kernel.bin"
cmp "$repo/picobox-kernel.symbols.rs" "$staged/picobox-kernel.symbols.rs"
digest='.env[] | select(.[0] == "PICOBOX_KERNEL_DIGEST") | .[1]'
repo_digest=$(built "$dir/repo.json" "$digest")
test -n "$repo_digest" && test "$repo_digest" = "$(built "$dir/stage.json" "$digest")"
init='.env[] | select(.[0] == "CARGO_BIN_FILE_PICOBOX_INIT") | .[1]'
cmp "$(artifact picobox-init)" "$(built "$dir/stage.json" "$init")"
# What `cargo install picobox` puts in place, from the staged sources (the
# packages' own, which `cargo package` built) and this build.
cargo +stable install --quiet --offline --locked --path picobox --root "$dir/install"
test "$("$dir/install/bin/pbox" --version)" = "$commit"
test -x "$dir/install/bin/pbox-oci"
echo "packaged in $stage/target/package; installed: $(ls "$dir/install/bin")"
