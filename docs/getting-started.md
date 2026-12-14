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
cargo install --locked --git https://github.com/nanoxd/skl --tag v0.4.1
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

This example installs the x86_64 glibc build of v0.4.1 and checks the archive
against the SHA-256 pinned in that release's Homebrew formula. It requires
`curl`, `sha256sum`, `tar` and `install`. Put `~/.local/bin` on your PATH.

```sh
(
  set -eu
  stage=$(mktemp -d)
  trap 'rm -rf "$stage"' EXIT
  cd "$stage"
  archive=skl-x86_64-unknown-linux-gnu.tar.gz
  curl -fLsS "https://github.com/nanoxd/skl/releases/download/v0.4.1/$archive" -o "$archive"
  printf '%s  %s\n' a62e445bda1c6971fc48e2574121c33a5541c425d5fa201f14af81ca1227e17b "$archive" | sha256sum -c -
  tar -xzf "$archive" skl
  install -Dm755 skl "$HOME/.local/bin/skl"
)
```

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

Development builds include an unreleased `skl lock check` command to check
pins and active source coverage offline. Skip this step on v0.4.1.

Set a machine profile once with `skl profile set personal` if the manifest uses
profiles. Routine syncs reuse the saved selection. Run `skl profile` to inspect
it, `skl sync --dry-run` to preview links, and `skl doctor` after installation.
If a link conflicts, inspect the existing directory before deciding whether
to move it aside. Use `skl verify` to check the installed content offline.
