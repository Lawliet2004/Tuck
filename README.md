# tuck

Install Linux apps from a URL or a file with one command. The installer is
deleted once the app is verified, and a failed or interrupted install is undone.

```sh
tuck https://example.com/app.tar.gz     # download and install
tuck ./app.zip                          # install a file, then delete it
tuck ./app.deb                          # the same, through apt
curl -fL https://example.com/app | tuck --name app -

tuck list
tuck info app
tuck remove app
```

Useful flags: `--dry-run`, `--keep`, `-y`, `--name`, `--bin PATH[=COMMAND]`,
`--sha256 HEX`. See `tuck --help`.

## Install tuck

Download the binary for x86_64 from the Releases page, then:

```sh
sha256sum -c tuck-0.2.0-x86_64-linux.sha256
install -Dm755 tuck-0.2.0-x86_64-linux ~/.local/bin/tuck
```

## What 0.2 supports

- Tar archives (plain, gzip, xz, zstd, bzip2), zip archives and bare executables
- These go in your home folder and never need root. x86_64 is tested; the code
  allows for arm64, but that is untested
- `.deb` packages on Debian and Ubuntu, with dependencies, through apt and `sudo`

Not yet: AppImage, Flatpak, menu entries, updates. These files are
recognised and refused with a clear message.

## How it stays safe

- The file's content decides its type, never its name.
- Everything is unpacked and checked in a staging folder first.
- One atomic rename commits an install. If tuck is killed, the next command that
  changes something finishes or undoes the work.
- The installer is deleted only after the commit, and only if it is still the
  file that was checked.
- Commands tuck didn't create are never replaced.

### Debian packages

apt and dpkg do the work and own the files, so `apt upgrade` still applies.
tuck adds a plan before, a check of dpkg's own status after, and an undo:

- It refuses anything that would remove other packages or install an older version.
- If a new install fails, exactly the packages it added are removed again.
- If an upgrade fails, the old version is reinstalled when apt can still
  download it. When it can't, tuck warns before starting.
- dpkg has no true transactions. If a package's scripts leave something that
  can't be undone, tuck exits with status 3 and prints the repair command.

A checksum or HTTPS shows a file arrived intact, not that its author is
trustworthy. Install only what you trust: a
`.deb` runs its own scripts as root.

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
tests/deb.sh                              # containers only; see its header
```

For a static binary, run `cargo build --release` in the `rust:alpine` image.

## License

[MIT](LICENSE)
