_default:
    @just --choose

[doc("Format all code and sort Cargo.toml files")]
format:
    cargo +nightly fmt --all
    cargo sort > /dev/null 2>&1
    cargo sort-derives
    just --fmt --unstable

[doc("Run all checks including type checking, linting, and typo checking")]
check: format
    typos **/*.rs
    cargo machete
    cargo check --locked --all --quiet
    cargo clippy --locked --quiet --all-targets -- -D warnings

[doc("Fix lint warnings automatically (safely)")]
fix: format
    code=0; cargo machete --fix --with-metadata || code=$?; case $code in 0|1) exit 0;; *) exit 1;; esac
    cargo clippy --locked --fix --allow-dirty --allow-staged --quiet

[doc("Run all tests")]
test: check
    cargo test --locked

[doc("Record the demo GIF from a fresh release build")]
demo:
    cargo build --release --locked --quiet
    vhs assets/demo.tape

[doc("Bump the version (from commits, or e.g. 0.5.0-rc.1), update CHANGELOG.md, commit, push main")]
[group("release")]
release VERSION="": test
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "$(jj diff --summary)" ]; then
        echo "The working copy has changes. Commit them first." >&2
        exit 1
    fi
    jj git fetch --quiet
    if [ -n "$(jj log -r "main@origin ~ ::@" --no-graph -T commit_id)" ]; then
        echo "main has new commits on GitHub. Run: jj rebase -b @ -d main@origin" >&2
        exit 1
    fi
    version="{{ VERSION }}"
    if [ -z "$version" ]; then version=$(jj-release next-version); fi
    version="${version#v}"
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "Not a version: '$version'" >&2; exit 1; }
    read -rp "Release v$version? [y/N] " yn
    [ "$yn" = "y" ] || { echo "Aborting."; exit 1; }
    notes=$(jj-release changelog | sed "1,/^## /s/^## \[[^]]*\]/## [$version]/")
    sed -i "0,/^version = \".*\"/s//version = \"$version\"/" Cargo.toml
    cargo update --workspace --quiet
    # Prereleases leave their notes to the stable version.
    case "$version" in
        *-*) ;;
        *)
            # The new section goes above the newest one, below the header.
            {
                sed '/^## \[/,$d' CHANGELOG.md
                printf '%s\n\n' "$notes"
                sed -n '/^## \[/,$p' CHANGELOG.md
            } > CHANGELOG.md.new
            mv CHANGELOG.md.new CHANGELOG.md
            typos CHANGELOG.md
            ;;
    esac
    cargo publish --dry-run --locked --allow-dirty
    jj commit -m "chore: release v$version"
    jj bookmark set main -r @-
    jj git push --bookmark main
    echo "Pushed main. Once CI passes, run: just tag"

[doc("Once main's CI has passed, publish it to crates.io and push its tag (starts the release and packaging workflows)")]
[group("release")]
tag:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "$(jj diff --from main --to @ --summary)" ]; then
        echo "The working copy differs from main. Run: jj new main" >&2
        exit 1
    fi
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
    commit=$(jj log -r main --no-graph -T commit_id)
    ci=$(gh run list --workflow ci.yml --commit "$commit" --json status,conclusion \
        --jq '.[0] // empty | "\(.status) \(.conclusion)"')
    if [ "$ci" != "completed success" ]; then
        echo "CI on main (${commit:0:8}) is '${ci:-not started}', not 'completed success'." >&2
        exit 1
    fi
    if [ -n "$(jj tag list "v$version" 2>/dev/null)" ] && [ -z "$(jj log -r "main & tags(exact:\"v$version\")" --no-graph -T commit_id)" ]; then
        echo "v$version is already the tag of another commit. Run: just release" >&2
        exit 1
    fi
    # Already there (a run after a failed push): only the tag is left to do.
    status=$(curl -s -o /dev/null -w '%{http_code}' -A gq-release "https://crates.io/api/v1/crates/gq/$version")
    if [ "$status" != 200 ]; then cargo publish --locked; fi
    if [ -z "$(jj tag list "v$version" 2>/dev/null)" ]; then jj tag set "v$version" -r main; fi
    jj git push --tag "v$version"
