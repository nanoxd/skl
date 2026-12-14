---
title: Getting started
---

[Documentation](index.md) · [GitHub](https://github.com/nanoxd/skl)

# Getting started

Describe your skills in a file, apply it with skl, and share it through dotfiles.

[Install](#install) · [Quick start](#quick-start) · [Dotfiles integration](#dotfiles-integration)

## Install

With Homebrew (macOS or Linux):

```sh
brew tap nanoxd/skl https://github.com/nanoxd/skl
# If Homebrew requires trust, review the formula before running this line.
# brew trust --formula nanoxd/skl/skl
brew install nanoxd/skl/skl
```

In a Brewfile, trust the individual formula and give Homebrew the tap URL.

```
tap 'nanoxd/skl', 'https://github.com/nanoxd/skl'
brew 'nanoxd/skl/skl', trusted: true
```

Or build from source with Cargo:

```sh
cargo install --locked --git https://github.com/nanoxd/skl --tag v0.5.0
```

Prebuilt binaries for macOS (Apple Silicon and Intel) and Linux (x86_64 and ARM64, glibc) are attached to each
[release](https://github.com/nanoxd/skl/releases). `skl` needs `git` and `tar` on
your `PATH`.

The formula installs a checksum-verified release binary for ARM64 or x86_64;
no Rust toolchain is needed. The explicit tap URL is required because this
repository is named `skl`, rather than `homebrew-skl`.

To upgrade:

```sh
brew update
brew upgrade nanoxd/skl/skl
```

### Linux without Homebrew

This example installs the glibc build for x86_64 or ARM64. It checks the
archive against the release checksum before extracting it. Both files come
from the same release. The checksum detects corruption but does not authenticate
the publisher. Put `~/.local/bin` on your PATH.

```sh
(
  set -eu
  case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) echo "Unsupported architecture" >&2; exit 1 ;;
  esac
  stage=$(mktemp -d)
  trap 'rm -rf "$stage"' EXIT
  cd "$stage"
  archive="skl-$arch-unknown-linux-gnu.tar.gz"
  url="https://github.com/nanoxd/skl/releases/download/v0.5.0/$archive"
  curl -fLsS "$url" -o "$archive"
  curl -fLsS "$url.sha256" -o "$archive.sha256"
  read -r expected filename extra < "$archive.sha256"
  test "$filename" = "$archive" && test -z "$extra" || exit 1
  actual=$(sha256sum "$archive")
  test "${actual%% *}" = "$expected" || { echo "Checksum mismatch" >&2; exit 1; }
  tar -xzf "$archive" skl
  install -Dm755 skl "$HOME/.local/bin/skl"
)
```

## Upgrading from 0.4.x

Keep a copy of `skills.toml` and `skills.lock` before upgrading. Version 3
locks continue to work. Run `skl lock check` on each machine to check its
active profile and OS, then `skl sync --locked` to install the pinned skills.
Restore malformed pins from a known-good revision before syncing.

Upgrade all machines sharing the files before adding [plugins](plugins.md).
Plugin pins and saved plans containing plugins use version 4. Older releases
cannot read them. To downgrade, first use `skl remove NAME` with 0.5.0 for each
managed plugin on every machine where it was installed. Restore the previous
manifest and lock together before running the older binary.

## Quick start

Create `~/.config/skl/skills.toml` in your editor. Create the directory first if
it doesn't exist. This manifest describes the skills you want and which agents
should receive them:

```toml
agents = ["claude-code", "codex"]

[skills]
skill-creator = { source = "anthropics/skills", subdir = "skills/skill-creator" }
```

For more options, see the annotated
[example manifest](https://github.com/nanoxd/skl/blob/main/examples/skills.toml)
and [configuration reference](configuration.md).

Apply the manifest:

```sh
skl sync --dry-run  # Preview the changes
skl sync           # Fetch, lock, and link the skills
```

`sync` generates `~/.config/skl/skills.lock` with the Git commit it installed and
links the skill into `~/.claude/skills` and `~/.agents/skills`. Commit the manifest
and lockfile to your dotfiles. You edit the manifest; `skl` maintains the lockfile.

To change your setup, edit `skills.toml` and run `skl sync` again. Adding an entry
installs a skill; removing an entry removes the links `skl` owns for that skill.
Existing Git skills keep their pinned versions until you run `skl update` or
change their source, ref, or subdirectory.

The CLI offers shortcuts for editing the same manifest and syncing it:

```sh
skl add anthropics/skills --skill skill-creator
skl configure skill-creator --agent codex
skl remove skill-creator
```

On every other machine, restore those two files from your dotfiles and run:

```sh
skl sync --locked
```

`--locked` installs the pinned Git versions and fails if the manifest would
require a lockfile change. Local `path` skills link directly to their source
directories, so restore those directories too; their contents aren't pinned.

## Dotfiles integration

Keep both files in version control.

On a fresh machine, review the manifest before running any export commands.
Git pins are downloadable. App snapshots require a local cache, so run
`skl sync` once on machines that need those exports and review any lock changes.
Different Xcode builds can produce different snapshots. Linux skips Xcode by default.

Use `skl lock check` to check pins and active source coverage offline.

Set a machine profile once with `skl profile set personal` if the manifest uses
profiles. Routine syncs reuse the saved selection. Run `skl profile` to inspect
it, `skl sync --dry-run` to preview links, and `skl doctor` after installation.
If a link conflicts, inspect the existing directory before deciding whether
to move it aside. Use `skl verify` to check the installed content offline.
