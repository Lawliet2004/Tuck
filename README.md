# tuck

Install Linux apps from a URL or a file with one command. The installer is
deleted once the app is verified, and a failed or interrupted install is undone.

```sh
tuck https://example.com/app.tar.gz     # download and install
tuck ./app.zip                          # install a file, then delete it
curl -fL https://example.com/app | tuck --name app -

tuck list
tuck info app
tuck remove app
```

Useful flags: `--dry-run`, `--keep`, `-y`, `--name`, `--bin PATH[=COMMAND]`,
`--sha256 HEX`. See `tuck --help`.

## What 0.1 supports

- Tar archives (plain, gzip, xz, zstd, bzip2), zip archives and bare executables
- x86_64 and arm64 Linux, in your home folder, without root

Not yet: `.deb`, AppImage, Flatpak, menu entries, updates. These files are
recognised and refused with a clear message.

## How it stays safe

- The file's content decides its type, never its name.
- Everything is unpacked and checked in a staging folder first.
- One atomic rename commits an install. If tuck is killed, the next command that
  changes something finishes or undoes the work.
- The installer is deleted only after the commit, and only if it is still the
  file that was checked.
- Commands tuck didn't create are never replaced.

A checksum or HTTPS shows a file arrived intact, not that its author is
trustworthy. Install only what you trust.

## Files

| Path | Holds |
|---|---|
| `~/.local/share/tuck/apps` | Installed apps |
| `~/.local/state/tuck` | Records and the recovery journal |
| `~/.local/bin` | Links to commands |

`XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_BIN_HOME` are respected.

## Development

```sh
cargo test --features failpoints          # includes kill-at-every-step tests
cargo clippy --all-targets --all-features -- -D warnings
tests/real-apps.sh <tuck binary> <folder> # see the header of the script
```

For a static binary, run `cargo build --release` in the `rust:alpine` image.
